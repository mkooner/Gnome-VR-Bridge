#!/usr/bin/env bash
#
# install.sh — user-level install of GNOME VR Bridge.
#
# NO sudo, nothing system-wide:
#   • binary        → ~/.local/bin/gnome-vr-bridge
#   • extension     → ~/.local/share/gnome-shell/extensions/gnome-vr-bridge@localhost/
#   • systemd unit  → ~/.config/systemd/user/gnome-vr-bridge.service (enable + start)
#   • extension is added to org.gnome.shell enabled-extensions (loads at
#     next shell restart — the shell only scans extension dirs at startup)
#
# Usage: ./packaging/install.sh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
UUID="gnome-vr-bridge@localhost"
BIN_DST="$HOME/.local/bin/gnome-vr-bridge"
EXT_DST="$HOME/.local/share/gnome-shell/extensions/$UUID"
UNIT_DST="$HOME/.config/systemd/user/gnome-vr-bridge.service"

echo "== GNOME VR Bridge installer (user-level) =="

# -- 0. make sure no other daemon instance is running (no double EIS sessions)
if [ -f /tmp/opencode/gvrb/bridge.pid ] && kill -0 "$(cat /tmp/opencode/gvrb/bridge.pid)" 2>/dev/null; then
	echo "-- stopping dev-managed daemon (the systemd unit takes over) --"
	"$ROOT/scripts/stop-bridge.sh" || true
fi
if pgrep -x gnome-vr-bridge > /dev/null 2>&1; then
	echo "-- stopping stray daemon(s) --"
	pkill -x gnome-vr-bridge || true
	sleep 1
fi

# -- 1. build release binary --
if ! command -v cargo > /dev/null 2>&1; then
	echo "ERROR: cargo not found — install Rust first (sudo pacman -S rust)" >&2
	exit 1
fi
echo "-- building release binary (incremental) --"
(cd "$ROOT/bridge" && cargo build --release)
BIN_SRC="$ROOT/bridge/target/release/gnome-vr-bridge"
[ -x "$BIN_SRC" ] || { echo "ERROR: build produced no binary" >&2; exit 1; }

# -- 2. binary --
mkdir -p "$HOME/.local/bin"
install -m 755 "$BIN_SRC" "$BIN_DST"
echo "-- installed $BIN_DST"

# -- 3. extension (real copy; must not depend on the repo) --
mkdir -p "$(dirname "$EXT_DST")"
rm -rf "$EXT_DST"   # also removes a dev symlink if present
cp -r "$ROOT/extension" "$EXT_DST"
echo "-- installed extension → $EXT_DST"

# -- 4. systemd user unit --
mkdir -p "$HOME/.config/systemd/user"
install -m 644 "$ROOT/packaging/gnome-vr-bridge.service" "$UNIT_DST"
systemctl --user daemon-reload
systemctl --user enable --now gnome-vr-bridge.service
echo "-- unit enabled and started"

# -- 5. auto-enable the extension at next login --
CUR=$(gsettings get org.gnome.shell enabled-extensions)
if ! grep -q "$UUID" <<< "$CUR"; then
	NEW=$(sed "s/]$/, '$UUID']/" <<< "$CUR")
	gsettings set org.gnome.shell enabled-extensions "$NEW"
	echo "-- extension added to enabled-extensions"
fi

# -- 6. status --
sleep 2
systemctl --user --no-pager status gnome-vr-bridge.service 2>&1 | head -4 || true
echo
echo "Next steps:"
echo "  1. Log out / log in (or reboot) to load the shell extension"
echo "  2. On first daemon start after login, approve the portal consent dialog"
echo "     ('Allow remote interaction' ON → Share)"
echo "  3. Verify:  scripts/check-vr-stack.sh  &&  tests/extension-test.sh"
echo
echo "Manage:  systemctl --user status gnome-vr-bridge"
echo "         journalctl --user -u gnome-vr-bridge -f"