#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# stop-vr-input.sh — stop the long-lived EIS virtual input daemon.
set -u
GVRB_DIR=/tmp/opencode/gvrb

if [ -f "$GVRB_DIR/proto.pid" ]; then
	PID=$(cat "$GVRB_DIR/proto.pid")
	# ask it to quit gracefully first (if a writer is available)
	if [ -p "$GVRB_DIR/proto.in" ]; then
		(echo quit > "$GVRB_DIR/proto.in" 2>/dev/null) &
		sleep 0.5
	fi
	kill "$PID" 2>/dev/null
	rm -f "$GVRB_DIR/proto.pid"
fi
if [ -f "$GVRB_DIR/keeper.pid" ]; then
	kill "$(cat "$GVRB_DIR/keeper.pid")" 2>/dev/null
	rm -f "$GVRB_DIR/keeper.pid"
fi
rm -f "$GVRB_DIR/proto.in"
echo "virtual input daemon stopped"
