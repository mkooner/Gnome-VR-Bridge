#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# stop-bridge.sh — graceful stop of the gnome-vr-bridge daemon.
#
# SIGTERM makes the daemon tear down its EIS session, release the D-Bus name
# and remove the input socket. (Equivalent: the D-Bus Quit method.)
set -u

PIDFILE=/tmp/opencode/gvrb/bridge.pid

if [ ! -f "$PIDFILE" ]; then
	echo "no pidfile at $PIDFILE — bridge not running?"
	exit 0
fi

PID=$(cat "$PIDFILE")
if ! kill -0 "$PID" 2>/dev/null; then
	echo "bridge not running (stale pidfile)"
	rm -f "$PIDFILE"
	exit 0
fi

kill "$PID"
for _ in $(seq 1 20); do
	kill -0 "$PID" 2>/dev/null || break
	sleep 0.25
done
if kill -0 "$PID" 2>/dev/null; then
	echo "daemon did not exit in 5 s — forcing"
	kill -9 "$PID"
fi
rm -f "$PIDFILE"
echo "bridge stopped"