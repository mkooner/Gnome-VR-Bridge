#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""
test-target.py — GTK4 test window for GNOME VR Bridge simultaneous-input tests.

Logs every mouse click and key press/release it receives to a log file with
absolute CLOCK_MONOTONIC millisecond timestamps (same time base as
capture-observe, eis-proto and uinput-sim), so automated analysis can prove
that events from physical-path and virtual-path input sources both arrived
at the same focused window.

Usage: test-target.py [logfile]
"""
import os
import sys
import time
import signal

import gi
gi.require_version("Gtk", "4.0")
from gi.repository import Gtk, Gdk, GLib, Gio

LOG_PATH = sys.argv[1] if len(sys.argv) > 1 else "/tmp/opencode/test-target.log"


def mono_ms():
    return int(time.monotonic() * 1000)


class Target:
    def __init__(self):
        self.logf = open(LOG_PATH, "a", buffering=1)
        self.clicks = 0
        self.keys = 0
        self.key_releases = 0
        self.log("INFO", f"test-target starting pid={os.getpid()} log={LOG_PATH}")

        app = Gtk.Application(application_id=None,
                              flags=Gio.ApplicationFlags.NON_UNIQUE)
        self.app = app
        app.connect("activate", self.on_activate)
        app.connect("shutdown", self.on_shutdown)

        # dump state on signals so the orchestrator can collect final state
        for sig in (signal.SIGUSR1, signal.SIGTERM):
            GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, sig, self.on_signal)

        app.run([sys.argv[0]])

    def log(self, event, detail):
        self.logf.write(f"{mono_ms()}\t{event}\t{detail}\n")
        self.logf.flush()

    def on_signal(self, *args):
        self.log("INFO", "termination signal received; dumping state")
        self.dump_state()
        self.app.quit()
        # hard-exit fallback: app.quit() alone has proven unreliable here
        GLib.timeout_add(500, lambda: os._exit(0))
        return GLib.SOURCE_REMOVE

    def dump_state(self):
        if getattr(self, "entry_dumped", False):
            return
        self.entry_dumped = True
        if hasattr(self, "entry"):
            try:
                self.log("ENTRY_TEXT", repr(self.entry.get_text()))
            except Exception as e:
                self.log("INFO", f"entry dump failed: {e}")
        self.log("INFO", f"final counters clicks={self.clicks} keys={self.keys} "
                         f"releases={self.key_releases}")

    def update_label(self):
        self.label.set_text(
            f"clicks={self.clicks}  keys={self.keys}  releases={self.key_releases}\n"
            "Click anywhere in this window / type on the keyboard."
        )

    def on_activate(self, app):
        win = Gtk.ApplicationWindow(application=app)
        win.set_title("VR Bridge Test Target")
        win.set_default_size(2400, 1600)
        self.win = win

        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
        box.set_margin_top(12)
        box.set_margin_bottom(12)
        box.set_margin_start(12)
        box.set_margin_end(12)
        win.set_child(box)

        self.label = Gtk.Label(label="click me / type here")
        self.label.set_wrap(True)
        box.append(self.label)

        # entry gives visible feedback for typed text
        self.entry = Gtk.Entry()
        self.entry.set_placeholder_text("typed text appears here")
        box.append(self.entry)

        # click-catching area (Gtk.EventBox was removed in GTK4; a Box works
        # as a gesture target)
        evb = Gtk.Box()
        evb.set_hexpand(True)
        evb.set_vexpand(True)
        box.append(evb)

        click = Gtk.GestureClick()
        click.set_button(0)  # all buttons

        def on_pressed(gesture, n_press, x, y):
            self.clicks += 1
            # n_press is the press COUNT (1=single); the BUTTON comes from
            # the gesture's current-button property (1=left,2=middle,3=right)
            button = gesture.get_current_button()
            btn = {1: "left", 2: "middle", 3: "right"}.get(button, f"btn{button}")
            self.log("CLICK", f"x={int(x)} y={int(y)} button={btn} count={self.clicks} npress={n_press}")
            # GTK's multipress counts consecutive presses within the
            # double-click window (XSETTINGS double-click time, 400 ms here)
            # as one gesture: n_press=2 means the app saw a DOUBLE-CLICK.
            if n_press >= 2:
                self.log("DOUBLE_CLICK", f"x={int(x)} y={int(y)} button={btn} npress={n_press}")
            self.update_label()

        def on_released(gesture, n_press, x, y):
            # fires when the button comes back up — a held-button sequence
            # (drag) shows as CLICK ... (motions) ... RELEASED
            button = gesture.get_current_button()
            btn = {1: "left", 2: "middle", 3: "right"}.get(button, f"btn{button}")
            self.log("RELEASED", f"x={int(x)} y={int(y)} button={btn} npress={n_press}")

        click.connect("pressed", on_pressed)
        click.connect("released", on_released)
        evb.add_controller(click)

        # window-level key capture (CAPTURE phase sees keys before the entry)
        kc = Gtk.EventControllerKey()
        kc.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)

        def key_name(keyval):
            try:
                return Gdk.key_name(keyval)
            except Exception:
                return f"0x{keyval:x}"

        def on_key_pressed(_c, keyval, keycode, state):
            self.keys += 1
            self.log("KEY", f"name={key_name(keyval)} keyval=0x{keyval:x} "
                            f"code={keycode} state={state} count={self.keys}")
            self.update_label()
            return False  # let the entry edit too

        def on_key_released(_c, keyval, keycode, state):
            self.key_releases += 1
            self.log("KEY_RELEASE", f"name={key_name(keyval)} keyval=0x{keyval:x} "
                                    f"code={keycode} state={state} count={self.key_releases}")
            return False

        kc.connect("key-pressed", on_key_pressed)
        kc.connect("key-released", on_key_released)
        win.add_controller(kc)

        # pointer enter/leave/motion tracking — tells the orchestrator when
        # the cursor is over this window and where (window-local coords)
        mc = Gtk.EventControllerMotion.new()
        self._last_motion_log = 0

        def on_enter(_c, x, y):
            self.log("ENTER", f"x={int(x)} y={int(y)}")

        def on_leave(_c):
            self.log("LEAVE", "-")

        def on_motion(_c, x, y):
            now = mono_ms()
            if now - self._last_motion_log >= 200:
                self._last_motion_log = now
                self.log("MOTION", f"x={int(x)} y={int(y)}")

        mc.connect("enter", on_enter)
        mc.connect("leave", on_leave)
        mc.connect("motion", on_motion)
        win.add_controller(mc)

        win.connect("destroy", lambda *_: self.dump_state())
        win.present()
        self.log("INFO", "window presented")

    def on_shutdown(self, app):
        self.dump_state()
        self.logf.close()


if __name__ == "__main__":
    Target()
