#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# click-focus-scan.sh — EIS click scan with a HUMAN ORACLE (no app launching).
#
# Clicks a spread of screen positions through the bridge (the same EIS path
# the VR forwarder uses) and the watching user reports which clicks changed
# window focus/activation. Used 2026-12-10 to live-verify click-to-activate
# on user-launched windows (result: confirmed — docs/ROOT_CAUSE_ANALYSIS.md).
#
# Coordinate mapping (verified 2026-12-10): bridge `abs` takes PHYSICAL
# pixels; positions below are given in LOGICAL coordinates and multiplied by
# the current UI scale. Reads the scale from DisplayConfig, so it survives
# scale changes. Clicks ONLY — nothing is typed anywhere.
#
# Usage: ./click-focus-scan.sh          (default scan; ~3 s between clicks)
#        PAUSE=5 ./click-focus-scan.sh  (longer pause for the watcher)
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$HERE")"
B() { python3 "$ROOT/tests/bridge-send.py" "$@"; }
PAUSE="${PAUSE:-3}"

SCALE=$(python3 - <<'EOF'
import dbus
bus = dbus.SessionBus()
obj = bus.get_object('org.gnome.Mutter.DisplayConfig', '/org/gnome/Mutter/DisplayConfig')
_, _, logical, _ = obj.GetCurrentState(dbus_interface='org.gnome.Mutter.DisplayConfig')
print(logical[0][3])
EOF
)
[ -z "$SCALE" ] && { echo "cannot read UI scale"; exit 2; }
echo "UI scale: $SCALE (abs = logical x $SCALE)"

scan() { # lx ly label
	local lx=$1 ly=$2 label=$3 ax ay
	ax=$(python3 -c "print(round($lx*$SCALE))")
	ay=$(python3 -c "print(round($ly*$SCALE))")
	echo "CLICK: logical($lx,$ly) abs($ax,$ay) [$label]"
	B abs "$ax" "$ay" >/dev/null && B click >/dev/null || { echo "  bridge call FAILED"; return 1; }
	sleep "$PAUSE"
}

# default scan (2026-12-10 layout: windows stacked top-left, right side open).
# Adjust points to the current window layout; keep the CONTROL entry last.
scan 2300 400  "1: right-upper"
scan 2300 1000 "2: right-middle"
scan 2300 1550 "3: right-lower"
scan 900  1550 "4: bottom-left-center"
scan 1600 800  "5: center-right"
# control: a position with a KNOWN window — the watcher confirms it activates
scan 743  767  "6: CONTROL (known window center)"
echo "=== scan done — report which numbered clicks changed focus ==="
