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

## Failure-mode quick reference

| Symptom | Likely cause | Fix |
|---|---|---|
| Bridge: consent dialog never appears | portal backend not gnome / RemoteDesktop missing | re-run diagnostic; check hyprland-portals.conf; `systemctl --user restart xdg-desktop-portal` |
| Bridge: session fails after approval | EIS fd handshake issue | daemon log (`/tmp/opencode/gvrb/bridge.log`); Mutter version compatibility (51.x proven) |
| VR desktop view black/frozen | ScreenCast portal or PipeWire capture broken | diagnostic §portals; test with another capture app; check NVIDIA driver |
| VR audio missing | pipewire-pulse / wireplumber | `systemctl --user restart wireplumber pipewire-pulse` |
| uinput devices not created (WayVR) | uinput module / input group | `sudo modprobe uinput`; `sudo gpasswd -a $USER input` (re-login) |