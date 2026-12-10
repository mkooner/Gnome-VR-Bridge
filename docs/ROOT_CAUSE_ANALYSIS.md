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

**The correct fix (NOT YET IMPLEMENTED): laser-pointing mode** — drive the
single shared pointer (via the bridge) to the laser's hit point on the
desktop, so the burned-in cursor and SteamVR's overlay coincide and clicks
land where the user aims. The mechanism (do SteamVR `VREvent_Mouse*` events
carry usable desktop-view coordinates, or must the hit be computed from
controller/HMD poses + the virtual screen geometry?) is decided by the study
data the forwarder now logs during normal sessions (events + 5 Hz poses,
commit `1d75db0`). Session A/B data was inconclusive for this question
(A: controllers tracked but laser-as-mouse usage not confirmed; B:
controllers asleep). Next VR session settles it.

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
- Bridge `abs` coordinates: **physical pixels** (×scale from logical);
  `rel` is space-independent. (docs/VR_INPUT_PROTOCOL.md "Coordinate
  spaces" — now resolved empirically.)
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
   verify the action-API fix end-to-end (`INPUT CONFIRMED` + clicks land),
   and collect the study data (events + poses while moving the laser in the
   desktop view) that decides the laser-pointing mechanism.
2. **Implement laser-pointing mode** in `vr-forward` (GNOME cursor follows
   the laser hit point) — the actual one-cursor fix; pending (1)'s data.
3. Shell restart at user convenience → extension diagnostics service loads
   (focus/pointer readouts for automated non-text-app verification).
4. Optional: full `run-app-matrix-test.sh` regression (XWayland delivery,
   drag, scroll, stuck-key cleanup) — its assumptions are valid at the
   current 3072×1728 logical resolution.
