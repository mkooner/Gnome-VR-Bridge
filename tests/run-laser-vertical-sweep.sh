#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-only
# run-laser-vertical-sweep.sh — effect-level proof that the Y axis moves
# across the WHOLE desktop through the real pipeline, without VR.
#
# Chain proven at every point:
#   synthetic AIM direction (original VR vertical coordinate)
#   → REAL laser math (vr-forward laser-test, aim-axis corrected)
#   → abs serialization ("abs x y") → live daemon → EIS → Mutter
#   → GNOME pointer (read back via the extension diagnostics D-Bus,
#     logical/stage px — the daemon's abs space, verified 1:1 against
#     global.get_pointer()).
#
# Checks (tolerance 25 px logical):
#   1. per point: pointer == laser-test HIT            (transport stages)
#      pointer == independently recomputed angular map (the math itself)
#   2. vertical sweep pitch +35°..−35°: pointer y tracks the sweep,
#      strictly increasing, covering top edge → bottom edge; the clamp
#      cases land exactly on the boundaries (0 and screen height).
#   3. X preserved: the diagonal cases move x the right way by >500 px.
#
# Usage: bash tests/run-laser-vertical-sweep.sh
# Note: the pointer is SHARED — keep hands off the physical mouse while
# this runs (a mouse move would override the test position).
set -u
cd "$(dirname "$0")/.."

BIN="${VR_FORWARD:-$HOME/.local/share/gnome-shell/extensions/gnome-vr-bridge@localhost/bin/vr-forward}"
[ -x "$BIN" ] || { echo "FAIL: vr-forward not found at $BIN"; exit 1; }

TSV=$(mktemp /tmp/opencode/sweep-XXXXXX.tsv)
trap 'rm -f "$TSV"' EXIT

echo "=== vertical sweep through the real pipeline (no VR) ==="

# "yaw pitch label" — vertical sweep first (top-clamp → bottom-clamp),
# then two diagonals re-verifying X alongside Y.
CASES=(
  "0 35 top-clamp"
  "0 20 upper"
  "0 10 upper-middle"
  "0 0 center"
  "0 -10 lower-middle"
  "0 -20 lower"
  "0 -35 bottom-clamp"
  "-20 10 diagonal-up-left"
  "20 -10 diagonal-down-right"
)

for c in "${CASES[@]}"; do
  read -r yaw pitch label <<<"$c"
  OUT=$(timeout 30 "$BIN" laser-test --aim-yaw "$yaw" --aim-pitch "$pitch" 2>&1)
  if ! grep -q 'LASER-TEST OK' <<<"$OUT"; then
    echo "FAIL: laser-test ($yaw,$pitch) did not complete:"; echo "$OUT"; exit 1
  fi
  HIT=$(grep -oE 'HIT x=[0-9.]+ y=[0-9.]+' <<<"$OUT" | head -1)
  SCREEN=$(grep -oE 'screen=[0-9]+x[0-9]+' <<<"$OUT" | head -1 | cut -d= -f2)
  hx=$(sed 's/HIT x=\([0-9.]*\) y=.*/\1/' <<<"$HIT")
  hy=$(sed 's/.*y=\([0-9.]*\)/\1/' <<<"$HIT")
  POS=$(timeout 8 gdbus call --session --dest io.github.gnomevrbridge.Shell \
        --object-path /io/github/gnomevrbridge/Shell \
        --method io.github.gnomevrbridge.ShellDiagnostics.GetPointerPosition 2>/dev/null)
  px=$(sed 's/[() ]//g; s/,.*//' <<<"$POS")
  py=$(sed 's/[() ]//g; s/.*,//' <<<"$POS")
  if [ -z "$px" ] || [ -z "$py" ]; then
    echo "FAIL: pointer read failed: '$POS'"; exit 1
  fi
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
    "$yaw" "$pitch" "$label" "$hx" "$hy" "$SCREEN" "$px" "$py" >>"$TSV"
  printf '  %-22s aim=(%s,%s)  hit=(%s,%s)  pointer=(%s,%s)\n' \
    "$label" "$yaw" "$pitch" "$hx" "$hy" "$px" "$py"
done

python3 - "$TSV" <<'PY'
import sys, math

TOL = 25.0
rows = []
with open(sys.argv[1]) as f:
    for line in f:
        p = line.rstrip('\n').split('\t')
        rows.append(dict(yaw=float(p[0]), pitch=float(p[1]), label=p[2],
                         hx=float(p[3]), hy=float(p[4]),
                         w=float(p[5].split('x')[0]), h=float(p[5].split('x')[1]),
                         px=float(p[6]), py=float(p[7])))

def expected(r):
    """Independent re-derivation of the angular map (first principles)."""
    y_, p_ = math.radians(r['yaw']), math.radians(r['pitch'])
    aim = (math.sin(y_) * math.cos(p_), math.sin(p_),
           -math.cos(y_) * math.cos(p_))
    dn = -aim[2]                       # head faces -Z → n = (0,0,-1)
    tc = math.tan(math.radians(40.0))  # cone half-width
    tcv = tc * (r['h'] / r['w'])       # vertical cone follows the aspect
    su, sv = aim[0] / dn, aim[1] / dn
    x = (su / tc * 0.5 + 0.5) * r['w']
    y = (0.5 - sv / tcv * 0.5) * r['h']
    # Valid absolute range is [0, W) x [0, H): Mutter discards events at
    # exactly W/H (boundary mapped 2026-12-10), so clamp exclusive.
    return min(max(x, 0.0), r['w'] - 1), min(max(y, 0.0), r['h'] - 1)

fails = 0
print(f"{'case':<22}{'hit':>16}{'pointer':>16}{'expected':>16}  verdict")
for r in rows:
    ex, ey = expected(r)
    d_hit = (abs(r['px'] - r['hx']), abs(r['py'] - r['hy']))   # transport
    d_exp = (abs(r['px'] - ex), abs(r['py'] - ey))             # math
    ok = all(d <= TOL for d in d_hit + d_exp)
    fails += 0 if ok else 1
    print(f"{r['label']:<22}({r['hx']:>6.0f},{r['hy']:>6.0f})"
          f"({r['px']:>6.0f},{r['py']:>6.0f})"
          f"({ex:>6.0f},{ey:>6.0f})  {'PASS' if ok else 'FAIL'}"
          f"  d_hit=({d_hit[0]:.1f},{d_hit[1]:.1f}) d_exp=({d_exp[0]:.1f},{d_exp[1]:.1f})")

vert = rows[:7]
# 2. vertical sweep: y strictly increases top→bottom, real steps, edge clamps
steps = [vert[i + 1]['hy'] - vert[i]['hy'] for i in range(6)]
mono = all(s > 100.0 for s in steps)
top_clamp = vert[0]['hy'] <= 1.0
bot_clamp = vert[6]['hy'] >= vert[6]['h'] - 1.0
print(f"\nvertical sweep: y steps top→bottom = {[f'{s:.0f}' for s in steps]}")
print(f"  strictly increasing with >100px steps: {'PASS' if mono else 'FAIL'}")
print(f"  top edge reached (aim +35° → y=0):     {'PASS' if top_clamp else 'FAIL'}")
print(f"  bottom edge reached (aim −35° → y=H):  {'PASS' if bot_clamp else 'FAIL'}")
fails += (0 if mono else 1) + (0 if top_clamp else 1) + (0 if bot_clamp else 1)

# 3. X preserved: diagonals move x the right way, >500px from center
center = next(r for r in rows if r['label'] == 'center')
dl, dr = rows[7], rows[8]
x_left = center['hx'] - dl['hx'] > 500.0
x_right = dr['hx'] - center['hx'] > 500.0
diag = (dl['hy'] < center['hy'] - 100.0 and dr['hy'] > center['hy'] + 100.0)
print(f"  X preserved (diagonals ±>500px):       "
      f"{'PASS' if x_left and x_right else 'FAIL'}")
print(f"  diagonals move Y too (both axes):      {'PASS' if diag else 'FAIL'}")
fails += (0 if x_left and x_right else 1) + (0 if diag else 1)

print("\n=== VERDICT:", "VERTICAL SWEEP PROVEN (effect-level) ===" if fails == 0
      else f"FAIL ({fails} check(s) failed)", "===")
sys.exit(1 if fails else 0)
PY