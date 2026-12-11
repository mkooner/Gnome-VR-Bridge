# Y-Axis Fix Audit — GNOME pointer locked to the top row

Date: 2026-12-10 · Scope: VR laser → GNOME pointer, Y axis · Status: **fixed
at effect level (no-VR pipeline proven); live-VR confirmation pending a user
session** · Commits: `cd61cb5` (aim axis), this commit (clamp boundary +
sweep harness)

Symptom (user, 17:56 session): X-axis forwarding works; the GNOME cursor
never leaves the top row; vertical controller movement produces no vertical
pointer movement.

## 1. Exact root cause

**Two defects in our code**, both in the laser mapping
(`forwarder/src/forward/laser.rs`), both found by reading the full session
logs and the driver source — no external factor involved.

### Defect A — wrong axis mapped (the reported symptom): root forward ≠ aim axis

The pose OpenVR reports for the PSVR2 Sense controllers is the driver's
**root** pose. The driver's own pose chain
(`pssense_driver.c`: `T_steamvrroot_xraim` = X-rot(−39.4°)) places the
controller's true **aim** axis 39.4° *below* the root's forward, around the
root's right axis:

```
aim = forward·cos(39.4°) − up·sin(39.4°)
```

`raw_hit()` mapped the raw forward (−col 2) directly, so every aim was
reported ~39° too high. The user aimed at the monitor (true aim elevation
−18°…+17° per the session's logged poses); the mapped direction sat at
+21°…+56° — beyond the ±25.3° vertical cone — so the computed y clamped to
**0 on essentially every frame**. The pointer was told to sit at the top
row, and the daemon faithfully applied y=0.

Corroboration: the driver never updates `/pose/tip` or `/pose/openxr_aim`
for controllers (grep of the state tracker: only the hand-tracking path
does); my earlier assumption "the same axis the driver's lasermouse binding
uses" was false. The driver's LED/render-model frame (`T_steamvrroot_model`
= X-rot(−39°)) matches the aim frame within 0.4°, confirming the aim axis
is the physical pointing axis.

### Defect B — undeliverable clamp boundary (found by the new sweep harness)

The valid absolute-pointer range is **[0, W) × [0, H)** — Mutter applies
values below the max (truncating to W−1/H−1) but **discards** events at
exactly the max and above. Boundary mapped empirically (reset-to-center
before each jump, so clamped-vs-discarded is distinguishable):

```
y=1727.9 → applied at 1727      y=1728.0 → DISCARDED (pointer frozen)
x=3071.9 → applied at 3071      x=3072.0 → DISCARDED (pointer frozen)
```

`raw_hit()` clamped inclusively (`.clamp(0.0, phys_h)`), so any aim at or
beyond the bottom/right edge emitted exactly H (or W) — an undeliverable
coordinate. Mutter discarded it and the pointer **stayed at its previous
position**: the first sweep run showed `hit=(1536, 1728)` while the pointer
remained at the previous point (1530). This is a second, independent way
the Y axis could "stop moving" (at the bottom edge), and it would have
frozen the pointer for every edge aim after the Defect A fix.

## 2. Function/code responsible

| Defect | Location | Responsible code |
|--------|----------|------------------|
| A | `forwarder/src/forward/laser.rs` | `raw_hit()` used `basis(ctl).2` (raw root forward) as the pointing direction |
| B | `forwarder/src/forward/laser.rs` | `raw_hit()` clamp: `x.clamp(0.0, phys_w)`, `y.clamp(0.0, phys_h)` — inclusive of the discarded max |

## 3. Why X worked while Y did not

Defect A's correction is a rotation **around the controller's right axis**.
A rotation about that axis leaves the horizontal azimuth of the direction
unchanged while tilting its elevation by 39.4°. The horizontal mapping
(`su = aim·r / aim·n`) therefore received the correct azimuth all along —
X tracked the controller — while the vertical mapping (`sv = aim·y / aim·n`)
received an elevation ~39° above the true aim, saturating the top clamp on
every frame. The asymmetry in the symptom is exactly the asymmetry of the
defect. (Defect B affects the right edge identically to the bottom edge —
same exclusive-boundary rule, mapped and fixed for both axes.)

## 4. Files and functions modified

- `forwarder/src/forward/laser.rs`
  - `PSVR2_AIM_TILT_DEG = 39.4` (driver chain value, documented)
  - **new** `aim_forward(ctl) -> (f32,f32,f32)`: `f·cos(tilt) − u·sin(tilt)`
    from the pose basis
  - `raw_hit()` now maps `aim_forward(ctl)` instead of the raw forward
  - clamp changed to exclusive: `.clamp(0.0, phys_w - 1.0)` /
    `.clamp(0.0, phys_h - 1.0)`, with the boundary evidence in comments
  - tests: driver-chain identity + round-trip (`aim_tilt_matches_the_driver_chain`),
    session-replay regression (`session_replay_aim_fix_unlocks_vertical`),
    deliverability regression over 35 aim directions
    (`emitted_positions_are_always_deliverable`), bottom-clamp assertion
    updated to H−1
- `forwarder/src/forward.rs`
  - `run_laser_test()`: optional `--aim-yaw DEG --aim-pitch DEG` (default
    20/10 — e2e unchanged), prints `AIM yaw= pitch=` so the original VR
    vertical coordinate is in the log; synthetic pose built FROM the aim
    (root = aim rotated back by the tilt)
- `tests/run-laser-vertical-sweep.sh` (**new**): effect-level vertical
  sweep — 9 aim directions through the real binary → real daemon → Mutter,
  pointer read back per point via the diagnostics D-Bus; independent
  python re-derivation of the angular map; monotonicity, edge-clamp, and
  X-preservation checks
- `docs/STEAMVR_GNOME_POINTER_FORWARDING_AUDIT.md`: defect 6 added
- `AGENTS.md`: two new established facts (root ≠ aim; absolute range is
  exclusive of the max)

## 5. Before-and-after coordinate values

**Defect A — 17:56 session (before) vs same poses (after):**

| Logged R root-fwd (elevation) | User's true aim (elevation) | Mapped y (before) | Mapped y (after) |
|-------------------------------|------------------------------|-------------------|------------------|
| (0.120, 0.357, −0.926) → +21° | ≈ −18° (at monitor) | 150 → 0 (top clamp) | ≈1851 (lower-middle, logical) |
| (0.149, 0.827, −0.543) → +56° | ≈ +17° (upper monitor) | 0 (top clamp) | ≈384 (upper) |

Session beats before: `dabs:(x,0)` on every beat, `laser=(x,0)`; 182/182
hit samples y∈{0…150} while x swept 388→3072. The session-replay unit test
now asserts the corrected spread (y≈1851 vs y≈384 — Y moves).

**Defect B — sweep bottom-clamp case (before vs after this commit):**

| | computed hit | daemon | pointer |
|---|---|---|---|
| before | (1536.0, **1728.0**) | OK, motion counted | **(1536, 1530) — frozen at previous position** |
| after | (1536.0, **1727.0**) | OK | **(1536, 1727.0) — applied** |

## 6. How the corrected transformation works

1. **Aim axis**: `aim = f·cos(39.4°) − u·sin(39.4°)` from the root pose
   basis (f = −col 2, u = col 1) — the driver's `T_steamvrroot_xraim`
   composition expanded onto the basis vectors. Rotation about the right
   axis ⇒ azimuth (X) unchanged, elevation corrected by −39.4°.
2. **Angular map** (unchanged, now fed the aim): screen frame normal = head
   yaw (latched), `su = (aim·r)/dn`, `sv = aim·y/dn` (tangents of the
   pointing angles); ±40° horizontal cone → full width, vertical cone
   scaled by aspect (±25.3° for 16:9) → full height; origin top-left
   (y=0 top), matching GNOME's coordinate convention.
3. **Exclusive clamp**: output clamped to `[0, W−1] × [0, H−1]` — the
   largest deliverable coordinates (boundary mapped empirically, both
   axes). EMA smoothing interpolates between in-range hits, so every
   transmitted `abs` is deliverable.
4. **Transport** (unchanged, verified symmetric): `abs {x:.1} {y:.1}` →
   `Command::Abs(x, y)` (protocol.rs:48-50) → `move_abs(x, y)` →
   `ei_device_pointer_motion_absolute(d, x, y)` (eis.rs:445-453). X and Y
   have always traveled as one pair through every stage.

## 7. Phase 1 ten-stage trace — where Y existed (17:56 evidence)

| # | Stage | Y present? | Evidence |
|---|-------|-----------|----------|
| 1 | VR controller input acquisition | yes | study `R=fwd=(…,0.357,…)` — Y component live in every pose |
| 2 | VR pointer position calculation | **yes, wrong value** | `raw_hit` fed raw forward; computed y ≈ 0 (Defect A) |
| 3 | Coordinate normalization | yes | `sv = fwd.y/dn` — Y in the angular map |
| 4 | Screen coordinate transformation | yes | `y = (0.5 − sv/tan_cone_v·0.5)·phys_h` |
| 5 | Pointer movement event generation | yes | study `hit=(x,y)` showed y=150/106/24/10/0 — Y carried |
| 6 | Forwarder callback | yes | beats `mov=ser:N/sent:N` counted Y-bearing commands |
| 7 | Message serialization | yes | one format string `abs {x:.1} {y:.1}` — no per-axis path |
| 8 | Message transmission | yes | `sent` == `ser` on every beat |
| 9 | Daemon reception | yes | daemon `last_abs` = `dabs:(x,0)` — **Y=0 received** |
| 10 | Pointer application | yes (applied what it was told) | pointer sat at y=0 — the top row — because that was the computed value; boundary rule (Defect B) additionally discards y≥H |

Y never went missing in transport: stages 5–10 carried the computed value
faithfully (`dabs:(x,0)` proves the daemon received and applied y=0). The
value was wrong at stage 2 (Defect A), and stage 10's exclusive boundary
was violated by our clamp (Defect B). Phase 2 checklist: no hardcoded Y,
no missing field, no X-into-both-axes, no default overwrite, normalization/
height/scaling/origin all verified correct (logical space, 1:1 with
`global.get_pointer()`); the only clamp defect was inclusive-vs-exclusive.

## 8. Test results

### Effect-level, real pipeline, no VR (`tests/run-laser-vertical-sweep.sh`, this commit)

Each point: real binary (real math → real daemon → Mutter), pointer read
back via diagnostics D-Bus; tolerance 25 px; expected values also
re-derived independently in python.

| Test | Expected | Result |
|------|----------|--------|
| Aim +35° (top clamp) | pointer y=0 | **PASS** (hit 0.0, pointer 0.0) |
| Aim +20° | y≈198 | **PASS** (197, d=0.7) |
| Aim +10° | y≈541 | **PASS** (541, d=0.2) |
| Aim 0° (center) | y=864 | **PASS** (864, d=0.0) |
| Aim −10° | y≈1187 | **PASS** (1186, d=0.8) |
| Aim −20° | y≈1530 | **PASS** (1530, d=0.3) |
| Aim −35° (bottom clamp) | y=1727 (H−1) | **PASS** (1727, d=0.0) |
| Diagonal up-left (−20°, +10°) | x≈870 AND y≈521 | **PASS** (869, 520 — both axes moved) |
| Diagonal down-right (+20°, −10°) | x≈2202 AND y≈1208 | **PASS** (2202, 1207) |
| Y sweep monotonic, >100px steps | — | **PASS** (198/344/323/323/344/197) |
| X edges (probe) | x=0…3071.9 applied; 3072 discarded | **PASS** (boundary confirmed symmetric) |

### Unit tests: 39/39 PASS (incl. driver-chain identity, round-trip, session replay, deliverability over 35 directions).

### Click-position verification (`tests/run-laser-e2e.sh --click`): **PASS** — pointer moved to the computed position (2202.0, 520.0) vs (2202.3, 520.5), one real click fired there, daemon click counter incremented at that position.

## 9. Remaining — NOT VERIFIED (needs a live VR session; user launches SteamVR)

The no-VR proof covers stages 1–10 with synthetic poses through the real
binary and real daemon. **Section 10 (added later the same day) closed the
live-loop gap with a full-loop mock-runtime simulation**; what remains is
only the physical layer: the real SteamVR runtime + real PSVR2 controllers.

| Live test | Status |
|-----------|--------|
| Move left/right/up/down with the controller | **NOT VERIFIED** with real hardware (simulation: PASS; computation-level: PASS) |
| Diagonal movement, both axes simultaneously | **NOT VERIFIED** with real hardware (simulation: PASS) |
| Reach all four edges with the controller | **NOT VERIFIED** with real hardware (simulation incl. clamps: PASS) |
| Circles / rapid movement, no dropped coords | **NOT VERIFIED** with real hardware (simulation circle: PASS) |
| Click after movement lands at pointer | **NOT VERIFIED** with real hardware (e2e click-position: PASS; simulation click-delivery: PASS) |
| Physical mouse still controls the same pointer | **NOT VERIFIED** in VR session (shared-pointer architecture unchanged) |

What the next session's journal must show: beats with `laser=(x,y)` where
**y changes** with vertical controller movement, `dabs` tracking `laser=`,
and no `laser=(x,0)` saturation while aiming at the monitor. If any stage
misbehaves, the beat line + study pose lines pinpoint it in our code.

## 10. Full-loop simulation — mock OpenVR runtime (no SteamVR, no VR hardware)

`tests/run-vr-simulation.sh` + `tests/mock-vrclient/` + `tests/vr-sim-analysis.py`.

**Method.** The openvr_sys static loader inside the REAL vr-forward binary
dlopens `$VR_OVERRIDE/bin/linux64/vrclient.so` and calls
`VRClientCoreFactory` (openvr_api_public.cpp:111-170). The mock implements
exactly that contract — IVRClientCore + IVRSystem/IVRInput function tables
(ABI types from the same pinned openvr_sys 2.1.4) — serving a scripted
PSVR2-style session. Everything downstream is real: the real forwarder live
loop (roles, preflight, action reader, aim-corrected laser math,
serialization, socket), the real daemon, EIS, Mutter; the GNOME pointer is
sampled via the diagnostics D-Bus every 0.2 s and audited continuously
against the scripted aim (mirror implementation in the analysis).

**Scripted session (~36 s).** Center hold → horizontal sweep (±25°) →
vertical sweep (±20°) → circle (18°) → two diagonal holds → top/bottom edge
holds (±24°) → beyond-cone left/right clamps (±45°) → center recovery with
a trigger pulse (click). Right-controller role index flips 2→3 at t=3 s.
Root poses are built by inverting the driver's 39.4° aim tilt, so the
forwarder's `aim_forward` correction maps them to the intended screen
coordinates.

**Result — VERDICT: VR CONTROLLER AND GNOME POINTER ALWAYS IN SYNC**
(continuous audit, 197 pointer samples):

| Check | Result |
|-------|--------|
| Hold convergence (8 holds: center, 2 diagonals, 2 edges, 2 cone clamps, recovery) | **PASS** — max dev ≤ 1.0 px (pointer at the exact expected coordinates) |
| Horizontal sweep | **PASS** — max dev 22.5 px @ 835 px/s (EMA-lag budget 86.8), full x-range |
| Vertical sweep | **PASS** — max dev 20.7 px @ 668 px/s, full y-range |
| Circle | **PASS** — max dev 18.2 px, both axes |
| Stall window (divergence > 120 px ≥ 1.5 s — the frozen-pointer signature) | **PASS** — none |
| Drift (2nd-half vs 1st-half median dev) | **PASS** — 12.4 px → 1.0 px (converging) |
| Click during trigger pulse | **PASS** — exact signature: `stats.buttons` +2 (tap press+release), `stats.clicks` +0 (grips not pressed) — see the simulation audit §4.2 for the button-conflation bug this check caught |
| Live-loop Y variation (beats `laser=`) | **PASS** — y 861..1432, x 1021..3071 (the original bug: y constant 0) |
| Journal markers | preflight / LASER mode / INPUT CONFIRMED / role re-resolve 2→3 / zero WARNINGs — **all PASS** |

The residual ~20 px during fast motion is the EMA smoothing lag (α=0.35,
by design — jitter suppression); holds converge to ≤1 px, and the lag
budget scales with aim speed. The mock harness also proved the mock itself
twice over (a C++ vptr double-dereference bug in the first mock version
segfaulted the forwarder — fixed by the vtable layout; documented in the
mock's source comments as ABI lessons).