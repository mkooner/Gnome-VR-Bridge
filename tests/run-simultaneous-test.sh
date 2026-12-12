#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
#
# run-simultaneous-test.sh — automated simultaneous input verification.
#
# Proves that kernel-path input (uinput-sim, indistinguishable from physical
# hardware at the libinput level) and EIS virtual input (eis-proto) both
# reach the same focused GNOME window at the same time, verified by the
# test-target app's own event log (effect-level proof).
#
# IMPORTANT: Mutter's InputCapture is deliberately NOT used here. It
# INTERCEPTS input (meta_display_process_captured_input -> CLUTTER_EVENT_STOP)
# instead of passively observing it — using it steals keyboard/mouse control
# from the user for the session's duration. See docs/RESEARCH.md §2.4.
# (capture-observe remains available as an opt-in diagnostic via
#  --with-capture, for controlled experiments only.)
#
# Usage: ./run-simultaneous-test.sh [outdir] [--with-capture]
#
set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$HERE")"
OUT=""
WITH_CAPTURE=0
for arg in "$@"; do
	case "$arg" in
		--with-capture) WITH_CAPTURE=1 ;;
		*) OUT="$arg" ;;
	esac
done
OUT="${OUT:-/tmp/opencode/simtest-$(date +%s)}"
mkdir -p "$OUT"
rm -f "$OUT"/*.log "$OUT"/*.in "$OUT"/phases.log

PROTO_FIFO="$OUT/proto.in"
SIM_FIFO="$OUT/sim.in"
mkfifo "$PROTO_FIFO" "$SIM_FIFO"

# CLOCK_MONOTONIC ms since boot — same time base as the C tools and python time.monotonic
boot_ms() { awk '{printf "%d", $1*1000}' /proc/uptime; }

phase() { # phase <name> <start|end>
	echo "$1 $2 $(boot_ms)" >> "$OUT/phases.log"
}

PROTO_PID="" SIM_PID="" OBS_PID="" TARGET_PID=""
cleanup() {
	[ -n "${SIM_PID:-}" ] && echo quit >&3 2>/dev/null
	if [ "${PROTO_STARTED:-0}" = "1" ]; then
		[ -n "${PROTO_PID:-}" ] && echo quit >&4 2>/dev/null
		exec 4>&- 2>/dev/null
	fi
	exec 3>&- 2>/dev/null
	[ -n "$OBS_PID" ] && kill "$OBS_PID" 2>/dev/null
	if [ -n "$TARGET_PID" ]; then
		kill -USR1 "$TARGET_PID" 2>/dev/null
		( sleep 1.5; kill -9 "$TARGET_PID" 2>/dev/null ) &
	fi
	wait 2>/dev/null
	return 0
}
trap cleanup EXIT

echo "=== GNOME VR Bridge simultaneous input test ==="
echo "output dir: $OUT"

# kill stale test targets from previous runs (they can steal focus)
pkill -9 -f 'test-target.py' 2>/dev/null || true
sleep 0.5

# ---------------------------------------------------------------- 1. target
echo "[1/5] starting test target window..."
python3 "$HERE/test-target.py" "$OUT/target.log" > "$OUT/target-stdout.log" 2>&1 &
TARGET_PID=$!
sleep 2.5
if ! kill -0 "$TARGET_PID" 2>/dev/null; then
	echo "FATAL: test target failed to start"; cat "$OUT/target-stdout.log"; exit 1
fi

# ---------------------------------------------------------------- 2. capture (opt-in ONLY)
if [ "$WITH_CAPTURE" = "1" ]; then
	echo "[2/5] WARNING: --with-capture starts a Mutter InputCapture session."
	echo "[2/5] WARNING: input capture INTERCEPTS keyboard/mouse input —"
	echo "[2/5] WARNING: you will lose control of your mouse/keyboard while it runs!"
	echo "[2/5] starting capture observer in 5 seconds (Ctrl-C now to abort)..."
	sleep 5
	"$HERE/capture-observe" --duration 240 --barrier 0 400 0 1300 \
		--out "$OUT/capture.log" > "$OUT/observe.log" 2>&1 &
	OBS_PID=$!
	for i in $(seq 1 10); do
		grep -q "enabled; waiting" "$OUT/observe.log" 2>/dev/null && break
		sleep 0.5
	done
	if ! grep -q "enabled; waiting" "$OUT/observe.log" 2>/dev/null; then
		echo "FATAL: observer failed"; cat "$OUT/observe.log"; exit 1
	fi
else
	echo "[2/5] skipping input capture (intercepts input by design — see docs/RESEARCH.md)"
fi

# ---------------------------------------------------------------- 3. virtual input source
# Preference order:
#   (a) a running gnome-vr-bridge daemon (the production path)
#   (b) a reusable eis-proto test daemon from start-vr-input.sh
#   (c) start a fresh eis-proto daemon (consent dialog appears)
GVRB_DIR=/tmp/opencode/gvrb
BRIDGE_SOCKET="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/gnome-vr-bridge/input.sock"
BRIDGE_MODE=0
if [ -S "$BRIDGE_SOCKET" ]; then
	if python3 "$HERE/bridge-send.py" --socket "$BRIDGE_SOCKET" ping 2>/dev/null | grep -q pong; then
		BRIDGE_MODE=1
	fi
fi

PROTO_STARTED=0
if [ "$BRIDGE_MODE" = "1" ]; then
	echo "[3/5] using running gnome-vr-bridge daemon"
	vsend() { python3 "$HERE/bridge-send.py" --socket "$BRIDGE_SOCKET" "$1" > /dev/null; }
	READY=0
	ST=""
	for i in $(seq 1 180); do
		ST=$(python3 "$HERE/bridge-send.py" --socket "$BRIDGE_SOCKET" status 2>/dev/null)
		echo "$ST" | grep -q '"state":"ready"' && { READY=1; break; }
		sleep 1
	done
	if [ "$READY" != "1" ]; then
		echo "FATAL: bridge not ready (consent dialog pending?)"; echo "$ST"; exit 1
	fi
	echo "      bridge ready"
else
# The eis-proto daemon can be reused if start-vr-input.sh already ran one
REUSE_PROTO=0
if [ -p "$GVRB_DIR/proto.in" ] && [ -f "$GVRB_DIR/proto.pid" ] \
   && kill -0 "$(cat "$GVRB_DIR/proto.pid")" 2>/dev/null; then
	REUSE_PROTO=1
fi

if [ "$REUSE_PROTO" = "1" ]; then
	PROTO_FIFO="$GVRB_DIR/proto.in"
	PROTO_STARTED=0
	echo "[3/5] reusing existing virtual input daemon (pid $(cat "$GVRB_DIR/proto.pid"))"
else
	echo "[3/5] starting EIS virtual input daemon (eis-proto --serve)..."
	echo "[3/5] NOTE: a portal permission dialog may appear — please allow it."
	"$ROOT/prototype/eis-proto" --serve < "$PROTO_FIFO" > "$OUT/proto.log" 2>&1 &
	PROTO_PID=$!
	PROTO_STARTED=1
	exec 4> "$PROTO_FIFO"
fi
fi

echo "[4/5] starting uinput simulator (kernel-path 'physical' input)..."
"$HERE/uinput-sim" --serve < "$SIM_FIFO" > "$OUT/sim.log" 2>&1 &
SIM_PID=$!
exec 3> "$SIM_FIFO"

psend() { echo "$1" >&3; }
if [ "$BRIDGE_MODE" != "1" ]; then
	if [ "$REUSE_PROTO" = "1" ]; then
		vsend() { echo "$1" > "$PROTO_FIFO"; }
	else
		vsend() { echo "$1" >&4; }
	fi

	if [ "$REUSE_PROTO" != "1" ]; then
		READY=0
		for i in $(seq 1 180); do
			grep -q "device resumed.*virtual keyboard" "$OUT/proto.log" 2>/dev/null && { READY=1; break; }
			grep -q "disconnected\|denied\|failed" "$OUT/proto.log" 2>/dev/null && break
			sleep 1
		done
		if [ "$READY" != "1" ]; then
			echo "FATAL: virtual input not ready (dialog denied or timeout?)"; cat "$OUT/proto.log"; exit 1
		fi
		echo "      virtual input ready"
	fi
fi

for i in $(seq 1 30); do
	grep -q "created gvrb-sim" "$OUT/sim.log" 2>/dev/null && break
	sleep 0.5
done
if ! grep -q "created gvrb-sim" "$OUT/sim.log" 2>/dev/null; then
	echo "FATAL: uinput simulator failed"; echo "--- sim.log:"; cat "$OUT/sim.log"; exit 1
fi
echo "      simulator ready"

# activate capture now that the virtual input daemon can drive the barrier hit
if [ "$WITH_CAPTURE" = "1" ]; then
	echo "      activating input capture via barrier sweep..."
	phase activate start
	for y in 500 650 800 950 1100 1250; do
		vsend "abs 1 $y"
		sleep 0.15
	done
	sleep 1.0
	if grep -qE "MOTION|KEY|BUTTON" "$OUT/capture.log" 2>/dev/null; then
		echo "      input capture activated (events flowing — INPUT IS INTERCEPTED)"
	else
		echo "      WARN: no captured events after barrier sweep"
	fi
	phase activate end
fi

# ---------------------------------------------------------------- 5. phases
echo "[5/5] running input phases (do not touch mouse/keyboard!)"

# Phase 0: park the virtual cursor inside the test window.
# Probe a few candidate positions (covers logical vs physical coordinate
# interpretations of the EIS absolute pointer) until the window sees ENTER.
phase setup start
ENTERED=0
for pos in "1536 864" "1229 691" "1920 1080" "768 432" "2304 1296"; do
	vsend "abs $pos"
	sleep 0.4
	if grep -q "ENTER" "$OUT/target.log" 2>/dev/null; then
		ENTERED=1
		break
	fi
done
if [ "$ENTERED" = "1" ]; then
	echo "      cursor is over the test window (ENTER logged)"
else
	echo "      WARN: cursor never entered the test window — clicks may miss"
fi
sleep 0.3
phase setup end

# Phase A: kernel-path input ONLY (simulated physical mouse + keyboard)
phase phys start
psend "move 120 60";  sleep 0.25
psend "move -60 40";  sleep 0.25
psend "click 0x110";  sleep 0.3
psend "scroll 3";     sleep 0.3
psend "type physalpha"; sleep 0.6
phase phys end

# Phase B: EIS virtual input ONLY
phase virt start
vsend "rel 80 40";    sleep 0.25
vsend "rel -40 25";   sleep 0.25
vsend "click";        sleep 0.3
vsend "scroll -120";  sleep 0.3
vsend "type virtbeta"; sleep 0.6
phase virt end

# Phase C: BOTH SIMULTANEOUSLY — interleaved with tight timing
phase both start
# C0: focus probe — a key typed by the virtual path must reach the target
vsend "type zz"
sleep 0.4
# C1: opposing pointer motions at the same time
psend "move 50 0";    vsend "rel -50 0";  sleep 0.25
psend "move -50 0";   vsend "rel 50 0";   sleep 0.25
# C2: clicks from both sources (attribution: sim=right, virt=left).
# NOTE: clicks from two devices within <~30ms can be swallowed at the window
# gesture level (docs/TESTING.md); realistic spacing delivers both reliably.
psend "click 0x111"; sleep 0.12; vsend "click"; sleep 0.25
# C3a: physical-path typing alone (attribution: contiguous word in entry)
psend "type simgamma"; sleep 0.6
# C3b: virtual-path typing alone (attribution: contiguous word in entry)
vsend "type vrtdelta"; sleep 0.6
# C3c: BOTH type simultaneously (attribution: >=4 KEYs, same-ms interleaving)
psend "type xx" & J1=$!
vsend "type yy" & J2=$!
wait $J1 $J2
sleep 0.5
# C4: modifier held on physical path while virtual types (cross-source modifiers)
psend "hold 42 700" & J3=$!
sleep 0.1
vsend "type shifttest" & J4=$!
wait $J3 $J4
sleep 0.6
# C5: scroll from both (libei wants discrete values like ±120)
psend "scroll 3";     vsend "scroll -120";  sleep 0.4
phase both end

echo "      phases complete"

# ---------------------------------------------------------------- finish
echo "[6/6] collecting results..."
sleep 1
kill -USR1 "$TARGET_PID" 2>/dev/null || true
sleep 0.5

echo
echo "Logs in $OUT:"
ls -la "$OUT"
echo
echo "Run: python3 $HERE/analyze.py $OUT"
