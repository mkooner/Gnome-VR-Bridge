#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# calibration-app-test.sh — headless self-test for the standalone
# calibration app (app/calibration-app.js).
#
# GVRB_SELFTEST=1 makes the app construct its window (exercising the UI
# build, the laser-control.json load, and the file I/O helpers) inside the
# Gtk.Application startup, print the loaded state, and quit — without
# presenting a window or entering the interactive main loop.
#
# Needs a session display (GTK widget construction connects to it).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

if ! command -v gjs >/dev/null; then
	echo "FAIL: gjs not found" >&2
	exit 1
fi

OUT=$(GVRB_SELFTEST=1 timeout 15 gjs "$ROOT/app/calibration-app.js" 2>&1)
if grep -q 'SELFTEST OK' <<< "$OUT"; then
	echo "PASS: calibration app self-test — $(grep -o 'SELFTEST OK.*' <<< "$OUT" | head -1)"
	exit 0
fi
echo "FAIL: no SELFTEST OK line. Output:" >&2
echo "$OUT" >&2
exit 1