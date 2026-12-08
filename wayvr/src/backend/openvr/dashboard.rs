//! SteamVR dashboard integration (local build).
//!
//! Every screen (monitor) overlay gets its own SteamVR dashboard tab. When a
//! tab is open in the SteamVR dashboard, the screen is captured and rendered
//! into a dedicated image for that tab (never shared with the WayVR overlay),
//! and SteamVR's dashboard laser is forwarded to the screen as mouse input.

use std::{
    collections::HashMap,
    ffi::CString,
    mem::MaybeUninit,
    os::unix::ffi::OsStringExt,
    path::PathBuf,
    pin::Pin,
    sync::Arc,
};

use anyhow::anyhow;
use glam::Vec2;
use ovr_overlay::{
    overlay::{EVROverlayError, OverlayHandle, OverlayManager},
    sys::{self, EVREventType, HmdVector2_t, VROverlayFlags, VROverlayInputMethod},
};
use strum::IntoEnumIterator;
use wgui::gfx::{ImageUsage, ImageView, WGfx};

use crate::{
    backend::input::{PointerHit, PointerMode},
    state::AppState,
    subsystem::hid::{ALTGR, KeyModifier, SHIFT, VirtualKey, WheelDelta, XkbKeymap},
    windowing::{manager::OverlayWindowManager, window::OverlayCategory},
};

use super::overlay::{OpenVrOverlayData, vulkan_texture_data};

/// Width of a dashboard tab's overlay in meters.
const DASH_OVERLAY_WIDTH_M: f32 = 2.5;

/// One discrete scroll step from SteamVR = one wheel notch.
/// (The HID layer turns a `WheelDelta` of 2.0 into 120 v120 units.)
const DASH_SCROLL_PER_NOTCH: f32 = 2.0;

const THUMB_PNG: &[u8] = include_bytes!("../../../wayvr.png");

// EVRMouseButton
const MOUSE_BUTTON_LEFT: u32 = 1;
const MOUSE_BUTTON_RIGHT: u32 = 2;
const MOUSE_BUTTON_MIDDLE: u32 = 4;

struct DashTab {
    main: OverlayHandle,
    image_view: Option<Arc<ImageView>>,
    image_dirty: bool,
    /// Tab is selected and the SteamVR dashboard is open.
    active: bool,
    /// We resumed the screen's capture because the tab is open while the
    /// WayVR overlay itself is hidden.
    resumed_capture: bool,
    /// Buttons we've sent "down" for: (SteamVR mouse button, mode we sent).
    /// The mode can differ from the SteamVR button (face-button touch turns
    /// a left click into right/middle), so "up" must release what was sent.
    held: Vec<(u32, PointerMode)>,
    last_uv: Vec2,
    /// Mouse coordinate space = image size in pixels. SteamVR also derives
    /// the laser hit area's aspect from this, so it must match the image.
    mouse_scale: [f32; 2],
    seen: bool,
}

pub(super) struct DashboardTabs {
    tabs: HashMap<Arc<str>, DashTab>,
}

#[allow(unused_unsafe)]
fn raw_overlay() -> Option<Pin<&'static mut sys::IVROverlay>> {
    // Same way ovr_overlay's OverlayManager obtains the interface.
    unsafe { sys::VROverlay().as_mut() }.map(|r| unsafe { Pin::new_unchecked(r) })
}

fn check(err: sys::EVROverlayError) -> anyhow::Result<()> {
    EVROverlayError::new(err).map_err(|e| anyhow!("{e}"))
}

fn set_mouse_scale(main: OverlayHandle, scale: [f32; 2]) -> anyhow::Result<()> {
    let mut raw = raw_overlay().ok_or_else(|| anyhow!("IVROverlay unavailable"))?;
    let scale = HmdVector2_t { v: scale };
    check(unsafe { raw.as_mut().SetOverlayMouseScale(main.0, &scale) })
}

/// Same label WayVR's watch/bar uses for screens: first + last character
/// of the output name, e.g. "HDMI-A-1" -> "H1", "DP-3" -> "D3".
fn screen_label(name: &str) -> String {
    format!(
        "{}{}",
        name.chars().next().unwrap_or_default(),
        name.chars().last().unwrap_or_default()
    )
}

/// Draws WayVR's screen icon (assets/edit/screen.svg, 24x24 viewBox) with the
/// label cut out of the monitor body, like the watch's screen buttons.
fn render_thumbnail(app: &AppState, label: &str) -> image::RgbaImage {
    use wgui::cosmic_text::{Attrs, Buffer, Color, Metrics, Shaping, SwashCache, Weight};

    const SIZE: u32 = 256;
    const SS: u32 = 4; // supersampling per axis
    let unit = SIZE as f32 / 24.0;

    // screen.svg: body (2,3)-(22,17) r=2, neck (10,17)-(14,19), base (8,19)-(16,21)
    let inside = |x: f32, y: f32| -> bool {
        let in_rect = |x0: f32, y0: f32, x1: f32, y1: f32| x >= x0 && x < x1 && y >= y0 && y < y1;
        let body = {
            let (x0, y0, x1, y1, r) = (2.0, 3.0, 22.0, 17.0, 2.0);
            let cx = x.clamp(x0 + r, x1 - r);
            let cy = y.clamp(y0 + r, y1 - r);
            in_rect(x0, y0, x1, y1) && (x - cx).powi(2) + (y - cy).powi(2) <= r * r
        };
        body || in_rect(10.0, 17.0, 14.0, 19.0) || in_rect(8.0, 19.0, 16.0, 21.0)
    };

    let mut img = image::RgbaImage::new(SIZE, SIZE);
    for py in 0..SIZE {
        for px in 0..SIZE {
            let mut hits = 0u32;
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = (px as f32 + (sx as f32 + 0.5) / SS as f32) / unit;
                    let y = (py as f32 + (sy as f32 + 0.5) / SS as f32) / unit;
                    hits += u32::from(inside(x, y));
                }
            }
            let a = (hits * 255 / (SS * SS)) as u8;
            img.put_pixel(px, py, image::Rgba([255, 255, 255, a]));
        }
    }

    // label, centered on the monitor body and punched out of it
    let fonts = app.wgui_globals.font_system();
    let mut sys = fonts.system.lock();
    let font_px = 8.0 * unit;
    let mut buffer = Buffer::new(&mut sys, Metrics::new(font_px, font_px));
    buffer.set_size(None, None);
    buffer.set_text(
        label,
        &Attrs::new().weight(Weight::BOLD),
        Shaping::Advanced,
        None,
    );
    buffer.shape_until_scroll(&mut sys, false);
    let (text_w, text_top, text_h) = buffer
        .layout_runs()
        .next()
        .map_or((0.0, 0.0, 0.0), |r| (r.line_w, r.line_top, r.line_height));
    let off_x = (12.0 * unit - text_w / 2.0).round() as i32;
    let off_y = (10.0 * unit - text_h / 2.0 - text_top).round() as i32;

    let mut cache = SwashCache::new();
    buffer.draw(&mut sys, &mut cache, Color::rgb(0, 0, 0), |x, y, w, h, color| {
        let cover = u32::from(color.a());
        for dy in 0..h as i32 {
            for dx in 0..w as i32 {
                let (px, py) = (x + dx + off_x, y + dy + off_y);
                if px < 0 || py < 0 || px >= SIZE as i32 || py >= SIZE as i32 {
                    continue;
                }
                let p = img.get_pixel_mut(px as u32, py as u32);
                p.0[3] = (u32::from(p.0[3]) * (255 - cover) / 255) as u8;
            }
        }
    });

    img
}

/// SteamVR loads thumbnails from a file path; it must be somewhere the
/// (containerized) compositor can read, so use the user's cache dir.
fn write_thumbnail(app: &AppState, name: &str) -> Option<CString> {
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    let dir = cache.join("wayvr");
    std::fs::create_dir_all(&dir).ok()?;
    let safe_name: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect();
    let path = dir.join(format!("steamvr-dashboard-{safe_name}.png"));

    let result = render_thumbnail(app, &screen_label(name))
        .save(&path)
        .map_err(|e| e.to_string())
        .or_else(|e| {
            log::warn!("{name}: could not render dashboard thumbnail ({e}), using WayVR icon");
            std::fs::write(&path, THUMB_PNG).map_err(|e| e.to_string())
        });
    if let Err(e) = result {
        log::warn!("Could not write dashboard thumbnail to {}: {e}", path.display());
        return None;
    }
    CString::new(path.into_os_string().into_vec()).ok()
}

impl DashboardTabs {
    pub(super) fn new() -> Self {
        Self {
            tabs: HashMap::new(),
        }
    }

    fn create_tab(
        &self,
        name: &str,
        overlay_mgr: &mut OverlayManager,
        app: &AppState,
    ) -> anyhow::Result<DashTab> {
        let mut raw = raw_overlay().ok_or_else(|| anyhow!("IVROverlay unavailable"))?;

        let key = CString::new(format!("wayvr.dashboard.{name}"))?;
        let friendly = CString::new(format!("WayVR {name}"))?;
        let mut main = 0u64;
        let mut thumb = 0u64;
        check(unsafe {
            raw.as_mut()
                .CreateDashboardOverlay(key.as_ptr(), friendly.as_ptr(), &mut main, &mut thumb)
        })?;
        let main_handle = OverlayHandle(main);

        check(unsafe {
            raw.as_mut()
                .SetOverlayInputMethod(main, VROverlayInputMethod::VROverlayInputMethod_Mouse)
        })?;
        // real mouse scale is set once the image size is known (ensure_image)
        for flag in [
            VROverlayFlags::VROverlayFlags_SendVRDiscreteScrollEvents,
            // control bar under the tab, with SteamVR's keyboard button;
            // typed text arrives as VREvent_KeyboardCharInput
            VROverlayFlags::VROverlayFlags_EnableControlBar,
            VROverlayFlags::VROverlayFlags_EnableControlBarKeyboard,
        ] {
            check(unsafe { raw.as_mut().SetOverlayFlag(main, flag, true) })?;
        }

        if let Err(e) = overlay_mgr.set_width(main_handle, DASH_OVERLAY_WIDTH_M) {
            log::warn!("{name}: dashboard tab: failed to set width: {e}");
        }
        if let Some(thumbnail) = write_thumbnail(app, name)
            && let Err(e) = overlay_mgr.set_image(OverlayHandle(thumb), &thumbnail)
        {
            log::warn!("{name}: dashboard tab: failed to set thumbnail: {e}");
        }

        log::info!("{name}: created SteamVR dashboard tab");
        Ok(DashTab {
            main: main_handle,
            image_view: None,
            image_dirty: false,
            active: false,
            resumed_capture: false,
            held: Vec::new(),
            last_uv: Vec2::splat(0.5),
            mouse_scale: [1.0, 1.0],
            seen: true,
        })
    }

    /// Creates/removes tabs to match the current screens, updates which tab is
    /// open and forwards dashboard mouse input to the screens.
    /// Call before the HID provider is committed for the frame.
    pub(super) fn update(
        &mut self,
        overlays: &mut OverlayWindowManager<OpenVrOverlayData>,
        overlay_mgr: &mut OverlayManager,
        app: &mut AppState,
    ) {
        for tab in self.tabs.values_mut() {
            tab.seen = false;
        }

        let dashboard_visible = overlay_mgr.is_dashboard_visible();

        for (oid, o) in overlays.iter_mut() {
            if o.config.category != OverlayCategory::Screen {
                continue;
            }
            let name = o.config.name.clone();

            if !self.tabs.contains_key(&name) {
                match self.create_tab(&name, overlay_mgr, app) {
                    Ok(tab) => {
                        self.tabs.insert(name.clone(), tab);
                    }
                    Err(e) => {
                        log::error!("{name}: could not create SteamVR dashboard tab: {e}");
                        continue;
                    }
                }
            }
            let tab = self.tabs.get_mut(&name).unwrap();
            tab.seen = true;

            // Not gated on the dashboard being open: a tab that was pinned /
            // made floating in SteamVR stays visible after the dashboard
            // closes and must keep updating.
            let was_active = tab.active;
            tab.active = overlay_mgr.is_visible(tab.main);
            if was_active != tab.active {
                log::info!(
                    "{name}: dashboard tab {} (dashboard open: {dashboard_visible})",
                    if tab.active { "visible" } else { "hidden" }
                );
            }
            if was_active && !tab.active {
                // don't keep a mouse button stuck down
                release_held(tab, oid, o, app);
            }

            let Some(mut raw) = raw_overlay() else {
                continue;
            };
            loop {
                let mut event = MaybeUninit::<sys::VREvent_t>::uninit();
                let got = unsafe {
                    raw.as_mut().PollNextOverlayEvent(
                        tab.main.0,
                        event.as_mut_ptr(),
                        size_of::<sys::VREvent_t>() as u32,
                    )
                };
                if !got {
                    break;
                }
                let event = unsafe { event.assume_init() };
                handle_event(&event, tab, oid, o, app);
            }
        }

        // screens that went away
        self.tabs.retain(|name, tab| {
            if tab.seen {
                return true;
            }
            log::info!("{name}: removing SteamVR dashboard tab");
            if let Some(mut raw) = raw_overlay() {
                let _ = check(unsafe { raw.as_mut().DestroyOverlay(tab.main.0) });
            }
            false
        });
    }

    /// Keeps a screen's capture running while its tab is open, even if the
    /// WayVR overlay for it is hidden. Call after the overlays' `after_input`.
    pub(super) fn manage_capture(
        &mut self,
        overlays: &mut OverlayWindowManager<OpenVrOverlayData>,
        app: &mut AppState,
    ) -> anyhow::Result<()> {
        for o in overlays.values_mut() {
            let Some(tab) = self.tabs.get_mut(&o.config.name) else {
                continue;
            };
            let want = tab.active && !o.data.visible;
            if want && !tab.resumed_capture {
                // The screen may never have been opened in WayVR, in which
                // case nothing has started it (PipeWire: no portal request yet).
                if let Err(e) = o.ensure_backend_init(app) {
                    log::error!("{}: could not start screen for dashboard tab: {e:?}", o.config.name);
                }
                o.config.backend.resume(app)?;
                tab.resumed_capture = true;
            } else if !want && tab.resumed_capture {
                // if the WayVR overlay became visible it owns the capture now
                if !o.data.visible {
                    o.config.backend.pause(app)?;
                }
                tab.resumed_capture = false;
            }
        }
        Ok(())
    }

    pub(super) fn is_active(&self, name: &str) -> bool {
        self.tabs.get(name).is_some_and(|t| t.active)
    }

    /// True if the tab has no up-to-date image for this extent yet.
    pub(super) fn needs_image(&self, name: &str, extent: [u32; 2]) -> bool {
        self.tabs.get(name).is_some_and(|t| {
            t.image_view
                .as_ref()
                .is_none_or(|v| v.extent_2d() != extent)
        })
    }

    /// The tab's own render target. Only recreated when the size changes.
    pub(super) fn ensure_image(
        &mut self,
        name: &str,
        app: &mut AppState,
        extent: [u32; 2],
    ) -> anyhow::Result<Arc<ImageView>> {
        let tab = self
            .tabs
            .get_mut(name)
            .ok_or_else(|| anyhow!("no dashboard tab for {name}"))?;
        if let Some(view) = tab.image_view.as_ref()
            && view.extent_2d() == extent
        {
            return Ok(view.clone());
        }
        log::debug!("{name}: dashboard tab image {}x{}", extent[0], extent[1]);
        let image = app.gfx.new_image(
            extent[0],
            extent[1],
            app.gfx.surface_format(),
            ImageUsage::TRANSFER_SRC | ImageUsage::COLOR_ATTACHMENT | ImageUsage::SAMPLED,
        )?;
        let view = app.gfx.create_image_view(image)?;
        tab.image_view = Some(view.clone());

        tab.mouse_scale = [extent[0] as f32, extent[1] as f32];
        if let Err(e) = set_mouse_scale(tab.main, tab.mouse_scale) {
            log::warn!("{name}: dashboard tab: failed to set mouse scale: {e}");
        }
        Ok(view)
    }

    pub(super) fn mark_rendered(&mut self, name: &str) {
        if let Some(tab) = self.tabs.get_mut(name) {
            tab.image_dirty = true;
        }
    }

    /// Hands freshly rendered tab images to SteamVR. Call after the GPU work
    /// for the frame has completed.
    pub(super) fn upload_textures(&mut self, overlay_mgr: &mut OverlayManager, graphics: &WGfx) {
        for (name, tab) in &mut self.tabs {
            if !tab.active || !tab.image_dirty {
                continue;
            }
            tab.image_dirty = false;
            let Some(view) = tab.image_view.as_ref() else {
                continue;
            };
            let mut texture = vulkan_texture_data(view, graphics);
            if let Err(e) = overlay_mgr.set_image_vulkan(tab.main, &mut texture) {
                log::error!("{name}: dashboard tab: failed to set texture: {e}");
            }
        }
    }
}

fn hit_at(oid: crate::windowing::OverlayID, uv: Vec2, mode: PointerMode) -> PointerHit {
    PointerHit {
        pointer: 0,
        overlay: oid,
        mode,
        primary: true,
        uv,
    }
}

fn release_held(
    tab: &mut DashTab,
    oid: crate::windowing::OverlayID,
    o: &mut crate::windowing::window::OverlayWindowData<OpenVrOverlayData>,
    app: &mut AppState,
) {
    for (_, mode) in tab.held.drain(..) {
        o.config
            .backend
            .on_pointer(app, &hit_at(oid, tab.last_uv, mode), false);
    }
}

fn handle_event(
    event: &sys::VREvent_t,
    tab: &mut DashTab,
    oid: crate::windowing::OverlayID,
    o: &mut crate::windowing::window::OverlayWindowData<OpenVrOverlayData>,
    app: &mut AppState,
) {
    const EV_MOUSE_MOVE: u32 = EVREventType::VREvent_MouseMove as u32;
    const EV_MOUSE_DOWN: u32 = EVREventType::VREvent_MouseButtonDown as u32;
    const EV_MOUSE_UP: u32 = EVREventType::VREvent_MouseButtonUp as u32;
    const EV_SCROLL: u32 = EVREventType::VREvent_ScrollDiscrete as u32;
    const EV_FOCUS_LEAVE: u32 = EVREventType::VREvent_FocusLeave as u32;
    const EV_KEYBOARD_CHAR: u32 = EVREventType::VREvent_KeyboardCharInput as u32;

    // VREvent_t is packed(4) on Linux: eventType u32, trackedDeviceIndex u32,
    // eventAgeSeconds f32, then the data union at offset 12.
    // VREvent_Mouse_t:  x f32, y f32, button u32
    // VREvent_Scroll_t: xdelta f32, ydelta f32
    let bytes = unsafe {
        std::slice::from_raw_parts(
            std::ptr::from_ref(event).cast::<u8>(),
            size_of::<sys::VREvent_t>(),
        )
    };
    let u32_at = |off: usize| u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());
    let f32_at = |off: usize| f32::from_le_bytes(bytes[off..off + 4].try_into().unwrap());

    // OpenVR mouse coords are in mouse-scale units (pixels) with the origin
    // bottom-left; WayVR uv is [0,1] with the origin top-left.
    let [scale_x, scale_y] = tab.mouse_scale;
    let mouse_uv = || {
        Vec2::new(
            (f32_at(12) / scale_x).clamp(0.0, 1.0),
            (1.0 - f32_at(16) / scale_y).clamp(0.0, 1.0),
        )
    };
    let button_mode = || match u32_at(20) {
        MOUSE_BUTTON_RIGHT => Some(PointerMode::Right),
        MOUSE_BUTTON_MIDDLE => Some(PointerMode::Middle),
        MOUSE_BUTTON_LEFT => Some(PointerMode::Left),
        _ => None,
    };

    match u32_at(0) {
        EV_MOUSE_MOVE => {
            tab.last_uv = mouse_uv();
            o.config
                .backend
                .on_hover(app, &hit_at(oid, tab.last_uv, PointerMode::Left));
        }
        EV_MOUSE_DOWN => {
            let Some(mut mode) = button_mode() else { return };
            if mode == PointerMode::Left {
                // same rule as WayVR's own lasers: touching B/Y = right,
                // touching A/X = middle. u32_at(4) = trackedDeviceIndex.
                mode = touch_modifier_mode(u32_at(4), app).unwrap_or(mode);
            }
            tab.last_uv = mouse_uv();
            let button = u32_at(20);
            if tab.held.iter().any(|(b, _)| *b == button) {
                return;
            }
            tab.held.push((button, mode));
            o.config
                .backend
                .on_pointer(app, &hit_at(oid, tab.last_uv, mode), true);
        }
        EV_MOUSE_UP => {
            let button = u32_at(20);
            let Some(idx) = tab.held.iter().position(|(b, _)| *b == button) else {
                return;
            };
            let (_, mode) = tab.held.remove(idx);
            tab.last_uv = mouse_uv();
            o.config
                .backend
                .on_pointer(app, &hit_at(oid, tab.last_uv, mode), false);
        }
        EV_SCROLL => {
            let speed = app.session.config.scroll_speed * DASH_SCROLL_PER_NOTCH;
            let delta = WheelDelta {
                x: f32_at(12) * speed,
                y: f32_at(16) * speed,
            };
            o.config
                .backend
                .on_scroll(app, &hit_at(oid, tab.last_uv, PointerMode::Left), delta);
        }
        EV_FOCUS_LEAVE => release_held(tab, oid, o, app),
        EV_KEYBOARD_CHAR => {
            // VREvent_Keyboard_t: char cNewInput[8], NUL-terminated UTF-8
            let input = &bytes[12..20];
            let len = input.iter().position(|b| *b == 0).unwrap_or(input.len());
            match std::str::from_utf8(&input[..len]) {
                Ok(text) => type_text(app, text),
                Err(_) => log::warn!("SteamVR keyboard sent invalid UTF-8: {input:?}"),
            }
        }
        _ => {}
    }
}

// EVRButtonId bits in VRControllerState_t::ulButtonTouched.
// Legacy mapping on Index and Touch controllers: B/Y = ApplicationMenu, A/X = A.
const BUTTON_APPLICATION_MENU: u64 = 1 << 1;
const BUTTON_A: u64 = 1 << 7;

/// Raw `ulButtonTouched` mask of a controller, or None if SteamVR has no
/// state for it.
fn touched_buttons(device: u32) -> Option<u64> {
    // VRControllerState_t is packed(4) on Linux, 60 bytes: unPacketNum u32,
    // ulButtonPressed u64 @4, ulButtonTouched u64 @12, rAxis[5] @20.
    // The generated struct is opaque, so read it from a u32-aligned buffer.
    let mut state = [0u32; 15];
    #[allow(unused_unsafe)]
    let ok = unsafe {
        let system = sys::VRSystem().as_mut()?;
        Pin::new_unchecked(system).GetControllerState(
            device,
            state.as_mut_ptr().cast::<sys::VRControllerState001_t>(),
            size_of_val(&state) as u32,
        )
    };
    ok.then(|| u64::from(state[3]) | (u64::from(state[4]) << 32))
}

/// Right/Middle if the face button for it is touched on the controller that
/// clicked; None for a plain left click.
fn touch_modifier_mode(device: u32, app: &AppState) -> Option<PointerMode> {
    // SteamVR's legacy controller state works while the dashboard owns input.
    if let Some(touched) = touched_buttons(device) {
        log::debug!("dashboard click from device {device}: touched mask {touched:#x}");
        if touched & BUTTON_APPLICATION_MENU != 0 {
            return Some(PointerMode::Right);
        }
        if touched & BUTTON_A != 0 {
            return Some(PointerMode::Middle);
        }
        return None;
    }

    // Fallback: WayVR's own ClickModifier actions (may read false while the
    // dashboard is open, depending on SteamVR).
    let pointers = &app.input_state.pointers;
    if pointers.iter().any(|p| p.now.click_modifier_right) {
        Some(PointerMode::Right)
    } else if pointers.iter().any(|p| p.now.click_modifier_middle) {
        Some(PointerMode::Middle)
    } else {
        None
    }
}

/// Finds the key + modifier that produce `ch` on the active keymap.
fn key_for_char(keymap: &XkbKeymap, ch: char) -> Option<(VirtualKey, KeyModifier)> {
    let want = ch.to_string();
    for modifier in [0, SHIFT, ALTGR] {
        for vk in VirtualKey::iter() {
            if keymap.label_for_key(vk, modifier) == want {
                return Some((vk, modifier));
            }
        }
    }
    None
}

/// Types text from the SteamVR keyboard into whatever has input focus,
/// the same way WayVR's own keyboard does.
fn type_text(app: &mut AppState, text: &str) {
    let fallback;
    let keymap = if let Some(keymap) = app.hid_provider.keymap.as_ref() {
        keymap
    } else {
        fallback = XkbKeymap::default();
        &fallback
    };

    let keys: Vec<(VirtualKey, KeyModifier)> = text
        .chars()
        .filter_map(|ch| {
            let key = match ch {
                '\u{8}' | '\u{7f}' => Some((VirtualKey::BackSpace, 0)),
                '\n' | '\r' => Some((VirtualKey::Return, 0)),
                '\t' => Some((VirtualKey::Tab, 0)),
                _ => key_for_char(keymap, ch),
            };
            if key.is_none() {
                log::warn!("SteamVR keyboard: no key for {ch:?} on the current keymap");
            }
            key
        })
        .collect();

    for (vk, modifier) in keys {
        let hid = &mut app.hid_provider;
        hid.set_modifiers_routed(app.wvr_server.as_mut(), modifier);
        hid.send_key_routed(app.wvr_server.as_mut(), vk, true);
        hid.send_key_routed(app.wvr_server.as_mut(), vk, false);
        hid.set_modifiers_routed(app.wvr_server.as_mut(), 0);
    }
}
