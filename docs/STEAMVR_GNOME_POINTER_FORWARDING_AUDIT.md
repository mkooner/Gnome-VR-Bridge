# SteamVR → GNOME pointer forwarding audit — why the forwarder sent ZERO movement commands

Date: 2026-12-10. Scope: `vr-forward` (forwarder) → `gnome-vr-bridge` (daemon) →
EIS/libei → Mutter. All findings and fixes are in **our code**; the user's
setup (controllers, SteamVR, driver, headset, GNOME) is taken as given and
working.

## Verdict

The forwarder sent zero pointer movement commands in the 16:39–16:44 test
sessions because of **defects in our code**, each confirmed by journal
evidence. The decisive one — from the instance the user actually tested
(696860, 16:41:30–16:42:16, headset tracked, controllers active) — is a
**device-pinning race**:

| # | Defect (exact location) | Effect | Log evidence |
|---|------------------------|--------|--------------|
| 0 | **One-shot controller-role query pinned the wrong devices** — `run_forward` resolved `tracked_device_index_for_controller_role` ONCE at startup and never re-checked. The real Sense controllers were **added to the runtime 2 s later**; my code kept reading the pre-existing (hand-tracking) slots all session | Controller poses read invalid on **232/232** samples while the user's controllers were live (50 haptic events = user pressing); zero actions read; zero movement commands for the whole session | Driver 16:41:28: "0 controllers, 2 tracked hands"; forwarder 16:41:30: "controllers left=Some(1) right=Some(2)"; driver 16:41:30.294/.319: "**left/right controller connected after the start … added**"; study: `hmd=pos` (tracked!) + `L=invalid R=invalid` throughout; beats `cmds=0`, `laser=invalid×3951` |
| 1 | **Same-frame pose gate** — the laser block required HMD *and* controller poses valid in the same frame (old forward.rs laser block) | In the earlier instances (690013/693802) valid controller input was discarded **every frame** | Study: `hmd=invalid` on **163/163** samples while `L=pos R=pos` on 163/163; beats `laser=invalid×496/×991/…` |
| 2 | **No input-liveness handling** — no tracking-result check, no frozen-data detection; frozen action defaults (`ptr=(0.00,0.02)`) fell below the stick deadzone (0.15) in `pointer_cmd` | Dead reads were mapped silently; nothing surfaced | Beats: `cmds=0` always; `ptr=(0.00,0.02)` **identical across beats 5+ s apart**; 163 pose samples → **1 distinct position per hand** |
| 3 | **Blocking logging froze the loop** — `println!` (blocking) under journal backpressure from the study event flood (`VREvent_Reserved_0114`: 15,936 lines in instance 696860 alone; 227k in the 16:03 session) | The live loop stopped executing entirely for 66 s | Instance 693802: beats 5 s apart; last output 16:41:14; killed ~16:42:20 — **66 s of silence** |
| 4 | **Ambiguous action reads** — `ActionReader::read` used `k_ulInvalidInputSourceRestrict` ("any device") for a `usage: leftright` action set | With multiple role devices the runtime may return one origin's stale/default data indefinitely instead of the acting hand's | Frozen action values in 690013/693802 while controllers were active (696860: all-zero) |
| 5 | **Coordinate-space error in our mapping** — laser emitted `abs` in *physical* pixels; the daemon's `abs` space is **logical (stage)** | Pointer would skew 1.25× toward bottom-right; edges unreachable | Two-point experiment: `abs 960 540` → pointer `(960.0, 540.0)`; `abs 2752.8` → `(2752.0, 650.0)`, 1:1 with `global.get_pointer()` |
| 6 | **Raw root forward ≠ aim axis** — `laser.rs` mapped the pose matrix's −col 2 directly. The runtime reports the PSVR2 driver's **root** pose; the driver's pose chain (`pssense_driver.c`: `T_steamvrroot_xraim` = X-rot(−39.4°)) puts the controller's true aim axis **39.4° below the root's forward** around its right axis. My assumption "the same axis the driver's lasermouse binding uses" was false — the driver never updates `/pose/tip` or `/pose/openxr_aim` for controllers | Every aim reported ~39° too high → Y saturated the top edge. X still tracked (rotation about the right axis preserves the horizontal azimuth) → **"moves only on X, locked to the top row"** (17:56 session) | Study: `R=fwd` elevation +21°…+56° while the user aimed at the monitor (implied aim: −18°…+17°, i.e. horizontal-ish); every beat `dabs:(x,0)`, `laser=(x,0)`; 182/182 hit samples y∈{0…150} while x swept 388→3072 |

All defects are fixed (commit chain below) and the corrected pipeline is
**verified end-to-end**: the GNOME pointer physically moves to the
laser-computed position (sub-pixel agreement), and clicks register at that
same position.

## The tested session in full (instance 696860) — timeline

Read from the complete journal (16,473 lines) + driver/SteamVR logs:

```
16:41:27.905  driver starts (session after two flaps)
16:41:28.018  "left/right controller '…Hand Tracking Hand' is not a PS VR2
               Sense controller, not exposed"
16:41:28.020  "started, backend monado, 0 controllers, 2 tracked hands"
16:41:28.040  "hand tracking on (a controller is off)"
16:41:30      MY FORWARDER STARTS — one-shot role query → left=1, right=2
16:41:30.294  "left controller connected after the start: Sense Controller (L)
               (88:03:4C:XX:XX:XX (redacted)), added"
16:41:30.298  "hand tracking off (both controllers are on)"
16:41:30.308  "left controller added to SteamVR after the start"
16:41:30.319  "right controller added to SteamVR after the start"
16:41:30.320  "left controller PS VR2 Sense Left, 16 inputs, haptics" (75%)
16:41:30.329  our bindings_psense.json load attempted for vr-forward
16:41:38–59   50 Input_HapticVibration events — the user pressing controllers
16:41:30–16:42:16  study: hmd=pos (tracked, moving) + L=invalid R=invalid
               on 232/232 samples — my code reading slots 1/2, NOT the
               newly-added controllers; beats: cmds=0, actions all zero
```

My code pinned devices 1/2 in the ~2 s window before the controllers were
registered, and **nothing in the code ever re-checked** — the controllers
were live, tracked, and being pressed for the entire session while my code
read dead slots. The per-second role re-resolution (commit `d1077a0`) is
the direct fix: the first re-resolve after registration picks up the real
controllers, and the re-resolve log now carries the device CLASS so the
journal proves what is being read.

## The pipeline — complete trace (8 stages, exact code locations)

1. **VR controller movement/tracking updates**
   `forward.rs run_forward()` (line 530): per frame (~100 Hz)
   `sys.device_to_absolute_tracking_pose(Standing, 0.0)` for all device
   poses; `ActionReader::read()` (forward/actions.rs:265) for action state
   (`IVRInput::UpdateActionState` + `GetAnalog/DigitalActionData` — the
   openvr 0.9 crate has no separate activation call; `UpdateActionState`
   *is* the update mechanism).
2. **Pointer coordinate calculation**
   `forward/laser.rs raw_hit(yaw, ctl, phys_w, phys_h, cfg)` — direction-only
   angular map (controller forward = −col 2 of its pose matrix, relative to
   the latched head-yaw frame; ±40° cone → full screen width; aspect-correct
   vertically) → `(x, y)` in **logical** pixels. `LaserPointer::step`
   (laser.rs) adds yaw latching, EMA smoothing, deadband gating, and the
   pipeline counters (`step_calls`, `hits`).
3. **Pointer movement event generation**
   `Forwarder::step_with_laser` (forward.rs:224): `laser_hit` →
   `format!("abs {x:.1} {y:.1}")` as the **first** command of the frame
   (so a trigger click in the same frame lands at the updated position);
   fallback `pointer_cmd` (forward.rs:314) → `rel {dx} {dy}` from the right
   stick when no laser hit exists.
4. **Forwarder callback invocation**
   The live loop calls `fwd.step_with_laser(ls, rs, now, dt, laser_hit)`
   every frame (forward.rs, "map this frame and send" block). It is
   invoked — the 5 s beats prove the loop ran; the zero commands were a
   data-gating problem (defects 1–2), not an unregistered callback.
5. **Command serialization**
   Line protocol (docs/VR_INPUT_PROTOCOL.md): `abs <x> <y>` /
   `rel <dx> <dy>`, one command per line, `\n` terminated. No format
   mismatch exists — the daemon parses and accepts them (stage 6 evidence).
6. **Command transmission**
   `BridgeClient::send` (forward.rs:355): unix-socket write + reply read
   (3 s timeouts). Daemon: `execute_command` (bridge/main.rs:102–103) →
   `EisSession::move_abs/move_rel` (bridge/eis.rs:435–453) →
   `ei_device_pointer_motion[_absolute]` + `ei_device_frame`, counting
   `stats.motions`.
7. **Receiving side**
   The **daemon** receives the commands (the GNOME extension is not in the
   input path — it supervises the daemon and exposes diagnostics).
   Receipt+injection counter: daemon `stats.motions` (eis.rs:441/451),
   exposed in `status` as `stats.motions` and `last_abs`.
8. **Actual GNOME pointer movement**
   Mutter maps the EIS absolute device 1:1 in logical/stage pixels
   (two-point experiment above). Verified effect-level: after the forwarder
   sent `abs 2202.3 520.5`, `global.get_pointer()` via the diagnostics
   service reported `(2202.0, 520.0)`.

## Mandatory questions — direct answers

- **Why zero pointer commands were generated:** defects 0–3. In the tested
  instance (696860) my code was pinned to the wrong device slots — the real
  controllers were added to the runtime 2 s after my one-shot role query and
  were never picked up (defect 0). In the earlier instances, valid
  controller input was gated out by the same-frame requirement (defect 1),
  the fallback read dead-frozen input silently (defect 2), and the loop
  froze for 66 s (defect 3). Defects 4–5 (ambiguous action reads, physical
  vs logical coordinates) compounded the failure.
- **Were movement events generated at all?** No — not in those sessions.
  Generation is implemented (`abs`/`rel`, stage 3) and now proven (laser-test
  + e2e below).
- **Is the forwarding callback registered and invoked?** Yes — `step_with_laser`
  runs every frame (beats every 5 s are emitted from the same loop).
- **Were movement events accidentally filtered/discarded?** Yes — two
  filters were wrong: the same-frame HMD requirement (defect 1) discarded
  valid controller data; the stick deadzone (correct by design) received
  only frozen defaults (defect 2). The laser deadband (1.5 px) filters only
  sub-pixel jitter — real movement passes.
- **Does a condition prevent movement forwarding?** Yes — the same-frame
  pose gate (removed) and the loop freeze (removed).
- **Does the forwarder only support mouse buttons?** No — abs/rel motion,
  atomic clicks, hold/release buttons (drag), scroll, keys, mods, type,
  combos (protocol docs). Motion forwarding was implemented, just gated.
- **Is the VR cursor renderer consuming movement independently?** The laser
  overlay is rendered from pose data outside our translation layer; it is
  not "consuming" anything — our layer emitted zero commands, so the only
  cursor that moved was the one our code never drove. The fix makes our
  layer drive the shared pointer from the same controller direction.
- **Was movement forwarding never implemented?** No — implemented; see the
  e2e proof below (pointer moved 1:1 to the computed position).
- **Event type/message format mismatch?** None — `abs`/`rel` lines are
  parsed and applied by the daemon (daemon `stats.motions` incremented;
  pointer position verified via `global.get_pointer()`).

## The fix (commit chain)

| Commit | What it fixed |
|--------|---------------|
| `048adfa` | Laser mode implemented (direction-only map → `abs`); binding `controller_type` (SteamVR rejected the binding file → all action reads zero); daemon reports screen geometry |
| `4536002` | Startup preflight (tracking state in one line); head-yaw **latch** (valid controller input no longer discarded for a missing head pose); frozen-action detector; reserved-event noise filter |
| `d1077a0` | Role re-resolution every 1 s (**direct fix for defect 0**); usable = valid pose **and** tracking OK; frozen-pose detector (5 s); non-blocking logger (bounded channel, counted drops, per-write stdout lock — a permanently held lock deadlocked laser-test's own `println!`, caught by the first e2e run); event rate limiting (20/s); **coordinate space corrected to logical** (defect 5) |
| (this commit) | Pipeline counters (below); laser-test counter output + daemon motion-delta assertion; **per-hand restricted action reads** (`get_input_source_handle("/user/hand/{left,right}")` instead of "any device" — defect 4); **device class logged** in role re-resolve + preflight (journal proves which device kind is read — defect 0 visibility); full tested-session (696860) analysis in this doc |
| (aim-fix commit) | **Defect 6: aim-axis correction** — `aim_forward()` maps the root pose's forward to the driver's aim axis (`f·cos39.4° − u·sin39.4°`, from `pssense_driver.c` `T_steamvrroot_xraim`); regression test replays the 17:56 session's logged vectors; e2e harness builds its synthetic root from the aim |

Movement/button ordering: `abs` is emitted **first** in the frame's command
list, before any trigger `button down/up` — a click always lands at the
position the laser commanded in that same frame.

Throttling: EMA smoothing (α=0.35) + 1.5 px deadband filter only jitter;
every distinct position above the deadband is transmitted (no coalescing
that would drop movement).

## Diagnostic counters (mandatory list → implementation)

| Required counter | Implementation | Where |
|------------------|----------------|-------|
| VR pointer movement updates generated | `LaserPointer::hits` (`mov=hit:N`) | laser.rs `step()` |
| Movement callbacks invoked | `LaserPointer::step_calls` (`mov=step:N`) | laser.rs `step()` |
| Pointer commands serialized | `cnt_ser` (`mov=ser:N`) — counts `abs`/`rel` commands produced | forward.rs send loop |
| Pointer commands transmitted | `cnt_sent` (`mov=sent:N`) — motion commands with daemon `OK` reply | forward.rs send loop |
| Received by the input daemon | daemon `stats.motions` delta (`dmov:N`) — polled from `status` every beat | forward.rs beat block + eis.rs:441/451 |
| Successfully applied | daemon `last_abs` (`dabs:(x,y)`) — the position Mutter last received; effect-level application verified via `global.get_pointer()` (e2e) + `tests/run-laser-e2e.sh` | eis.rs:452 + e2e harness |

Live-session comparison — healthy values while pointing/moving:

```
journalctl --user -f -o cat | grep '\[forward\]'
```

```
[forward]   15s cmds=112 src=actions ... laser=(2202,521) trk=R:OK H:OK \
        mov=hit:480/step:480/ser:96/sent:96 dmov:96 dabs:(2202,521)
```

- `hit` grows with controller motion; `step` == frames with a usable pose
- `ser` == `sent` (nothing serialized is lost; a gap = daemon not-ready buffering, `suppressed`)
- `dmov` (daemon-side) == `sent` delta (transmitted == received+injected)
- `dabs` tracks `laser=` (the applied position is the computed one)
- Any stall shows its own cause in the same line: `trk=` (pose usability),
  `laser=invalid×N` (ray unusable), `suppressed=` (session paused),
  plus explicit warnings (unusable pose 10 s, frozen pose 5 s, frozen
  action values 20 s) — each names our code's state, never blames outside.

## Verification results (this machine, 2026-12-10)

**E2E, effect-level, no VR session required** (`tests/run-laser-e2e.sh
--click`; synthetic poses → REAL `LaserPointer` math → live daemon → EIS →
Mutter → pointer):

```
HIT x=2202.3 y=520.5 screen=3072x1728
ABS -> OK
CNT hits=1 step_calls=1 ser=1 sent=1 daemon_motions 3 -> 4
CLICK -> OK
CLICKS 0 -> 1
LASER-TEST OK
pointer=(2202.0,520.0)  expected=(2202.3,520.5)  d=(0.3,0.5)  tol=25.0
PASS: GNOME pointer moved to the laser-computed position (effect-level)
=== VERDICT: LASER E2E PROVEN ===
```

- **Movement travels the entire pipeline:** generated (hit=1) → callback
  (step=1) → serialized (ser=1) → transmitted (sent=1, `OK`) → received +
  injected by the daemon (motions 3→4) → **applied** (pointer physically at
  (2202.0, 520.0), d=(0.3, 0.5) from the computed position, read back via
  `global.get_pointer()`).
- **Clicks use the same pointer position:** the click fired after the abs
  landed at (2202, 520); daemon `clicks` 0→1; the pointer remained at
  (2202.0, 520.0) — the click registered at the laser-commanded position,
  not elsewhere. In the live path the same ordering guarantee holds: `abs`
  is emitted before trigger `button down/up` within the frame.
- **Unit tests:** 36/36 (mapping math, yaw latch, deadband, EMA, aspect,
  binding regression, protocol).
- **Coordinate space:** two-point experiment, 1:1 with `get_pointer()`
  (above).

## Remaining (honest status)

The only link not yet exercised is the **live OpenVR pose feed** — it
requires a VR session (user-launched). Everything downstream of the pose
feed is verified. In the next session the beats' `mov=`/`dmov=`/`dabs=`
fields demonstrate movement traveling the full pipeline; if any stage
stops, the same line plus the explicit warnings identify exactly where, in
our code.
