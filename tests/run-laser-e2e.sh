#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-only
# run-laser-e2e.sh — effect-level proof of the laser pipeline WITHOUT VR.
#
# Chain proven: synthetic poses → REAL laser math (vr-forward laser-test)
#   → abs command → live daemon → EIS → Mutter → the GNOME pointer moves.
# Verification: the extension diagnostics D-Bus service (global.get_pointer,
# LOGICAL/stage px) must report the pointer at the laser-computed position
# (laser-test also works in logical px — the daemon's abs space, verified
# 1:1 against get_pointer by two-point experiment). Tolerance 25 px.
#
# Usage:  bash tests/run-laser-e2e.sh [--click]
#   --click  additionally fires one real click at the test position and
#            verifies the daemon's click counter incremented.
#
# Note: the pointer is SHARED — keep hands off the physical mouse while
# this runs (the test moves the pointer; a mouse move would override it).
set -u
cd "$(dirname "$0")/.."

BIN="${VR_FORWARD:-$HOME/.local/share/gnome-shell/extensions/gnome-vr-bridge@localhost/bin/vr-forward}"
[ -x "$BIN" ] || { echo "FAIL: vr-forward not found at $BIN"; exit 1; }

echo "=== 1. laser-test (real math → live daemon) ==="
OUT=$(timeout 30 "$BIN" laser-test "$@" 2>&1); RC=$?
echo "$OUT"
if [ $RC -ne 0 ]; then echo "FAIL: laser-test exited $RC"; exit 1; fi
echo "$OUT" | grep -q 'LASER-TEST OK' || { echo "FAIL: no LASER-TEST OK marker"; exit 1; }

HIT=$(echo "$OUT" | grep -oE 'HIT x=[0-9.]+ y=[0-9.]+' | head -1)
X=$(echo "$HIT" | sed 's/HIT x=\([0-9.]*\) y=.*/\1/')
Y=$(echo "$HIT" | sed 's/.*y=\([0-9.]*\)/\1/')
echo "=== 2. expected hit (logical px): ($X, $Y) ==="

echo "=== 3. reading actual pointer position (diagnostics D-Bus) ==="
POS=$(timeout 8 gdbus call --session --dest io.github.gnomevrbridge.Shell \
      --object-path /io/github/gnomevrbridge/Shell \
      --method io.github.gnomevrbridge.ShellDiagnostics.GetPointerPosition 2>/dev/null)
echo "pointer now: $POS"

python3 - "$X" "$Y" "$POS" <<'PY'
import sys, re
x, y = float(sys.argv[1]), float(sys.argv[2])
pos = sys.argv[3]
m = re.findall(r'-?[0-9]+\.?[0-9]*', pos)
if len(m) < 2:
    print("FAIL: could not read pointer position:", pos); sys.exit(1)
px, py = float(m[0]), float(m[1])
tol = 25.0  # logical px
dx, dy = abs(px - x), abs(py - y)
print(f"pointer=({px:.1f},{py:.1f})  expected=({x:.1f},{y:.1f})  d=({dx:.1f},{dy:.1f})  tol={tol}")
if dx <= tol and dy <= tol:
    print("PASS: GNOME pointer moved to the laser-computed position (effect-level)")
    sys.exit(0)
print("FAIL: pointer did not reach the expected position")
sys.exit(1)
PY
[ $? -eq 0 ] || exit 1

echo "=== VERDICT: LASER E2E PROVEN ==="
