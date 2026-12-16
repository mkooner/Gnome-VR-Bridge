// SPDX-License-Identifier: GPL-3.0-only
//! Forward mode: map PSVR2 controller state → gnome-vr-bridge socket commands.
//!
//! The mapping is derived from the driver's own input profiles and legacy
//! binding (docs/PSVR2_INPUT_SURFACE.md):
//!   * right controller POINTING DIRECTION → absolute pointer position
//!     (LASER mode, default; `forward::laser`) — the single shared GNOME
//!     cursor follows the laser, so clicks land where the laser points.
//!     Root-cause fix for "two cursors, clicks on the wrong one"
//!     (docs/ROOT_CAUSE_ANALYSIS.md §two-cursors). Right-stick relative
//!     motion is the automatic fallback (laser off / tracking lost / no
//!     screen geometry); `GNOME_VR_LASER=0` forces stick mode.
//!   * right stick   → `axis[0]`   → relative pointer motion (velocity;
//!     only used when the laser hit is unavailable)
//!   * triggers R2/L2 → `axis[1]`  → held left button (faithful mouse
//!                                    semantics): pull past `click_on`
//!                                    presses, release below `click_off`
//!                                    lifts. Tap = click; quick double-tap =
//!                                    double-click (the app's own timer
//!                                    detects it); hold + stick = drag.
//!                                    One state machine per hand.
//!   * grips R1/L1   → legacy Grip bit 2 → right click (edge-triggered)
//!   * left stick    → `axis[0]`   → wheel scroll (rate-limited)
//!   * face buttons  → A(bit 7) / AppMenu(bit 1) → keys (config-driven,
//!     UNBOUND by default — see Config::key_map)
//!
//! The exact bit/axis layout and signs still need confirmation against a live
//! session (`vr-forward probe`); the constants in `Config` are the tuning
//! knobs. `run_sim` exercises this same mapping against the live bridge using
//! synthetic states, so the pipeline can be tested without a VR session.

mod actions;
mod calibration;
mod laser;
mod log;

/// Logging macro: routes through the non-blocking logger (forward::log) so
/// the live loop can never stall on journal/stdout backpressure (the
/// 2026-12-10 66-second forwarder freeze). Falls back to direct writes
/// before log::init() (startup ordering) and in tests.
macro_rules! flog {
    ($($arg:tt)*) => { $crate::forward::log::line(&format!($($arg)*)) };
}

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use openvr::{ControllerAxis, ControllerState,
            System, TrackedControllerRole, TrackedDeviceClass, TrackedDeviceIndex,
            TrackingUniverseOrigin};
use openvr::system::{Event, EventInfo};

// ---------------------------------------------------------------- config

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(dead_code)] // variants are constructed via config / tests; key_map is
                    // empty by default so the binary build never constructs them
pub enum Hand { Left, Right }

/// A face-button → key binding. Default: none (see module docs).
#[derive(Clone, Copy)]
pub struct KeyBind {
    pub hand: Hand,
    pub bit: u32,
    pub key: &'static str,
}

/// A grip/face button → mouse click binding (edge-triggered). Default binds
/// both grips (legacy Grip bit 2) to right-click: R1 and L1.
#[derive(Clone, Copy)]
pub struct ButtonClick {
    pub hand: Hand,
    pub bit: u32,
    pub button: &'static str, // "left" | "right" | "middle"
}

#[derive(Clone)]
pub struct Config {
    // --- pointer: right stick -> rel motion ---
    pub pointer_deadzone: f32,   // stick magnitude below which motion is ignored
    pub pointer_speed: f32,      // px/sec at full deflection
    pub pointer_accel: f32,      // 1.0 = linear; >1 accelerates toward full tilt
    pub pointer_y_invert: bool,  // flip stick-Y sign (confirm live)

    // --- trigger buttons: R2/L2 -> held left button ---
    // tap = click, quick double-tap = double-click (the app's own timer
    // detects it), hold + stick = drag. One state machine per hand.
    pub click_axis: usize,       // which axis carries the trigger (1 = R2/L2)
    pub click_use_y: bool,       // trigger value in axis.y instead of axis.x
    pub click_on: f32,           // pull above this presses the button
    pub click_off: f32,          // pull below this releases it (hysteresis;
                                 // keep >= ~0.45 so quick double-taps always
                                 // produce two press/release cycles)
    pub click_button: &'static str,

    // --- left trigger: L2 mirrors R2 ---
    pub left_click_enabled: bool,

    // --- button clicks: grip/face buttons -> mouse clicks ---
    pub button_clicks: Vec<ButtonClick>, // edge-triggered; default binds both
                                         // grips (legacy Grip bit 2) to right

    // --- scroll: left stick -> wheel ---
    pub scroll_deadzone: f32,
    pub scroll_interval: Duration, // min time between scroll steps
    pub scroll_steps: i32,        // steps per interval while deflected
    pub scroll_y_invert: bool,

    // --- keys: face buttons (empty = unbound by default) ---
    pub key_map: Vec<KeyBind>,

    // --- laser pointing: controller direction → absolute pointer ---
    pub laser_enabled: bool,
    pub laser: laser::LaserCfg,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            pointer_deadzone: 0.15,
            pointer_speed: 2000.0,
            pointer_accel: 1.0,
            pointer_y_invert: true,
            click_axis: 1,
            click_use_y: false,
            click_on: 0.55,
            click_off: 0.45,
            click_button: "left",
            left_click_enabled: true,
            button_clicks: vec![
                // R1 squeeze -> right-click (Grip bit, legacy binding table)
                ButtonClick { hand: Hand::Right, bit: 2, button: "right" },
                // L1 squeeze -> right-click (mirror)
                ButtonClick { hand: Hand::Left, bit: 2, button: "right" },
            ],
            scroll_deadzone: 0.2,
            scroll_interval: Duration::from_millis(90),
            scroll_steps: 1,
            scroll_y_invert: false,
            key_map: Vec::new(),
            laser_enabled: true,
            laser: laser::LaserCfg::default(),
        }
    }
}

// ------------------------------------------------------------- forwarder

/// Per-trigger button state: faithful held-button forwarding (the drag
/// primitive). Pulling past `click_on` presses the mouse button; releasing
/// below `click_off` releases it. Everything else falls out naturally,
/// exactly like a real mouse:
///   * tap            = press+release        → click
///   * quick double-tap = two press/release  → double-click (the APP detects
///     it with its own double-click timer, like it does for a physical mouse)
///   * hold + stick   = button held while the pointer moves → drag
/// Hysteresis (`click_on` > `click_off`) prevents chatter from sensor noise;
/// the gap is wide enough that threshold crossings cannot produce sub-20 ms
/// event bursts.
struct TriggerState {
    down: bool,
}

impl TriggerState {
    fn new() -> Self {
        TriggerState { down: false }
    }

    /// `pull` = analog trigger value (0..1); appends button commands to `cmds`.
    fn step(&mut self, pull: f32, cfg: &Config, button: &str, cmds: &mut Vec<String>) {
        if pull > cfg.click_on && !self.down {
            cmds.push(format!("button down {button}"));
            self.down = true;
        } else if pull < cfg.click_off && self.down {
            cmds.push(format!("button up {button}"));
            self.down = false;
        }
    }
}

/// Holds the edge/hysteresis state across frames and maps controller state to
/// bridge command lines. `step` is pure w.r.t. OpenVR (only reads the passed
/// states), so it is unit-testable with synthetic states.
pub struct Forwarder {
    cfg: Config,
    right_trigger: TriggerState,
    left_trigger: TriggerState,
    button_held: Vec<bool>,
    last_scroll: Option<Instant>,
    key_held: Vec<bool>,
}

impl Forwarder {
    pub fn new(cfg: Config) -> Self {
        let n = cfg.key_map.len();
        let b = cfg.button_clicks.len();
        Forwarder {
            cfg,
            right_trigger: TriggerState::new(),
            left_trigger: TriggerState::new(),
            button_held: vec![false; b],
            last_scroll: None,
            key_held: vec![false; n],
        }
    }

    /// Advance one frame; returns the bridge command lines to send (in order).
    pub fn step(
        &mut self,
        left: Option<&ControllerState>,
        right: Option<&ControllerState>,
        now: Instant,
        dt: Duration,
    ) -> Vec<String> {
        self.step_with_laser(left, right, now, dt, None)
    }

    /// Like [`step`], plus an optional laser hit in physical pixels
    /// (`forward::laser`). When present it REPLACES the right-stick
    /// relative pointer for this frame: the single shared pointer is moved
    /// absolutely to where the laser points, so clicks land there instead
    /// of at the physical mouse's position. Emitted FIRST so a trigger
    /// click in the same frame lands at the updated position. When None
    /// (laser mode off, tracking lost, or pointing away), the stick
    /// fallback maps the pointer as before.
    pub fn step_with_laser(
        &mut self,
        left: Option<&ControllerState>,
        right: Option<&ControllerState>,
        now: Instant,
        dt: Duration,
        laser_hit: Option<(f64, f64)>,
    ) -> Vec<String> {
        let mut cmds = Vec::new();
        let dt_s = dt.as_secs_f32();

        // pointer: laser absolute when available, else right stick -> rel
        if let Some((x, y)) = laser_hit {
            cmds.push(format!("abs {x:.1} {y:.1}"));
        } else if let Some(rs) = right {
            if let Some(c) = self.pointer_cmd(rs, dt_s) {
                cmds.push(c);
            }
        }

        // trigger buttons: R2/L2 -> held left button (tap=click, double-tap=
        // double-click via the app's own timer, hold+stick=drag)
        if let Some(rs) = right {
            let ai = self.cfg.click_axis.min(rs.axis.len() - 1);
            let pull = if self.cfg.click_use_y { rs.axis[ai].y } else { rs.axis[ai].x };
            self.right_trigger.step(pull, &self.cfg, self.cfg.click_button, &mut cmds);
        }

        // left trigger (L2) mirrors R2 (independent state)
        if self.cfg.left_click_enabled {
            if let Some(ls) = left {
                let ai = self.cfg.click_axis.min(ls.axis.len() - 1);
                let pull = if self.cfg.click_use_y { ls.axis[ai].y } else { ls.axis[ai].x };
                self.left_trigger.step(pull, &self.cfg, self.cfg.click_button, &mut cmds);
            }
        }

        // button clicks: grip/face buttons -> mouse clicks (edge-triggered;
        // the bridge's click is an atomic press+release, so no hold semantics)
        for (i, bc) in self.cfg.button_clicks.iter().enumerate() {
            let st = match bc.hand {
                Hand::Left => left,
                Hand::Right => right,
            };
            if let Some(s) = st {
                let pressed = s.button_pressed & (1u64 << bc.bit) != 0;
                if pressed && !self.button_held[i] {
                    cmds.push(format!("click {}", bc.button));
                    self.button_held[i] = true;
                } else if !pressed {
                    self.button_held[i] = false;
                }
            }
        }

        // scroll: left stick axis[0].y -> wheel (rate-limited)
        if let Some(ls) = left {
            let sy = ls.axis[0].y;
            let due = match self.last_scroll {
                None => true,
                Some(t) => now.duration_since(t) >= self.cfg.scroll_interval,
            };
            if sy.abs() > self.cfg.scroll_deadzone && due {
                // bridge: positive scroll = down. Stick Y sign is configurable.
                let down = if self.cfg.scroll_y_invert { sy < 0.0 } else { sy > 0.0 };
                let steps = self.cfg.scroll_steps * if down { 1 } else { -1 };
                cmds.push(format!("scroll {steps}"));
                self.last_scroll = Some(now);
            }
        }

        // keys: face buttons (edge-triggered down/up)
        for (i, kb) in self.cfg.key_map.iter().enumerate() {
            let st = match kb.hand {
                Hand::Left => left,
                Hand::Right => right,
            };
            let pressed = st.map_or(false, |s| s.button_pressed & (1u64 << kb.bit) != 0);
            if pressed && !self.key_held[i] {
                cmds.push(format!("key {} down", kb.key));
                self.key_held[i] = true;
            } else if !pressed && self.key_held[i] {
                cmds.push(format!("key {} up", kb.key));
                self.key_held[i] = false;
            }
        }

        cmds
    }

    fn pointer_cmd(&self, rs: &ControllerState, dt_s: f32) -> Option<String> {
        let sx = rs.axis[0].x;
        let sy = rs.axis[0].y;
        let mag = (sx * sx + sy * sy).sqrt();
        if mag <= self.cfg.pointer_deadzone {
            return None;
        }
        // map [deadzone..1] -> [0..1], apply acceleration curve
        let t = ((mag - self.cfg.pointer_deadzone) / (1.0 - self.cfg.pointer_deadzone))
            .clamp(0.0, 1.0)
            .powf(self.cfg.pointer_accel.max(0.01));
        let speed = t * self.cfg.pointer_speed;
        let mut vx = (sx / mag) * speed * dt_s;
        let mut vy = (sy / mag) * speed * dt_s;
        if self.cfg.pointer_y_invert {
            vy = -vy;
        }
        // normalize -0.0 so output is stable
        vx += 0.0;
        vy += 0.0;
        Some(format!("rel {vx:.2} {vy:.2}"))
    }
}

// ------------------------------------------------------------ bridge client

/// Minimal line-oriented client for the bridge unix socket
/// (docs/VR_INPUT_PROTOCOL.md): write one command, read one reply line.
pub struct BridgeClient {
    stream: UnixStream,
}

impl BridgeClient {
    pub fn connect(path: &str) -> std::io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        stream.set_read_timeout(Some(Duration::from_secs(3)))?;
        stream.set_write_timeout(Some(Duration::from_secs(3)))?;
        Ok(BridgeClient { stream })
    }

    /// Send one command line; returns the daemon's reply line.
    pub fn send(&mut self, cmd: &str) -> std::io::Result<String> {
        self.stream.write_all(cmd.as_bytes())?;
        self.stream.write_all(b"\n")?;
        self.stream.flush()?;
        let mut buf = [0u8; 1];
        let mut resp: Vec<u8> = Vec::new();
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => break,
                Ok(_) => {
                    if buf[0] == b'\n' {
                        break;
                    }
                    resp.push(buf[0]);
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(String::from_utf8_lossy(&resp).trim().to_string())
    }
}

/// Socket path: `--socket PATH` if given, else
/// `$XDG_RUNTIME_DIR/gnome-vr-bridge/input.sock` (same default as the daemon).
fn bridge_socket() -> String {
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--socket") {
        if let Some(p) = args.get(pos + 1) {
            return p.clone();
        }
    }
    match std::env::var("XDG_RUNTIME_DIR") {
        Ok(rt) => format!("{rt}/gnome-vr-bridge/input.sock"),
        Err(_) => {
            flog!("vr-forward: XDG_RUNTIME_DIR not set; pass --socket PATH");
            std::process::exit(2);
        }
    }
}

// ------------------------------------------------------- VR-idle signal

/// Lifecycle of the bridge `idle` command (bug-6 fix).
///
/// When the pointing gate puts both hands to idle (laser mode on, ray off
/// the virtual screen = controllers down / headset off / tracking lost),
/// the forwarder sends NOTHING — but the bridge's virtual devices stay in
/// the emulating state, holding their last absolute position over the
/// shared pointer. That is the state the physical mouse fought in the
/// 2026-12-11 16:32 window: pointer visually pinned at x=0 while the beat
/// log showed cmds=0 AND dmov=0 (my stack completely silent). Telling the
/// bridge to stop emulating (libei's sanctioned idle pattern — deskflow
/// does the same on screen leave) releases the devices; the bridge
/// auto-resumes them on the first command when VR is active again, so no
/// `wake` command exists.
///
/// `idle` is re-sent every RESEND while idle holds, so a bridge restart
/// (fresh devices auto-start emulating) or a dropped command can never
/// leave the devices held over the physical mouse.
#[derive(Debug, Default)]
struct IdleSignal {
    sent: bool,
    last_sent: Option<Instant>,
}

#[derive(Debug, PartialEq, Eq)]
enum IdleDue {
    /// Transition into idle — log the release.
    First,
    /// Still idle, resend window elapsed — quiet re-send.
    Resend,
}

impl IdleSignal {
    const RESEND: Duration = Duration::from_secs(5);

    /// Poll with the current want-idle state: Some(First) on the transition
    /// into idle, Some(Resend) every RESEND while idle holds, None while
    /// active or inside the resend window. Leaving idle resets the state,
    /// so a later put-down logs as First again.
    fn poll(&mut self, want_idle: bool, now: Instant) -> Option<IdleDue> {
        if !want_idle {
            self.sent = false;
            self.last_sent = None;
            return None;
        }
        let due = match self.last_sent {
            None => IdleDue::First,
            Some(t) if now.duration_since(t) >= Self::RESEND => IdleDue::Resend,
            Some(_) => return None,
        };
        self.sent = true;
        self.last_sent = Some(now);
        Some(due)
    }
}

// ------------------------------------------------------- study logging

/// Rate limiter for study-event logging: at most 20 lines/second, the rest
/// counted. The 2026-12-10 sessions emitted a reserved-event flood
/// (VREvent_Reserved_0114: 227k lines in one session) which contributed to
/// the log backpressure that froze the forwarder; the logger is now
/// non-blocking (forward::log) and this keeps floods from ever reaching it.
struct EvLimiter {
    window: Instant,
    count: u32,
    dropped: u64,
}

impl EvLimiter {
    fn new() -> Self {
        EvLimiter { window: Instant::now(), count: 0, dropped: 0 }
    }
    fn allow(&mut self) -> bool {
        if self.window.elapsed() >= Duration::from_secs(1) {
            self.window = Instant::now();
            self.count = 0;
        }
        if self.count < 20 {
            self.count += 1;
            true
        } else {
            self.dropped += 1;
            false
        }
    }
}

/// Study logging (laser-pointing-mode research): the forwarder already reads
/// controller state every frame; on top of that, dump (a) every OpenVR event
/// and (b) a 5 Hz pose snapshot (HMD + both controllers: position + forward
/// axis) to stdout. The daemon-spawned forwarder inherits the journal, so a
/// normal VR session captures exactly the data needed to build the
/// laser→screen mapping (which mechanism SteamVR exposes: mouse events with
/// screen coordinates, or poses that must be mapped geometrically).
/// Purely observational — never affects forwarding.

/// Pure noise filter — runs BEFORE the rate limiter at the call site.
///
/// Ordering matters (2026-12-10 19:00 session lesson): the limiter used to
/// run first, so its 20-events/s budget was consumed by TrackedDeviceUpdated/
/// PropertyChanged floods (evd reached 22657 drops in one instance), and the
/// events that matter — DashboardActivated/Deactivated, OverlayFocusChanged,
/// Input_HapticVibration — were dropped by MY logger whenever they arrived
/// inside a noise burst. DashboardDeactivated never appearing in that session
/// log was therefore NOT evidence that the dashboard did not deactivate — my
/// own code had filtered the evidence out.
fn study_keep(ev: &EventInfo) -> bool {
    // high-frequency/noise events carry no laser information
    match ev.event {
        Event::TrackedDeviceUpdated | Event::PropertyChanged(_) => return false,
        _ => {}
    }
    // Reserved IDs — VREvent_Reserved_0114 produced 227k lines in a single
    // 2026-12-10 session (pure noise). The payload type is runtime-generated,
    // so filter on the stable Debug rendering of unknown events.
    if let Event::Unknown(_) = &ev.event {
        let d = format!("{:?}", ev.event);
        if d == "Unknown(114)" || d == "Unknown(115)" {
            return false;
        }
    }
    true
}

fn study_event(t_ms: u64, ev: &EventInfo) {
    let detail = match &ev.event {
        Event::MouseMove(m) | Event::MouseButtonDown(m) | Event::MouseButtonUp(m) => {
            // Explicit marker: if this line EVER appears, SteamVR is reporting
            // laser hits (overlay texture-space coords) to our app — the
            // laser position would then be directly usable. Its absence across
            // a session with the laser on the dashboard desktop view confirms
            // the owner-scoped routing (see the OVERLAY PROBE lines).
            format!("MOUSE EVENT pos=({:.4},{:.4}) btn={}",
                    m.position.0, m.position.1, m.button)
        }
        Event::ScrollDiscrete(s) | Event::ScrollSmooth(s) => {
            format!("delta=({:.3},{:.3}) scale={:.2}", s.delta.0, s.delta.1, s.viewportscale)
        }
        Event::ButtonPress(c) | Event::ButtonUnpress(c)
        | Event::ButtonTouch(c) | Event::ButtonUntouch(c) => {
            format!("btn={}", c.button)
        }
        other => format!("{other:?}"),
    };
    flog!("[study] t={t_ms} ev dev={} {detail}", ev.tracked_device_index.0);
}

fn study_poses(sys: &System, left: Option<TrackedDeviceIndex>,
               right: Option<TrackedDeviceIndex>, t_ms: u64,
               laser_hit: Option<(f64, f64)>) {
    let poses = sys.device_to_absolute_tracking_pose(TrackingUniverseOrigin::Standing, 0.0);
    let fmt = |p: &openvr::TrackedDevicePose| -> String {
        if !p.pose_is_valid() {
            return "invalid".into();
        }
        let m = p.device_to_absolute_tracking(); // m[row][col]; translation = col 3
        format!("pos=({:.3},{:.3},{:.3}) fwd=({:.3},{:.3},{:.3})",
                m[0][3], m[1][3], m[2][3], -m[0][2], -m[1][2], -m[2][2])
    };
    let l = left.map(|i| fmt(&poses[i.0 as usize])).unwrap_or_else(|| "n/a".into());
    let r = right.map(|i| fmt(&poses[i.0 as usize])).unwrap_or_else(|| "n/a".into());
    // The laser's ACTUAL travel direction — the driver's aim axis
    // (aim_forward: root forward tilted 39.4° down), not the raw root
    // forward. With R pos + aim, the study log carries the COMPLETE laser
    // ray, so the laser's position on the dashboard desktop view can be
    // reconstructed offline (ray ∩ view plane) — the logging tells where
    // the laser points on the screen, as the user asked.
    let aim = right
        .map(|i| {
            let p = &poses[i.0 as usize];
            if p.pose_is_valid() {
                let a = laser::aim_forward(p.device_to_absolute_tracking());
                format!("aim=({:.3},{:.3},{:.3})", a.0, a.1, a.2)
            } else {
                "aim=invalid".to_string()
            }
        })
        .unwrap_or_else(|| "aim=n/a".into());
    let hit = laser_hit.map(|(x, y)| format!("({x:.0},{y:.0})")).unwrap_or("-".into());
    flog!("[study] t={t_ms} pose hmd={} L={} R={} {aim} hit={}", fmt(&poses[0]), l, r, hit);
}

/// Is the controller pose usable for the direction-only laser mapping?
///
/// The mapping uses ONLY the pose's orientation (the aim direction); the
/// controller's position never enters the math (laser.rs docs). The PSVR2
/// driver reports `Fallback_RotationOnly` when position tracking drops but
/// keeps a live IMU orientation (ovrn_controller.hpp:
/// `position_tracked ? Running_OK : Fallback_RotationOnly`, qRotation is
/// always set from the IMU) — such poses are fully usable for the laser.
/// Rejecting them froze the pointer while the user kept pointing (2026-12-10
/// 19:00 session: 10+ s of fallback → laser idle → pointer stuck at its
/// last position, corner (0,0)). The frozen-pose detector (byte-identical
/// matrix ≥5 s) remains the guard against truly stale data.
///
/// Still rejected: uninitialized/calibrating (orientation not valid yet)
/// and out-of-range (startup/no-data states).
fn laser_pose_usable(p: &openvr::TrackedDevicePose) -> bool {
    p.pose_is_valid() && matches!(trk_short(p), "OK" | "fallback-rotation-only")
}

/// Exit code for "SteamVR itself requested shutdown" (VREvent_Quit →
/// acknowledge → clean exit). The daemon (bridge/src/vrwatch.rs) reads this
/// as a runtime-driven exit: NOT a forwarder failure, never counted toward
/// the give-up streak. Other codes in use: 1 = runtime error, 2 = usage.
pub const EXIT_RUNTIME_QUIT: i32 = 3;

/// `Some(forced)` when this event is the runtime telling US to quit
/// (VREvent_Quit addressed to our pid). SteamVR sends Quit to each client
/// at shutdown and SIGKILLs clients that ignore it after a ~6 s grace —
/// proven 2026-12-11: three kills (21:18:43, 21:21:22, 22:11:29), each
/// exactly 6 s after a `Quit(forced: true)` event this process logged and
/// ignored, each followed by a failed respawn (`Init_ShuttingDown` /
/// `IPC_ServerInitFailed`) and a "failure n/10" count against the daemon's
/// give-up streak. Responding to Quit turns all of that into a clean exit.
fn runtime_quit_for_us(ev: &Event) -> Option<bool> {
    match ev {
        Event::Quit(q) if q.pid == std::process::id() => Some(q.forced),
        _ => None,
    }
}

/// Tracks an unusable right-controller pose for the 10 s WARNING (bug C,
/// 2026-12-12): when the bad streak began, and whether we already warned
/// for THIS streak. The pre-fix latch (`warned_ctl_unusable`) was never
/// reset, so only the first 10 s outage of a process ever warned — a
/// recurring problem went silent for the rest of the session. The watch
/// resets on recovery: a new outage warns again.
struct UnusablePoseWatch {
    bad_since: Option<Instant>,
    warned: bool,
}

impl UnusablePoseWatch {
    fn new() -> Self {
        UnusablePoseWatch { bad_since: None, warned: false }
    }

    /// Pose usable again: end the streak, re-arm the warning.
    fn note_usable(&mut self) {
        self.bad_since = None;
        self.warned = false;
    }

    /// Record an unusable frame. Returns true on the first frame past the
    /// 10 s threshold (the caller logs, then calls [`mark_warned`]).
    fn note_unusable(&mut self, now: Instant) -> bool {
        let since = *self.bad_since.get_or_insert(now);
        !self.warned && now.duration_since(since) >= Duration::from_secs(10)
    }

    fn mark_warned(&mut self) {
        self.warned = true;
    }
}

/// Best-effort read of the ACTUAL GNOME pointer position via the extension
/// diagnostics D-Bus service (the same mechanism the e2e/sweep harnesses
/// use). Feeds the beat's commanded-vs-applied comparison: `got` == `dabs`
/// means the delivery layer applied our abs coordinate; a persistent
/// divergence would be evidence that something below the daemon clamps the
/// pointer (measured, not guessed). The physical mouse SHARES the pointer:
/// if the user moved it, `got` reflects the mouse. 2 s timeout; None on any
/// failure.
fn probe_pointer() -> Option<(f64, f64)> {
    let out = std::process::Command::new("timeout")
        .args([
            "2", "gdbus", "call", "--session",
            "--dest", "io.github.gnomevrbridge.Shell",
            "--object-path", "/io/github/gnomevrbridge/Shell",
            "--method", "io.github.gnomevrbridge.ShellDiagnostics.GetPointerPosition",
        ])
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    // extract the numeric tokens from "(x, y)" — no regex dependency
    let mut nums = Vec::new();
    let mut cur = String::new();
    let mut seen_digit = false;
    for ch in s.chars() {
        if ch.is_ascii_digit() || ch == '.' || (ch == '-' && cur.is_empty()) {
            cur.push(ch);
            seen_digit |= ch.is_ascii_digit();
        } else if !cur.is_empty() {
            if seen_digit {
                if let Ok(v) = cur.parse::<f64>() {
                    nums.push(v);
                }
            }
            cur.clear();
            seen_digit = false;
        }
    }
    if !cur.is_empty() && seen_digit {
        if let Ok(v) = cur.parse::<f64>() {
            nums.push(v);
        }
    }
    if nums.len() >= 2 {
        Some((nums[0], nums[1]))
    } else {
        None
    }
}

/// Short name for a pose's tracking result. The openvr crate's
/// `tracking_result()` panics on unrecognized values, so read the raw
/// discriminant (openvr.h ETrackingResult: 1=Uninitialized, 100/101=
/// Calibrating, 200=Running_OK, 201=Running_OutOfRange, 300=Fallback).
fn trk_short(p: &openvr::TrackedDevicePose) -> &'static str {
    match p.0.eTrackingResult as isize {
        1 => "uninitialized",
        100 => "calibrating",
        101 => "calibrating-out-of-range",
        200 => "OK",
        201 => "out-of-range",
        300 => "fallback-rotation-only",
        _ => "other",
    }
}

/// Extract the screen size in LOGICAL (stage) pixels from a daemon status
/// JSON (None when the daemon has not reported geometry yet).
///
/// Coordinate space — verified 2026-12-10 by two-point experiment: the
/// daemon's `abs` command space (and therefore the EIS absolute device as
/// Mutter maps it) is LOGICAL/stage pixels, 1:1 with `global.get_pointer()`
/// (abs 960 540 → pointer (960.0, 540.0); abs 2752.8 → (2752.0, 650.0)).
/// The daemon reports PHYSICAL mode + scale from Mutter DisplayConfig, so
/// logical = physical / scale. (An earlier note claiming "abs = physical
/// pixels" was wrong — the app-matrix tests passed because they sent
/// logical coordinates.)
fn parse_screen(status: &str) -> Option<(f64, f64)> {
    let v: serde_json::Value = serde_json::from_str(status).ok()?;
    let s = v.get("screen")?;
    let w = s.get("phys_w")?.as_u64()? as f64;
    let h = s.get("phys_h")?.as_u64()? as f64;
    let scale = s.get("scale")?.as_f64().unwrap_or(1.0);
    if w > 0.0 && h > 0.0 && scale > 0.0 {
        Some((w / scale, h / scale))
    } else {
        None
    }
}

/// Live dial-in controls written by the extension menu to
/// `$XDG_RUNTIME_DIR/gnome-vr-bridge/laser-control.json`:
/// `{ "offset_x": <f64>, "offset_y": <f64>, "hide_vr_cursor": <bool>,
///    "calibrate": <bool> }`.
/// Missing/invalid → defaults (no offset, cursor visible, no calibration).
/// The forwarder re-reads on a short throttle so dial-in feels live; the file
/// is tiny and the read stays off the hot path. This is a side channel on
/// purpose: it keeps the (stable, live) daemon untouched and persists the
/// settings across sessions. `calibrate` is a REQUEST: the extension sets it
/// true to start the two-anchor calibration; the forwarder acts on the
/// false→true edge and reports progress via calibration-status.json (it never
/// rewrites this file — the extension owns it).
fn parse_laser_control(text: &str) -> (f64, f64, bool, bool) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return (0.0, 0.0, false, false);
    };
    (
        v.get("offset_x").and_then(|x| x.as_f64()).unwrap_or(0.0),
        v.get("offset_y").and_then(|x| x.as_f64()).unwrap_or(0.0),
        v.get("hide_vr_cursor").and_then(|x| x.as_bool()).unwrap_or(false),
        v.get("calibrate").and_then(|x| x.as_bool()).unwrap_or(false),
    )
}

fn read_laser_control() -> (f64, f64, bool, bool) {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return (0.0, 0.0, false, false);
    };
    let path = std::path::Path::new(&dir).join("gnome-vr-bridge/laser-control.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return (0.0, 0.0, false, false);
    };
    parse_laser_control(&text)
}

// ---------------------------------------------------------------- calibration files

/// `$XDG_RUNTIME_DIR/gnome-vr-bridge/laser-calibration.json` — the fitted
/// UV→screen affine + desktop handle (written by the forwarder on a successful
/// calibration; the extension mirrors it into ~/.config for reboot survival).
fn calib_path() -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(std::path::Path::new(&dir).join("gnome-vr-bridge/laser-calibration.json"))
}

fn load_calibration() -> Option<calibration::StoredCalibration> {
    let text = std::fs::read_to_string(calib_path()?).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    calibration::StoredCalibration::from_json(&v)
}

fn save_calibration(c: &calibration::StoredCalibration) {
    if let Some(path) = calib_path() {
        let tmp = format!("{}.new", path.display());
        let body = serde_json::to_string_pretty(&c.to_json()).unwrap_or_default();
        if std::fs::write(&tmp, body).is_ok() && std::fs::rename(&tmp, &path).is_ok() {
            flog!("[forward] CALIB-SAVED: handle={} sx={:.1} tx={:.1} sy={:.1} ty={:.1} \
                  (screen {:.0}x{:.0})",
                  c.desktop_handle, c.sx, c.tx, c.sy, c.ty, c.screen_w, c.screen_h);
        } else {
            flog!("[forward] CALIB-SAVE-FAILED: cannot write {}", path.display());
        }
    }
}

/// Progress/result for the extension UI:
/// `{ "state": "idle"|"phase1"|"phase2"|"done"|"failed", "detail": "…" }`.
fn write_calib_status(state: &str, detail: &str) {
    let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") else { return };
    let path = std::path::Path::new(&dir).join("gnome-vr-bridge/calibration-status.json");
    let v = serde_json::json!({ "state": state, "detail": detail });
    let _ = std::fs::write(path, v.to_string());
}

/// XSECT one overlay handle for a ray; Some(UV) on intersection. Safe by
/// construction (POD result struct, eOrigin a c_uint input — never the no-repr
/// enum the old get_transform_absolute probe wrote through). The ray is f32
/// (matches the pose matrix + HmdVector3_t); the UV is widened to f64 (the
/// affine operates in f64 screen space; f32 UV × 3072 px ≈ 0.0002 px, ample).
fn xsect_uv(
    table: &openvr_sys::VR_IVROverlay_FnTable,
    handle: u64,
    ray: &((f32, f32, f32), (f32, f32, f32)),
) -> Option<(f64, f64)> {
    let ((ox, oy, oz), (dx, dy, dz)) = *ray;
    let mut params = openvr_sys::VROverlayIntersectionParams_t {
        vSource: openvr_sys::HmdVector3_t { v: [ox, oy, oz] },
        vDirection: openvr_sys::HmdVector3_t { v: [dx, dy, dz] },
        eOrigin: openvr_sys::ETrackingUniverseOrigin_TrackingUniverseStanding,
    };
    let mut results = openvr_sys::VROverlayIntersectionResults_t {
        vPoint: openvr_sys::HmdVector3_t { v: [0.0; 3] },
        vNormal: openvr_sys::HmdVector3_t { v: [0.0; 3] },
        vUVs: openvr_sys::HmdVector2_t { v: [0.0; 2] },
        fDistance: 0.0,
    };
    let hit = unsafe { (table.ComputeOverlayIntersection.unwrap())(handle, &mut params, &mut results) };
    if hit {
        Some((results.vUVs.v[0] as f64, results.vUVs.v[1] as f64))
    } else {
        None
    }
}

/// Minimum XSECT hits before an overlay may be published as the desktop.
///
/// The 2026-12-11 14:28 session exposed a handle on a SINGLE probe hit
/// (14:28:26), then flipped to the real desktop 4 s later (14:28:30) — the
/// pointer drove from the wrong surface's UVs for that whole window. The
/// real dominance is overwhelming (measured 130 hits vs 3/1 for UI panels),
/// so a 5-hit floor costs a few probes at session start (the pointer stays
/// idle — the stale calibration handle never intersects — instead of driving
/// from garbage) and makes 1-hit flips impossible.
const MIN_DESKTOP_HITS: u32 = 5;

/// The dominant overlay = the one with the most XSECT hits, once it has at
/// least [`MIN_DESKTOP_HITS`] of them. The desktop view is the surface the
/// user points at, so it dominates overwhelmingly (measured 2026-12-11 from
/// the session's own probe: 130 hits vs 3 and 1 for UI panels). Ties break
/// toward the smaller handle, so the choice is deterministic. This is how the
/// LIVE desktop handle is found — no calibration, no pinned handle from a
/// stale file.
fn dominant_overlay(hits: &std::collections::HashMap<u64, u32>) -> Option<u64> {
    dominant_overlay_min(hits, MIN_DESKTOP_HITS)
}

/// [`dominant_overlay`] with an explicit hit floor (the floor itself is
/// unit-tested against the 14:28 1-hit-flip scenario).
fn dominant_overlay_min(hits: &std::collections::HashMap<u64, u32>, min: u32) -> Option<u64> {
    hits.iter()
        .filter(|(_, &n)| n >= min)
        .max_by_key(|(&h, &n)| (n, std::cmp::Reverse(h)))
        .map(|(&h, _)| h)
}

// ---- desktop publish policy (bug 2, 2026-12-11) ----
// Being the most-hit overlay is NOT sufficient to be the desktop view. The
// 16:29 session resolved a surface 3.1-4.9 m away (it appeared seconds after
// a trigger click — a menu/dashboard overlay) and drove the cursor from its
// UVs while the real desktop (0.7-1.1 m in every session) was also hit. And
// session 1 published a handle on 5 hits, then silently switched 5.5 min
// later. The policy below adds the two missing guards: a distance band (the
// desktop view is a ~1 m surface in front of the user) and a switch margin
// (a menu panel cannot steal an established desktop), with a staleness escape
// (overlay recreated mid-session).
/// The desktop view measured 0.7-1.1 m from the controller in every session;
/// a candidate whose MEAN hit distance falls outside this band is not the
/// desktop (the 16:29 wrong surface was 3.1-4.9 m).
const DESKTOP_DIST_MIN: f64 = 0.5;
const DESKTOP_DIST_MAX: f64 = 2.5;
/// Hysteresis floor for a handle that has ALREADY been blocked at the band
/// edge: once blocked, its mean must fall this far INSIDE the band before it
/// may resolve again. Without it a surface hovering at ~2.5 m flips
/// BLOCKED/RESOLVED on measurement noise — the 2026-12-13 22:20 session had a
/// desktop at 2.47-2.54 m whose 5-hit mean (2.5004) blocked and whose 6-hit
/// mean (2.4996) resolved 2 s later, the same handle both rejected and
/// accepted. A blocked handle now needs < 2.2 m (well clear of the edge, still
/// far beyond the 0.7-1.1 m measured desktop) to re-resolve; the safe failure
/// direction is "stays idle, mouse uncontested". Strictly more conservative
/// than the original band, so the bug-2 wrong surface (3.1-4.9 m) stays blocked.
const DESKTOP_DIST_RECOVER: f64 = 2.2;
/// A challenger must out-hit an established (fresh) desktop by this factor to
/// take over — cumulative counts, so a menu accumulating a few dozen hits
/// cannot displace a desktop with hundreds.
const SWITCH_MARGIN: u32 = 3;
/// An incumbent with no hit for this long is considered gone (overlay
/// recreated/destroyed); a fresh candidate then takes over at the floor.
const INCUMBENT_STALE: Duration = Duration::from_secs(10);

/// Should candidate `cand` become (or replace) the desktop handle?
///
/// `cand_hits`/`cand_dist` are the candidate's cumulative hit count and mean
/// hit distance; `inc_hits` the incumbent's count (0 when there is none);
/// `inc_stale` whether the incumbent has gone quiet (> [`INCUMBENT_STALE`]);
/// `ever_blocked` whether this handle has already been blocked at the band
/// edge — if so the mean must clear [`DESKTOP_DIST_RECOVER`] (not just
/// [`DESKTOP_DIST_MAX`]) before it may resolve, so a surface hovering at the
/// boundary cannot flap BLOCKED/RESOLVED on noise (2026-12-13 22:20).
fn desktop_publish_ok(cand_hits: u32, cand_dist: f64, inc_hits: u32,
                      inc_stale: bool, ever_blocked: bool) -> bool {
    if cand_hits < MIN_DESKTOP_HITS {
        return false; // not enough evidence yet (also blocks 1-hit flips)
    }
    // Hysteresis: a never-blocked candidate uses the full band; one already
    // blocked at the edge must come well inside it (RECOVER) to resolve again.
    let upper = if ever_blocked { DESKTOP_DIST_RECOVER } else { DESKTOP_DIST_MAX };
    if !(DESKTOP_DIST_MIN..=upper).contains(&cand_dist) {
        return false; // wrong kind of surface (too far / behind the user)
    }
    if inc_hits == 0 || inc_stale {
        true // no incumbent, or it is gone: take over at the floor
    } else {
        cand_hits >= inc_hits.saturating_mul(SWITCH_MARGIN)
    }
}

/// Apply the live dial-in offset and re-clamp to the screen.
///
/// The laser's own clamp (laser.rs `raw_hit`) runs BEFORE the offset is added,
/// so an offset can push the position off-screen. Mutter DISCARDS `abs` events
/// at/above the screen max (only values < W/< H apply), so an unclamped offset
/// freezes the pointer: the 2026-12-11 log shows offset (361,500) on a clamped
/// corner (3071,1727) → abs (3432,2227) → dropped → the arrow stuck mid-screen
/// and the reachable area shrank. Re-clamping here makes the MONITOR EDGE the
/// only boundary — the pointer slides along the edge instead of freezing, so
/// "the mouse is never restricted by our movements, only the monitor stops it".
fn offset_clamp(x: f64, y: f64, ox: f64, oy: f64, w: f64, h: f64) -> (f64, f64) {
    ((x + ox).clamp(0.0, w - 1.0), (y + oy).clamp(0.0, h - 1.0))
}

/// Is this raw `eTrackingResult` reliable enough for the XSECT ray origin?
///
/// The XSECT probe builds a ray from the controller's ABSOLUTE position, which
/// is only accurate when tracking is Running_OK (200). In fallback-rotation-
/// only (300), out-of-range (201), calibrating (100/101) or uninitialized (1)
/// the position is estimated/stale, the ray misses the desktop and the UVs are
/// garbage. The cone mapping tolerates this (it is direction-only, and rotation
/// stays live in fallback); XSECT does NOT — so calibration must gate on it.
/// 2026-12-11: calibrations captured during fallback/out-of-range tracking
/// logged "no intersection" / wildly swinging UVs and every fit was rejected,
/// even though the user had the laser splat perfectly on the arrow.
fn tracking_reliable_for_xsect(raw: isize) -> bool {
    raw == 200 // ETrackingResult_Running_OK
}

/// Right-controller aim ray for CALIBRATION, plus whether its pose is reliable
/// and the tracking-state name. Mirrors `controller_ray` but also reports the
/// tracking result so the caller can refuse garbage samples (see
/// `tracking_reliable_for_xsect`). Returns (ray, trusted, tracking-name).
fn controller_ray_for_calib(
    sys: &openvr::System,
    right: Option<TrackedDeviceIndex>,
) -> (Option<((f32, f32, f32), (f32, f32, f32))>, bool, &'static str) {
    let poses = sys.device_to_absolute_tracking_pose(TrackingUniverseOrigin::Standing, 0.0);
    let Some(p) = right.and_then(|ri| poses.get(ri.0 as usize)) else {
        return (None, false, "no-pose");
    };
    let trk = trk_short(p);
    if !p.pose_is_valid() {
        return (None, false, trk);
    }
    let trusted = tracking_reliable_for_xsect(p.0.eTrackingResult as isize);
    let cm = p.device_to_absolute_tracking();
    let (dx, dy, dz) = laser::aim_forward(cm);
    (Some(((cm[0][3], cm[1][3], cm[2][3]), (dx, dy, dz))), trusted, trk)
}

// ---------------------------------------------------------------- live mode

/// `vr-forward forward` — read the live SteamVR controller state and forward
/// mapped commands to the bridge. Runs until interrupted (Ctrl-C).
pub fn run_forward() {
    // non-blocking logger first: the live loop must never stall on
    // journal/stdout backpressure (the 2026-12-10 66-second freeze)
    log::init();
    let sock = bridge_socket();
    let verbose = std::env::args().any(|a| a == "--verbose");

    let mut bridge = match BridgeClient::connect(&sock) {
        Ok(b) => b,
        Err(e) => {
            flog!("vr-forward: cannot connect to bridge socket {sock}: {e}");
            flog!("-> Is the bridge daemon running? (scripts/check-vr-stack.sh)");
            std::process::exit(1);
        }
    };
    let st = bridge.send("status").unwrap_or_default();
    if !st.contains("\"state\":\"ready\"") {
        flog!("vr-forward: bridge not ready ({st})");
        flog!("-> approve the portal consent dialog / wait for state=ready");
        std::process::exit(1);
    }
    // Screen geometry from the daemon (which reads Mutter DisplayConfig):
    // laser mode maps controller direction → physical pixels, so it needs
    // the real resolution. Missing → stick-pointer fallback until a status
    // retry delivers it (see the 5 s beat).
    let mut screen: Option<(f64, f64)> = parse_screen(&st);

    // VR_Init fails TRANSIENTLY while SteamVR is still coming up: the daemon
    // spawns us the moment it sees the runtime, but the HMD may not be ready
    // for IVRSystem yet ("Hmd Not Found (108)"). The 2026-12-11 sessions hit a
    // crash-loop — VR_Init failed ~2 s after each start, the daemon respawned,
    // and vrwatch gives up after 10 consecutive failures (VR input dead until
    // vrserver restarts). Retry on a bounded window instead of exiting; only
    // give up if the runtime never becomes available.
    let vr_timeout = Duration::from_secs(30);
    let vr_started = Instant::now();
    let mut attempt = 0u32;
    let ctx = loop {
        attempt += 1;
        match crate::connect_running() {
            Ok(c) => break c,
            Err(e) => {
                let elapsed = vr_started.elapsed();
                if elapsed >= vr_timeout {
                    flog!("vr-forward: VR_Init failed after {:.0}s ({} attempts): \
                           {e:?} — is SteamVR running and the HMD awake?",
                          elapsed.as_secs_f32(), attempt);
                    std::process::exit(1);
                }
                // First failure + roughly every 2 s (4th attempt at 500 ms) so
                // the journal stays readable during a slow SteamVR start.
                if attempt == 1 || attempt % 4 == 0 {
                    flog!("vr-forward: VR_Init not ready yet ({e:?}) — retrying \
                           ({:.0}s/{:.0}s)",
                          elapsed.as_secs_f32(), vr_timeout.as_secs_f32());
                }
                std::thread::sleep(Duration::from_millis(500));
            }
        }
    };
    let sys = match ctx.system() {
        Ok(s) => s,
        Err(e) => {
            flog!("vr-forward: IVRSystem unavailable: {e}");
            std::process::exit(1);
        }
    };

    // Wait for controller roles (driver init can take a while).
    let mut left = sys.tracked_device_index_for_controller_role(TrackedControllerRole::LeftHand);
    let mut right = sys.tracked_device_index_for_controller_role(TrackedControllerRole::RightHand);
    let waited = Instant::now();
    while left.is_none() && right.is_none() && waited.elapsed() <= Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(500));
        left = sys.tracked_device_index_for_controller_role(TrackedControllerRole::LeftHand);
        right = sys.tracked_device_index_for_controller_role(TrackedControllerRole::RightHand);
    }
    if left.is_none() && right.is_none() {
        // No controller role yet — headset off / controller idle / driver slow.
        // Do NOT exit(1): the daemon respawns us and counts each exit as a
        // STARTUP failure, giving up after 10 (~5 min) until the SteamVR
        // runtime restarts. So a user who simply sets the headset down would
        // lose the bridge entirely (2026-12-11: headset-off at forwarder start
        // hit this exit and looped toward give-up). Instead proceed into the
        // main loop with no roles: it re-resolves controller roles every second
        // (the 2026-12-10 recovery path), so the laser/pointer activate the
        // instant the controller reconnects — no SteamVR restart needed.
        flog!("[forward] no controller roles yet (headset off?) — entering the main \
              loop anyway; roles re-resolve every second and the laser activates when \
              the controller reconnects");
    }

    flog!("[forward] bridge ready; controllers left={left:?} right={right:?}");
    flog!("[forward] buttons: R2/L2=hold button (tap=click, double-tap=double-click, hold+stick=drag)  R1/L1(grip)=right-click  left-stick=scroll  (Ctrl-C to stop)");
    flog!("[study] event + 5 Hz pose logging active — data lands in the journal: grep '\\[study\\]'");

    // Input read path: the action API (IVRInput). The legacy
    // GetControllerState path is deprecated and never returned state on
    // this driver — a full 2026-12-10 session with both controllers
    // tracked produced zero state and zero button events, while
    // SteamVR's dashboard read the same inputs fine through the action
    // system. SetActionManifestPath must precede the first PollNextEvent,
    // so registration happens here, before the loop. On failure: fall
    // back to the legacy path (other drivers may still populate it).
    let mut action_reader = match actions::ActionReader::new(&ctx) {
        Ok(r) => {
            flog!("[forward] input source: action API (manifest registered; bindings: playstation_vr2_sense)");
            Some(r)
        }
        Err(e) => {
            flog!("[forward] action API unavailable ({e}) — legacy controller_state fallback");
            None
        }
    };
    let mut action_none_streak = 0u32;
    let mut warned_action_none = false;
    let mut first_sample_logged = false;
    let mut input_confirmed = false;

    let mut cfg = Config::default();
    // env override: GNOME_VR_LASER=0|off → stick-pointer mode (fallback)
    if std::env::var("GNOME_VR_LASER")
        .map(|v| v == "0" || v.eq_ignore_ascii_case("off"))
        .unwrap_or(false)
    {
        cfg.laser_enabled = false;
    }
    let mut laser_ptr = laser::LaserPointer::new();
    let laser_cfg = cfg.laser; // Copy, for use after cfg moves into Forwarder
    let laser_wanted = cfg.laser_enabled;
    let mut laser_active = laser_wanted && screen.is_some();
    if laser_active {
        let (sw, sh) = screen.unwrap();
        flog!("[forward] LASER mode: XSECT pointing gate — the pointer is driven \
              ONLY while the controller ray hits the desktop view (the virtual \
              screen); a miss sends NOTHING and the physical mouse keeps the \
              pointer uncontested (screen {}x{} logical px, EMA {:.2}, \
              deadband {:.1}px)",
              sw as u32, sh as u32, cfg.laser.smooth_alpha, cfg.laser.deadband_px);
    } else if cfg.laser_enabled {
        flog!("[forward] WARNING: laser mode requested but the daemon reports no \
                   screen geometry — stick-pointer fallback until a status retry \
                   delivers it");
    } else {
        flog!("[forward] laser mode disabled (GNOME_VR_LASER) — right-stick pointer");
    }
    // Preflight: controller/headset tracking state, logged once. A sleeping
    // or unconnected Sense controller shows up here as an invalid pose with
    // a non-OK tracking result (the 2026-12-10 test sessions failed exactly
    // this way, silently — hand tracking had substituted the controller
    // roles while the launcher preflight said "press its PS button").
    {
        let poses = sys.device_to_absolute_tracking_pose(TrackingUniverseOrigin::Standing, 0.0);
        let cls = |i: Option<TrackedDeviceIndex>| -> &'static str {
            match i.map(|i| sys.tracked_device_class(i)) {
                Some(TrackedDeviceClass::Controller) => "controller",
                Some(TrackedDeviceClass::HMD) => "hmd",
                Some(TrackedDeviceClass::GenericTracker) => "tracker",
                Some(TrackedDeviceClass::TrackingReference) => "tracking-ref",
                Some(TrackedDeviceClass::DisplayRedirect) => "display",
                Some(TrackedDeviceClass::Invalid) => "invalid",
                None => "none",
            }
        };
        let rep = |i: Option<TrackedDeviceIndex>| -> String {
            match i.and_then(|ri| poses.get(ri.0 as usize)) {
                Some(p) => format!("valid={} trk={} connected={} class={}",
                                   p.pose_is_valid(), trk_short(p),
                                   p.device_is_connected(), cls(i)),
                None => format!("n/a class={}", cls(i)),
            }
        };
        let hmd = match poses.first() {
            Some(p) => format!("valid={} trk={}", p.pose_is_valid(), trk_short(p)),
            None => "n/a".into(),
        };
        flog!("[forward] preflight: HMD {hmd} | L {} | R {} — laser needs trk OK \
                  or fallback-rotation-only (live orientation); if neither, press \
                  the PS button on the Sense controller(s) and wear the headset",
                 rep(left), rep(right));
    }
    let mut fwd = Forwarder::new(cfg);
    let mut last = Instant::now();
    let mut last_beat = Instant::now();
    // bug-6: VR-idle → bridge `idle` command lifecycle (see IdleSignal).
    let mut idle_sig = IdleSignal::default();
    let study_t0 = Instant::now();
    let mut last_pose_log = Instant::now();
    let mut ncmd = 0u64;
    let mut warned_no_state = false;

    // R8 resilience: state-critical commands (click/key) rejected while the
    // session is not Ready are buffered and retried FIFO until a TTL, so a
    // transient pause neither loses a click nor strands a key-down without
    // its key-up. Motion/scroll are stale by nature and are dropped instead
    // (counted as `suppressed`). Ordering is preserved: the queue drains
    // before any new command is sent.
    let pending_ttl = Duration::from_millis(600);
    let pending_cap = 16usize;
    let mut pending: std::collections::VecDeque<(String, Instant)> =
        std::collections::VecDeque::new();
    let mut not_ready = false;
    let mut suppressed = 0u64;
    // controller/headset tracking + liveness diagnostics (the 2026-12-10
    // sessions read frozen/invalid poses from unvalidated device slots and
    // had no way to see it — these make the code's own state observable)
    let mut ctl_watch = UnusablePoseWatch::new();
    // bug A (2026-12-12): set when VREvent_Quit addressed to us arrives —
    // the frame loop breaks and run_forward exits with EXIT_RUNTIME_QUIT.
    let mut runtime_quit = false;
    let mut last_role_check = Instant::now();
    let mut trk_r: &'static str = "n/a";
    let mut trk_h: &'static str = "n/a";
    let mut ev_lim = EvLimiter::new();
    // pointer-movement pipeline counters (audit: docs/
    // STEAMVR_GNOME_POINTER_FORWARDING_AUDIT.md) — serialized/transmitted
    // motion commands; daemon-side received+injected motions come from the
    // status poll each beat
    let mut cnt_ser = 0u64;
    let mut cnt_sent = 0u64;
    let mut daemon_mov = 0u64;
    let mut daemon_mov_init = false;

    // Overlay-geometry probe (laser-position path trace — see the OVERLAY
    // PROBE journal lines): collects overlay handles from events and queries
    // their tracking-space geometry cross-app. Purpose: determine whether the
    // laser's on-screen position (the cursor SteamVR draws on the dashboard's
    // desktop view) can be obtained directly — header analysis says the hit
    // is exposed only as VREvent_Mouse* to the overlay's OWNER and there is
    // no splat-position getter, so the remaining route is computing the
    // ray∩view intersection ourselves IF GetOverlayTransformAbsolute answers
    // for dashboard-owned handles. Pure observation — never affects input.
    let mut overlay_handles: Vec<u64> = Vec::new();
    let mut overlay_probe_at = Instant::now();
    // Raw event pump: the openvr crate's typed events DROP the payload of
    // VREvent_OverlayCreated (539) — the very event that announces each
    // overlay's handle when it is created (the desktop view included). The
    // handle is what the geometry probe queries, so we pull raw VREvent_t
    // ourselves and read data.overlay.overlayHandle off 539. Same runtime
    // interface + same global event queue as ctx.system(), so this REPLACES
    // (never doubles up with) the crate's poll_next_event. None ⇒ fall back
    // to the crate pump and lose the 539 handles.
    let raw_poll: Option<unsafe extern "C" fn(*mut openvr_sys::VREvent_t, u32) -> bool> = {
        let mut name = Vec::from(b"FnTable:".as_ref());
        name.extend_from_slice(openvr_sys::IVRSystem_Version);
        let mut err = openvr_sys::EVRInitError_VRInitError_None;
        let ptr = unsafe { openvr_sys::VR_GetGenericInterface(name.as_ptr() as *const i8, &mut err) }
            as *const openvr_sys::VR_IVRSystem_FnTable;
        if err == openvr_sys::EVRInitError_VRInitError_None && !ptr.is_null() {
            // safety: the runtime owns this table for the process lifetime.
            let table = unsafe { &*ptr };
            table.PollNextEvent
        } else {
            flog!("[forward] raw event pump unavailable (err={err:?}) — using crate pump; \
                  OverlayCreated(539) handles will be missed");
            None
        }
    };

    // IVROverlay FnTable — reached via the same VR_GetGenericInterface
    // pattern as the raw pump above. Used by the laser-intersection probe
    // (ComputeOverlayIntersection) and the hide-VR-cursor toggle
    // (SetOverlayFlag). The runtime owns the table for the process lifetime.
    let overlay_table: Option<&'static openvr_sys::VR_IVROverlay_FnTable> = {
        let mut name = Vec::from(b"FnTable:".as_ref());
        name.extend_from_slice(openvr_sys::IVROverlay_Version);
        let mut err = openvr_sys::EVRInitError_VRInitError_None;
        let ptr = unsafe {
            openvr_sys::VR_GetGenericInterface(name.as_ptr() as *const i8, &mut err)
        } as *const openvr_sys::VR_IVROverlay_FnTable;
        if err == openvr_sys::EVRInitError_VRInitError_None && !ptr.is_null() {
            Some(unsafe { &*ptr })
        } else {
            flog!("[forward] IVROverlay FnTable unavailable (err={err:?}) — \
                   intersection probe + hide-VR-cursor toggle inactive");
            None
        }
    };

    // Pointer-probe thread: the beat's commanded-vs-applied readback runs
    // off the input loop — the loop never waits on the subprocess/D-Bus
    // (a hung probe delays the readback, never the input).
    let (probe_req_tx, probe_req_rx) = std::sync::mpsc::channel::<()>();
    let (probe_res_tx, probe_res_rx) = std::sync::mpsc::channel::<Option<(f64, f64)>>();
    std::thread::spawn(move || {
        while probe_req_rx.recv().is_ok() {
            let r = probe_pointer();
            if probe_res_tx.send(r).is_err() {
                break;
            }
        }
    });
    // Drift-servo probe: a SEPARATE request/response channel from the 5 s
    // beat's, so the servo's frequent cursor readbacks never compete with the
    // beat's logged `got:` (each channel is strictly request→response). The
    // servo compares the cursor against the laser's screen position and
    // re-asserts the laser position when they drift apart.
    let (drift_req_tx, drift_req_rx) = std::sync::mpsc::channel::<()>();
    let (drift_res_tx, drift_res_rx) = std::sync::mpsc::channel::<Option<(f64, f64)>>();
    std::thread::spawn(move || {
        while drift_req_rx.recv().is_ok() {
            let r = probe_pointer();
            if drift_res_tx.send(r).is_err() {
                break;
            }
        }
    });
    // frozen-action-value detection
    let mut last_sample: Option<actions::ActionSample> = None;
    let mut stuck_since: Option<Instant> = None;
    let mut warned_stuck = false;

    // Live dial-in controls (extension → laser-control.json): laser offset +
    // hide-VR-cursor + calibrate request. Re-read on a 200 ms throttle; hide
    // acts on transition; calibrate acts on the false→true edge.
    let mut ctl = (0.0f64, 0.0f64, false, false);
    let mut last_ctl_read = Instant::now() - Duration::from_secs(1);
    let mut prev_hide_vr = false;
    let mut last_calibrate_req = false;
    // Last dial-in offset applied — a change forces an immediate re-emit so
    // the arrow responds in real time even with a still hand (the deadband
    // would otherwise suppress the send and hide the offset change).
    let mut prev_offset = (0.0f64, 0.0f64);
    // Trigger-readability diagnostic throttle: proves the physical trigger
    // reaches the action API (even below the click threshold) so a "VR can't
    // click" report can be split into "trigger never read" vs "click sent but
    // not landing".
    let mut last_trig_log = Instant::now() - Duration::from_secs(1);
    let mut max_trig_seen = 0.0f32;

    // ---- drift servo state (cursor-vs-laser lock) ----
    // The laser drives the cursor to `target` (model(UV)+offset, clamped). The
    // servo periodically reads the cursor back; when the hand is settled and
    // the cursor has drifted more than DRIFT_PX from where the laser points,
    // it re-asserts the laser position (the same offset+clamp path the manual
    // dial-in uses, so the reachable area is never restricted). Hand motion is
    // never mistaken for drift: probes are only requested after the target has
    // been stable for DRIFT_SETTLE, and a moving target resets the settle timer.
    const DRIFT_PX: f64 = 90.0; // cursor this far from the laser => correct it
    const DRIFT_SETTLE: Duration = Duration::from_millis(350); // hand-still gate
    const DRIFT_INTERVAL: Duration = Duration::from_millis(700); // probe throttle
    let mut drift_target: Option<(f64, f64)> = None; // last final laser position
    let mut drift_prev_target: Option<(f64, f64)> = None;
    let mut drift_still_since: Option<Instant> = None;
    let mut drift_last_req = Instant::now()
        .checked_sub(Duration::from_secs(2))
        .unwrap_or_else(Instant::now);
    let mut drift_probe_pending = false;
    let mut drift_req_target: Option<(f64, f64)> = None;
    let mut drift_corrections = 0u64;

    // Probe-driven laser→pointer calibration ("two cursors, one spot"). A
    // stored calibration (laser-calibration.json) makes the XSECT probe's UV
    // drive the pointer exactly (affine UV→screen); the cone mapping stays the
    // fallback. `calib_runner` is the interactive two-anchor state machine,
    // started by the extension's calibrate request.
    let mut calib: Option<calibration::StoredCalibration> = load_calibration();
    // Sanity-gate the PERSISTED calibration before trusting it. A degenerate
    // fit (the 2026-12-11 01:24 inversion, sx=-12515 = 4× screen width) was
    // mirrored into ~/.config and re-loaded every session, driving the pointer
    // backwards. Reject it here → the laser stays IDLE (the cone fallback was
    // removed with the pointing gate: a rejected fit must not drive anything)
    // until the user re-calibrates. The per-frame valid_for check below is the
    // belt-and-braces second gate.
    if let Some((sw, sh)) = screen {
        if let Some(c) = calib.as_ref() {
            if !c.valid_for(sw, sh) {
                flog!("[forward] CALIB-REJECTED: persisted fit is degenerate \
                       (sx={:.1} sy={:.1}) — laser idle until re-calibrated \
                       (no fallback drives the pointer)",
                      c.sx, c.sy);
                calib = None;
            }
        }
    }
    let mut desktop_handle: Option<u64> = calib.as_ref().map(|c| c.desktop_handle);
    // Per-overlay XSECT hit counter. The dominant overlay (most hits) IS the
    // desktop view — measured 2026-12-11: 130 hits vs 3/1 for UI panels. The
    // probe publishes it as `desktop_handle`, so the pointer path drives from
    // the LIVE desktop instead of a handle pinned to a stale calibration file
    // (the stale-handle bug: the seed handle never matches the live session's
    // desktop, so the pointer path probed a dead handle and stayed idle).
    let mut overlay_hits: std::collections::HashMap<u64, u32> =
        std::collections::HashMap::new();
    // Per-overlay sum of hit distances (mean = dsum/hits) and the instant of
    // the most recent hit. The mean distance is the plausibility check for the
    // desktop band (bug 2: the 16:29 session resolved a 3-5 m surface that
    // appeared after a trigger click and drove the cursor from its UVs while
    // the real desktop — 0.7-1.1 m in EVERY session — was also being hit);
    // the last-hit time is the incumbent-staleness check (an overlay that
    // stopped being hit = recreated/destroyed, so a fresh candidate may take
    // over without the 3x margin).
    let mut overlay_dsum: std::collections::HashMap<u64, f64> =
        std::collections::HashMap::new();
    let mut overlay_last_hit: std::collections::HashMap<u64, Instant> =
        std::collections::HashMap::new();
    // band-blocked candidates are logged once each (not every 2 s probe)
    let mut dist_blocked_logged: std::collections::HashSet<u64> =
        std::collections::HashSet::new();
    let mut calib_runner: Option<calibration::CalibRunner> = None;
    // Calibration tracking-quality accounting: how many sampled frames had a
    // reliable (OK-tracked) right-controller pose. A low trusted fraction means
    // the XSECT data was garbage (the ray origin was estimated/stale), which is
    // why the fit was rejected — surfaced in CALIB-DIAG and the failure message.
    let mut calib_trusted_frames = 0u32;
    let mut calib_total_frames = 0u32;
    let mut last_calib_status = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);
    if let Some(c) = calib.as_ref() {
        flog!("[forward] calibration loaded: handle={} sx={:.1} sy={:.1} tx={:.1} ty={:.1} \
              (screen {:.0}x{:.0}) — XSECT will drive the pointer when it hits",
              c.desktop_handle, c.sx, c.sy, c.tx, c.ty, c.screen_w, c.screen_h);
    }

    loop {
        let now = Instant::now();
        let dt = now - last;
        last = now;

        // Live dial-in controls: re-read the extension's file on a throttle.
        if now.duration_since(last_ctl_read) >= Duration::from_millis(200) {
            last_ctl_read = now;
            ctl = read_laser_control();
            let calibrate_req = ctl.3;
            // false→true edge starts the two-anchor calibration (once).
            if calibrate_req && !last_calibrate_req && calib_runner.is_none() {
                match screen {
                    Some((sw, sh)) => {
                        let anchors = calibration::default_anchors(sw, sh);
                        calib_runner = Some(calibration::CalibRunner::new(
                            anchors, (sw, sh), calibration::CalibCfg::default()));
                        calib_trusted_frames = 0;
                        calib_total_frames = 0;
                        last_calib_status = Instant::now()
                            .checked_sub(Duration::from_secs(1))
                            .unwrap_or_else(Instant::now);
                        flog!("[forward] CALIB-START: park the GNOME arrow, aim the VR \
                               laser onto it, hold still. Anchor 1 → ({:.0},{:.0}), \
                               then anchor 2 → ({:.0},{:.0})",
                              anchors[0].0, anchors[0].1, anchors[1].0, anchors[1].1);
                        write_calib_status("phase1",
                            "Aim the VR laser onto the GNOME arrow and hold still");
                    }
                    None => {
                        flog!("[forward] CALIB-START-FAILED: screen geometry unknown");
                        write_calib_status("failed", "screen geometry unknown");
                    }
                }
            }
            last_calibrate_req = calibrate_req;
        }
        let (ctl_ox, ctl_oy, ctl_hide, _ctl_calibrate) = ctl;

        // Hide-VR-cursor toggle (acts on transition): ask SteamVR to stop
        // drawing the laser splat over the overlays (HideLaserIntersection).
        // The desktop view is owned by SteamVR's dashboard, so whether a
        // non-owner client may set this flag is the open question — we log
        // the runtime's verdict per call instead of assuming either way.
        if ctl_hide != prev_hide_vr {
            prev_hide_vr = ctl_hide;
            if let Some(table) = overlay_table {
                let mut ok = 0usize;
                let mut first_err: Option<u32> = None;
                for &h in &overlay_handles {
                    let err = unsafe {
                        (table.SetOverlayFlag.unwrap())(
                            h,
                            openvr_sys::VROverlayFlags_HideLaserIntersection,
                            ctl_hide,
                        )
                    };
                    if err == 0 {
                        ok += 1;
                    } else if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                flog!("[forward] HIDE-VREURSOR={ctl_hide}: \
                       SetOverlayFlag(HideLaserIntersection) over {} handles \
                       → ok={ok} first_err={first_err:?} (12=PermissionDenied)",
                      overlay_handles.len());
            }
        }

        // Input this frame: the action API when available (packed into the
        // legacy ControllerState slots), the legacy state otherwise — and
        // the legacy state as a per-frame fallback when a single action
        // read comes back empty.
        let mut action_sample: Option<actions::ActionSample> = None;
        if let Some(ar) = action_reader.as_mut() {
            action_sample = ar.read();
        }
        let (ls, rs) = match &action_sample {
            Some(s) => (
                Some(actions::to_legacy_state(false, s)),
                Some(actions::to_legacy_state(true, s)),
            ),
            None => (
                left.and_then(|i| sys.controller_state(i)),
                right.and_then(|i| sys.controller_state(i)),
            ),
        };

        // Trigger-readability diagnostic: the moment the physical trigger
        // produces ANY signal (>0.1, well below the 0.55 click threshold),
        // log it (rate-limited) + track the session max. If the user pulls the
        // trigger and this never fires, the trigger action is not reaching the
        // API (binding/action problem); if it fires but no CLICK EDGE follows,
        // the pull is below threshold or the click chain downstream is at fault.
        if let Some(s) = &action_sample {
            let tr = s.trigger_r.abs().max(s.trigger_l.abs());
            if tr > max_trig_seen {
                max_trig_seen = tr;
            }
            if tr > 0.1 && now.duration_since(last_trig_log) >= Duration::from_millis(500) {
                last_trig_log = now;
                flog!("[forward] TRIGGER SEEN: r={:.2} l={:.2} (max so far {:.2}, click needs >0.55)",
                      s.trigger_r, s.trigger_l, max_trig_seen);
            }
        }

        // ---- controller roles: re-resolve every second (my code must not
        // trust a stale index — devices can appear/disappear mid-session;
        // a frozen read from a dead slot is how the 2026-12-10 sessions
        // looked, and re-resolution is my code's recovery path) ----
        if now.duration_since(last_role_check) >= Duration::from_secs(1) {
            last_role_check = now;
            let nl = sys.tracked_device_index_for_controller_role(TrackedControllerRole::LeftHand);
            let nr = sys.tracked_device_index_for_controller_role(TrackedControllerRole::RightHand);
            if nl != left || nr != right {
                // Log the device CLASS with the identity: the 2026-12-10
                // 16:41 session proved a one-shot query can pin the WRONG
                // devices (the real controllers were added to the runtime
                // 2 s after startup; the code kept reading stale slots all
                // session). The class makes the journal prove what is read.
                let cls = |i: Option<TrackedDeviceIndex>| -> &'static str {
                    match i.map(|i| sys.tracked_device_class(i)) {
                        Some(TrackedDeviceClass::Controller) => "controller",
                        Some(TrackedDeviceClass::HMD) => "hmd",
                        Some(TrackedDeviceClass::GenericTracker) => "tracker",
                        Some(TrackedDeviceClass::TrackingReference) => "tracking-ref",
                        Some(TrackedDeviceClass::DisplayRedirect) => "display",
                        Some(TrackedDeviceClass::Invalid) => "invalid",
                        None => "none",
                    }
                };
                flog!("[forward] controller roles re-resolved: \
                       left {left:?}({}) -> {nl:?}({}), right {right:?}({}) -> {nr:?}({})",
                      cls(left), cls(nl), cls(right), cls(nr));
                left = nl;
                right = nr;
                // Device identity changed → the one-shot action-source
                // restrictors from ActionReader::new now point at a dead
                // slot; re-resolve them or EVERY action read (trigger/stick/
                // click) returns exactly 0.00 for the rest of the session
                // while pose keeps working — the 2026-12-11 00:30 "cursor
                // moves but can't click" session (controllers re-enumerated
                // right 2→3 / left 1→4; all action values read 0.00 for the
                // remaining ~6 min while the laser still tracked).
                if let Some(ar) = action_reader.as_mut() {
                    match ar.refresh_sources() {
                        Ok(()) => flog!(
                            "[forward] ACTION-SRC REFRESHED after device index \
                             change (left {left:?}, right {right:?}) — action \
                             reads now follow the controllers"),
                        Err(e) => flog!(
                            "[forward] ACTION-SRC refresh failed: {e} — action \
                             reads may stay 0.00 until the next index change"),
                    }
                }
            }
        }

        // ---- laser pointing: controller direction → absolute pointer ----
        // The single shared pointer is moved to where the laser points, so
        // clicks land there. Unusable controller pose → None → stick
        // fallback this frame. A momentarily invalid head pose no longer
        // stops the mapping (the yaw is latched inside LaserPointer — the
        // old same-frame requirement discarded valid controller input on
        // every one of the 163 study samples in the 2026-12-10 sessions).
        let mut laser_hit: Option<(f64, f64)> = None;
        // POINTING state for THIS frame (bug-1 gate, see the step_with_laser
        // call): true only while the laser's ray intersects the desktop view.
        // Reset every frame — a frame without a usable laser branch is
        // NOT-pointing, so the stick stays suppressed (safe default: the
        // physical mouse is never contested by a stray stick).
        let mut pointing_now = false;

        // ---- calibration phase (interactive two-anchor) ----
        // While active, the GNOME arrow is parked at each anchor in turn and
        // the user lands the VR laser on it; XSECT samples over all overlays
        // identify the desktop handle and fit the UV→screen affine. Normal
        // laser driving is paused (laser_hit stays None → no abs from the
        // cone); the park `abs` is sent directly.
        if calib_runner.is_some() {
            // The XSECT ray origin is the controller's ABSOLUTE position, which
            // is only reliable when tracking is Running_OK. In fallback-rotation-
            // only / out-of-range the position is estimated → the ray misses the
            // desktop → garbage UVs → the fit is rejected (2026-12-11), even
            // though the user had the splat perfectly on the arrow. So: sample
            // ONLY from a reliable pose, and surface the tracking state live so
            // the user knows why an anchor is not acquiring.
            let (ray, trusted, trk) = controller_ray_for_calib(&sys, right);
            let hits: Vec<(u64, (f64, f64))> = match (overlay_table, ray.as_ref()) {
                (Some(table), Some(ray)) if trusted => overlay_handles
                    .iter()
                    .filter_map(|&h| xsect_uv(table, h, ray).map(|uv| (h, uv)))
                    .collect(),
                _ => Vec::new(),
            };
            calib_total_frames += 1;
            if trusted {
                calib_trusted_frames += 1;
            }
            // Live tracking feedback (throttled ~700 ms): the app polls
            // calibration-status.json, so an untracked anchor must SAY so instead
            // of silently collecting nothing and failing later with "hold steadier".
            if now.duration_since(last_calib_status) >= Duration::from_millis(700) {
                last_calib_status = now;
                let phase = calib_runner.as_ref().map(|r| r.phase()).unwrap_or(0);
                let detail = if trusted {
                    format!("Anchor {}: hold the laser on the GNOME arrow — tracking OK",
                            phase + 1)
                } else {
                    format!("Anchor {}: tracking {trk} — hold the controller IN the play \
                             space (in view), then on the arrow", phase + 1)
                };
                write_calib_status("sampling", &detail);
            }
            let step = {
                let runner = calib_runner.as_mut().unwrap();
                runner.feed(&hits, now)
            };
            match step {
                calibration::CalibStep::Park(_phase, x, y) => {
                    let cmd = format!("abs {x:.1} {y:.1}");
                    if let Err(e) = bridge.send(&cmd) {
                        flog!("[forward] CALIB park send failed: {e}");
                    }
                    flog!("[forward] CALIB-PARK anchor {} → ({x:.0},{y:.0}): \
                           aim the VR laser onto the GNOME arrow and HOLD STILL",
                          _phase + 1);
                }
                calibration::CalibStep::Sampling => {}
                calibration::CalibStep::Complete(result) => {
                    // Capture the anchor diagnostics + tracking quality BEFORE
                    // dropping the runner: the calibration's own XSECT hits are
                    // logged nowhere else, and without these neither a "no plausible
                    // fit" nor a success can be traced to the UV data + tracking
                    // state that produced it (2026-12-11).
                    let diag = calib_runner.as_ref()
                        .map(|r| r.diagnostics())
                        .unwrap_or_default();
                    let trk_pct = if calib_total_frames > 0 {
                        100 * calib_trusted_frames / calib_total_frames
                    } else {
                        0
                    };
                    calib_runner = None;
                    match result {
                        Some((handle, affine)) => {
                            let (sw, sh) = screen.unwrap_or((0.0, 0.0));
                            let stored = calibration::StoredCalibration::from_fit(
                                &affine, handle, sw, sh);
                            flog!("[forward] CALIB-DONE: desktop handle={handle} \
                                  sx={:.1} sy={:.1} tx={:.1} ty={:.1} — XSECT now \
                                  drives the pointer (pointing gate: only \
                                  desktop-view hits)",
                                  affine.sx, affine.sy, affine.tx, affine.ty);
                            flog!("[forward] CALIB-DIAG: {diag} | trusted-pose \
                                  {}/{} frames ({}%)",
                                  calib_trusted_frames, calib_total_frames, trk_pct);
                            save_calibration(&stored);
                            // in-memory `calib` intentionally NOT cached: the pointer maps XSECT UV through the IDENTITY map (screen = UV·(W,H)), which the overlay geometry proves correct — a fitted affine is persisted for reference but never drives the pointer.
                            desktop_handle = Some(handle);
                            write_calib_status("done",
                                &format!("desktop handle {handle} — cursors aligned"));
                        }
                        None => {
                            // A low trusted-pose fraction means the cause was
                            // TRACKING (the ray origin was garbage), not the user's
                            // aim — say so instead of the misleading "hold steadier".
                            let (msg, status) = if trk_pct < 50 {
                                ( format!("no plausible fit — tracking was unreliable \
                                          ({}% of frames OK); hold the controller IN the \
                                          play space and retry", trk_pct),
                                  format!("tracking unreliable ({}% OK) — hold the \
                                          controller in the play space and retry", trk_pct) )
                            } else {
                                ( "no plausible fit — hold the laser steadier on the \
                                  arrow and retry".to_string(),
                                  "no plausible fit — retry, holding steadier".to_string() )
                            };
                            flog!("[forward] CALIB-FAILED: {msg}");
                            flog!("[forward] CALIB-DIAG: {diag} | trusted-pose \
                                  {}/{} frames ({}%)",
                                  calib_trusted_frames, calib_total_frames, trk_pct);
                            write_calib_status("failed", &status);
                        }
                    }
                }
            }
        } else if laser_active {
            let (sw, sh) = screen.unwrap();
            let poses = sys.device_to_absolute_tracking_pose(
                TrackingUniverseOrigin::Standing, 0.0);
            let hmd_pose = poses.first();
            let ctl_pose = right.and_then(|ri| poses.get(ri.0 as usize));
            trk_h = hmd_pose.map(trk_short).unwrap_or("n/a");
            trk_r = ctl_pose.map(trk_short).unwrap_or("n/a");
            // usable = valid pose AND orientation-bearing tracking result:
            // OK, or fallback-rotation-only (see laser_pose_usable — the
            // direction-only mapping never uses the position, and the
            // driver's fallback keeps a live IMU orientation)
            let ctl_ok = ctl_pose.map(laser_pose_usable).unwrap_or(false);
            // XSECT needs the controller's absolute POSITION (the ray origin),
            // which is only reliable when tracking is Running_OK. The cone
            // below is direction-only and tolerates fallback-rotation-only, but
            // a fallback/out-of-range POSITION would make the XSECT ray hit the
            // desktop at a garbage UV → the cursor jumps. So XSECT is gated on
            // OK tracking and falls back to the (robust) cone otherwise.
            // 2026-12-11: tracking was OK only ~46% of the session; without
            // this gate the calibrated pointer would be garbage the rest.
            let ctl_trusted = ctl_pose
                .map(|p| {
                    p.pose_is_valid()
                        && tracking_reliable_for_xsect(p.0.eTrackingResult as isize)
                })
                .unwrap_or(false);
            if let Some(cp) = ctl_pose.filter(|_| ctl_ok) {
                ctl_watch.note_usable();
                // bug B (2026-12-12): the pose-gated invalid_streak
                // increment (in the else branch below) only ever went UP —
                // the beat logged a frozen "invalid×883" for the rest of a
                // session while trk=R:OK (2026-12-11 22:06→22:11). A usable
                // pose ends the streak.
                laser_ptr.note_pose_usable();
                let cm = cp.device_to_absolute_tracking();
                // (2026-12-11: the old byte-identical "frozen pose" detector
                // lived here. It was log-only despite claiming to hold output
                // idle, and its premise is unsound — measured from the study
                // logs, a HELD controller's pose reads 0.0 mm delta for >=5%
                // of samples (OpenVR holds/interpolates a steady hand), so
                // pose-freeze cannot tell held from put down. Put-down is
                // handled by the POINTING GATE below + the stick/scroll gate
                // at the step_with_laser call, which use the reliable signal:
                // is the ray on the virtual screen.)
                // POINTING GATE + LIVE DESKTOP (2026-12-11): the laser counts as
                // "pointing" ONLY while its ray intersects the desktop view — the
                // virtual screen. A hit IS the pointer's destination, mapped by
                // IDENTITY: the desktop overlay's own geometry (measured from the
                // session's XSECT hits — a 1.28 m × 0.74 m plane, aspect 1.722 ≈
                // the screen's 1.778) proves it is a faithful 1:1 virtual
                // monitor, so UV IS the normalized screen coordinate:
                //     screen = UV · (W, H)
                // No two-point calibration: it tried to measure what the geometry
                // already gives, and its anchors were unverifiable (the splat was
                // never confirmed on the parked arrow). A miss means NOT pointing
                // (looking away, controller down, no session) → send NOTHING; the
                // physical mouse keeps the pointer uncontested.
                //
                // `desktop_handle` is resolved LIVE by the XSECT probe below (the
                // dominant hit surface), never pinned to a stale calibration file.
                //
                // The cone mapping (forward::laser) is NEVER used to drive the
                // pointer: it fabricates a screen position from raw controller
                // direction even when the laser is nowhere near the screen — that
                // is what dragged the mouse with no VR runtime running.
                let xsect_raw = if ctl_trusted {
                    match (overlay_table, desktop_handle) {
                        (Some(table), Some(dh)) => {
                            let (dx, dy, dz) = laser::aim_forward(cm);
                            let ray = ((cm[0][3], cm[1][3], cm[2][3]), (dx, dy, dz));
                            xsect_uv(table, dh, &ray)
                                .map(|uv| (uv.0 * sw, uv.1 * sh))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                laser_hit = match xsect_raw {
                    Some(raw) => {
                        laser_ptr.step_calls += 1;
                        laser_ptr
                            .feed_raw(raw, &laser_cfg)
                            .map(|(x, y)| offset_clamp(x, y, ctl_ox, ctl_oy, sw, sh))
                    }
                    // Ray is NOT on the virtual screen → not pointing at all →
                    // release: no abs this frame, and forget the smoothing so a
                    // re-acquire SNAPS to the new hit instead of gliding from a
                    // stale position.
                    None => {
                        laser_ptr.release();
                        None
                    }
                };
                // POINTING state (user rule, 2026-12-11): the ray is on the
                // virtual screen → pointing; anywhere else → not pointing at
                // all. EVERY re-assert path below (offset-change re-emit,
                // drift servo) is gated on this — a released laser must never
                // move the pointer, or the physical mouse is contested.
                // Hoisted to `pointing_now` (per-frame) so the stick/scroll
                // gate at the step_with_laser call sees it too (bug 1).
                pointing_now = xsect_raw.is_some();
                let pointing = pointing_now;
                // Offset dial-in changed → force an immediate re-emit so the
                // arrow responds in real time. Without this the deadband would
                // suppress the `abs` while the hand is still and the offset
                // change would be invisible until the controller moved (the
                // deadband references the pre-offset position, so a still hand
                // never re-sends). force_emit refreshes last_sent, so the next
                // frame's deadband is consistent. Only while pointing: a
                // released laser has nothing to re-emit (and force_emit on a
                // released pointer returns None by construction).
                if (ctl_ox, ctl_oy) != prev_offset {
                    prev_offset = (ctl_ox, ctl_oy);
                    if pointing {
                        if let Some(s) = laser_ptr.force_emit() {
                            let (cx, cy) = offset_clamp(s.0, s.1, ctl_ox, ctl_oy, sw, sh);
                            laser_hit = Some((cx, cy));
                            flog!("[forward] OFFSET-CHANGE → ({ctl_ox:.1},{ctl_oy:.1}): \
                                   forced abs ({cx:.0},{cy:.0}) — arrow stepped in real time");
                        }
                    }
                }
                // ---- drift servo: keep the cursor locked to the laser ----
                // Runs ONLY while POINTING at the virtual screen. When the ray
                // leaves the screen the laser is released, so the servo must
                // stand down too — otherwise it would keep re-asserting a stale
                // target the user is no longer pointing at.
                if pointing {
                    // Track the final laser position (post offset+clamp). On
                    // deadband frames laser_hit is None but the cursor should
                    // still be there, so the last target persists.
                    if let Some(t) = laser_hit {
                        drift_target = Some(t);
                    }
                    if let Some(target) = drift_target {
                        // Hand-motion gate: a moving target means the hand is
                        // moving — never treat that as drift.
                        let moved = match drift_prev_target {
                            Some((lx, ly)) => (target.0 - lx).hypot(target.1 - ly) > 2.0,
                            None => true,
                        };
                        if moved {
                            drift_still_since = Some(now);
                        }
                        drift_prev_target = Some(target);
                        let settled = drift_still_since
                            .map(|s| now.duration_since(s) >= DRIFT_SETTLE)
                            .unwrap_or(false);
                        if settled
                            && !drift_probe_pending
                            && now.duration_since(drift_last_req) >= DRIFT_INTERVAL
                        {
                            let _ = drift_req_tx.send(());
                            drift_probe_pending = true;
                            drift_req_target = Some(target);
                            drift_last_req = now;
                        }
                    }
                } else {
                    // Released (ray off the virtual screen): drop the lock state
                    // so the next pointing session starts fresh.
                    drift_target = None;
                    drift_prev_target = None;
                    drift_still_since = None;
                }
                // Drain a drift probe result: if the cursor has drifted from
                // where the laser points, re-assert the laser position through
                // the SAME offset+clamp path as the manual dial-in, so the
                // monitor edge stays the only boundary (area never restricted).
                if drift_probe_pending {
                    if let Ok(res) = drift_res_rx.try_recv() {
                        drift_probe_pending = false;
                        let _ = drift_req_target.take();
                        // Only correct while the hand is STILL settled now: if
                        // it started moving after the probe was requested, the
                        // readback is stale (the cursor is chasing a moving
                        // target, not drifting) — skip, never fight the hand.
                        let settled_now = drift_still_since
                            .map(|s| now.duration_since(s) >= DRIFT_SETTLE)
                            .unwrap_or(false);
                        // …and only while still POINTING (a probe requested just
                        // before the ray left the screen must not re-assert it).
                        if pointing {
                            if let (Some(p), Some(target)) = (res, drift_target) {
                                let dist = (p.0 - target.0).hypot(p.1 - target.1);
                                if settled_now && dist > DRIFT_PX {
                                    if let Some(s) = laser_ptr.force_emit() {
                                        let (cx, cy) =
                                            offset_clamp(s.0, s.1, ctl_ox, ctl_oy, sw, sh);
                                        laser_hit = Some((cx, cy));
                                        drift_corrections += 1;
                                        flog!("[forward] DRIFT-CORRECTED #{}: cursor \
                                              ({:.0},{:.0}) was {:.0}px from the laser \
                                              ({:.0},{:.0}) — re-asserted (offset+clamp)",
                                              drift_corrections, p.0, p.1, dist, cx, cy);
                                    }
                                }
                            }
                        }
                    }
                }
            } else {
                laser_ptr.invalid_streak += 1;
                if ctl_watch.note_unusable(now) {
                    flog!("[forward] WARNING: no usable right-controller pose for 10 s \
                           (valid={}, trk={}) — laser idle. My code state: roles re-resolve \
                           every second, head yaw is latched, and the mapping activates \
                           automatically on the first usable pose.",
                          ctl_pose.map(|p| p.pose_is_valid()).unwrap_or(false), trk_r);
                    ctl_watch.mark_warned();
                }
            }
            laser_ptr.reset_smoothing();
        }

        // ---- study logging (observational only; rate-limited so an event
        // flood can never contribute to log backpressure) ----
        loop {
            // Event source: raw pump when available (reads the 539 payload),
            // else the crate's typed pump. Exactly one runs per iteration —
            // they share the runtime's global event queue.
            let ev: EventInfo = match raw_poll {
                Some(poll) => {
                    let mut raw = std::mem::MaybeUninit::uninit();
                    if !unsafe { poll(raw.as_mut_ptr(), std::mem::size_of::<openvr_sys::VREvent_t>() as u32) } {
                        break;
                    }
                    let raw = unsafe { raw.assume_init() };
                    // OverlayCreated (539) carries the new overlay's handle —
                    // the crate drops this payload, so read it here. This is
                    // how the desktop view's handle is captured even if it
                    // never receives laser focus.
                    if raw.eventType == openvr_sys::EVREventType_VREvent_OverlayCreated as u32 {
                        let h = unsafe { raw.data.overlay.overlayHandle };
                        if h != 0 && !overlay_handles.contains(&h) {
                            overlay_handles.push(h);
                            flog!("[forward] OVERLAY SEEN: handle={h} (created/539) — added to geometry probe");
                        }
                    }
                    EventInfo::from(raw)
                }
                None => match sys.poll_next_event() {
                    Some(ev) => ev,
                    None => break,
                },
            };
            // ---- runtime shutdown (bug A fix, 2026-12-12) ----
            // VREvent_Quit addressed to OUR pid: the runtime is shutting
            // down. Ignoring it = SIGKILL at the ~6 s grace (proven ×3).
            // Acknowledge (OpenVR's sanctioned "I'm exiting" signal — it
            // extends the kill timeout) and leave with the dedicated code
            // the daemon doesn't count as a failure. Control flow, not
            // observation: runs before any study filter/limiter.
            if let Some(forced) = runtime_quit_for_us(&ev.event) {
                flog!("[forward] VREvent_Quit (forced={forced}) — SteamVR is shutting \
                       down: acknowledging and exiting cleanly (code {EXIT_RUNTIME_QUIT}, \
                       not a SIGKILL)");
                sys.acknowledge_quit_exiting();
                runtime_quit = true;
                break;
            }
            // Collect overlay handles regardless of the study filter/limiter
            // (the geometry probe needs every one).
            if let Event::OverlayFocusChanged(ov) = &ev.event {
                if !overlay_handles.contains(&ov.overlay_handle) {
                    overlay_handles.push(ov.overlay_handle);
                    flog!("[forward] OVERLAY SEEN: handle={} — added to geometry probe",
                          ov.overlay_handle);
                }
            }
            // filter first, rate-limit second: the limiter's 20/s budget must
            // never be consumed by noise (see study_keep).
            if study_keep(&ev) && ev_lim.allow() {
                study_event(study_t0.elapsed().as_millis() as u64, &ev);
            }
        }
        if runtime_quit {
            break; // leave the frame loop — the clean-exit path below runs
        }

        // Laser-intersection probe — the "find the arrow's location" route.
        // Feed the right controller's laser ray to ComputeOverlayIntersection
        // for every collected overlay handle and log where it lands (UV). The
        // desktop view's UVs ARE the laser's true aim position: if they track
        // the aim, the GNOME pointer can be placed there exactly (no cone
        // guess, no calibration). Safe by construction — the result struct is
        // POD floats and eOrigin is a c_uint INPUT, never the no-repr enum
        // the old get_transform_absolute probe wrote through (that was the
        // 2026-12-10 SIGSEGV). Active whenever the FnTable + a controller
        // pose are available; the journal is the answer either way.
        if overlay_table.is_some()
            && !overlay_handles.is_empty()
            && overlay_probe_at.elapsed() >= Duration::from_secs(2)
        {
            overlay_probe_at = Instant::now();
            // Rebuild the laser ray from the live right-controller pose
            // (Standing space — the same origin the laser mapping uses).
            let poses = sys.device_to_absolute_tracking_pose(
                TrackingUniverseOrigin::Standing, 0.0);
            let ray = right
                .and_then(|ri| poses.get(ri.0 as usize))
                .filter(|p| p.pose_is_valid())
                .map(|p| {
                    let cm = p.device_to_absolute_tracking();
                    let (dx, dy, dz) = laser::aim_forward(cm);
                    ((cm[0][3], cm[1][3], cm[2][3]), (dx, dy, dz))
                });
            if let (Some(table), Some(((ox, oy, oz), (dx, dy, dz)))) =
                (overlay_table, ray)
            {
                let mut params = openvr_sys::VROverlayIntersectionParams_t {
                    vSource: openvr_sys::HmdVector3_t { v: [ox, oy, oz] },
                    vDirection: openvr_sys::HmdVector3_t { v: [dx, dy, dz] },
                    eOrigin:
                        openvr_sys::ETrackingUniverseOrigin_TrackingUniverseStanding,
                };
                let mut hits = 0usize;
                for &h in &overlay_handles {
                    let mut results = openvr_sys::VROverlayIntersectionResults_t {
                        vPoint: openvr_sys::HmdVector3_t { v: [0.0; 3] },
                        vNormal: openvr_sys::HmdVector3_t { v: [0.0; 3] },
                        vUVs: openvr_sys::HmdVector2_t { v: [0.0; 2] },
                        fDistance: 0.0,
                    };
                    let hit = unsafe {
                        (table.ComputeOverlayIntersection.unwrap())(
                            h, &mut params, &mut results)
                    };
                    if hit {
                        hits += 1;
                        *overlay_hits.entry(h).or_insert(0) += 1;
                        *overlay_dsum.entry(h).or_insert(0.0) += results.fDistance as f64;
                        overlay_last_hit.insert(h, now);
                        flog!("[forward] XSECT: handle={h} \
                               UV=({:.4},{:.4}) dist={:.2}m \
                               point=({:.2},{:.2},{:.2})",
                              results.vUVs.v[0], results.vUVs.v[1],
                              results.fDistance,
                              results.vPoint.v[0], results.vPoint.v[1],
                              results.vPoint.v[2]);
                    }
                }
                if hits == 0 {
                    flog!("[forward] XSECT: {} handles probed, no intersection \
                           (aim the controller at the desktop view)",
                          overlay_handles.len());
                }
                // LIVE DESKTOP RESOLUTION (bug-2 policy): the most-hit overlay
                // is the desktop CANDIDATE, but being dominant is not enough to
                // BE the desktop view. Publish only when it is plausibly the
                // desktop: >= MIN_DESKTOP_HITS hits, mean hit distance inside
                // the desktop band (0.5-2.5 m; the desktop measured 0.7-1.1 m
                // in every session — the 16:29 wrong surface was 3.1-4.9 m and
                // stole the pointer for the rest of the session), and either no
                // incumbent, a stale incumbent (overlay recreated), or the
                // candidate out-hits the incumbent by SWITCH_MARGIN (session 1
                // published on 5 hits then silently switched 5.5 min later; a
                // menu panel must not steal an established desktop).
                if let Some(dh) = dominant_overlay(&overlay_hits) {
                    let cand_hits = overlay_hits[&dh];
                    let cand_dist = overlay_dsum.get(&dh)
                        .map(|s| s / cand_hits as f64).unwrap_or(0.0);
                    let (inc_hits, inc_stale) = match desktop_handle {
                        Some(inc) => {
                            let n = overlay_hits.get(&inc).copied().unwrap_or(0);
                            let stale = overlay_last_hit.get(&inc)
                                .map(|t| now.duration_since(*t) >= INCUMBENT_STALE)
                                .unwrap_or(true);
                            (n, stale)
                        }
                        None => (0, false),
                    };
                    // Hysteresis state: a handle already in dist_blocked_logged
                    // has been blocked at the band edge before, so it must now
                    // clear DESKTOP_DIST_RECOVER (not just MAX) to resolve.
                    let ever_blocked = dist_blocked_logged.contains(&dh);
                    if desktop_publish_ok(cand_hits, cand_dist, inc_hits,
                                          inc_stale, ever_blocked) {
                        if desktop_handle != Some(dh) {
                            let verb = if inc_hits == 0 { "RESOLVED" } else { "SWITCHED" };
                            flog!("[forward] DESKTOP-{verb}: handle={dh} \
                                   ({cand_hits} hits, mean dist {cand_dist:.3} m; \
                                   incumbent {inc_hits} hits{}) — pointer drives \
                                   from the LIVE desktop (identity map)",
                                  if inc_stale && inc_hits > 0 { ", stale" } else { "" });
                            desktop_handle = Some(dh);
                        }
                    } else if cand_dist > DESKTOP_DIST_MAX && dist_blocked_logged.insert(dh) {
                        flog!("[forward] DESKTOP-BLOCKED: handle={dh} is the dominant \
                               overlay ({cand_hits} hits) but its mean distance \
                               ({cand_dist:.3} m) is above the desktop band max \
                               ({DESKTOP_DIST_MAX} m) — that is not the desktop view; \
                               it must come within {DESKTOP_DIST_RECOVER} m to resolve \
                               (hysteresis), so the pointer stays idle (safe, mouse \
                               uncontested) until the real desktop is hit");
                    }
                }
            }
        }
        if now.duration_since(last_pose_log) >= Duration::from_millis(200) {
            last_pose_log = now;
            study_poses(&sys, left, right, study_t0.elapsed().as_millis() as u64,
                        laser_hit);
        }

        if ls.is_none() && rs.is_none() && !warned_no_state {
            flog!("[forward] WARNING: controller_state() is None for both hands — the \
                       legacy view may not be populated. Check `vr-forward probe`; \
                       continuing to try...");
            warned_no_state = true;
        }

        // Action-path diagnostics (journal): the first sample proves the
        // plumbing; a persistent None means the bindings did not apply.
        if action_reader.is_some() {
            match &action_sample {
                Some(s) => {
                    action_none_streak = 0;
                    if !first_sample_logged {
                        flog!("[forward] action API live — first sample: trig=({:.2},{:.2}) \
                                  ptr=({:.2},{:.2}) scr=({:.2},{:.2}) click={}/{}",
                                 s.trigger_r, s.trigger_l, s.pointer.x, s.pointer.y,
                                 s.scroll.x, s.scroll.y, s.click_r, s.click_l);
                        first_sample_logged = true;
                    }
                    if !input_confirmed && actions::sample_active(s) {
                        flog!("[forward] INPUT CONFIRMED — physical controller input is \
                                  flowing through the action API");
                        input_confirmed = true;
                    }
                    // Frozen-value detector (2026-12-10: with the
                    // controllers unconnected the actions sat at constant
                    // defaults — ptr=(0.00,0.02) — and INPUT CONFIRMED
                    // fired on stale data).
                    let same = last_sample.map_or(false, |p| actions::sample_identical(s, &p));
                    if same {
                        if stuck_since.is_none() {
                            stuck_since = Some(now);
                        }
                        if !warned_stuck
                            && stuck_since.map(|t| now.duration_since(t) >= Duration::from_secs(20)) == Some(true)
                            && actions::sample_active(s)
                        {
                            flog!("[forward] WARNING: action values unchanged for 20 s \
                                       while active — the read path is likely returning \
                                       defaults (no live input source: are the controllers \
                                       connected and awake?)");
                            warned_stuck = true;
                        }
                    } else {
                        stuck_since = None;
                        last_sample = Some(*s);
                    }
                }
                None => {
                    action_none_streak += 1;
                    if action_none_streak >= 50 && !warned_action_none {
                        flog!("[forward] WARNING: action read() returned no data for ~5 s — \
                                   the manifest/binding may not have loaded (check the SteamVR \
                                   log for 'Workshop' binding loads for this app)");
                        warned_action_none = true;
                    }
                }
            }
        }

        // 1) drain the pending queue first (FIFO; stop at the first still-
        //    not-ready reply so newer commands cannot overtake older ones)
        while let Some((pcmd, enq)) = pending.front().cloned() {
            if now.duration_since(enq) > pending_ttl {
                pending.pop_front();
                flog!("[forward] pending '{pcmd}' expired after {pending_ttl:?} — dropped");
                continue;
            }
            match bridge.send(&pcmd) {
                Ok(r) if r.starts_with("OK") => {
                    pending.pop_front();
                    not_ready = false;
                    ncmd += 1;
                    if verbose {
                        flog!("[forward] -> {pcmd} = {r} (pending retry)");
                    }
                }
                Ok(r) if r.contains("not ready") => break, // session still paused
                Ok(r) => {
                    pending.pop_front();
                    flog!("[forward] bridge replied '{r}' to pending '{pcmd}'");
                }
                Err(e) => {
                    flog!("[forward] bridge send failed: {e}; exiting");
                    std::process::exit(1);
                }
            }
        }

        // 2) map this frame and send (buffering state-critical commands
        //    while the session is paused)
        //
        // BUG-1 GATE (2026-12-11): the stick pointer + scroll used to run
        // UNCONDITIONALLY whenever the laser produced no hit — so a put-down
        // controller's drifting stick (or a stick pressed by the controller
        // resting on a desk) emitted `rel` + `scroll` forever and fought the
        // physical mouse (the 16:07-16:09 storm: +1743 cmds with the laser
        // invalid, pointer flung to the screen corners, 80 s of scroll).
        // Pose-freeze detection was considered and REJECTED: measured from the
        // study logs, a held controller's pose goes to 0.0 mm delta for >=5%
        // of samples (OpenVR holds/interpolates a steady hand), so "pose
        // didn't move" cannot distinguish held from put down. The reliable
        // signal is the pointing gate itself:
        //   * laser mode OFF / no screen → stick works exactly as before
        //     (that is what stick mode IS);
        //   * laser mode ON, NOT pointing (ray off the virtual screen =
        //     controller down / headset off / tracking lost) → an IDLE state
        //     is passed for both hands: the drifting stick emits NOTHING (the
        //     desktop mouse is uncontested) and any held trigger/key is
        //     RELEASED by the idle frame's edge logic, never stuck;
        //   * laser mode ON, pointing → the laser's `abs` owns the pointer;
        //     the RIGHT stick is replaced by idle (so a deadband frame — still
        //     hand — cannot let a drifting stick creep the pointer off the
        //     laser), while the LEFT stick still scrolls (aim + scroll is the
        //     intended combination).
        let idle_l = idle();
        let idle_r = idle();
        // While POINTING in laser mode the laser's `abs` owns the pointer, so
        // the right STICK must not creep it on deadband frames (still hand) —
        // but the right TRIGGER (click) and buttons MUST stay live: the user
        // has to be able to click while aiming. So zero only the stick axes
        // (axis[0]) of the right hand, leaving the trigger (axis[1]) + buttons
        // intact. (axis layout: to_legacy_state packs stick=axis[0],
        // trigger=axis[1].x, grip-click=button bit 2.)
        let rs_no_stick = match rs {
            Some(r) => ControllerState {
                packet_num: r.packet_num,
                button_pressed: r.button_pressed,
                button_touched: r.button_touched,
                axis: [axis(0.0, 0.0), r.axis[1], r.axis[2], r.axis[3], r.axis[4]],
            },
            None => idle(),
        };
        let (ls_in, rs_in) = if !laser_active {
            (ls.as_ref(), rs.as_ref()) // stick mode: fully live (no regression)
        } else if !pointing_now {
            // not pointing (put down / tracking lost / ray off screen): BOTH
            // hands idle — the drifting stick emits NOTHING (desktop mouse
            // uncontested) and any held trigger/key is RELEASED, never stuck.
            (Some(&idle_l), Some(&idle_r))
        } else {
            // pointing: laser owns the pointer; right stick zeroed (no creep),
            // trigger/buttons live; left stick still scrolls (aim + scroll).
            (ls.as_ref(), Some(&rs_no_stick))
        };
        for c in fwd.step_with_laser(ls_in, rs_in, now, dt, laser_hit) {
            // Click-edge observability (2026-12-10 19:00 session: the user
            // pressed the click button; the 5 s beats could not show whether
            // the press reached the forwarder, or where the pointer was at
            // that instant). Report the position the pointer is ACTUALLY at
            // as far as my code knows: the last abs SENT (post-EMA,
            // post-deadband) plus its age. NOT the per-frame `laser_hit`,
            // which is None on deadband frames (a still hand) — that would
            // misreport a valid click as "invalid". The age makes a
            // stale-position click instantly visible: `age=39.2s` = the click
            // landed where the pointer was 39 s ago.
            if c.starts_with("button") || c.starts_with("click") {
                let pos = match laser_ptr.last_sent {
                    Some((x, y)) => match laser_ptr.last_sent_at {
                        Some(at) => format!("sent=({x:.0},{y:.0}) age={:.1}s",
                                            at.elapsed().as_secs_f64()),
                        None => format!("sent=({x:.0},{y:.0})"),
                    },
                    None => "never-sent (laser never produced a position)".to_string(),
                };
                flog!("[forward] CLICK EDGE: '{c}' {pos}");
            }
            // state-critical: a dropped click loses input; a dropped key
            // down/up or button down/up can STICK state in Mutter
            let critical = c.starts_with("click") || c.starts_with("key")
                || c.starts_with("button");
            // pipeline counters (audit doc): pointer movement commands
            // serialized this frame / transmitted with an OK reply
            let is_motion = c.starts_with("abs") || c.starts_with("rel");
            if is_motion {
                cnt_ser += 1;
            }
            if not_ready {
                if critical {
                    if pending.len() >= pending_cap {
                        let old = pending.pop_front();
                        flog!("[forward] pending overflow — dropped oldest \
                                   '{:?}'", old.map(|(s, _)| s));
                    }
                    pending.push_back((c, now));
                } else {
                    suppressed += 1; // stale motion/scroll: drop, never replay
                }
                continue;
            }
            match bridge.send(&c) {
                Ok(r) => {
                    ncmd += 1;
                    if is_motion && r.starts_with("OK") {
                        cnt_sent += 1;
                    }
                    if verbose {
                        flog!("[forward] -> {c} = {r}");
                    }
                    if r.contains("not ready") {
                        if !not_ready {
                            flog!("[forward] session not ready ({r}) — buffering \
                                       state-critical commands");
                        }
                        not_ready = true;
                        if critical && pending.len() < pending_cap {
                            pending.push_back((c, now));
                        } else if !critical {
                            suppressed += 1;
                        }
                    } else if !r.starts_with("OK") {
                        flog!("[forward] bridge replied '{r}' to '{c}'");
                    }
                }
                Err(e) => {
                    flog!("[forward] bridge send failed: {e}; exiting");
                    std::process::exit(1);
                }
            }
        }

        // ---- bug-6 fix: release the virtual devices when VR goes idle ----
        // The pointing gate's idle state (laser mode on, ray off the virtual
        // screen) means this frame sent NOTHING — but the bridge's devices
        // would stay emulating, holding their last abs position over the
        // shared pointer while the physical mouse fights it (the 16:32
        // window: pointer pinned at x=0, cmds=0, dmov=0). `idle` tells the
        // bridge to stop emulating (held keys/buttons released first, per
        // the libei contract); it auto-resumes on the first VR command.
        // Re-sent every 5 s so a bridge restart can't leave them held.
        //
        // DO NOT debounce this against ray-edge grazes. When the ray crosses
        // the desktop edge the gate flips hit/miss at ~15 Hz and `idle` is
        // sent on every miss frame — the bridge logs a burst of
        // EMU_RELEASED/EMU_RESUMED. That churn is CORRECT and cheap: an
        // emulating-but-silent device HOLDS its last abs over the shared
        // pointer (bridge/src/eis.rs release_emulation), so holding `idle`
        // back for even ~200 ms would pin the pointer and contest the physical
        // mouse during the graze — exactly the bug-6 failure the release
        // exists to prevent, and a violation of "miss = mouse uncontested".
        // The 2026-12-13 22:20 graze (3 idles + 2 resumes in 2 s) tracked the
        // pointer smoothly; the churn is the price of an uncontested mouse.
        let want_idle = laser_active && !pointing_now;
        if !not_ready {
            if let Some(due) = idle_sig.poll(want_idle, now) {
                match bridge.send("idle") {
                    Ok(r) if r.starts_with("OK") => {
                        if due == IdleDue::First {
                            flog!("[forward] VR idle (not pointing) — sent 'idle': \
                                   bridge released virtual-device emulation; physical \
                                   mouse uncontested (auto-resumes on first VR command)");
                        }
                    }
                    Ok(r) if r.contains("not ready") => {
                        not_ready = true; // the pending path retries; idle re-sends in <=5 s
                    }
                    Ok(r) => flog!("[forward] bridge replied '{r}' to 'idle'"),
                    Err(e) => {
                        flog!("[forward] bridge send failed: {e}; exiting");
                        std::process::exit(1);
                    }
                }
            }
        }

        if last_beat.elapsed() >= Duration::from_secs(5) {
            // status poll every beat: screen-geometry retry (laser mode)
            // AND the daemon-side pipeline counters — motions received +
            // injected, and the last applied abs position
            let mut dmov = 0u64;
            let mut dabs = "-".to_string();
            if let Ok(r) = bridge.send("status") {
                if screen.is_none() && laser_wanted {
                    if let Some(s) = parse_screen(&r) {
                        screen = Some(s);
                        laser_active = true;
                        flog!("[forward] screen geometry acquired {}x{} — LASER mode \
                                  active (pointing gate: desktop-view hits only)",
                                  s.0 as u32, s.1 as u32);
                    }
                }
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&r) {
                    let m = v["stats"]["motions"].as_u64().unwrap_or(0);
                    if daemon_mov_init {
                        dmov = m.saturating_sub(daemon_mov);
                    }
                    daemon_mov = m;
                    daemon_mov_init = true;
                    if let Some(la) = v.get("last_abs").filter(|v| !v.is_null()) {
                        let x = la["x"].as_f64().unwrap_or(0.0);
                        let y = la["y"].as_f64().unwrap_or(0.0);
                        dabs = format!("({x:.0},{y:.0})");
                    }
                }
            }
            // commanded-vs-applied readback: take the previous probe's
            // result (non-blocking), then request the next one. got==dabs
            // proves the delivery layer applied our abs; a persistent
            // divergence is measured evidence of a clamping layer below the
            // daemon. (Physical mouse shares the pointer — if the user
            // moved it, got reflects the mouse.)
            let got = probe_res_rx
                .try_recv()
                .ok()
                .flatten()
                .map(|(x, y)| format!("({x:.0},{y:.0})"))
                .unwrap_or_else(|| "?".into());
            let _ = probe_req_tx.send(());
            let laser_desc = if !laser_wanted {
                "off".to_string()
            } else if !laser_active {
                "no-screen".to_string()
            } else {
                match laser_ptr.last_hit {
                    Some((x, y)) => format!("({x:.0},{y:.0})"),
                    // streak>0: consecutive frames WITHOUT a usable controller
                    // pose (bug B fix: a true streak now — resets on the first
                    // usable frame). streak==0 + no hit: the pose is fine, the
                    // ray simply is not on the virtual screen — "miss", not
                    // "invalid" (pre-fix the beat showed a frozen "invalid×883"
                    // while trk=R:OK — misleading by construction).
                    None if laser_ptr.invalid_streak > 0 => {
                        format!("invalid×{}", laser_ptr.invalid_streak)
                    }
                    None => "miss".to_string(),
                }
            };
            match &action_sample {
                Some(s) => flog!(
                    "[forward] {:>4}s cmds={ncmd} src=actions \
                     trig=({:.2},{:.2}) ptr=({:.2},{:.2}) scr=({:.2},{:.2}) \
                     click={}/{} pending={} suppressed={} evd={} laser={} \
                     trk=R:{} H:{} mov=hit:{}/step:{}/ser:{}/sent:{} dmov:{} dabs:{} got:{}",
                    last_beat.elapsed().as_secs(), s.trigger_r, s.trigger_l,
                    s.pointer.x, s.pointer.y, s.scroll.x, s.scroll.y,
                    s.click_r, s.click_l, pending.len(), suppressed, ev_lim.dropped,
                    laser_desc, trk_r, trk_h,
                    laser_ptr.hits, laser_ptr.step_calls, cnt_ser, cnt_sent,
                    dmov, dabs, got),
                None => {
                    let lp = ls.map(|s| s.packet_num).unwrap_or(0);
                    let rp = rs.map(|s| s.packet_num).unwrap_or(0);
                    flog!("[forward] {:>4}s cmds={ncmd} packets L={lp} R={rp} \
                              pending={} suppressed={} evd={} laser={} trk=R:{} H:{} \
                              mov=hit:{}/step:{}/ser:{}/sent:{} dmov:{} dabs:{} got:{}",
                             last_beat.elapsed().as_secs(), pending.len(), suppressed,
                             ev_lim.dropped, laser_desc, trk_r, trk_h,
                             laser_ptr.hits, laser_ptr.step_calls, cnt_ser, cnt_sent,
                             dmov, dabs, got);
                }
            }
            last_beat = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    // Only reachable via the runtime_quit break above: SteamVR asked us to
    // quit (VREvent_Quit). Flush the logger FIRST — process::exit kills the
    // logger thread instantly, mid-queue, and the quit line is the evidence
    // the fix worked — then leave with the dedicated code the daemon reads
    // as "runtime-driven exit, not a failure" (bridge/src/vrwatch.rs).
    // OpenVR state and the bridge socket are reclaimed by process exit; the
    // daemon releases the virtual devices on client disconnect and injects
    // up-events for anything still held.
    log::shutdown();
    std::process::exit(EXIT_RUNTIME_QUIT);
}

// ------------------------------------------------------------------- sim mode

fn axis(x: f32, y: f32) -> ControllerAxis {
    ControllerAxis { x, y }
}

/// Build a ControllerState from a button mask and up to 5 axes.
fn state(buttons: u64, axes: [(f32, f32); 5]) -> ControllerState {
    ControllerState {
        packet_num: 0,
        button_pressed: buttons,
        button_touched: 0,
        axis: [
            axis(axes[0].0, axes[0].1),
            axis(axes[1].0, axes[1].1),
            axis(axes[2].0, axes[2].1),
            axis(axes[3].0, axes[3].1),
            axis(axes[4].0, axes[4].1),
        ],
    }
}

fn idle() -> ControllerState {
    state(0, [(0.0, 0.0); 5])
}

/// `vr-forward sim` — feed scripted synthetic states through the same mapping
/// and send real commands to the bridge, printing each command + reply. This
/// exercises mapping → socket → EIS → app without a VR session.
pub fn run_sim() {
    let sock = bridge_socket();
    let mut bridge = match BridgeClient::connect(&sock) {
        Ok(b) => b,
        Err(e) => {
            flog!("sim: cannot connect to bridge {sock}: {e}");
            std::process::exit(1);
        }
    };
    let st = bridge.send("status").unwrap_or_default();
    if !st.contains("\"state\":\"ready\"") {
        flog!("sim: bridge not ready ({st})");
        std::process::exit(1);
    }

    // Script: (label, left state, right state). dt is fixed at 100 ms per
    // frame so the scroll rate-limit (90 ms) does not mask the scroll step.
    let mut rs_pull = idle();
    rs_pull.axis[1].x = 0.8; // R2 pulled past click_on (0.55)
    let mut rs_shallow = idle();
    rs_shallow.axis[1].x = 0.42; // quick tap's partial release: below click_off (0.45)
    let mut rs_released = idle();
    rs_released.axis[1].x = 0.1; // fully released
    let mut rs_right = idle();
    rs_right.axis[0] = axis(1.0, 0.0); // stick full right
    let mut rs_drag = idle();
    rs_drag.axis[1].x = 0.8;             // trigger held down
    rs_drag.axis[0] = axis(1.0, 0.0);    // stick deflected -> drag motions
    let mut rs_grip = idle();
    rs_grip.button_pressed = 1u64 << 2; // R1 grip press -> right-click
    let mut ls_pull = idle();
    ls_pull.axis[1].x = 0.8; // L2 pulled -> button down
    let mut ls_grip = idle();
    ls_grip.button_pressed = 1u64 << 2; // L1 grip press -> right-click
    let mut ls_down = idle();
    ls_down.axis[0] = axis(0.0, 0.8); // left stick down

    let script: Vec<(&str, ControllerState, ControllerState)> = vec![
        ("idle", idle(), idle()),
        ("right-stick -> pointer", idle(), rs_right),
        ("stick centered -> stop", idle(), idle()),
        ("R2 pulled -> button down", idle(), rs_pull),
        ("R2 held -> no repeat", idle(), rs_pull),
        ("R2 released -> button up (tap = click)", idle(), rs_released),
        ("double-tap: R2 pulled", idle(), rs_pull),
        ("double-tap: shallow release", idle(), rs_shallow),
        ("double-tap: R2 repulled", idle(), rs_pull),
        ("double-tap: released (app sees 2 clicks)", idle(), rs_released),
        ("drag: R2 held + stick deflected", idle(), rs_drag),
        ("drag: still held -> motions only", idle(), rs_drag),
        ("drag: trigger released", idle(), rs_right),
        ("R1 grip -> right-click", idle(), rs_grip),
        ("grip held -> no repeat", idle(), rs_grip),
        ("L2 pulled -> button down", ls_pull, idle()),
        ("L1 grip -> right-click", ls_grip, idle()),
        ("left-stick -> scroll", ls_down, idle()),
    ];

    let mut fwd = Forwarder::new(Config::default());
    let mut now = Instant::now();
    for (label, l, r) in script {
        now += Duration::from_millis(100);
        let cmds = fwd.step(Some(&l), Some(&r), now, Duration::from_millis(100));
        flog!("[sim] {label}:");
        if cmds.is_empty() {
            flog!("[sim]   (no commands — correct for this frame)");
        }
        for c in &cmds {
            match bridge.send(c) {
                Ok(resp) => flog!("[sim]   -> {c}  => {resp}"),
                Err(e) => flog!("[sim]   -> {c}  => SEND FAILED: {e}"),
            }
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    flog!("[sim] done.");
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- bug-6: VR-idle → bridge `idle` command lifecycle ----

    /// The put-down sequence: active → idle sends First exactly once, the
    /// resend window is quiet, the window elapses → Resend, leaving idle
    /// resets, and a later put-down logs as First again.
    #[test]
    fn idle_signal_first_resend_reset() {
        let mut sig = IdleSignal::default();
        let t0 = Instant::now();
        // active: nothing, ever
        assert_eq!(sig.poll(false, t0), None);
        assert_eq!(sig.poll(false, t0 + Duration::from_secs(60)), None);
        // transition into idle: First
        assert_eq!(sig.poll(true, t0 + Duration::from_secs(61)),
                   Some(IdleDue::First));
        // inside the resend window: quiet (the live loop runs at ~100 Hz —
        // this must NOT spam `idle` every frame)
        for k in 1..50 {
            assert_eq!(sig.poll(true, t0 + Duration::from_secs(61)
                                   + Duration::from_millis(100 * k)),
                       None, "resend fired early at +{}ms", 100 * k);
        }
        // window elapsed: quiet Resend
        assert_eq!(sig.poll(true, t0 + Duration::from_secs(66)),
                   Some(IdleDue::Resend));
        // and the next window is quiet again
        assert_eq!(sig.poll(true, t0 + Duration::from_secs(67)), None);
        // VR active again (pointing resumes): reset, nothing sent
        assert_eq!(sig.poll(false, t0 + Duration::from_secs(70)), None);
        // put down again later: First (not Resend) — the journal marker
        // pairs with the bridge's EMU_RELEASED line
        assert_eq!(sig.poll(true, t0 + Duration::from_secs(100)),
                   Some(IdleDue::First));
    }

    /// The gate expression itself: idle is wanted ONLY in laser mode with
    /// the ray off the virtual screen. Stick mode (laser off / no screen)
    /// must never release — that is what stick mode IS (bug-1 gate
    /// semantics, unchanged).
    #[test]
    fn want_idle_is_laser_active_and_not_pointing() {
        let want = |laser_active: bool, pointing_now: bool| {
            laser_active && !pointing_now
        };
        assert!(want(true, false));   // laser on, put down → release
        assert!(!want(true, true));   // laser on, pointing → devices stay
        assert!(!want(false, false)); // stick mode → never release
        assert!(!want(false, true));
    }

    /// Live desktop resolution: the dominant overlay (most XSECT hits) is the
    /// desktop view. Uses the REAL measured counts from the 2026-12-11 session
    /// (desktop 130 hits vs UI panels 3 and 1) so the test pins the exact
    /// signal the fix relies on.
    #[test]
    fn dominant_overlay_is_the_most_hit_surface() {
        let mut hits = std::collections::HashMap::new();
        hits.insert(90194313223u64, 130); // desktop view (measured)
        hits.insert(73014444035u64, 3);   // UI panel
        hits.insert(120259084302u64, 1);  // UI panel
        assert_eq!(dominant_overlay(&hits), Some(90194313223));
        // no hits yet -> nothing resolved (pointer stays idle, correctly)
        assert_eq!(dominant_overlay(&std::collections::HashMap::new()), None);
        // deterministic tie-break: smaller handle wins
        let mut tie = std::collections::HashMap::new();
        tie.insert(200u64, 5);
        tie.insert(100u64, 5);
        assert_eq!(dominant_overlay(&tie), Some(100));
        // a late surge can't displace an established desktop unless it truly
        // out-hits it (cumulative counts keep the choice stable)
        let mut surge = std::collections::HashMap::new();
        surge.insert(90194313223u64, 130);
        surge.insert(73014444035u64, 4);
        assert_eq!(dominant_overlay(&surge), Some(90194313223));
    }

    /// The 2026-12-11 14:28 bootstrap bug: a stray overlay with ONE hit was
    /// published as the desktop at 14:28:26, then the real desktop took over
    /// at 14:28:30 — the pointer drove from the wrong surface's UVs for 4 s.
    /// The hit floor makes 1-hit publishes impossible while still resolving
    /// the real desktop (130 hits) within the first probes.
    #[test]
    fn desktop_floor_blocks_early_1hit_flips() {
        let mut early = std::collections::HashMap::new();
        early.insert(42949672969u64, 1); // the 14:28:26 stray handle
        assert_eq!(dominant_overlay(&early), None,
                   "1 hit must NOT publish (would drive the pointer from garbage)");
        // one more probe on the real desktop → it resolves immediately
        early.insert(34359738375u64, 5);
        assert_eq!(dominant_overlay(&early), Some(34359738375));
        // the floor also blocks a LONE stray from stealing an established
        // desktop: counts are cumulative, so the stray never reaches 5 while
        // the desktop sits at 130 — and even if it did, it must out-hit it.
        let mut steady = std::collections::HashMap::new();
        steady.insert(34359738375u64, 130);
        steady.insert(42949672969u64, 3);
        assert_eq!(dominant_overlay(&steady), Some(34359738375));
    }

    /// Bug 2 (2026-12-11): being the most-hit overlay is not enough to be the
    /// desktop. The 16:29 session resolved a 3.1-4.9 m surface (a menu that
    /// appeared after a trigger click) and drove the cursor from its UVs while
    /// the real desktop (0.7-1.1 m) was also hit; session 1 published on 5 hits
    /// then silently switched 5.5 min later. The publish policy adds the
    /// distance band + switch margin + staleness escape.
    #[test]
    fn desktop_publish_policy_blocks_wrong_surfaces_and_steals() {
        // the 16:29 wrong surface: dominant, but 3.9 m away — outside the band
        assert!(!desktop_publish_ok(11, 3.86, 0, false, false),
                "a 3.9 m surface must not publish even when dominant");
        // the real desktop (0.9 m), no incumbent -> publishes at the floor
        assert!(desktop_publish_ok(5, 0.90, 0, false, false));
        // below the hit floor -> not enough evidence yet
        assert!(!desktop_publish_ok(4, 0.90, 0, false, false));
        // a menu must not steal an established desktop (44 < 3*130)
        assert!(!desktop_publish_ok(44, 0.90, 130, false, false),
                "a fresh 44-hit menu must not displace a 130-hit desktop");
        // but a candidate that truly out-hits by the margin can take over
        assert!(desktop_publish_ok(400, 0.90, 130, false, false));
        // stale incumbent (overlay recreated mid-session) -> takeover at floor
        assert!(desktop_publish_ok(5, 0.90, 130, true, false),
                "a stale incumbent must not block a fresh in-band desktop");
        // a too-close surface (behind/inside the user) is also not the desktop
        assert!(!desktop_publish_ok(50, 0.10, 0, false, false));
    }

    /// 2026-12-13 22:20: a desktop measured at 2.47-2.54 m had its 5-hit mean
    /// (2.5004) BLOCKED and its 6-hit mean (2.4996) RESOLVED 2 s later — the
    /// same handle both rejected and accepted, because the band edge is a hard
    /// line and the mean is noisy. Hysteresis: once blocked, the mean must fall
    /// below DESKTOP_DIST_RECOVER (2.2 m) before the handle may resolve again.
    #[test]
    fn desktop_publish_band_has_hysteresis() {
        // a NEVER-blocked candidate at the edge still uses the full band:
        // 2.49 m (inside 0.5..=2.5) publishes, 2.51 m (outside) does not.
        assert!(desktop_publish_ok(6, 2.49, 0, false, false),
                "a fresh candidate just inside the band resolves");
        assert!(!desktop_publish_ok(5, 2.51, 0, false, false),
                "a fresh candidate just outside the band is blocked");
        // the exact 22:20 flap: blocked at 2.5004, then 2.4996 two seconds
        // later. With hysteresis the 2.4996 mean is ABOVE the 2.2 m recover
        // floor, so the once-blocked handle stays blocked — no flap.
        assert!(!desktop_publish_ok(6, 2.4996, 0, false, true),
                "a once-blocked handle at 2.4996 m must NOT resolve (hysteresis)");
        assert!(!desktop_publish_ok(6, 2.49, 0, false, true),
                "a once-blocked handle at 2.49 m must NOT resolve (still > 2.2)");
        // only well inside the band does a blocked handle re-resolve
        assert!(desktop_publish_ok(7, 2.19, 0, false, true),
                "a once-blocked handle that comes within 2.2 m resolves");
        assert!(desktop_publish_ok(7, 0.90, 0, false, true),
                "a blocked handle that is clearly the desktop (0.9 m) resolves");
        // hysteresis never LOOSENS: a blocked handle is held to the stricter
        // floor, so the bug-2 wrong surface stays blocked either way.
        assert!(!desktop_publish_ok(50, 3.86, 0, false, true),
                "the 3.9 m wrong surface stays blocked even with hysteresis");
    }

    /// Bug 1 (2026-12-11): the put-down gate passes an IDLE state for a
    /// put-down hand. A held trigger (drag in progress) MUST be released by
    /// that idle frame — never stuck held — and the put-down hand's drifting
    /// stick must emit nothing. (The storm: +1743 cmds with the laser invalid,
    /// pointer flung to the screen corners, 80 s of scroll, from a put-down
    /// controller whose stick the ungated fallback kept reading.)
    #[test]
    fn putdown_idle_releases_held_trigger_and_emits_nothing() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let dt = Duration::from_millis(10);
        // trigger held (drag) + right stick deflected
        let mut held = idle();
        held.axis[1].x = 0.8;
        held.axis[0] = axis(1.0, 0.0);
        let c1 = f.step(None, Some(&held), t0, dt);
        assert!(c1.contains(&"button down left".to_string()), "pull presses");

        // hand goes put down -> the live loop passes idle() for this hand:
        // the held button must be RELEASED (never stuck), the stick silent.
        let c2 = f.step(None, Some(&idle()), t0 + dt, dt);
        assert_eq!(c2, vec!["button up left".to_string()],
                   "put-down idle must release the held trigger, not stick it");
        let c3 = f.step(None, Some(&idle()), t0 + 2 * dt, dt);
        assert!(c3.is_empty(), "put-down idle is silent afterwards");
    }

    /// Bug 1 refinement (2026-12-11): while POINTING in laser mode the gate
    /// zeroes the right STICK (axis[0]) so it cannot creep the pointer on
    /// deadband frames, but keeps the trigger (axis[1]) + buttons LIVE — the
    /// user must still be able to click while aiming. Models exactly what the
    /// gate passes (stick-zeroed state) and asserts both properties.
    #[test]
    fn pointing_zeroes_stick_but_keeps_trigger() {
        let t0 = Instant::now();
        let dt = Duration::from_millis(10);
        // right hand: stick fully deflected (would creep) + trigger pulled (click)
        let mut rs = idle();
        rs.axis[0] = axis(1.0, 0.0);
        rs.axis[1].x = 0.8;

        // the gate's transformation: zero axis[0], keep axis[1] + buttons
        let rs_no_stick = ControllerState {
            packet_num: rs.packet_num,
            button_pressed: rs.button_pressed,
            button_touched: rs.button_touched,
            axis: [axis(0.0, 0.0), rs.axis[1], rs.axis[2], rs.axis[3], rs.axis[4]],
        };

        let mut f = Forwarder::new(Config::default());
        let cmds = f.step(None, Some(&rs_no_stick), t0, dt);
        assert!(!cmds.iter().any(|c| c.starts_with("rel ")),
                "pointing must not let the stick creep the pointer");
        assert!(cmds.contains(&"button down left".to_string()),
                "the trigger must still click while pointing");

        // sanity: without the gate the deflected stick DOES creep (the bug)
        let mut f2 = Forwarder::new(Config::default());
        let cmds2 = f2.step(None, Some(&rs), t0, dt);
        assert!(cmds2.iter().any(|c| c.starts_with("rel ")),
                "without the gate the deflected stick creeps");
    }

    /// The laser's pose-usage gate (2026-12-10 19:00 session fix): the
    /// direction-only mapping needs orientation only, so the driver's
    /// fallback-rotation-only poses (live IMU orientation, no position)
    /// are usable — rejecting them froze the pointer while the user kept
    /// pointing. Calibrating/uninitialized/out-of-range/invalid stay out.
    #[test]
    fn laser_pose_usability_gate() {
        let mk = |valid: bool, trk: u32| {
            let mut p: openvr_sys::TrackedDevicePose_t = unsafe { std::mem::zeroed() };
            p.eTrackingResult = trk;
            p.bPoseIsValid = valid;
            p.bDeviceIsConnected = true;
            openvr::TrackedDevicePose(p)
        };
        assert!(laser_pose_usable(&mk(true, 200)), "Running_OK");
        assert!(laser_pose_usable(&mk(true, 300)), "fallback-rotation-only");
        assert!(!laser_pose_usable(&mk(true, 1)), "uninitialized");
        assert!(!laser_pose_usable(&mk(true, 100)), "calibrating");
        assert!(!laser_pose_usable(&mk(true, 101)), "calibrating-out-of-range");
        assert!(!laser_pose_usable(&mk(true, 201)), "out-of-range");
        assert!(!laser_pose_usable(&mk(false, 200)), "invalid pose");
    }

    /// Bug A (2026-12-12): the quit predicate matches ONLY VREvent_Quit
    /// addressed to our own pid. SteamVR broadcasts Quit/ProcessQuit/
    /// QuitAcknowledged for OTHER pids too — acting on those would have us
    /// quit when an unrelated client is asked to leave.
    #[test]
    fn runtime_quit_predicate_matches_only_our_pid() {
        use openvr::system::event::Process;
        let us = Process { pid: std::process::id(), old_pid: 0, forced: true };
        let other = Process { pid: std::process::id() + 4242, old_pid: 0, forced: true };
        assert_eq!(runtime_quit_for_us(&Event::Quit(us)), Some(true),
                   "our pid, forced");
        let unf = Process { pid: std::process::id(), old_pid: 0, forced: false };
        assert_eq!(runtime_quit_for_us(&Event::Quit(unf)), Some(false),
                   "our pid, unforced");
        assert_eq!(runtime_quit_for_us(&Event::Quit(other)), None,
                   "another process's quit is not ours");
        // look-alike events for our pid must NOT trigger the quit path
        assert_eq!(runtime_quit_for_us(&Event::ProcessQuit(us)), None);
        assert_eq!(runtime_quit_for_us(&Event::QuitAcknowledged(us)), None);
    }

    /// Bug C (2026-12-12): the 10 s unusable-pose WARNING is per-streak —
    /// after the pose recovers, a NEW 10 s outage must warn again. The
    /// pre-fix latch was never reset: only the first outage of a process
    /// ever warned (a recurring problem went silent).
    #[test]
    fn unusable_pose_warning_rearms_after_recovery() {
        let mut w = UnusablePoseWatch::new();
        let t0 = Instant::now();
        // outage starts at t0+5s (the first bad frame anchors the streak)
        assert!(!w.note_unusable(t0 + Duration::from_secs(5)));
        assert!(!w.note_unusable(t0 + Duration::from_secs(14)),
                "9 s in: not yet");
        assert!(w.note_unusable(t0 + Duration::from_secs(15)),
                "10 s in: warn");
        w.mark_warned();
        assert!(!w.note_unusable(t0 + Duration::from_secs(60)),
                "still bad, already warned: silent");
        // recovery re-arms
        w.note_usable();
        assert!(!w.note_unusable(t0 + Duration::from_secs(70)),
                "new outage, first frame");
        assert!(w.note_unusable(t0 + Duration::from_secs(80)),
                "a NEW outage warns again (the bug-C fix)");
        w.mark_warned();
        assert!(!w.note_unusable(t0 + Duration::from_secs(90)));
        // a fresh watch starts unarmed
        let mut w2 = UnusablePoseWatch::new();
        assert!(!w2.note_unusable(t0));
        assert_eq!(w2.bad_since, Some(t0));
    }

    /// laser-control.json parsing (the extension writes this file; the
    /// forwarder re-reads it live for the X/Y dial-in + hide toggle). Valid
    /// JSON → values; missing fields / wrong types / garbage → safe defaults,
    /// never a panic (the live loop must not die on a malformed control file).
    #[test]
    fn laser_control_parser() {
        assert_eq!(
            parse_laser_control(
                r#"{"offset_x":12.5,"offset_y":-3.0,"hide_vr_cursor":true}"#),
            (12.5, -3.0, true, false)
        );
        // calibrate request parses
        assert_eq!(
            parse_laser_control(r#"{"calibrate":true}"#),
            (0.0, 0.0, false, true)
        );
        // missing fields → per-field defaults
        assert_eq!(parse_laser_control(r#"{"offset_x":7.0}"#), (7.0, 0.0, false, false));
        assert_eq!(parse_laser_control("{}"), (0.0, 0.0, false, false));
        // wrong types → default for that field (as_f64/as_bool reject them)
        assert_eq!(
            parse_laser_control(r#"{"offset_x":"nope","hide_vr_cursor":1}"#),
            (0.0, 0.0, false, false)
        );
        // garbage / empty → all defaults
        assert_eq!(parse_laser_control(""), (0.0, 0.0, false, false));
        assert_eq!(parse_laser_control("not json"), (0.0, 0.0, false, false));
    }

    /// The dial-in offset is applied AFTER the laser's internal clamp, so it
    /// must be re-clamped to the screen. Regression for the 2026-12-11 freeze:
    /// offset (361,500) on a clamped corner (3071,1727) produced abs (3432,
    /// 2227) — off-screen, so Mutter DISCARDED it and the pointer stuck. The
    /// monitor edge must be the only boundary (pointer slides along it).
    #[test]
    fn offset_clamp_keeps_pointer_on_screen() {
        let (w, h) = (3072.0, 1728.0); // logical px, matches the live screen
        // The exact frozen case from the log: corner + large offset.
        assert_eq!(offset_clamp(3071.0, 1727.0, 361.0, 500.0, w, h),
                   (3071.0, 1727.0), "off-screen offset must clamp to the edge");
        // Negative offset past the top-left clamps to 0, not negative.
        assert_eq!(offset_clamp(0.0, 0.0, -500.0, -800.0, w, h), (0.0, 0.0));
        // In-range offset passes through untouched (no clamp side effects).
        assert_eq!(offset_clamp(1000.0, 500.0, 10.0, 20.0, w, h), (1010.0, 520.0));
        // Max is EXCLUSIVE-of-the-max convention: W-1 / H-1 are the last valid.
        assert_eq!(offset_clamp(3071.0, 1727.0, 0.0, 0.0, w, h), (3071.0, 1727.0));
        assert_eq!(offset_clamp(3000.0, 1700.0, 100.0, 100.0, w, h),
                   (3071.0, 1727.0), "clamps to W-1/H-1, never W/H");
    }

    /// The XSECT ray origin needs an accurate controller position, only
    /// guaranteed when tracking is Running_OK (200). fallback (300) /
    /// out-of-range (201) / calibrating / uninitialized all carry estimated or
    /// stale positions → the ray misses the desktop → garbage UVs (the
    /// 2026-12-11 calibration failures). Only 200 may feed the calibration.
    #[test]
    fn tracking_reliable_gate() {
        assert!(tracking_reliable_for_xsect(200), "Running_OK is reliable");
        assert!(!tracking_reliable_for_xsect(300), "fallback-rotation-only is not");
        assert!(!tracking_reliable_for_xsect(201), "out-of-range is not");
        assert!(!tracking_reliable_for_xsect(100), "calibrating is not");
        assert!(!tracking_reliable_for_xsect(101), "calibrating-out-of-range is not");
        assert!(!tracking_reliable_for_xsect(1), "uninitialized is not");
    }

    /// The study noise filter must drop frame-rate noise + reserved events
    /// and KEEP everything else — dashboard/overlay/haptic events are the
    /// evidence for diagnosing click behaviour (2026-12-10 19:00 session:
    /// the rate limiter ran BEFORE this filter, its floods ate the budget,
    /// and the evidence was dropped by my own logger).
    #[test]
    fn study_noise_filter_keeps_dashboard_events() {
        let ev = |e: Event| EventInfo {
            tracked_device_index: TrackedDeviceIndex(0),
            age: 0.0,
            event: e,
        };
        assert!(!study_keep(&ev(Event::TrackedDeviceUpdated)));
        assert!(!study_keep(&ev(Event::Unknown(114))));
        assert!(!study_keep(&ev(Event::Unknown(115))));
        assert!(study_keep(&ev(Event::Unknown(831))));
        assert!(study_keep(&ev(Event::DashboardActivated)));
        assert!(study_keep(&ev(Event::DashboardDeactivated)));
    }

    fn parse_rel(cmd: &str) -> (f32, f32) {
        let mut it = cmd.split_whitespace();
        assert_eq!(it.next().unwrap(), "rel");
        let dx: f32 = it.next().unwrap().parse().unwrap();
        let dy: f32 = it.next().unwrap().parse().unwrap();
        (dx, dy)
    }

    #[test]
    fn pointer_full_right_moves_right() {
        let mut f = Forwarder::new(Config::default());
        let mut r = idle();
        r.axis[0] = axis(1.0, 0.0);
        let t0 = Instant::now();
        let cmds = f.step(None, Some(&r), t0, Duration::from_millis(100));
        assert_eq!(cmds.len(), 1, "one rel command");
        let (dx, dy) = parse_rel(&cmds[0]);
        // speed 2000 px/s * 0.1 s = 200 px at full deflection (linear)
        assert!((dx - 200.0).abs() < 1.0, "dx={dx}");
        assert!(dy.abs() < 0.01, "dy={dy}");
        assert!(dx > 0.0, "right stick must move pointer right (+dx)");
    }

    #[test]
    fn pointer_deadzone_ignored() {
        let mut f = Forwarder::new(Config::default());
        let mut r = idle();
        r.axis[0] = axis(0.1, 0.0); // below the 0.15 deadzone
        let cmds = f.step(None, Some(&r), Instant::now(), Duration::from_millis(100));
        assert!(cmds.is_empty(), "deadzone deflection must produce no motion");
    }

    #[test]
    fn pointer_centered_no_motion() {
        let mut f = Forwarder::new(Config::default());
        let cmds = f.step(None, Some(&idle()), Instant::now(), Duration::from_millis(100));
        assert!(cmds.is_empty());
    }

    #[test]
    fn trigger_tap_is_button_down_then_up() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let dt = Duration::from_millis(10);
        let mut pulled = idle();
        pulled.axis[1].x = 0.8; // past click_on (0.55)
        let released = idle(); // 0.0 < click_off (0.45)

        let c1 = f.step(None, Some(&pulled), t0, dt);
        assert_eq!(c1, vec!["button down left".to_string()], "pull presses the button");
        let c2 = f.step(None, Some(&pulled), t0 + dt, dt);
        assert!(c2.is_empty(), "holding must not repeat");
        let c3 = f.step(None, Some(&released), t0 + 2 * dt, dt);
        assert_eq!(c3, vec!["button up left".to_string()], "release lets go");
        let c4 = f.step(None, Some(&released), t0 + 3 * dt, dt);
        assert!(c4.is_empty(), "released state is stable");
    }

    #[test]
    fn trigger_hysteresis_band() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let dt = Duration::from_millis(10);
        let mut mid = idle();
        mid.axis[1].x = 0.50; // between click_off (0.45) and click_on (0.55)

        // below click_on: nothing
        let c = f.step(None, Some(&mid), t0, dt);
        assert!(c.is_empty(), "below click_on must not press");

        // press, then ease back into the band: stays pressed (above click_off)
        let mut pulled = idle();
        pulled.axis[1].x = 0.8;
        f.step(None, Some(&pulled), t0 + dt, dt);
        let c2 = f.step(None, Some(&mid), t0 + 2 * dt, dt);
        assert!(c2.is_empty(), "easing into the band must not release");

        // below click_off: release
        let mut low = idle();
        low.axis[1].x = 0.40; // below click_off (0.45)
        let c3 = f.step(None, Some(&low), t0 + 3 * dt, dt);
        assert_eq!(c3, vec!["button up left".to_string()], "below click_off releases");
    }

    #[test]
    fn double_tap_produces_two_press_release_cycles() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let dt = Duration::from_millis(50);
        let mut pulled = idle();
        pulled.axis[1].x = 0.8;
        let mut shallow = idle();
        shallow.axis[1].x = 0.42; // below click_off (0.45): even a quick tap's
                                  // partial release lets go

        // tap 1
        let c1 = f.step(None, Some(&pulled), t0, dt);
        assert_eq!(c1, vec!["button down left".to_string()]);
        let c2 = f.step(None, Some(&shallow), t0 + dt, dt);
        assert_eq!(c2, vec!["button up left".to_string()], "tap 1 release");
        // tap 2 — the app's own double-click timer sees two cycles => double-click
        let c3 = f.step(None, Some(&pulled), t0 + 2 * dt, dt);
        assert_eq!(c3, vec!["button down left".to_string()]);
        let c4 = f.step(None, Some(&idle()), t0 + 3 * dt, dt);
        assert_eq!(c4, vec!["button up left".to_string()], "tap 2 release");
    }

    #[test]
    fn drag_is_button_down_motions_up() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let dt = Duration::from_millis(10);
        // trigger held AND stick deflected: button down + rel motions
        let mut held = idle();
        held.axis[1].x = 0.8;
        held.axis[0] = axis(1.0, 0.0);
        let c1 = f.step(None, Some(&held), t0, dt);
        assert!(c1.contains(&"button down left".to_string()), "pull presses");
        assert!(c1.iter().any(|c| c.starts_with("rel ")), "pointer moves while held");
        // subsequent frames: motions only, no button churn
        let c2 = f.step(None, Some(&held), t0 + dt, dt);
        assert!(c2.iter().all(|c| c.starts_with("rel ")), "held drag = motions only");
        // release the trigger while the stick stays deflected
        let mut letgo = idle();
        letgo.axis[0] = axis(1.0, 0.0);
        let c3 = f.step(None, Some(&letgo), t0 + 2 * dt, dt);
        assert!(c3.contains(&"button up left".to_string()), "release ends the drag");
    }

    #[test]
    fn right_click_from_grip_button_edge_triggered() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let dt = Duration::from_millis(10);
        let mut grip = idle();
        grip.button_pressed = 1u64 << 2; // Grip bit = R1 squeeze (right hand)

        let c1 = f.step(None, Some(&grip), t0, dt);
        assert_eq!(c1, vec!["click right".to_string()], "grip press fires right-click");
        let c2 = f.step(None, Some(&grip), t0 + dt, dt);
        assert!(c2.is_empty(), "held grip must not repeat");
        let c3 = f.step(None, Some(&idle()), t0 + 2 * dt, dt);
        assert!(c3.is_empty(), "release produces no command");
        let c4 = f.step(None, Some(&grip), t0 + 3 * dt, dt);
        assert_eq!(c4, vec!["click right".to_string()], "second squeeze fires again");
    }

    #[test]
    fn left_grip_fires_right_click_too() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let dt = Duration::from_millis(10);
        let mut lgrip = idle();
        lgrip.button_pressed = 1u64 << 2; // left Grip bit (L1)
        let c1 = f.step(Some(&lgrip), None, t0, dt);
        assert_eq!(c1, vec!["click right".to_string()], "L1 grip fires right-click");
        let c2 = f.step(Some(&lgrip), None, t0 + dt, dt);
        assert!(c2.is_empty(), "held L1 must not repeat");
    }

    #[test]
    fn left_trigger_mirrors_right() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let dt = Duration::from_millis(50);
        let mut pulled = idle();
        pulled.axis[1].x = 0.8; // L2 pulled past click_on

        let c1 = f.step(Some(&pulled), None, t0, dt);
        assert_eq!(c1, vec!["button down left".to_string()], "L2 pull presses");
        let c2 = f.step(Some(&idle()), None, t0 + dt, dt);
        assert_eq!(c2, vec!["button up left".to_string()], "L2 release lets go");
    }

    #[test]
    fn left_side_can_be_disabled() {
        let mut cfg = Config::default();
        cfg.left_click_enabled = false;
        cfg.button_clicks.clear();
        let mut f = Forwarder::new(cfg);
        let mut pulled = idle();
        pulled.axis[1].x = 0.8;
        pulled.button_pressed = 1u64 << 2;
        let c = f.step(Some(&pulled), None, Instant::now(), Duration::from_millis(10));
        assert!(c.is_empty(), "disabled config must silence L2 + L1");
    }

    #[test]
    fn scroll_fires_then_rate_limited() {
        let mut f = Forwarder::new(Config::default());
        let mut l = idle();
        l.axis[0] = axis(0.0, 0.8); // left stick down (> deadzone)
        let t0 = Instant::now();
        let dt = Duration::from_millis(10);
        let c1 = f.step(Some(&l), None, t0, dt);
        assert_eq!(c1, vec!["scroll 1".to_string()], "first deflected frame scrolls");
        let c2 = f.step(Some(&l), None, t0 + Duration::from_millis(20), dt);
        assert!(c2.is_empty(), "scroll must be rate-limited within the interval");
        let c3 = f.step(Some(&l), None, t0 + Duration::from_millis(200), dt);
        assert_eq!(c3, vec!["scroll 1".to_string()], "scroll fires again after the interval");
    }

    #[test]
    fn scroll_direction_from_stick() {
        let mut f = Forwarder::new(Config::default());
        let mut l = idle();
        l.axis[0] = axis(0.0, -0.8); // stick up
        let c = f.step(Some(&l), None, Instant::now(), Duration::from_millis(10));
        // default scroll_y_invert=false: sy>0 -> down (+1); sy<0 -> up (-1)
        assert_eq!(c, vec!["scroll -1".to_string()], "stick up scrolls up");
    }

    #[test]
    fn keys_edge_triggered() {
        let mut cfg = Config::default();
        cfg.key_map = vec![KeyBind { hand: Hand::Right, bit: 7, key: "a" }]; // A bit = Cross
        let mut f = Forwarder::new(cfg);
        let t = Instant::now();
        let dt = Duration::from_millis(10);
        let mut pressed = idle();
        pressed.button_pressed = 1u64 << 7;
        let c1 = f.step(None, Some(&pressed), t, dt);
        assert_eq!(c1, vec!["key a down".to_string()], "press fires key down");
        let c2 = f.step(None, Some(&pressed), t + dt, dt);
        assert!(c2.is_empty(), "held button must not repeat");
        let c3 = f.step(None, Some(&idle()), t + 2 * dt, dt);
        assert_eq!(c3, vec!["key a up".to_string()], "release fires key up");
    }

    #[test]
    fn no_state_no_commands() {
        let mut f = Forwarder::new(Config::default());
        let cmds = f.step(None, None, Instant::now(), Duration::from_millis(100));
        assert!(cmds.is_empty());
    }
}

// ---------------------------------------------------------------- laser-test

/// `vr-forward laser-test [--click]` — prove the laser pipeline END-TO-END
/// without OpenVR/VR: synthetic head + controller poses through the REAL
/// `laser::LaserPointer` code → `abs` (and optionally `click`) to the live
/// bridge daemon. The harness (tests/run-laser-e2e.sh) then verifies the
/// GNOME pointer physically moved to the printed coordinates via the
/// extension diagnostics D-Bus — effect-level proof of the whole chain
/// except the OpenVR pose feed itself.
///
/// Exit 0 + "LASER-TEST OK" on success. Prints machine-readable lines:
///   AIM yaw=<deg> pitch=<deg>
///   HIT x=<px> y=<px> screen=<w>x<h>
/// Optional `--aim-yaw DEG --aim-pitch DEG` set the synthetic controller's
/// AIM direction (default 20° right, 10° up) — tests/run-laser-vertical-
/// sweep.sh drives the vertical range through the real pipeline.
pub fn run_laser_test() {
    log::init();
    let do_click = std::env::args().any(|a| a == "--click");
    let mut aim_yaw = 20f32;
    let mut aim_pitch = 10f32;
    {
        let a: Vec<String> = std::env::args().collect();
        for (i, arg) in a.iter().enumerate() {
            if i + 1 >= a.len() {
                continue;
            }
            if arg == "--aim-yaw" {
                if let Ok(v) = a[i + 1].parse() {
                    aim_yaw = v;
                }
            } else if arg == "--aim-pitch" {
                if let Ok(v) = a[i + 1].parse() {
                    aim_pitch = v;
                }
            }
        }
    }
    println!("AIM yaw={aim_yaw:.1} pitch={aim_pitch:.1}");
    let sock = bridge_socket();
    let mut bridge = match BridgeClient::connect(&sock) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("laser-test: cannot connect to bridge {sock}: {e}");
            std::process::exit(1);
        }
    };
    let st = bridge.send("status").unwrap_or_default();
    let (sw, sh) = match parse_screen(&st) {
        Some(s) => s,
        None => {
            eprintln!("laser-test: daemon reports no screen geometry — refusing to guess");
            std::process::exit(1);
        }
    };
    // sw/sh are LOGICAL (stage) pixels — the daemon's abs space (verified
    // 1:1 against global.get_pointer(), see parse_screen).

    // Synthetic poses, OpenVR convention (forward = −col 2, translation col 3).
    // Head: identity rotation (facing −Z), eye at (0, 1.6, 0).
    let hmd: [[f32; 4]; 3] = [
        [1.0, 0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0, 1.6],
        [0.0, 0.0, 1.0, 0.0],
    ];
    // Right controller: AIM pointing `aim_yaw` right (+X) and `aim_pitch`
    // up, at (0.2, 1.4, −0.3). The mapping consumes the AIM axis (driver
    // chain: aim = root · X-rot(−39.4°)), so build the ROOT whose aim is
    // this direction: root axes = the aim rotated back by the tilt around
    // the right axis (inverse of aim = f·cos − u·sin).
    let yaw = aim_yaw.to_radians();
    let pitch = aim_pitch.to_radians();
    let aim = (yaw.sin() * pitch.cos(), pitch.sin(), -yaw.cos() * pitch.cos());
    // w = world-up component perpendicular to aim (fixes the roll)
    let mut w = (-aim.0 * aim.1, 1.0 - aim.1 * aim.1, -aim.2 * aim.1);
    let wn = (w.0 * w.0 + w.1 * w.1 + w.2 * w.2).sqrt();
    w = (w.0 / wn, w.1 / wn, w.2 / wn);
    let (ts, tc) = laser::PSVR2_AIM_TILT_DEG.to_radians().sin_cos();
    let f = (tc * aim.0 + ts * w.0, tc * aim.1 + ts * w.1, tc * aim.2 + ts * w.2);
    let u = (tc * w.0 - ts * aim.0, tc * w.1 - ts * aim.1, tc * w.2 - ts * aim.2);
    // right = f × u (identity check: (0,0,−1)×(0,1,0) = (1,0,0))
    let r = (f.1 * u.2 - f.2 * u.1, f.2 * u.0 - f.0 * u.2, f.0 * u.1 - f.1 * u.0);
    let ctl: [[f32; 4]; 3] = [
        [r.0, u.0, -f.0, 0.2],
        [r.1, u.1, -f.1, 1.4],
        [r.2, u.2, -f.2, -0.3],
    ];

    // Deterministic settings: no smoothing, no deadband (first hit sends).
    let cfg = laser::LaserCfg {
        smooth_alpha: 1.0,
        deadband_px: 0.0,
        ..Default::default()
    };
    let mut lp = laser::LaserPointer::new();
    let hit = match lp.step(Some(&hmd), &ctl, sw, sh, &cfg) {
        Some(h) => h,
        None => {
            eprintln!("laser-test: FATAL — mapping produced no hit for a forward-pointing ray");
            std::process::exit(1);
        }
    };
    println!("HIT x={:.1} y={:.1} screen={sw}x{sh}", hit.0, hit.1);

    let mov_before = status_motions(&mut bridge);
    let resp = bridge.send(&format!("abs {:.1} {:.1}", hit.0, hit.1)).unwrap_or_default();
    println!("ABS -> {resp}");
    if !resp.starts_with("OK") {
        eprintln!("laser-test: FAIL — daemon rejected the abs command");
        std::process::exit(1);
    }
    std::thread::sleep(Duration::from_millis(200));
    let mov_after = status_motions(&mut bridge);
    // Pipeline counters (audit doc): this process generated 1 hit, invoked
    // 1 movement callback, serialized 1 abs, transmitted it with an OK
    // reply; the daemon-side counter proves receipt + EIS injection.
    println!("CNT hits={} step_calls={} ser=1 sent=1 daemon_motions {} -> {}",
             lp.hits, lp.step_calls, mov_before, mov_after);
    if mov_after <= mov_before {
        eprintln!("laser-test: FAIL — daemon did not count the motion (not received/injected)");
        std::process::exit(1);
    }

    if do_click {
        std::thread::sleep(Duration::from_millis(300));
        let before = status_clicks(&mut bridge);
        let resp = bridge.send("click").unwrap_or_default();
        println!("CLICK -> {resp}");
        std::thread::sleep(Duration::from_millis(300));
        let after = status_clicks(&mut bridge);
        println!("CLICKS {before} -> {after}");
        if !resp.starts_with("OK") || after <= before {
            eprintln!("laser-test: FAIL — click did not register");
            std::process::exit(1);
        }
    }
    println!("LASER-TEST OK");
}

/// stats.clicks from the daemon status (for the click proof).
fn status_clicks(bridge: &mut BridgeClient) -> u64 {
    let s = bridge.send("status").unwrap_or_default();
    serde_json::from_str::<serde_json::Value>(&s)
        .ok()
        .and_then(|v| v["stats"]["clicks"].as_u64())
        .unwrap_or(0)
}

/// stats.motions from the daemon status (pointer motions received +
/// injected — the daemon-side half of the pipeline counters).
fn status_motions(bridge: &mut BridgeClient) -> u64 {
    let s = bridge.send("status").unwrap_or_default();
    serde_json::from_str::<serde_json::Value>(&s)
        .ok()
        .and_then(|v| v["stats"]["motions"].as_u64())
        .unwrap_or(0)
}
