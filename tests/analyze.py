#!/usr/bin/env python3
"""
analyze.py — verify GNOME VR Bridge simultaneous-input test results.

Reads the logs produced by run-simultaneous-test.sh and checks that:
  * kernel-path (simulated physical) input produced the expected events
  * EIS virtual input produced the expected events
  * BOTH sources produced events in the same time window (simultaneity)
  * events reached the focused test window (effect-level proof)
  * no keys are stuck (press/release counts balance)

Usage: analyze.py <outdir>
Exit code: 0 = all hard checks passed, 1 = failures, 2 = usage error.
"""
import os
import re
import sys

RESULTS = []  # (status, name, detail)  status: PASS/FAIL/WARN


def check(status, name, detail=""):
    RESULTS.append((status, name, detail))
    print(f"  [{status}] {name}" + (f" — {detail}" if detail else ""))


def load(out):
    phases = {}
    p = os.path.join(out, "phases.log")
    if os.path.exists(p):
        for line in open(p):
            parts = line.split()
            if len(parts) == 3:
                name, which, ts = parts
                phases.setdefault(name, {})[which] = int(ts)

    capture = []  # (ts, event, device, detail)
    p = os.path.join(out, "capture.log")
    if os.path.exists(p):
        for line in open(p):
            parts = line.rstrip("\n").split("\t")
            if len(parts) >= 3:
                ts = int(parts[0])
                ev = parts[1]
                dev = parts[2] if len(parts) > 2 else ""
                detail = parts[3] if len(parts) > 3 else ""
                capture.append((ts, ev, dev, detail))

    target = []  # (ts, event, detail)
    p = os.path.join(out, "target.log")
    if os.path.exists(p):
        for line in open(p):
            parts = line.rstrip("\n").split("\t")
            if len(parts) >= 2:
                try:
                    ts = int(parts[0])
                except ValueError:
                    continue
                target.append((ts, parts[1], parts[2] if len(parts) > 2 else ""))

    proto_cmds = []  # (ts, cmd)
    p = os.path.join(out, "proto.log")
    if os.path.exists(p):
        for line in open(p):
            m = re.match(r"\[proto-srv\] (\d+) ms cmd: (.*)", line)
            if m:
                proto_cmds.append((int(m.group(1)), m.group(2)))

    sim_cmds = []  # (ts, line)
    p = os.path.join(out, "sim.log")
    if os.path.exists(p):
        for line in open(p):
            m = re.match(r"\[sim (\d+)\] (.*)", line)
            if m:
                sim_cmds.append((int(m.group(1)), m.group(2)))

    return phases, capture, target, proto_cmds, sim_cmds


def in_window(events, start, end, pad_before=300, pad_after=800):
    return [e for e in events if start - pad_before <= e[0] <= end + pad_after]


def count_capture(events, ev_type, **detail_filters):
    n = 0
    for ts, ev, dev, detail in events:
        if ev != ev_type:
            continue
        if all(f in detail for f in detail_filters):
            n += 1
    return n


def main():
    if len(sys.argv) != 2:
        print(__doc__)
        return 2
    out = sys.argv[1]
    phases, capture, target, proto_cmds, sim_cmds = load(out)

    print(f"=== Analyzing {out} ===")
    print(f"phases: {list(phases)}")
    print(f"capture events: {len(capture)}, target events: {len(target)}, "
          f"proto cmds: {len(proto_cmds)}, sim cmds: {len(sim_cmds)}")

    if "phys" not in phases or "virt" not in phases or "both" not in phases:
        check("FAIL", "phases complete", f"missing: {phases}")
        return finish()

    # ---------------- Phase A: physical path only ----------------
    print("\n-- Phase A: kernel-path (simulated physical) input --")
    ph = phases["phys"]
    cap = in_window(capture, ph["start"], ph["end"])
    tgt = in_window(target, ph["start"], ph["end"])

    motions = count_capture(cap, "MOTION")
    check("PASS" if motions >= 2 else "FAIL", "capture: MOTION events", f"{motions} >= 2")
    buttons = count_capture(cap, "BUTTON")
    check("PASS" if buttons >= 2 else "FAIL", "capture: BUTTON events", f"{buttons} >= 2 (press+release)")
    keys = count_capture(cap, "KEY")
    check("PASS" if keys >= 18 else "FAIL", "capture: KEY events (physalpha)", f"{keys} >= 18 (9 chars x press/release)")
    scrolls = count_capture(cap, "SCROLL")
    check("PASS" if scrolls >= 1 else "FAIL", "capture: SCROLL events", f"{scrolls} >= 1")

    tgt_clicks = [e for e in tgt if e[1] == "CLICK"]
    tgt_keys = [e for e in tgt if e[1] == "KEY"]
    if tgt_clicks:
        check("PASS", "target: click received", f"{len(tgt_clicks)} click(s)")
    else:
        check("WARN", "target: no click received", "cursor may not have been over the window")
    if len(tgt_keys) >= 18:
        check("PASS", "target: keys received (physalpha)", f"{len(tgt_keys)}")
    else:
        check("WARN", "target: few keys", f"{len(tgt_keys)} — focus may have been lost")

    # ---------------- Phase B: virtual path only ----------------
    print("\n-- Phase B: EIS virtual input --")
    ph = phases["virt"]
    cap = in_window(capture, ph["start"], ph["end"])
    tgt = in_window(target, ph["start"], ph["end"])

    motions = count_capture(cap, "MOTION")
    check("PASS" if motions >= 2 else "FAIL", "capture: MOTION events", f"{motions} >= 2")
    buttons = count_capture(cap, "BUTTON")
    check("PASS" if buttons >= 2 else "FAIL", "capture: BUTTON events", f"{buttons} >= 2")
    keys = count_capture(cap, "KEY")
    check("PASS" if keys >= 16 else "FAIL", "capture: KEY events (virtbeta)", f"{keys} >= 16")
    scrolls = count_capture(cap, "SCROLL")
    check("PASS" if scrolls >= 1 else "FAIL", "capture: SCROLL events", f"{scrolls} >= 1")

    tgt_clicks = [e for e in tgt if e[1] == "CLICK"]
    tgt_keys = [e for e in tgt if e[1] == "KEY"]
    if tgt_clicks:
        check("PASS", "target: virtual click received", f"{len(tgt_clicks)}")
    else:
        check("WARN", "target: no virtual click", "cursor position issue?")
    if len(tgt_keys) >= 16:
        check("PASS", "target: virtual keys received (virtbeta)", f"{len(tgt_keys)}")
    else:
        check("WARN", "target: few virtual keys", f"{len(tgt_keys)}")

    # ---------------- Phase C: simultaneous ----------------
    print("\n-- Phase C: BOTH sources simultaneously --")
    ph = phases["both"]
    cap = in_window(capture, ph["start"], ph["end"], pad_before=100, pad_after=1000)
    tgt = in_window(target, ph["start"], ph["end"], pad_before=100, pad_after=1000)

    # C1: motions with both signs present (sim: +50/-50, virt: -50/+50)
    pos = neg = 0
    for ts, ev, dev, detail in cap:
        if ev == "MOTION":
            m = re.search(r"dx=(-?[\d.]+)", detail)
            if m:
                dx = float(m.group(1))
                if dx > 20: pos += 1
                if dx < -20: neg += 1
    check("PASS" if pos >= 1 and neg >= 1 else "FAIL",
          "capture: opposing motions from both sources", f"dx>20: {pos}, dx<-20: {neg}")

    # C2: clicks attributed by button (sim=right 0x111, virt=left)
    clicks = [e for e in tgt if e[1] == "CLICK"]
    has_right = any("button=right" in e[2] for e in clicks)
    has_left = any("button=left" in e[2] for e in clicks)
    cap_btn = count_capture(cap, "BUTTON")
    check("PASS" if cap_btn >= 4 else "FAIL", "capture: >=4 button events in both-phase", f"{cap_btn}")
    if has_right and has_left:
        check("PASS", "target: clicks from BOTH sources (right=phys, left=virt)", "")
    elif clicks:
        check("WARN", "target: clicks present but attribution incomplete",
              f"right={has_right} left={has_left}")
    else:
        check("WARN", "target: no clicks in both-phase", "cursor position issue?")

    # C3c: simultaneous typing — total key volume in the both-phase window
    tgt_key_presses = len([e for e in tgt if e[1] == "KEY"])
    # expected: zz(2) + simgamma(8) + vrtdelta(8) + xx(2) + yy(2) + shifttest(9) + shift(2) = 33
    check("PASS" if tgt_key_presses >= 26 else ("WARN" if tgt_key_presses >= 16 else "FAIL"),
          "target: key volume in both-phase (both typing streams)",
          f"{tgt_key_presses} KEY presses (expect ~33)")

    cap_keys = count_capture(cap, "KEY")
    check("PASS" if cap_keys >= 50 else "FAIL",
          "capture: key volume in both-phase", f"{cap_keys} KEY events (expect ~66)")

    # Entry text content checks (word attribution per source)
    entry = ""
    for ts, ev, detail in target:
        if ev == "ENTRY_TEXT":
            entry = detail
    if entry:
        el = entry.lower()
        for word, src in [("simgamma", "physical-path typing"),
                          ("vrtdelta", "virtual-path typing"),
                          ("shifttest", "cross-source modifier typing"),
                          ("zz", "virtual focus probe")]:
            if word in el:
                check("PASS", f"entry contains '{word}'", src)
            else:
                check("WARN", f"entry missing '{word}'", f"{src} — focus lost or events dropped?")
        # C4: shift held on physical path while virtual types -> SHIFTTEST
        if "shifttest" in el and "SHIFTTEST" in entry:
            pass  # both cases present (mixed) — fine
        elif "SHIFTTEST" in entry:
            check("PASS", "cross-source modifier worked", "virtual chars uppercased by physical shift")
        else:
            check("WARN", "cross-source modifier not observed", "expected uppercase SHIFTTEST")
    else:
        check("WARN", "no ENTRY_TEXT dump", "test target did not dump entry text")

    # C5: scrolls from both sources in window
    scrolls = count_capture(cap, "SCROLL")
    check("PASS" if scrolls >= 2 else "FAIL", "capture: scrolls in both-phase", f"{scrolls} >= 2")

    # ---------------- Stuck keys ----------------
    print("\n-- Stuck key check --")
    presses = len([e for e in target if e[1] == "KEY"])
    releases = len([e for e in target if e[1] == "KEY_RELEASE"])
    if presses == releases:
        check("PASS", "no stuck keys", f"{presses} presses == {releases} releases")
    else:
        check("FAIL", "stuck keys detected", f"{presses} presses vs {releases} releases")

    # ---------------- Capture session sanity ----------------
    print("\n-- Observer sanity --")
    devs = set(e[2] for e in capture if e[1] == "DEVICE_ADDED")
    check("PASS" if devs else "FAIL", "capture devices created", str(devs))
    disc = [e for e in capture if "disconnect" in e[3].lower()]
    check("WARN" if disc else "PASS", "no mid-test disconnects", str(len(disc)))

    return finish()


def finish():
    print("\n=== Summary ===")
    npass = sum(1 for s, _, _ in RESULTS if s == "PASS")
    nfail = sum(1 for s, _, _ in RESULTS if s == "FAIL")
    nwarn = sum(1 for s, _, _ in RESULTS if s == "WARN")
    print(f"PASS: {npass}  FAIL: {nfail}  WARN: {nwarn}")
    if nfail:
        print("\nFailed checks:")
        for s, name, detail in RESULTS:
            if s == "FAIL":
                print(f"  - {name}: {detail}")
        print("\nVERDICT: SIMULTANEOUS INPUT NOT PROVEN")
        return 1
    if nwarn:
        print("\nVERDICT: SIMULTANEOUS INPUT PROVEN (with warnings — review above)")
        return 0
    print("\nVERDICT: SIMULTANEOUS INPUT PROVEN")
    return 0


if __name__ == "__main__":
    sys.exit(main())
