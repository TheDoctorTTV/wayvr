use std::{cell::RefCell, collections::HashMap, sync::Arc};

use glam::Vec4;
use ovr_overlay::{
    overlay::{OverlayHandle, OverlayManager},
    pose::Matrix3x4,
    sys::{ETrackingUniverseOrigin, VRVulkanTextureData_t},
};
use wgui::gfx::{ImageUsage, ImageView, WGfx};

use crate::{overlays::toast::TOAST_NAME, state::AppState, windowing::window::OverlayWindowData};

use super::helpers::Affine3AConvert;

// Workaround for SteamVR 2.19.3+ vrcompositor use-after-free
// (ValveSoftware/SteamVR-for-Linux#1078): the compositor frees an overlay's
// shared image early and later crashes in the DestroyOverlay/unref path.
// Instead of destroying overlays we hide them and keep the handle here,
// keyed by overlay key, so the next overlay with the same name reuses it.
// Only touched from the main OpenVR loop thread.
thread_local! {
    static SPARE_HANDLES: RefCell<HashMap<String, OverlayHandle>> = RefCell::new(HashMap::new());
}

/// Describes `image_view` for `IVROverlay::SetOverlayTexture`.
pub(super) fn vulkan_texture_data(image_view: &ImageView, graphics: &WGfx) -> VRVulkanTextureData_t {
    let image = image_view.image();
    let dimensions = image.extent();
    VRVulkanTextureData_t {
        m_nImage: image.raw_handle(),
        m_nFormat: graphics.raw_format(image.format()) as _,
        m_nWidth: dimensions[0],
        m_nHeight: dimensions[1],
        m_nSampleCount: 1,
        m_pDevice: graphics.raw_device_handle() as *mut _,
        m_pPhysicalDevice: graphics.raw_physical_device_handle() as *mut _,
        m_pInstance: graphics.raw_instance_handle() as *mut _,
        m_pQueue: graphics.raw_graphics_queue_handle() as *mut _,
        m_nQueueFamilyIndex: graphics.graphics_queue_family_index(),
    }
}

#[derive(Default)]
pub(super) struct OpenVrOverlayData {
    pub(super) handle: Option<OverlayHandle>,
    pub(super) visible: bool,
    pub(super) always_visible: bool,
    pub(super) color: Vec4,
    pub(crate) width: f32,
    pub(super) override_width: bool,
    pub(super) image_view: Option<Arc<ImageView>>,
    pub(super) image_dirty: bool,
    /// `OverlayBackend::init` has run. Tracked separately from `handle`
    /// because a SteamVR dashboard tab can start a screen before its WayVR
    /// overlay was ever shown.
    pub(super) backend_initialized: bool,
}

impl OverlayWindowData<OpenVrOverlayData> {
    /// Runs the backend's one-time `init` (e.g. the PipeWire portal request
    /// for screens) if nothing has run it yet.
    pub(super) fn ensure_backend_init(&mut self, app: &mut AppState) -> anyhow::Result<()> {
        if !self.data.backend_initialized {
            // set first: a failing init must not be retried every frame
            self.data.backend_initialized = true;
            self.init(app)?;
        }
        Ok(())
    }

    pub(super) fn initialize(
        &mut self,
        overlay: &mut OverlayManager,
        app: &mut AppState,
    ) -> anyhow::Result<OverlayHandle> {
        let key = format!("wlx-{}", self.config.name);
        let handle = if let Some(handle) = SPARE_HANDLES.with_borrow_mut(|m| m.remove(&key)) {
            log::debug!("Reuse pooled overlay with key: {key}");
            // the previous owner's transform/curvature/alpha are still set on it
            self.config.dirty = true;
            handle
        } else {
            log::debug!("Create overlay with key: {key}");
            match overlay.create_overlay(&key, &key) {
                Ok(handle) => handle,
                Err(e) => {
                    panic!("Failed to create overlay: {e}");
                }
            }
        };
        log::debug!("{}: initialize", self.config.name);

        self.data.always_visible = self.config.name.as_ref() == TOAST_NAME.as_ref();
        self.data.handle = Some(handle);
        self.data.color = Vec4::ONE;

        self.ensure_backend_init(app)?;

        if self.data.width < f32::EPSILON {
            self.data.width = 1.0;
        }

        self.upload_width(overlay);
        self.upload_color(overlay);
        self.upload_alpha(overlay);
        self.upload_curvature(overlay);
        self.upload_sort_order(overlay);

        Ok(handle)
    }

    pub(super) fn ensure_staging_image(
        &mut self,
        app: &mut AppState,
        extent: [u32; 2],
    ) -> anyhow::Result<Arc<ImageView>> {
        if let Some(image_view) = self.data.image_view.as_ref()
            && image_view.extent_2d() == extent
        {
            return Ok(image_view.clone());
        }

        log::debug!(
            "{}: recreating staging image at {}x{}",
            self.config.name,
            extent[0],
            extent[1],
        );

        let image = app.gfx.new_image(
            extent[0],
            extent[1],
            app.gfx.surface_format(),
            ImageUsage::TRANSFER_SRC | ImageUsage::COLOR_ATTACHMENT | ImageUsage::SAMPLED,
        )?;
        let image_view = app.gfx.create_image_view(image)?;
        self.data.image_view = Some(image_view.clone());
        Ok(image_view)
    }

    pub(super) fn after_input(
        &mut self,
        overlay: &mut OverlayManager,
        app: &mut AppState,
    ) -> anyhow::Result<()> {
        let want_visible = self
            .config
            .active_state
            .as_ref()
            .is_some_and(|x| x.alpha > 0.05);

        if want_visible && !self.data.visible {
            self.show_internal(overlay, app)?;
        } else if !want_visible && self.data.visible {
            self.hide_internal(overlay, app)?;
        }
        Ok(())
    }

    pub(super) fn after_render(
        &mut self,
        universe: ETrackingUniverseOrigin,
        overlay: &mut OverlayManager,
        graphics: &WGfx,
    ) {
        if self.data.visible {
            if self.config.dirty {
                self.upload_curvature(overlay);

                self.upload_transform(universe, overlay);
                self.upload_alpha(overlay);
                self.config.dirty = false;
            }
            self.upload_texture(overlay, graphics);
        }
    }

    fn show_internal(
        &mut self,
        overlay: &mut OverlayManager,
        app: &mut AppState,
    ) -> anyhow::Result<()> {
        let handle = match self.data.handle {
            Some(handle) => handle,
            None => self.initialize(overlay, app)?,
        };
        log::debug!("{}: show", self.config.name);
        if let Err(e) = overlay.set_visibility(handle, true) {
            log::error!("{}: Failed to show overlay: {}", self.config.name, e);
        }
        self.data.visible = true;
        self.config.backend.resume(app)
    }

    fn hide_internal(
        &mut self,
        overlay: &mut OverlayManager,
        app: &mut AppState,
    ) -> anyhow::Result<()> {
        let Some(handle) = self.data.handle else {
            return Ok(());
        };
        log::debug!("{}: hide", self.config.name);
        if let Err(e) = overlay.set_visibility(handle, false) {
            log::error!("{}: Failed to hide overlay: {}", self.config.name, e);
        }
        self.data.visible = false;
        self.config.backend.pause(app)
    }

    pub(super) fn upload_alpha(&self, overlay: &mut OverlayManager) {
        let Some(handle) = self.data.handle else {
            log::debug!("{}: No overlay handle", self.config.name);
            return;
        };
        let Some(state) = self.config.active_state.as_ref() else {
            return;
        };
        if let Err(e) = overlay.set_opacity(handle, state.alpha) {
            log::error!("{}: Failed to set overlay alpha: {}", self.config.name, e);
        }
    }

    pub(super) fn upload_color(&self, overlay: &mut OverlayManager) {
        let Some(handle) = self.data.handle else {
            log::debug!("{}: No overlay handle", self.config.name);
            return;
        };
        if let Err(e) = overlay.set_tint(
            handle,
            ovr_overlay::ColorTint {
                r: self.data.color.x,
                g: self.data.color.y,
                b: self.data.color.z,
                a: self.data.color.w,
            },
        ) {
            log::error!("{}: Failed to set overlay tint: {}", self.config.name, e);
        }
    }

    fn upload_width(&self, overlay: &mut OverlayManager) {
        let Some(handle) = self.data.handle else {
            log::debug!("{}: No overlay handle", self.config.name);
            return;
        };
        if let Err(e) = overlay.set_width(handle, self.data.width) {
            log::error!("{}: Failed to set overlay width: {}", self.config.name, e);
        }
    }

    fn upload_curvature(&self, overlay: &mut OverlayManager) {
        let Some(handle) = self.data.handle else {
            log::debug!("{}: No overlay handle", self.config.name);
            return;
        };
        if let Err(e) = overlay.set_curvature(
            handle,
            self.config
                .active_state
                .as_ref()
                .unwrap()
                .curvature
                .unwrap_or(0.0),
        ) {
            log::error!(
                "{}: Failed to set overlay curvature: {}",
                self.config.name,
                e
            );
        }
    }

    fn upload_sort_order(&self, overlay: &mut OverlayManager) {
        let Some(handle) = self.data.handle else {
            log::debug!("{}: No overlay handle", self.config.name);
            return;
        };
        if let Err(e) = overlay.set_sort_order(handle, self.config.z_order) {
            log::error!("{}: Failed to set overlay z order: {}", self.config.name, e);
        }
    }

    pub(super) fn upload_transform(
        &mut self,
        universe: ETrackingUniverseOrigin,
        overlay: &mut OverlayManager,
    ) {
        let Some(handle) = self.data.handle else {
            log::debug!("{}: No overlay handle", self.config.name);
            return;
        };
        let Some(state) = self.config.active_state.as_ref() else {
            return;
        };

        let effective = state.transform
            * self
                .config
                .backend
                .frame_meta()
                .map_or_default(|f| f.transform);

        let transform = Matrix3x4::from_affine(&effective);

        if let Err(e) = overlay.set_transform_absolute(handle, universe, &transform) {
            log::error!(
                "{}: Failed to set overlay transform: {}",
                self.config.name,
                e
            );
        }
    }

    pub(super) fn upload_texture(&mut self, overlay: &mut OverlayManager, graphics: &WGfx) {
        let Some(handle) = self.data.handle else {
            log::debug!("{}: No overlay handle", self.config.name);
            return;
        };

        let Some(view) = self.data.image_view.as_ref() else {
            log::trace!("{}: Not rendered", self.config.name);
            return;
        };

        if !self.data.image_dirty {
            return;
        }
        self.data.image_dirty = false;

        let image = view.image().clone();
        let dimensions = image.extent();
        if !self.data.override_width {
            let new_width = ((dimensions[0] as f32) / (dimensions[1] as f32)).min(1.0);
            if (new_width - self.data.width).abs() > f32::EPSILON {
                log::info!("{}: New width {}", self.config.name, new_width);
                self.data.width = new_width;
                self.upload_width(overlay);
            }
        }

        let mut texture = vulkan_texture_data(view, graphics);
        log::trace!(
            "{}: UploadTex {:?}, {}x{}, {:?}",
            self.config.name,
            image.format(),
            texture.m_nWidth,
            texture.m_nHeight,
            image.usage()
        );
        if let Err(e) = overlay.set_image_vulkan(handle, &mut texture) {
            log::error!("{}: Failed to set overlay texture: {}", self.config.name, e);
        }
    }

    pub(super) fn destroy(&mut self, overlay: &mut OverlayManager) {
        // See SPARE_HANDLES: hide and pool instead of DestroyOverlay.
        if let Some(handle) = self.data.handle.take() {
            log::debug!("{}: destroy (pooled)", self.config.name);
            if let Err(e) = overlay.set_visibility(handle, false) {
                log::error!("{}: Failed to hide overlay: {}", self.config.name, e);
            }
            let key = format!("wlx-{}", self.config.name);
            let previous = SPARE_HANDLES.with_borrow_mut(|m| m.insert(key, handle));
            if let Some(previous) = previous
                && previous != handle
            {
                // shouldn't happen (one key = one handle); keep the old one hidden
                log::warn!("{}: two pooled handles for one key", self.config.name);
            }
        }
    }
}
