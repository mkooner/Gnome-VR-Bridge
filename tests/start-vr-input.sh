#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# start-vr-input.sh — start the long-lived EIS virtual input daemon.
#
# The daemon is detached (setsid) and survives this script exiting. The XDG
# RemoteDesktop portal consent dialog waits indefinitely, so there is NO time
# pressure: click "Share" whenever you are ready. The daemon keeps the session
# for its whole lifetime and is reused by run-simultaneous-test.sh.
#
# Commands: echo "<cmd>" > /tmp/opencode/gvrb/proto.in
#   (rel dx dy | abs x y | click [btn] | scroll n | key code down|up |
#    type text | hold code ms | circle seconds | quit)
#
# Stop with: stop-vr-input.sh
set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$HERE")"
GVRB_DIR=/tmp/opencode/gvrb
mkdir -p "$GVRB_DIR"

if [ -f "$GVRB_DIR/proto.pid" ] && kill -0 "$(cat "$GVRB_DIR/proto.pid")" 2>/dev/null; then
	echo "daemon already running (pid $(cat "$GVRB_DIR/proto.pid"))"
	exit 0
fi

rm -f "$GVRB_DIR/proto.in" "$GVRB_DIR/proto.log" "$GVRB_DIR/proto.pid" "$GVRB_DIR/keeper.pid"
mkfifo "$GVRB_DIR/proto.in"

# detached + line-buffered so logs stream and the daemon outlives this shell
setsid stdbuf -oL -eL "$ROOT/prototype/eis-proto" --serve \
	< "$GVRB_DIR/proto.in" > "$GVRB_DIR/proto.log" 2>&1 &
echo $! > "$GVRB_DIR/proto.pid"

# keep a writer open forever so the daemon never sees EOF
setsid bash -c "exec sleep 2147483647 > '$GVRB_DIR/proto.in'" &
echo $! > "$GVRB_DIR/keeper.pid"

disown -a 2>/dev/null || true

echo "virtual input daemon started (pid $(cat "$GVRB_DIR/proto.pid")) — detached, survives this script"
echo "log: $GVRB_DIR/proto.log"
echo
echo ">>> A portal dialog will appear on screen and WAIT INDEFINITELY."
echo ">>> Enable 'Allow remote interaction' and click 'Share' whenever you are ready."

# brief wait just to report whether the dialog came up
for i in $(seq 1 15); do
	grep -q "device resumed.*virtual keyboard" "$GVRB_DIR/proto.log" 2>/dev/null && {
		echo ">>> VIRTUAL INPUT ALREADY READY (session approved)"; exit 0; }
	grep -q "requesting RemoteDesktop" "$GVRB_DIR/proto.log" 2>/dev/null && break
	sleep 1
done
sleep 2
if grep -q "got EIS fd" "$GVRB_DIR/proto.log" 2>/dev/null; then
	echo ">>> VIRTUAL INPUT READY"
elif grep -q "requesting RemoteDesktop" "$GVRB_DIR/proto.log" 2>/dev/null; then
	echo ">>> dialog is pending — waiting for you (daemon stays alive)"
else
	echo ">>> daemon log so far:"; cat "$GVRB_DIR/proto.log" 2>/dev/null
fi
exit 0
