#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# diagnose-input.sh — snapshot everything needed to debug "input delivered but
# nothing happened" / "wrong window activated" reports (investigation Phase 7).
#
# Run it WHILE reproducing the problem (e.g. right after a VR click that did
# nothing): the snapshot captures bridge state, the ACTIVE window per AT-SPI,
# EIS/portal processes, recent [bridge] journal lines (state transitions,
# device pauses, drop summaries, held-key releases), and the relevant GNOME
# input-policy settings.
#
# Usage: scripts/diagnose-input.sh [outfile]
set -u
HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$HERE")"
OUT="${1:-/tmp/opencode/diagnose-input-$(date +%s).txt}"

{
	echo "=== gnome-vr-bridge diagnostic snapshot: $(date --iso-8601=seconds)"
	echo
	echo "--- bridge status (socket) ---"
	timeout 8 "$ROOT/tests/bridge-send.py" status 2>&1 \
		|| echo "(socket unreachable — is the daemon running? gnome-extensions list --user)"
	echo
	echo "--- active window (AT-SPI) ---"
	timeout 20 python3 "$ROOT/tests/atspi-dump.py" focus 2>&1 \
		|| echo "(AT-SPI query failed)"
	echo
	echo "--- portal / EIS processes ---"
	pgrep -af 'xdg-desktop-portal' 2>/dev/null | grep -v grep || echo "(none)"
	echo
	echo "--- vr-forward running? ---"
	pgrep -af 'vr-forward' 2>/dev/null | grep -v grep || echo "(not running)"
	echo
	echo "--- recent bridge journal (last 10 min, [bridge] lines) ---"
	journalctl --user --no-pager -o short-iso --since '-10 min' 2>/dev/null \
		| grep -E '\[bridge\]' | tail -60 || echo "(journal unavailable)"
	echo
	echo "--- daemon log file (install.sh-spawned daemon logs here) ---"
	if [ -f /tmp/opencode/gvrb/bridge.pid ]; then
		echo "pidfile: $(cat /tmp/opencode/gvrb/bridge.pid 2>/dev/null)"
	fi
	if [ -f /tmp/opencode/gvrb/bridge.log ]; then
		tail -60 /tmp/opencode/gvrb/bridge.log || true
	else
		echo "(no /tmp/opencode/gvrb/bridge.log — daemon may log to journal instead)"
	fi
	echo
	echo "--- input policy settings ---"
	echo "focus-new-windows:        $(gsettings get org.gnome.desktop.wm.preferences focus-new-windows 2>/dev/null)"
	echo "raise-on-click:           $(gsettings get org.gnome.desktop.wm.preferences raise-on-click 2>/dev/null || echo '(key n/a)')"
	echo "double-click time (ms):   $(gsettings get org.gnome.desktop.peripherals.mouse double-click 2>/dev/null)"
	echo
	echo "--- interpretation hints ---"
	cat <<'HINTS'
* state != "ready"            -> injection is being dropped (see dropped_not_ready
                                 in stats; journal shows state transitions / device pauses)
* awaiting_approval = true    -> portal consent dialog pending; click Share
* ACTIVE window != intended   -> the click landed on whatever window was under the
                                 shared cursor (physical/virtual pointer contention:
                                 last motion wins). Check `last_abs` age in stats.
* dropped_not_ready growing   -> session pauses were eating commands; the forwarder
                                 now buffers click/key commands (600 ms TTL) and the
                                 journal summarizes drops on recovery.
* "client left N key(s) held" -> R6 cleanup fired (a client died mid-press).
For per-command detail: enable debug (extension menu, or D-Bus DebugLogging),
reproduce, then re-run this script.
HINTS
} > "$OUT" 2>&1

echo "written: $OUT"
cat "$OUT"
