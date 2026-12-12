#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# check-vr-stack.sh — health check for the full VR input stack.
#
# Non-destructive; safe to run anytime (inside or outside a VR session).
# Reports what is running and what is missing, with hints.
#
# Components checked:
#   1. gnome-vr-bridge daemon (D-Bus + socket + session state)
#   2. SteamVR runtime (vrserver process)
#   3. WayVR (process + input-state + configured emulation method)
#   4. Kernel input path prerequisites (uinput, input group)
#   5. EIS/portal prerequisites (xdg-desktop-portal-gnome, RemoteDesktop portal)
#
# Usage: ./check-vr-stack.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PASS=0
WARN=0
FAIL=0

ok()   { echo "  [OK]   $1"; PASS=$((PASS+1)); }
warn() { echo "  [WARN] $1"; WARN=$((WARN+1)); }
bad()  { echo "  [FAIL] $1"; FAIL=$((FAIL+1)); }
info() { echo "         $1"; }

echo "=== VR stack check $(date -Is) ==="

# ---------------------------------------------------------------- bridge
echo "-- gnome-vr-bridge --"
if busctl --user status io.github.gnomevrbridge > /dev/null 2>&1; then
	STATE=$(busctl --user get-property io.github.gnomevrbridge \
		/io/github/gnomevrbridge io.github.gnomevrbridge.Service1 State 2>/dev/null | sed 's/^s //')
	AWAIT=$(busctl --user get-property io.github.gnomevrbridge \
		/io/github/gnomevrbridge io.github.gnomevrbridge.Service1 AwaitingApproval 2>/dev/null | sed 's/^b //')
	ok "daemon running (State=$STATE AwaitingApproval=$AWAIT)"
	case "$STATE" in
		'"ready"')
			if timeout 5 python3 "$ROOT/tests/bridge-send.py" ping 2>/dev/null | grep -q pong; then
				ok "input socket responsive"
			else
				bad "input socket not responding"
			fi
			;;
		'"connecting"')
			if [ "$AWAIT" = "true" ]; then
				warn "consent dialog pending — approve it in the portal dialog"
			else
				warn "session connecting…"
			fi
			;;
		*)
			warn "session state: $STATE (check daemon log)"
			;;
	esac
else
	bad "daemon not running — start it: scripts/start-bridge.sh"
fi

# ---------------------------------------------------------------- SteamVR
echo "-- SteamVR --"
if pgrep -x vrserver > /dev/null 2>&1; then
	ok "vrserver running (SteamVR runtime active)"
else
	warn "vrserver not running (expected outside a VR session)"
fi

# ---------------------------------------------------------------- VR input forwarder
echo "-- VR input forwarder (daemon-managed) --"
if [ "$STATE" = '"ready"' ]; then
	FWJSON=$(timeout 5 python3 "$ROOT/tests/bridge-send.py" status 2>/dev/null \
		| python3 -c "import json,sys; print(json.dumps(json.load(sys.stdin).get('vr_forward', {})))" 2>/dev/null)
	FWSTATE=$(echo "$FWJSON" | python3 -c "import json,sys; print(json.load(sys.stdin).get('state','?'))" 2>/dev/null)
	FWPID=$(echo "$FWJSON" | python3 -c "import json,sys; print(json.load(sys.stdin).get('pid') or '-')" 2>/dev/null)
	if pgrep -x vrserver > /dev/null 2>&1; then
		case "$FWSTATE" in
			running)  ok "forwarder running (pid $FWPID) — VR input is live" ;;
			waiting)  warn "SteamVR up but forwarder waiting (bridge session not ready?)" ;;
			gave_up)  bad "forwarder gave up after repeated failures — journal: grep '\\[forward\\]'" ;;
			*)        warn "SteamVR up but forwarder state=$FWSTATE" ;;
		esac
	else
		case "$FWSTATE" in
			gave_up)  warn "forwarder gave_up flag set — clears when SteamVR restarts" ;;
			*)        ok "forwarder $FWSTATE (normal outside a VR session)" ;;
		esac
	fi
else
	warn "bridge not ready — forwarder state not checked"
fi

# ---------------------------------------------------------------- kernel path
echo "-- kernel input path (uinput) --"
if [ -e /dev/uinput ]; then
	ok "/dev/uinput exists"
	if id -nG | grep -qw input; then
		ok "user in 'input' group"
	else
		warn "user NOT in 'input' group — uinput device creation may fail (sudo gpasswd -a $USER input)"
	fi
else
	warn "/dev/uinput missing — load the uinput module: sudo modprobe uinput"
fi

# ---------------------------------------------------------------- EIS path
echo "-- EIS / portal path --"
if pacman -Q xdg-desktop-portal-gnome > /dev/null 2>&1; then
	ok "xdg-desktop-portal-gnome installed"
else
	bad "xdg-desktop-portal-gnome NOT installed — EIS sessions cannot work"
fi
if busctl --user introspect org.freedesktop.portal.Desktop \
	/org/freedesktop/portal/desktop org.freedesktop.portal.RemoteDesktop > /dev/null 2>&1; then
	ok "org.freedesktop.portal.RemoteDesktop available (EIS backend)"
else
	bad "RemoteDesktop portal interface missing"
fi

echo
echo "=== summary: OK=$PASS WARN=$WARN FAIL=$FAIL ==="
echo "Full VR-session test procedure: docs/STEAMVR_INTEGRATION.md (manual test checklist)"
[ "$FAIL" -eq 0 ]