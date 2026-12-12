#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-only
# run-vr-simulation.sh — full-loop simulation WITHOUT SteamVR or VR hardware.
#
# Objective: prove the GNOME pointer and the VR controller cursor are ALWAYS
# in sync — the pointer is continuously at the coordinates the controller's
# aim maps to (same source pose, same mapping, no divergence/drift/stall).
#
# Chain exercised (all real code):
#   mock OpenVR runtime (tests/mock-vrclient: scripted PSVR2-style poses +
#   actions, loaded via VR_OVERRIDE by the openvr_sys loader inside the real
#   vr-forward binary) → REAL forwarder live loop (roles, preflight, laser
#   math, serialization, socket) → REAL daemon → EIS → Mutter → GNOME
#   pointer, sampled continuously via the diagnostics D-Bus and audited
#   against the scripted aim by tests/vr-sim-analysis.py.
#
# Scripted session (~43 s): center hold → horizontal sweep → vertical sweep
# → circle → two diagonal holds → near-edge holds → TRUE-edge holds beyond
# the vertical cone (y=0 / y=H−1) → all four CORNER holds (x AND y beyond
# the cones → the screen edge is the only stop) → center recovery with a
# trigger pulse (click). The right-controller role index flips 2→3 at t=3 s
# to prove role re-resolution.
#
# Usage: bash tests/run-vr-simulation.sh
# Note: the pointer is SHARED — this moves it for ~45 s. Do not run while
# the physical mouse is in use.
set -u
cd "$(dirname "$0")/.."

RT=/tmp/opencode/mock-vr-runtime
BIN="${VR_FORWARD:-$HOME/.local/share/gnome-shell/extensions/gnome-vr-bridge@localhost/bin/vr-forward}"
SOCK="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/gnome-vr-bridge/input.sock"
LOG=/tmp/opencode/vr-sim-forward.log
SAMPLES=/tmp/opencode/vr-sim-samples.tsv

[ -x "$BIN" ] || { echo "FAIL: vr-forward not found at $BIN"; exit 1; }
[ -S "$SOCK" ] || { echo "FAIL: daemon socket missing at $SOCK"; exit 1; }

# 1. build + stage the mock runtime (loader expects <runtime>/bin/linux64/vrclient.so)
if [ ! -f tests/mock-vrclient/target/release/libvrclient.so ]; then
  echo "=== building mock runtime ==="
  (cd tests/mock-vrclient && cargo build --release) || exit 1
fi
mkdir -p "$RT/bin/linux64"
cp tests/mock-vrclient/target/release/libvrclient.so "$RT/bin/linux64/vrclient.so"
rm -f "$RT/t0.txt" "$LOG" "$SAMPLES"

# 2. daemon state before (counters + readiness)
read -r CLICKS_BEFORE BUTTONS_BEFORE STATE <<EOF
$(python3 - "$SOCK" <<'PY'
import socket, sys, json
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(5)
s.connect(sys.argv[1]); s.sendall(b"status\n")
buf = b""
while b"\n" not in buf:
    chunk = s.recv(65536)
    if not chunk: break
    buf += chunk
st = json.loads(buf.decode().strip())
stats = st.get("stats", {})
print(stats.get("clicks", 0), stats.get("buttons", 0), st.get("state", "?"))
PY
)
EOF
echo "daemon state: $STATE · clicks before: $CLICKS_BEFORE · buttons before: $BUTTONS_BEFORE"
[ "$STATE" = "ready" ] || echo "note: daemon not 'ready' — commands may be gated"

# 3. run the REAL forwarder (live loop, same mode the daemon's vrwatch
#    spawns) against the mock runtime
echo "=== starting vr-forward forward against the mock runtime ==="
VR_OVERRIDE="$RT" "$BIN" forward >"$LOG" 2>&1 &
FPID=$!

# 4. sample the GNOME pointer continuously (every 0.2 s, ~43 s)
python3 - <<'PY' &
import subprocess, time, re
out = open("/tmp/opencode/vr-sim-samples.tsv", "w")
end = time.time() + 43
while time.time() < end:
    try:
        r = subprocess.run(
            ["gdbus", "call", "--session", "--dest", "io.github.gnomevrbridge.Shell",
             "--object-path", "/io/github/gnomevrbridge/Shell",
             "--method", "io.github.gnomevrbridge.ShellDiagnostics.GetPointerPosition"],
            capture_output=True, text=True, timeout=5)
        m = re.findall(r'-?[0-9]+\.?[0-9]*', r.stdout)
        if len(m) >= 2:
            out.write(f"{time.time()}\t{m[0]}\t{m[1]}\n"); out.flush()
    except Exception:
        pass
    time.sleep(0.2)
PY
SAMPLER=$!

# 5. let the scripted session finish, then stop the forwarder
sleep 43
kill "$FPID" 2>/dev/null; wait "$FPID" 2>/dev/null
kill "$SAMPLER" 2>/dev/null; wait "$SAMPLER" 2>/dev/null

# 6. daemon counters after
read -r CLICKS_AFTER BUTTONS_AFTER <<EOF
$(python3 - "$SOCK" <<'PY'
import socket, sys, json
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.settimeout(5)
s.connect(sys.argv[1]); s.sendall(b"status\n")
buf = b""
while b"\n" not in buf:
    chunk = s.recv(65536)
    if not chunk: break
    buf += chunk
stats = json.loads(buf.decode().strip()).get("stats", {})
print(stats.get("clicks", 0), stats.get("buttons", 0))
PY
)
EOF

# 7. continuous sync audit
python3 tests/vr-sim-analysis.py "$RT/t0.txt" "$SAMPLES" "$LOG" \
  "$CLICKS_BEFORE" "$BUTTONS_BEFORE" "$CLICKS_AFTER" "$BUTTONS_AFTER"