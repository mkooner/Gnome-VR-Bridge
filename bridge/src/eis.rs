// SPDX-License-Identifier: GPL-3.0-only
// EIS session state machine: portal connection (liboeffis) + libei sender,
// virtual device tracking, input injection, reconnect support.
//
// Lifecycle:
//   start()          → Connecting (portal dialog may appear)
//   CONNECTED_TO_EIS → EisConnecting (ei sender on the EIS fd)
//   SEAT_ADDED       → bind capabilities
//   DEVICE_RESUMED   → start emulating; Ready when pointer+keyboard exist
//   any disconnect   → teardown(); supervisor schedules retry with backoff

use std::ffi::CStr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::eis_ffi::*;
use crate::keycode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Disconnected,
    Connecting,      // portal session requested; consent dialog may be pending
    EisConnecting,   // EIS fd acquired; ei context set up
    Ready,           // seat bound; at least pointer or keyboard emulating
    Failed,          // error; retry scheduled
}

impl SessionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionState::Disconnected => "disconnected",
            SessionState::Connecting => "connecting",
            SessionState::EisConnecting => "eis-connecting",
            SessionState::Ready => "ready",
            SessionState::Failed => "failed",
        }
    }
}

#[derive(Debug, Default, serde::Serialize)]
pub struct Stats {
    pub commands_total: u64,
    pub motions: u64,
    pub clicks: u64,
    pub buttons: u64,
    pub scrolls: u64,
    pub keys: u64,
    pub typed_chars: u64,
    pub reconnects: u64,
    pub sessions_started: u64,
    pub errors: u64,
    /// Commands rejected because the session was not Ready (transient
    /// pauses/reconnects). Observability for input loss — the counter is
    /// summarized to the journal on every recovery to Ready.
    pub dropped_not_ready: u64,
}

pub struct EisSession {
    pub state: SessionState,
    pub debug: bool,
    pub stats: Stats,
    pub last_error: String,
    pub seat_name: String,

    oeffis: *mut Oeffis,
    ei: *mut Eis,
    eis_fd: libc::c_int,
    ei_fd: libc::c_int,
    seat: *mut EisSeat,

    pointer: Option<Device>,
    pointer_abs: Option<Device>,
    keyboard: Option<Device>,

    /// Which pointer device received the LAST motion (true = absolute, the
    /// laser's device; false = relative, the stick's). Buttons/scroll must go
    /// to the SAME device that drives the visible cursor, or a VR click lands
    /// on a different pointer than the one the laser moved (the "VR cursor can
    ///'t click" regression: laser → abs device, clicks → rel device).
    last_motion_abs: bool,

    emulate_seq: u32,
    session_started: Option<Instant>,
    connecting_since: Option<Instant>,
    /// VR client declared idle (`idle` command / forwarder disconnect):
    /// emulation stays released — DEVICE_RESUMED does NOT auto-start, and
    /// the first input command re-starts it (ensure_emulating clears the
    /// flag). Persists across EIS reconnects on purpose: the VR client is
    /// still idle after a reconnect, and freshly resumed devices must not
    /// re-grab the pointer from the physical mouse.
    vr_idle: bool,
    /// Last successfully injected absolute pointer position (x, y, when).
    /// Diagnostics: tells a client "where the cursor was last set by us" —
    /// relative motion and physical-mouse movement are invisible here, so
    /// this is a lower bound, not the live cursor position.
    last_abs: Option<(f64, f64, Instant)>,
}

#[derive(Clone)]
struct Device {
    ptr: *mut EisDevice,
    ready: bool,
    /// True while WE have an emulation transaction open on this device
    /// (start_emulating called, no stop_emulating/pause since). libei
    /// protocol: start_emulating without an intervening stop_emulating is
    /// a violation, and events through a non-emulating device are dropped —
    /// so every inject goes through `ensure_emulating` first.
    emulating: bool,
    name: String,
    /// Bitmask of `EI_DEVICE_CAP_*` capabilities Mutter granted this device
    /// (queried at add time). Mutter decides per-device which capabilities
    /// exist, and libei DROPS events sent through a device that lacks the
    /// capability ("treated as client bug" — libei.h seat-capability docs).
    /// Buttons/scroll must therefore only go to devices that actually carry
    /// the cap — the 2026-12-11 "VR cursor can't click" diagnosis: the
    /// relative pointer often lacks BUTTON while the absolute one has it.
    caps: u32,
}

/// libei emulation-transaction decision (pure, unit-testable). The three
/// call sites have DIFFERENT rules — pinning them here keeps the protocol
/// contract in one place (the kwin-mcp lesson: start_emulating on a device
/// that isn't resumed makes libei silently drop every later event).
#[derive(Debug, PartialEq, Eq)]
pub enum EmuOp {
    /// Leave the device alone.
    None,
    /// Call ei_device_start_emulating (bump the sequence first).
    Start,
    /// Call ei_device_stop_emulating.
    Stop,
}

/// DEVICE_RESUMED arrived: (re)start emulation UNLESS VR is idle — during
/// idle the devices must stay released so the physical mouse/keyboard are
/// uncontested (bug 6). A device that is somehow already emulating must
/// never get a second start (protocol violation).
pub fn resume_op(vr_idle: bool, emulating: bool) -> EmuOp {
    if !vr_idle && !emulating {
        EmuOp::Start
    } else {
        EmuOp::None
    }
}

/// `idle` command: stop a device only when it is ready AND emulating. A
/// paused (not ready) device needs no stop — libei: pausing already ended
/// the emulation transaction and reset logical state to neutral; sending
/// stop_emulating for it would be out-of-contract.
pub fn idle_op(ready: bool, emulating: bool) -> EmuOp {
    if ready && emulating {
        EmuOp::Stop
    } else {
        EmuOp::None
    }
}

/// Before injecting through a device: (re)start only when the device is
/// ready and currently released. start_emulating after our own
/// stop_emulating is legal WITHOUT waiting for a new RESUMED (the device
/// stays resumed — only the compositor pauses, and `ready` gates that
/// case); this is deskflow's proven enter/leave idle-release pattern.
pub fn inject_op(ready: bool, emulating: bool) -> EmuOp {
    if ready && !emulating {
        EmuOp::Start
    } else {
        EmuOp::None
    }
}

/// Query every capability Mutter grants a device (one FFI call per cap; the
/// seat only ever has the capabilities we bound at seat-connect).
unsafe fn query_caps(d: *mut EisDevice) -> u32 {
    let mut caps = 0u32;
    for cap in [
        EI_DEVICE_CAP_POINTER,
        EI_DEVICE_CAP_POINTER_ABSOLUTE,
        EI_DEVICE_CAP_KEYBOARD,
        EI_DEVICE_CAP_TOUCH,
        EI_DEVICE_CAP_SCROLL,
        EI_DEVICE_CAP_BUTTON,
        EI_DEVICE_CAP_TEXT,
    ] {
        if cap_bool(ei_device_has_capability(d, cap)) {
            caps |= cap;
        }
    }
    caps
}

/// Readable capability list for logs, e.g. `ptr+abs+btn+scroll`.
fn fmt_caps(caps: u32) -> String {
    const TAGS: [(u32, &str); 7] = [
        (EI_DEVICE_CAP_POINTER, "ptr"),
        (EI_DEVICE_CAP_POINTER_ABSOLUTE, "abs"),
        (EI_DEVICE_CAP_KEYBOARD, "kb"),
        (EI_DEVICE_CAP_TOUCH, "touch"),
        (EI_DEVICE_CAP_SCROLL, "scroll"),
        (EI_DEVICE_CAP_BUTTON, "btn"),
        (EI_DEVICE_CAP_TEXT, "text"),
    ];
    let parts: Vec<&str> = TAGS.iter()
        .filter(|(bit, _)| caps & bit != 0)
        .map(|(_, tag)| *tag)
        .collect();
    if parts.is_empty() {
        String::from("none")
    } else {
        parts.join("+")
    }
}

/// Pure routing decision (unit-testable): pick a ready pointer device that
/// actually carries `cap`. Prefers the device that received the last motion
/// (so button/scroll state follows the visible cursor's driver), then falls
/// back to the other pointer — Mutter often grants BUTTON only on the
/// absolute pointer while the relative one drives stick motion, and libei
/// drops events sent through a device lacking the cap. Returns
/// (device, slot tag) or None when no candidate qualifies.
fn pick_cap_pointer(
    last_motion_abs: bool,
    abs: Option<&Device>,
    rel: Option<&Device>,
    cap: u32,
) -> Option<(*mut EisDevice, &'static str)> {
    let (first, first_tag) = if last_motion_abs {
        (abs, "abs")
    } else {
        (rel, "rel")
    };
    let (second, second_tag) = if last_motion_abs {
        (rel, "rel")
    } else {
        (abs, "abs")
    };
    for (dev, tag) in [(first, first_tag), (second, second_tag)] {
        if let Some(d) = dev {
            if d.ready && d.caps & cap != 0 {
                return Some((d.ptr, tag));
            }
        }
    }
    None
}

// Safety: libei/oeffis objects are thread-confined; the bridge uses them only
// from the main thread. Device pointers are only dereferenced there too.

impl EisSession {
    pub fn new(debug: bool) -> Self {
        EisSession {
            state: SessionState::Disconnected,
            debug,
            stats: Stats::default(),
            last_error: String::new(),
            seat_name: String::new(),
            oeffis: std::ptr::null_mut(),
            ei: std::ptr::null_mut(),
            eis_fd: -1,
            ei_fd: -1,
            seat: std::ptr::null_mut(),
            pointer: None,
            pointer_abs: None,
            keyboard: None,
            // The laser (absolute) is the primary VR input mode, so clicks
            // default to the absolute device until a relative (stick) motion
            // says otherwise.
            last_motion_abs: true,
            emulate_seq: 0,
            session_started: None,
            connecting_since: None,
            vr_idle: false,
            last_abs: None,
        }
    }

    fn log(&self, msg: &str) {
        if self.debug {
            eprintln!("[bridge][eis] {msg}");
        }
    }

    // ---- fds for the poll loop ----
    pub fn oeffis_fd(&self) -> libc::c_int {
        if self.oeffis.is_null() { -1 } else { unsafe { oeffis_get_fd(self.oeffis) } }
    }

    pub fn ei_fd(&self) -> libc::c_int {
        if self.ei.is_null() { -1 } else { self.ei_fd }
    }

    // ---- lifecycle ----

    /// Start (or restart) the portal session. Raises the consent dialog.
    pub fn start(&mut self) {
        self.teardown();
        self.state = SessionState::Connecting;
        self.connecting_since = Some(Instant::now());
        self.stats.sessions_started += 1;

        unsafe {
            self.oeffis = oeffis_new(std::ptr::null_mut());
            if self.oeffis.is_null() {
                self.last_error = "oeffis_new failed".into();
                self.state = SessionState::Failed;
                self.stats.errors += 1;
                return;
            }
            oeffis_create_session(
                self.oeffis,
                OEFFIS_DEVICE_KEYBOARD | OEFFIS_DEVICE_POINTER,
            );
        }
        self.log("portal session requested (keyboard+pointer)");
    }

    /// Full teardown. Order matters: ei_disconnect() closes the (borrowed)
    /// EIS fd, then oeffis_unref() releases the portal context — the same
    /// order proven by the C prototype.
    pub fn teardown(&mut self) {
        unsafe {
            if !self.ei.is_null() {
                // Stop only what we actually started (an open emulation
                // transaction); a released/paused device must NOT get a
                // stop_emulating (out-of-contract). vr_idle deliberately
                // survives teardown: the VR client is still idle after a
                // reconnect, and fresh devices must not re-grab the pointer.
                if let Some(d) = self.pointer.as_ref() {
                    if d.emulating { ei_device_stop_emulating(d.ptr); }
                }
                if let Some(d) = self.pointer_abs.as_ref() {
                    if d.emulating { ei_device_stop_emulating(d.ptr); }
                }
                if let Some(d) = self.keyboard.as_ref() {
                    if d.emulating { ei_device_stop_emulating(d.ptr); }
                }
                ei_disconnect(self.ei);
                ei_unref(self.ei);
                self.ei = std::ptr::null_mut();
            }
            if !self.oeffis.is_null() {
                oeffis_unref(self.oeffis);
                self.oeffis = std::ptr::null_mut();
            }
        }
        self.eis_fd = -1;
        self.ei_fd = -1;
        self.seat = std::ptr::null_mut();
        self.pointer = None;
        self.pointer_abs = None;
        self.keyboard = None;
        self.session_started = None;
        self.connecting_since = None;
        self.last_abs = None;
    }

    /// Process pending oeffis events. Returns Ok(()) normally; Err(msg) when
    /// the session was closed/disconnected by the portal or compositor.
    pub fn handle_oeffis(&mut self) -> Result<(), String> {
        if self.oeffis.is_null() {
            return Ok(());
        }
        unsafe {
            oeffis_dispatch(self.oeffis);
            loop {
                let ev = oeffis_get_event(self.oeffis);
                if ev == OEFFIS_EVENT_NONE {
                    break; // no more events — CRITICAL loop exit
                }
                match ev {
                    OEFFIS_EVENT_CONNECTED_TO_EIS => {
                        let fd = oeffis_get_eis_fd(self.oeffis);
                        if fd < 0 {
                            return Err("oeffis_get_eis_fd failed".into());
                        }
                        self.eis_fd = fd;
                        self.ei = ei_new_sender(std::ptr::null_mut());
                        if self.ei.is_null() {
                            return Err("ei_new_sender failed".into());
                        }
                        if ei_setup_backend_fd(self.ei, fd) != 0 {
                            // ei owns fd on success; on failure we still must unref
                            ei_unref(self.ei);
                            self.ei = std::ptr::null_mut();
                            return Err("ei_setup_backend_fd failed".into());
                        }
                        self.ei_fd = ei_get_fd(self.ei);
                        self.session_started = Some(Instant::now());
                        self.connecting_since = None;
                        self.state = SessionState::EisConnecting;
                        self.log(&format!("EIS fd {} acquired, sender up", fd));
                    }
                    OEFFIS_EVENT_CLOSED => {
                        return Err("portal closed the session".into());
                    }
                    OEFFIS_EVENT_DISCONNECTED => {
                        let mut msg = String::new();
                        if !self.oeffis.is_null() {
                            let p = oeffis_get_error_message(self.oeffis);
                            if !p.is_null() {
                                msg = CStr::from_ptr(p).to_string_lossy().into_owned();
                            }
                        }
                        return Err(if msg.is_empty() {
                            "disconnected from portal".into()
                        } else {
                            msg
                        });
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Process pending EIS events (seat/device lifecycle).
    pub fn handle_ei(&mut self) -> Result<(), String> {
        if self.ei.is_null() {
            return Ok(());
        }
        unsafe {
            ei_dispatch(self.ei);
            loop {
                let ev = ei_get_event(self.ei);
                if ev.is_null() {
                    break;
                }
                let result = self.handle_ei_event(ev);
                ei_event_unref(ev);
                result?;
            }
        }
        Ok(())
    }

    unsafe fn handle_ei_event(&mut self, ev: *mut EisEvent) -> Result<(), String> {
        let t = ei_event_get_type(ev);
        match t {
            EI_EVENT_CONNECT => {
                self.log("EIS connected (sender mode)");
            }
            EI_EVENT_DISCONNECT => {
                return Err("EIS server disconnected".into());
            }
            EI_EVENT_SEAT_ADDED => {
                let seat = ei_event_get_seat(ev);
                if seat.is_null() {
                    return Err("SEAT_ADDED without seat".into());
                }
                self.seat = seat;
                let name = ei_seat_get_name(seat);
                self.seat_name = c_str_to_string(name);
                self.log(&format!("seat '{}' — binding capabilities", self.seat_name));
                ei_seat_bind_capabilities(
                    seat,
                    EI_DEVICE_CAP_POINTER,
                    EI_DEVICE_CAP_POINTER_ABSOLUTE,
                    EI_DEVICE_CAP_KEYBOARD,
                    EI_DEVICE_CAP_BUTTON,
                    EI_DEVICE_CAP_SCROLL,
                    std::ptr::null_mut::<libc::c_void>(),
                );
            }
            EI_EVENT_DEVICE_ADDED => {
                let d = ei_event_get_device(ev);
                if d.is_null() {
                    return Ok(());
                }
                let name = c_str_to_string(ei_device_get_name(d));
                // Query EVERY capability Mutter grants: it decides per-device
                // which exist, and events through a device lacking one are
                // dropped. The caps= log is the ground truth for diagnosing
                // "VR clicks do nothing" (which device can actually click).
                let caps = query_caps(d);
                let has_abs = caps & EI_DEVICE_CAP_POINTER_ABSOLUTE != 0;
                let has_ptr = caps & EI_DEVICE_CAP_POINTER != 0;
                let has_kb = caps & EI_DEVICE_CAP_KEYBOARD != 0;
                // INFO (not debug): the caps= list is the ground truth for
                // click-permission diagnosis (which device Mutter let us
                // click through). Device adds are rare and critical — same
                // reasoning as the DEVICE_RESUMED log below.
                let caps_line = format!(
                    "device added '{name}' caps={} abs={has_abs} ptr={has_ptr} kb={has_kb}",
                    fmt_caps(caps));
                eprintln!("[bridge][eis] {caps_line}");
                self.log(&caps_line);
                if has_abs && self.pointer_abs.is_none() {
                    self.pointer_abs = Some(Device { ptr: d, ready: false, emulating: false, name: name.clone(), caps });
                } else if has_ptr && self.pointer.is_none() {
                    self.pointer = Some(Device { ptr: d, ready: false, emulating: false, name: name.clone(), caps });
                } else if has_kb && self.keyboard.is_none() {
                    self.keyboard = Some(Device { ptr: d, ready: false, emulating: false, name, caps });
                }
            }
            EI_EVENT_DEVICE_REMOVED => {
                let d = ei_event_get_device(ev);
                self.clear_device(d, "removed");
            }
            EI_EVENT_DEVICE_RESUMED => {
                let d = ei_event_get_device(ev);
                if d.is_null() {
                    return Ok(());
                }
                let name = c_str_to_string(ei_device_get_name(d));
                let emulating = self.find_device(d)
                    .map(|dev| dev.emulating).unwrap_or(false);
                // Bug 6: while VR is idle (forwarder's `idle`), a resumed
                // device must NOT auto-start emulation — the idle device +
                // its held position is what stranded the pointer at the
                // left edge under the physical mouse. The first VR command
                // re-starts it (ensure_emulating).
                if resume_op(self.vr_idle, emulating) == EmuOp::Start {
                    self.emulate_seq = self.emulate_seq.wrapping_add(1);
                    let seq = self.emulate_seq;
                    if let Some(dev) = self.find_device_mut(d) {
                        dev.ready = true;
                        dev.emulating = true;
                    }
                    ei_device_start_emulating(d, seq);
                    // INFO (not debug): device transitions are rare and
                    // critical for diagnosing input gaps.
                    eprintln!("[bridge][eis] device resumed '{name}' (emulating seq {seq})");
                    self.log(&format!("device resumed '{name}' (emulating seq {seq})"));
                } else {
                    if let Some(dev) = self.find_device_mut(d) {
                        dev.ready = true;
                    }
                    eprintln!("[bridge][eis] device resumed '{name}' — VR idle: \
                               emulation deferred to the first VR command");
                    self.log("device resumed while idle — emulation deferred");
                }
                if self.state != SessionState::Ready
                    && (self.pointer.as_ref().map(|p| p.ready).unwrap_or(false)
                        || self.pointer_abs.as_ref().map(|p| p.ready).unwrap_or(false)
                        || self.keyboard.as_ref().map(|k| k.ready).unwrap_or(false))
                {
                    self.state = SessionState::Ready;
                    self.log("session READY");
                }
            }
            EI_EVENT_DEVICE_PAUSED => {
                let d = ei_event_get_device(ev);
                let name = if d.is_null() {
                    String::from("?")
                } else {
                    c_str_to_string(ei_device_get_name(d))
                };
                if let Some(dev) = self.find_device_mut(d) {
                    dev.ready = false;
                    // libei: pausing ends the emulation transaction and
                    // resets logical state to neutral — no stop_emulating
                    // needed (and none allowed) for a paused device.
                    dev.emulating = false;
                }
                // INFO (not debug): a paused device means injected input is
                // being dropped — exactly what diagnostics need to see.
                eprintln!("[bridge][eis] device paused '{name}'");
                self.log("device paused");
            }
            _ => {}
        }
        Ok(())
    }

    unsafe fn find_device_mut(&mut self, d: *mut EisDevice) -> Option<&mut Device> {
        if d.is_null() {
            return None;
        }
        for slot in [&mut self.pointer, &mut self.pointer_abs, &mut self.keyboard] {
            if let Some(dev) = slot.as_mut() {
                if dev.ptr == d {
                    return Some(dev);
                }
            }
        }
        None
    }

    fn find_device(&self, d: *mut EisDevice) -> Option<&Device> {
        if d.is_null() {
            return None;
        }
        for slot in [&self.pointer, &self.pointer_abs, &self.keyboard] {
            if let Some(dev) = slot.as_ref() {
                if dev.ptr == d {
                    return Some(dev);
                }
            }
        }
        None
    }

    // ---- emulation release / resume (bug 6: idle VR must not hold the
    // pointer hostage — the physical mouse gets uncontested control) ----

    /// VR went idle (forwarder `idle` command) or the last VR client went
    /// away: release emulation on every ready device. An idle device still
    /// in the emulating state holds its last absolute position over the
    /// shared pointer — the state the physical mouse fought in the
    /// 2026-12-11 16:32 window (pointer pinned at x=0 while cmds=0/dmov=0).
    /// libei: stop_emulating is the sanctioned "device no longer sending
    /// events" notification and the EIS implementation resets device state
    /// on stop; the caller must have released held buttons/keys first
    /// (main.rs does, from the socket tracking). Idempotent — the
    /// forwarder re-sends `idle` every 5 s, and already-released devices
    /// produce no events and no log spam. `why` names the trigger in the
    /// log. Returns the number of devices stopped.
    pub fn release_emulation(&mut self, why: &str) -> usize {
        self.vr_idle = true;
        let mut stopped = 0;
        for slot in [&mut self.pointer, &mut self.pointer_abs, &mut self.keyboard] {
            if let Some(dev) = slot.as_mut() {
                if idle_op(dev.ready, dev.emulating) == EmuOp::Stop {
                    unsafe { ei_device_stop_emulating(dev.ptr) };
                    dev.emulating = false;
                    stopped += 1;
                    // INFO (not debug): rare + state-critical — this is the
                    // moment the physical mouse becomes uncontested.
                    eprintln!("[bridge][eis] EMU_RELEASED device '{}' ({why}) — \
                               emulation stopped; physical mouse/keyboard uncontested",
                              dev.name);
                } else {
                    // Not ready (paused): the transaction already ended —
                    // nothing to stop, just keep the flag honest.
                    dev.emulating = false;
                }
            }
        }
        stopped
    }

    /// Before injecting through a device: if VR was idle (emulation
    /// released), re-start the transaction. Sequence bump per libei; legal
    /// after our own stop_emulating WITHOUT waiting for a new RESUMED
    /// (deskflow's enter/leave pattern) — `ready` gates the paused case.
    /// Clears the idle flag: a command means VR is active again.
    fn ensure_emulating(&mut self, d: *mut EisDevice) -> Result<(), String> {
        let (name, ready, emulating) = match self.find_device(d) {
            Some(dev) => (dev.name.clone(), dev.ready, dev.emulating),
            None => return Err(String::from("device gone")),
        };
        if !ready {
            return Err(format!(
                "device '{name}' not resumed (paused?) — cannot emulate"));
        }
        if inject_op(ready, emulating) == EmuOp::Start {
            self.emulate_seq = self.emulate_seq.wrapping_add(1);
            let seq = self.emulate_seq;
            unsafe {
                if let Some(dev) = self.find_device_mut(d) {
                    dev.emulating = true;
                }
                ei_device_start_emulating(d, seq);
            }
            self.vr_idle = false;
            // INFO (not debug): rare + state-critical — VR took the pointer
            // back; the journal pairs this with the EMU_RELEASED line.
            eprintln!("[bridge][eis] EMU_RESUMED device '{name}' (seq {seq}) — \
                       VR active again");
        }
        Ok(())
    }

    unsafe fn clear_device(&mut self, d: *mut EisDevice, what: &str) {
        if d.is_null() {
            return;
        }
        let name = c_str_to_string(ei_device_get_name(d));
        for slot in [&mut self.pointer, &mut self.pointer_abs, &mut self.keyboard] {
            let matches = slot.as_ref().map(|dev| dev.ptr == d).unwrap_or(false);
            if matches {
                *slot = None;
            }
        }
        self.log(&format!("device {what} '{name}'"));
        if self.pointer.is_none() && self.pointer_abs.is_none() && self.keyboard.is_none() {
            if self.state == SessionState::Ready {
                self.state = SessionState::EisConnecting;
            }
        }
    }

    // ---- device accessors ----

    #[allow(dead_code)]
    pub fn has_pointer(&self) -> bool {
        self.pointer.as_ref().map(|d| d.ready).unwrap_or(false)
            || self.pointer_abs.as_ref().map(|d| d.ready).unwrap_or(false)
    }

    #[allow(dead_code)]
    pub fn has_keyboard(&self) -> bool {
        self.keyboard.as_ref().map(|d| d.ready).unwrap_or(false)
    }

    /// Pointer device for relative motion / clicks / scroll.
    fn rel_pointer(&self) -> Option<*mut EisDevice> {
        self.pointer.as_ref().filter(|d| d.ready).map(|d| d.ptr)
    }

    fn abs_pointer(&self) -> Option<*mut EisDevice> {
        self.pointer_abs.as_ref().filter(|d| d.ready).map(|d| d.ptr)
    }

    /// A ready pointer device that can send BUTTON events. libei drops button
    /// events sent through a device without EI_DEVICE_CAP_BUTTON, so a click
    /// requires one — see `pick_cap_pointer` for the preference/fallback
    /// rules. The Err message is self-diagnosing (points at the caps log).
    fn button_device(&self) -> Result<(*mut EisDevice, &'static str), String> {
        pick_cap_pointer(
            self.last_motion_abs,
            self.pointer_abs.as_ref(),
            self.pointer.as_ref(),
            EI_DEVICE_CAP_BUTTON,
        )
        .ok_or_else(|| String::from(
            "no ready pointer device with BUTTON capability — \
             check 'device added ... caps=' log for what Mutter granted"))
    }

    /// Same as `button_device` but for SCROLL-capable devices.
    fn scroll_device(&self) -> Result<(*mut EisDevice, &'static str), String> {
        pick_cap_pointer(
            self.last_motion_abs,
            self.pointer_abs.as_ref(),
            self.pointer.as_ref(),
            EI_DEVICE_CAP_SCROLL,
        )
        .ok_or_else(|| String::from(
            "no ready pointer device with SCROLL capability — \
             check 'device added ... caps=' log for what Mutter granted"))
    }

    fn kb(&self) -> Option<*mut EisDevice> {
        self.keyboard.as_ref().filter(|d| d.ready).map(|d| d.ptr)
    }

    fn now(&self) -> u64 {
        if self.ei.is_null() { 0 } else { unsafe { ei_now(self.ei) } }
    }

    // ---- input operations (all assume state == Ready) ----

    pub fn move_rel(&mut self, dx: f64, dy: f64) -> Result<(), String> {
        let d = self.rel_pointer().ok_or("no relative pointer device")?;
        self.ensure_emulating(d)?;
        unsafe {
            ei_device_pointer_motion(d, dx, dy);
            ei_device_frame(d, self.now());
        }
        self.last_motion_abs = false;
        self.stats.motions += 1;
        Ok(())
    }

    pub fn move_abs(&mut self, x: f64, y: f64) -> Result<(), String> {
        let d = self.abs_pointer().ok_or("no absolute pointer device")?;
        self.ensure_emulating(d)?;
        unsafe {
            ei_device_pointer_motion_absolute(d, x, y);
            ei_device_frame(d, self.now());
        }
        self.last_motion_abs = true;
        self.stats.motions += 1;
        self.last_abs = Some((x, y, Instant::now()));
        Ok(())
    }

    pub fn click(&mut self, button: u32) -> Result<(), String> {
        let (d, tag) = self.button_device()?;
        self.ensure_emulating(d)?;
        unsafe {
            ei_device_button_button(d, button, as_c_bool(true));
            ei_device_button_button(d, button, as_c_bool(false));
            ei_device_frame(d, self.now());
        }
        eprintln!("[bridge][eis] click btn=0x{:x} on {} pointer — injected",
                  button, tag);
        self.stats.clicks += 1;
        Ok(())
    }

    /// Press a pointer button and HOLD it (no release) — the drag primitive.
    /// Pair with `button_up`; a client that dies while holding is cleaned up
    /// by the per-client held-button tracking (R6-style) on disconnect.
    pub fn button_down(&mut self, button: u32) -> Result<(), String> {
        let (d, tag) = self.button_device()?;
        self.ensure_emulating(d)?;
        unsafe {
            ei_device_button_button(d, button, as_c_bool(true));
            ei_device_frame(d, self.now());
        }
        eprintln!("[bridge][eis] button DOWN btn=0x{:x} on {} pointer",
                  button, tag);
        self.stats.buttons += 1;
        Ok(())
    }

    /// Release a previously held pointer button.
    pub fn button_up(&mut self, button: u32) -> Result<(), String> {
        let (d, tag) = self.button_device()?;
        self.ensure_emulating(d)?;
        unsafe {
            ei_device_button_button(d, button, as_c_bool(false));
            ei_device_frame(d, self.now());
        }
        eprintln!("[bridge][eis] button UP btn=0x{:x} on {} pointer",
                  button, tag);
        self.stats.buttons += 1;
        Ok(())
    }

    /// Scroll by wheel steps (positive = down). Converted to libei-legal
    /// discrete values (±120 per step).
    pub fn scroll(&mut self, steps: i32) -> Result<(), String> {
        let (d, tag) = self.scroll_device()?;
        self.ensure_emulating(d)?;
        let discrete = steps.wrapping_mul(120);
        unsafe {
            ei_device_scroll_discrete(d, 0, discrete);
            ei_device_frame(d, self.now());
        }
        eprintln!("[bridge][eis] scroll {steps} on {} pointer — injected", tag);
        self.stats.scrolls += 1;
        Ok(())
    }

    pub fn key(&mut self, keycode: u32, press: bool) -> Result<(), String> {
        let d = self.kb().ok_or("no keyboard device")?;
        self.ensure_emulating(d)?;
        unsafe {
            ei_device_keyboard_key(d, keycode, as_c_bool(press));
            ei_device_frame(d, self.now());
        }
        self.stats.keys += 1;
        Ok(())
    }

    /// Type UTF-8 text via keycode mapping with synthesized modifiers.
    /// Returns the number of characters actually typed.
    pub fn type_text(&mut self, text: &str) -> Result<u32, String> {
        let d = self.kb().ok_or("no keyboard device")?;
        self.ensure_emulating(d)?;
        let mut typed = 0u32;
        for ch in text.chars() {
            match keycode::char_to_keycode(ch) {
                Some((code, shift)) => {
                    unsafe {
                        if shift {
                            ei_device_keyboard_key(d, keycode::KEY_LEFTSHIFT, as_c_bool(true));
                        }
                        ei_device_keyboard_key(d, code, as_c_bool(true));
                        ei_device_keyboard_key(d, code, as_c_bool(false));
                        if shift {
                            ei_device_keyboard_key(d, keycode::KEY_LEFTSHIFT, as_c_bool(false));
                        }
                    }
                    typed += 1;
                }
                None => {
                    self.log(&format!("type: no mapping for char {ch:?} — skipped"));
                }
            }
        }
        unsafe { ei_device_frame(d, self.now()) };
        self.stats.typed_chars += typed as u64;
        Ok(typed)
    }

    /// Hold a key down for ms (blocking; capped at 2000 ms).
    pub fn hold(&mut self, keycode: u32, ms: u32) -> Result<(), String> {
        let ms = ms.min(2000);
        self.key(keycode, true)?;
        std::thread::sleep(Duration::from_millis(ms as u64));
        self.key(keycode, false)?;
        Ok(())
    }

    /// Press modifiers, press key, release key, release modifiers (reverse).
    pub fn combo(&mut self, mods: &[&str], key_name: &str) -> Result<(), String> {
        let mod_codes: Vec<u32> = mods.iter()
            .map(|m| keycode::modifier_keycode(m).ok_or_else(|| format!("unknown modifier '{m}'")))
            .collect::<Result<Vec<u32>, String>>()?;
        let code = keycode::key_name_to_keycode(key_name)
            .ok_or_else(|| format!("unknown key '{key_name}'"))?;
        for m in &mod_codes {
            self.key(*m, true)?;
        }
        self.key(code, true)?;
        self.key(code, false)?;
        for m in mod_codes.iter().rev() {
            self.key(*m, false)?;
        }
        Ok(())
    }

    // ---- status ----

    pub fn status_json(&self) -> serde_json::Value {
        let uptime = self.session_started
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0);
        let awaiting_approval = self.awaiting_approval();
        let last_abs = self.last_abs.map(|(x, y, t)| serde_json::json!({
            "x": x, "y": y, "age_ms": t.elapsed().as_millis() as u64,
        }));
        serde_json::json!({
            "state": self.state.as_str(),
            "awaiting_approval": awaiting_approval,
            "seat": self.seat_name,
            "uptime_s": uptime,
            "last_error": self.last_error,
            "last_abs": last_abs,
            // bug-6 observability: true while VR is idle and the virtual
            // devices are released (physical mouse/keyboard uncontested).
            "vr_idle": self.vr_idle,
            "devices": {
                "pointer": self.pointer.as_ref().map(|d| serde_json::json!({
                    "name": d.name, "ready": d.ready, "emulating": d.emulating })),
                "pointer_abs": self.pointer_abs.as_ref().map(|d| serde_json::json!({
                    "name": d.name, "ready": d.ready, "emulating": d.emulating })),
                "keyboard": self.keyboard.as_ref().map(|d| serde_json::json!({
                    "name": d.name, "ready": d.ready, "emulating": d.emulating })),
            },
            "stats": self.stats,
            "epoch": SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        })
    }

    /// True while the portal consent dialog is expected to be pending.
    pub fn awaiting_approval(&self) -> bool {
        self.state == SessionState::Connecting
            && self.connecting_since
                .map(|t| t.elapsed() > Duration::from_secs(3))
                .unwrap_or(false)
    }

    pub fn note_error(&mut self, msg: &str) {
        self.last_error = msg.to_string();
        self.stats.errors += 1;
        eprintln!("[bridge][eis] ERROR: {msg}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(caps: u32, ready: bool) -> Device {
        Device {
            ptr: 0x1 as *mut EisDevice,
            ready,
            emulating: ready, // ready devices are emulating unless released
            name: String::from("test"),
            caps,
        }
    }

    // ---- bug-6 emulation state machine (pure decisions, no libei) ----

    #[test]
    fn resume_defers_emulation_while_vr_idle() {
        // The bug-6 hole: a DEVICE_RESUMED during idle must NOT re-grab the
        // pointer from the physical mouse — otherwise every Mutter pause/
        // resume cycle (or EIS reconnect) would strand the mouse again.
        assert_eq!(resume_op(true, false), EmuOp::None);   // idle → defer
        assert_eq!(resume_op(false, false), EmuOp::Start); // active → start
        // never a second start on an already-emulating device (violation)
        assert_eq!(resume_op(false, true), EmuOp::None);
        assert_eq!(resume_op(true, true), EmuOp::None);
    }

    #[test]
    fn idle_stops_only_ready_emulating_devices() {
        // ready + emulating → stop (the normal put-down release)
        assert_eq!(idle_op(true, true), EmuOp::Stop);
        // paused device: libei already ended the transaction on pause —
        // stop_emulating for it would be out-of-contract
        assert_eq!(idle_op(false, true), EmuOp::None);
        assert_eq!(idle_op(false, false), EmuOp::None);
        // released already → idempotent no-op (the 5 s re-send path)
        assert_eq!(idle_op(true, false), EmuOp::None);
    }

    #[test]
    fn inject_resumes_only_ready_released_devices() {
        // ready + released (VR was idle) → restart before injecting
        assert_eq!(inject_op(true, false), EmuOp::Start);
        // ready + emulating → inject straight through
        assert_eq!(inject_op(true, true), EmuOp::None);
        // paused → cannot emulate (the kwin-mcp silent-drop lesson: never
        // start_emulating on a device that isn't resumed)
        assert_eq!(inject_op(false, false), EmuOp::None);
        assert_eq!(inject_op(false, true), EmuOp::None);
    }

    const PTR_BTN: u32 = EI_DEVICE_CAP_POINTER | EI_DEVICE_CAP_BUTTON;

    #[test]
    fn prefers_last_motion_device_when_both_have_button() {
        let a = dev(PTR_BTN, true);
        let r = dev(PTR_BTN, true);
        let (d, tag) = pick_cap_pointer(true, Some(&a), Some(&r), EI_DEVICE_CAP_BUTTON)
            .expect("abs has button");
        assert_eq!(tag, "abs");
        assert_eq!(d, a.ptr);
        let (_, tag) = pick_cap_pointer(false, Some(&a), Some(&r), EI_DEVICE_CAP_BUTTON)
            .expect("rel has button");
        assert_eq!(tag, "rel");
    }

    #[test]
    fn falls_back_to_other_pointer_when_preferred_lacks_button() {
        // The 2026-12-11 "VR can't click" case: laser drives the abs device,
        // but Mutter granted BUTTON only on ... either one. Clicks must find
        // the BUTTON-capable device regardless of which one moved last.
        let a_no_btn = dev(EI_DEVICE_CAP_POINTER | EI_DEVICE_CAP_POINTER_ABSOLUTE, true);
        let r_btn = dev(PTR_BTN, true);
        let (d, tag) = pick_cap_pointer(true, Some(&a_no_btn), Some(&r_btn),
                                        EI_DEVICE_CAP_BUTTON)
            .expect("rel fallback has button");
        assert_eq!(tag, "rel");
        assert_eq!(d, r_btn.ptr);
    }

    #[test]
    fn no_button_capable_device_yields_none() {
        let a = dev(EI_DEVICE_CAP_POINTER | EI_DEVICE_CAP_POINTER_ABSOLUTE, true);
        let r = dev(EI_DEVICE_CAP_POINTER, true);
        assert!(pick_cap_pointer(true, Some(&a), Some(&r), EI_DEVICE_CAP_BUTTON).is_none());
    }

    #[test]
    fn not_ready_device_is_skipped() {
        let a_paused = dev(PTR_BTN, false);
        let r = dev(PTR_BTN, true);
        let (_, tag) = pick_cap_pointer(true, Some(&a_paused), Some(&r),
                                        EI_DEVICE_CAP_BUTTON)
            .expect("ready rel fallback");
        assert_eq!(tag, "rel");
        assert!(pick_cap_pointer(true, Some(&a_paused), None, EI_DEVICE_CAP_BUTTON).is_none());
    }

    #[test]
    fn scroll_cap_routed_independently() {
        let a = dev(EI_DEVICE_CAP_POINTER | EI_DEVICE_CAP_SCROLL, true);
        let r = dev(EI_DEVICE_CAP_POINTER, true);
        let (_, tag) = pick_cap_pointer(false, Some(&a), Some(&r), EI_DEVICE_CAP_SCROLL)
            .expect("abs has scroll");
        assert_eq!(tag, "abs");
        // ... but not for buttons:
        assert!(pick_cap_pointer(false, Some(&a), Some(&r), EI_DEVICE_CAP_BUTTON).is_none());
    }

    #[test]
    fn caps_log_format() {
        assert_eq!(fmt_caps(0), "none");
        assert_eq!(fmt_caps(EI_DEVICE_CAP_POINTER | EI_DEVICE_CAP_BUTTON), "ptr+btn");
        assert_eq!(
            fmt_caps(EI_DEVICE_CAP_POINTER | EI_DEVICE_CAP_POINTER_ABSOLUTE
                     | EI_DEVICE_CAP_SCROLL | EI_DEVICE_CAP_BUTTON),
            "ptr+abs+scroll+btn");
    }
}
