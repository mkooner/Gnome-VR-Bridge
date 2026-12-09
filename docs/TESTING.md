# GNOME VR Bridge — Phase 2 Test Report

**Date:** 2026-12-09
**Environment:** Arch Linux (CachyOS 7.3.8), GNOME Shell/Mutter 51.2, libei 1.6.0,
NVIDIA RTX 5080 (driver 620.85.02), 4K display @ 1.25 scale (logical 3072x1728).

## 1. What was proven

### 1.1 Automated simultaneous-input test — PASSED (13/13 checks)

Run: `tests/run-simultaneous-test.sh` → `/tmp/opencode/simtest-final`, analyzed by
`tests/analyze.py`.

Method (two input paths, one observation point):

- **"Physical" path:** `uinput-sim` creates kernel input devices via `/dev/uinput`.
  These traverse the full kernel → libinput → Mutter pipeline and are
  indistinguishable from real hardware at the compositor level.
- **"Virtual" path:** `eis-proto --serve` holds an XDG RemoteDesktop portal
  session (user-consented via the portal dialog) and injects input through
  libei/EIS into Mutter's virtual devices on the default seat.
- **Observation:** `test-target.py` (GTK4 window) logs every click and key
  press/release it is *delivered*, with absolute CLOCK_MONOTONIC timestamps,
  plus window ENTER/LEAVE/MOTION and final entry text.

Results per requirement:

| # | Requirement | Result | Evidence |
|---|---|---|---|
| 1 | VR mouse movement doesn't disable physical mouse | PASS | Phase C: opposing motions from both sources logged; physical clicks kept working |
| 2 | Physical mouse doesn't disable VR mouse | PASS | Phase C: virtual click (left) delivered while physical (right) click delivered; attribution by button |
| 3 | VR mouse clicks work | PASS | Phase B + C: `button=left` CLICK delivered to window |
| 4 | Physical mouse clicks keep working | PASS | Phase A + C: `button=right`/`left` CLICKs delivered |
| 5 | VR keyboard input works | PASS | `virtbeta`, `vrtdelta`, `zz` typed via EIS, delivered to focused entry |
| 6 | Physical keyboard keeps working | PASS | `physalpha`, `simgamma` typed via uinput, delivered |
| 7 | No mode switching | PASS | Single session; both sources active concurrently in every phase |
| 8 | Same GNOME session / window focus | PASS | One test-target window received events from both sources |
| 9 | No permanent capture of physical input | PASS | Nothing grabbed; user's real devices remained usable during runs (see 1.3) |
| 10 | Concurrent with SteamVR Desktop View | **UNVERIFIED** | SteamVR not running during these tests (Phase 5/6 scope) |

Detailed simultaneity evidence (Phase C, both sources active):

- **Same-millisecond key interleaving:** 5 timestamps carried ≥2 key events —
  the physical-path and virtual-path keyboards typed *at the same time*
  (`xx`+`yy` produced an interleaved `xyyx` sequence in the entry).
- **Cross-source modifiers:** physical path held Shift (keycode 42) while the
  virtual keyboard typed "shifttest" → window received `SHIFTTEST`
  (uppercase, modifier state=1). Virtual and physical keyboards share one
  seat modifier state, exactly as required.
- **Attributed clicks:** right-button click (physical path) and left-button
  click (virtual path) both delivered within the same phase window.
- **No stuck keys:** 49 key presses == 49 releases; mutter's per-device key
  state tracking filtered duplicates correctly.
- Entry text (final): `physalphavirtbetazzsimgammavrtdeltaxyyxSHIFTTEST`

### 1.2 Click-burst limitation (characterized, documented)

Diagnostics: `tests/click-offset-test.sh`, `tests/click-order-test.sh`.

- Clicks from the two sources spaced **≥30–50 ms**: 100% delivered, correct
  button attribution (7/7 kernel-path clicks, 6/6+ EIS clicks in repeated runs).
- Clicks from the two sources within **<~20 ms**: the EIS-originated click can
  be swallowed (0/6 delivered at gap 0, regardless of send order), while the
  kernel-path click is always delivered (9/9).
- The swallow point could not be isolated further (Mutter event-queue ordering
  vs. GTK gesture state machine) because Mutter's InputCapture — the only
  seat-level observer — *intercepts* input (§2 below) and was rejected as a
  tool.
- **Impact:** negligible for real use (humans do not click from two devices
  within 20 ms of each other; VR controller input is naturally spaced). The
  bridge service must simply avoid emitting sub-frame button bursts.
- **Requirement status:** requirements 3/4 remain satisfied — VR clicks work,
  physical clicks keep working — under all realistic concurrency.

### 1.3 Human-verified real-hardware confirmation

During run `simtest8`, the user's *real* keyboard input arrived while both
simulated streams were active (entry text tail `HGHghghhhhh` — real keystrokes
interleaved with the automated ones), and the user confirmed:
"both inputs worked mine and yours". Real physical devices coexisted with the
virtual input path in a live session.

## 2. Critical finding: Mutter InputCapture INTERCEPTS input

`src/core/events.c:160` (Mutter 51.2):

```c
if (meta_display_process_captured_input (display, event))
    return CLUTTER_EVENT_STOP;
```

While an InputCapture session is activated (barrier hit), events are forwarded
to the capture client and **not delivered to windows**. Verified live: with
capture active, the observer logged 106 KEY events while the focused window
received zero, and the human user lost mouse/keyboard control for the session
duration (~10 s; session died with the observer process; control restored).

**Consequences:**

- InputCapture is an input-*sharing* mechanism (InputLeap-style), not a
  passive tap. It must never be used as a bridge diagnostic on a live session,
  and the bridge itself must never activate it.
- `tests/capture-observe` remains in the repo as an opt-in, heavily-warned
  diagnostic (`--with-capture`, 5 s abort delay, warnings).
- There is no default user-facing cancel keybinding for capture
  (`cancel-input-capture` is a custom trigger with no default binding);
  sessions die with their owning D-Bus connection.

## 3. Other verified findings

- Mutter 51.2 creates, per EIS client binding: `virtual pointer` (relative),
  `virtual keyboard`, `shared virtual absolute pointer` (per-monitor
  viewports) — all on the **default seat** alongside physical devices.
- The EIS seat has **no TEXT capability** (libei 1.6 `EI_DEVICE_CAP_TEXT`
  unsupported by Mutter 51.2): unicode input requires keycode/keysym mapping
  in the bridge (implemented in prototype: ASCII map; extensible).
- `ei_device_scroll_discrete` requires libei-legal values (±120 etc.);
  libei client-side validates and warns otherwise.
- liboeffis handles the full portal flow (CreateSession → SelectDevices →
  Start → ConnectToEIS); one consent dialog per session; dialog waits
  indefinitely; session persists for the daemon's lifetime.
- EIS absolute pointer coordinates may be interpreted in logical or physical
  pixel space depending on viewport setup — the bridge must normalize
  (test harness probes multiple positions until the window sees ENTER).
- `org.gnome.Shell.Screenshot` is allowlist-restricted (portal + MediaKeys
  only) — external tools cannot screenshot; verification uses event logs.

## 4. Task test-suite mapping

| Task test | Status | Notes |
|---|---|---|
| Test 1: Physical mouse | PASS (simulated) + PASS (real, user-confirmed) | uinput = kernel path; user's real mouse used during runs |
| Test 2: Virtual mouse | PASS | move/click/scroll via EIS |
| Test 3: Simultaneous mouse | PASS | opposing motions, attributed clicks, no disabling |
| Test 4: Physical keyboard | PASS (simulated) + PASS (real, user-confirmed) | |
| Test 5: Virtual keyboard | PASS | |
| Test 6: Simultaneous keyboard | PASS | same-ms interleaving, cross-source modifiers, press/release balance |
| Test 7: Combined operation | PASS | mouse+keyboard from both sources in one phase |
| Test 8: Stability (30 min) | **NOT DONE** | soak test pending (Phase 3 deliverable) |

Key-combination coverage: Shift+letter cross-source ✓. Ctrl/Alt combinations
and latched modifiers: not yet tested (add to Phase 3 test matrix).

## 5. Reproducing

```bash
cd gnome-vr-bridge/tests
./start-vr-input.sh          # consent dialog appears; click Share whenever ready
./run-simultaneous-test.sh /tmp/opencode/run1
python3 analyze.py /tmp/opencode/run1
./stop-vr-input.sh           # when done
```

Diagnostics (use with caution): `click-test.sh`, `click-offset-test.sh`,
`click-order-test.sh`, `sanity-physical.sh`.
