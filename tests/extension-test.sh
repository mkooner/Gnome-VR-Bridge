#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# extension-test.sh — verify the gnome-vr-bridge GNOME Shell extension.
#
# Run AFTER a shell restart (logout/login) with the extension installed:
#   - checks the extension is ACTIVE and error-free
#   - checks the daemon is reachable and being polled
#   - reminds you to confirm the panel indicator visually
#
# Usage: ./extension-test.sh
set -u

UUID="gnome-vr-bridge@localhost"
PASS=0
FAIL=0

check() {
	local desc="$1"; shift
	if "$@" > /dev/null 2>&1; then
		echo "  [PASS] $desc"
		PASS=$((PASS+1))
	else
		echo "  [FAIL] $desc"
		FAIL=$((FAIL+1))
	fi
}

echo "=== gnome-vr-bridge extension test ==="

echo "-- installation --"
EXTDIR="$HOME/.local/share/gnome-shell/extensions/$UUID"
check "extension directory exists" test -e "$EXTDIR"
check "metadata.json present" test -f "$EXTDIR/metadata.json"
check "extension.js present" test -f "$EXTDIR/extension.js"
check "icon present" test -f "$EXTDIR/icons/bridge-symbolic.svg"
check "bundled daemon present + executable" test -x "$EXTDIR/bin/gnome-vr-bridge"

echo "-- shell state --"
INFO=$(gnome-extensions info "$UUID" 2>&1)
check "extension known to shell" grep -q "State: ACTIVE" <<< "$INFO"
echo "$INFO" | grep -E 'State|ERROR' | sed 's/^/         /'

ERRORS=$(busctl --user call org.gnome.Shell /org/gnome/Shell org.gnome.Shell.Extensions \
	GetExtensionErrors s "$UUID" 2>/dev/null)
check "no extension errors reported" bash -c '[[ "$1" == "@as 0" ]]' _ "$ERRORS"

echo "-- daemon linkage --"
check "daemon owns D-Bus name" busctl --user status io.github.gnomevrbridge
STATE=$(busctl --user get-property io.github.gnomevrbridge /io/github/gnomevrbridge \
	io.github.gnomevrbridge.Service1 State 2>/dev/null | sed 's/^s //')
echo "         daemon State = $STATE"

echo "-- visual confirmation --"
echo "  LOOK AT THE TOP BAR: a VR-goggles icon should be visible;"
echo "  clicking it should show the status menu (Connected / waiting / etc.)."
echo "  (This check is manual — the shell has no screenshot API by policy.)"

echo
echo "=== extension test: PASS=$PASS FAIL=$FAIL ==="
[ "$FAIL" -eq 0 ]