#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# uninstall.sh — user-level removal of GNOME VR Bridge.
#
# Reverses packaging/install.sh. Does NOT touch WayVR, SteamVR, or any
# GNOME/system configuration beyond the items below.
#
# Usage: ./packaging/uninstall.sh
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
UUID="gnome-vr-bridge@localhost"

echo "== GNOME VR Bridge uninstaller (user-level) =="

# -- stop any running daemon (extension-spawned or dev-managed) --
"$ROOT/scripts/stop-bridge.sh" 2>/dev/null || true
if pgrep -x gnome-vr-bridge > /dev/null 2>&1; then
	pkill -x gnome-vr-bridge 2>/dev/null || true
	sleep 1
	echo "-- daemon stopped"
fi
# NOTE: disabling the shell extension would also stop an extension-spawned
# daemon (disable() sends Quit). If the extension is still enabled, do that
# first or log out; otherwise the daemon may linger until logout.

# -- extension --
EXT_DST="$HOME/.local/share/gnome-shell/extensions/$UUID"
if [ -e "$EXT_DST" ] || [ -L "$EXT_DST" ]; then
	rm -rf "$EXT_DST"
	echo "-- removed $EXT_DST"
fi

# -- enabled-extensions entry --
CUR=$(gsettings get org.gnome.shell enabled-extensions 2>/dev/null || echo '[]')
if grep -q "$UUID" <<< "$CUR"; then
	NEW=$(python3 -c "
import ast, sys
lst = [x for x in ast.literal_eval(sys.argv[1]) if x != sys.argv[2]]
print(lst)
" "$CUR" "$UUID")
	gsettings set org.gnome.shell enabled-extensions "$NEW"
	echo "-- removed from enabled-extensions"
fi

# -- remnants of older installer versions (systemd unit, ~/.local/bin) --
if [ -e "$HOME/.config/systemd/user/gnome-vr-bridge.service" ] || \
   [ -L "$HOME/.config/systemd/user/graphical-session.target.wants/gnome-vr-bridge.service" ]; then
	echo "-- removing old systemd unit remnants --"
	systemctl --user disable --now gnome-vr-bridge.service 2>/dev/null || true
	rm -f "$HOME/.config/systemd/user/gnome-vr-bridge.service" \
	      "$HOME/.config/systemd/user/graphical-session.target.wants/gnome-vr-bridge.service"
	systemctl --user daemon-reload 2>/dev/null || true
fi
rm -f "$HOME/.local/bin/gnome-vr-bridge"

echo
echo "Uninstall complete."
echo "Note: the extension is fully gone after the next shell restart."
echo "WayVR / SteamVR configurations were not touched."