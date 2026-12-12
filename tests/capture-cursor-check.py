#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""capture-cursor-check — capture the desktop with an EMBEDDED-cursor
ScreenCast stream (exactly what SteamVR's desktop view requests) and save
frames so the number of rendered cursors can be counted/inspected.

Uses Mutter's org.gnome.Mutter.ScreenCast D-Bus API directly (session bus,
no portal consent dialog). NOTE the two different cursor-mode enums:

  mutter D-Bus : 0=hidden, 1=embedded, 2=metadata
  portal       : 0=hidden, 1=metadata, 2=embedded   (bitmask 1/2/4)

SteamVR's CDesktopCapturePipeWire requests portal mode 2 = EMBEDDED, which
is mutter mode 1 — the default here.

Mutter screencast streams are damage-driven: frames are only produced when
the screen changes. With --inject, pointer motion is injected through the
gnome-vr-bridge daemon while capturing (this both drives damage and places
the cursor at a known position).

Usage:
  tests/capture-cursor-check.py                 # idle capture, 6 frames
  tests/capture-cursor-check.py --inject        # inject motion during capture
  tests/capture-cursor-check.py --mode 0        # hidden-cursor comparison
"""

import argparse
import os
import socket
import subprocess
import sys
import time

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib  # noqa: E402

BUS = "org.gnome.Mutter.ScreenCast"
ROOT_PATH = "/org/gnome/Mutter/ScreenCast"
MGR_IFACE = "org.gnome.Mutter.ScreenCast"
SESS_IFACE = "org.gnome.Mutter.ScreenCast.Session"
CONNECTOR = "DP-1"


def log(msg):
    print(f"[cap] {msg}", flush=True)


def daemon_socket():
    runtime = os.environ.get("XDG_RUNTIME_DIR", f"/tmp/gnome-vr-bridge-{os.getuid()}")
    return os.path.join(runtime, "gnome-vr-bridge", "input.sock")


def inject(cmds):
    """Send commands to the bridge daemon; returns True on success."""
    try:
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(daemon_socket())
        s.settimeout(5.0)
        for line in cmds:
            s.sendall((line + "\n").encode())
            s.recv(65536)
        s.close()
        return True
    except OSError as e:
        log(f"inject failed: {e}")
        return False


class Capture:
    def __init__(self, mode, nframes, outdir):
        self.mode = mode
        self.nframes = nframes
        self.outdir = outdir
        self.conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.session_path = None
        self.node_id = None
        self.signals = []

    def call(self, dest, path, iface, method, params=None, timeout=-1):
        return self.conn.call_sync(dest, path, iface, method, params, None,
                                   Gio.DBusCallFlags.NONE, timeout, None)

    def run(self, inject_cmds=None):
        os.makedirs(self.outdir, exist_ok=True)
        try:
            # 1. session
            reply = self.call(BUS, ROOT_PATH, MGR_IFACE, "CreateSession",
                              GLib.Variant("(a{sv})", ({},)))
            self.session_path = reply.unpack()[0]
            log(f"session {self.session_path}")

            # 2. watch for the PipeWire node
            self.conn.signal_subscribe(BUS, SESS_IFACE, None, self.session_path,
                                       None, Gio.DBusSignalFlags.NONE,
                                       self._on_signal, None)

            # 3. record the monitor with the requested cursor mode
            reply = self.call(BUS, self.session_path, SESS_IFACE, "RecordMonitor",
                              GLib.Variant("(sa{sv})", (CONNECTOR,
                                                        {"cursor-mode": GLib.Variant("u", self.mode)})))
            stream_path = reply.unpack()[0]
            log(f"stream {stream_path} (cursor-mode={self.mode})")

            # 4. start
            self.call(BUS, self.session_path, SESS_IFACE, "Start")
            log("session started — waiting for PipeWire node ...")

            # 5. wait for the node id (signal-driven, 10 s cap)
            loop = GLib.MainLoop()
            deadline = time.monotonic() + 10
            self._loop = loop

            def check():
                if self.node_id is not None or time.monotonic() > deadline:
                    loop.quit()
                return True

            GLib.timeout_add(100, check)
            loop.run()
            if self.node_id is None:
                log(f"no PipeWireStreamAdded within 10s; signals seen: {self.signals}")
                return False

            # 6. grab frames
            loc = os.path.join(self.outdir, "frame%02d.png")
            cmd = ["gst-launch-1.0", "-q", "pipewiresrc", f"path={self.node_id}",
                   "do-timestamp=true", f"num-buffers={self.nframes}", "!",
                   "videoconvert", "!", "pngenc", "!", "multifilesink", f"location={loc}"]
            log(f"grabbing {self.nframes} frames (node {self.node_id}) ...")

            if inject_cmds:
                # start gst in background, inject motion to drive damage
                proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL,
                                        stderr=subprocess.PIPE, text=True)
                time.sleep(1.0)
                for c in inject_cmds:
                    log(f"inject: {c}")
                    inject([c])
                    time.sleep(0.4)
                # keep damage coming while gst waits for buffers
                end = time.monotonic() + 20
                i = 0
                while proc.poll() is None and time.monotonic() < end:
                    inject([f"rel {8 if i % 2 == 0 else -8} 5"])
                    i += 1
                    time.sleep(0.3)
                try:
                    _, err = proc.communicate(timeout=10)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    _, err = proc.communicate()
                if proc.returncode != 0:
                    log(f"gst failed: {(err or '').strip().splitlines()[-1:]}")
                    return False
            else:
                # idle capture: still need damage — a single abs jump warps
                # the cursor (damage) but produces few frames; nudge with rel
                r = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
                if r.returncode != 0:
                    log(f"gst failed (no damage? try --inject): "
                        f"{(r.stderr or '').strip().splitlines()[-1:]}")
                    return False

            frames = sorted(f for f in os.listdir(self.outdir) if f.endswith(".png"))
            log(f"frames saved to {self.outdir}: {frames}")
            return True
        finally:
            self._close()

    def _on_signal(self, conn, sender, path, iface, signal, params, data):
        self.signals.append(signal)
        if signal == "PipeWireStreamAdded":
            self.node_id = params.unpack()[0]
            log(f"PipeWire node {self.node_id}")
        elif self._loop is not None and signal == "Closed":
            log("session closed externally")
            self._loop.quit()

    def _close(self):
        if not self.session_path:
            return
        for method in ("Stop", "Close"):
            try:
                self.call(BUS, self.session_path, SESS_IFACE, method, timeout=5000)
            except GLib.Error:
                pass
        self.session_path = None


def main():
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--mode", type=int, default=1,
                    help="mutter cursor-mode: 0=hidden 1=embedded 2=metadata (default 1)")
    ap.add_argument("--frames", type=int, default=6)
    ap.add_argument("--outdir", default="/tmp/opencode/gvrb/cursor-check")
    ap.add_argument("--inject", action="store_true",
                    help="inject motion via the bridge daemon during capture")
    args = ap.parse_args()

    cmds = None
    if args.inject:
        cmds = ["abs 1280 720"]  # logical center — cursor lands at a known spot

    cap = Capture(args.mode, args.frames, args.outdir)
    ok = cap.run(inject_cmds=cmds)
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
