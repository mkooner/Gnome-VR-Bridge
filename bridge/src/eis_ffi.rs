// SPDX-License-Identifier: GPL-3.0-only
// FFI bindings to system libei + liboeffis (C API, verified against libei 1.6.0
// headers on Arch). Hand-written to avoid dependence on third-party wrapper
// crate maturity; the C API surface we use is stable and documented.
#![allow(dead_code, non_camel_case_types)]

use libc::{c_char, c_int, c_uint, c_void};

/// C `bool` (_Bool) — one byte on all supported platforms.
pub type CBool = u8;

pub type Eis = c_void;       // struct ei
pub type EisEvent = c_void;  // struct ei_event
pub type EisSeat = c_void;   // struct ei_seat
pub type EisDevice = c_void; // struct ei_device
pub type Oeffis = c_void;    // struct oeffis

// ---- device capabilities (libei.h enum ei_device_capability) ----
pub const EI_DEVICE_CAP_POINTER: c_uint = 1 << 0;
pub const EI_DEVICE_CAP_POINTER_ABSOLUTE: c_uint = 1 << 1;
pub const EI_DEVICE_CAP_KEYBOARD: c_uint = 1 << 2;
pub const EI_DEVICE_CAP_TOUCH: c_uint = 1 << 3;
pub const EI_DEVICE_CAP_SCROLL: c_uint = 1 << 4;
pub const EI_DEVICE_CAP_BUTTON: c_uint = 1 << 5;
pub const EI_DEVICE_CAP_TEXT: c_uint = 1 << 6;

// ---- event types (libei.h enum ei_event_type) ----
pub const EI_EVENT_CONNECT: c_int = 1;
pub const EI_EVENT_DISCONNECT: c_int = 2;
pub const EI_EVENT_SEAT_ADDED: c_int = 3;
pub const EI_EVENT_SEAT_REMOVED: c_int = 4;
pub const EI_EVENT_DEVICE_ADDED: c_int = 5;
pub const EI_EVENT_DEVICE_REMOVED: c_int = 6;
pub const EI_EVENT_DEVICE_PAUSED: c_int = 7;
pub const EI_EVENT_DEVICE_RESUMED: c_int = 8;

// ---- oeffis events (liboeffis.h enum oeffis_event_type) ----
pub const OEFFIS_EVENT_NONE: c_uint = 0;
pub const OEFFIS_EVENT_CONNECTED_TO_EIS: c_uint = 1;
pub const OEFFIS_EVENT_CLOSED: c_uint = 2;
pub const OEFFIS_EVENT_DISCONNECTED: c_uint = 3;

// ---- oeffis device mask (liboeffis.h enum oeffis_device) ----
pub const OEFFIS_DEVICE_KEYBOARD: c_uint = 1 << 0;
pub const OEFFIS_DEVICE_POINTER: c_uint = 1 << 1;
pub const OEFFIS_DEVICE_TOUCHSCREEN: c_uint = 1 << 2;

#[link(name = "ei")]
extern "C" {
    pub fn ei_new_sender(user_data: *mut c_void) -> *mut Eis;
    pub fn ei_unref(ei: *mut Eis) -> *mut Eis;
    pub fn ei_setup_backend_fd(ei: *mut Eis, fd: c_int) -> c_int;
    pub fn ei_get_fd(ei: *mut Eis) -> c_int;
    pub fn ei_dispatch(ei: *mut Eis);
    pub fn ei_get_event(ei: *mut Eis) -> *mut EisEvent;
    pub fn ei_event_unref(ev: *mut EisEvent);
    pub fn ei_event_get_type(ev: *mut EisEvent) -> c_int;
    pub fn ei_event_get_seat(ev: *mut EisEvent) -> *mut EisSeat;
    pub fn ei_event_get_device(ev: *mut EisEvent) -> *mut EisDevice;
    pub fn ei_seat_get_name(seat: *mut EisSeat) -> *const c_char;
    pub fn ei_seat_has_capability(seat: *mut EisSeat, cap: c_uint) -> CBool;
    /// Variadic, NULL-terminated list of c_uint capabilities.
    pub fn ei_seat_bind_capabilities(seat: *mut EisSeat, ...);
    pub fn ei_device_has_capability(dev: *mut EisDevice, cap: c_uint) -> CBool;
    pub fn ei_device_get_name(dev: *mut EisDevice) -> *const c_char;
    pub fn ei_device_start_emulating(dev: *mut EisDevice, sequence: c_uint);
    pub fn ei_device_stop_emulating(dev: *mut EisDevice);
    pub fn ei_device_frame(dev: *mut EisDevice, time: u64);
    pub fn ei_device_pointer_motion(dev: *mut EisDevice, x: f64, y: f64);
    pub fn ei_device_pointer_motion_absolute(dev: *mut EisDevice, x: f64, y: f64);
    pub fn ei_device_button_button(dev: *mut EisDevice, button: c_uint, is_press: CBool);
    pub fn ei_device_scroll_discrete(dev: *mut EisDevice, x: c_int, y: c_int);
    pub fn ei_device_scroll_delta(dev: *mut EisDevice, x: f64, y: f64);
    pub fn ei_device_keyboard_key(dev: *mut EisDevice, keycode: c_uint, is_press: CBool);
    pub fn ei_now(ei: *mut Eis) -> u64;
    pub fn ei_disconnect(ei: *mut Eis);
}

#[link(name = "oeffis")]
extern "C" {
    pub fn oeffis_new(user_data: *mut c_void) -> *mut Oeffis;
    pub fn oeffis_unref(o: *mut Oeffis) -> *mut Oeffis;
    /// Initiates the portal flow (CreateSession/SelectDevices/Start/ConnectToEIS).
    /// Raises the consent dialog; completes via OEFFIS_EVENT_CONNECTED_TO_EIS.
    pub fn oeffis_create_session(o: *mut Oeffis, devices: c_uint);
    pub fn oeffis_get_fd(o: *mut Oeffis) -> c_int;
    pub fn oeffis_dispatch(o: *mut Oeffis);
    pub fn oeffis_get_event(o: *mut Oeffis) -> c_uint;
    /// Valid only after OEFFIS_EVENT_CONNECTED_TO_EIS. Borrowed — do not close.
    pub fn oeffis_get_eis_fd(o: *mut Oeffis) -> c_int;
    pub fn oeffis_get_error_message(o: *mut Oeffis) -> *const c_char;
}

/// Helper: read a C string pointer into an owned String (null-safe).
pub unsafe fn c_str_to_string(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *p.add(len) != 0 {
        len += 1;
    }
    let bytes = std::slice::from_raw_parts(p as *const u8, len);
    String::from_utf8_lossy(bytes).into_owned()
}

pub fn cap_bool(b: CBool) -> bool {
    b != 0
}

pub fn as_c_bool(v: bool) -> CBool {
    if v { 1 } else { 0 }
}
