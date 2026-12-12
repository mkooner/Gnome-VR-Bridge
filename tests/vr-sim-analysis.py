#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""Continuous sync audit for the VR simulation (tests/run-vr-simulation.sh).

Objective: the GNOME pointer must ALWAYS be at the coordinates the VR
controller aim maps to — same source pose, same mapping, no divergence, no
drift, no stalls. Every sampled pointer position is compared against the
expected position for the scripted aim at that exact sim time.

Checks:
  1. hold convergence: at the end of every hold phase the pointer is within
     20 px of the expected coordinates (the "same location" requirement);
  2. motion tracking: during sweeps/circle the pointer follows within an
     EMA-lag budget and covers the expected range (no stuck/frozen pointer);
  3. no stall window: divergence never exceeds 120 px for >= 1.5 s
     (the original bug signature: pointer frozen while aim moves);
  4. no drift: second-half median divergence <= first-half + 20 px;
  5. click delivered: daemon click counter incremented during the trigger
     pulse; live-loop computed Y varied (beats' laser= y range);
  6. journal markers: preflight / LASER mode / INPUT CONFIRMED /
     role re-resolve (2->3) present; zero WARNING lines.
"""
import sys, math, re

T0_FILE, SAMPLES, LOG, CLICKS_BEFORE, BUTTONS_BEFORE, CLICKS_AFTER, BUTTONS_AFTER = sys.argv[1:8]

# ---- mirror of the mock's scripted aim (tests/mock-vrclient/src/sim.rs) ----
def aim_deg(t):
    tau = 2 * math.pi
    if t < 4: return (0, 0)
    if t < 10: return (25 * math.sin((t - 4) / 6 * tau), 0)
    if t < 16: return (0, 20 * math.sin((t - 10) / 6 * tau))
    if t < 22:
        u = (t - 16) / 6 * tau
        return (18 * math.sin(u), 18 * math.cos(u))
    if t < 24: return (-20, 15)
    if t < 26: return (20, -15)
    if t < 27.5: return (0, 24)
    if t < 29: return (0, -24)
    if t < 30.5: return (0, 50)
    if t < 32: return (0, -50)
    if t < 33.5: return (-45, 50)
    if t < 35: return (45, 50)
    if t < 36.5: return (-45, -50)
    if t < 38: return (45, -50)
    return (0, 0)

def expected(w, h, yaw_deg, pitch_deg):
    y_, p_ = math.radians(yaw_deg), math.radians(pitch_deg)
    aim = (math.sin(y_) * math.cos(p_), math.sin(p_), -math.cos(y_) * math.cos(p_))
    dn = -aim[2]
    if dn < 0.15:
        return None
    tc = math.tan(math.radians(40.0))
    tcv = tc * (h / w)
    su, sv = aim[0] / dn, aim[1] / dn
    x = (su / tc * 0.5 + 0.5) * w
    y = (0.5 - sv / tcv * 0.5) * h
    return (min(max(x, 0.0), w - 1), min(max(y, 0.0), h - 1))

# ---- inputs ----
t0 = float(open(T0_FILE).read().strip())
log = open(LOG, errors="replace").read()
m = re.search(r"screen (\d+)x(\d+) logical", log)
if not m:
    print("FAIL: could not find screen geometry in the forwarder log"); sys.exit(1)
W, H = float(m.group(1)), float(m.group(2))
samples = []
for line in open(SAMPLES):
    p = line.split()
    if len(p) >= 3:
        samples.append((float(p[0]) - t0, float(p[1]), float(p[2])))

HOLDS = [(1.0, 4.0, "center"), (23.3, 24.0, "diagonal upper-left"),
         (25.3, 26.0, "diagonal lower-right"), (26.8, 27.5, "near top edge"),
         (28.3, 29.0, "near bottom edge"), (29.8, 30.5, "true top edge (y=0)"),
         (31.3, 32.0, "true bottom edge (y=H-1)"), (32.8, 33.5, "corner UL (0,0)"),
         (34.3, 35.0, "corner UR (W-1,0)"), (35.8, 36.5, "corner LL (0,H-1)"),
         (37.3, 38.0, "corner LR (W-1,H-1)"), (41.0, 42.8, "center recovery")]
MOTION = [(4.0, 10.0, "horizontal sweep"), (10.0, 16.0, "vertical sweep"),
          (16.0, 22.0, "circle")]

fails = 0
print(f"screen {W:.0f}x{H:.0f} (logical) · {len(samples)} pointer samples\n")

# 1. hold convergence (the 'same location' requirement)
# (the hold windows below are already post-convergence: e.g. the diagonal
#  holds run 22–24 s / 24–26 s, checked over their last 0.7 s)
print("=== hold convergence (pointer == expected coordinates) ===")
for a, b, name in HOLDS:
    seg = [(t, px, py) for (t, px, py) in samples if a <= t <= b]
    if not seg:
        print(f"  {name:<26} NO SAMPLES — FAIL"); fails += 1; continue
    worst = 0.0
    for (t, px, py) in seg:
        e = expected(W, H, *aim_deg(t))
        worst = max(worst, math.hypot(px - e[0], py - e[1]))
    ok = worst <= 20.0
    fails += 0 if ok else 1
    print(f"  {name:<26} max dev {worst:6.1f} px  {'PASS' if ok else 'FAIL'}")

# 2. motion tracking + range coverage
print("\n=== motion tracking (sweeps / circle) ===")
for a, b, name in MOTION:
    seg = [(t, px, py) for (t, px, py) in samples if a <= t <= b]
    if len(seg) < 5:
        print(f"  {name:<26} NO SAMPLES — FAIL"); fails += 1; continue
    exp = [expected(W, H, *aim_deg(t)) for (t, _, _) in seg]
    dev = [math.hypot(px - e[0], py - e[1]) for (t, px, py), e in zip(seg, exp)]
    speed = max((abs(exp[i+1][0]-exp[i][0]) + abs(exp[i+1][1]-exp[i][1])) /
                max(seg[i+1][0]-seg[i][0], 1e-6) for i in range(len(seg)-1))
    budget = 20.0 + 0.08 * speed
    xs = [p[1] for p in seg]; ys = [p[2] for p in seg]
    exs = [e[0] for e in exp]; eys = [e[1] for e in exp]
    cover_x = (min(xs) <= min(exs) + 60) and (max(xs) >= max(exs) - 60)
    cover_y = (min(ys) <= min(eys) + 60) and (max(ys) >= max(eys) - 60)
    ok = max(dev) <= budget and cover_x and cover_y
    fails += 0 if ok else 1
    print(f"  {name:<26} max dev {max(dev):6.1f} px (budget {budget:5.1f}, "
          f"speed {speed:5.0f} px/s)  x-range {'ok' if cover_x else 'SHORT'}  "
          f"y-range {'ok' if cover_y else 'SHORT'}  {'PASS' if ok else 'FAIL'}")

# 3. no stall window (divergence > 120 px for >= 1.5 s) — the frozen-pointer signature
print("\n=== stall / drift ===")
stall = None
run = 0
for (t, px, py) in samples:
    if t < 0 or t > 42.8:
        continue
    e = expected(W, H, *aim_deg(t))
    d = math.hypot(px - e[0], py - e[1])
    run = run + 0.2 if d > 120.0 else 0
    if run >= 1.5:
        stall = t; break
if stall is None:
    print("  no stall window (divergence > 120 px never lasted 1.5 s)  PASS")
else:
    print(f"  STALL at t={stall:.1f}s — pointer frozen while aim moved  FAIL"); fails += 1

mid = [math.hypot(px - expected(W, H, *aim_deg(t))[0],
                  py - expected(W, H, *aim_deg(t))[1])
       for (t, px, py) in samples if 0 <= t <= 42.8]
if mid:
    half = mid[len(mid)//2:]
    med1 = sorted(mid[:len(mid)//2])[len(mid)//4]
    med2 = sorted(half)[len(half)//2]
    ok = med2 <= med1 + 20.0
    fails += 0 if ok else 1
    print(f"  drift: median dev 1st half {med1:5.1f} px, 2nd half {med2:5.1f} px  "
          f"{'PASS' if ok else 'FAIL'}")

# 5. click + live-loop Y variation
print("\n=== click + live-loop evidence ===")
try:
    d_clicks = int(CLICKS_AFTER) - int(CLICKS_BEFORE)
    d_buttons = int(BUTTONS_AFTER) - int(BUTTONS_BEFORE)
except ValueError:
    d_clicks = d_buttons = -1
# Exact button signature of the scripted session:
#   R2 analog tap (40.5-40.9 s) -> "button down left" + "button up left"
#   = held-button primitives -> stats.buttons +2 (tap = click at app level)
#   R1/L1 grips NOT pressed -> no atomic "click right" -> stats.clicks +0.
# Any other signature means button conflation (the first mock run fired
# click_r/click_l from the trigger pulse: +2 atomic clicks, +0 buttons).
ok = d_buttons == 2 and d_clicks == 0
fails += 0 if ok else 1
print(f"  daemon buttons (press+release) during trigger pulse: +{d_buttons} (expected 2)  "
      f"{'PASS' if d_buttons == 2 else 'FAIL'}")
print(f"  daemon atomic clicks (R1/L1 not pressed):            +{d_clicks} (expected 0)  "
      f"{'PASS' if d_clicks == 0 else 'FAIL'}")
ys = [int(v) for v in re.findall(r"laser=\(\d+,(\d+)\)", log)]
xs = [int(v) for v in re.findall(r"laser=\((\d+),\d+\)", log)]
ok = len(ys) >= 3 and (max(ys) - min(ys)) >= 200 and (max(xs) - min(xs)) >= 200
fails += 0 if ok else 1
print(f"  beats laser= y range {min(ys) if ys else '?'}..{max(ys) if ys else '?'} "
      f"x range {min(xs) if xs else '?'}..{max(xs) if xs else '?'}  "
      f"{'PASS (Y varied in the live loop)' if ok else 'FAIL'}")

# 6. journal markers
print("\n=== journal markers ===")
for pat, name in [(r"preflight:", "preflight"), (r"LASER mode:", "LASER mode"),
                  (r"INPUT CONFIRMED", "INPUT CONFIRMED"),
                  (r"roles re-resolved.*Some\(TrackedDeviceIndex\(2\)\).*->.*Some\(TrackedDeviceIndex\(3\)\)",
                   "role re-resolve 2->3")]:
    ok = re.search(pat, log) is not None
    fails += 0 if ok else 1
    print(f"  {name:<20} {'PASS' if ok else 'FAIL'}")
warns = re.findall(r"WARNING:.*", log)
ok = len(warns) == 0
fails += 0 if ok else 1
print(f"  WARNING lines: {len(warns)}  {'PASS' if ok else 'FAIL'}")
for wline in warns[:3]:
    print(f"    {wline[:140]}")

print("\n=== VERDICT:",
      "VR CONTROLLER AND GNOME POINTER ALWAYS IN SYNC (continuous audit)"
      if fails == 0 else f"FAIL ({fails} check(s))", "===")
sys.exit(1 if fails else 0)