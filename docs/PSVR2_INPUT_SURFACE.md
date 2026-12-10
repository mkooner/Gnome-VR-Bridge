# PSVR2 Sense Controller — Input Surface Reference

What the PSVR2 (PSVR2-DriverKit / `monado_psvr2`) controller stack actually
exposes to OpenVR, verified from the driver source and the installed input
profiles (2026-12-09). This is the reference for `vr-forward`'s mapping and
for interpreting `vr-forward probe` output.

**Sources:** monado fork `src/xrt/drivers/pssense/pssense_driver.c` (HID
parsing), `src/xrt/state_trackers/steamvr_psvr2/` (SteamVR plugin),
installed profiles in `~/.local/share/PSVR2-DriverKit/build/steamvr-monado-psvr2/resources/input/`,
and the DriverKit author's `docs/psvr2-sense-controllers.md`.

## 1. The chain

```
Sense controller ──Bluetooth HID──▶ monado pssense driver ──▶ DriverKit
steamvr_psvr2 plugin ──▶ SteamVR input-profile system ─┬─▶ legacy view:
                                                       │   GetControllerState
                                                       │   (/actions/legacy binding)
                                                       └─▶ action view:
                                                           IVRInput sources
                                                           (/user/hand/.../input/*)
```

The controller is a SteamVR **input-profile** device: sources live under
`/user/hand/{left,right}/input/...`. SteamVR additionally presents a
**legacy view** for apps that never touch IVRInput (like `vr-forward probe`),
driven by the profile's `legacy_binding` file.

## 2. Hardware level (monado pssense HID parsing)

From `pssense_driver.c` (buttons are bitmasks in the controller's BT report):

| Input | Source | Notes |
|---|---|---|
| PS click | both | buttons[1] bit 4 |
| Create (left) / Options (right) | L / R | buttons[1] bits 0 / 1 |
| Square / Triangle (L), Cross / Circle (R) | **face buttons — they exist** | click: buttons[0] bits 0,3 (L) / 1,2 (R); capacitive touch: buttons[2] bits 1,0 |
| Thumbstick x/y | both | normalized −1..1 (y flipped) |
| Thumbstick touch / click (L3/R3) | both | buttons[2] bit 2 / buttons[1] bits 2,3 |
| Trigger L2/R2 | both | analog value 0..1, touch (buttons[1] bit 7), proximity sensor, click (buttons[0] bits 6/7) |
| Grip squeeze | both | analog proximity 0..1, touch (buttons[2] bit 3), click (buttons[0] bits 4/5) |
| L1/R1 | both | button (legacy maps to grip — see §4) |
| Hand skeleton | both | partial, from finger proximity sensors |
| Haptics | both | `/output/haptic` |

DriverKit's own doc confirms: "All buttons (Cross, Circle, Square, Triangle,
Create, Options, PS), sticks with click, L1/R1, L2/R2 triggers. Capacitive
touch on the triggers, grips, sticks and face buttons."

## 3. Driver input sources (profile `playstation_vr2_sense_controller_profile.json`)

26 sources: per hand — `l1`/`l2` (+`_sensor`), `left_stick`/`right_stick`
(joystick: position+click+touch), face buttons (`square`,`triangle` /
`cross`,`circle`), `create`/`options`, `left_ps`/`right_ps`,
`skeleton/{left,right}`; plus `/output/haptic` and poses (`/pose/base`,
`handgrip`, `openxr_aim`, `raw`, `tip`).

Profile variants: `_profile.json` (default), `_profile_native.json`,
`_profile_vive.json` — selected by DriverKit setting `OVRN_LEGACY_CONTROLLER`
(touch default / native / vive / knuckles).

## 4. Legacy view — what `GetControllerState` returns

`legacy_binding_playstation_vr2_sense_controller.json` (default/touch and
native modes are identical in structure):

| Physical control | Legacy output | Expected in `ControllerState` |
|---|---|---|
| Stick position | `*_axis0_value` | `axis[0]` (x, y) |
| Stick click | `*_axis0_press` | button bit — **probe to confirm** (Touchpad=14 or Axis0=9) |
| L2 / R2 pull | `*_axis1_value` | `axis[1]` (analog 0..1) |
| L2 / R2 click | `*_axis1_press` | button bit |
| L1 / R1 value | `*_axis2_value1` | `axis[2]` (analog) |
| L1 / R1 button | `*_grip_press` | Grip bit (2) |
| Square (L) / Cross (R) | `*_a_press` | **A bit (7)** |
| Triangle (L) / Circle (R) | `*_applicationmenu_press` | **AppMenu bit (1)** |

OpenVR legacy button IDs used above: System=0, ApplicationMenu=1, Grip=2,
A=7, Axis0..4=9..13, SteamVR_Touchpad=14, SteamVR_Trigger=15.

**Vive mode** additionally maps PS → `system_press` (System bit 0) and keeps
the rest. **Knuckles/native** variants exist in the profiles.

### 4.1 Limits of the legacy view

- **Create and Options are NOT in any legacy binding** — invisible to
  `GetControllerState` in touch/native/vive modes. They exist only in the
  action view (§5).
- PS button: legacy-visible only in *vive* mode.
- The legacy view is per-device: left controller device reports left
  mappings, right device the right ones.

## 5. Action view (IVRInput) — the fallback / extension path

All sources including Create/Options/PS/skeleton are reachable via IVRInput
actions bound to `/user/hand/{left,right}/input/{create,options,...}`.
Requires an action manifest; `vr-forward` can ship its own minimal manifest
(action sets with actions bound to those source paths) and read them with
`GetDigitalActionData`/`GetAnalogActionData` after `UpdateActionState`.

**Plan:** try the legacy view first (already implemented in the probe). If
the probe shows no legacy state for the Sense controllers, or if Create/
Options become required for the keyboard mapping, switch to the action view.

## 6. Forwarder mapping (implemented in `forwarder/src/forward.rs`)

The mapping is implemented and unit-tested (15/15) + sim-verified (`vr-forward
sim` drives the real bridge with synthetic states). Current defaults:

| Control | Forwarded as | Bridge command | Config knob |
|---|---|---|---|
| Right stick | relative pointer motion (velocity, deadzone + accel curve) | `rel dx dy` | `pointer_*` |
| R2 / L2 (analog pull) | **held left button** (faithful mouse semantics): pull past `click_on` (0.55) presses, release below `click_off` (0.45) lifts — tap = click, quick double-tap = double-click (the app's own timer detects it), hold + stick = **window drag**. One independent state machine per hand | `button down/up left` | `click_*`, `left_click_enabled` |
| R1 / L1 grip press (Grip bit 2) | right click (edge-triggered, atomic press+release) | `click right` | `button_clicks` |
| Left stick (Y) | wheel scroll (rate-limited while deflected) | `scroll ±N` | `scroll_*` |
| Face buttons | keys — **unbound by default** (edge-triggered down/up) | `key <name> down/up` | `key_map` |
| Create / Options | **not available via legacy view** — would need the action view (§5) | — | — |

Design notes:
- **Relative pointer** (not absolute): the protocol recommends `rel` for
  production clients (space-independent); a thumbstick is a velocity input,
  so deflection → cursor speed is the natural feel.
- **Trigger = held button** (faithful mouse semantics): pressing past
  `click_on` (0.55) and lifting below `click_off` (0.45); the hysteresis gap
  prevents chatter, and a held trigger produces exactly one press. Tap =
  click; quick double-tap = two press/release cycles that the app's own
  double-click timer (400 ms on this system) turns into a double-click — no
  forwarder-side timing logic; hold + stick = window drag (Mutter's native
  titlebar drag responds to the held-button + motion sequence). Keeping
  `click_off` ≥ 0.45 ensures even shallow tap releases produce the `up`
  that separates two clicks.
- **Face buttons unbound by default**: binding arbitrary keystrokes without
  user direction is avoided; `key_map` is a one-line-per-binding table.

**Still needs live confirmation** (`vr-forward probe` → tune `Config`):
the exact axis component carrying the trigger (`axis[1].x` vs `.y`), the
stick/scroll Y signs (`pointer_y_invert`, `scroll_y_invert`), pointer speed,
and whether the legacy view is populated at all (if packets stay 0 / no
roles → action view, §5).

## 7. Probe expectations (live session)

- Devices: HMD "PlayStation VR2" + two controllers with **LeftHand/RightHand
  roles** (the 19:05-style session; a probe-spawned runtime without awake
  controllers shows only "PS VR2 tracked hand" stubs — not usable).
- `controller_state()` packet_num **incrementing** (heartbeat lines).
- Stick sweeps → `axis0` changes; L2/R2 → `axis1`; L1/R1 → `axis2` + Grip
  bit; Square/Cross → bit 7; Triangle/Circle → bit 1.
- If packets stay 0 / no roles: the legacy view is not populated → switch to
  §5 action view.
