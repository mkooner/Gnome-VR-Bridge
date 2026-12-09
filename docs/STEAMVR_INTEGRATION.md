# SteamVR / WayVR Integration — GNOME VR Bridge

How the full stack works on the reference system, how to run it, and the
manual test checklist for a real VR session.

**Tested vs. untested honesty:** everything marked ✅ has been verified on
this machine (see docs/TESTING.md). The live VR-session checklist (§5) is
**pending a real headset session** — it is written so you (or anyone) can
execute and record it.

## 1. Architecture

```
┌────────────────────────── VR side ──────────────────────────┐
│  SteamVR runtime (vrserver)  ←→  PSVR2 HMD + controllers   │
│        │                                                     │
│        ▼                                                     │
│  WayVR — shows the GNOME desktop inside the headset          │
│   • desktop video: PipeWire ScreenCast portal ✅ available   │
│   • VR controller input: emulated as a KERNEL device         │
│     (input_emulation_method = "Uinput" — your config)  ✅    │
│   • wvr_input_capture = None (physical input NOT grabbed) ✅ │
└──────────────────────────────────────────────────────────────┘
            │ uinput (kernel evdev path)      │ portal consent
            ▼                                 ▼
┌────────────────────────── GNOME side ───────────────────────┐
│  Mutter 51.2 default seat                                   │
│   • physical keyboard/mouse  ✅ direct                      │
│   • WayVR-emulated devices    ✅ kernel path (proven 9/9)   │
│   • gnome-vr-bridge virtual devices (EIS/libei)             │
│     ✅ proven: 13/13 concurrent tests, incl. BOTH paths     │
│     at the same time (Phase 2/3)                            │
│                                                              │
│  gnome-vr-bridge daemon                                      │
│   • unix socket: abs/rel/click/scroll/key/type/combo ✅      │
│   • D-Bus: status/reconnect/debug ✅ (10/10 tests)           │
│   • supervised reconnect, consent caching ✅                  │
│   • GNOME Shell extension: indicator + menu (code complete;  │
│     first live load needs a shell restart)                    │
└──────────────────────────────────────────────────────────────┘
```

Two independent injection paths reach the same Mutter seat:

| Path | Used by | Proven |
|---|---|---|
| **kernel uinput** (`/dev/uinput` evdev) | WayVR emulation (your config), test harness | ✅ Phase 2 (9/9), concurrent with EIS (13/13) |
| **EIS virtual devices** (portal RemoteDesktop → libei) | gnome-vr-bridge | ✅ Phase 2/3 (13/13), D-Bus 10/10 |

Simultaneous use of both paths is not just tolerated — it is the tested
design goal (no grabbing, no mode switching, same focus).

## 2. What each input source does

| Source | Mechanism | Status |
|---|---|---|
| Physical mouse | direct to Mutter | ✅ always works |
| Physical keyboard | direct to Mutter | ✅ always works |
| VR controller "mouse" | WayVR → uinput kernel device | ✅ path proven; live VR session pending (§5) |
| VR virtual keyboard | (a) WayVR key bindings → uinput, or (b) **bridge socket `type`/`key` commands** from any VR-side app | (a) user config; (b) ✅ protocol tested, needs a VR-side client in a live session |

The bridge socket is the programmable path: any app that can write a line to
`$XDG_RUNTIME_DIR/gnome-vr-bridge/input.sock` can type text, send combos,
move/click the pointer. See docs/VR_INPUT_PROTOCOL.md.

## 3. Running the stack

The daemon normally starts **automatically**: the extension spawns its
bundled binary at login (after `packaging/install.sh` + one shell restart).
No manual step, no systemd.

```bash
# 0. health checks (daemon should show State="ready")
scripts/check-vr-stack.sh          # bridge + WayVR config + portals
scripts/diagnose-pipewire.sh       # capture/plumbing (docs/PIPEWIRE_DIAGNOSTICS.md)

# 1. VR session (your usual flow)
#    SteamVR → WayVR → desktop appears in headset
```

Dev/manual alternative: `scripts/start-bridge.sh` runs the daemon yourself
(first start after login may show the consent dialog); the extension adopts
a running daemon instead of spawning its own. Stop with
`scripts/stop-bridge.sh` — note the extension respawns a daemon *it*
spawned; to stop an extension-spawned daemon, disable the extension (or
`busctl --user call io.github.gnomevrbridge /io/github/gnomevrbridge
io.github.gnomevrbridge.Service1 Quit` — but re-enabling/reloading will
start it again).

## 4. Configuration guidance

**WayVR `input_emulation_method`** (Settings → Miscellaneous, or
`~/.config/wayvr/conf.d/zz-saved-config.json5`):

| Value | Path into GNOME | With gnome-vr-bridge |
|---|---|---|
| `Uinput` (your current setting) | kernel evdev | ✅ **proven combination** (13/13 concurrent tests used exactly this pairing) |
| `Wayland virtual` | EIS (second libei client) | ⚠️ untested pairing: bridge + WayVR would be two EIS clients on one seat. The EIS protocol supports multiple clients, and Mutter handles them, but **this project has not tested it** — if you try it, run §5 checklist and record results |
| `none` | nothing | VR controllers drive nothing |

**WayVR `wvr_input_capture`**: keep `None` for the simultaneous-input goal.
`Grab` (or Super+Z in-session) captures physical keyboard/mouse into WayVR —
physical input then stops reaching the desktop while captured. That is
WayVR's design, unrelated to (and not caused by) the bridge.

**Never enable Mutter's InputCapture** for this stack: it intercepts all
seat input by design (docs/RESEARCH.md §InputCapture). The bridge does not
use it; nothing in this project should.

## 5. Manual VR-session test checklist (Test 10)

Prerequisites: `scripts/check-vr-stack.sh` → 0 FAIL; bridge State=`"ready"`.

Setup: launch `tests/run-simultaneous-test.sh`'s target window manually
(`python3 tests/test-target.py`), or any text editor.

| # | Step | Expected |
|---|---|---|
| 1 | Put on HMD, start SteamVR + WayVR | GNOME desktop visible in headset |
| 2 | Move VR controller | on-screen cursor moves (WayVR uinput path) |
| 3 | Click VR trigger | click delivered to focused window |
| 4 | Type on physical keyboard **while VR session active** | keys arrive (physical path unaffected) |
| 5 | Move physical mouse while VR session active | cursor moves (no grab: wvr_input_capture=None) |
| 6 | `python3 tests/bridge-send.py type "vr bridge hello"` | text appears in focused window (EIS path, third concurrent source) |
| 7 | `tests/bridge-send.py click right` | right-click arrives |
| 8 | Extension menu (after shell restart) | indicator shows Connected; stats increment as you inject |
| 9 | Kill the bridge daemon mid-session (`scripts/stop-bridge.sh`), restart it from the **same binary path** | no consent re-ask (verified: same-path restarts and in-process reconnects are cached); injection works again. Note: starting from a *different* binary path DOES re-ask |
| 10 | Record results in docs/TESTING.md | this checklist becomes the permanent Test-10 record |

Known limitations to keep in mind during the test (docs/TESTING.md §1.2):
clicks from two sources <~20 ms apart can be swallowed at the window
gesture level; type slowly. `hold`/`type` block the daemon loop briefly.
Mutter's EIS seat has no TEXT capability — the bridge maps ASCII keycodes
with synthesized Shift (non-ASCII unmapped).

## 6. WayVR hooks (future work, not implemented)

`wayvrctl` exposes programmatic VR-side control (verified present on this
system): `input-state` (HMD/controller poses, JSON), `batch` (line-command
mode), `haptics`, `process-launch`, `window-list`. A future adapter could
build a VR-native mouse/keyboard on top of `wayvrctl input-state` + the
bridge socket (controller pose → `abs`/`rel`, trigger → `click`). **Not
implemented, not tested** — listed so nobody mistakes this doc for a claim
that it exists.