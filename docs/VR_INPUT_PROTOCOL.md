# GNOME VR Bridge — VR Input Interface Protocol (v1)

The bridge daemon exposes a **unix socket** for VR applications (the
project's `forwarder/vr-forward` SteamVR client, other OpenVR apps, test
tools) to inject input into the GNOME desktop.

## Connection

- Socket path: `$XDG_RUNTIME_DIR/gnome-vr-bridge/input.sock`
  (default; override with `--socket PATH` when starting the daemon)
- Permissions: socket `0600`, directory `0700` — **only the same user** may
  connect. This is a security boundary: anyone who can connect can control
  the desktop. Never widen these permissions.
- Transport: `AF_UNIX`, `SOCK_STREAM`. Multiple concurrent clients allowed
  (max 16). Commands from different clients are applied to the same shared
  virtual mouse/keyboard (one EIS session per daemon).

## Protocol

Line-based (ASCII/UTF-8, `\n` terminated). Send one command per line; the
daemon replies with one line:

- `OK` — command applied
- `ERR <reason>` — command failed or session not ready
- payload lines for `status` / `ping`

Commands are processed in arrival order. The daemon is single-threaded:
avoid flooding (see limitations).

### Pointer

| Command | Example | Notes |
|---|---|---|
| `abs <x> <y>` | `abs 1536 864` | Absolute move via the shared absolute-pointer device. Coordinates are in the EIS device space (see *Coordinate spaces* below). |
| `rel <dx> <dy>` | `rel 10 -5` | Relative move via the virtual pointer device. |
| `click [btn]` | `click` / `click right` / `click 0x111` | Atomic press+release. `btn`: `left` (default), `right`, `middle`, `side`, `extra`, or numeric (`0x…` hex / decimal). |
| `button down\|up [btn]` | `button down left` / `button up right` | Hold/release a pointer button **without** an immediate release — the drag primitive (`button down` → motions → `button up`). Same `btn` spec as `click`. A client that disconnects while a button is held gets it auto-released (R6 cleanup). |
| `scroll <steps>` | `scroll 3` | Wheel steps; positive = down. Converted to libei discrete values (±120/step). |

### Keyboard

| Command | Example | Notes |
|---|---|---|
| `key <code> down\|up` | `key 42 down` | Raw evdev keycode (decimal or `0x` hex), or a key name (see below). |
| `mod <name> down\|up` | `mod shift down` | Modifier hold: `shift`, `ctrl`/`control`, `alt`, `super`/`meta`/`cmd`. |
| `type <text>` | `type hello world` | Types UTF-8 text; remainder of the line is the payload (spaces preserved). ASCII subset via keycode mapping with synthesized Shift; unmapped characters are skipped (reported in debug log). |
| `hold <code\|name> <ms>` | `hold 42 500` | Hold a key for ms (capped at 2000 ms; blocks the daemon loop — keep holds short). |
| `combo <mods...> <key>` | `combo ctrl alt t` | Press modifiers in order, press key, release key, release modifiers in reverse. |

Key names: `a`–`z`, `0`–`9`, `enter`/`return`, `space`, `tab`, `esc`,
`backspace`, `delete`, `home`, `end`, `pageup`, `pagedown`, arrows
(`up`/`down`/`left`/`right`), `insert`, `f1`–`f12`.

### Session

| Command | Example | Notes |
|---|---|---|
| `idle` | `idle` | The VR client declares its input idle (e.g. the forwarder's pointing gate: controllers put down / ray off the virtual screen). The daemon releases the emulation transaction on every virtual device (held keys/buttons are released first, per the libei contract) so the physical mouse/keyboard are **uncontested** — an idle emulating device holding its last absolute position over the shared pointer is what stranded the cursor at the left edge (bug 6, 2026-12-11). **Idempotent**; the next input command from any client automatically re-starts emulation (`EMU_RESUMED`). `vr-forward` sends this on the transition into idle and re-sends it every 5 s while idle holds. A client **disconnect** (crash, SIGKILL, SteamVR exit) releases emulation the same way. |

### Introspection

| Command | Reply |
|---|---|
| `status` | One-line JSON: state, devices, stats, last error (see below). |
| `ping` | `pong` |

`status` JSON fields:

```json
{
  "state": "ready",            // disconnected|connecting|eis-connecting|ready|failed
  "awaiting_approval": false,  // true while the portal consent dialog is pending
  "seat": "mutter default seat",
  "uptime_s": 123,
  "last_error": "",
  "vr_idle": false,             // true while VR is idle and devices are released
  "devices": {
    "pointer":     {"name": "virtual pointer", "ready": true, "emulating": true},
    "pointer_abs": {"name": "shared virtual absolute pointer", "ready": true, "emulating": true},
    "keyboard":    {"name": "virtual keyboard", "ready": true, "emulating": true}
  },
  "stats": {
    "commands_total": 0, "motions": 0, "clicks": 0, "buttons": 0,
    "scrolls": 0, "keys": 0, "typed_chars": 0, "reconnects": 0,
    "sessions_started": 1, "errors": 0, "dropped_not_ready": 0
  },
  "last_abs": {"x": 1536.0, "y": 864.0, "age_ms": 4210},
  "epoch": 1796847425
}
```

Notes:
- `dropped_not_ready`: commands rejected while the session was not Ready
  (transient pauses/reconnects). The journal summarizes drops on every
  recovery to Ready. Clients should treat `ERR session not ready` as
  retryable for state-critical commands (click/key) — `vr-forward` buffers
  them for 600 ms.
- `last_abs`: the most recent successfully injected absolute position and
  its age. Relative motions and physical-mouse movement are NOT visible
  here — this is a lower bound, not the live cursor position.
- When a client disconnects, the daemon injects key-up for every key that
  client left held (no stuck keys after crashes/Ctrl-C) AND releases device
  emulation (`idle` semantics) so the physical mouse never fights a held
  idle virtual device. The journal logs `client disconnect: N key(s)...`
  and `EMU_RELEASED device ... (VR idle)`.
- `emulating` (per device) / `vr_idle`: the emulation-transaction state.
  `vr_idle: true` means the devices are released (physical input
  uncontested) and emulation restarts automatically on the next input
  command. Journal markers: `EMU_RELEASED` / `EMU_RESUMED`.

## D-Bus service (status & control)

The daemon also owns a session-bus service for the GNOME extension and other
integrations (status display, toggles, reconnect). Input injection stays on
the unix socket above — D-Bus is introspection/control only.

- Bus name: `io.github.gnomevrbridge`
- Object path: `/io/github/gnomevrbridge`
- Interface: `io.github.gnomevrbridge.Service1`

| Member | Type | Description |
|---|---|---|
| `State` | property `s` | `disconnected`\|`connecting`\|`eis-connecting`\|`ready`\|`failed` |
| `AwaitingApproval` | property `b` | True while the portal consent dialog is expected pending |
| `StatusJson` | property `s` | Same JSON schema as the socket `status` command |
| `DebugLogging` | property `b` (writable) | Verbose stderr logging toggle |
| `GetStatus()` | method → `s` | Same JSON as `StatusJson` |
| `Reconnect()` | method | Tear down and re-establish the EIS session (new consent dialog) |
| `Quit()` | method | Graceful shutdown (same trust domain as the socket) |

No `PropertiesChanged` signals in v1 — poll `State`/`AwaitingApproval`
(the extension polls every few seconds). Verify with `tests/dbus-test.py`
(`--reconnect` / `--quit` for the destructive checks).

## Session lifecycle & consent

- On daemon start (and after every failure/reconnect), the XDG RemoteDesktop
  portal raises a **consent dialog** ("Allow remote interaction"). Input is
  injected only after the user clicks *Share*. The dialog waits indefinitely;
  `status.state == "connecting"` with `awaiting_approval == true` means the
  dialog is pending.
- One portal session per daemon lifetime. Killing the daemon ends the session.
- On portal/EIS failure the daemon tears down and retries with exponential
  backoff (2 s → 30 s cap).
- **Consent behavior (observed on GNOME 51.2, 2026-12-09):**
  - First daemon start of a login session: consent dialog, approval needed
    (observed repeatedly; user clicks Share).
  - `Reconnect` within a running daemon: **no dialog**; session re-established
    in seconds (`sessions_started` increments, state cycles
    ready→connecting→ready).
  - Daemon restart from the **same executable path**: **no dialog** (ready
    within ~5 s, user not involved).
  - Start from a **different executable path** after an approval: portal
    window activity was logged and the session became ready within seconds —
    whether a re-approval was needed is ambiguous (a waiting user clicking
    fast and cached consent look identical from logs). Practical rule:
    expect **at most one prompt per login**; don't build automation that
    depends on a prompt NOT appearing.

## Coordinate spaces

**RESOLVED (2026-12-10, two-point experiment): `abs` coordinates are
logical (stage) pixels, 1:1 with `global.get_pointer()`.** Evidence:
`abs 960 540` → pointer reported at (960.0, 540.0); `abs 2752.8 650.6` →
(2752.0, 650.0) — on a 3840×2160 @ 1.25 display (logical 3072×1728). The
earlier hypothesis that they might be physical pixels was wrong; the
app-matrix tests passed because they sent logical coordinates.

Practical rules for clients:

1. `abs` in logical pixels (Mutter clamps to the stage bounds).
2. `rel` motions are space-independent.
3. The daemon's status JSON reports the physical mode + scale
   (`screen.phys_w/phys_h/scale`, from Mutter `DisplayConfig`); convert
   logical → physical by multiplying, and back by dividing.

## Limitations (v1)

- **Single-threaded**: `hold`/`type` block the loop briefly; avoid flooding.
- **No TEXT capability** on Mutter 51.2's EIS seat: `type` uses keycode
  mapping (ASCII subset). Non-ASCII text needs a keysym map extension.
- **Sub-20 ms dual-device click bursts** can be swallowed at the window
  gesture level (see docs/TESTING.md §1.2). VR clients should not emit
  simultaneous clicks from multiple sources within 20 ms.
- **One cursor**: physical and virtual pointers share the single Mutter
  cursor; last motion wins (by design — see RESEARCH.md §2.3).

## Reference client

`tests/bridge-send.py` — send a command or run interactive:

```bash
tests/bridge-send.py abs 1536 864
tests/bridge-send.py type "hello vr"
tests/bridge-send.py --interactive
```
