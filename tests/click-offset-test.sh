#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# click-offset test: how close can clicks from two different input devices
# be before one is dropped? Also verifies button attribution.
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
OUT=/tmp/opencode/clickoffset
rm -rf "$OUT"; mkdir -p "$OUT"
mkfifo "$OUT/sim.in"

pkill -9 -f 'test-target.py' 2>/dev/null || true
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

# button attribution check (sequential)
psend "click 0x111"; sleep 0.5   # right
psend "click 0x112"; sleep 0.5   # middle
vsend "click";       sleep 0.5   # left (eis)

# offset test: sim right + eis left with varying gaps
for gap in 0 0.01 0.05 0.1 0.2 0.5; do
	echo "--- gap ${gap}s"
	( psend "click 0x111 0"; sleep "$gap"; vsend "click" ) &
	J=$!
	wait $J
	sleep 0.7
done

kill -USR1 $TARGET; sleep 1
echo "=== CLICKs:"; grep CLICK "$OUT/target.log"
echo "=== count:"; grep -c CLICK "$OUT/target.log"

echo quit >&3
kill $TARGET $SIM 2>/dev/null
wait $SIM $TARGET 2>/dev/null
exit 0
