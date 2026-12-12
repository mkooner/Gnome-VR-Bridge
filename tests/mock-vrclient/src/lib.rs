// SPDX-License-Identifier: GPL-3.0-only
//! Mock OpenVR runtime ("vrclient.so") — effect-level simulation of the
//! gnome-vr-bridge pipeline WITHOUT SteamVR or VR hardware.
//!
//! The openvr_sys static loader (linked into vr-forward) does:
//!   dlopen($VR_OVERRIDE/bin/linux64/vrclient.so) → VRClientCoreFactory
//!   → IVRClientCore::{Init, IsInterfaceVersionValid, GetGenericInterface}
//! This crate implements exactly that, plus IVRSystem/IVRInput function
//! tables serving the scripted session in `sim` to the REAL forwarder.
//!
//! ABI types come from openvr_sys =2.1.4 — the exact version vr-forward
//! is compiled against (signatures have no `this` pointer; the FnTable
//! struct IS the interface).
mod sim;

use openvr_sys as sys;
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static T0: OnceLock<Instant> = OnceLock::new();

/// Sim time (s) since the runtime was initialized.
pub fn t() -> f32 {
    T0.get().map(|i| i.elapsed().as_secs_f32()).unwrap_or(0.0)
}

// ---------------- IVRSystem slots ----------------

unsafe extern "C" fn sys_pose(
    _origin: sys::ETrackingUniverseOrigin,
    _pred: f32,
    arr: *mut sys::TrackedDevicePose_t,
    count: u32,
) {
    sim::fill_poses(arr, count)
}

unsafe extern "C" fn sys_index_for_role(role: sys::ETrackedControllerRole) -> sys::TrackedDeviceIndex_t {
    match role {
        1 => 1,                                  // LeftHand
        2 => sim::right_index(t()),              // RightHand: flips 2 → 3 at t=3 s
        _ => u32::MAX,                           // k_unTrackedDeviceIndexInvalid
    }
}

unsafe extern "C" fn sys_role_for_index(idx: sys::TrackedDeviceIndex_t) -> sys::ETrackedControllerRole {
    match idx {
        1 => 1,
        2 | 3 => 2,
        _ => 0,
    }
}

unsafe extern "C" fn sys_class(idx: sys::TrackedDeviceIndex_t) -> sys::ETrackedDeviceClass {
    match idx {
        0 => 1,          // HMD
        1..=3 => 2,      // controllers
        _ => 0,          // invalid
    }
}

unsafe extern "C" fn sys_connected(idx: sys::TrackedDeviceIndex_t) -> bool {
    idx <= 3
}

unsafe extern "C" fn sys_string_prop(
    _idx: sys::TrackedDeviceIndex_t,
    _prop: sys::ETrackedDeviceProperty,
    buf: *mut c_char,
    size: u32,
    err: *mut sys::ETrackedPropertyError,
) -> u32 {
    if !err.is_null() {
        *err = 0;
    }
    if buf.is_null() || size == 0 {
        return 0;
    }
    let s = b"PSVR2-SIM\0";
    let n = s.len().min(size as usize);
    std::ptr::copy_nonoverlapping(s.as_ptr() as *const c_char, buf, n);
    (s.len() - 1).min(size as usize - 1) as u32
}

/// Quit injection for the bug-A proof (2026-12-12): with
/// `MOCK_VR_QUIT_AFTER_SECS=N` set, PollNextEvent delivers ONE
/// VREvent_Quit (pid = this process, forced = true) after N sim seconds —
/// exactly what vrserver sends every client at shutdown. The real runtime's
/// grace-then-SIGKILL behaviour is the forwarder's problem to answer; the
/// mock just delivers the event.
static QUIT_SENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

unsafe extern "C" fn sys_poll_event(ev: *mut sys::VREvent_t, size: u32) -> bool {
    let after: Option<f32> = std::env::var("MOCK_VR_QUIT_AFTER_SECS")
        .ok()
        .and_then(|s| s.parse().ok());
    if let Some(after) = after {
        if t() >= after
            && !QUIT_SENT.swap(true, std::sync::atomic::Ordering::SeqCst)
            && size >= std::mem::size_of::<sys::VREvent_t>() as u32
        {
            let e = ev as *mut sys::VREvent_t;
            unsafe {
                (*e).eventType = sys::EVREventType_VREvent_Quit as u32;
                (*e).trackedDeviceIndex = u32::MAX; // k_UntrackedDeviceIndex
                (*e).eventAgeSeconds = 0.0;
                (*e).data.process.pid = std::process::id();
                (*e).data.process.oldPid = 0;
                (*e).data.process.bForced = true;
                (*e).data.process.bConnectionLost = false;
            }
            return true;
        }
    }
    false // no events: the study event path stays idle
}

/// OpenVR's sanctioned "I received Quit and am exiting" signal (extends the
/// runtime's kill timeout). The real table provides it; the mock must too,
/// or the forwarder's acknowledge_quit_exiting() would panic on the crate's
/// unwrap. MOCK_VR_ACK_MARKER: when set, write a marker file so the proof
/// script can SEE the acknowledge happened (not just that it didn't panic).
unsafe extern "C" fn sys_ack_quit() {
    if let Ok(marker) = std::env::var("MOCK_VR_ACK_MARKER") {
        let _ = std::fs::write(marker, b"acknowledged\n");
    }
}

unsafe extern "C" fn sys_controller_state(
    _idx: sys::TrackedDeviceIndex_t,
    _st: *mut sys::VRControllerState_t,
    _sz: u32,
) -> bool {
    false // the action API path is live; the legacy view is unused
}

fn system_table() -> &'static sys::VR_IVRSystem_FnTable {
    static T: OnceLock<sys::VR_IVRSystem_FnTable> = OnceLock::new();
    T.get_or_init(|| {
        let mut tb: sys::VR_IVRSystem_FnTable = unsafe { std::mem::zeroed() };
        tb.GetDeviceToAbsoluteTrackingPose = Some(sys_pose);
        tb.GetTrackedDeviceIndexForControllerRole = Some(sys_index_for_role);
        tb.GetControllerRoleForTrackedDeviceIndex = Some(sys_role_for_index);
        tb.GetTrackedDeviceClass = Some(sys_class);
        tb.IsTrackedDeviceConnected = Some(sys_connected);
        tb.GetStringTrackedDeviceProperty = Some(sys_string_prop);
        tb.PollNextEvent = Some(sys_poll_event);
        tb.AcknowledgeQuit_Exiting = Some(sys_ack_quit);
        tb.GetControllerState = Some(sys_controller_state);
        tb
    })
}

// ---------------- IVRInput slots ----------------

const SET_MAIN: sys::VRActionSetHandle_t = 1;
const A_POINTER: sys::VRActionHandle_t = 101;
const A_SCROLL: sys::VRActionHandle_t = 102;
const A_TRIGGER_R: sys::VRActionHandle_t = 103;
const A_TRIGGER_L: sys::VRActionHandle_t = 104;
const A_CLICK_R: sys::VRActionHandle_t = 105;
const A_CLICK_L: sys::VRActionHandle_t = 106;
const SRC_LEFT: sys::VRInputValueHandle_t = 201;
const SRC_RIGHT: sys::VRInputValueHandle_t = 202;

unsafe fn cstr<'a>(p: *const c_char) -> &'a str {
    if p.is_null() {
        return "";
    }
    CStr::from_ptr(p).to_str().unwrap_or("")
}

unsafe extern "C" fn in_set_manifest(_path: *mut c_char) -> sys::EVRInputError {
    0
}

unsafe extern "C" fn in_set_handle(name: *mut c_char, out: *mut sys::VRActionSetHandle_t) -> sys::EVRInputError {
    if out.is_null() {
        return 1;
    }
    *out = if cstr(name) == "/actions/main" { SET_MAIN } else { 0 };
    if *out == 0 {
        1
    } else {
        0
    }
}

unsafe extern "C" fn in_action_handle(name: *mut c_char, out: *mut sys::VRActionHandle_t) -> sys::EVRInputError {
    if out.is_null() {
        return 1;
    }
    *out = match cstr(name) {
        "/actions/main/in/pointer" => A_POINTER,
        "/actions/main/in/scroll" => A_SCROLL,
        "/actions/main/in/trigger_r" => A_TRIGGER_R,
        "/actions/main/in/trigger_l" => A_TRIGGER_L,
        "/actions/main/in/click_r" => A_CLICK_R,
        "/actions/main/in/click_l" => A_CLICK_L,
        _ => 0,
    };
    if *out == 0 {
        1
    } else {
        0
    }
}

unsafe extern "C" fn in_source_handle(path: *mut c_char, out: *mut sys::VRInputValueHandle_t) -> sys::EVRInputError {
    if out.is_null() {
        return 1;
    }
    *out = match cstr(path) {
        "/user/hand/left" => SRC_LEFT,
        "/user/hand/right" => SRC_RIGHT,
        _ => 0,
    };
    if *out == 0 {
        1
    } else {
        0
    }
}

unsafe extern "C" fn in_update(
    _sets: *mut sys::VRActiveActionSet_t,
    _sz: u32,
    _n: u32,
) -> sys::EVRInputError {
    0
}

unsafe extern "C" fn in_analog(
    action: sys::VRActionHandle_t,
    data: *mut sys::InputAnalogActionData_t,
    _size: u32,
    restrict: sys::VRInputValueHandle_t,
) -> sys::EVRInputError {
    if data.is_null() {
        return 1;
    }
    let t = t();
    let d = &mut *data;
    *d = sys::InputAnalogActionData_t {
        bActive: true,
        activeOrigin: restrict,
        x: 0.0,
        y: 0.0,
        z: 0.0,
        deltaX: 0.0,
        deltaY: 0.0,
        deltaZ: 0.0,
        fUpdateTime: t,
    };
    match action {
        // live micro-variation: the frozen-action detector must never fire
        A_POINTER => {
            d.x = 0.02 * (1.3 * t).sin();
            d.y = 0.02 * (1.1 * t).cos();
        }
        A_TRIGGER_R => d.x = sim::trigger_r(t),
        _ => {}
    }
    0
}

unsafe extern "C" fn in_digital(
    action: sys::VRActionHandle_t,
    data: *mut sys::InputDigitalActionData_t,
    _size: u32,
    restrict: sys::VRInputValueHandle_t,
) -> sys::EVRInputError {
    if data.is_null() {
        return 1;
    }
    let t = t();
    // click_r ← R1, click_l ← L1 (the bindings' grip sources) — never the
    // trigger; see sim::grip_r docs.
    let pressed = match action {
        A_CLICK_R => sim::grip_r(t) > 0.5,
        A_CLICK_L => sim::grip_l(t) > 0.5,
        _ => false,
    };
    *data = sys::InputDigitalActionData_t {
        bActive: true,
        activeOrigin: restrict,
        bState: pressed,
        bChanged: false,
        fUpdateTime: t,
    };
    0
}

fn input_table() -> &'static sys::VR_IVRInput_FnTable {
    static T: OnceLock<sys::VR_IVRInput_FnTable> = OnceLock::new();
    T.get_or_init(|| {
        let mut tb: sys::VR_IVRInput_FnTable = unsafe { std::mem::zeroed() };
        tb.SetActionManifestPath = Some(in_set_manifest);
        tb.GetActionSetHandle = Some(in_set_handle);
        tb.GetActionHandle = Some(in_action_handle);
        tb.GetInputSourceHandle = Some(in_source_handle);
        tb.UpdateActionState = Some(in_update);
        tb.GetAnalogActionData = Some(in_analog);
        tb.GetDigitalActionData = Some(in_digital);
        tb
    })
}

// ---------------- IVRClientCore (C++ vtable, declaration order) ----------------
//
// C++ virtual-call codegen does TWO dereferences: vptr = *(obj), then
// call *vptr — i.e. the "object" is a slot whose first word points at a
// vtable of function addresses (offset-to-top/typeinfo live at negative
// offsets from the first entry and are not touched by single-inheritance
// calls). Storing the fn pointers directly in the object (one level) made
// the call jump into the first bytes of core_init's code — the 18:36
// segfault. Layout: CLIENT_OBJ.vptr = &VT, VT[i] = &fn_i.


#[repr(C)]
struct VTable {
    init: unsafe extern "C" fn(*mut c_void, sys::EVRApplicationType, *const c_char) -> sys::EVRInitError,
    cleanup: unsafe extern "C" fn(*mut c_void),
    is_interface_version_valid: unsafe extern "C" fn(*mut c_void, *const c_char) -> sys::EVRInitError,
    get_generic_interface:
        unsafe extern "C" fn(*mut c_void, *const c_char, *mut sys::EVRInitError) -> *mut c_void,
    b_is_hmd_present: unsafe extern "C" fn(*mut c_void) -> bool,
    get_english_string: unsafe extern "C" fn(*mut c_void, sys::EVRInitError) -> *const c_char,
    get_error_id: unsafe extern "C" fn(*mut c_void, sys::EVRInitError) -> *const c_char,
}

static VT: VTable = VTable {
    init: core_init,
    cleanup: core_cleanup,
    is_interface_version_valid: core_is_valid,
    get_generic_interface: core_get_generic,
    b_is_hmd_present: core_hmd_present,
    get_english_string: core_english,
    get_error_id: core_error_id,
};

#[repr(C)]
struct ClientObj {
    vptr: *const VTable, // → VT (C++ reads *(obj) as the vptr, then calls *vptr[i])
}

// VT is immutable static data; single init per process is the OpenVR contract.
unsafe impl Sync for ClientObj {}

static CLIENT_OBJ: ClientObj = ClientObj { vptr: &VT };

/// Version string of a sys constant (strip the NUL).
fn ver(b: &[u8]) -> String {
    String::from_utf8_lossy(b).trim_end_matches('\0').to_string()
}

// C++ virtual calls pass `this` in rdi — every vtable function below must
// declare it as the first parameter (the 2026-12-10 segfault: without it,
// GetGenericInterface read the this-pointer as the name argument and
// returned NULL with the error untouched → the crate used a null FnTable).
unsafe extern "C" fn core_init(
    _this: *mut c_void,
    _app: sys::EVRApplicationType,
    _info: *const c_char,
) -> sys::EVRInitError {
    let _ = T0.set(Instant::now());
    // t0 epoch (f64 seconds) for the harness's time alignment
    let path = std::env::var("VR_SIM_T0_FILE")
        .unwrap_or_else(|_| "/tmp/opencode/mock-vr-runtime/t0.txt".into());
    let ep = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let _ = std::fs::write(path, ep.to_string());
    0
}

unsafe extern "C" fn core_cleanup(_this: *mut c_void) {}

unsafe extern "C" fn core_is_valid(_this: *mut c_void, name: *const c_char) -> sys::EVRInitError {
    let n = cstr(name);
    if n == ver(&sys::IVRSystem_Version[..]) || n == ver(&sys::IVRInput_Version[..]) {
        0
    } else {
        0xFFFF_FFFF
    }
}

unsafe extern "C" fn core_get_generic(
    _this: *mut c_void,
    name: *const c_char,
    err: *mut sys::EVRInitError,
) -> *mut c_void {
    let n = cstr(name);
    let table = if n == format!("FnTable:{}", ver(&sys::IVRSystem_Version[..])) {
        system_table() as *const sys::VR_IVRSystem_FnTable as *mut c_void
    } else if n == format!("FnTable:{}", ver(&sys::IVRInput_Version[..])) {
        input_table() as *const sys::VR_IVRInput_FnTable as *mut c_void
    } else {
        if !err.is_null() {
            *err = 0xFFFF_FFFF;
        }
        return std::ptr::null_mut();
    };
    if !err.is_null() {
        *err = 0;
    }
    table
}

unsafe extern "C" fn core_hmd_present(_this: *mut c_void) -> bool {
    true
}

unsafe extern "C" fn core_english(_this: *mut c_void, _e: sys::EVRInitError) -> *const c_char {
    b"mock runtime\0".as_ptr() as *const c_char
}

unsafe extern "C" fn core_error_id(_this: *mut c_void, _e: sys::EVRInitError) -> *const c_char {
    b"VRInitError_None\0".as_ptr() as *const c_char
}

#[no_mangle]
pub unsafe extern "C" fn VRClientCoreFactory(_name: *const c_char, rc: *mut c_int) -> *mut c_void {
    if !rc.is_null() {
        *rc = 0;
    }
    &CLIENT_OBJ as *const ClientObj as *mut c_void
}