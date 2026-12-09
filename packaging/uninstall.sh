#!/usr/bin/env bash
#
# uninstall.sh — user-level removal of GNOME VR Bridge.
#
# Reverses everything packaging/install.sh did. Does NOT touch WayVR,
# SteamVR, or any GNOME/system configuration beyond the items below.
#
# Usage: ./packaging/uninstall.sh
set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
UUID="gnome-vr-bridge@localhost"

echo "== GNOME VR Bridge uninstaller (user-level) =="

# -- systemd unit --
# NOTE: disable unconditionally (idempotent). Do NOT gate this on a
# `list-unit-files | grep` probe: under `pipefail`, grep -q's early exit
# SIGPIPEs the producer and the pipeline fails even on a match (bug found
# by the install/uninstall round-trip test — it left a dangling wants/
# symlink behind).
systemctl --user disable --now gnome-vr-bridge.service 2>/dev/null || true
echo "-- unit disabled+stopped"
rm -f "$HOME/.config/systemd/user/gnome-vr-bridge.service"
# belt-and-braces: remove the wants symlink even if disable couldn't
rm -f "$HOME/.config/systemd/user/graphical-session.target.wants/gnome-vr-bridge.service"
systemctl --user daemon-reload 2>/dev/null || true

# -- any running daemon (unit-managed or dev-managed) --
"$ROOT/scripts/stop-bridge.sh" 2>/dev/null || true
if pgrep -x gnome-vr-bridge > /dev/null 2>&1; then
	pkill -x gnome-vr-bridge 2>/dev/null || true
	sleep 1
	echo "-- daemon stopped"
fi

# -- binary --
rm -f "$HOME/.local/bin/gnome-vr-bridge" && echo "-- removed ~/.local/bin/gnome-vr-bridge"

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

echo
echo "Uninstall complete."
echo "Note: the extension is fully gone after the next shell restart."
echo "WayVR / SteamVR configurations were not touched."