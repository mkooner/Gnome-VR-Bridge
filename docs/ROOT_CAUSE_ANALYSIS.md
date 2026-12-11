# Root-cause analysis — VR input dead + two cursors in the headset

Date: 2026-12-10. Statuses use the mission's completion levels:
**implemented → compiled → deployed → unit/sim-tested → live-verified**.

## Symptoms (as reported)

1. VR controller clicks never reached desktop apps — nothing could be
   selected, focused, opened, or double-clicked. SteamVR's own UI (dashboard)
   responded to the controller.
2. Two cursors visible in the headset's desktop view: SteamVR's laser/overlay
   cursor plus the GNOME cursor, moving independently.

## Root cause 1 — the forwarder's input READ path was dead (CONFIRMED)

`vr-forward` read controller state exclusively through the **legacy
`GetControllerState` API**, which openvr.h marks *"deprecated in favor of the
new IVRInput system"* and which **never returned state against this
PSVR2/Monado driver**.

Evidence (2026-12-10 session logs, both sessions):

- Forwarder ran the whole session, controllers found (left=1, right=2),
  bridge connected — yet `GetControllerState` returned `None` for both hands
  for the entire session (journal: `WARNING: controller_state() is None for
  both hands`; beat counters `packets L=0 R=0`, `cmds=0`).
- Study logging captured **zero** Mouse/MouseButton/Scroll/Button events
  across ~450 s (156k events, none input-bearing).
- Session A (11:43–11:45): controllers were **tracked and moving** (poses
  valid every 200 ms sample; SteamVR logged `dashboard laser: device 2`) —
  so the runtime had the inputs; only our read path got nothing.
- vrserver log: our app got `[Input] Enabling legacy input for
  system.generated.vr-forward` and the driver's legacy bindings loaded
  "Successfully" — the legacy plumbing existed, the deprecated state
  synthesis still never reached us. Every working consumer (dashboard, wwhd
  via OpenXR) reads the same inputs through the **action API**.
- Session B (11:53–11:59) additionally had both Sense controllers **asleep**
  (launcher preflight: "paired but not connected: press its PS button";
  invalid poses all session) — a separate, environmental factor: the
  launcher's EXIT trap disconnects the controllers over Bluetooth, and they
  must be re-awakened with the PS button.

**Why Steam worked while desktop apps did not:** the dashboard reads the
runtime's action system internally; the desktop path depends on
`vr-forward` reading state — which was dead. One input system, two
consumers, one broken.

**Why focus/activation/double-click "failed":** no input ever reached the
desktop (same root cause). It is NOT a Mutter focus/activation defect —
today's live tests prove EIS clicks activate and focus real windows (below),
and mutter 51.2's activation path is device-agnostic by source
(`src/core/window.c:7843-7868` — any `CLUTTER_BUTTON_PRESS` →
`meta_window_focus`; see docs/MUTTER_POINTER_ARCHITECTURE.md §6).

**Fix (implemented, compiled, deployed, unit+sim-tested; LIVE-VERIFY PENDING):**
commit `30bf8f8` — `vr-forward` now reads via the action API
(`forwarder/src/forward/actions.rs`): auto-registered action manifest +
default bindings on the driver's NATIVE input paths
(`right_stick`/`left_stick` joystick-position, `r2`/`l2` trigger-pull,
`r1`/`l1` trigger-click; controller_type `playstation_vr2_sense`), packed
into the legacy `ControllerState` slots so the mapping engine, drag /
double-click semantics and `sim` mode are unchanged. Legacy path kept as
per-frame fallback. Journal markers for the pending live check:
`action API live` → `INPUT CONFIRMED` → beats with live trig/ptr/scr values.

## Root cause 2 — the "two cursors" are a RENDERING artifact, not a second pointer state (CONFIRMED at architecture level)

**The compositor has exactly one pointer.** Mutter 51.2 source chain
(docs/MUTTER_POINTER_ARCHITECTURE.md, all citations there):

- EIS/RemoteDesktop devices attach to the **default seat**
  (`meta-eis-client.c:392`, `meta-remote-desktop-session.c:180` — a
  RemoteDesktop session never creates its own seat).
- Every pointer motion/button from every device (libinput physical AND EIS
  virtual) funnels into `meta_seat_impl_notify_*_in_impl` and writes the ONE
  `priv->pointer_state` (`meta-seat-impl.c:122,883`).
- ONE cursor sprite for all pointer devices (`pointer_sprite`,
  `meta-clutter-backend-native.c:240-250`), ONE
  `MetaCursorTracker::current_cursor` (`meta-cursor-tracker.c:60`), ONE
  pointer focus (`clutter-stage.c:3029-3039` pick path → single
  `MetaWaylandPointer::focus_surface`).
- The only per-device exceptions are tablets and touch — unreachable from
  EIS POINTER/POINTER_ABSOLUTE capabilities.

So there is nothing to "merge": no second seat, no second position, no
second focus, no second sprite. The two cursors in the headset are:

1. the GNOME cursor **burned into the captured desktop image** (SteamVR
   requests embedded-cursor mode), and
2. **SteamVR's own laser/overlay cursor**, drawn pose-driven by the desktop
   view, unrelated to the GNOME cursor's position.

One pointer state, two rendered images. Hiding either cursor would only
mask the symptom (and hiding is explicitly not an acceptable fix here);
copying coordinates between "two pointers" is not applicable — there is one
pointer.

**The fix (IMPLEMENTED 2026-12-10, pending live-VR verification):
laser-pointing mode** — drive the single shared pointer (via the bridge) to
where the laser points, so the burned-in cursor and SteamVR's overlay
coincide and clicks land where the user aims.

Mechanism, settled by the 16:03 session's study data (233k events):
**zero `VREvent_Mouse*` events fired** while the laser moved in the desktop
view — SteamVR's laser overlay is drawn internally by vrcompositor from
controller poses and never exported as OpenVR mouse events. So the hit had
to be computed from **poses + geometry**, not from events. Implementation
(`forwarder/src/forward/laser.rs`): a direction-only ("air mouse") angular
map — the controller's pointing direction (−Z column of its OpenVR pose
matrix) relative to the head's yaw frame, ±40° cone → full screen width,
aspect-corrected vertically, EMA-smoothed, deadband-gated, emitted as
`abs <x> <y>` in logical (stage) pixels — the daemon's abs space, verified
1:1 against `global.get_pointer()` on 2026-12-10 (an earlier "physical
pixels" note was wrong; the app-matrix tests passed because they sent
logical coordinates). Direction-only (not ray/plane
intersection) on purpose: a true ray from the controller's position would
put the pointer below center for a chest-height hold (parallax). The
screen's physical resolution comes from the daemon
(`bridge/src/screen.rs`, Mutter `DisplayConfig.GetCurrentState`, live-
verified: 3840×2160 @1.25). Right-stick relative motion remains as the
automatic fallback (tracking lost / no geometry / `GNOME_VR_LASER=0`).

## Live verification achieved TODAY (no VR session needed)

| # | Test | Result | Level |
|---|------|--------|-------|
| 1 | Simultaneous kernel-path (uinput = physical-equivalent) + EIS-path input to one window, incl. same-ms interleaving, cross-source modifiers, stuck-key check | 13/13 PASS — `VERDICT: SIMULTANEOUS INPUT PROVEN` | live-verified |
| 2 | User-launched gedit: EIS click + typed markers read back through AT-SPI (document text) | all 3 calibration markers present (`GVRB_1p0GVRB_1p25GVRB_0p8`), title asterisk (doc modified) | live-verified |
| 3 | User-launched windows: 6-position EIS click scan (right side ×3, bottom, right-of-gedit, gedit control) | user-confirmed focus/activation changes ("it worked") | live-verified (human oracle) |
| 4 | Coordinate mapping: `abs` = PHYSICAL px, AT-SPI extents = logical (×1.25 scale) | derived from evidence (test 2: all three scaled points landed in gedit only under this interpretation) | verified |
| 5 | Mutter architecture: one shared pointer state/focus/sprite for physical + EIS | source-proven (see architecture doc) | verified (source) |

Tooling fixes made along the way (committed):

- `tests/atspi-dump.py`: AT-SPI API signature change on this system
  (`Atspi.Accessible.get_text/get_editable_text` now "takes exactly 1
  argument"); switched to the interface-function forms
  (`Atspi.Text.get_text(acc, 0, -1)`) — verified against gedit's document.
  This bug caused false-negative "clicks missed" readings during today's
  first calibration run (the clicks had actually landed).
- `tests/click-focus-scan.sh`: the user-eyes click scan that worked (no app
  launching, clicks only, numbered positions, control target).
- Extension diagnostics service (`io.github.gnomevrbridge.Shell`:
  `GetFocusedWindow`, `GetPointerPosition`) — implemented and deployed, but
  the running shell **caches extension modules** (verified: it does not
  re-read `extension.js` on disable/enable — even a syntax error is not
  picked up), so it loads only after a shell restart (logout/login). Not
  required for any test above; useful later for non-text-app focus
  verification without a human oracle.

## Environment facts established (for future sessions)

- Display: LG 4K 3840×2160 @ 59.997, scale **1.25** → logical **3072×1728**;
  single monitor, DP-1.
- Bridge `abs` coordinates: **logical (stage) pixels**, 1:1 with
  `global.get_pointer()` — re-verified 2026-12-10 by two-point experiment
  (abs 960 540 → pointer (960.0, 540.0); abs 2752.8 → (2752.0, 650.0)).
  The earlier "physical pixels" claim was WRONG (app-matrix tests sent
  logical coordinates, which is why they passed). The daemon reports
  physical mode + scale (Mutter DisplayConfig); consumers convert.
  `rel` is space-independent.
- Firefox does not expose an AT-SPI tree here (`toolkit-accessibility`
  false; not in the a11y bus app list) — capture-based or human-oracle
  verification only for Firefox.
- gnome-shell caches extension ES modules for the session's lifetime;
  extension.js changes need a shell restart (logout/login on Wayland).
- The launcher (`launch-steamvr.sh`) disconnects Sense controllers over
  Bluetooth on exit (`controllers_off`); they must be re-awakened with the
  PS button before the next session (preflight says so explicitly).

## Remaining work (ordered)

1. **VR session** (user launches SteamVR; controllers awake — PS button):
   verify end-to-end — journal markers `action API live` → `LASER mode:` →
   `INPUT CONFIRMED` → beats with `laser=(x,y)`; then human-oracle check:
   point the controller → the GNOME cursor follows the laser direction;
   trigger click lands under the cursor (not at the physical mouse's
   position). One trigger press must produce exactly one click in the
   daemon's stats (settles whether any second click source exists — see
   §click-source forensics below).
2. Tune from the session's study data (`hit=` values in `[study]` pose
   lines): cone angle, smoothing, deadband.
3. Shell restart at user convenience → extension diagnostics service loads
   (focus/pointer readouts for automated non-text-app verification).
4. Optional: full `run-app-matrix-test.sh` regression (XWayland delivery,
   drag, scroll, stuck-key cleanup) — its assumptions are valid at the
   current 3072×1728 logical resolution.

## Update 2026-12-10 (later session) — binding bug + click-source forensics

**The 16:03 session's all-zeros, explained.** The action-API plumbing was
alive (`action API live`, manifest remembered by SteamVR), but every action
read zero all session. The SteamVR log shows why:

```
[Workshop] [Load] Failed to parse action binding config .../bindings_psense.json:
Binding config missing required 'controller_type' member
```

SteamVR requires `controller_type` **inside the binding file itself** — the
manifest's `default_bindings` entry is not a substitute. The binding never
loaded, so every action read zero and the forwarder forwarded nothing
(`cmds=0` all session; daemon `commands_total` accounted for by status
queries only). Fixed: top-level `controller_type` (+ name/description/
options, mirroring the driver's own accepted binding files) + regression
test `bindings_file_declares_controller_type_at_top_level`.

**Click-source forensics (the "clicks worked at the desktop mouse"
observation).** The user observed a trigger press producing a click at the
physical mouse's position while our forwarder demonstrably sent nothing.
Exhaustive sweep for any other injector into the session:

- `vrserver`, `vrcompositor`: zero `uinput`/`XTEST`/`ydotool`/`libei`/`ei_`
  strings — no injection primitives in the SteamVR binaries.
- PSVR2 driver (`driver_monado_psvr2.so`, libmonado): zero `ydotool`/
  `uinput`/`evdev`/`BTN_LEFT` references; no desktop-pointer code.
- `ydotoold` runs (system, boot-time) but has **no clients** (socket pair
  is the daemon's own).
- No WayVR/vrmonitor processes; launcher mentions ydotool only re WayVR.

Conclusion: no inspectable component outside our daemon can inject clicks.
The observed click most plausibly came from SteamVR's dashboard/vrcompositor
consuming the trigger through its own `lasermouse` binding (the driver
ships one; it loaded successfully for our app's legacy path) acting on the
shared pointer — but this could not be confirmed from logs, and it is now
moot for correctness: the new design logs every click our forwarder sends
(daemon `stats.clicks`), so the next session settles whether a second
source exists (one press → exactly one click).

**Why "VR moves one cursor, clicks work on the other" was inevitable
before this fix:** the laser cursor is a VR-space rendering with no click
state and no pointer behind it; the only real pointer is the shared one the
physical mouse drives; our input never moved that pointer (stick-only
mapping + dead action reads), so every click landed wherever the mouse
happened to be. Laser mode removes the divergence at the source: the laser
now *is* the pointer's driver.

## Update 2026-12-10 (test session 16:39–16:44) — the controllers were never connected

The first live test of laser mode produced `laser=invalid×N` from frame 1
in every forwarder instance. Log forensics establish why — **the Sense
controllers were not connected over Bluetooth for any of the sessions**:

- Launcher preflight (both 16:40 and 16:41 launches): *"PlayStation VR2
  Sense Controller (R)/(L): paired but not connected: press its PS button"*
  — the known session-B trap (the launcher's exit trap BT-disconnects the
  Sense controllers).
- Driver log (16:42:40 + 16:43:37 startups): *"Device scan: no Sense left
  (054c:0e45) or Sense right (054c:0e46): … it isn't connected over
  Bluetooth"* and *"Hand tracking on (a controller is off)"* — the driver
  tracked **bare hands** and substituted them into the controller roles.
  That hand-tracking overlay is what the user saw as the "VR laser".
- Our forwarder's study poses: HMD invalid in the 16:39–16:41 sessions
  (headset not worn / tracking not established); controller poses invalid
  (`Running_OutOfRange`, "pose not valid") in 16:42–16:44. Laser mode was
  correctly idle — there was no live controller to point.
- Action values sat at constant small defaults (`ptr=(0.00,0.02)`) and
  `INPUT CONFIRMED` fired on them — a misleading marker, now fixed (see
  below). The bindings themselves loaded fine (`[Workshop] Successfully
  loaded binding file .../bindings_psense.json` — the controller_type fix
  works).

**Fixes from this audit (all unit-tested):**

1. Startup `preflight:` line — HMD/L/R pose validity + tracking result +
   connected flag, so an asleep controller is visible in one journal line.
2. Continuous warning after 10 s of invalid right-controller pose:
   "Sense controller probably not connected over Bluetooth … press its PS
   button" (the exact failure mode, named).
3. Beats carry `trk=R:<result> H:<result>` (ETrackingResult short names).
4. Laser yaw is now latched: a momentarily invalid head pose no longer
   kills the mapping (the 16:39 sessions would still fail on invalid
   *controller* poses — unavoidable — but head-pose flicker no longer does).
5. Frozen-value detector: action values unchanged 20 s while "active" →
   explicit warning (would have caught today's stale-data confirmation).
6. Study logging filters `VREvent_Reserved_0114/0115` (227k noise lines
   in one session).

**Status:** still NOT live-verified. Next session requirements (journal
self-diagnoses otherwise): launcher preflight shows both controllers
connected (press PS buttons if not), headset worn. Expected healthy
markers: `preflight: ... trk=OK`, `INPUT CONFIRMED` on real input, beats
with changing `laser=(x,y)`, GNOME cursor following the controller
direction, clicks landing under it.
