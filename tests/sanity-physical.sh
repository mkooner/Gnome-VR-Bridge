#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# quick physical-path sanity: observer + uinput-sim
set -x
cd "$(dirname "$0")"
rm -f /tmp/opencode/sim.fifo /tmp/opencode/cap-sanity.log /tmp/opencode/obs-sanity.log /tmp/opencode/sim-sanity.log
mkfifo /tmp/opencode/sim.fifo

./capture-observe --duration 14 --out /tmp/opencode/cap-sanity.log > /tmp/opencode/obs-sanity.log 2>&1 &
OBS=$!
sleep 1.5
echo "=== observe.log after start:"; cat /tmp/opencode/obs-sanity.log

./uinput-sim --serve < /tmp/opencode/sim.fifo > /tmp/opencode/sim-sanity.log 2>&1 &
SIM=$!

exec 3> /tmp/opencode/sim.fifo
echo "=== fd3 opened, sim.log:"; sleep 1; cat /tmp/opencode/sim-sanity.log

echo "move 100 50" >&3;  sleep 0.4
echo "click 0x110" >&3;  sleep 0.4
echo "type abc" >&3;     sleep 0.8
echo "quit" >&3;         sleep 0.5
exec 3>&-

wait $SIM 2>/dev/null
echo "=== sim.log:"; cat /tmp/opencode/sim-sanity.log

# wait for observer to finish its duration
while kill -0 $OBS 2>/dev/null; do sleep 1; done
echo "=== observe.log:"; cat /tmp/opencode/obs-sanity.log
echo "=== capture.log:"; cat /tmp/opencode/cap-sanity.log
