#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# install.sh — one-command installer for GNOME VR Bridge.
#
#   ./install.sh
#
# Does everything except the one step GNOME requires you to do manually:
# the shell only scans extension folders at startup, so you must
# LOG OUT / LOG IN (or reboot) once for the extension to load.
#
# What it does:
#   1. packaging/install.sh — build the daemon, bundle it (stripped) into
#      the extension, install the extension to your user extension dir,
#      register it for the next login   [user-level: no sudo, no systemd]
#   2. restart the daemon from the freshly installed bundle (so VR input
#      works immediately, before the next login)
#   3. verify the installation
#
# Re-running is safe (idempotent).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
UUID="gnome-vr-bridge@localhost"
EXTDIR="$HOME/.local/share/gnome-shell/extensions/$UUID"
PIDFILE=/tmp/opencode/gvrb/bridge.pid
LOGFILE=/tmp/opencode/gvrb/bridge.log

"$ROOT/packaging/install.sh"

echo
echo "-- restarting daemon from the installed bundle --"
"$ROOT/scripts/stop-bridge.sh" 2>/dev/null || true
pkill -x gnome-vr-bridge 2>/dev/null || true
sleep 1
mkdir -p "$(dirname "$PIDFILE")"
setsid "$EXTDIR/bin/gnome-vr-bridge" > "$LOGFILE" 2>&1 &
sleep 2
if pgrep -x gnome-vr-bridge > "$PIDFILE" 2>/dev/null; then
	echo "   daemon running (pid $(cat "$PIDFILE")) — log: $LOGFILE"
else
	echo "   daemon did not start — see $LOGFILE"
fi

echo
echo "-- verification --"
FAIL=0
check() { # check <description> <command-string>
	local desc="$1" cmd="$2"
	if bash -c "$cmd" > /dev/null 2>&1; then
		echo "  [OK]   $1"
	else
		echo "  [FAIL] $2"
		FAIL=$((FAIL + 1))
	fi
}
check "extension installed"       "test -f $EXTDIR/extension.js"
check "bundled daemon present"    "test -x $EXTDIR/bin/gnome-vr-bridge"
check "bundled forwarder present" "test -x $EXTDIR/bin/vr-forward"
check "icon present"              "test -f $EXTDIR/icons/bridge-symbolic.svg"
check "registered for next login" "gsettings get org.gnome.shell enabled-extensions | grep -q $UUID"
check "daemon D-Bus service up"   "busctl --user status io.github.gnomevrbridge"
check "input socket responds"     "python3 $ROOT/tests/bridge-send.py ping | grep -q pong"
check "no systemd remnants"       "! test -e $HOME/.config/systemd/user/gnome-vr-bridge.service"

echo
if [ "$FAIL" -eq 0 ]; then
	echo "Installation complete and verified."
else
	echo "Installation finished with $FAIL verification failure(s) — see above."
fi
echo
echo "ONE MANUAL STEP REMAINS (GNOME scans extensions only at startup):"
echo "  → Log out and back in (or reboot)."
echo
echo "After logging back in:"
echo "  • Look for the VR-goggles icon in the top bar (extension UI)"
echo "  • Approve the portal consent dialog if one appears (once per login)"
echo "  • Verify with:  tests/extension-test.sh"
echo
[ "$FAIL" -eq 0 ]