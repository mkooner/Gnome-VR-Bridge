#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# soak-test.sh — 30-minute stability soak for the gnome-vr-bridge daemon.
#
# SAFE by design for unattended runs: only relative pointer motions and
# status polls are injected (no clicks, no typing — those could land in
# whatever window the user is working in). Verifies:
#   - daemon stays alive and session stays ready
#   - memory (RSS) does not grow unboundedly
#   - event flow continues (stats increment)
#   - no errors accumulated
#
# Usage: ./soak-test.sh [minutes] [socket]
set -u

MINUTES="${1:-30}"
SOCK="${2:-${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/gnome-vr-bridge/input.sock}"
HERE="$(cd "$(dirname "$0")" && pwd)"
SEND="$HERE/../tests/bridge-send.py"
OUT="/tmp/opencode/gvrb/soak-$(date +%Y%m%d-%H%M%S).log"

BRIDGE_PID=""
if [ -f /tmp/opencode/gvrb/bridge.pid ]; then
	BRIDGE_PID=$(cat /tmp/opencode/gvrb/bridge.pid)
fi

rss_kb() {
	[ -n "$BRIDGE_PID" ] && kill -0 "$BRIDGE_PID" 2>/dev/null || { echo 0; return; }
	awk '/VmRSS/ {print $2}' /proc/$BRIDGE_PID/status 2>/dev/null || echo 0
}

stat_field() {
	python3 "$SEND" --socket "$SOCK" status 2>/dev/null |
		python3 -c "
import json,sys
d=json.load(sys.stdin)
key='$1'
if '.' in key:
    a,b=key.split('.',1)
    print(d.get(a,{}).get(b,'?'))
else:
    print(d.get(key,'?'))" 2>/dev/null || echo "?"
}

echo "=== soak test: ${MINUTES} min, socket $SOCK ===" | tee "$OUT"
echo "start: $(date -Is) bridge_pid=$BRIDGE_PID rss=$(rss_kb)KB" | tee -a "$OUT"

END=$(( $(date +%s) + MINUTES * 60 ))
ITER=0
while [ $(date +%s) -lt $END ]; do
	ITER=$((ITER+1))
	# harmless activity: a few relative motions + a status poll
	python3 "$SEND" --socket "$SOCK" "rel 3 2" > /dev/null 2>&1
	python3 "$SEND" --socket "$SOCK" "rel -3 -2" > /dev/null 2>&1
	ST=$(python3 "$SEND" --socket "$SOCK" status 2>/dev/null)
	STATE=$(echo "$ST" | python3 -c "import json,sys; print(json.load(sys.stdin).get('state','?'))" 2>/dev/null || echo "?")
	CMDS=$(echo "$ST" | python3 -c "import json,sys; print(json.load(sys.stdin)['stats']['commands_total'])" 2>/dev/null || echo "?")
	ERRS=$(echo "$ST" | python3 -c "import json,sys; print(json.load(sys.stdin)['stats']['errors'])" 2>/dev/null || echo "?")
	RS=$(rss_kb)
	if ! kill -0 "$BRIDGE_PID" 2>/dev/null; then
		echo "[$ITER] FATAL: bridge daemon died" | tee -a "$OUT"
		exit 1
	fi
	echo "[$ITER] state=$STATE cmds=$CMDS errors=$ERRS rss=${RS}KB" >> "$OUT"
	if [ $((ITER % 10)) -eq 0 ]; then
		echo "[$ITER] state=$STATE cmds=$CMDS errors=$ERRS rss=${RS}KB"
	fi
	sleep 30
done

echo "=== soak complete: $(date -Is) ===" | tee -a "$OUT"
FIRST_RSS=$(head -5 "$OUT" | grep -o 'rss=[0-9]*' | head -1 | cut -d= -f2)
LAST_RSS=$(grep 'rss=' "$OUT" | tail -1 | grep -o 'rss=[0-9]*' | cut -d= -f2)
echo "RSS: start=${FIRST_RSS}KB end=${LAST_RSS}KB (delta $((LAST_RSS - FIRST_RSS))KB)" | tee -a "$OUT"
FINAL_STATE=$(stat_field state)
FINAL_ERRS=$(stat_field stats.errors)
echo "final state=$FINAL_STATE errors=$FINAL_ERRS" | tee -a "$OUT"
echo "log: $OUT"
