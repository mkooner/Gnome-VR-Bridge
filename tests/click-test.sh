#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# focused click test: right vs left button via uinput + EIS
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$HERE")"
OUT=/tmp/opencode/clicktest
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

# wait for both
for i in $(seq 1 10); do grep -q "created gvrb-sim" "$OUT/sim.log" && break; sleep 0.5; done
for i in $(seq 1 60); do grep -q "device resumed.*virtual keyboard" "$GVRB_DIR/proto.log" && break; sleep 1; done

vsend() { echo "$1" > "$GVRB_DIR/proto.in"; }
psend() { echo "$1" >&3; }

vsend "abs 1536 864"; sleep 0.5
grep -q ENTER "$OUT/target.log" && echo "cursor over window" || echo "WARN: no ENTER"

echo "--- sim LEFT click"; psend "click 0x110"; sleep 0.8
echo "--- sim RIGHT click"; psend "click 0x111"; sleep 0.8
echo "--- sim MIDDLE click"; psend "click 0x112"; sleep 0.8
echo "--- eis LEFT click"; vsend "click"; sleep 0.8
echo "--- eis RIGHT click"; vsend "click 0x111"; sleep 0.8

kill -USR1 $TARGET; sleep 1
echo "=== target events:"; grep -E 'CLICK|ENTER|LEAVE' "$OUT/target.log"
echo "=== sim log:"; grep click "$OUT/sim.log"
echo "=== target stdout errors:"; grep -v Deprecation "$OUT/target-stdout.log" | grep -v unix_signal | head -5

echo quit >&3
kill $TARGET 2>/dev/null
wait 2>/dev/null
exit 0
