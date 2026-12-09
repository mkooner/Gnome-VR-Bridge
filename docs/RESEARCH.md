# GNOME VR Bridge — Technical Research Report (Phase 1)

**Date:** 2026-12-09
**Status:** Living document — findings marked [VERIFIED] were confirmed on the
target machine or in source code; [INFERRED] items still need verification.

## 1. Target environment (inspected, not assumed)

| Component | Version | Notes |
|---|---|---|
| OS | Arch Linux (CachyOS kernel 7.3.8-1) | |
| GNOME Shell | 51.2 | task brief assumed "Mutter 53-era" — actual is **51.2** |
| Mutter | 51.2-1 | `libmutter-51.so` links `libeis.so.1` directly [VERIFIED] |
| libei | 1.6.0-2.1 | `/usr/lib/libei.so.1`, `libeis.so.1`, `liboeffis.so.1`; headers in `/usr/include/libei-1.0`; pkg-config modules `libei-1.0`, `liboeffis-1.0`, `libeis-1.0` |
| xdg-desktop-portal | 1.22.1-2.1 | implements `org.freedesktop.portal.RemoteDesktop` |
| xdg-desktop-portal-gnome | 51.0-2.1 | implements the RemoteDesktop portal backend |
| PipeWire | 1.6.12-1 | |
| Steam | 1.0.0.87-3 | SteamVR present at `~/.local/share/Steam/steamapps/common/SteamVR` |
| WayVR | wayvr-git 26.12.0 | installed (`wayvr`, `wayvrctl`) |
| GPU | NVIDIA RTX 5080 (GB203), driver 620.85.02 | second GPU (RX 470) bound to vfio-pci |
| Display | LG HDR 4K, 3840x2160@60, scale 1.25 → logical 3072x1728 | |
| Toolchain | rustup/cargo, gcc, meson, ninja, glib 2.90, GTK4 (PyGObject) | |

Note: the task brief's "Mutter 53" does not exist; the installed version is
51.2. All findings below were made against 51.2.

## 2. The input-injection architecture that already exists in GNOME

### 2.1 Chain (all links [VERIFIED] by source inspection + live test)

```
VR app / bridge (libei SENDER client)
   │  liboeffis: RemoteDesktop portal CreateSession → SelectDevices → Start
   ▼
xdg-desktop-portal (org.freedesktop.portal.RemoteDesktop)
   │  backend: xdg-desktop-portal-gnome
   ▼
Mutter (org.gnome.Mutter.RemoteDesktop.Manager.CreateSession → Session.Start)
   │  embedded libeis server (meta-eis-client.c)
   ▼
Clutter virtual input devices on the DEFAULT SEAT ("mutter default seat")
   │  clutter_virtual_input_device_notify_*()
   ▼
Normal Mutter input pipeline → focused windows
```

The permission model: `Start` raises a portal dialog (RemoteDesktopDialog in
xdg-desktop-portal-gnome: "Allow remote interaction" switch, clipboard switch,
"Remember This Selection"). Nothing is injected without explicit user consent.
This is a feature, not a bug — the bridge must live with one consent click per
session (the daemon holds one long-lived session).

### 2.2 What Mutter 51.2 creates for one EIS client [VERIFIED live]

Binding `POINTER + POINTER_ABSOLUTE + KEYBOARD + BUTTON + SCROLL` on the seat
produces THREE virtual devices on the same seat:

1. `virtual pointer` — relative pointer, scroll, buttons
2. `virtual keyboard` — keyboard (uses the seat's XKB keymap; mutter tracks
   per-client modifier state and re-creates the device on keymap changes)
3. `shared virtual absolute pointer` — absolute pointer, scroll, buttons,
   one region per monitor viewport (coordinate transform handled by mutter)

The seat advertises: `pointer pointer-abs keyboard scroll button`.
**There is NO `text` capability** (libei 1.6's `EI_DEVICE_CAP_TEXT`,
`ei_device_text_utf8()`/`ei_device_text_keysym()` are NOT supported by
Mutter 51.2's EIS seat). Keyboard input must therefore use raw evdev keycodes
(`ei_device_keyboard_key`) or keysym-less approaches. [VERIFIED]

### 2.3 Simultaneous input — the core question [VERIFIED in source]

`src/backends/meta-eis-client.c` (Mutter 51.2):

- Every EIS client gets its own seat object named "mutter default seat";
  virtual devices are created per client capability binding.
- Event handlers are pure injections into the Clutter event pipeline:
  `handle_motion_relative()` → `clutter_virtual_input_device_notify_relative_motion()`,
  `handle_key()` → per-device key-state tracking (duplicate press/release
  filtering) → `notify_key()`. **No grabs, no exclusive focus, no device
  disabling anywhere in the path.**
- Physical and virtual devices are siblings on the same seat. Keyboard focus
  is per-surface (one focused window receives keys from all keyboards);
  pointer focus follows the single cursor (last motion wins — inherent to a
  single-cursor design, acceptable per requirements).
- Conclusion: **GNOME/Mutter already supports concurrent physical + EIS
  virtual input on the same seat by design.** No Mutter patch is required for
  the core requirement. (Residual risks: absolute-vs-relative pointer
  contention for cursor position, and per-device acceleration differences —
  both are UX issues, not capability loss.)

### 2.4 Input capture (observation) — Mutter 51.2 [VERIFIED in source + live]

`org.gnome.Mutter.InputCapture` D-Bus API (manager + per-session):

- `CreateSession(capabilities)` → session object; `ConnectToEIS()` → fd;
  `Enable()`; `AddBarrier(serial, (x1,y1,x2,y2))`; `GetZones()`; `Disable()`;
  `Close()`.
- Mutter acts as an EIS **server**: it creates `captured relative pointer` +
  `captured keyboard` devices and forwards ClutterEvents on the seat to the
  capture client.
- **CRITICAL FINDING (learned the hard way): InputCapture INTERCEPTS input,
  it is not a passive tap.** `meta_display_process_captured_input()` returning
  TRUE makes `meta_display_handle_event()` return `CLUTTER_EVENT_STOP`
  (`src/core/events.c:160`) — while a capture session is activated, events are
  forwarded to the capture client and **NOT delivered to windows**. Verified
  live: with capture active, the observer logged 106 KEY events while the
  focused test window received zero, and the human user lost mouse/keyboard
  control for the session duration. InputCapture exists for InputLeap-style
  input *sharing* (input goes to a remote machine), not monitoring.
  **Consequence for this project: the bridge must never activate input
  capture as a side effect, and test harnesses must not use it by default.**
- Activation model: events only flow after a **barrier hit**. Barriers must be
  axis-aligned segments lying exactly on a monitor edge
  (`check_barrier`/`get_barrier_adjacency`); the hit box is ~2px inside the
  blocked direction (`meta-barrier-native.c`). After activation the cursor is
  hidden and a remote-access handle is initialized. There is no default
  user-facing cancel keybinding (`cancel-input-capture` is a custom trigger
  with no default); sessions die with their owning D-Bus connection.
- The portal exposes the same functionality
  (`org.freedesktop.portal.InputCapture` with `ConnectToEIS`, implemented by
  xdg-desktop-portal-gnome with its own dialog).

### 2.5 Screenshot policy (testing constraint) [VERIFIED in source]

`org.gnome.Shell.Screenshot` is restricted by a D-Bus sender allowlist in
GNOME Shell 51 (`js/ui/screenshot.js`: only
`org.gnome.SettingsDaemon.MediaKeys` and
`org.freedesktop.impl.portal.desktop.gnome`). External tools cannot screenshot
directly; the XDG Screenshot portal shows a confirmation dialog. Test
verification therefore relies on event logs + the test-target app's own log,
not screenshots.

## 3. What GNOME already provides vs. what is missing

### Already provided (no work needed)
- EIS virtual pointer/keyboard/absolute-pointer injection on the default seat.
- Concurrent physical + virtual input (no mutual exclusion).
- Per-session user consent via portal dialog.
- Keymap synchronization for virtual keyboards (mutter recreates device on
  keymap change and sends modifier state to clients).
- Input capture of the whole seat (physical + virtual) for diagnostics.
- ScreenCast portal (for the capture side of Desktop View — see §5).

### Missing / to be built by the bridge
- A stable daemon that holds the portal session, exposes a simple VR-facing
  input API (absolute pointer, buttons, scroll, keycodes, modifiers),
  and survives portal/session failures.
- A VR-facing interface (documented socket/DBus API) for SteamVR-side
  integrations (WayVR-style overlays, OpenVR driver, etc.).
- Diagnostics: session state, device lifecycle, capture state, reconnection.
- Packaging + GNOME extension for status/control.

### Belongs to SteamVR / outside GNOME
- Desktop View's PipeWire capture reliability (SteamVR-side; GNOME provides
  the standard ScreenCast portal — see §5).
- Mapping VR controller input to pointer/keyboard events (VR runtime side).

### Would require Mutter changes (NOT needed for core requirements)
- Two independent cursors (one per input source) — Mutter has a single cursor
  per seat; a dual-cursor model would be a significant Mutter feature.
  Requirements say this is NOT mandatory.
- `text` capability support in the EIS seat (would simplify unicode input;
  workaround: keysym/keycode mapping in the bridge, or upstream libeis/mutter
  feature request).

## 4. Existing projects studied

- **wdotool** (Rust, libei via portal): reference design for EIS sender
  clients; confirms the liboeffis/libei sender pattern we use. Not installed
  here; not in Arch repos (AUR).
- **WayVR** (installed, `wayvr`/`wayvrctl`): "Access your Wayland/X11 desktop
  from Monado/WiVRn/SteamVR" — OpenVR/OpenXR backend, overlay app, input
  capture toggle (`--capture-input`, Super+Z). Relevant as a *consumer* of our
  VR input interface later; its capture approach is orthogonal to EIS input.
- **libei/libeis** (freedesktop): the EIS protocol implementation. Client API
  verified against installed 1.6.0 headers; `ei_seat_request_device_with_capabilities`
  exists since 1.6 but Mutter creates devices on capability binding anyway.
- **InputLeap**: the design reference for Mutter's InputCapture (barriers,
  activation, EIS forwarding).

## 5. Desktop capture (SteamVR Desktop View) — initial findings

- SteamVR Desktop View captures via PipeWire; on GNOME the source is the
  XDG ScreenCast portal (pipeWire camera portal is X11-era; Wayland uses
  ScreenCast). Mutter 51.2 implements ScreenCast with monitor/window/virtual
  source types and cursor modes.
- [TO VERIFY] Whether SteamVR's capture uses the portal correctly, and where
  failures originate (SteamVR ↔ portal ↔ PipeWire ↔ Mutter). Phase 6 will add
  diagnostics: portal session monitoring, stream recreation, resolution
  change handling, sleep/resume.
- The bridge's own capture monitoring (if needed) can use the ScreenCast
  portal independently of SteamVR.

## 6. Technical risks

1. **Portal dialog per session** — by design; bridge must hold one session
   for its whole lifetime and re-prompt only on restart/failure. (Acceptable;
   document it.)
2. **No TEXT capability** — unicode input needs keycode/keysym mapping in the
   bridge; complex scripts (CJK etc.) need keysym tables. Mitigation: ship a
   keysym map; long-term: upstream `text` capability support.
3. **Single cursor contention** — physical and virtual pointer both move the
   one cursor; last event wins. Not a failure of either device, but VR users
   must expect cursor ping-pong if both move simultaneously. (Requirements
   accept one cursor.)
4. **Input capture side effects** — activating capture hides the cursor and
   initializes remote-access state; the cancel keybinding can end sessions.
   Test harness must avoid the cancel combo; bridge diagnostics should treat
   capture as optional.
5. **Mutter version drift** — EIS device creation policy (3 devices per
   client) is an implementation detail; the bridge must not hardcode device
   names, only capabilities.
6. **SteamVR capture** — unknown failure modes; needs Phase 6 diagnostics
   before any claim.

## 7. Decisions taken

- **Language**: background service in Rust (tokio + zbus + libei via FFI or
  the `ei` crate if it matures; otherwise a thin C shim). Prototype/test
  tooling in C (direct libei/liboeffis, minimal deps). GNOME extension in
  GJS (supported extension architecture).
- **Architecture**: extension (UI/status) ↔ D-Bus ↔ bridge daemon (EIS
  sender, portal session holder) ↔ VR input interface (unix socket,
  documented protocol).
- **Testing**: two-legged observation — (a) uinput-sim provides kernel-path
  "physical" input indistinguishable from real hardware; (b) the GTK test
  target logs every delivered click/key with timestamps, giving effect-level
  proof that both input sources reach the same focused window. Mutter
  InputCapture was evaluated and REJECTED as an observer: it intercepts input
  (`CLUTTER_EVENT_STOP`) instead of passively observing it (§2.4) — it steals
  mouse/keyboard control from the user while active. It remains in the repo
  as an opt-in, heavily-warned diagnostic (`--with-capture`).
