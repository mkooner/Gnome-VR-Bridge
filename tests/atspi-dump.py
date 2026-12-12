#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""AT-SPI observation helper for GNOME VR Bridge input diagnostics (scratch).

Read-only: lists windows with screen extents, finds a window by title/app
substring, reads editable text, and reads scrollbar values (to observe
scroll delivery without screenshots).

Usage:
  atspi-dump.py list
  atspi-dump.py center <substr>     -> "x y w h" of first matching window
  atspi-dump.py text <substr>       -> editable text of first matching window
  atspi-dump.py scrollval <substr>  -> scrollbar values found in window
"""
import sys

import gi

gi.require_version("Atspi", "2.0")
from gi.repository import Atspi


def rect(r):
    return (r.x, r.y, r.width, r.height)


def all_windows():
    d = Atspi.get_desktop(0)
    out = []
    for i in range(d.get_child_count()):
        app = d.get_child_at_index(i)
        if not app:
            continue
        for j in range(app.get_child_count()):
            w = app.get_child_at_index(j)
            if not w:
                continue
            try:
                x, y, ww, hh = rect(w.get_extents(Atspi.CoordType.SCREEN))
            except Exception:
                continue
            out.append({
                "app": app.get_name(), "title": w.get_name(),
                "role": w.get_role_name(), "rect": (x, y, ww, hh), "obj": w,
            })
    return out


def find(substr):
    s = substr.lower()
    for w in all_windows():
        if s in (w["app"] or "").lower() or s in (w["title"] or "").lower():
            return w
    return None


def walk(acc, depth=0):
    yield acc
    if depth >= 14:
        return
    for i in range(acc.get_child_count()):
        try:
            c = acc.get_child_at_index(i)
        except Exception:
            continue
        if c is not None:
            yield from walk(c, depth + 1)


def read_text(acc):
    # NOTE: the deprecated Atspi.Accessible.get_text/get_editable_text methods
    # changed signature in this AT-SPI version ("takes exactly 1 argument");
    # the interface-function forms below are the working ones (verified
    # 2026-12-10 against gedit's document text).
    try:
        t = Atspi.Text.get_text(acc, 0, -1)
        if t:
            return t
    except Exception:
        pass
    try:
        return Atspi.EditableText.get_editable_text(acc, 0, 200000)
    except Exception:
        return None


def cmd_list():
    for w in all_windows():
        x, y, ww, hh = w["rect"]
        print(f'{w["app"]!r:32} {w["title"]!r:40} {w["role"]:12} '
              f'x={x} y={y} w={ww} h={hh}')


def cmd_center(substr):
    w = find(substr)
    if not w:
        print("NOTFOUND")
        sys.exit(1)
    x, y, ww, hh = w["rect"]
    print(f"{x + ww // 2} {y + hh // 2} {ww} {hh}")


def cmd_text(substr):
    w = find(substr)
    if not w:
        print("NOTFOUND")
        sys.exit(1)
    texts = []
    for acc in walk(w["obj"]):
        try:
            if acc.get_editable_text_iface() is not None:
                t = read_text(acc)
                if t:
                    texts.append((acc.get_role_name(), acc.get_name(), t))
        except Exception:
            pass
    if not texts:
        print("(no editable text found)")
        return
    for role, name, t in texts[:4]:
        t1 = t if len(t) <= 400 else t[:400] + f"...[{len(t)} chars]"
        print(f"[{role} {name!r}] {t1!r}")


def cmd_scrollval(substr):
    w = find(substr)
    if not w:
        print("NOTFOUND")
        sys.exit(1)
    found = False
    for acc in walk(w["obj"]):
        try:
            if acc.get_role_name() in ("scroll bar", "scroll pane"):
                cur = acc.get_current_value()
                mx = acc.get_maximum_value()
                print(f"[{acc.get_role_name()} {acc.get_name()!r}] "
                      f"value={cur} max={mx}")
                found = True
        except Exception:
            continue
    if not found:
        print("(no scrollbar values readable)")


def cmd_focus():
    """Report the ACTIVE window per application (AT-SPI state).

    Diagnostics: shows which window currently owns activation/focus, so a
    'click delivered but wrong window activated' report can be correlated.
    """
    d = Atspi.get_desktop(0)
    found = False
    for i in range(d.get_child_count()):
        app = d.get_child_at_index(i)
        if not app:
            continue
        for j in range(app.get_child_count()):
            w = app.get_child_at_index(j)
            if not w:
                continue
            try:
                if w.get_state_set().contains(Atspi.StateType.ACTIVE):
                    print(f"ACTIVE: {app.get_name()!r} {w.get_name()!r} "
                          f"[{w.get_role_name()}]")
                    found = True
            except Exception:
                continue
    if not found:
        print("(no ACTIVE window reported)")


if __name__ == "__main__":
    if len(sys.argv) < 2:
        print(__doc__)
        sys.exit(2)
    {"list": cmd_list, "center": cmd_center, "text": cmd_text,
     "scrollval": cmd_scrollval, "focus": cmd_focus}[sys.argv[1]](*sys.argv[2:])
