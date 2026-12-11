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
mod laser;

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use openvr::{init as vr_init, ApplicationType, ControllerAxis, ControllerState,
            System, TrackedControllerRole, TrackedDeviceIndex, TrackingUniverseOrigin};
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
            eprintln!("vr-forward: XDG_RUNTIME_DIR not set; pass --socket PATH");
            std::process::exit(2);
        }
    }
}

// ------------------------------------------------------- study logging

/// Study logging (laser-pointing-mode research): the forwarder already reads
/// controller state every frame; on top of that, dump (a) every OpenVR event
/// and (b) a 5 Hz pose snapshot (HMD + both controllers: position + forward
/// axis) to stdout. The daemon-spawned forwarder inherits the journal, so a
/// normal VR session captures exactly the data needed to build the
/// laser→screen mapping (which mechanism SteamVR exposes: mouse events with
/// screen coordinates, or poses that must be mapped geometrically).
/// Purely observational — never affects forwarding.

fn study_event(t_ms: u64, ev: &EventInfo) {
    // high-frequency/noise events carry no laser information
    match ev.event {
        Event::TrackedDeviceUpdated | Event::PropertyChanged(_) => return,
        _ => {}
    }
    // Reserved IDs — VREvent_Reserved_0114 produced 227k lines in a single
    // 2026-12-10 session (pure noise). The payload type is runtime-generated,
    // so filter on the stable Debug rendering of unknown events.
    if let Event::Unknown(_) = &ev.event {
        let d = format!("{:?}", ev.event);
        if d == "Unknown(114)" || d == "Unknown(115)" {
            return;
        }
    }
    let detail = match &ev.event {
        Event::MouseMove(m) | Event::MouseButtonDown(m) | Event::MouseButtonUp(m) => {
            format!("pos=({:.4},{:.4}) btn={}", m.position.0, m.position.1, m.button)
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
    println!("[study] t={t_ms} ev dev={} {detail}", ev.tracked_device_index.0);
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
    let hit = laser_hit.map(|(x, y)| format!("({x:.0},{y:.0})")).unwrap_or("-".into());
    println!("[study] t={t_ms} pose hmd={} L={} R={} hit={}", fmt(&poses[0]), l, r, hit);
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

/// Extract `screen.phys_w/phys_h` from a daemon status JSON (None when the
/// daemon has not reported geometry yet — e.g. an older daemon build).
fn parse_screen(status: &str) -> Option<(f64, f64)> {
    let v: serde_json::Value = serde_json::from_str(status).ok()?;
    let s = v.get("screen")?;
    let w = s.get("phys_w")?.as_u64()? as f64;
    let h = s.get("phys_h")?.as_u64()? as f64;
    if w > 0.0 && h > 0.0 { Some((w, h)) } else { None }
}

// ---------------------------------------------------------------- live mode

/// `vr-forward forward` — read the live SteamVR controller state and forward
/// mapped commands to the bridge. Runs until interrupted (Ctrl-C).
pub fn run_forward() {
    let sock = bridge_socket();
    let verbose = std::env::args().any(|a| a == "--verbose");

    let mut bridge = match BridgeClient::connect(&sock) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("vr-forward: cannot connect to bridge socket {sock}: {e}");
            eprintln!("-> Is the bridge daemon running? (scripts/check-vr-stack.sh)");
            std::process::exit(1);
        }
    };
    let st = bridge.send("status").unwrap_or_default();
    if !st.contains("\"state\":\"ready\"") {
        eprintln!("vr-forward: bridge not ready ({st})");
        eprintln!("-> approve the portal consent dialog / wait for state=ready");
        std::process::exit(1);
    }
    // Screen geometry from the daemon (which reads Mutter DisplayConfig):
    // laser mode maps controller direction → physical pixels, so it needs
    // the real resolution. Missing → stick-pointer fallback until a status
    // retry delivers it (see the 5 s beat).
    let mut screen: Option<(f64, f64)> = parse_screen(&st);

    let ctx = match unsafe { vr_init(ApplicationType::Other) } {
        Ok(c) => c,
        Err(e) => {
            eprintln!("vr-forward: VR_Init failed: {e}");
            eprintln!("-> Is SteamVR running? Start your VR session, then re-run.");
            std::process::exit(1);
        }
    };
    let sys = match ctx.system() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("vr-forward: IVRSystem unavailable: {e}");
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
        eprintln!("vr-forward: no controller roles found.");
        eprintln!("-> The driver may expose input only via the action API;");
        eprintln!("   run `vr-forward probe` and see docs/PSVR2_INPUT_SURFACE.md §5.");
        std::process::exit(1);
    }

    println!("[forward] bridge ready; controllers left={left:?} right={right:?}");
    println!("[forward] buttons: R2/L2=hold button (tap=click, double-tap=double-click, hold+stick=drag)  R1/L1(grip)=right-click  left-stick=scroll  (Ctrl-C to stop)");
    println!("[study] event + 5 Hz pose logging active — data lands in the journal: grep '\\[study\\]'");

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
            println!("[forward] input source: action API (manifest registered; bindings: playstation_vr2_sense)");
            Some(r)
        }
        Err(e) => {
            eprintln!("[forward] action API unavailable ({e}) — legacy controller_state fallback");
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
        println!("[forward] LASER mode: right-controller direction → absolute pointer \
                  (cone ±{:.0}°, screen {}x{} px, EMA {:.2}, deadband {:.1}px) — the \
                  GNOME cursor follows the laser; clicks land where it points",
                 cfg.laser.cone_half_deg, sw as u32, sh as u32,
                 cfg.laser.smooth_alpha, cfg.laser.deadband_px);
    } else if cfg.laser_enabled {
        eprintln!("[forward] WARNING: laser mode requested but the daemon reports no \
                   screen geometry — stick-pointer fallback until a status retry \
                   delivers it");
    } else {
        println!("[forward] laser mode disabled (GNOME_VR_LASER) — right-stick pointer");
    }
    // Preflight: controller/headset tracking state, logged once. A sleeping
    // or unconnected Sense controller shows up here as an invalid pose with
    // a non-OK tracking result (the 2026-12-10 test sessions failed exactly
    // this way, silently — hand tracking had substituted the controller
    // roles while the launcher preflight said "press its PS button").
    {
        let poses = sys.device_to_absolute_tracking_pose(TrackingUniverseOrigin::Standing, 0.0);
        let rep = |i: Option<TrackedDeviceIndex>| -> String {
            match i.and_then(|ri| poses.get(ri.0 as usize)) {
                Some(p) => format!("valid={} trk={} connected={}",
                                   p.pose_is_valid(), trk_short(p), p.device_is_connected()),
                None => "n/a".into(),
            }
        };
        let hmd = match poses.first() {
            Some(p) => format!("valid={} trk={}", p.pose_is_valid(), trk_short(p)),
            None => "n/a".into(),
        };
        println!("[forward] preflight: HMD {hmd} | L {} | R {} — trk must be OK; \
                  if not, press the PS button on the Sense controller(s) and wear the headset",
                 rep(left), rep(right));
    }
    let mut fwd = Forwarder::new(cfg);
    let mut last = Instant::now();
    let mut last_beat = Instant::now();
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
    // controller/headset tracking diagnostics (2026-12-10 failure mode:
    // unconnected controllers → invalid poses → laser silently idle)
    let mut ctl_bad_since: Option<Instant> = None;
    let mut warned_ctl_untracked = false;
    let mut trk_r: &'static str = "n/a";
    let mut trk_h: &'static str = "n/a";
    // frozen-action-value detection
    let mut last_sample: Option<actions::ActionSample> = None;
    let mut stuck_since: Option<Instant> = None;
    let mut warned_stuck = false;

    loop {
        let now = Instant::now();
        let dt = now - last;
        last = now;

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

        // ---- laser pointing: controller direction → absolute pointer ----
        // The single shared pointer is moved to where the laser points, so
        // clicks land there (root-cause fix for "clicks work on the other
        // cursor"). Invalid/lost tracking → None → stick fallback this frame.
        let mut laser_hit: Option<(f64, f64)> = None;
        if laser_active {
            let (sw, sh) = screen.unwrap();
            let poses = sys.device_to_absolute_tracking_pose(
                TrackingUniverseOrigin::Standing, 0.0);
            let hmd_pose = poses.first();
            let ctl_pose = right.and_then(|ri| poses.get(ri.0 as usize));
            match ctl_pose {
                Some(cp) if cp.pose_is_valid() => {
                    ctl_bad_since = None;
                    trk_r = trk_short(cp);
                    trk_h = hmd_pose.map(trk_short).unwrap_or("n/a");
                    let cm = cp.device_to_absolute_tracking();
                    // head pose may be momentarily invalid — the latched yaw
                    // inside LaserPointer keeps the mapping alive (the
                    // 2026-12-10 sessions failed on exactly this)
                    let hm = hmd_pose
                        .filter(|p| p.pose_is_valid())
                        .map(|p| p.device_to_absolute_tracking());
                    laser_hit = laser_ptr.step(hm, cm, sw, sh, &laser_cfg);
                }
                _ => {
                    laser_ptr.invalid_streak += 1;
                    // 2026-12-10 failure mode, made loud: the Sense
                    // controllers were not connected over Bluetooth (the
                    // launcher's BT-disconnect-on-exit trap); hand tracking
                    // silently substituted the controller roles and every
                    // pose read invalid all session.
                    if ctl_bad_since.is_none() {
                        ctl_bad_since = Some(now);
                    }
                    trk_r = ctl_pose.map(trk_short).unwrap_or("n/a");
                    if !warned_ctl_untracked
                        && ctl_bad_since.map(|t| now.duration_since(t) >= Duration::from_secs(10)) == Some(true)
                    {
                        eprintln!("[forward] WARNING: right-controller pose invalid for 10 s \
                                   (tracking={}) — the Sense controller is probably not \
                                   connected over Bluetooth. The launcher preflight says \
                                   'paired but not connected: press its PS button'. Hand \
                                   tracking may be substituting the controller role. Laser \
                                   mode is idle until the controller tracks.", trk_r);
                        warned_ctl_untracked = true;
                    }
                }
            }
            laser_ptr.reset_smoothing();
        }

        // ---- study logging (laser-mode research; observational only) ----
        while let Some(ev) = sys.poll_next_event() {
            study_event(study_t0.elapsed().as_millis() as u64, &ev);
        }
        if now.duration_since(last_pose_log) >= Duration::from_millis(200) {
            last_pose_log = now;
            study_poses(&sys, left, right, study_t0.elapsed().as_millis() as u64,
                        laser_hit);
        }

        if ls.is_none() && rs.is_none() && !warned_no_state {
            eprintln!("[forward] WARNING: controller_state() is None for both hands — the \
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
                        println!("[forward] action API live — first sample: trig=({:.2},{:.2}) \
                                  ptr=({:.2},{:.2}) scr=({:.2},{:.2}) click={}/{}",
                                 s.trigger_r, s.trigger_l, s.pointer.x, s.pointer.y,
                                 s.scroll.x, s.scroll.y, s.click_r, s.click_l);
                        first_sample_logged = true;
                    }
                    if !input_confirmed && actions::sample_active(s) {
                        println!("[forward] INPUT CONFIRMED — physical controller input is \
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
                            eprintln!("[forward] WARNING: action values unchanged for 20 s \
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
                        eprintln!("[forward] WARNING: action read() returned no data for ~5 s — \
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
                eprintln!("[forward] pending '{pcmd}' expired after {pending_ttl:?} — dropped");
                continue;
            }
            match bridge.send(&pcmd) {
                Ok(r) if r.starts_with("OK") => {
                    pending.pop_front();
                    not_ready = false;
                    ncmd += 1;
                    if verbose {
                        println!("[forward] -> {pcmd} = {r} (pending retry)");
                    }
                }
                Ok(r) if r.contains("not ready") => break, // session still paused
                Ok(r) => {
                    pending.pop_front();
                    eprintln!("[forward] bridge replied '{r}' to pending '{pcmd}'");
                }
                Err(e) => {
                    eprintln!("[forward] bridge send failed: {e}; exiting");
                    std::process::exit(1);
                }
            }
        }

        // 2) map this frame and send (buffering state-critical commands
        //    while the session is paused)
        for c in fwd.step_with_laser(ls.as_ref(), rs.as_ref(), now, dt, laser_hit) {
            // state-critical: a dropped click loses input; a dropped key
            // down/up or button down/up can STICK state in Mutter
            let critical = c.starts_with("click") || c.starts_with("key")
                || c.starts_with("button");
            if not_ready {
                if critical {
                    if pending.len() >= pending_cap {
                        let old = pending.pop_front();
                        eprintln!("[forward] pending overflow — dropped oldest \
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
                    if verbose {
                        println!("[forward] -> {c} = {r}");
                    }
                    if r.contains("not ready") {
                        if !not_ready {
                            eprintln!("[forward] session not ready ({r}) — buffering \
                                       state-critical commands");
                        }
                        not_ready = true;
                        if critical && pending.len() < pending_cap {
                            pending.push_back((c, now));
                        } else if !critical {
                            suppressed += 1;
                        }
                    } else if !r.starts_with("OK") {
                        eprintln!("[forward] bridge replied '{r}' to '{c}'");
                    }
                }
                Err(e) => {
                    eprintln!("[forward] bridge send failed: {e}; exiting");
                    std::process::exit(1);
                }
            }
        }

        if last_beat.elapsed() >= Duration::from_secs(5) {
            // laser mode needs screen geometry; retry the status when the
            // daemon did not have it at forwarder startup
            if screen.is_none() && laser_wanted {
                if let Ok(r) = bridge.send("status") {
                    if let Some(s) = parse_screen(&r) {
                        screen = Some(s);
                        laser_active = true;
                        println!("[forward] screen geometry acquired {}x{} — LASER mode \
                                  active (cone ±{:.0}°)", s.0 as u32, s.1 as u32,
                                 laser_cfg.cone_half_deg);
                    }
                }
            }
            let laser_desc = if !laser_wanted {
                "off".to_string()
            } else if !laser_active {
                "no-screen".to_string()
            } else {
                match laser_ptr.last_hit {
                    Some((x, y)) => format!("({x:.0},{y:.0})"),
                    None => format!("invalid×{}", laser_ptr.invalid_streak),
                }
            };
            match &action_sample {
                Some(s) => println!(
                    "[forward] {:>4}s cmds={ncmd} src=actions \
                     trig=({:.2},{:.2}) ptr=({:.2},{:.2}) scr=({:.2},{:.2}) \
                     click={}/{} pending={} suppressed={} laser={} trk=R:{} H:{}",
                    last_beat.elapsed().as_secs(), s.trigger_r, s.trigger_l,
                    s.pointer.x, s.pointer.y, s.scroll.x, s.scroll.y,
                    s.click_r, s.click_l, pending.len(), suppressed, laser_desc,
                    trk_r, trk_h),
                None => {
                    let lp = ls.map(|s| s.packet_num).unwrap_or(0);
                    let rp = rs.map(|s| s.packet_num).unwrap_or(0);
                    println!("[forward] {:>4}s cmds={ncmd} packets L={lp} R={rp} \
                              pending={} suppressed={} laser={} trk=R:{} H:{}",
                             last_beat.elapsed().as_secs(), pending.len(), suppressed,
                             laser_desc, trk_r, trk_h);
                }
            }
            last_beat = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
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
            eprintln!("sim: cannot connect to bridge {sock}: {e}");
            std::process::exit(1);
        }
    };
    let st = bridge.send("status").unwrap_or_default();
    if !st.contains("\"state\":\"ready\"") {
        eprintln!("sim: bridge not ready ({st})");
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
        println!("[sim] {label}:");
        if cmds.is_empty() {
            println!("[sim]   (no commands — correct for this frame)");
        }
        for c in &cmds {
            match bridge.send(c) {
                Ok(resp) => println!("[sim]   -> {c}  => {resp}"),
                Err(e) => println!("[sim]   -> {c}  => SEND FAILED: {e}"),
            }
        }
        std::thread::sleep(Duration::from_millis(120));
    }
    println!("[sim] done.");
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut released = idle(); // 0.0 < click_off (0.45)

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
