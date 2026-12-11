# SteamVR → GNOME pointer forwarding audit — why the forwarder sent ZERO movement commands

Date: 2026-12-10. Scope: `vr-forward` (forwarder) → `gnome-vr-bridge` (daemon) →
EIS/libei → Mutter. All findings and fixes are in **our code**; the user's
setup (controllers, SteamVR, driver, headset, GNOME) is taken as given and
working.

## Verdict

The forwarder sent zero pointer movement commands in the 16:39–16:44 test
sessions because of **three defects in our code**, each confirmed by journal
evidence:

| # | Defect (exact location) | Effect | Log evidence |
|---|------------------------|--------|--------------|
| 1 | **Same-frame pose gate** — the laser block required HMD *and* controller poses valid in the same frame (`match (hm, cm) { (Some, Some) => step, _ => invalid }`, old forward.rs laser block) | Valid controller input discarded **every frame** — the mapping never generated a position | Study: `hmd=invalid` on **163/163** samples while `L=pos R=pos` on 163/163; beats `laser=invalid×496/×991/…` |
| 2 | **No input-liveness handling** — one-shot controller-role query, no tracking-result check, no frozen-data detection; frozen action defaults (`ptr=(0.00,0.02)`) fell below the stick deadzone (0.15) in `pointer_cmd` (forward.rs:314) | Stick fallback also generated nothing; dead reads were mapped silently | Beats: `cmds=0` always; `ptr=(0.00,0.02) scr=(0.03,0.05)` **identical across beats 5+ s apart**; 163 pose samples → **1 distinct position per hand** |
| 3 | **Blocking logging froze the loop** — `println!` (line-buffered, blocking) under journal backpressure from the study event flood (`VREvent_Reserved_0114`: 227k lines/session) | The live loop stopped executing entirely for 66 s | Instance 693802: beats are 5 s apart; last output 16:41:14; killed ~16:42:20 — **66 s of silence** |

Additionally, a **coordinate-space error in our mapping**: the laser emitted
`abs` in *physical* pixels, but the daemon's `abs` space is **logical (stage)
pixels** — proven 1:1 against `global.get_pointer()` by two-point experiment
(`abs 960 540` → pointer `(960.0, 540.0)`; `abs 2752.8 650.6` →
`(2752.0, 650.0)`, on 3840×2160 @ 1.25). With physical-space output the
pointer would have skewed 1.25× toward the bottom-right and edges would be
unreachable. (An earlier note claiming "abs = physical pixels" was wrong —
the app-matrix tests passed because they sent logical coordinates.)

All four are fixed (commit chain below) and the corrected pipeline is
**verified end-to-end**: the GNOME pointer physically moves to the
laser-computed position (sub-pixel agreement), and clicks register at that
same position.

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

- **Why zero pointer commands were generated:** defects 1–3 above. The
  generation path existed but every frame's candidate position was gated
  out (defect 1), the fallback input was dead-frozen (defect 2), and the
  loop was frozen for 66 s (defect 3).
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
| `d1077a0` | Role re-resolution every 1 s; usable = valid pose **and** tracking OK; frozen-pose detector (5 s); non-blocking logger (bounded channel, counted drops, per-write stdout lock — a permanently held lock deadlocked laser-test's own `println!`, caught by the first e2e run); event rate limiting (20/s); **coordinate space corrected to logical** |
| (this commit) | Pipeline counters (below); laser-test counter output + daemon motion-delta assertion |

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
