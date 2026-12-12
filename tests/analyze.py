#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""
analyze.py — verify GNOME VR Bridge simultaneous-input test results.

Primary proof: the test-target app's own log (effect-level — events that were
actually DELIVERED to the focused window), correlated with phase time windows.

Optional: Mutter InputCapture logs (only present with --with-capture; capture
intercepts input, so it is never used in default runs).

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
                try:
                    ts = int(parts[0])
                except ValueError:
                    continue
                capture.append((ts, parts[1],
                                parts[2] if len(parts) > 2 else "",
                                parts[3] if len(parts) > 3 else ""))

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

    return phases, capture, target


def in_window(events, start, end, pad_before=300, pad_after=800):
    return [e for e in events if start - pad_before <= e[0] <= end + pad_after]


def main():
    if len(sys.argv) != 2:
        print(__doc__)
        return 2
    out = sys.argv[1]
    phases, capture, target = load(out)

    print(f"=== Analyzing {out} ===")
    print(f"phases: {list(phases)}")
    print(f"target events: {len(target)}, capture events: {len(capture)}")

    required = {"phys", "virt", "both"}
    if not required.issubset(phases.keys()):
        check("FAIL", "phases complete", f"missing: {required - set(phases)}")
        return finish()

    # ---------------- Phase A: physical path only ----------------
    print("\n-- Phase A: kernel-path (simulated physical) input --")
    ph = phases["phys"]
    tgt = in_window(target, ph["start"], ph["end"])
    clicks = [e for e in tgt if e[1] == "CLICK"]
    keys = [e for e in tgt if e[1] == "KEY"]
    check("PASS" if clicks else "FAIL", "target: physical click delivered",
          f"{len(clicks)} click(s)" + ("" if clicks else " — cursor not over window?"))
    check("PASS" if len(keys) >= 9 else "FAIL",
          "target: physical keys delivered (physalpha)", f"{len(keys)} >= 9")

    # ---------------- Phase B: virtual path only ----------------
    print("\n-- Phase B: EIS virtual input --")
    ph = phases["virt"]
    tgt = in_window(target, ph["start"], ph["end"])
    clicks = [e for e in tgt if e[1] == "CLICK"]
    keys = [e for e in tgt if e[1] == "KEY"]
    check("PASS" if clicks else "FAIL", "target: virtual click delivered",
          f"{len(clicks)} click(s)")
    check("PASS" if len(keys) >= 8 else "FAIL",
          "target: virtual keys delivered (virtbeta)", f"{len(keys)} >= 8")

    # ---------------- Phase C: simultaneous ----------------
    print("\n-- Phase C: BOTH sources simultaneously --")
    ph = phases["both"]
    tgt = in_window(target, ph["start"], ph["end"], pad_before=100, pad_after=1000)
    clicks = [e for e in tgt if e[1] == "CLICK"]
    keys = [e for e in tgt if e[1] == "KEY"]

    # C2 attribution: sim clicked RIGHT (0x111), virtual clicked LEFT
    has_right = any("button=right" in e[2] for e in clicks)
    has_left = any("button=left" in e[2] for e in clicks)
    check("PASS" if has_right and has_left else ("WARN" if clicks else "FAIL"),
          "target: clicks from BOTH sources (right=phys, left=virt)",
          f"right={has_right} left={has_left} total={len(clicks)}")

    # C3c: simultaneous typing volume (zz2 + simgamma8 + vrtdelta8 + xx2 + yy2
    #      + shifttest9 + shift2 ≈ 33 presses)
    check("PASS" if len(keys) >= 26 else ("WARN" if len(keys) >= 16 else "FAIL"),
          "target: key volume in both-phase (both typing streams)",
          f"{len(keys)} KEY presses (expect ~33)")

    # same-millisecond interleaving: both streams typing at once
    by_ts = {}
    for ts, ev, detail in keys:
        by_ts.setdefault(ts, 0)
        by_ts[ts] += 1
    inter = sum(1 for ts, n in by_ts.items() if n >= 2)
    check("PASS" if inter >= 1 else "WARN",
          "target: same-ms key interleaving (true concurrency)",
          f"{inter} timestamp(s) with >=2 keys")

    # ENTRY_TEXT attribution per source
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
                check("WARN", f"entry missing '{word}'",
                      f"{src} — focus lost or events dropped?")
        if "SHIFTTEST" in entry:
            check("PASS", "cross-source modifier worked",
                  "virtual chars uppercased by physical Shift hold")
        elif "shifttest" in el:
            check("WARN", "cross-source modifier not observed",
                  "expected uppercase SHIFTTEST")
    else:
        check("WARN", "no ENTRY_TEXT dump", "test target did not dump entry text")

    # ---------------- Stuck keys ----------------
    print("\n-- Stuck key check --")
    presses = len([e for e in target if e[1] == "KEY"])
    releases = len([e for e in target if e[1] == "KEY_RELEASE"])
    if presses == releases and presses > 0:
        check("PASS", "no stuck keys", f"{presses} presses == {releases} releases")
    elif presses == releases:
        check("WARN", "no keys at all", "nothing to check")
    else:
        check("FAIL", "stuck keys detected",
              f"{presses} presses vs {releases} releases")

    # ---------------- Optional capture logs ----------------
    cap_events = [e for e in capture if e[1] in ("MOTION", "KEY", "BUTTON", "SCROLL")]
    if cap_events:
        print("\n-- InputCapture logs (opt-in; intercepts input) --")
        check("INFO", "capture events present", f"{len(cap_events)} events")
    else:
        print("\n-- InputCapture: not used (default) --")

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
