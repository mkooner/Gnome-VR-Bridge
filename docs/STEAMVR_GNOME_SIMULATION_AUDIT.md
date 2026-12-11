# Simulation Logic Audit — does the mock runtime simulate the CORRECT behavior?

Date: 2026-12-10 · Scope: `tests/mock-vrclient/` + `tests/run-vr-simulation.sh`
+ `tests/vr-sim-analysis.py` · Trigger: self-audit request after the first
ALWAYS-IN-SYNC verdict.

**Verdict: the simulation now simulates the correct behavior.** The audit
found and fixed four defects in the simulation/analysis code itself (two in
the mock, two in the analysis) — including one real fidelity bug (button
conflation) that had made the first run's click evidence wrong. The list of
remaining fidelity gaps (mock simplifications that are acceptable for this
test's purpose) is at the end, stated honestly.

## 1. What the simulation claims to prove

That the GNOME pointer is *continuously* at the coordinates the VR
controller's aim maps to — same source pose, same mapping, no
divergence/drift/stall — through the REAL forwarder live loop, REAL daemon,
REAL EIS/Mutter.

## 2. Fidelity analysis — every mock element vs. reality

| Mock element | Reality it mirrors | Grounding (not circular) |
|---|---|---|
| `VRClientCoreFactory` + IVRClientCore vtable | The real loader contract | `openvr_api_public.cpp:111-170` (vendored in openvr_sys): dlopen `<runtime>/bin/linux64/vrclient.so`, `VRClientCoreFactory(IVRClientCore_003)`, vtable order Init/Cleanup/IsInterfaceVersionValid/GetGenericInterface/BIsHmdPresent/… |
| `VR_OVERRIDE` runtime-path hook | How the real runtime path is found | `vrpathregistry_public.h:8` (`k_pchRuntimeOverrideVar = "VR_OVERRIDE"`), `GetPaths` env override |
| Interface versions `IVRSystem_026` / `IVRInput_011` | What the crate requests | Read from the same pinned `openvr_sys` constants the forwarder compiled against — not hardcoded guesses |
| Pose array (64 entries), `eTrackingResult=200`, valid+connected for 0..3 | Real runtime pose feed | openvr.h struct layout from the same bindings; 200=Running_OK per the forwarder's `trk_short` mapping; real sessions show exactly these values when tracking |
| Root poses built by inverting the 39.4° aim tilt | Real driver reports ROOT; aim = root·X-rot(−39.4°) | `pssense_driver.c` `T_steamvrroot_xraim` (driver source); direction empirically confirmed by the 17:56 session data (logged root-fwd elevations +21…+56° imply horizontal aims under −39.4°, absurd under +39.4°). Round-trip pinned by mock unit test `root_matrices_carry_the_scripted_aim` |
| Action handles/paths (`/actions/main/in/*`, `/user/hand/*`) | Real manifest + per-hand sources | The forwarder's own manifest/binding strings (actions.rs) — the mock answers exactly the names the forwarder requests |
| `trigger_r` analog ← R2; `click_r`/`click_l` digital ← R1/L1 | Real bindings | `BINDINGS_PSVR2` (actions.rs:97-124): r2→trigger_r(pull), r1→click_r(click), l1→click_l. **The first mock version violated this — see §4.2** |
| Tap → `button down/up` primitives (not atomic click) | Real button architecture | forward.rs TriggerState docs + `to_legacy_state` (axis[1].x = trigger); daemon `stats.buttons` counts the primitives, `stats.clicks` the atomic grip clicks |
| Screen 3072×1728 logical | Real screen | Read from the REAL daemon status by the real forwarder (log: `screen 3072x1728 logical`) |
| EMA α=0.35, deadband 1.5px, cone ±40° | Real forwarder config | The real binary's own `LaserCfg::default()` — the simulation exercises them, it does not reimplement them |

## 3. Circularity analysis — what actually proves what

The audit's central question: could the simulation pass while the real
pipeline is broken?

1. **The pointer-landing proof is composite, not circular.** The analysis's
   `expected()` computes positions from the scripted AIM + the screen's
   angular map only — it knows nothing about the mock's root-pose
   construction. The pointer physically landing there (holds ≤ 1.0 px)
   proves the COMPOSITE chain *mock root construction → forwarder
   `aim_forward` + `raw_hit` → serialization → daemon → Mutter → pointer*
   implements `map(aim)`. If the forwarder's aim handling differed from the
   mock's inversion by any amount, the pointer would land elsewhere.
2. **The mapping formula is anchored to Mutter's observable behavior, not
   to itself.** The exclusive clamp bound (y≥1728 discarded, ≤1727.9
   applied) was mapped empirically against the real pointer (reset-to-center
   boundary probes), and the simulation's edge holds land at y=0 / y=1727 /
   x=0 / x=3071 — the real boundaries. A formula bug shared by mock and
   analysis would have to coincidentally match Mutter's measured behavior.
   (Precedent: this exact mechanism caught the inclusive-clamp bug.)
3. **The 39.4° tilt convention is NOT proven by the simulation** — the mock
   bakes in the same convention the forwarder uses. Its correctness rests
   on independent evidence: the driver source (`T_steamvrroot_xraim`) and
   the 17:56 session's logged vectors (physical plausibility check in the
   Y-axis audit §1). The simulation proves the chain is *consistent* with
   that convention; a live session is the only proof of the convention
   itself against the real controller.
4. **The mirror risk (mock `aim_deg` vs analysis `aim_deg`) is pinned** by
   mock unit test `aim_phases_pinned` (14 phase points + trigger window +
   grip-never-pressed), and the analysis re-derives positions from first
   principles in python (independent implementation, same author — the
   edge anchoring in point 2 is what makes this non-vacuous).
5. **The live-loop evidence is independent of the sampler**: beats in the
   forwarder's own log show `laser=` y varying 860..1432, `ser==sent`,
   `dmov` tracking, role re-resolve 2→3, zero warnings — the forwarder's
   self-report, not the harness's.

## 4. Defects the audit found in the simulation/analysis code (all fixed)

### 4.1 Mock: C++ vtable ABI (segfault) — fixed earlier same day
C++ virtual calls pass `this` in rdi and dereference twice
(obj → vptr → fn). The first mock stored fn pointers directly in the
"object": the call jumped into `core_init`'s code bytes → SIGSEGV in the
forwarder. Fixed: `ClientObj { vptr: &VT }` + typed vtable struct; all
seven vtable fns declare `_this`. (gdb backtrace + disassembly:
`mov (%rdi),%rax; call *(%rax)`.)

### 4.2 Mock: button conflation (REAL fidelity bug — found by this audit)
The first mock fired the digital `click_r`/`click_l` actions from the
trigger pulse. The real bindings source them from **R1/L1 grips**, not the
trigger (actions.rs:111-124). Consequence: the first simulation's "+2
clicks" was two atomic RIGHT-clicks (click_r + click_l via Grip bit 2) —
the R2 analog tap had contributed nothing visible, because taps travel as
`button down/up` primitives (`stats.buttons`), not atomic clicks
(`stats.clicks`). Fixed: mock digital actions follow separate `grip_r`/
`grip_l` scripts (never pressed in the session); the analysis now asserts
the EXACT signature: **`stats.buttons` +2 (tap press+release), `stats.clicks`
+0** — a check that fails on any button conflation in either direction.

### 4.3 Analysis: wrong counter for the tap path
The first audit measured `stats.clicks` for the trigger pulse — the wrong
counter for taps (they are held-button primitives). Fixed in 4.2's rewrite;
the daemon already counted both (`stats.buttons` exists, eis.rs:476/487).

### 4.4 Analysis: zero-width hold windows
`a + 0.7 <= t <= b` was applied to hold windows that were already the
post-convergence slice → six empty windows ("NO SAMPLES"). Fixed: windows
used as written. (This made the first full run report 6 spurious FAILs.)

### 4.5 Script: 18° phase step at t=16 (documented, not a defect)
The continuity test caught that the circle phase starts at pitch +18° while
the vertical sweep ends at 0°. Kept as an intentional repositioning step:
real hands move quickly between gestures, the EMA glides it, and the stall
check (divergence > 120 px for ≥ 1.5 s) covers every glide. The test now
asserts continuity exactly where the script promises it (t=4, 10).

## 5. Remaining fidelity gaps (honest list)

| Gap | Impact | Covered elsewhere? |
|---|---|---|
| Static head pose | Yaw-latch re-acquisition under head rotation not exercised in-sim | 17:56 session exercised real head motion + latch; latch unit-tested |
| Tracking always `Running_OK` | Tracking-degradation paths (fallback/out-of-range gates, warnings) not exercised in-sim | Session logs showed the gates/warnings firing correctly on real degradation |
| No event stream (`evd=0` by design) | Study-event path idle in-sim | Session logs exercised it (227k-event flood handling, rate limiting) |
| Action values not per-hand (mock ignores restrict) | Multi-hand action scenarios (e.g., L2 while R points) not exercised | Per-hand restrict is the forwarder's read-side logic (unit-covered); laser path uses pose only |
| No real SteamVR runtime | Binding cache, action-set activation nuances, real binding load events | Only a live session can cover; bindings' `controller_type` regression-tested |
| ~20 px deviation during fast motion | EMA smoothing lag by design (α=0.35) | Holds converge ≤ 1.0 px; lag budget scales with speed in the audit |
| Click POSITION not re-verified in-sim | The in-sim click check verifies delivery/signature | `run-laser-e2e.sh --click` verifies click-at-position (daemon counter + pointer readback) |

## 6. Current state (post-audit run)

`bash tests/run-vr-simulation.sh` — all checks PASS:

- 8/8 hold convergences ≤ 1.0 px (center, 2 diagonals, 2 edges, 2 cone
  clamps, recovery)
- Sweeps: horizontal 24.5 px @ 835 px/s, vertical 19.6 px @ 668 px/s,
  circle 18.7 px — all within EMA-lag budgets, full ranges
- No stall window; drift converges (12.0 → 1.0 px median)
- Button signature exact: `stats.buttons` +2, `stats.clicks` +0
- Live-loop beats: `laser=` y 860..1432, x 1022..3071; `ser==sent`;
  role re-resolve 2→3; zero warnings
- Mock unit tests 2/2 (phase pinning + aim round-trip)
- Sample coverage: 180 samples in-window, max gap 0.21 s, all 11 phase
  windows ≥ 3 samples

**Conclusion:** the simulation exercises the real code path with a
faithful scripted input, its expectations are anchored to measured Mutter
behavior rather than to itself, and the audit's four findings are fixed.
The simulation simulates the correct behavior; the only unverifiable-by-
simulation layer remains the physical one (real SteamVR runtime + real
Sense controllers), per the Y-axis audit §9.