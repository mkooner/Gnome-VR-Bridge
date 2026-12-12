#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# order test: which click gets dropped at gap 0 — the second arrival, or EIS specifically?
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
OUT=/tmp/opencode/clickorder
rm -rf "$OUT"; mkdir -p "$OUT"
mkfifo "$OUT/sim.in"

pkill -9 -f 'test-targe[t].py' 2>/dev/null || true
sleep 0.5

python3 "$HERE/test-target.py" "$OUT/target.log" > "$OUT/target-stdout.log" 2>&1 &
TARGET=$!
sleep 2.5

GVRB_DIR=/tmp/opencode/gvrb
"$HERE/uinput-sim" --serve < "$OUT/sim.in" > "$OUT/sim.log" 2>&1 &
SIM=$!
exec 3> "$OUT/sim.in"

for i in $(seq 1 10); do grep -q "created gvrb-sim" "$OUT/sim.log" && break; sleep 0.5; done
for i in $(seq 1 60); do grep -q "device resumed.*virtual keyboard" "$GVRB_DIR/proto.log" && break; sleep 1; done

vsend() { echo "$1" > "$GVRB_DIR/proto.in"; }
psend() { echo "$1" >&3; }

vsend "abs 1536 864"; sleep 0.5

echo "--- A: sim FIRST (3 trials), gap 0"
for t in 1 2 3; do
	( psend "click 0x111 0"; vsend "click" ) & J=$!; wait $J; sleep 0.6
done

echo "--- B: EIS FIRST (3 trials), gap 0"
for t in 1 2 3; do
	( vsend "click"; psend "click 0x111 0" ) & J=$!; wait $J; sleep 0.6
done

echo "--- C: sim FIRST, gap 0.03 (3 trials)"
for t in 1 2 3; do
	( psend "click 0x111 0"; sleep 0.03; vsend "click" ) & J=$!; wait $J; sleep 0.6
done

kill -USR1 $TARGET; sleep 1
echo "=== CLICKs:"; grep CLICK "$OUT/target.log"

echo quit >&3
kill $TARGET $SIM 2>/dev/null
wait $SIM $TARGET 2>/dev/null
exit 0
