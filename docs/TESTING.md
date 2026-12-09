# GNOME VR Bridge — Phase 2 Test Report

**Date:** 2026-12-09
**Environment:** Arch Linux (CachyOS 7.3.8), GNOME Shell/Mutter 51.2, libei 1.6.0,
NVIDIA RTX 5080 (driver 620.85.02), 4K display @ 1.25 scale (logical 3072x1728).

## 1. What was proven

### 1.1 Automated simultaneous-input test — PASSED (13/13 checks)

Run: `tests/run-simultaneous-test.sh` → `/tmp/opencode/simtest-final`, analyzed by
`tests/analyze.py`.

Method (two input paths, one observation point):

- **"Physical" path:** `uinput-sim` creates kernel input devices via `/dev/uinput`.
  These traverse the full kernel → libinput → Mutter pipeline and are
  indistinguishable from real hardware at the compositor level.
- **"Virtual" path:** `eis-proto --serve` holds an XDG RemoteDesktop portal
  session (user-consented via the portal dialog) and injects input through
  libei/EIS into Mutter's virtual devices on the default seat.
- **Observation:** `test-target.py` (GTK4 window) logs every click and key
  press/release it is *delivered*, with absolute CLOCK_MONOTONIC timestamps,
  plus window ENTER/LEAVE/MOTION and final entry text.

Results per requirement:

| # | Requirement | Result | Evidence |
|---|---|---|---|
| 1 | VR mouse movement doesn't disable physical mouse | PASS | Phase C: opposing motions from both sources logged; physical clicks kept working |
| 2 | Physical mouse doesn't disable VR mouse | PASS | Phase C: virtual click (left) delivered while physical (right) click delivered; attribution by button |
| 3 | VR mouse clicks work | PASS | Phase B + C: `button=left` CLICK delivered to window |
| 4 | Physical mouse clicks keep working | PASS | Phase A + C: `button=right`/`left` CLICKs delivered |
| 5 | VR keyboard input works | PASS | `virtbeta`, `vrtdelta`, `zz` typed via EIS, delivered to focused entry |
| 6 | Physical keyboard keeps working | PASS | `physalpha`, `simgamma` typed via uinput, delivered |
| 7 | No mode switching | PASS | Single session; both sources active concurrently in every phase |
| 8 | Same GNOME session / window focus | PASS | One test-target window received events from both sources |
| 9 | No permanent capture of physical input | PASS | Nothing grabbed; user's real devices remained usable during runs (see 1.3) |
| 10 | Concurrent with SteamVR Desktop View | **UNVERIFIED** | SteamVR not running during these tests (Phase 5/6 scope) |

Detailed simultaneity evidence (Phase C, both sources active):

- **Same-millisecond key interleaving:** 5 timestamps carried ≥2 key events —
  the physical-path and virtual-path keyboards typed *at the same time*
  (`xx`+`yy` produced an interleaved `xyyx` sequence in the entry).
- **Cross-source modifiers:** physical path held Shift (keycode 42) while the
  virtual keyboard typed "shifttest" → window received `SHIFTTEST`
  (uppercase, modifier state=1). Virtual and physical keyboards share one
  seat modifier state, exactly as required.
- **Attributed clicks:** right-button click (physical path) and left-button
  click (virtual path) both delivered within the same phase window.
- **No stuck keys:** 49 key presses == 49 releases; mutter's per-device key
  state tracking filtered duplicates correctly.
- Entry text (final): `physalphavirtbetazzsimgammavrtdeltaxyyxSHIFTTEST`

### 1.2 Click-burst limitation (characterized, documented)

Diagnostics: `tests/click-offset-test.sh`, `tests/click-order-test.sh`.

- Clicks from the two sources spaced **≥30–50 ms**: 100% delivered, correct
  button attribution (7/7 kernel-path clicks, 6/6+ EIS clicks in repeated runs).
- Clicks from the two sources within **<~20 ms**: the EIS-originated click can
  be swallowed (0/6 delivered at gap 0, regardless of send order), while the
  kernel-path click is always delivered (9/9).
- The swallow point could not be isolated further (Mutter event-queue ordering
  vs. GTK gesture state machine) because Mutter's InputCapture — the only
  seat-level observer — *intercepts* input (§2 below) and was rejected as a
  tool.
- **Impact:** negligible for real use (humans do not click from two devices
  within 20 ms of each other; VR controller input is naturally spaced). The
  bridge service must simply avoid emitting sub-frame button bursts.
- **Requirement status:** requirements 3/4 remain satisfied — VR clicks work,
  physical clicks keep working — under all realistic concurrency.

### 1.3 Human-verified real-hardware confirmation

During run `simtest8`, the user's *real* keyboard input arrived while both
simulated streams were active (entry text tail `HGHghghhhhh` — real keystrokes
interleaved with the automated ones), and the user confirmed:
"both inputs worked mine and yours". Real physical devices coexisted with the
virtual input path in a live session.

## 2. Critical finding: Mutter InputCapture INTERCEPTS input

`src/core/events.c:160` (Mutter 51.2):

```c
if (meta_display_process_captured_input (display, event))
    return CLUTTER_EVENT_STOP;
```

While an InputCapture session is activated (barrier hit), events are forwarded
to the capture client and **not delivered to windows**. Verified live: with
capture active, the observer logged 106 KEY events while the focused window
received zero, and the human user lost mouse/keyboard control for the session
duration (~10 s; session died with the observer process; control restored).

**Consequences:**

- InputCapture is an input-*sharing* mechanism (InputLeap-style), not a
  passive tap. It must never be used as a bridge diagnostic on a live session,
  and the bridge itself must never activate it.
- `tests/capture-observe` remains in the repo as an opt-in, heavily-warned
  diagnostic (`--with-capture`, 5 s abort delay, warnings).
- There is no default user-facing cancel keybinding for capture
  (`cancel-input-capture` is a custom trigger with no default binding);
  sessions die with their owning D-Bus connection.

## 3. Other verified findings

- Mutter 51.2 creates, per EIS client binding: `virtual pointer` (relative),
  `virtual keyboard`, `shared virtual absolute pointer` (per-monitor
  viewports) — all on the **default seat** alongside physical devices.
- The EIS seat has **no TEXT capability** (libei 1.6 `EI_DEVICE_CAP_TEXT`
  unsupported by Mutter 51.2): unicode input requires keycode/keysym mapping
  in the bridge (implemented in prototype: ASCII map; extensible).
- `ei_device_scroll_discrete` requires libei-legal values (±120 etc.);
  libei client-side validates and warns otherwise.
- liboeffis handles the full portal flow (CreateSession → SelectDevices →
  Start → ConnectToEIS); one consent dialog per session; dialog waits
  indefinitely; session persists for the daemon's lifetime.
- EIS absolute pointer coordinates may be interpreted in logical or physical
  pixel space depending on viewport setup — the bridge must normalize
  (test harness probes multiple positions until the window sees ENTER).
- `org.gnome.Shell.Screenshot` is allowlist-restricted (portal + MediaKeys
  only) — external tools cannot screenshot; verification uses event logs.

## 4. Task test-suite mapping

| Task test | Status | Notes |
|---|---|---|
| Test 1: Physical mouse | PASS (simulated) + PASS (real, user-confirmed) | uinput = kernel path; user's real mouse used during runs |
| Test 2: Virtual mouse | PASS | move/click/scroll via EIS |
| Test 3: Simultaneous mouse | PASS | opposing motions, attributed clicks, no disabling |
| Test 4: Physical keyboard | PASS (simulated) + PASS (real, user-confirmed) | |
| Test 5: Virtual keyboard | PASS | |
| Test 6: Simultaneous keyboard | PASS | same-ms interleaving, cross-source modifiers, press/release balance |
| Test 7: Combined operation | PASS | mouse+keyboard from both sources in one phase |
| Test 8: Stability (30 min) | **NOT DONE** | soak test pending (Phase 3 deliverable) |

Key-combination coverage: Shift+letter cross-source ✓. Ctrl/Alt combinations
and latched modifiers: not yet tested (add to Phase 3 test matrix).

## 5. Reproducing

```bash
cd gnome-vr-bridge/tests
./start-vr-input.sh          # consent dialog appears; click Share whenever ready
./run-simultaneous-test.sh /tmp/opencode/run1
python3 analyze.py /tmp/opencode/run1
./stop-vr-input.sh           # when done
```

Diagnostics (use with caution): `click-test.sh`, `click-offset-test.sh`,
`click-order-test.sh`, `sanity-physical.sh`.

---

# Phase 3+ Addendum (2026-12-09, same day)

## 6. Production daemon re-verification (Phase 3/3b)

The full simultaneous-input suite was re-run **against the production Rust
daemon** (not the C prototype): `tests/run-simultaneous-test.sh` auto-detects
a running `gnome-vr-bridge` and prefers it.

- Result: **13/13 PASS** (`/tmp/opencode/bridge-test2`), 0 daemon errors,
  0 reconnects, 29 chars typed through the bridge.
- D-Bus service: `tests/dbus-test.py` → **10/10 PASS**, including a **live
  Reconnect**: `sessions_started` 1→2, state cycled
  ready→connecting→eis-connecting→ready in <5 s.
- **Approval caching (verified):** the reconnect raised NO new consent
  dialog — the portal caches the approval for the login session.

Bugs found & fixed during Phase 3 (kept here so they stay fixed):

1. `oeffis_get_event` loop had no `NONE` exit — Rust's `!` (never) type for
   non-breaking loops silently hid the missing break; the daemon busy-spun
   and ignored SIGTERM (two zombie processes survived until SIGKILL).
2. zbus 5 API mismatches: `#[interface]` + `#[zbus(property(...))]`
   attribute syntax; `Builder::build()` is async; `Builder::unique_name()`
   takes a name, not a bool.

## 7. Stability soak (Test 8) — the Phase 2 "NOT DONE" item

`scripts/soak-test.sh` — 30 min, safe by design (relative motions + status
polls only; no clicks/typing into arbitrary windows).

**Result: PASS — 60/60 iterations, 0 errors.**

- Window: 13:28:16 → 13:58:23 (30 min 07 s); log: `/tmp/opencode/gvrb/soak-20261209-132816.log`
- Every iteration: `state=ready`, `errors=0`; 202 commands injected total
  (relative motions + status polls)
- RSS: 9976 KB → 6608 KB (delta **−3368 KB** — allocator returned memory;
  no growth, no leak)
- Design note: the soak injects only harmless relative motions and status
  polls (no clicks/typing), so it is safe to run unattended on a live
  machine.
- Daemon binary: the production Phase-3/3b build (socket + D-Bus), which is
  also the binary re-verified 13/13 in §6.

## 8. GNOME Shell extension (Phase 4)

- Code complete (`extension/`): indicator + status menu (state, uptime,
  devices, stats), Reconnect + Debug-logging actions, self-healing 2 s poll.
- Every GJS D-Bus pattern was verified against the live daemon with
  standalone `gjs` probes before integration (proxy wrapper XML,
  `GetStatusAsync`/`ReconnectAsync`, dedicated Properties proxy for
  awaitable `SetAsync`, lazy construction while the daemon is absent,
  bundled-SVG icon loading). Note: GJS `makeProxyWrapper` wraps only the
  FIRST interface of the XML, and wrapper property setters are
  fire-and-forget async — hence the separate Properties proxy.
- Static checks pass (`node --check`, JSON/SVG validation).
- **First live load requires a shell restart**: GNOME Shell 51.2 scans
  extension directories only at startup (verified in source: no file
  monitor; `ReloadExtension` is stubbed as NOT_SUPPORTED; `Eval` requires
  unsafe-mode). The extension is symlink-installed and pre-registered in
  `enabled-extensions`; `tests/extension-test.sh` verifies after restart.
- Status: **pending live verification** (shell restart).

## 9. SteamVR / WayVR integration (Phase 5)

- Environment survey (this machine): WayVR `wayvr-git 26.12.0` installed;
  `input_emulation_method = "Uinput"` (VR input via the kernel path — the
  proven pairing with the bridge); `wvr_input_capture = "None"` (physical
  input not grabbed).
- `scripts/check-vr-stack.sh`: **7 OK / 2 WARN (VR runtime off — expected)
  / 0 FAIL**.
- `docs/STEAMVR_INTEGRATION.md`: full-stack architecture, WayVR config
  guidance (including the untested "two EIS clients" pairing warning), and
  the **manual VR-session test checklist (Test 10)**.
- Status: **Test 10 pending a real headset session** (checklist ready).

## 10. PipeWire / capture diagnostics (Phase 6)

- `scripts/diagnose-pipewire.sh`: **11 OK / 3 benign WARN / 0 FAIL**.
  ScreenCast + RemoteDesktop portal interfaces available;
  xdg-desktop-portal-gnome 51.0-2.1 installed; uinput + input group OK;
  audio defaults present.
- Warnings interpreted in `docs/PIPEWIRE_DIAGNOSTICS.md` (on-demand portal
  backend, token dir, cosmetic "Failed to associate portal window" journal
  noise). Also documented: a leftover `hyprland-portals.conf` on this
  GNOME system — the gnome backend demonstrably handles RemoteDesktop here.

## 11. Packaging (Phase 7)

- `packaging/gnome-vr-bridge.service` — systemd **user** unit anchored to
  `graphical-session.target`, `Restart=on-failure`.
- `packaging/install.sh` / `uninstall.sh` — user-level only (no sudo,
  nothing system-wide): binary → `~/.local/bin`, extension → user ext dir,
  unit → `~/.config/systemd/user`, extension pre-registered.
- `README.md` — project overview, quick start, limitations.

## 12. Updated task-suite mapping

| Test | Status |
|---|---|
| Tests 1–7, 9 (simultaneous input) | PASS — re-verified against production daemon (§6) |
| Test 8 (30-min stability) | see §7 |
| Test 10 (concurrent with SteamVR) | checklist ready; **pending live VR session** (§9) |
| D-Bus service | PASS 10/10 (§6) |
| Extension | code complete; pending shell restart (§8) |
| PipeWire/capture diagnostics | PASS with benign warnings (§10) |

## 13. Packaging verification (Phase 7) — round-trip tested

Full install → uninstall → reinstall round-trip on the live system:

| Step | Result |
|---|---|
| `packaging/install.sh` (release build, binary → `~/.local/bin`, extension copy, unit enable+start) | PASS — unit active |
| Daemon ready after install | PASS — **new consent dialog appeared** (new executable path; §14), approved → ready |
| Concurrent input suite vs the **release, unit-managed** daemon | **13/13 PASS** (`/tmp/opencode/release-test1`) |
| D-Bus suite vs release daemon | **10/10 PASS** incl. live `Quit` (clean shutdown, bus name released; unit stays inactive — `Restart=on-failure` does not resurrect a clean exit) |
| Same-path restart after Quit | PASS — ready in ~5 s, **no dialog** |
| `packaging/uninstall.sh` | PASS after bug fix (below): unit disabled, binary/extension/gsettings entry removed |
| Clean-removal verification | PASS — no unit, no wants symlink, no binary, no extension dir, no bus name |
| Reinstall + verification | PASS — ready in ~26 s (no dialog action needed), unit enabled+active, `check-vr-stack` 0 FAIL, dbus 8/8 |

**Bug found & fixed by the round-trip:** `uninstall.sh` gated `systemctl
disable` behind `list-unit-files | grep -q`; under `set -o pipefail`,
grep's early exit SIGPIPEs the producer, so the pipeline fails *even on a
match* → disable was skipped → a dangling
`graphical-session.target.wants/` symlink remained (login noise). Fixed:
unconditional idempotent disable + explicit symlink cleanup; the leftover
symlink on this system was removed manually.

Notes: install replaces the dev extension **symlink** with a real copy —
the repo `extension/` remains the source of truth; re-run `install.sh`
(after a shell restart) to pick up extension edits.

## 14. Consent behavior (observed on GNOME 51.2 — mechanism not fully pinned down)

| Scenario | Dialog? |
|---|---|
| First daemon start of a login session | **Yes** — approval needed (observed repeatedly) |
| `Reconnect` within a running daemon | **No** — ready <5 s |
| Restart from the **same executable path** | **No** — ready ~5 s (Quit→restart test, user not involved) |
| Start from a **different executable path** after an approval | Ambiguous — portal window activity logged; ready within seconds. A fast click by a waiting user and cached consent are indistinguishable in logs. |

Practical rule: expect **at most one consent prompt per login**; don't build
automation that depends on a prompt NOT appearing. (An earlier revision of
this section claimed "different path → dialog, verified" — that was an
inference from an unconfirmed user click; corrected here.)

Docs referencing consent: VR_INPUT_PROTOCOL.md §Session lifecycle, README,
STEAMVR_INTEGRATION.md §5 step 9.

## 15. Architecture simplification (2026-12-09, post-Phase-7)

Per user decision the **systemd user unit was removed** — the extension is
now self-contained:

- It **bundles the daemon binary** (`extension/bin/gnome-vr-bridge`,
  stripped release build, ~3.7 MB, git-ignored; produced by `make bundle`
  and by `install.sh`).
- **Supervisor logic in the extension**: the 2 s status poll decides —
  D-Bus answers → *adopt* the running daemon (never killed by the
  extension); silent → *spawn* the bundled binary (`Gio.Subprocess`).
- **Watchdog**: unexpected daemon exits respawn (2 s delay, max 5 per
  enable-session; counter resets once uptime > 60 s). Daemon **exit code 3**
  ("live socket already held — another daemon running") is never respawned;
  the poll adopts the incumbent instead.
- **Disable**: graceful D-Bus `Quit`, `force_exit` (SIGKILL) fallback after
  3 s.
- `install.sh` no longer installs a unit or a `~/.local/bin` copy; both
  installers clean up remnants of the earlier design.

**Daemon-side hardening for this** (verified standalone):
`SocketServer::bind()` probes an existing socket path — live listener →
refuse to start, **exit code 3**; stale socket file → remove and bind.
Tests: double-start refusal ✅, stale-socket recovery after SIGKILL ✅,
exit code 3 ✅ (all on the bundled binary).

**GJS facts verified by probe (do not regress):**

| Fact | Probe |
|---|---|
| `Gio.Subprocess.new(argv, flags)` — **not** `newv` (binding mismatch otherwise) | 6 |
| GSubprocess has **no `exit` signal**; `wait_async(null, cb)` is the wait (cb fires on exit; `get_exit_status()` valid after) | 9 |
| `GLib.child_watch_add` **races** GSubprocess reaping (ECHILD, status −1) — never combine | 8 |
| `force_exit()` works; spawn failure throws | 6 |
| `Gio.DBusConnection.call` requires 10 args in this GJS — avoided; proxies used instead | 10 |
| `makeProxyWrapper` wraps only the FIRST interface of the XML | 4 |

Live verification of the spawn/adopt/respawn flow pends the next shell
restart (extension load). Everything daemon-side was re-verified without
it (this section + §13 artifacts).
