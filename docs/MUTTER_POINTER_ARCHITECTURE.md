# Mutter 51.2 pointer architecture — evidence report

Investigation date: 2026-12-10. Source: mutter 51.2 (`git describe --tags` →
`51.2`, commit `4613adac5 "Bump version to 51.2"`), matching the installed
compositor (`mutter --version` → 51.2). All citations below are file:line in
that source tree. Path note: 51.2 reorganized — EIS lives in
`src/backends/meta-eis*.c`, the seat in `src/backends/native/meta-seat-impl.c`,
the cursor tracker in `src/backends/meta-cursor-tracker.c`, X11 glue in
`src/x11/` + `src/wayland/meta-xwayland.c`; Clutter is vendored under
`clutter/clutter/`.

## The question

The headset shows two cursors (SteamVR's laser overlay + the GNOME cursor
burned into the captured desktop) and VR clicks never reached desktop apps.
Is the VR pointer a SECOND compositor pointer state (different seat /
position / focus / sprite), or is it ONE shared state with a rendering-side
artifact?

## Answer (summary)

**ONE shared state — proven.** On the default seat, a physical mouse and an
EIS/libei virtual pointer share ONE pointer position
(`MetaSeatImplPrivate.pointer_state`), ONE pointer focus (single Clutter
pointer-sprite focus → single `MetaWaylandPointer::focus_surface`), ONE
cursor sprite (single `pointer_sprite` + single `MetaCursorTracker::current_cursor`),
and ONE button/modifier state (`seat_impl->button_state`). The only device
classes with separate state are tablets and touch — neither is reachable from
EIS POINTER/POINTER_ABSOLUTE capabilities. Therefore the two cursors in the
headset are NOT two compositor cursors: Mutter draws exactly one. The second
cursor is SteamVR's own overlay/laser rendering in the desktop view, drawn
independently of the GNOME cursor position (see
docs/ROOT_CAUSE_ANALYSIS.md).

## 1. EIS devices attach to the DEFAULT seat

`src/backends/meta-eis-client.c:382-405` — `create_device()` picks the
default seat:

```c
MetaBackend *backend = meta_eis_get_backend (client->eis);
ClutterSeat *seat = meta_backend_get_default_seat (backend);   // :392
...
virtual_device = clutter_seat_create_virtual_device (seat, type); // :401
```

`src/backends/meta-eis-client.c:1159-1176` — one libeis seat named
`"mutter default seat"` (:1165) with capabilities `EIS_DEVICE_CAP_POINTER`
and `EIS_DEVICE_CAP_POINTER_ABSOLUTE`.

Both capabilities map to the SAME Clutter device class
`CLUTTER_POINTER_DEVICE`:

- relative: `meta-eis-client.c:929-933` — `add_device (..., CLUTTER_POINTER_DEVICE, "virtual pointer", ...)`
- absolute: `meta-eis-client.c:877-883` — `add_viewport_devices (client, CLUTTER_POINTER_DEVICE, "virtual absolute pointer", ...)`

Motion/buttons are forwarded as virtual-input notifications:
`handle_motion_relative` (`:462-464` → `clutter_virtual_input_device_notify_relative_motion`),
`handle_motion_absolute` (`:503-505`), `handle_button` (`:645-647`).
Sync events also use the default seat (`src/backends/meta-eis.c:127,158`).

## 2. ONE shared pointer position

`src/backends/native/meta-seat-impl.c:117-122`:

```c
typedef struct _MetaSeatImplPrivate
{
  ...
  graphene_point_t pointer_state;   /* :122 — THE one shared pointer position */
```

All pointer motion/button events funnel into three functions used identically
by libinput (physical) and virtual devices (EIS):

- `meta_seat_impl_notify_relative_motion_in_impl` (`:888-952`) →
  `update_device_coords_in_impl (..., new_coords)` (`:932`)
- `meta_seat_impl_notify_absolute_motion_in_impl` (`:954-1005`) → same (`:976`)
- `meta_seat_impl_notify_button_in_impl` (`:1007-1131`) — coords from the
  shared state (`:1108-1110`), modifiers into the seat-wide mask (`:1094-1106`)

The single writer — `meta-seat-impl.c:871-886`:

```c
update_device_coords_in_impl (MetaSeatImpl *seat_impl,
                              ClutterInputDevice *input_device, graphene_point_t coords)
{
  if (clutter_input_device_get_device_type (input_device) == CLUTTER_TABLET_DEVICE)
    meta_seat_impl_update_stylus_state (seat_impl, input_device, coords);
  else
    priv->pointer_state = coords;      // :883 — single shared writer
```

Physical libinput events reach these same functions: `process_device_event`
cases `LIBINPUT_EVENT_POINTER_MOTION` (`:2452-2479` → `:2469`),
`..._MOTION_ABSOLUTE` (`:2481-2507` → `:2499`), `..._POINTER_BUTTON`
(`:2509-2541` → `:2538`).

EIS/virtual devices reach the exact same functions via
`MetaVirtualInputDeviceNative`:
`src/backends/native/meta-virtual-input-device-native.c:226-233` (relative),
`:278-283` (absolute), `:356-360` (button) — e.g.

```c
meta_seat_impl_notify_relative_motion_in_impl (seat,
        virtual_native->impl_state->device, event->time_us, ...);
```

and the virtual device is registered as a real device on the same seat impl
(`meta-virtual-input-device-native.c:1028-1031` →
`meta_seat_impl_add_virtual_input_device` (`meta-seat-impl.c:4313-4327`) →
`meta_seat_impl_take_device` (`:1992+`)).

Tablets are the ONLY exception (per-tool `stylus_states` `:121,:349-353,880-881`,
per-device `button_state` `:1094-1095`). Touchscreens use per-slot
`touch_states` (`:120`) — a different device class EIS pointers never get.

## 3. Every motion path updates that one position

- Warp is implemented AS absolute motion through the seat's virtual pointer:
  `meta-seat-impl.c:3435-3450` — `warp_pointer_in_impl` →
  `meta_seat_impl_get_virtual_source_pointer` →
  `meta_seat_impl_notify_absolute_motion_in_impl (...)` (`:3443-3450`);
  entry points: `meta_seat_impl_warp_pointer` (`:3452-3469`),
  `meta-seat-native.c:424-432`, `src/wayland/meta-wayland-pointer-warp.c:79`,
  `ensure_pointer_onscreen` (`meta-seat-impl.c:4109-4112`).
- Initial position: `init_pointer_position_in_impl` (`:3479-3495`,
  `priv->pointer_state = data->position` `:3486`).
- Reads: `meta_seat_impl_query_state` (`:3524-3584`) returns
  `priv->pointer_state` (`:356`).

## 4. ONE cursor sprite for all pointer devices

`src/backends/meta-cursor-tracker.c:56-66` — one tracker per backend, one
`current_cursor` (`:60`). Created once: `src/backends/meta-backend.c:1338`.

Sprite selection — `src/backends/native/meta-clutter-backend-native.c:240-250`:

```c
if (device_type == CLUTTER_POINTER_DEVICE ||
    device_type == CLUTTER_TOUCHPAD_DEVICE)
  {
    if (!clutter_backend_native->pointer_sprite)
      clutter_backend_native->pointer_sprite = create_sprite (...);
    return clutter_backend_native->pointer_sprite;   /* ONE sprite, all pointer devices */
```

Tablets get per-device sprites (`:231-238`); touch gets per-sequence sprites
(`:220-226`). The cursor image is pushed to the single tracker for the
pointer-role sprite only (`src/backends/meta-sprite.c:107-122`).

Renderer position always comes from the seat's shared state —
`src/backends/meta-cursor-renderer.c:576-591`:

```c
clutter_seat_query_state (seat, priv->sprite, &pos, NULL);  /* → priv->pointer_state */
```

There is NO per-device cursor sprite for pointer devices.

## 5. Pointer focus: one pick path, device-agnostic

`clutter/clutter/clutter-main.c:157-181` — every pointer event updates the
sprite from the event; `clutter/clutter/clutter-stage.c:3384-3397` —
`clutter_stage_get_event_actor` returns the SPRITE's focus actor;
`clutter-stage.c:3029-3039` — `clutter_stage_pick_and_update_sprite` picks
the actor AT THE EVENT COORDINATES and sets it as focus. Since all pointer
devices share one sprite and their events always carry the shared
`pointer_state` coordinates, the pick target is identical regardless of which
device moved the pointer.

The Clutter focus syncs the single Wayland pointer focus:
`src/wayland/meta-wayland-seat.c:276-278` (pointer-role sprite →
`meta_wayland_pointer_focus_surface`) → `src/wayland/meta-wayland-pointer.c:1173-1192`
(one `pointer->focus_surface`).

## 6. Window activation on click: device-agnostic

`src/core/events.c:352-358` — a global Clutter event filter for ALL events.
`src/core/window.c:7843-7868` — `meta_window_handle_ungrabbed_event`:

```c
if (event_type != CLUTTER_BUTTON_PRESS && event_type != CLUTTER_TOUCH_BEGIN)
  return CLUTTER_EVENT_PROPAGATE;
...
  meta_window_focus (window, time_ms);      /* :7867 */
```

An EIS button press produces a normal `CLUTTER_BUTTON_PRESS` with the shared
coordinates — exactly the physical-mouse path. (`meta_window_focus`,
`window.c:5132+`, sets the display's focus window.)

## 7. XWayland consumes the same pointer stream

XWayland is an ordinary Wayland client of the same compositor
(`src/wayland/meta-xwayland.c:823-831` — socketpair setup). X11 clients
receive the seat's same `wl_pointer` events
(`src/wayland/meta-wayland-pointer.c:441-446` motion, `:481-486` button),
and XWayland's cursor uses the same pointer sprite's cursor renderer
(`meta-wayland-pointer.c:1338-1366`). Mutter only pushes FOCUS into X
(`src/x11/meta-x11-display.c:1962-1972`, `XSetInputFocus`). There is no
separate X pointer state in mutter.

## 8. virtual_source_pointer

Every seat gets one unconditionally —
`src/backends/native/meta-seat-impl.c:3250-3252` (in `input_thread()`),
named "Virtual pointer device for seat"
(`src/backends/native/meta-input-device-native.c:481-482`). It is a
`CLUTTER_POINTER_DEVICE`, so its synthesized motions (warp, on-screen
correction) write the SAME `priv->pointer_state` (`:883`) and are marked
`CLUTTER_EVENT_FLAG_SYNTHETIC` (`:988-990`).

## 9. RemoteDesktop session lifecycle

A RemoteDesktop session REUSES the default seat — it never creates its own:
`src/backends/meta-remote-desktop-session.c:173-203` —
`ensure_virtual_device` → `clutter_backend_get_default_seat (clutter_backend)`
(`:180`) → `clutter_seat_create_virtual_device (seat, device_type)` (`:203`);
EIS backend from the same backend (`:1634`), enabled on D-Bus connect
(`:1310`), ScreenCast streams exposed as EIS viewports (`:217`, `:290`).
EIS absolute-pointer coordinates are viewport-transformed before entering the
shared seat state (`meta-eis-client.c:496-505`).

## Key-question verdict

**No mechanism exists in mutter 51.2 by which an EIS/libei pointer device can
own a separate cursor sprite, position, or focus.** Position: all writers
target `priv->pointer_state` (even multiple RemoteDesktop absolute devices,
one per viewport — `meta-eis-client.c:837-850`). Sprite/focus: one
`pointer_sprite` → one ClutterFocus → one `MetaWaylandPointer::focus_surface`
→ one `MetaCursorTracker::current_cursor`. Buttons: one seat-wide
`button_state` (`meta-seat-impl.h:70`). The only per-device exceptions are
tablets and touch, unreachable from EIS POINTER/POINTER_ABSOLUTE.

Caveat worth stating for the user experience: because the state is shared,
physical mouse and VR pointer input visibly FIGHT over the same cursor —
last motion wins. That is by design and is exactly the "one shared logical
pointer" behavior the project requires; it is NOT two cursors.
