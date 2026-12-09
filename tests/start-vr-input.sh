#!/usr/bin/env bash
#
# start-vr-input.sh — start the long-lived EIS virtual input daemon.
#
# The XDG RemoteDesktop portal raises a consent dialog when the session
# starts; the dialog waits indefinitely, so there is NO time pressure to
# click "Share". The daemon keeps the session for its whole lifetime and
# can be reused by run-simultaneous-test.sh (and future bridge work).
#
# Commands are sent via:  echo "<cmd>" > /tmp/opencode/gvrb/proto.in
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

"$ROOT/prototype/eis-proto" --serve < "$GVRB_DIR/proto.in" > "$GVRB_DIR/proto.log" 2>&1 &
echo $! > "$GVRB_DIR/proto.pid"

# keep a writer open forever so the daemon never sees EOF
sleep 2147483647 > "$GVRB_DIR/proto.in" &
echo $! > "$GVRB_DIR/keeper.pid"

echo "virtual input daemon started (pid $(cat "$GVRB_DIR/proto.pid"))"
echo "log: $GVRB_DIR/proto.log"
echo
echo ">>> A portal dialog will appear shortly."
echo ">>> Enable 'Allow remote interaction' and click 'Share' WHENEVER YOU ARE READY."
echo ">>> The daemon waits indefinitely — no time pressure."
echo
echo "Waiting for approval (up to 10 min)..."
for i in $(seq 1 600); do
	grep -q "device resumed.*virtual keyboard" "$GVRB_DIR/proto.log" 2>/dev/null && {
		echo "VIRTUAL INPUT READY"
		exit 0
	}
	grep -q "disconnected\|denied\|failed" "$GVRB_DIR/proto.log" 2>/dev/null && {
		echo "daemon failed:"; cat "$GVRB_DIR/proto.log"; exit 1
	}
	sleep 1
done
echo "timed out waiting for approval"
exit 1
