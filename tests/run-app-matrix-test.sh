#!/usr/bin/env bash
#
# run-app-matrix-test.sh — repeatable EIS delivery matrix (no VR hardware).
#
# Verifies that bridge-injected input (EIS virtual devices) is DELIVERED to
# real applications at the effect level — app event logs, clipboard
# round-trips, widget state — not merely "injection succeeded".
#
# Phases:
#   1. test-target on native Wayland (GTK4): enter/motion/click/keys/text,
#      clipboard round-trip, ENTRY_TEXT dump
#   2. test-target via XWayland (GDK_BACKEND=x11): same checks — proves the
#      Mutter -> Xwayland-EI -> X-client chain
#   3. gedit scroll delivery: AT-SPI scrollbar value before/after injected
#      scroll (skipped if a gedit is already running — gedit is
#      single-instance and the test must not touch the user's window)
#
# Manual companion procedures (not automatable without window-position
# tooling): click-to-activate/focus-transfer and Firefox — see
# docs/STEAMVR_INTEGRATION.md §7.
#
# Assumptions (this reference machine, 3072x1728 logical):
#   - test-target (2400x1600) covers the screen center wherever GNOME places
#     it; gedit opens near-fullscreen and covers the center.
#   - The bridge daemon is running and state=ready (consent already given).
#
# Usage: ./run-app-matrix-test.sh [outdir]
# Exit:  0 = all checks passed, 1 = failures, 2 = usage/prerequisite error
#
set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$HERE")"
OUT="${1:-/tmp/opencode/appmatrix-$(date +%s)}"
mkdir -p "$OUT"

BRIDGE="$ROOT/tests/bridge-send.py"
ATSPI="$ROOT/tests/atspi-dump.py"
TEXT="matrix-probe-text"

PASS=0
FAIL=0
SKIP=0
PIDS=()

cleanup() {
	for p in "${PIDS[@]:-}"; do
		[ -n "$p" ] && kill -9 "$p" 2>/dev/null
	done
}
trap cleanup EXIT

ok()   { PASS=$((PASS+1)); echo "PASS  $1"; }
bad()  { FAIL=$((FAIL+1)); echo "FAIL  $1  ${2:+($2)}"; }
skip() { SKIP=$((SKIP+1)); echo "SKIP  $1  ${2:+($2)}"; }

# fcmp <a> <b> <op:|>|<|>=|> => 0 true
fcmp() { awk -v a="$1" -v b="$2" -v op="$3" 'BEGIN{
	if (op==">")  exit !(a >  b)
	if (op=="<")  exit !(a <  b)
	if (op==">=") exit !(a >= b)
	exit !(a == b) }'; }

# ---- prerequisite: bridge ready ----
STATUS="$("$BRIDGE" status 2>/dev/null)" || { echo "bridge socket unreachable"; exit 2; }
case "$STATUS" in
	*'"state":"ready"'*) ;;
	*) echo "bridge not ready: $STATUS"; exit 2 ;;
esac
echo "bridge ready; output: $OUT"
echo

# ---- delivery phase (native Wayland or XWayland) ----
delivery_phase() { # $1 = label, rest = env assignments
	local label="$1"; shift
	local log="$OUT/$label.log"
	rm -f "$log"
	env "$@" python3 "$ROOT/tests/test-target.py" "$log" >/dev/null 2>&1 &
	local pid=$!
	PIDS+=("$pid")
	sleep 3

	"$BRIDGE" abs 1536 864 >/dev/null; sleep 0.4
	"$BRIDGE" click >/dev/null;        sleep 0.3
	"$BRIDGE" type "$TEXT" >/dev/null; sleep 0.4
	"$BRIDGE" combo ctrl a >/dev/null; sleep 0.2
	"$BRIDGE" combo ctrl c >/dev/null; sleep 0.5

	local clip; clip="$(wl-paste 2>/dev/null)"
	kill -USR1 "$pid" 2>/dev/null; sleep 1.2

	grep -q 'ENTER'  "$log" && ok "$label: pointer ENTER received" \
		|| bad "$label: pointer ENTER received" "no ENTER in log"
	grep -q 'CLICK'  "$log" && ok "$label: click received" \
		|| bad "$label: click received" "no CLICK in log"
	local nkeys; nkeys="$(grep -c 'KEY_RELEASE' "$log")"
	if [ "$nkeys" -ge 16 ]; then ok "$label: key events received ($nkeys releases)";
	else bad "$label: key events received" "only $nkeys releases"; fi
	local npress; npress="$(grep -c '	KEY	' "$log")"
	if [ "$npress" -eq "$nkeys" ]; then ok "$label: no stuck keys (press==release)";
	else bad "$label: no stuck keys" "$npress presses vs $nkeys releases"; fi
	if [ "$clip" = "$TEXT" ]; then ok "$label: clipboard round-trip";
	else bad "$label: clipboard round-trip" "got [$clip]"; fi
	grep -q "ENTRY_TEXT.*$TEXT" "$log" && ok "$label: entry text exact" \
		|| bad "$label: entry text exact" "ENTRY_TEXT mismatch"

	kill -9 "$pid" 2>/dev/null
	wait "$pid" 2>/dev/null
}

echo "== Phase 1: test-target, native Wayland (GTK4)"
delivery_phase native
echo

echo "== Phase 2: test-target via XWayland (GDK_BACKEND=x11)"
delivery_phase x11 GDK_BACKEND=x11
echo

echo "== Phase 3: gedit scroll delivery (AT-SPI scrollbar value)"
if pgrep -x gedit >/dev/null 2>&1; then
	skip "gedit scroll" "a gedit is already running; single-instance handoff would touch the user's window"
else
	doc="$OUT/long.txt"
	python3 -c "open('$doc','w').write('\n'.join('line %03d scroll probe' % i for i in range(1, 201)))"
	gedit "$doc" >/dev/null 2>&1 &
	gpid=$!
	PIDS+=("$gpid")
	sleep 3

	scrollval() { # value of the first scrollbar with max > 0
		python3 "$ATSPI" scrollval gedit 2>/dev/null \
			| grep -v 'max=0\.0' | head -1 \
			| sed -E 's/.*value=([0-9.]+).*/\1/'
	}

	"$BRIDGE" abs 1536 864 >/dev/null; sleep 0.3
	"$BRIDGE" click >/dev/null;        sleep 0.3

	base="$(scrollval)"
	if [ -z "$base" ]; then
		bad "gedit scroll" "no scrollbar with max>0 found via AT-SPI"
	else
		ok "gedit scroll: baseline value=$base"
		"$BRIDGE" scroll 20 >/dev/null;  sleep 0.7
		down="$(scrollval)"
		if fcmp "${down:-0}" "$base" ">"; then ok "gedit scroll: scroll 20 moved it ($base -> $down)";
		else bad "gedit scroll: scroll 20 moved it" "$base -> ${down:-?}"; fi
		"$BRIDGE" scroll -10 >/dev/null; sleep 0.7
		up="$(scrollval)"
		if fcmp "${up:-0}" "${down:-0}" "<"; then ok "gedit scroll: scroll -10 moved it back ($down -> $up)";
		else bad "gedit scroll: scroll -10 moved it back" "$down -> ${up:-?}"; fi
	fi

	kill -9 "$gpid" 2>/dev/null
	wait "$gpid" 2>/dev/null
fi
echo

echo "=========================================="
echo "PASS=$PASS FAIL=$FAIL SKIP=$SKIP   (logs: $OUT)"
[ "$FAIL" -eq 0 ] && echo "RESULT: ALL DELIVERY CHECKS PASSED" || echo "RESULT: FAILURES PRESENT"
exit $(( FAIL > 0 ? 1 : 0 ))
