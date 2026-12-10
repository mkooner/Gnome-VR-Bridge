# GNOME VR Bridge

Make GNOME Wayland fully usable with SteamVR: **physical mouse, physical
keyboard, VR-controller mouse, and VR keyboard/programmatic input — all four
working simultaneously in the same session.** No device grabbing, no mode
switching, no compositor patches, nothing system-wide.

**Status:** Phases 1–7 code-complete. Simultaneous input **proven** on
Mutter 51.2 (13/13 automated checks against the production daemon, 10/10
D-Bus checks, 30-min soak). EIS delivery across application types
**proven** (25/25: native Wayland, XWayland, scroll, and
click-to-activate/focus-transfer — `tests/run-app-matrix-test.sh`). The
VR-controller forwarder (`forwarder/vr-forward`) has its **forward mode
implemented** — mapping engine unit-tested (8/8) and full pipeline verified
via `vr-forward sim` against the live bridge; input surface mapped in
[docs/PSVR2_INPUT_SURFACE.md](docs/PSVR2_INPUT_SURFACE.md). **Live VR-session
validation is the remaining step** (confirm bit/axis layout + feel with
`vr-forward probe`/`forward`); the checklist is in
[docs/STEAMVR_INTEGRATION.md](docs/STEAMVR_INTEGRATION.md) §5.

## How it works

```
VR apps / SteamVR                GNOME desktop
─────────────                    ─────────────
line commands ──► unix socket ┌───────────────┐   XDG RemoteDesktop    ┌─────────────┐
            (0600, per-user)  │ gnome-vr-bridge│──► portal consent ──► │   Mutter    │
D-Bus status/control ◄────────►│  (Rust daemon) │   EIS/libei session  │ default seat│
                              └───────────────┘                       └─────────────┘
GNOME Shell extension ◄──► D-Bus (io.github.gnomevrbridge)              ▲    ▲
  spawns + supervises the daemon,                        │    │
  indicator, status menu, reconnect/debug         physical kbd/mouse ───┘    │
   VR-controller input: vr-forward ──► same socket        (one seat, no grab)
```

- **The extension is self-contained**: it bundles the daemon binary
  (`extension/bin/`, stripped, ~3.7 MB) and supervises it — spawns it at
  login, respawns it on crash (bounded), graceful-quit on disable. **No
  systemd, no separate service setup.** A manually started daemon
  (`scripts/start-bridge.sh`) is *adopted*, not duplicated.

- The daemon holds a long-lived **EIS (libei) session** through the XDG
  RemoteDesktop portal. Mutter injects the resulting virtual pointer +
  keyboard onto the **default seat** — the same seat as the physical
  devices, same focus, no capture. (Verified in Mutter 51.2 source and by
  test; see [docs/RESEARCH.md](docs/RESEARCH.md).)
- **Mutter's InputCapture is never used** — it intercepts all seat input by
  design (it stole control once during research; documented in
  [docs/TESTING.md](docs/TESTING.md) §2).
- **Scope: SteamVR only.** VR-controller input is forwarded by this
  project's own `vr-forward` (SteamVR → bridge socket → EIS). Third-party
  overlays are out of scope. The kernel uinput path exists only in the test
  harness (uinput-sim) — its coexistence with the EIS path is proven by the
  concurrent test suite.
- Consent: expect **at most one portal dialog per login** (first daemon
  start asks; reconnects and same-path restarts don't re-ask — verified).
- The daemon supervises its session (exponential-backoff reconnect) and
  exposes status/control over D-Bus for the extension.

## Components

| Path | What it is |
|---|---|
| `bridge/` | Rust daemon: libei/liboeffis FFI, unix-socket input interface, D-Bus service (zbus), reconnect supervisor |
| `forwarder/` | `vr-forward` (Rust, OpenVR): SteamVR controller input forwarder — `probe` (measure surface), `forward` (live mapping → bridge), `sim` (synthetic-state pipeline test); mapping unit-tested |
| `extension/` | GNOME Shell extension (GJS): panel indicator, status menu, reconnect + debug toggle, **daemon supervisor** (bundles + spawns + respawns the daemon) |
| `prototype/` | The C prototype that proved the EIS approach (`eis-proto`) — kept as reference |
| `tests/` | Automated harness: uinput simulator, GTK4 test target, orchestrator, analyzer, app-delivery matrix, D-Bus & extension tests, AT-SPI observation helper |
| `scripts/` | `start-bridge.sh`, `stop-bridge.sh`, `soak-test.sh`, `check-vr-stack.sh`, `diagnose-pipewire.sh` |
| `packaging/` | `install.sh` / `uninstall.sh` — user-level only (no sudo, no systemd) |
| `docs/` | RESEARCH, TESTING, VR_INPUT_PROTOCOL, STEAMVR_INTEGRATION, PIPEWIRE_DIAGNOSTICS |

## Quick start (development)

```bash
cd bridge && cargo build --release
../scripts/start-bridge.sh        # a portal consent dialog appears — approve it
../tests/bridge-send.py status    # → "state": "ready"
../tests/bridge-send.py type "hello vr"
```

Full simultaneous-input test suite (needs the GTK4 target; ~45 s, hands off
mouse/keyboard during the run):

```bash
./tests/run-simultaneous-test.sh /tmp/vrtest && python3 tests/analyze.py /tmp/vrtest
```

## Install / uninstall (user-level — no sudo, no systemd)

```bash
./packaging/install.sh      # build + bundle the daemon into the extension,
                            # install the extension, enable it at next login
./packaging/uninstall.sh    # reverses everything; SteamVR/VR drivers untouched
```

The extension **is** the service: it spawns and supervises its bundled
daemon automatically (start at login, bounded respawn on crash, graceful
quit on disable). After install: log out/in once (GNOME only scans
extension directories at shell startup), approve the portal consent dialog
on first start (one click per login), then verify with
`scripts/check-vr-stack.sh` and `tests/extension-test.sh`.

Dev alternative: `scripts/start-bridge.sh` runs the daemon manually — the
extension *adopts* a running daemon instead of spawning its own (and never
kills one it didn't spawn).

## VR integration (SteamVR only)

See [docs/STEAMVR_INTEGRATION.md](docs/STEAMVR_INTEGRATION.md): architecture
of the full stack, how to run it, and the **manual VR-session test
checklist**. The PSVR2 controller input surface (what the driver exposes to
OpenVR, legacy vs action view, mapping proposal) is documented in
[docs/PSVR2_INPUT_SURFACE.md](docs/PSVR2_INPUT_SURFACE.md).

## Testing summary

| Suite | Result |
|---|---|
| Simultaneous input vs production daemon (`run-simultaneous-test.sh`) | **13/13 PASS** |
| EIS delivery matrix (`run-app-matrix-test.sh`: native Wayland, XWayland, scroll, click-to-activate/focus-transfer) | **25/25 PASS** |
| D-Bus service (`tests/dbus-test.py`) | **10/10 PASS** (incl. live Reconnect) |
| 30-min soak (`scripts/soak-test.sh`) | see docs/TESTING.md §6 |
| PipeWire/portal diagnostics (`scripts/diagnose-pipewire.sh`) | 11 OK / 3 benign WARN / 0 FAIL |
| VR stack check (`scripts/check-vr-stack.sh`) | 7 OK / 2 expected-WARN (VR off) / 0 FAIL |
| Live VR session (Test 10) | **pending** — checklist ready; vr-forward forward mode implemented (unit+sim tested), live validation next |

Details, evidence and reproduction steps: [docs/TESTING.md](docs/TESTING.md).

## Limitations (read before trusting anything)

- **Sub-20 ms dual-source click bursts can be swallowed** at the window
  gesture level (0/6 delivered at gap 0; 100% at ≥30–50 ms). Kernel-path
  clicks were never affected. VR clients should not emit simultaneous
  multi-source clicks closer than ~30 ms.
- **Mutter's EIS seat has no TEXT capability** — the bridge types via ASCII
  keycode mapping with synthesized Shift. Non-ASCII text is unmapped (v1).
- **Single-threaded daemon**: `hold`/`type` block the loop briefly; avoid
  flooding the socket.
- **One cursor**: physical and virtual pointers share Mutter's single
  cursor; last motion wins (by design — two cursors were never a goal).
- **Extension needs a shell restart** for first load (GNOME limitation, not
  ours); it self-heals afterwards.
- **VR-controller input needs `vr-forward`** (in development): without it,
  VR controllers drive only the SteamVR UI — nothing reaches desktop apps.
- Live SteamVR session behavior: pending the §5 checklist.

## Documentation

1. [docs/RESEARCH.md](docs/RESEARCH.md) — architecture chain, Mutter source
   findings, InputCapture warning, risks
2. [docs/TESTING.md](docs/TESTING.md) — full test report + Phase 3+ addendum
3. [docs/VR_INPUT_PROTOCOL.md](docs/VR_INPUT_PROTOCOL.md) — socket + D-Bus
   interface specification
4. [docs/STEAMVR_INTEGRATION.md](docs/STEAMVR_INTEGRATION.md) — VR stack
   guide + manual test checklist + delivery verification record
5. [docs/PSVR2_INPUT_SURFACE.md](docs/PSVR2_INPUT_SURFACE.md) — PSVR2 Sense
   controller input surface (driver source + profiles) and mapping proposal
6. [docs/PIPEWIRE_DIAGNOSTICS.md](docs/PIPEWIRE_DIAGNOSTICS.md) — capture
   diagnostics + failure-mode reference

## License

TBD — to be chosen before any public release.