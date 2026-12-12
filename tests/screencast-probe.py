#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""screencast-probe — diagnose ScreenCast portal capture for VR desktop viewing.

Reproduces exactly what Steam's CDesktopCapturePipeWire does (CreateSession ->
SelectSources(types=MONITOR, cursor_mode=N) -> Start) and optionally inspects
the live PipeWire graph to verify the capture stream exists and delivers
frames (ruling out green/uninitialized buffers).

Background: SteamVR desktop capture failed on 2026-12-09 with
  "Failed to request the sources: ... InvalidArgument: Unavailable cursor mode 2"
The portal frontend validates cursor_mode against the backend's
AvailableCursorModes bitmask (1=Hidden, 2=Embedded, 4=Metadata) and rejects
requests for modes that are not advertised. See docs/PIPEWIRE_DIAGNOSTICS.md.

Portal calling convention (xdg-desktop-portal 1.22, interface v5): methods
return the Request object path directly; the real result (response code +
results vardict) arrives via the Request::Response signal on that path, which
may fire while the call itself is still blocked on user consent.

Usage:
  tests/screencast-probe.py                     # test cursor_mode=2 (Steam's exact request)
  tests/screencast-probe.py --modes 1,2,4       # sweep modes (one consent dialog each!)
  tests/screencast-probe.py --capture           # + inspect PipeWire graph while live
  tests/screencast-probe.py --capture --grab    # + save real frames and check pixels

Exit code: 0 if at least one mode started successfully, 1 otherwise.
"""

import argparse
import json
import os
import subprocess
import sys
import time

import gi

gi.require_version("Gio", "2.0")
from gi.repository import Gio, GLib  # noqa: E402

PORTAL = "org.freedesktop.portal.Desktop"
PORTAL_PATH = "/org/freedesktop/portal/desktop"
IFACE = "org.freedesktop.portal.ScreenCast"
MODE_NAMES = {0: "implicit-default", 1: "Hidden", 2: "Embedded", 4: "Metadata"}


def log(msg):
    print(f"[probe] {msg}", flush=True)


def mask_str(mask):
    parts = [name for bit, name in ((1, "Hidden"), (2, "Embedded"), (4, "Metadata")) if mask & bit]
    return "|".join(parts) or "none"


class Probe:
    def __init__(self):
        self.conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
        self.sender = self.conn.get_unique_name().lstrip(":").replace(".", "_")
        props = self.conn.call_sync(PORTAL, PORTAL_PATH, "org.freedesktop.DBus.Properties", "GetAll",
                                    GLib.Variant("(s)", (IFACE,)), None, Gio.DBusCallFlags.NONE, -1, None)
        d = props.unpack()[0]
        ver = d.get("version")
        self.version = ver.value() if hasattr(ver, "value") else ver
        acm = d.get("AvailableCursorModes")
        self.advertised = acm.value() if hasattr(acm, "value") else (acm or 0)
        log(f"frontend {IFACE} v{self.version}: AvailableCursorModes={self.advertised} "
            f"({mask_str(self.advertised)})")
        self.n = 0
        self.loop = None
        self.pending = {}

    # -- low-level portal call --------------------------------------------
    def _next(self, prefix):
        self.n += 1
        return f"{prefix}{self.n}"

    def step(self, method, params, timeout=150):
        """Make a portal call and return (response, results) from the Response signal.

        Subscribes to *all* portal Request responses first (consent may complete
        while call_sync is still blocked), then correlates by request path.
        Responses for OTHER paths (stale requests from earlier runs/apps) are
        recorded but must NOT end this step's wait.
        Raises GLib.Error for call-level rejections (e.g. InvalidArgument).
        """
        self.pending = {}
        self.loop = None
        self.req_path = None

        def on_sig(*a):
            # a = (conn, sender, path, iface, signal, params[, user_data])
            self.pending[a[2]] = a[5].unpack()
            log(f"  (Response signal on {a[2]}: response={self.pending[a[2]][0]})")
            if (self.req_path is not None and a[2] == self.req_path
                    and self.loop is not None and self.loop.is_running()):
                self.loop.quit()

        sub = self.conn.signal_subscribe(PORTAL, "org.freedesktop.portal.Request", "Response", None, None,
                                         Gio.DBusSignalFlags.NONE, on_sig, None)
        try:
            t_call = time.monotonic()
            reply = self.conn.call_sync(PORTAL, PORTAL_PATH, IFACE, method, params, None,
                                        Gio.DBusCallFlags.NONE, timeout * 1000, None)
            self.req_path = reply.unpack()[0]
            log(f"  ({method} -> request {self.req_path}, call returned in "
                f"{time.monotonic() - t_call:.1f}s)")
            if self.req_path not in self.pending:
                self._wait(timeout)
            if self.req_path not in self.pending:
                raise TimeoutError(f"no Response for {method} within {timeout}s "
                                   f"(is the consent dialog on screen waiting for a click?)")
            return self.pending[self.req_path]
        finally:
            self.conn.signal_unsubscribe(sub)

    def _quit_loop(self):
        if self.loop is not None and self.loop.is_running():
            self.loop.quit()
        return False

    def _wait(self, timeout):
        """Run the main loop for up to `timeout` seconds; remove the timer after."""
        self.loop = GLib.MainLoop()
        src = GLib.timeout_add_seconds(timeout, self._quit_loop)
        try:
            self.loop.run()
        finally:
            self.loop = None
            GLib.Source.remove(src)

    # -- flow ---------------------------------------------------------------
    def run_mode(self, mode, capture, grab, nframes, outdir):
        self.ok = False
        self.mode = mode
        self.session_handle = None
        self.t0 = time.monotonic()
        try:
            self._create_session()
            self._select_sources()
            self._start(capture, grab, nframes, outdir)
        except (GLib.Error, TimeoutError) as e:
            msg = getattr(e, "message", str(e))
            log(f"FAIL ({self.step_name}): {msg}")
            if "cursor_mode" in msg or "InvalidArgument" in msg:
                log("       ^ this is exactly Steam's failure mode: the requested mode is")
                log(f"         not in AvailableCursorModes={self.advertised} ({mask_str(self.advertised)})")
            self._close_session()
        return self.ok

    def _create_session(self):
        self.step_name = "CreateSession"
        params = GLib.Variant("(a{sv})", ({"handle_token": GLib.Variant("s", self._next("gvrb")),
                                           "session_handle_token": GLib.Variant("s", self._next("gvrbss"))},))
        response, results = self.step("CreateSession", params, timeout=30)
        if response != 0:
            raise RuntimeError(f"CreateSession denied (response={response})")
        self.session_handle = results["session_handle"]
        log(f"session {self.session_handle}")

    def _select_sources(self):
        self.step_name = "SelectSources"
        params = GLib.Variant("(oa{sv})", (self.session_handle,
                                           {"handle_token": GLib.Variant("s", self._next("gvrb")),
                                            "types": GLib.Variant.new_uint32(1),  # MONITOR
                                            "multiple": GLib.Variant("b", False),
                                            "cursor_mode": GLib.Variant.new_uint32(self.mode)}))
        log(f"SelectSources types=MONITOR cursor_mode={self.mode} ({MODE_NAMES.get(self.mode)}) ...")
        response, results = self.step("SelectSources", params)
        if response != 0:
            raise RuntimeError(f"SelectSources denied (response={response})")
        log(f"sources accepted in {time.monotonic() - self.t0:.1f}s "
            f"(result keys: {', '.join(sorted(results)) or 'none'})")

    def _start(self, capture, grab, nframes, outdir):
        self.step_name = "Start"
        params = GLib.Variant("(osa{sv})", (self.session_handle, "",
                                            {"handle_token": GLib.Variant("s", self._next("gvrb"))}))
        log("Start (consent/source-selection dialog appears here, if any) ...")
        response, results = self.step("Start", params, timeout=240)
        if response != 0:
            raise RuntimeError(f"Start denied (response={response})")
        streams = results.get("streams", [])
        log(f"STARTED in {time.monotonic() - self.t0:.1f}s — {len(streams)} stream(s)")
        self.node_ids = []
        for node_id, props in streams:
            self.node_ids.append(node_id)
            interesting = {k: v for k, v in props.items()
                           if k in ("width", "height", "framerate", "format", "position", "media_type",
                                    "pipewire-serial", "node.name", "node.description")}
            log(f"  node {node_id}: {interesting}")
        if results.get("restore_token"):
            log("  (restore_token issued — apps can persist access with it)")
        self.ok = True
        if capture:
            self._inspect_pipewire(grab, nframes, outdir)
        self._close_session()

    # -- PipeWire inspection -------------------------------------------------
    def _inspect_pipewire(self, grab, nframes, outdir):
        time.sleep(1.0)  # let the stream come up
        try:
            dump = json.loads(subprocess.run(["pw-dump"], capture_output=True, text=True, timeout=10).stdout)
        except Exception as e:
            return log(f"pw-dump failed: {e}")
        found = False
        for obj in dump:
            p = obj.get("info", {}).get("props", {}) or obj.get("props", {}) or {}
            name = str(p.get("node.name", "") or p.get("media.name", "") or p.get("application.name", ""))
            cls = str(p.get("media.class", ""))
            if "Video" in cls and ("Stream" in cls or "Capture" in str(p.get("media.category", ""))
                                   or any(s in name.lower() for s in ("screen", "cast", "portal", "gnome",
                                                                       "screencast", "capture"))):
                found = True
                log(f"  PW node {obj.get('id')}: {name or '(unnamed)'} class={cls} "
                    f"category={p.get('media.category')} role={p.get('media.role')}")
                for k in ("node.size", "width", "height", "framerate", "format", "video.format",
                          "stream.properties", "pipewire-serial"):
                    if k in p:
                        log(f"      {k} = {p[k]}")
        if not found:
            log("  no capture Video node found in pw-dump (stream may live in a portal-private graph)")
        if grab and self.node_ids:
            self._grab_frames(self.node_ids[0], nframes, outdir)

    def _grab_frames(self, node_id, nframes, outdir):
        os.makedirs(outdir, exist_ok=True)
        loc = os.path.join(outdir, "frame%02d.png")
        cmd = ["gst-launch-1.0", "-q", "pipewiresrc", f"path={node_id}", "do-timestamp=true",
               f"num-buffers={nframes}", "!", "videoconvert", "!", "pngenc", "!", "multifilesink", f"location={loc}"]
        log("  grabbing frames via pipewiresrc ...")
        try:
            r = subprocess.run(cmd, capture_output=True, text=True, timeout=30)
        except subprocess.TimeoutExpired:
            return log("  frame grab timed out (node not reachable via path= ?)")
        if r.returncode != 0:
            tail = (r.stderr or "").strip().splitlines()
            return log(f"  frame grab failed: {tail[-1] if tail else '?'}")
        self._analyze_frames(outdir, nframes)

    def _analyze_frames(self, outdir, nframes):
        try:
            from PIL import Image, ImageStat
        except ImportError:
            return log("  (PIL missing — frames saved but not analyzed)")
        for i in range(nframes):
            f = os.path.join(outdir, f"frame{i:02d}.png")
            if not os.path.exists(f):
                continue
            img = Image.open(f).convert("RGB")
            r, g, b = ImageStat.Stat(img).mean
            verdict = "GREEN/BLANK?" if (g > r * 1.5 and g > b * 1.5) else "looks like real content"
            log(f"  frame{i:02d}: {img.size} mean RGB=({r:.0f},{g:.0f},{b:.0f}) -> {verdict}")

    # -- lifecycle ------------------------------------------------------------
    def _close_session(self):
        if not self.session_handle:
            return
        try:
            self.conn.call_sync(PORTAL, self.session_handle, "org.freedesktop.portal.Session", "Close",
                                None, None, Gio.DBusCallFlags.NONE, -1, None)
            log("session closed")
        except GLib.Error as e:
            log(f"  (session close: {e.message})")
        self.session_handle = None


def main():
    ap = argparse.ArgumentParser(description="ScreenCast portal capture probe (Steam desktop-capture repro)")
    ap.add_argument("--modes", default="2", help="comma-separated cursor modes (bitmask values 1/2/4); "
                    "default 2 = Steam's exact request")
    ap.add_argument("--capture", action="store_true", help="inspect the PipeWire graph while the session is live")
    ap.add_argument("--grab", action="store_true", help="also save real frames (needs --capture)")
    ap.add_argument("--frames", type=int, default=3)
    ap.add_argument("--outdir", default="/tmp/opencode/gvrb/capture-probe")
    args = ap.parse_args()

    probe = Probe()
    modes = [int(m) for m in args.modes.split(",")]
    results = {}
    for mode in modes:
        note = "advertised" if probe.advertised & mode else "NOT advertised by portal"
        log(f"=== cursor_mode={mode} ({MODE_NAMES.get(mode, '?')}) [{note}] ===")
        results[mode] = probe.run_mode(mode, args.capture, args.grab, args.frames, args.outdir)

    print("\n[probe] summary:")
    for mode, ok in results.items():
        print(f"  cursor_mode {mode} ({MODE_NAMES.get(mode, '?')}): {'OK — session started' if ok else 'FAILED'}")
    sys.exit(0 if any(results.values()) else 1)


if __name__ == "__main__":
    main()
