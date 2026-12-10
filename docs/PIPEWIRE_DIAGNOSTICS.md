# PipeWire / Screen-Capture Diagnostics — GNOME VR Bridge

Run `scripts/diagnose-pipewire.sh` any time; this document records the
results on the reference system, what each check means, and remediation
steps for the failure modes we care about.

The VR desktop stack (WayVR / SteamVR desktop viewing) needs **screen
capture**; on GNOME Wayland that goes through the PipeWire stack via
`org.freedesktop.portal.ScreenCast`. The gnome-vr-bridge input path needs
`org.freedesktop.portal.RemoteDesktop` (EIS). Both are checked below.

## Reference system results (2026-12-09)

Environment: Arch (CachyOS kernel 7.3.8-1-cachyos), GNOME Shell / Mutter
51.2, NVIDIA RTX 5080 (driver 620.85.02), PipeWire 1.6.12,
xdg-desktop-portal 1.22.1 + xdg-desktop-portal-gnome 51.0-2.1.

```
=== summary: OK=11 WARN=3 FAIL=0 ===
```

| Check | Result | Note |
|---|---|---|
| pipewire / pipewire-pulse / wireplumber | active | |
| xdg-desktop-portal | active | |
| xdg-desktop-portal-gnome | not resident | **normal** — starts on demand per session |
| portal.ScreenCast | available | needed for VR desktop viewing |
| portal.RemoteDesktop | available | needed for gnome-vr-bridge (EIS) — **proven working**: all bridge sessions today went through it |
| uinput + input group | OK | kernel input path (WayVR emulation method) |
| audio defaults | HDMI sink present | |
| PipeWire graph | 6 nodes, 0 capture | capture nodes appear only during an active ScreenCast session |

### Warnings and their interpretation

1. **`xdg-desktop-portal-gnome` not running** — benign. The backend is
   spawned on demand by the portal when an app requests a GNOME-specific
   interface (that is exactly what happened for every bridge consent dialog
   today).

2. **No `~/.local/share/xdg-desktop-portal` token dir** — benign until it
   isn't: this dir holds persisted permissions/restore tokens. RemoteDesktop
   consents are per-session by design (one dialog per daemon login session);
   ScreenCast tokens persist here once granted.

3. **Journal: repeated `Failed to associate portal window with parent
   window`** — known cosmetic xdg-desktop-portal-gnome warning (the portal
   dialog cannot always bind to a parent surface under Wayland). Does not
   affect capture or EIS functionality.

### Leftover configuration worth knowing about

`~/.config/xdg-desktop-portal/hyprland-portals.conf` exists on this system
(`default = hyprland;gtk`, FileChooser→kde) — a remnant of a Hyprland/KDE
setup; `xdg-desktop-portal-hyprland` and `-kde` are also installed. Under
this GNOME session the **gnome backend demonstrably handles RemoteDesktop**
(all EIS sessions), because backend selection filters by desktop
compatibility. If portal behavior ever regresses (consent dialogs not
appearing, ScreenCast failing inside WayVR), inspect this config file first —
do not modify it blindly (it may belong to another desktop setup on the
machine).

## What VR desktop viewing needs (and how to test it)

1. `scripts/diagnose-pipewire.sh` → all services active, both portal
   interfaces available.
2. Start WayVR inside a SteamVR session — WayVR's desktop capture raises the
   portal ScreenCast consent dialog ("…will have access to your screen").
   Approve it. If no dialog appears:
   - `journalctl --user -u xdg-desktop-portal -f` while launching WayVR
   - check the hyprland-portals.conf note above
   - verify `pacman -Q xdg-desktop-portal-gnome`
3. While the VR session is live, re-run the diagnostic: the PipeWire graph
   should now show capture-related nodes.

## Incident analysis: green screen in VR desktop view (2026-12-09)

Symptom reported by the user: *"mouse moves on the screen but all I see is a
green screen"* — the SteamVR desktop view showed no desktop video.

### What the logs showed (session of 14:31–14:39)

```
14:28:31  user session transition (gnome-shell shut down; new shell 14:28:40)
14:28:35  xdg-desktop-portal-gnome FAILS to start during the transition:
          "Dependency failed for Portal service (GNOME implementation)"
14:31:28  SteamVR: CDesktopCapturePipeWire: Opening DRM render node /dev/dri/renderD128
14:31:29  CDesktopCapturePipeWire: Failed to request the sources:
          GDBus.Error:org.freedesktop.portal.Error.InvalidArgument: Unavailable cursor mode 2
14:38:59  (after Steam restart) ">>> Starting desktop stream" ->
          "WARNING: Desktop capture unavailable, try running Steam with -pipewire"
          (misleading: -pipewire was already active; same capture failure)
14:17-14:28  portal-gnome spam: "Failed to stop screen cast session: Session not started"
```

No frames ever reached the desktop view -> the in-headset desktop surface stayed
uninitialized -> **green screen**. The bridge (input path) was unaffected: the
pointer was still moving because input flows through the RemoteDesktop/EIS path,
which is independent of capture.

### Root cause

The portal frontend validates a ScreenCast `cursor_mode` request against the
backend's advertised `AvailableCursorModes` bitmask (spec v5: 1=Hidden,
2=Embedded, 4=Metadata) and rejects non-advertised modes with
`InvalidArgument: Unavailable cursor mode N` *before* the session can start.
Steam requests Embedded (2). At 14:31 the ScreenCast backend registered with
the frontend was in a degraded state — the gnome backend had failed to start
during the 14:28 session transition, and on this machine the leftover
`hyprland-portals.conf` (`default = hyprland;gtk`) governs backend selection.
Same failure class as the 17:32 stale-environment incident (see the table
above): **session transitions are the risk window for the whole portal stack.**

Related upstream reports of the same rejection mechanism (other compositors /
Steam versions): jay#1139, ValveSoftware/steam-for-linux#13814,
galister/WlxOverlay#25.

### Verification that the current stack accepts Steam's request

After `systemctl --user restart xdg-desktop-portal` (17:44), the frontend
advertises `AvailableCursorModes=7` (Hidden|Embedded|Metadata), interface v5,
and `tests/screencast-probe.py` reproduced Steam's exact request
(`types=MONITOR, cursor_mode=2`) — **accepted in 0.0 s**. Full end-to-end run
(2026-12-09 18:3x, consent granted): session **started in 1.4 s**, Mutter
created the video stream (PW node `gnome-shell`, class `Stream/Output/Video`),
and grabbed frames measured **3840×2160, mean RGB=(28,31,36)** — real desktop
content, not green/uninitialized buffers. So the 14:31 rejection was transient
degraded portal state, not a permanent GNOME/Steam incompatibility, and the
capture path (portal → Mutter → PipeWire → consumer) delivers valid video.

### Tool: tests/screencast-probe.py

End-to-end ScreenCast probe (CreateSession -> SelectSources -> Start ->
PipeWire inspection):

- `--modes 2` (default) reproduces Steam's exact request; `--modes 1,2,4`
  sweeps the cursor-mode bitmask (one consent dialog per mode).
- `--capture` inspects the live PipeWire graph while the session runs
  (stream node, size/format/framerate).
- `--grab` saves real frames (`pipewiresrc` + PNG) and reports mean RGB per
  frame — an all-green mean identifies uninitialized/garbage buffers.
- Exit code 0 = at least one mode started.

Notes: the first ScreenCast Start of a login prompts for consent (choose
monitor + Share); there is no persisted token for the probe (apps can persist
with `persist_mode`/`restore_token` — WayVR does, see
`~/.config/wayvr/conf.d/pw_tokens.yaml`). The portal API here (xdg-desktop-
portal 1.22.1, interface v5) returns the Request object path directly from
each method; the real result arrives via `Request::Response` on that path —
and *stale* Response signals from earlier requests can arrive at any time, so
clients must correlate by path (the probe does).

## Capture alternatives considered: can desktop-in-VR work without PipeWire? (researched 2026-12-09)

Question: is PipeWire avoidable for the SteamVR/WayVR desktop view? Short answer
on GNOME Wayland: **no — it is structural, not a tool limitation.**

| Route | PipeWire? | Works on this GNOME system? | Verdict |
|---|---|---|---|
| Steam desktop capture, PipeWire backend (`CDesktopCapturePipeWire`, needs `--pipewire`) | yes | ✅ (verified end-to-end) | the only working route |
| Steam desktop capture, X11 backend (`CDesktopCaptureX` — both class names confirmed in `steamui.so`) | no | ❌ needs an X11 session; `/usr/share/xsessions/` is empty (GNOME 51 removed X11 sessions). Under Wayland, XWayland exposes only X11 *client windows*, never the desktop | unavailable |
| WayVR `ScreenCopy`/`wlr-screencopy` (no portal popup) | no | ❌ Mutter does not implement `zwlr_screencopy_manager_v1` (wlroots-only: Hyprland/Sway/Niri/River) | unavailable on GNOME |
| WayVR `pw_fallback` / PipeWire-CPU | yes (software path) | ✅ if GPU path misbehaves | still PipeWire |
| WayVR X11 SHM | no | ❌ X11 session only | unavailable |
| Switch compositor to Hyprland (installed on this machine) | no (ScreenCopy works there) | ⚠️ breaks this project: `xdg-desktop-portal-hyprland` implements ScreenCast/Screenshot/InputCapture but **not RemoteDesktop** (verified in binary) → the bridge's liboeffis/EIS injection cannot run there | rejected |
| Mutter private `org.gnome.Shell.Screencast` API | yes (and allowlist-restricted to GNOME's own apps) | ❌ for third parties | n/a |

Why it is structural: Wayland's security model makes the compositor the only
source of screen frames; the XDG ScreenCast portal is the only sanctioned
interface for third parties, and it delivers via PipeWire. There is no
non-PipeWire frame path to a GNOME desktop.

Related known issue (WayVR release notes): SteamVR 2.14.x forcibly unlinked
WayVR's PipeWire capture nodes ("PipeWire screen capture will not work under
SteamVR 2.14.x"). Not applicable to the installed SteamVR 2.19.6, but the
first place to look if WayVR screens go black/frozen under SteamVR.

## Failure-mode quick reference

| Symptom | Likely cause | Fix |
|---|---|---|
| VR desktop view **green/blank**, mouse moves but no desktop video | SteamVR desktop capture never got frames. Direct cause seen 2026-12-09: `CDesktopCapturePipeWire: Failed to request the sources: ... InvalidArgument: Unavailable cursor mode 2` — the portal frontend rejected the request because the ScreenCast backend registered at that moment did not advertise Embedded cursor mode. Trigger: portal stack left **degraded by a session transition** (see incident analysis below). | `systemctl --user restart xdg-desktop-portal`, then verify with `tests/screencast-probe.py` and `scripts/check-vr-stack.sh`; retry the VR session |
| Bridge: `Failed to get RemoteDesktop.version` / dialog never appears / RemoteDesktop interface missing | Portal started during a session transition with a **stale desktop environment** (observed: `XDG_CURRENT_DESKTOP=Hyprland`, `DESKTOP_SESSION=plasma` on a GNOME session) → wrong backend selection | `systemctl --user restart xdg-desktop-portal` (2026-12-09: fixed it; RemoteDesktop/ScreenCast re-appeared, daemon reconnected). Verify: `scripts/check-vr-stack.sh` |
| Bridge: consent dialog never appears (portal healthy) | portal backend not gnome / RemoteDesktop missing | re-run diagnostic; check hyprland-portals.conf |
| Bridge: session fails after approval | EIS fd handshake issue | daemon log (`/tmp/opencode/gvrb/bridge.log`); Mutter version compatibility (51.x proven) |
| VR desktop view black/frozen | ScreenCast portal or PipeWire capture broken | diagnostic §portals; test with another capture app; check NVIDIA driver |
| VR audio missing | pipewire-pulse / wireplumber | `systemctl --user restart wireplumber pipewire-pulse` |
| uinput devices not created (WayVR) | uinput module / input group | `sudo modprobe uinput`; `sudo gpasswd -a $USER input` (re-login) |