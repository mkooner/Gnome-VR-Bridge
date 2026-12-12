#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# start-bridge.sh — start the gnome-vr-bridge daemon (detached).
#
# On first start after login, a portal consent dialog appears: enable
# "Allow remote interaction" and click Share. (Approvals are cached for the
# rest of the login session — later restarts of the daemon don't re-ask.)
#
# Usage: ./start-bridge.sh [--release]
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PROFILE="debug"
[ "${1:-}" = "--release" ] && PROFILE="release"
BIN="$ROOT/bridge/target/$PROFILE/gnome-vr-bridge"

if [ ! -x "$BIN" ]; then
	echo "bridge binary not found: $BIN"
	echo "build it first: (cd bridge && cargo build)"
	exit 1
fi

PIDFILE=/tmp/opencode/gvrb/bridge.pid
LOGFILE=/tmp/opencode/gvrb/bridge.log
mkdir -p "$(dirname "$PIDFILE")"

if [ -f "$PIDFILE" ] && kill -0 "$(cat "$PIDFILE")" 2>/dev/null; then
	echo "bridge already running (pid $(cat "$PIDFILE"))"
	exit 0
fi

setsid stdbuf -oL -eL "$BIN" --debug > "$LOGFILE" 2>&1 &
sleep 1

if pgrep -x gnome-vr-bridge > "$PIDFILE" 2>/dev/null; then
	echo "bridge started (pid $(cat "$PIDFILE"))"
	echo "log: $LOGFILE"
	echo "watch for readiness: tests/bridge-send.py status"
else
	echo "bridge failed to start — log:"
	cat "$LOGFILE"
	exit 1
fi