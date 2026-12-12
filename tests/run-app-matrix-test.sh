#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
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
#   4. click-to-activate / focus transfer: two overlapping windows; an EIS
#      click on the UNFOCUSED window must activate it and move keyboard
#      focus there (Mutter focus-mode=click), with the previously focused
#      window receiving nothing. Geometry is discovered behaviorally from
#      the targets' ENTER/LEAVE/MOTION logs.
#   5. double-click delivery: two EIS clicks at one position ~120 ms apart
#      must register as a double-click (GTK n_press=2); a ~600 ms pair must
#      stay two singles (negative control).
#   6. stuck-key cleanup (R6): a one-shot client that presses a key and
#      dies without key-up — the daemon must release the held key on
#      client disconnect.
#   7. drag delivery: held button + motions + release reaches the app in
#      order (the window-drag event sequence; window movement itself is
#      Mutter's native titlebar-drag response).
#
# Manual companion procedure (not automatable without window-position
# tooling): Firefox — see docs/STEAMVR_INTEGRATION.md §7.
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

echo "== Phase 4: click-to-activate / focus transfer (two windows)"
# Proves the audit-critical property: an EIS click on an UNFOCUSED window
# activates it and transfers keyboard focus there (Mutter focus-mode=click),
# instead of input continuing to flow only to the previously focused app.
# Two overlapping test-target windows; geometry is discovered behaviorally
# from the targets' own ENTER/LEAVE/MOTION logs (AT-SPI positions are
# unreliable on this GNOME — see docs/STEAMVR_INTEGRATION.md §7).
f1log="$OUT/focus1.log"; f2log="$OUT/focus2.log"
rm -f "$f1log" "$f2log"
python3 "$ROOT/tests/test-target.py" "$f1log" >/dev/null 2>&1 &
fp1=$!; PIDS+=("$fp1"); sleep 2.5
python3 "$ROOT/tests/test-target.py" "$f2log" >/dev/null 2>&1 &
fp2=$!; PIDS+=("$fp2"); sleep 2.5
# T2 launched last => topmost and keyboard-focused.

lc() { local n; n=$(wc -l < "$1" 2>/dev/null); echo "${n:-0}"; }
kc() { local n; n=$(grep -c 'KEY_RELEASE' "$1" 2>/dev/null); echo "${n:-0}"; }

# discover_points <t1var> <t2var>: scan candidate positions and record, in
# <t1var>/<t2var>, the first position where T1 / T2 respectively is the
# TOPMOST window (that window logs a fresh ENTER/MOTION there; the other
# logs LEAVE or nothing). Positions are "x y" or empty. Discovery only moves
# the pointer (never clicks), so window focus/stack is unchanged by a scan.
#
# NOTE: "topmost here" is z-order-dependent. After a click activates+raises a
# window, the overlap belongs to the raised window, so a position that was
# T2-topmost may become T1-topmost. Callers that change the stack must
# re-discover before clicking again.
discover_points() {
	local pt n1 n2 fresh1 fresh2 t1="" t2=""
	for pt in "1536 100" "1536 110" "1536 120" "350 300" "360 800" "370 1200" "345 1500" \
	          "2750 300" "2760 800" "2770 1200" "800 1700" "1536 1710" "2200 1715"; do
		set -- $pt
		n1=$(lc "$f1log"); n2=$(lc "$f2log")
		"$BRIDGE" abs "$1" "$2" >/dev/null; sleep 0.5
		fresh1=""; fresh2=""
		[ "$(lc "$f1log")" -gt "$n1" ] && fresh1=$(tail -1 "$f1log" | awk '{print $2}')
		[ "$(lc "$f2log")" -gt "$n2" ] && fresh2=$(tail -1 "$f2log" | awk '{print $2}')
		if { [ "$fresh1" = ENTER ] || [ "$fresh1" = MOTION ]; } && [ "$fresh2" != ENTER ] && [ "$fresh2" != MOTION ]; then
			[ -z "$t1" ] && t1="$1 $2"
		elif { [ "$fresh2" = ENTER ] || [ "$fresh2" = MOTION ]; } && [ "$fresh1" != ENTER ] && [ "$fresh1" != MOTION ]; then
			[ -z "$t2" ] && t2="$1 $2"
		fi
	done
	echo "$t1|$t2"
}

transfer_step() { # label x y text grow-log quiet-log
	local label="$1" x="$2" y="$3" text="$4" grow="$5" quiet="$6"
	local kg kq kg2 kq2
	kg=$(kc "$grow"); kq=$(kc "$quiet")
	"$BRIDGE" abs "$x" "$y" >/dev/null; sleep 0.3
	"$BRIDGE" click >/dev/null;        sleep 0.3
	"$BRIDGE" type "$text" >/dev/null; sleep 0.5
	kg2=$(kc "$grow"); kq2=$(kc "$quiet")
	if [ "$kg2" -gt "$kg" ]; then
		ok "focus transfer $label: '$text' reached the clicked window (+$((kg2-kg)) keys)"
	else
		bad "focus transfer $label: '$text' reached the clicked window" "no new keys"
	fi
	if [ "$kq2" -eq "$kq" ]; then
		ok "focus transfer $label: other window received nothing"
	else
		bad "focus transfer $label: other window received nothing" "+$((kq2-kq)) leaked keys"
	fi
}

result=$(discover_points)
t1pt="${result%%|*}"
t2pt="${result##*|}"
if [ -z "$t1pt" ] || [ -z "$t2pt" ]; then
	skip "focus transfer" "no non-overlapping region found (t1pt=[$t1pt] t2pt=[$t2pt]) — window placement unexpected; run the manual procedure in docs/STEAMVR_INTEGRATION.md §7"
else
	echo "  initial: T1-topmost ($t1pt)   T2-topmost ($t2pt)"

	# Baseline: the topmost window (T2, launched last) owns keyboard focus.
	transfer_step "baseline(top)" $t2pt BASELINE "$f2log" "$f1log"
	# THE AUDIT: click the UNFOCUSED window (T1) — activation + input must
	# follow the click, and the previously focused window must get nothing.
	transfer_step "to-unfocused"  $t1pt TO-ONE   "$f1log" "$f2log"

	# T1 is now activated (and raised by the WM). Re-discover where T2 is
	# topmost NOW: in the overlap T1 is on top, so only T2's exclusive strips
	# qualify. Clicking a stale overlap point would hit T1 again.
	result=$(discover_points)
	t2pt2="${result##*|}"
	if [ -n "$t2pt2" ]; then
		echo "  after T1 raised: T2-topmost re-discovered ($t2pt2)"
		transfer_step "switch-back" $t2pt2 TO-TWO "$f2log" "$f1log"
	else
		skip "focus transfer switch-back" "no T2-topmost point after T1 raised (T2 fully covered?)"
	fi

	kill -USR1 "$fp1" 2>/dev/null; kill -USR1 "$fp2" 2>/dev/null; sleep 1.2
	grep -q "ENTRY_TEXT.*TO-ONE" "$f1log" && ok "focus transfer: T1 entry text exact" \
		|| bad "focus transfer: T1 entry text exact" "TO-ONE missing"
	grep -q "ENTRY_TEXT.*TO-TWO" "$f2log" && ok "focus transfer: T2 entry text exact" \
		|| bad "focus transfer: T2 entry text exact" "TO-TWO missing"

	for lg in "$f1log" "$f2log"; do
		np=$(grep -c '	KEY	' "$lg"); nr=$(kc "$lg")
		[ "$np" -eq "$nr" ] && ok "focus transfer: no stuck keys ($(basename "$lg"))" \
			|| bad "focus transfer: no stuck keys ($(basename "$lg"))" "$np presses vs $nr releases"
	done
fi

kill -9 "$fp1" "$fp2" 2>/dev/null
wait "$fp1" "$fp2" 2>/dev/null
echo

echo "== Phase 5: double-click delivery (injection path, no VR)"
# Proves two EIS clicks at the same position are seen by the app as a
# double-click when spaced within GNOME's double-click window (400 ms here,
# org.gnome.desktop.peripherals.mouse), and NOT when spaced beyond it.
# GTK's multipress gesture reports the press count (n_press=2 => double).
dlog="$OUT/doubleclick.log"
rm -f "$dlog"
python3 "$ROOT/tests/test-target.py" "$dlog" >/dev/null 2>&1 &
dpid=$!; PIDS+=("$dpid"); sleep 3

"$BRIDGE" abs 1536 864 >/dev/null; sleep 0.4

# Negative control: two clicks ~600 ms apart must stay two singles.
"$BRIDGE" click >/dev/null; sleep 0.6
"$BRIDGE" click >/dev/null; sleep 0.6
n_slow="$(grep -c $'\tCLICK\t' "$dlog")"
dbl_slow="$(grep -c $'\tDOUBLE_CLICK\t' "$dlog")"
if [ "$n_slow" -eq 2 ] && [ "$dbl_slow" -eq 0 ]; then
	ok "double-click: slow pair (~600 ms) stays two singles"
else
	bad "double-click: slow pair (~600 ms) stays two singles" "$n_slow clicks, $dbl_slow dbl"
fi

# Positive: two clicks ~120 ms apart (plus client spawn overhead) must
# register as a double-click. The 0.6 s pause above guarantees the prior
# pair cannot bleed into this one's multipress sequence.
"$BRIDGE" click >/dev/null; sleep 0.12
"$BRIDGE" click >/dev/null; sleep 0.6
if grep -q $'\tDOUBLE_CLICK\t' "$dlog"; then
	ok "double-click: fast pair registers as DOUBLE_CLICK (GTK n_press=2)"
else
	bad "double-click: fast pair registers as DOUBLE_CLICK" "no DOUBLE_CLICK in log"
fi

n_all="$(grep -c $'\tCLICK\t' "$dlog")"
if [ "$n_all" -eq 4 ]; then
	ok "double-click: all 4 click events delivered (no drops/dupes)"
else
	bad "double-click: all 4 click events delivered" "got $n_all of 4"
fi

kill -9 "$dpid" 2>/dev/null
wait "$dpid" 2>/dev/null
echo

echo "== Phase 6: stuck-key cleanup on client disconnect (R6)"
# A one-shot client presses a key and exits WITHOUT sending key-up. The
# daemon tracks per-client held keys and must inject the key-up when the
# client disconnects, so no key can stay stuck down in Mutter. Without the
# fix, the press arrives but no release ever does (the key stays held).
klog="$OUT/stuckkey.log"
rm -f "$klog"
python3 "$ROOT/tests/test-target.py" "$klog" >/dev/null 2>&1 &
kpid=$!; PIDS+=("$kpid"); sleep 3

"$BRIDGE" abs 1536 864 >/dev/null; sleep 0.3
"$BRIDGE" click >/dev/null;        sleep 0.4   # focus the window

# one-shot: press 'a' and exit (disconnect) WITHOUT sending key-up
"$BRIDGE" key a down >/dev/null 2>&1; sleep 1.2

# match on keyval (0x61 = 'a'): test-target's Gdk.key_name() falls back to
# hex on this GTK4 build, so the name= field is unreliable.
np="$(grep -c $'\tKEY\t.*keyval=0x61\\b' "$klog" 2>/dev/null)"; np="${np:-0}"
nr="$(grep -c $'\tKEY_RELEASE\t.*keyval=0x61\\b' "$klog" 2>/dev/null)"; nr="${nr:-0}"
if [ "$np" -ge 1 ]; then
	ok "stuck-key: key press delivered"
else
	bad "stuck-key: key press delivered" "no KEY a in log"
fi
if [ "$nr" -ge 1 ]; then
	ok "stuck-key: held key released on client disconnect (no stuck key)"
else
	bad "stuck-key: held key released on client disconnect" "no KEY_RELEASE a — key would stay stuck"
fi

kill -USR1 "$kpid" 2>/dev/null; sleep 1
kill -9 "$kpid" 2>/dev/null; wait "$kpid" 2>/dev/null
echo

echo "== Phase 7: drag delivery (held button + motion + release)"
# Proves the drag primitive end-to-end: a held button with pointer motions in
# between, then release — the exact event sequence a window drag produces.
# (The window move itself is Mutter's native response to a titlebar drag;
# this phase verifies the held-button + motion + release sequence reaches the
# app in order, with exactly one press/release cycle.)
dlog="$OUT/drag.log"
rm -f "$dlog"
python3 "$ROOT/tests/test-target.py" "$dlog" >/dev/null 2>&1 &
drpid=$!; PIDS+=("$drpid"); sleep 3

"$BRIDGE" abs 1536 864 >/dev/null; sleep 0.3
# Hold the button on ONE persistent connection: per-command process spawns
# add seconds of latency on a loaded machine, which would collapse the
# "held" window (press+release landing ~1 ms apart). Motions go out while
# the button is genuinely held.
{
	echo "button down left"; sleep 0.2
	echo "rel 40 0"; sleep 0.05
	echo "rel 40 0"; sleep 0.05
	echo "rel 40 0"; sleep 0.05
	echo "rel 40 0"; sleep 0.05
	echo "rel 40 0"; sleep 0.3
	echo "button up left"
	echo "quit"
} | "$BRIDGE" --interactive >/dev/null
sleep 0.4

kill -USR1 "$drpid" 2>/dev/null; sleep 1

np="$(grep -c $'\tCLICK\t' "$dlog" 2>/dev/null)"; np="${np:-0}"
nr="$(grep -c $'\tRELEASED\t' "$dlog" 2>/dev/null)"; nr="${nr:-0}"
if [ "$np" -eq 1 ]; then
	ok "drag: exactly one press delivered"
else
	bad "drag: exactly one press delivered" "got $np CLICK lines"
fi
if [ "$nr" -eq 1 ]; then
	ok "drag: release delivered (no stuck button)"
else
	bad "drag: release delivered (no stuck button)" "got $nr RELEASED lines"
fi
# motions must fall BETWEEN press and release
lc="$(grep -n $'\tCLICK\t' "$dlog" | head -1 | cut -d: -f1)"
lr="$(grep -n $'\tRELEASED\t' "$dlog" | head -1 | cut -d: -f1)"
if [ -n "$lc" ] && [ -n "$lr" ] && [ "$lc" -lt "$lr" ] \
   && sed -n "$((lc+1)),$((lr-1))p" "$dlog" | grep -q $'\tMOTION\t'; then
	ok "drag: pointer moved while button held (motions between press and release)"
else
	bad "drag: pointer moved while button held" "no MOTION between lines $lc..$lr"
fi

kill -9 "$drpid" 2>/dev/null; wait "$drpid" 2>/dev/null
echo

echo "=========================================="
echo "PASS=$PASS FAIL=$FAIL SKIP=$SKIP   (logs: $OUT)"
[ "$FAIL" -eq 0 ] && echo "RESULT: ALL DELIVERY CHECKS PASSED" || echo "RESULT: FAILURES PRESENT"
exit $(( FAIL > 0 ? 1 : 0 ))
