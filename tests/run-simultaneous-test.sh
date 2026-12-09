#!/usr/bin/env bash
#
# run-simultaneous-test.sh — automated simultaneous input verification.
#
# Proves that kernel-path input (uinput-sim, indistinguishable from physical
# hardware at the libinput level) and EIS virtual input (eis-proto) both
# reach the same focused GNOME window at the same time, observed independently
# by Mutter's input capture (capture-observe) and by the test target app.
#
# Usage: ./run-simultaneous-test.sh [outdir]
#
set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(dirname "$HERE")"
OUT="${1:-/tmp/opencode/simtest-$(date +%s)}"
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
echo "[1/6] starting test target window..."
python3 "$HERE/test-target.py" "$OUT/target.log" > "$OUT/target-stdout.log" 2>&1 &
TARGET_PID=$!
sleep 2.5
if ! kill -0 "$TARGET_PID" 2>/dev/null; then
	echo "FATAL: test target failed to start"; cat "$OUT/target-stdout.log"; exit 1
fi

# ---------------------------------------------------------------- 2. observer
echo "[2/6] starting input capture observer..."
echo "[2/6] NOTE: during capture the cursor becomes invisible (mutter behavior);"
echo "[2/6]       do NOT press keyboard shortcuts during the run."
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
echo "      observer running (pid $OBS_PID)"

# ---------------------------------------------------------------- 3+4. input daemons
# The virtual input daemon can be reused if start-vr-input.sh already ran one
# (its consent dialog waits indefinitely; the daemon holds the session for its
# whole lifetime). Otherwise start our own (dialog appears, must be approved).
GVRB_DIR=/tmp/opencode/gvrb
REUSE_PROTO=0
if [ -p "$GVRB_DIR/proto.in" ] && [ -f "$GVRB_DIR/proto.pid" ] \
   && kill -0 "$(cat "$GVRB_DIR/proto.pid")" 2>/dev/null; then
	REUSE_PROTO=1
fi

PROTO_STARTED=0
if [ "$REUSE_PROTO" = "1" ]; then
	PROTO_FIFO="$GVRB_DIR/proto.in"
	PROTO_STARTED=0
	echo "[3/6] reusing existing virtual input daemon (pid $(cat "$GVRB_DIR/proto.pid"))"
else
	echo "[3/6] starting EIS virtual input daemon (eis-proto --serve)..."
	echo "[3/6] NOTE: a portal permission dialog may appear — please allow it."
	# NOTE: opening a FIFO for reading blocks until a writer appears, so start
	# the daemon first, then open a persistent writer fd (4) to complete the
	# rendezvous. Persistent writer prevents premature EOF on the daemon.
	"$ROOT/prototype/eis-proto" --serve < "$PROTO_FIFO" > "$OUT/proto.log" 2>&1 &
	PROTO_PID=$!
	PROTO_STARTED=1
	exec 4> "$PROTO_FIFO"
fi

echo "[4/6] starting uinput simulator (kernel-path 'physical' input)..."
"$HERE/uinput-sim" --serve < "$SIM_FIFO" > "$OUT/sim.log" 2>&1 &
SIM_PID=$!
exec 3> "$SIM_FIFO"

psend() { echo "$1" >&3; }
if [ "$REUSE_PROTO" = "1" ]; then
	vsend() { echo "$1" > "$PROTO_FIFO"; }
else
	vsend() { echo "$1" >&4; }
fi

if [ "$REUSE_PROTO" = "1" ]; then
	# daemon exists; it may still be waiting for consent dialog approval
	READY=0
	for i in $(seq 1 180); do
		grep -q "device resumed.*virtual keyboard" "$GVRB_DIR/proto.log" 2>/dev/null && { READY=1; break; }
		kill -0 "$(cat "$GVRB_DIR/proto.pid")" 2>/dev/null || break
		sleep 1
	done
	if [ "$READY" != "1" ]; then
		echo "FATAL: virtual input daemon not ready (consent dialog pending?)"
		cat "$GVRB_DIR/proto.log" 2>/dev/null
		exit 1
	fi
	echo "      virtual input ready (reused daemon)"
else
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

for i in $(seq 1 30); do
	grep -q "created gvrb-sim" "$OUT/sim.log" 2>/dev/null && break
	sleep 0.5
done
if ! grep -q "created gvrb-sim" "$OUT/sim.log" 2>/dev/null; then
	echo "FATAL: uinput simulator failed"; echo "--- sim.log:"; cat "$OUT/sim.log"; exit 1
fi
echo "      simulator ready"

# ---------------------------------------------------------------- 5. phases
echo "[5/6] running input phases (do not touch mouse/keyboard!)"

# Phase 0a: activate input capture by entering the barrier hit box with the
# virtual absolute pointer. The barrier spans logical y 400-1300 on the left
# edge; the sweep covers both logical and physical (scale 1.25) coordinate
# interpretations of the EIS absolute pointer. Mutter only forwards captured
# events after a barrier hit.
phase activate start
for y in 500 650 800 950 1100 1250; do
	vsend "abs 1 $y"
	sleep 0.15
done
sleep 1.0
if grep -qE "MOTION|KEY|BUTTON" "$OUT/capture.log" 2>/dev/null; then
	echo "      input capture activated (events flowing)"
else
	echo "      WARN: no captured events after barrier sweep — capture may not be"
	echo "      activated; target-app checks below still validate event delivery"
fi
phase activate end

# Phase 0: park the virtual cursor at screen center (over the test window)
phase setup start
vsend "abs 1536 864"
sleep 0.5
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
# C1: opposing pointer motions at the same time (attribution: dx sign)
psend "move 50 0";    vsend "rel -50 0";  sleep 0.25
psend "move -50 0";   vsend "rel 50 0";   sleep 0.25
# C2: clicks from both sources back to back (attribution: sim=right, virt=left)
psend "click 0x111";  vsend "click";      sleep 0.25
# C3a: physical-path typing alone (attribution: contiguous word in entry)
psend "type simgamma"; sleep 0.6
# C3b: virtual-path typing alone (attribution: contiguous word in entry)
vsend "type vrtdelta"; sleep 0.6
# C3c: BOTH type simultaneously (attribution: >=4 KEYs in the tight window)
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

# ---------------------------------------------------------------- 6. finish
echo "[6/6] collecting results..."
sleep 1
kill -USR1 "$TARGET_PID" 2>/dev/null || true
sleep 0.5
kill "$OBS_PID" 2>/dev/null || true
sleep 0.5

echo
echo "Logs in $OUT:"
ls -la "$OUT"
echo
echo "Run: python3 $HERE/analyze.py $OUT"
