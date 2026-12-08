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
- If the app is already running (e.g. Brave, then a Brave web app), the new
  window belongs to the running process, so the saved size is used.
