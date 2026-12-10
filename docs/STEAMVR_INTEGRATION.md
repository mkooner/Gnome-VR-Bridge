# SteamVR Integration — GNOME VR Bridge

How the full stack works on the reference system, how to run it, and the
manual test checklist for a real VR session.

**Scope: SteamVR only.** VR controller → desktop input is this project's own
responsibility (`forwarder/vr-forward`); third-party overlays (WayVR etc.)
are explicitly **out of scope** and nothing here depends on them.

**Tested vs. untested honesty:** everything marked ✅ has been verified on
this machine (see docs/TESTING.md and §7). `vr-forward`'s **forward mode is
implemented** — its mapping engine is unit-tested (8/8) and its full pipeline
(mapping → socket → EIS → app) is verified via `vr-forward sim` against the
live bridge. What is **still pending** is the live VR-session validation
(§5): the exact PSVR2 bit/axis layout, motion signs, and feel must be
confirmed against a real session with `vr-forward probe` + `vr-forward
forward`. The checklist is written so you (or anyone) can execute and record
it.

## 1. Architecture

```
┌────────────────────────── VR side ─────────────────────────────┐
│  SteamVR runtime (vrserver)  ←→  PSVR2 HMD + Sense controllers │
│        │                    (via PSVR2-DriverKit /             │
│        │                     monado_psvr2 external driver)     │
│        │  desktop view: SteamVR's own capture                  │
│        │  (PipeWire ScreenCast portal — verified working)      │
│        ▼                                                        │
│  vr-forward (this project, forwarder/)                          │
│   • attaches to the running SteamVR session                     │
│   • reads controller state (see docs/PSVR2_INPUT_SURFACE.md)    │
│   • maps controls → pointer/click/key/scroll                    │
│   • sends bridge socket commands                                │
└─────────────────────────────────────────────────────────────────┘
            │ unix socket ($XDG_RUNTIME_DIR/gnome-vr-bridge/input.sock)
            ▼
┌────────────────────────── GNOME side ───────────────────────────┐
│  gnome-vr-bridge daemon                                          │
│   • unix socket: abs/rel/click/scroll/key/type/combo ✅          │
│   • EIS virtual devices (portal RemoteDesktop → libei) ✅        │
│   • D-Bus: status/reconnect/debug ✅ (10/10 tests)               │
│   • supervised reconnect, consent caching ✅                      │
│   • GNOME Shell extension: indicator + menu ✅                    │
│                                                                   │
│  Mutter 51.2 default seat                                         │
│   • physical keyboard/mouse        ✅ direct, never grabbed       │
│   • bridge virtual devices (EIS)   ✅ delivered to native AND     │
│     XWayland clients, focus/activation included (§7)              │
└───────────────────────────────────────────────────────────────────┘
```

One injection path carries all VR input: **EIS virtual devices**. Simultaneous
use with the physical keyboard/mouse is the tested design goal (no grabbing,
no mode switching, same focus) — proven 13/13 concurrent + 60/60 soak
(docs/TESTING.md).

## 2. What each input source does

| Source | Mechanism | Status |
|---|---|---|
| Physical mouse | direct to Mutter | ✅ always works |
| Physical keyboard | direct to Mutter | ✅ always works |
| VR controller pointer/click | Sense controllers → SteamVR → **vr-forward** → bridge socket → EIS | 🔧 forward mode implemented; **input read via the action API** (IVRInput + auto-registered manifest/bindings on the driver's native paths — the legacy `GetControllerState` path is deprecated and returned no state against the PSVR2 driver, 2026-12-10); unit 20/20 + `sim` pipeline-verified; live session validation pending (§5). Journal markers: `action API live` → `INPUT CONFIRMED` |
| VR keyboard text | same path, bridge socket `type`/`key`/`combo` | 🔧 `vr-forward` (the VR-side client) sends key events via its `key_map` (face buttons; unbound by default); full text input awaits the VR-keyboard UI phase (§6) |
| Any local app | bridge socket directly (`tests/bridge-send.py`) | ✅ proven end-to-end |

The bridge socket is the programmable path: any app that can write a line to
`$XDG_RUNTIME_DIR/gnome-vr-bridge/input.sock` can type text, send combos,
move/click the pointer. See docs/VR_INPUT_PROTOCOL.md. `vr-forward` is its
first production client.

## 3. Running the stack

The daemon normally starts **automatically**: the extension spawns its
bundled binary at login (after `packaging/install.sh` + one shell restart).
No manual step, no systemd.

```bash
# 0. health checks (daemon should show State="ready")
scripts/check-vr-stack.sh
scripts/diagnose-pipewire.sh       # capture/plumbing (docs/PIPEWIRE_DIAGNOSTICS.md)

# 1. VR session: your usual flow (PSVR2-DriverKit → SteamVR).
#    The desktop appears in the headset via SteamVR's own capture.
#    VR input forwarding now starts AUTOMATICALLY: the daemon watches for
#    the vrserver process and runs `vr-forward forward` while SteamVR is
#    up (stops it when SteamVR exits; retries with 5 s spacing while the
#    runtime boots). Watch it: journalctl --user -f -o cat | grep '\[bridge\]'
#    Extension menu → "VR input:" shows the forwarder state.

# 2. Controller mapping verification (once per driver/session change —
#    the mapping was never validated against a real controller; the Monado
#    driver exposes the Sense in Oculus-Touch compatibility mode, so the
#    live axis layout may differ from the docs). probe is read-only and can
#    run alongside the auto-started forwarder:
forwarder/target/release/vr-forward probe 45   # timestamped bit/axis log
#    (no VR session handy? `vr-forward sim` exercises the same mapping →
#     bridge → EIS path with synthetic states.)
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

**VR input path**: `vr-forward` is the only VR controller → desktop path in
this project. Do not route VR input through third-party overlays; they are
out of scope and untested with the bridge. (The PSVR2-DriverKit
"Start WayVR with SteamVR" setting should stay **Off** for this stack.)

**Controller presentation** (PSVR2-DriverKit settings): the driver's
`OVRN_LEGACY_CONTROLLER` ("Legacy games' controllers") decides what legacy
OpenVR apps see via `GetControllerState`. Default `touch` is what the
forwarder's probe targets; see docs/PSVR2_INPUT_SURFACE.md §5 for what each
mode exposes and its limits (Create/Options are never in the legacy view).

**Never enable Mutter's InputCapture** for this stack: it intercepts all
seat input by design (docs/RESEARCH.md §InputCapture). The bridge does not
use it; nothing in this project should.

## 5. Manual VR-session test checklist (Test 10) — PENDING

Prerequisites: `scripts/check-vr-stack.sh` → 0 FAIL; bridge State=`"ready"`;
`vr-forward forward` running with the SteamVR session up.

Setup: open the apps to test (Steam, Firefox, GNOME Files, a terminal, a
text editor). The repeatable injection-side matrix is
`tests/run-app-matrix-test.sh` (no VR hardware needed for its phases).

| # | Step | Expected |
|---|---|---|
| 1 | Put on HMD, start SteamVR (usual flow) | GNOME desktop visible in headset (SteamVR capture) |
| 2 | Start `vr-forward forward`; move right VR stick | on-screen cursor moves |
| 3 | Tap VR trigger (R2 or L2) | left-click delivered to focused window |
| 4 | Quick trigger **double-tap** | double-click delivered (the app's own timer detects it; e.g. word-select in an editor) |
| 5 | **Hold** the trigger and move the stick over a window title bar | window drags (held-button + motion sequence) |
| 6 | Click another app's window with the VR pointer | that window activates; subsequent VR keys reach it |
| 7 | Type on the VR keyboard mapping / physical keyboard **while VR session active** | keys arrive; physical path unaffected |
| 8 | Move physical mouse while VR session active | cursor moves (nothing grabs it) |
| 9 | `tests/bridge-send.py type "vr bridge hello"` | text appears in focused window (socket path, concurrent source) |
| 10 | `tests/bridge-send.py click right` | right-click arrives |
| 11 | Extension menu | indicator shows Connected; stats increment as VR input flows |
| 12 | Kill the bridge daemon mid-session, restart from the **same binary path** | no consent re-ask; injection works again (different path DOES re-ask) |
| 13 | Record results in docs/TESTING.md | this checklist becomes the permanent Test-10 record |

Known limitations to keep in mind during the test (docs/TESTING.md §1.2):
clicks from two sources <~20 ms apart can be swallowed at the window
gesture level; type slowly. `hold`/`type` block the daemon loop briefly.
Mutter's EIS seat has no TEXT capability — the bridge maps ASCII keycodes
with synthesized Shift (non-ASCII unmapped).

## 6. Future work

- **Live validation of forward mode** — the mapping engine is implemented and
  unit/sim-tested, but the PSVR2 bit/axis layout, motion signs, and pointer
  feel must be confirmed against a real session (`vr-forward probe` → tune
  `Config` → `vr-forward forward` → §5 checklist). See
  docs/PSVR2_INPUT_SURFACE.md §6.
- **SteamVR auto-start component** so the forwarder launches with the
  session instead of manually.
- **VR keyboard UI** — a proper in-headset keyboard (the face buttons/stick
  mapping is a stopgap for text input).
- **Action-API extension** — Create/Options/PS are invisible to
  `GetControllerState` in every legacy mode; an IVRInput-based reader with a
  bundled action manifest would expose them (fallback plan in
  docs/PSVR2_INPUT_SURFACE.md §5.3).

## 7. EIS delivery verification (2026-12-09)

The injection side was verified across application types at the effect level
(apps' own event logs / clipboard / widget state — not injection-success
assumptions). Repeatable procedure: `tests/run-app-matrix-test.sh`
(phases 1–4, including click-to-activate/focus-transfer).

| Verified | Target | Method |
|---|---|---|
| Enter/motion/click/keys/modifiers/text | test-target (GTK4, native Wayland) | app's own event log + ENTRY_TEXT dump |
| Absolute + relative coordinate accuracy | test-target | ENTER/LEAVE boundary mapping; abs lands exactly at sent coords |
| Click-activate + type + copy-back | gedit (GTK3, native Wayland) | clipboard round-trip |
| Full XWayland chain | gedit `GDK_BACKEND=x11` | window proven via `_NET_CLIENT_LIST`; clipboard round-trip |
| Shortcut routing + typing | Firefox (native Wayland) | `ctrl+l` → type → clipboard round-trip |
| Scroll delivery, both directions | gedit + 200-line doc | AT-SPI scrollbar value 0 → max → back |
| **Click-to-activate / focus transfer** | two overlapping test-target windows | **phase 4**: click the *unfocused* window → it activates, all keys reach it, the previously focused window gets nothing; switch back re-discovers T2 after the WM raises T1 |
| Concurrent physical + virtual input | uinput-sim + bridge | 13/13 checks, 60/60 soak (docs/TESTING.md) |

**Focus/activation (automated — phase 4):** the matrix opens two overlapping
windows, behaviorally maps which window is topmost where (ENTER/LEAVE logs),
then clicks the *unfocused* one and types: all keys must arrive in the
clicked window and none in the previously focused one, then switch back.
Verified 2026-12-09 (and re-verified after fixing the test's own geometry
assumption): clicking an unfocused window **activates it and transfers
keyboard focus** (Mutter `focus-mode=click`); input follows the click rather
than continuing to flow only to the previously focused app; no forced
activation or focus stealing beyond normal click-to-focus.

**Note on window raise:** activating a window by clicking also *raises* it
(normal WM behavior), so a click point that was over the other window may
now be over the raised one. Phase 4 therefore **re-discovers** T2's location
after activating T1 (only T2's geometrically-exclusive strips remain
T2-topmost) before switching back — a stale overlap point would otherwise
hit the raised window again. This is expected Mutter behavior, not a bridge
defect.

Caveats learned: AT-SPI window *positions* report 0,0 on this GNOME (sizes
are fine) — use behavioral probing for geometry; windows briefly sit at a
transient position before GNOME settles them — wait ~2 s after launch
before injecting; gedit restores a near-fullscreen window (it covers other
windows — plan click points accordingly).
