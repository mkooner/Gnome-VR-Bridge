# GNOME VR Bridge

**GNOME VR Bridge is a GNOME Shell extension that makes the GNOME desktop
work with SteamVR on Wayland** — VR-controller input drives the real desktop
pointer and keyboard as if a physical mouse/keyboard were attached, while the
physical mouse and keyboard keep working in the same session. No device
grabbing, no mode switching, no compositor patches, nothing system-wide.

On Wayland there is no XTEST and no `/dev/uinput` shortcut into a desktop
session: the only supported way for user-space code to inject pointer/keyboard
events is the compositor's **EIS (libei) virtual-input session**. This project
is exactly that, wrapped in an extension so it is self-installing and
self-supervising: the extension spawns and supervises a small Rust daemon that
holds the EIS session, and a forwarder that translates SteamVR (OpenVR)
controller input into daemon commands. The GNOME desktop — including SteamVR's
desktop view inside the headset — becomes fully operable from the VR
controllers.

**Status:** input pipeline code-complete and proven end-to-end without VR
(unit tests, live-daemon e2e, a full-height vertical sweep, and a full-loop
mock-runtime simulation with a continuous sync audit). **Live VR-session
validation with the real PSVR2 controllers is the remaining step** (checklist:
[docs/STEAMVR_INTEGRATION.md](docs/STEAMVR_INTEGRATION.md) §5).

## What it does

- **VR-controller mouse (laser mode):** the right controller's pointing
  direction drives the single shared GNOME pointer *absolutely* — the cursor
  follows where you point, and clicks land exactly there. The SteamVR laser
  overlay and the GNOME cursor converge into one working pointer; the physical
  mouse keeps working (shared pointer — last motion wins, by Mutter design).
- **Buttons:** R2/L2 = hold button (tap = click, quick double-tap =
  double-click, hold + stick = drag); R1/L1 grips = right-click; left stick =
  scroll. Face buttons are unbound by default (configurable key map).
- **Simultaneous input:** physical mouse, physical keyboard, VR-controller
  mouse all live in one session — one seat, no capture, no switching.
- **Status & control:** panel indicator, status menu, reconnect + debug
  toggle, D-Bus service (`io.github.gnomevrbridge`) for the extension.

## How it works

```
VR apps / SteamVR                GNOME desktop
─────────────                    ─────────────
OpenVR poses+actions ┌────────────────────┐  XDG RemoteDesktop  ┌─────────┐
        │            │ gnome-vr-bridge     │──► portal consent ─►│  Mutter │
        ▼            │ (Rust daemon)       │   EIS/libei session │ default │
  vr-forward ───────►│  unix socket (0600) │                     │  seat   │
  (OpenVR→commands)  └────────────────────┘                     └────▲────┘
        ▲                       ▲                                    │
        │  spawned when         │ D-Bus status/control     physical mouse/keyboard
        │  SteamVR detected     │                            (one seat, no grab)
   GNOME Shell extension ◄──────┘
   (spawns + supervises daemon; indicator, menu, debug)
```

- **The extension is the service.** It bundles the daemon and `vr-forward`
  binaries (`extension/bin/`) and supervises the daemon: spawns it at login,
  bounded respawn on crash, graceful quit on disable. **No systemd, no
  separate service setup.** A manually started daemon is *adopted*, not
  duplicated. When SteamVR appears, the daemon auto-spawns `vr-forward
  forward` and stops it when SteamVR exits.
- The daemon holds a long-lived **EIS (libei) session** through the XDG
  RemoteDesktop portal; Mutter injects the resulting virtual pointer +
  keyboard onto the **default seat** — same seat and focus as the physical
  devices. **Mutter's InputCapture is never used** (it grabs all seat input
  by design; documented in docs/TESTING.md §2).
- **One pointer by design.** Mutter has a single pointer state: the physical
  mouse, the EIS virtual pointer, and the VR laser mapping all drive the same
  cursor/focus/sprite. Two simultaneous cursors were never a goal
  (docs/MUTTER_POINTER_ARCHITECTURE.md).
- **Coordinates:** the daemon's `abs` space is **logical (stage) pixels**,
  1:1 with `global.get_pointer()` (verified by two-point experiment). The
  daemon reports physical resolution + scale factor from Mutter's
  DisplayConfig; the forwarder maps laser output into logical space.
- Consent: at most **one portal dialog per login** (first daemon start asks;
  reconnects don't re-ask — verified).

### Laser pointing (how the VR cursor becomes the desktop cursor)

SteamVR never exports mouse events for its laser (233k study events, zero
mouse events), so the hit must be computed from poses + geometry
(forwarder/src/forward/laser.rs):

- **Direction-only "air mouse"**: controller pointing direction → screen
  position via an angular map around the latched head-yaw reference. A ±40°
  cone maps to the full screen width; the vertical cone follows the screen
  aspect so pixels stay square. The controller's *position* is deliberately
  irrelevant (no parallax — works from any comfortable hold).
- **Aim-axis correction:** the pose the runtime reports for the PSVR2 Sense
  is the driver's *root*; the controller's true aim axis is the root's
  forward tilted 39.4° down around its right axis (the driver's own pose
  chain, `T_steamvrroot_xraim`). The forwarder applies this correction —
  without it every aim reads ~39° too high (the "Y locked to the top row"
  bug, fixed in commit `cd61cb5`).
- **Exclusive clamp:** absolute events at exactly the screen width/height
  are discarded by Mutter (the pointer would freeze), so output is clamped
  to `[0, W−1] × [0, H−1]` (boundary mapped empirically, commit `bb28f40`).
- **Stability:** EMA smoothing (α=0.35) + 1.5 px deadband gate jitter;
  every distinct position is transmitted. `GNOME_VR_LASER=0` forces the
  right-stick relative fallback.
- **Clicks land where the laser points:** `abs` is emitted before any
  trigger button event in the same frame.

## Components

| Path | What it is |
|---|---|
| `bridge/` | Rust daemon: libei/liboeffis FFI, unix-socket input protocol, D-Bus service (zbus), EIS reconnect supervisor, Mutter screen-geometry query, SteamVR watcher that auto-spawns/stops `vr-forward` |
| `forwarder/` | `vr-forward` (Rust, OpenVR): `probe` (measure the input surface), `forward` (live mapping → bridge socket: laser mode, action API with per-hand sources, role re-resolution, frozen-input detectors, non-blocking logger), `sim` (synthetic-state pipeline test), `laser-test` (real math → live daemon proof) |
| `extension/` | GNOME Shell extension (GJS): daemon supervisor, panel indicator, status menu, reconnect + debug toggle, diagnostics D-Bus service (pointer position / focused window for tests) |
| `prototype/` | The C prototype that proved the EIS approach — kept as reference |
| `tests/` | Automated harness: simultaneous-input suite, app-delivery matrix, D-Bus & extension tests, laser e2e, vertical sweep, **full-loop VR simulation with a mock OpenVR runtime** (`mock-vrclient/`), AT-SPI helper |
| `scripts/` | `start-bridge.sh`, `stop-bridge.sh`, `soak-test.sh`, `check-vr-stack.sh`, `diagnose-pipewire.sh` |
| `packaging/` | `install.sh` / `uninstall.sh` — user-level only (no sudo, no systemd) |
| `docs/` | Architecture, protocol, testing, and the full diagnosis/audit trail (below) |

## Install / uninstall (user-level — no sudo, no systemd)

```bash
./packaging/install.sh      # build + bundle daemon & forwarder into the
                            # extension, install it, enable at next login
./packaging/uninstall.sh    # reverses everything; SteamVR/VR drivers untouched
```

After install: **log out/in once** (GNOME only scans extension directories at
shell startup), approve the portal consent dialog on first start (one click
per login), then verify with `scripts/check-vr-stack.sh` and
`tests/extension-test.sh`. Start SteamVR — the daemon detects it and VR input
starts automatically.

Dev alternative: `scripts/start-bridge.sh` runs the daemon manually — the
extension *adopts* a running daemon (and never kills one it didn't spawn).

## Testing

| Suite | What it proves | Result |
|---|---|---|
| `run-simultaneous-test.sh` | physical + virtual input simultaneously vs production daemon | **13/13 PASS** |
| `run-app-matrix-test.sh` | EIS delivery: native Wayland, XWayland, scroll, click-to-activate/focus | **25/25 PASS** |
| `dbus-test.py` | D-Bus service incl. live reconnect | **10/10 PASS** |
| `run-laser-e2e.sh --click` | real laser math → live daemon → pointer physically at the computed position; click lands there | **PASS** (sub-pixel agreement) |
| `run-laser-vertical-sweep.sh` | Y axis across the whole desktop height through the real pipeline, both edges, diagonals | **PASS** (9/9 points) |
| `run-vr-simulation.sh` | full loop without VR: mock OpenVR runtime → real forwarder → real daemon; pointer sampled continuously and audited for sync | **PASS — ALWAYS IN SYNC** (holds ≤1.0 px; exact button signature) |
| Unit tests (forwarder + mock) | laser math, aim tilt, yaw latch, deadband/EMA, bindings regression, action mapping, button state machine | **39/39 + 2/2 PASS** |
| Live VR session | real PSVR2 controllers through the fixed pipeline | **pending** — checklist ready (STEAMVR_INTEGRATION.md §5) |

The simulation deserves a note: `tests/mock-vrclient/` implements the exact
contract the OpenVR loader uses (`VRClientCoreFactory` + IVRSystem/IVRInput
tables) and serves a scripted PSVR2-style session; the real forwarder binary
loads it via `VR_OVERRIDE`. The pointer is sampled via D-Bus every 0.2 s and
audited continuously against the scripted aim — see
[docs/STEAMVR_GNOME_SIMULATION_AUDIT.md](docs/STEAMVR_GNOME_SIMULATION_AUDIT.md)
for the fidelity/circularity analysis.

## Limitations (read before trusting anything)

- **Sub-20 ms dual-source click bursts can be swallowed** at the window
  gesture level (100% delivered at ≥30–50 ms). VR clients should not emit
  simultaneous multi-source clicks closer than ~30 ms.
- **Mutter's EIS seat has no TEXT capability** — the bridge types via ASCII
  keycode mapping with synthesized Shift. Non-ASCII text is unmapped (v1).
- **Single-threaded daemon**: `hold`/`type` block the loop briefly; avoid
  flooding the socket.
- **One cursor**: physical and virtual pointers share Mutter's single cursor;
  last motion wins (by design).
- **Extension needs a shell restart** for first load (GNOME limitation);
  it self-heals afterwards.
- **Laser mode targets the seated desktop case** (cone ±40°, aspect-corrected
  vertical). Tuning constants live in `forwarder/src/forward/laser.rs`.

## Documentation

1. [docs/RESEARCH.md](docs/RESEARCH.md) — architecture chain, Mutter source findings, InputCapture warning, risks
2. [docs/MUTTER_POINTER_ARCHITECTURE.md](docs/MUTTER_POINTER_ARCHITECTURE.md) — Mutter's single-pointer model (source-proven)
3. [docs/VR_INPUT_PROTOCOL.md](docs/VR_INPUT_PROTOCOL.md) — socket + D-Bus interface specification
4. [docs/STEAMVR_INTEGRATION.md](docs/STEAMVR_INTEGRATION.md) — VR stack guide + manual test checklist
5. [docs/PSVR2_INPUT_SURFACE.md](docs/PSVR2_INPUT_SURFACE.md) — PSVR2 Sense input surface (driver source + profiles)
6. [docs/ROOT_CAUSE_ANALYSIS.md](docs/ROOT_CAUSE_ANALYSIS.md) — full diagnosis history of the zero-input sessions
7. [docs/STEAMVR_GNOME_POINTER_FORWARDING_AUDIT.md](docs/STEAMVR_GNOME_POINTER_FORWARDING_AUDIT.md) — 8-stage pipeline trace, counters, defect table
8. [docs/STEAMVR_GNOME_Y_AXIS_FIX_AUDIT.md](docs/STEAMVR_GNOME_Y_AXIS_FIX_AUDIT.md) — Y-axis root causes (aim axis, clamp boundary) + verification
9. [docs/STEAMVR_GNOME_SIMULATION_AUDIT.md](docs/STEAMVR_GNOME_SIMULATION_AUDIT.md) — mock-runtime fidelity & circularity audit
10. [docs/TESTING.md](docs/TESTING.md) — full test report · [docs/PIPEWIRE_DIAGNOSTICS.md](docs/PIPEWIRE_DIAGNOSTICS.md) — capture diagnostics

## License

**GPL-3.0-only** — see [LICENSE](LICENSE).

Copyright (C) 2026 Mehrab Kooner. Every source file carries the matching
`SPDX-License-Identifier: GPL-3.0-only` header, and both crate manifests
declare `license = "GPL-3.0-only"`.