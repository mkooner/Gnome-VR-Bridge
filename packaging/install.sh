#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# install.sh — user-level install of GNOME VR Bridge.
#
# NO sudo, NO systemd, nothing system-wide. The extension is
# self-contained: it bundles the daemon binary and spawns/supervises it
# itself. Installing = build + copy the extension directory + register it.
#
#   • extension → ~/.local/share/gnome-shell/extensions/gnome-vr-bridge@localhost/
#                 (includes bin/gnome-vr-bridge, the daemon it spawns)
#   • registers the extension in org.gnome.shell enabled-extensions
#     (loads at next shell restart — the shell only scans at startup)
#
# After install: the daemon starts automatically when the extension
# activates (next login). Manual/dev alternative: scripts/start-bridge.sh
# (the extension adopts an already-running daemon).
#
# Usage: ./packaging/install.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
UUID="gnome-vr-bridge@localhost"
EXT_DST="$HOME/.local/share/gnome-shell/extensions/$UUID"

echo "== GNOME VR Bridge installer (user-level, self-contained) =="

# -- 0. stop any running daemon (install replaces it) --
if [ -f /tmp/opencode/gvrb/bridge.pid ] && kill -0 "$(cat /tmp/opencode/gvrb/bridge.pid)" 2>/dev/null; then
	echo "-- stopping dev-managed daemon --"
	"$ROOT/scripts/stop-bridge.sh" || true
elif pgrep -x gnome-vr-bridge > /dev/null 2>&1; then
	echo "-- stopping running daemon(s) --"
	pkill -x gnome-vr-bridge || true
	sleep 1
fi

# -- 0b. clean up remnants of older installer versions (systemd unit,
#         ~/.local/bin copy) so upgrades leave nothing dangling --
if [ -e "$HOME/.config/systemd/user/gnome-vr-bridge.service" ] || \
   [ -L "$HOME/.config/systemd/user/graphical-session.target.wants/gnome-vr-bridge.service" ]; then
	echo "-- removing old systemd unit remnants --"
	systemctl --user disable --now gnome-vr-bridge.service 2>/dev/null || true
	rm -f "$HOME/.config/systemd/user/gnome-vr-bridge.service" \
	      "$HOME/.config/systemd/user/graphical-session.target.wants/gnome-vr-bridge.service"
	systemctl --user daemon-reload 2>/dev/null || true
fi
rm -f "$HOME/.local/bin/gnome-vr-bridge"

# -- 1. build release binary + bundle it into the extension --
if ! command -v cargo > /dev/null 2>&1; then
	echo "ERROR: cargo not found — install Rust first (sudo pacman -S rust)" >&2
	exit 1
fi
echo "-- building release binary (incremental) --"
(cd "$ROOT/bridge" && cargo build --release)
echo "-- bundling stripped daemon into extension/bin --"
mkdir -p "$ROOT/extension/bin"
cp "$ROOT/bridge/target/release/gnome-vr-bridge" "$ROOT/extension/bin/gnome-vr-bridge"
strip "$ROOT/extension/bin/gnome-vr-bridge"

# -- 1b. build + bundle the forwarder (the daemon auto-runs it while
#         SteamVR is up — bin/vr-forward next to the daemon) --
echo "-- building forwarder (incremental) --"
(cd "$ROOT/forwarder" && cargo build --release)
echo "-- bundling stripped forwarder into extension/bin --"
cp "$ROOT/forwarder/target/release/vr-forward" "$ROOT/extension/bin/vr-forward"
strip "$ROOT/extension/bin/vr-forward"

# -- 2. extension (real copy; must not depend on the repo) --
mkdir -p "$(dirname "$EXT_DST")"
rm -rf "$EXT_DST"   # also removes a dev symlink if present
cp -r "$ROOT/extension" "$EXT_DST"
echo "-- installed extension → $EXT_DST"

# -- 2b. standalone calibration app + app-grid launcher --
# The offset / hide-cursor / calibrate controls were REMOVED from the shell
# panel menu: a PopupMenuItem closes the moment it is activated, so a slider
# you must drag or a calibration you must watch is unusable there. They live
# in this standalone GTK4 app instead — run it from the app grid ("VR Bridge
# Calibration") or `gjs $EXT_DST/calibration-app.js`. It talks to the bridge
# through the same laser-control.json / calibration-status.json files.
cp "$ROOT/app/calibration-app.js" "$EXT_DST/calibration-app.js"
chmod +x "$EXT_DST/calibration-app.js"
DESKTOP_DIR="$HOME/.local/share/applications"
mkdir -p "$DESKTOP_DIR"
cat > "$DESKTOP_DIR/gnome-vr-bridge-calibrate.desktop" <<EOF
[Desktop Entry]
Type=Application
Name=VR Bridge Calibration
GenericName=Laser Calibration
Comment=Calibrate the VR laser to the GNOME cursor, tune offsets, hide the VR cursor
Exec=gjs $EXT_DST/calibration-app.js
Icon=$EXT_DST/icons/bridge-symbolic.svg
Terminal=false
Categories=Utility;
Keywords=vr;calibration;laser;pointer;
EOF
echo "-- installed calibration app + app-grid launcher"

# -- 3. auto-enable the extension at next login --
CUR=$(gsettings get org.gnome.shell enabled-extensions)
if ! grep -q "$UUID" <<< "$CUR"; then
	NEW=$(sed "s/]$/, '$UUID']/" <<< "$CUR")
	gsettings set org.gnome.shell enabled-extensions "$NEW"
	echo "-- extension added to enabled-extensions"
fi

echo
echo "Install complete. The daemon now starts automatically with the"
echo "extension — no manual steps, no systemd."
echo
echo "Next steps:"
echo "  1. Log out / log in (or reboot) so the shell loads the extension"
echo "  2. On first start after login, approve the portal consent dialog"
echo "     ('Allow remote interaction' ON → Share) — one click per login"
echo "  3. Verify:  scripts/check-vr-stack.sh  &&  tests/extension-test.sh"
echo
echo "Daemon logs: the shell journal (they inherit the shell's stderr):"
echo "  journalctl --user -o cat | grep '\\[bridge\\]'"