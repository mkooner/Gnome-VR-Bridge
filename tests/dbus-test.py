#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""
dbus-test.py — verify the gnome-vr-bridge D-Bus service.

Uses python3-dbus for typed calls (no busctl output parsing).

Non-destructive by default. Destructive checks are opt-in:
  --reconnect   calls Reconnect (tears down session, raises consent dialog)
  --quit        calls Quit (shuts the daemon down)

Usage: ./dbus-test.py [--reconnect] [--quit]
"""
import json
import sys
import time

import dbus
import dbus.exceptions

BUS_NAME = "io.github.gnomevrbridge"
OBJ_PATH = "/io/github/gnomevrbridge"
IFACE = "io.github.gnomevrbridge.Service1"

PASS = 0
FAIL = 0


def check(desc, fn):
    """Run fn(); PASS on no exception, FAIL with the error otherwise."""
    global PASS, FAIL
    try:
        fn()
        print(f"  [PASS] {desc}")
        PASS += 1
    except Exception as e:  # noqa: BLE001 — test harness reports any failure
        print(f"  [FAIL] {desc}: {e}")
        FAIL += 1


def main():
    args = sys.argv[1:]
    bus = dbus.SessionBus()

    print("=== gnome-vr-bridge D-Bus service test ===")

    print("-- service presence --")

    def owned():
        if not bus.name_has_owner(BUS_NAME):
            raise AssertionError(f"{BUS_NAME} not owned on session bus")

    check(f"bus name {BUS_NAME} owned", owned)

    obj = bus.get_object(BUS_NAME, OBJ_PATH)
    props = dbus.Interface(obj, "org.freedesktop.DBus.Properties")
    iface = dbus.Interface(obj, IFACE)

    def introspects():
        introspector = dbus.Interface(obj, "org.freedesktop.DBus.Introspectable")
        xml = introspector.Introspect()
        for member in ("GetStatus", "Quit", "Reconnect",
                       "State", "AwaitingApproval", "DebugLogging", "StatusJson"):
            if member not in xml:
                raise AssertionError(f"{member} missing from introspection XML")

    check(f"object at {OBJ_PATH} introspects with all members", introspects)

    print("-- properties --")
    state = None

    def get_state():
        nonlocal state
        state = str(props.Get(IFACE, "State"))
        assert state, "State is empty"

    check("State property readable", get_state)
    print(f"         State = {state}")

    def get_awaiting():
        v = props.Get(IFACE, "AwaitingApproval")
        # python-dbus returns dbus.Boolean (int subclass), not Python bool
        assert int(v) in (0, 1), f"AwaitingApproval not boolean-like: {v!r}"

    check("AwaitingApproval property readable (bool)", get_awaiting)

    status_json = None

    def get_status_json():
        nonlocal status_json
        raw = str(props.Get(IFACE, "StatusJson"))
        status_json = json.loads(raw)  # raises on invalid JSON
        assert "state" in status_json and "stats" in status_json

    check("StatusJson is valid JSON with state+stats", get_status_json)

    print("-- property set (DebugLogging round-trip) --")
    orig = props.Get(IFACE, "DebugLogging")

    def round_trip():
        props.Set(IFACE, "DebugLogging", dbus.Boolean(False))
        time.sleep(0.3)  # let the main thread process the command
        now = bool(props.Get(IFACE, "DebugLogging"))
        assert not now, f"expected False, got {now!r}"
        props.Set(IFACE, "DebugLogging", dbus.Boolean(bool(orig)))

    check(f"DebugLogging set false + restored (orig={orig})", round_trip)

    print("-- methods --")

    def peer_ping():
        peer = dbus.Interface(obj, "org.freedesktop.DBus.Peer")
        peer.Ping()

    check("Peer.Ping", peer_ping)

    def get_status():
        d = json.loads(str(iface.GetStatus()))
        assert "state" in d and "stats" in d, "GetStatus JSON missing fields"

    check("GetStatus returns valid JSON", get_status)

    if "--reconnect" in args:
        print("-- Reconnect (DESTRUCTIVE: new consent dialog) --")

        def do_reconnect():
            iface.Reconnect()

        check("Reconnect method call", do_reconnect)
        time.sleep(2)
        new_state = str(props.Get(IFACE, "State"))

        def check_connecting():
            assert new_state == "connecting", f"expected 'connecting', got {new_state!r}"

        check(f"State == 'connecting' after Reconnect (got {new_state!r})", check_connecting)

    if "--quit" in args:
        print("-- Quit (DESTRUCTIVE: daemon shuts down) --")

        def do_quit():
            iface.Quit()

        check("Quit method call", do_quit)
        time.sleep(1.5)

        def name_gone():
            assert not bus.name_has_owner(BUS_NAME), "bus name still owned"

        check("bus name released after Quit", name_gone)

    print()
    print(f"=== D-Bus test: PASS={PASS} FAIL={FAIL} ===")
    return 0 if FAIL == 0 else 1


if __name__ == "__main__":
    sys.exit(main())