# WayVR fork – detailed docs

## SteamVR dashboard tabs (OpenVR backend)

Code: `wayvr/src/backend/openvr/dashboard.rs`

Every screen (monitor) gets its own tab in the SteamVR dashboard. The tab
renders into its own image, separate from the WayVR overlay for that screen.

### Starting a screen from the dashboard

A screen's backend has a one-time `init` step. For PipeWire screens, that step
sends the xdg-desktop-portal screencast request. `OpenVrOverlayData::backend_initialized`
records whether it has run. Two paths can run it, whichever comes first:

- showing the screen in WayVR (`initialize()` in `overlay.rs`)
- opening the screen's tab in the SteamVR dashboard (`manage_capture()` in `dashboard.rs`)

### Clicking in a dashboard tab

SteamVR's dashboard laser always sends a left click. WayVR changes the button
using the same rule as its own lasers:

| While pulling the trigger | Click sent |
|---|---|
| no face button touched | left |
| touching B (Index) / B or Y (Touch) | right |
| touching A (Index) / A or X (Touch) | middle |

The touch state comes from `IVRSystem::GetControllerState`: B/Y is
`k_EButton_ApplicationMenu` and A/X is `k_EButton_A` in `ulButtonTouched`.
That legacy API still reports touches while the dashboard holds input focus.
If it returns nothing, WayVR falls back to its own `ClickModifierRight` and
`ClickModifierMiddle` actions. Run with debug logging to see the touched mask
on each click (`dashboard click from device N: touched mask 0x...`).

The button that was pressed is stored with its tab, so the matching release
goes out even if you stop touching the face button mid-click.

### Hand-attached overlays while the dashboard is open

While the dashboard is open, SteamVR stops updating WayVR's hand pose actions.
Without a fallback, anything attached to a hand (the watch) would freeze.
`OpenVrInputSource` therefore:

1. saves the offset between the raw device pose and the pose action ("tip")
   while both are valid,
2. uses the raw device pose plus that offset when the pose action is inactive.

The hands are still marked untracked while the dashboard is open, so WayVR's
lasers stay hidden and don't take input. Hands-free pointer mode does not kick
in during that time, because it would replace the left hand's pose with the
headset's.

## App window size on launch (WayVR compositor)

Code: `wayvr/src/backend/wayvr/mod.rs` (new toplevel handling)

WayVR remembers each app's last window size (`WindowSize` in
`~/.config/wayvr/conf.d/zz-saved-state.json5`) and normally restores it when
the app opens a window again.

Exception: when a process was started with an explicit resolution (the app
launcher's resolution + Wide/Tall/etc. choice, a pinned app, `wayvrctl`, or
`autostart_apps`), its **first** window opens at that requested size instead of
the saved one. Further windows of the same process still restore their saved
size.

Limits:

- Windows can't be larger than WayVR's virtual display (2560×1440), so tall
  sizes get cut down: Tall at 1440p becomes 1440×1440, Tall at 1080p becomes
  1080×1440.
- The size is a suggestion to the app (xdg-shell), and some apps pick their
  own size anyway.
- Apps that remember being maximized (Chromium/Brave save `maximized: true`)
  ask WayVR to maximize, which would fill the whole 2560×1440 display. For a
  launch-sized window (`launch_sized_toplevels` in `comp.rs`) WayVR ignores
  maximize requests until the window shows its first frame. Maximize requests
  that arrive before the first configure are held in `early_maximize_requests`
  and applied (or ignored) in `send_first_configure()`. After the first
  frame, maximize works normally.
- If the app sets its app_id after the window was created, the identity
  change would normally apply the saved size; launch-sized windows skip that.
- If the app is already running (e.g. Brave, then a Brave web app), the new
  window belongs to the running process, so the saved size is used.

## Matching app windows to launched apps (WayVR compositor)

Code: `accept_connection()` in `wayvr/src/backend/wayvr/client.rs`

When an app connects to WayVR's Wayland server, WayVR works out which
launched app it belongs to. That decides the window's launch size, icon and
title fallback.

1. **Auth key:** WayVR starts each app with `WAYVR_DISPLAY_AUTH=<key>` and
   reads it back from `/proc/<pid>/environ` of the connecting process.
2. **Process tree (fallback):** if no key is found, WayVR walks up the
   connecting process's parents (`/proc/<pid>/stat`, at most 32 levels). If
   one of them is a process WayVR started, the client belongs to that app.
3. Otherwise the client is an **external** process (default 1920×1080 or its
   saved size).

Step 2 is needed for Chromium-based apps (Brave, Chrome, Electron), which
overwrite their own `/proc/<pid>/environ`, and for Flatpak apps, whose
`bwrap` sandbox processes show no environment. For a Flatpak launch,
`flatpak run` becomes the `bwrap` process WayVR spawned, so the app is
always below it in the tree.

Side effect: a program started from a terminal that WayVR launched counts as
part of that terminal's app (for example, it can show the terminal's icon).

## Desktop entry Exec parsing (app launcher)

Code: `wlx-common/src/desktop_finder.rs`

Chromium-based browsers write web app shortcuts (e.g. a Brave web app) with
single-quoted arguments:

```
Exec=flatpak 'run' '--command=brave' 'com.brave.Browser' ...
```

The Desktop Entry spec only uses double quotes, so `freedesktop-desktop-entry`
keeps the single quotes and the launch fails (`''run'' is not a flatpak
command`). WayVR strips one pair of single quotes wrapped around a whole
argument, like the shell-style parsers desktop environments use. Arguments
with a quote inside (`it's`) are left alone.
