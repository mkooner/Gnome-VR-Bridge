# Window Activation & Input Routing — Investigation Report

Date: 2026-12-10 · Scope: "VR input works in Steam but cannot open/activate/
double-click other desktop applications" · Status: **root cause identified
with evidence; no Mutter defect found**

---

## 1. Root cause (summary)

Two independent facts explain every reported symptom:

**Fact A — No VR input ever reached the GNOME desktop.**
The only VR→desktop path in this stack is
`vr-forward → bridge socket → EIS`. The journal across every session and both
boots shows **zero persistent client connections** to the bridge (only
sub-second connect/disconnect pairs from test tools). `vr-forward` never ran
against a live session. Therefore no VR click, motion, or double-click was
ever injected — window activation, app launching, and focus transfer could
not work, because nothing arrived.

**Fact B — What "worked" was SteamVR's own native input.**
Steam's desktop interface inside the headset is rendered and operated by
SteamVR itself (its input processing and compositor path). That path never
touches GNOME/Mutter or the bridge. It working says nothing about the
desktop-injection path — and its absence of effect on other apps is exactly
what Fact A predicts.

**The injection path itself is healthy and already implements full activation
semantics.** The automated matrix (28/28, re-run 2026-12-10) proves EIS
clicks activate unfocused windows, transfer keyboard focus, deliver to native
Wayland and XWayland apps, and register as genuine double-clicks. Mutter 51.2
source review confirms EIS devices are ordinary seat devices and clicks follow
the exact physical click-to-focus path. **No Mutter fix, no Shell extension,
and no xdg-activation token handling is required or appropriate.**

## 2. Event-flow diagram (verified chain)

```
PSVR2 Sense controller
  │ BT HID
  ▼
monado pssense driver → DriverKit steamvr_psvr2 plugin
  │ SteamVR legacy view (GetControllerState)
  ▼
vr-forward (forwarder/src/forward.rs)          ← NEVER RAN IN ANY SESSION
  │ ~10 ms poll: stick→rel, R2→click(+double-tap), L-stick→scroll, face→key
  ▼ unix socket $XDG_RUNTIME_DIR/gnome-vr-bridge/input.sock (0600)
bridge daemon (bridge/src/main.rs, eis.rs)
  │ line protocol → state==Ready gate → libei commands
  ▼ liboeffis (bridge/src/eis_ffi.rs)
xdg-desktop-portal → xdg-desktop-portal-gnome   ← consent broker only
  │ org.gnome.Mutter.RemoteDesktop.Manager.CreateSession/Start/ConnectToEIS
  ▼ raw EIS file descriptor
Mutter 51.2 embedded libeis server (src/wayland/meta-eis.cpp)
  │ clutter_input_device_new_virtual(): relative pointer + keyboard
  │ (+ absolute pointer ONLY if pointer-constraints requested — we don't)
  ▼ "mutter default seat" — identical pipeline to physical devices
Mutter input handling (src/core/meta-seat-impl.cpp, src/wayland/meta-wayland.c)
  │ pointer focus follows the single shared cursor
  │ button press on inactive surface → meta_wayland_surface_maybe_activate_for_click()
  │   (meta-wayland.c:2611-2652; focus-mode=click is the default, :7724)
  ▼
Application (GTK4 native | XWayland via Mutter's X input emulation)
  │ client-side double-click detection: GtkGestureMultiPress,
  │   dbl_click_time = XSETTINGS double-click (400 ms on this system)
  ▼
effect observed in app event log (tests/test-target.py)
```

Key property: **nothing in this project forces, influences, or bypasses
window activation.** Activation is 100% Mutter's normal click-to-focus
reacting to compositor-recognized input. The extension is UI + daemon
supervisor only (no window-management code); there is no Steam-specific logic
anywhere (grep-verified).

## 3. Evidence

| Claim | Evidence |
|---|---|
| Forwarder never connected | `journalctl` both boots: only short test-tool connections (clients 1–15, all <1 s); no persistent client; `pgrep vr-forward` never seen during a session |
| EIS clicks activate windows | Matrix phase 4: click on UNFOCUSED window → it activates, keys flow to it, other window receives nothing, switch-back works (2026-12-10 run) |
| Delivery to native + XWayland | Matrix phases 1–2: ENTER/click/keys/clipboard/text exact on both backends |
| Mutter treats EIS as normal input | Mutter 51.2 source: `meta-eis.cpp` creates virtual Clutter devices on the seat; `handle_pointer_down` (meta-wayland.c:2611-2652) runs the same activation path for button events; EIS sends `button` events (not touch/gesture), so click-to-focus applies |
| Double-click is client-side | GTK4 `GtkGestureMultiPress`: presses within `dbl_click_time` (XSETTINGS; 400 ms here) and `dbl_click_distance` (5 px) count as one multi-press. Mutter neither merges nor swallows well-spaced clicks |
| Double-click works via EIS | Matrix phase 5 (new): fast pair (~120 ms) → GTK `n_press=2` (DOUBLE_CLICK); slow pair (~600 ms) → two singles; all 4 events delivered |
| xdg-activation-v1 irrelevant | It exists for *client-requested* activation with compositor-issued tokens (notifications etc.). Compositor-recognized input (EIS) needs no token; using it here would be the wrong mechanism |
| No Shell component needed | Mutter's native path already activates; an extension force-activating windows would be arbitrary focus stealing (design rule violation) |

## 4. Identified faulty code paths

1. **Operational (primary):** no component ever starts `vr-forward` with the
   VR session — known gap ("SteamVR auto-start component", future work).
   Until it runs, the desktop path is dead by construction.
2. **Double-click gap (fixed):** forward mode previously emitted one click
   per pull with a strict re-arm below 0.35 — a quick double-tap that doesn't
   fully release produced only one click. Fixed in `f7eb03a` (double-tap →
   second click within 400 ms window, ≥30 ms spacing, partial release to the
   0.35–0.45 band suffices).
3. **Robustness risks for when the path goes live** (codebase audit, ranked):
   - **R3 shared-cursor race** — physical and virtual pointers share one
     Mutter cursor; last motion wins (by design). If the physical mouse moves
     between a client's move and its click, the click lands wherever the
     cursor drifted. Most plausible mechanism for "click delivered but wrong
     window activated" once live; invisible in current logs.
   - **R8 silent drops** — commands during session PAUSED/not-Ready are
     dropped, never retried (transient reconnects lose clicks).
   - **R6 stuck keys on forwarder exit** — held face-button keys are never
     released when `vr-forward` dies (Ctrl-C / socket error); Mutter keeps
     the key down. Buttons are safe (atomic click); keys are not.
   - **R7 `hold` blocks the daemon loop up to 2 s** — can stretch a
     double-tap beyond the double-click window if another client holds.
   - **R4 sub-20 ms bursts** — swallowed at gesture level; mitigated only in
     the forwarder (`click_min_gap` 30 ms), not enforced daemon-side.
   - **R1 `abs` coordinate-space ambiguity** — logical vs physical pixels
     unresolved; the forwarder uses `rel`-only motion, so it is unaffected,
     but any `abs`-using client on a differently-scaled machine clicks wrong.
   - **R9** forwarder's 3 s socket read timeout kills it on daemon stalls
     (which then triggers R6).

## 5. Implemented fixes (this investigation)

| Fix | Where | Verification |
|---|---|---|
| Trigger double-tap → double-click | `forwarder/src/forward.rs` (`f7eb03a`) | 12/12 unit tests; `sim` delivery vs live bridge (clicks 0→3, errors 0) |
| Double-click delivery test (positive + negative control) | `tests/run-app-matrix-test.sh` phase 5; `tests/test-target.py` logs `npress`/`DOUBLE_CLICK` | Matrix phase 5, run 2026-12-10 |
| **R6**: per-client held-key tracking; daemon injects key-up for every key a client left held on disconnect | `bridge/src/socket.rs`, `bridge/src/main.rs` | Matrix phase 6: one-shot client presses 'a' and dies → press + cleanup release both observed (same-ms) |
| **R8**: `dropped_not_ready` counter + recovery summary; forwarder buffers click/key commands (600 ms TTL, FIFO, cap 16) and drops stale motion/scroll | `bridge/src/eis.rs`, `bridge/src/main.rs`, `forwarder/src/forward.rs` | Code review + build; recovery summary log path; forwarder unit tests 12/12 |
| **Phase 7 diagnostics**: log timestamps + command sequence + client attribution; INFO device pause/resume; `last_abs` in status; `scripts/diagnose-input.sh` snapshot command; AT-SPI `focus` mode (best-effort) | `bridge/src/main.rs`, `bridge/src/eis.rs`, `scripts/diagnose-input.sh`, `tests/atspi-dump.py` | Snapshot script verified against the live daemon |
| **Drag support + faithful trigger semantics** (audit R5 resolved): `button down/up` protocol commands; triggers forward a *held button* (tap=click, double-tap=double-click via the app's own timer, hold+stick=drag); per-client held-button cleanup on disconnect | `bridge/src/protocol.rs`, `bridge/src/eis.rs`, `bridge/src/socket.rs`, `bridge/src/main.rs`, `forwarder/src/forward.rs` | 15/15 unit tests; matrix phase 7 (press → motions → release in order, one cycle) |

## 6. Required GNOME Shell / service changes

**None.** Mutter already performs pointer-based activation for EIS input
(proven empirically and in source). Adding a Shell D-Bus activation interface
or extension-side `window.activate()` would be focus stealing by another
name and violates the project's design rules. The portal/EIS/consent
architecture stays as-is.

## 7. Diagnostics (Phase 7) — current state and gaps

Present: `--debug` command logging, D-Bus `StatusJson` (state, devices,
counters), per-command ERR replies, extension menu, `check-vr-stack.sh`,
forwarder `--verbose` + 5 s heartbeat.

Missing (audit Q11) — needed to distinguish "click delivered but window not
activated" causes live:

1. No pointer-position state (daemon never tracks the cursor; `click` is
   logged without coordinates).
2. No timestamps / inter-arrival metrics in daemon logs (the <20 ms swallow
   and double-click windows are unobservable at runtime).
3. No focus visibility (nothing reports which surface/window has pointer or
   keyboard focus).
4. No client attribution (up to 16 clients share one device + counters).
5. No INFO-level device pause/ready telemetry (drops during PAUSED are
   silent).

**Implemented 2026-12-10** (all items addressed, with one caveat):

1. ✅ `last_abs` (x, y, age_ms) in `status` — the daemon's own last absolute
   injection. Caveat: relative motions and physical-mouse movement remain
   invisible (no API to read the live cursor), so it is a lower bound.
2. ✅ Debug command logs now carry monotonic ms since daemon start, a
   command sequence number, and the client id:
   `[bridge][cmd t=123456ms #42 c3] "click left" -> OK`.
3. ✅ Best-effort: `tests/atspi-dump.py focus` reports ACTIVE windows;
   `scripts/diagnose-input.sh` snapshots it. Caveat: on this stack AT-SPI
   reports `focused` on the Shell's Main stage and no ACTIVE app window,
   so app-level focus visibility remains behavioral (which window's log
   receives the events — what the matrix asserts).
4. ✅ Client ids assigned per connection and included in connect/disconnect
   and command logs.
5. ✅ Device pause/resume now log at INFO (not debug-only); the
   `dropped_not_ready` counter is summarized to the journal on every
   recovery to Ready.

**Diagnostic command**: `scripts/diagnose-input.sh [outfile]` — one
snapshot of bridge status (incl. new fields), AT-SPI active window, portal
processes, forwarder presence, journal + install-log `[bridge]` lines, and
input-policy settings, with interpretation hints. Run it while reproducing
a problem; for per-command detail enable DebugLogging first.

## 8. Testing status

**Performed (no VR required):**

- Matrix **30/30** (2026-12-10, hardened daemon): native Wayland delivery,
  XWayland delivery, gedit scroll, click-to-activate/focus transfer,
  **double-click delivery** (phase 5), **stuck-key cleanup on client
  disconnect** (phase 6 — press + cleanup release observed in the same ms).
- Forwarder unit tests 12/12; `sim` vs live bridge.
- Journal forensic analysis (connection history, session logs).
- Mutter 51.2 / portal-gnome source + binary verification.
- `scripts/diagnose-input.sh` snapshot verified against the live daemon.

**Could not be performed (VR-blocked — user constraint: no SteamVR launches,
VRAM occupied):** the entire live controller path — `vr-forward probe`
(axis/bit/sign confirmation), Test-10 checklist (pointer/click/double-click/
activation/scroll across Steam, Firefox, Files, terminal, editor + concurrent
physical input), and Tests A–F from the investigation request. These remain
the definitive end-to-end validation and are queued for a session the user
starts themselves.

Test A–F mapping: A (launch apps) & C (double-click icons/files) need the
live path or Shell-UI clicks — injection-level equivalents proven (phase 5);
B (activate windows) proven at injection level (phase 4); D (keyboard focus)
proven (phase 4 key routing); E (simultaneous physical input) proven by the
existing simultaneous-input suite (13/13); F (stability) partially — no
stuck keys in any run; soak pending.

## 9. Remaining limitations

- **Single shared cursor** (by design): VR + physical mouse contend; last
  motion wins. Mitigation: none needed while both sources are used
  deliberately; diagnostics (§7) will make contention observable.
- **Drag**: resolved — `button down/up` primitives + held-button trigger
  semantics (hold trigger + stick = drag). The window move itself is
  Mutter's native titlebar-drag response; pending live confirmation
  (Test-10 step 5). Text selection by hold-drag works through the same
  primitive.
- **ASCII-only `type`**: Mutter's EIS seat has no TEXT capability.
- **Drops during session pauses** (R8) — mitigated: click/key commands are
  buffered by the forwarder (600 ms TTL, FIFO) and every drop is counted
  (`dropped_not_ready`) + summarized in the journal on recovery. Drops
  older than the TTL are still lost (stale input is worse than none), but
  they are now visible.
- **Stuck keys on client death** (R6) — mitigated: the daemon tracks
  per-client held keys and injects the missing key-ups on disconnect
  (verified by matrix phase 6). Residual: a key-up dropped *while the
  client stays connected* is covered by the forwarder's buffer, not the
  daemon.
- **`abs` space ambiguity** (R1) for non-`rel` clients.
- Pointer acceleration of the virtual device may differ from the physical
  mouse (residual feel risk; tunable via forwarder `pointer_speed`).

## 10. Bottom line

The desktop-injection architecture is sound and proven; Mutter's window
activation needs no change. The failure was (1) the VR→desktop forwarder
never running in any session, and (2) a genuine double-click gap in the
forwarder, now fixed and test-verified. What remains is operational: run the
live test when a VR session is available, confirm axis/bit layout via
`vr-forward probe`, tune `Config`, and execute the Test-10 checklist.
Recommended hardening before/alongside that: R6 exit-cleanup, R8 retry, and
the §7 diagnostics.