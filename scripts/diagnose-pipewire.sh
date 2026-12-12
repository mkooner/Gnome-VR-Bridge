#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# diagnose-pipewire.sh — PipeWire / screen-capture diagnostics for the VR
# desktop stack (WayVR/SteamVR desktop viewing + gnome-vr-bridge input).
#
# Non-destructive by default. Checks:
#   1. pipewire / wireplumber / portal services
#   2. portal backends (gnome) + ScreenCast & RemoteDesktop interfaces
#   3. portal config & persisted permissions/restore tokens
#   4. PipeWire graph health (nodes, default audio device)
#   5. kernel input path prerequisites (uinput)
#   6. GPU driver context (NVIDIA explicit-sync era)
#   7. recent portal/pipewire errors from the journal
#
# Usage: ./diagnose-pipewire.sh [--journal N]
set -u

JOURNAL_LINES=40
[ "${1:-}" = "--journal" ] && JOURNAL_LINES="${2:-40}"

PASS=0
WARN=0
FAIL=0

ok()   { echo "  [OK]   $1"; PASS=$((PASS+1)); }
warn() { echo "  [WARN] $1"; WARN=$((WARN+1)); }
bad()  { echo "  [FAIL] $1"; FAIL=$((FAIL+1)); }
info() { echo "         $1"; }

svc() { systemctl --user is-active "$1" 2>/dev/null; }

echo "=== PipeWire / capture diagnostics $(date -Is) ==="

# ---------------------------------------------------------------- services
echo "-- services --"
for s in pipewire pipewire-pulse wireplumber xdg-desktop-portal; do
	state=$(svc "$s")
	if [ "$state" = "active" ]; then
		ok "$s: active"
	else
		bad "$s: $state"
	fi
done
# portal gnome backend runs per-session (not a fixed unit name)
if pgrep -x xdg-desktop-portal-gnome > /dev/null 2>&1; then
	ok "xdg-desktop-portal-gnome: running"
else
	warn "xdg-desktop-portal-gnome: not running (starts on demand via portal)"
fi

# ---------------------------------------------------------------- versions
echo "-- versions --"
info "pipewire: $(pipewire --version 2>/dev/null | head -1 || echo '?')"
info "kernel:   $(uname -r)"
if command -v nvidia-smi > /dev/null 2>&1; then
	info "GPU:      $(nvidia-smi --query-gpu=name,driver_version --format=csv,noheader 2>/dev/null | head -1)"
else
	info "GPU:      nvidia-smi not found"
fi

# ---------------------------------------------------------------- portals
echo "-- portals --"
PORTAL_BUS=org.freedesktop.portal.Desktop
PORTAL_PATH=/org/freedesktop/portal/desktop
for iface in ScreenCast RemoteDesktop; do
	if busctl --user introspect "$PORTAL_BUS" "$PORTAL_PATH" \
		"org.freedesktop.portal.$iface" > /dev/null 2>&1; then
		ok "org.freedesktop.portal.$iface available"
	else
		bad "org.freedesktop.portal.$iface MISSING"
		[ "$iface" = "RemoteDesktop" ] && \
			info "→ gnome-vr-bridge EIS sessions CANNOT work without it"
		[ "$iface" = "ScreenCast" ] && \
			info "→ VR desktop viewing (WayVR/SteamVR capture) CANNOT work without it"
	fi
done

if pacman -Q xdg-desktop-portal-gnome > /dev/null 2>&1; then
	ver=$(pacman -Q xdg-desktop-portal-gnome | awk '{print $2}')
	ok "xdg-desktop-portal-gnome installed ($ver)"
else
	bad "xdg-desktop-portal-gnome NOT installed"
fi

# portal backend config (empty = auto; 'gnome' forced is also fine)
for conf in ~/.config/xdg-desktop-portal/*.conf /etc/xdg/xdg-desktop-portal/*.conf; do
	[ -f "$conf" ] && info "portal config: $conf → $(grep -h 'Implementation' "$conf" 2>/dev/null | head -1)"
done

# persisted portal permissions / restore tokens
tokdir=~/.local/share/xdg-desktop-portal
if [ -d "$tokdir" ]; then
	n=$(find "$tokdir" -type f 2>/dev/null | wc -l)
	ok "portal token dir exists ($n files: persisted permissions/restore tokens)"
else
	warn "no portal token dir yet ($tokdir) — normal before first consent"
fi

# ---------------------------------------------------------------- pipewire graph
echo "-- pipewire graph --"
if command -v pw-dump > /dev/null 2>&1; then
	nodes=$(pw-dump 2>/dev/null | python3 -c "
import json,sys
try:
    objs = json.load(sys.stdin)
except Exception:
    print('0 0 0'); sys.exit()
nodes = [o for o in objs if o.get('type') == 'PipeWire:Interface:Node']
caps = [o for o in nodes if 'Stream/protocol' in json.dumps(o.get('params', {})) or
        'capture' in json.dumps(o.get('info', {})).lower()]
print(len(nodes), len(caps))
" 2>/dev/null || echo "? ?")
	set -- $nodes
	info "PipeWire nodes: $1 (capture-related: $2)"
	[ "${1:-0}" != "?" ] && [ "${1:-0}" -ge 5 ] 2>/dev/null && \
		ok "graph populated" || warn "graph looks empty — is pipewire running?"
else
	warn "pw-dump not available (pipewire-utils not installed?)"
fi

# audio defaults (VR audio + capture-audio depend on these)
if command -v pactl > /dev/null 2>&1; then
	defaults=$(pactl info 2>/dev/null | grep -E 'Default (Sink|Source)' | tr '\n' ' ')
	if [ -n "$defaults" ]; then
		ok "audio defaults: $defaults"
	else
		warn "no default sink/source (audio stack incomplete?)"
	fi
else
	warn "pactl not available"
fi

# ---------------------------------------------------------------- kernel path
echo "-- kernel input path --"
if [ -e /dev/uinput ]; then
	ok "/dev/uinput exists"
	id -nG | grep -qw input && ok "user in 'input' group" || \
		warn "user NOT in 'input' group (needed for uinput-based VR input)"
else
	warn "/dev/uinput missing (sudo modprobe uinput)"
fi

# ---------------------------------------------------------------- journal
echo "-- recent journal errors (last $JOURNAL_LINES lines, portal/pipewire) --"
errs=$(journalctl --user --since '-2 hours' -o cat 2>/dev/null | \
	grep -iE 'error|fail|denied|refused' | \
	grep -iE 'portal|pipewire|wireplumber|xdg-desktop' | \
	tail -5)
if [ -z "$errs" ]; then
	ok "no recent portal/pipewire errors in the journal"
else
	warn "recent errors found:"
	echo "$errs" | sed 's/^/         | /'
fi

echo
echo "=== summary: OK=$PASS WARN=$WARN FAIL=$FAIL ==="
[ "$FAIL" -eq 0 ]