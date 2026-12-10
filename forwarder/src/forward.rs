//! Forward mode: map PSVR2 controller state → gnome-vr-bridge socket commands.
//!
//! The mapping is derived from the driver's own input profiles and legacy
//! binding (docs/PSVR2_INPUT_SURFACE.md):
//!   * right stick   → `axis[0]`   → relative pointer motion (velocity)
//!   * triggers R2/L2 → `axis[1]`  → left click (analog threshold +
//!                                    hysteresis); quick double-tap (release
//!                                    only into the `double_dip` band, repull
//!                                    within `double_window`) sends a 2nd
//!                                    click => double-click; one independent
//!                                    state machine per hand
//!   * grips R1/L1   → legacy Grip bit 2 → right click (edge-triggered)
//!   * left stick    → `axis[0]`   → wheel scroll (rate-limited)
//!   * face buttons  → A(bit 7) / AppMenu(bit 1) → keys (config-driven,
//!     UNBOUND by default — see Config::key_map)
//!
//! The exact bit/axis layout and signs still need confirmation against a live
//! session (`vr-forward probe`); the constants in `Config` are the tuning
//! knobs. `run_sim` exercises this same mapping against the live bridge using
//! synthetic states, so the pipeline can be tested without a VR session.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use openvr::{init as vr_init, ApplicationType, ControllerAxis, ControllerState,
            TrackedControllerRole};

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

    // --- click: right trigger -> click ---
    pub click_axis: usize,       // which axis carries the trigger (1 = R2)
    pub click_use_y: bool,       // trigger value in axis.y instead of axis.x
    pub click_on: f32,           // pull above this fires a click (once)
    pub click_off: f32,          // pull below this re-arms (hysteresis)
    pub click_button: &'static str,

    // --- left trigger click: L2 mirrors R2 ---
    pub left_click_enabled: bool, // L2 fires click_button with the same
                                  // threshold/double-tap logic as R2 (its own
                                  // independent state machine)

    // --- button clicks: grip/face buttons -> mouse clicks ---
    pub button_clicks: Vec<ButtonClick>, // edge-triggered; default binds both
                                         // grips (legacy Grip bit 2) to right

    // --- double-click: trigger double-tap ---
    pub double_tap: bool,        // a bounce + repull fires a 2nd click (=> double-click)
    pub double_dip: f32,         // pull must drop below this between taps
                                 // (keep between click_off and click_on)
    pub double_window: Duration, // two taps this close count as a double-click
    pub click_min_gap: Duration, // minimum spacing between two clicks (bridge
                                 // swallows bursts < ~20 ms; 30 ms is safe)

    // --- scroll: left stick -> wheel ---
    pub scroll_deadzone: f32,
    pub scroll_interval: Duration, // min time between scroll steps
    pub scroll_steps: i32,        // steps per interval while deflected
    pub scroll_y_invert: bool,

    // --- keys: face buttons (empty = unbound by default) ---
    pub key_map: Vec<KeyBind>,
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
            click_off: 0.35,
            click_button: "left",
            left_click_enabled: true,
            button_clicks: vec![
                // R1 squeeze -> right-click (Grip bit, legacy binding table)
                ButtonClick { hand: Hand::Right, bit: 2, button: "right" },
                // L1 squeeze -> right-click (mirror)
                ButtonClick { hand: Hand::Left, bit: 2, button: "right" },
            ],
            double_tap: true,
            double_dip: 0.45,
            double_window: Duration::from_millis(400),
            click_min_gap: Duration::from_millis(30),
            scroll_deadzone: 0.2,
            scroll_interval: Duration::from_millis(90),
            scroll_steps: 1,
            scroll_y_invert: false,
            key_map: Vec::new(),
        }
    }
}

// ------------------------------------------------------------- forwarder

/// Per-trigger click state machine: edge + hysteresis + double-tap.
/// One instance per hand so L2 and R2 clicks are fully independent.
struct TriggerState {
    clicked: bool,
    dipped: bool,
    last_click: Option<Instant>,
}

impl TriggerState {
    fn new() -> Self {
        TriggerState { clicked: false, dipped: false, last_click: None }
    }

    /// `pull` = analog trigger value (0..1); appends click commands to `cmds`.
    fn step(&mut self, pull: f32, now: Instant, cfg: &Config, cmds: &mut Vec<String>) {
        if pull > cfg.click_on {
            if !self.clicked {
                // fresh pull: fire one click
                cmds.push(format!("click {}", cfg.click_button));
                self.clicked = true;
                self.dipped = false;
                self.last_click = Some(now);
            } else if cfg.double_tap && self.dipped {
                // second (or later) tap of a double/multi-tap: fires only
                // within double_window of the previous click, and never
                // closer than click_min_gap (bridge swallows <~20 ms bursts)
                if let Some(t) = self.last_click {
                    let since = now.duration_since(t);
                    if since <= cfg.double_window && since >= cfg.click_min_gap {
                        cmds.push(format!("click {}", cfg.click_button));
                        self.last_click = Some(now);
                        // keep dipped: further quick taps continue
                    }
                    // outside the window: hold this click until the trigger
                    // is fully released below click_off
                }
            }
        } else if pull < cfg.click_off {
            // full release: re-arm
            self.clicked = false;
            self.dipped = false;
        } else if self.clicked && pull < cfg.double_dip {
            // partial release into the double-tap band: a repull within
            // double_window fires the 2nd click without a full release
            self.dipped = true;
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
        let mut cmds = Vec::new();
        let dt_s = dt.as_secs_f32();

        // pointer: right stick axis[0] -> rel
        if let Some(rs) = right {
            if let Some(c) = self.pointer_cmd(rs, dt_s) {
                cmds.push(c);
            }
        }

        // click: right trigger (R2) -> click (edge + hysteresis + double-tap)
        if let Some(rs) = right {
            let ai = self.cfg.click_axis.min(rs.axis.len() - 1);
            let pull = if self.cfg.click_use_y { rs.axis[ai].y } else { rs.axis[ai].x };
            self.right_trigger.step(pull, now, &self.cfg, &mut cmds);
        }

        // click: left trigger (L2) -> click, same machine, independent state
        if self.cfg.left_click_enabled {
            if let Some(ls) = left {
                let ai = self.cfg.click_axis.min(ls.axis.len() - 1);
                let pull = if self.cfg.click_use_y { ls.axis[ai].y } else { ls.axis[ai].x };
                self.left_trigger.step(pull, now, &self.cfg, &mut cmds);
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
    println!("[forward] mapping: right-stick=pointer  R2/L2=click (double-tap=double-click)  R1/L1(grip)=right-click  left-stick=scroll  (Ctrl-C to stop)");

    let mut fwd = Forwarder::new(Config::default());
    let mut last = Instant::now();
    let mut last_beat = Instant::now();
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

    loop {
        let now = Instant::now();
        let dt = now - last;
        last = now;
        let ls = left.and_then(|i| sys.controller_state(i));
        let rs = right.and_then(|i| sys.controller_state(i));

        if ls.is_none() && rs.is_none() && !warned_no_state {
            eprintln!("[forward] WARNING: controller_state() is None for both hands — the \
                       legacy view may not be populated. Check `vr-forward probe`; \
                       continuing to try...");
            warned_no_state = true;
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
        for c in fwd.step(ls.as_ref(), rs.as_ref(), now, dt) {
            let critical = c.starts_with("click") || c.starts_with("key");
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
            let lp = ls.map(|s| s.packet_num).unwrap_or(0);
            let rp = rs.map(|s| s.packet_num).unwrap_or(0);
            println!("[forward] {:>4}s cmds={ncmd} packets L={lp} R={rp} \
                      pending={} suppressed={suppressed}",
                     last_beat.elapsed().as_secs(), pending.len());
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
    let mut rs_dip = idle();
    rs_dip.axis[1].x = 0.42; // partial release: below double_dip (0.45), above click_off
    let mut rs_released = idle();
    rs_released.axis[1].x = 0.1; // below click_off (0.35) -> re-arms
    let mut rs_right = idle();
    rs_right.axis[0] = axis(1.0, 0.0); // stick full right
    let mut rs_grip = idle();
    rs_grip.button_pressed = 1u64 << 2; // R1 grip press -> right-click
    let mut ls_pull = idle();
    ls_pull.axis[1].x = 0.8; // L2 pulled -> click
    let mut ls_grip = idle();
    ls_grip.button_pressed = 1u64 << 2; // L1 grip press -> right-click
    let mut ls_down = idle();
    ls_down.axis[0] = axis(0.0, 0.8); // left stick down

    let script: Vec<(&str, ControllerState, ControllerState)> = vec![
        ("idle", idle(), idle()),
        ("right-stick -> pointer", idle(), rs_right),
        ("stick centered -> stop", idle(), idle()),
        ("R2 pulled -> click", idle(), rs_pull),
        ("R2 held -> no repeat", idle(), rs_pull),
        ("R2 partial release -> double-tap armed", idle(), rs_dip),
        ("R2 repulled -> 2nd click (double-click)", idle(), rs_pull),
        ("R2 full release -> re-arm", idle(), rs_released),
        ("R2 pulled again -> click", idle(), rs_pull),
        ("R1 grip -> right-click", idle(), rs_grip),
        ("grip held -> no repeat", idle(), rs_grip),
        ("L2 pulled -> click", ls_pull, idle()),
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
    fn click_fires_once_per_pull_with_hysteresis() {
        let mut f = Forwarder::new(Config::default());
        let t = Instant::now();
        let dt = Duration::from_millis(100);
        let mut pulled = idle();
        pulled.axis[1].x = 0.8; // > click_on (0.55)
        let c1 = f.step(None, Some(&pulled), t, dt);
        assert_eq!(c1, vec!["click left".to_string()], "first pull fires one click");
        let c2 = f.step(None, Some(&pulled), t + dt, dt);
        assert!(c2.is_empty(), "holding the trigger must not repeat the click");
        let mut released = idle();
        released.axis[1].x = 0.1; // < click_off (0.35) -> re-arm
        let c3 = f.step(None, Some(&released), t + 2 * dt, dt);
        assert!(c3.is_empty(), "release produces no command");
        let c4 = f.step(None, Some(&pulled), t + 3 * dt, dt);
        assert_eq!(c4, vec!["click left".to_string()], "second pull fires again");
        let mut mid = idle();
        mid.axis[1].x = 0.45; // between off and on: neither fires nor re-arms
        let c5 = f.step(None, Some(&mid), t + 4 * dt, dt);
        assert!(c5.is_empty(), "mid-band pull must not fire");
    }

    #[test]
    fn double_tap_partial_release_fires_second_click() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let dt = Duration::from_millis(50);
        let mut pulled = idle();
        pulled.axis[1].x = 0.8;
        let mut dip = idle();
        dip.axis[1].x = 0.42; // below double_dip (0.45), above click_off (0.35)

        let c1 = f.step(None, Some(&pulled), t0, dt);
        assert_eq!(c1, vec!["click left".to_string()], "first pull clicks");
        let c2 = f.step(None, Some(&dip), t0 + dt, dt);
        assert!(c2.is_empty(), "the dip itself must not fire");
        let c3 = f.step(None, Some(&pulled), t0 + 2 * dt, dt);
        assert_eq!(c3, vec!["click left".to_string()],
                     "repull within the window = 2nd click (double-click)");
        // a further quick tap continues the burst (triple-click support)
        let c4 = f.step(None, Some(&dip), t0 + 3 * dt, dt);
        assert!(c4.is_empty());
        let c5 = f.step(None, Some(&pulled), t0 + 4 * dt, dt);
        assert_eq!(c5, vec!["click left".to_string()], "3rd quick tap also clicks");
    }

    #[test]
    fn double_tap_outside_window_ignored_until_full_release() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let mut pulled = idle();
        pulled.axis[1].x = 0.8;
        let mut dip = idle();
        dip.axis[1].x = 0.42;

        f.step(None, Some(&pulled), t0, Duration::from_millis(50));
        f.step(None, Some(&dip), t0 + Duration::from_millis(50), Duration::from_millis(50));
        // repull 600 ms after the first click: outside the 400 ms window
        let c = f.step(None, Some(&pulled), t0 + Duration::from_millis(600),
                       Duration::from_millis(50));
        assert!(c.is_empty(), "repull outside the double-tap window must not fire");
        // full release re-arms; a fresh pull then clicks again
        let mut rel = idle();
        rel.axis[1].x = 0.1;
        f.step(None, Some(&rel), t0 + Duration::from_millis(650), Duration::from_millis(50));
        let c2 = f.step(None, Some(&pulled), t0 + Duration::from_millis(700),
                        Duration::from_millis(50));
        assert_eq!(c2, vec!["click left".to_string()],
                     "after full release, a fresh pull clicks");
    }

    #[test]
    fn double_tap_requires_dip_below_band() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let dt = Duration::from_millis(50);
        let mut pulled = idle();
        pulled.axis[1].x = 0.8;
        let mut hold = idle();
        hold.axis[1].x = 0.50; // above double_dip (0.45): not a dip

        f.step(None, Some(&pulled), t0, dt);
        let c = f.step(None, Some(&hold), t0 + dt, dt);
        assert!(c.is_empty());
        let c2 = f.step(None, Some(&pulled), t0 + 2 * dt, dt);
        assert!(c2.is_empty(), "repull without dipping below double_dip must not fire");
    }

    #[test]
    fn double_tap_min_gap_defers_too_fast_retap() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let mut pulled = idle();
        pulled.axis[1].x = 0.8;
        let mut dip = idle();
        dip.axis[1].x = 0.42;

        f.step(None, Some(&pulled), t0, Duration::from_millis(10));
        f.step(None, Some(&dip), t0 + Duration::from_millis(10), Duration::from_millis(10));
        // repull 20 ms after the click: below click_min_gap (30 ms) -> deferred
        let c = f.step(None, Some(&pulled), t0 + Duration::from_millis(20),
                       Duration::from_millis(10));
        assert!(c.is_empty(), "retrap inside the min gap must be deferred");
        // still pulled at +40 ms: gap satisfied -> the deferred click fires
        let c2 = f.step(None, Some(&pulled), t0 + Duration::from_millis(40),
                        Duration::from_millis(10));
        assert_eq!(c2, vec!["click left".to_string()],
                     "deferred click fires once the gap elapses");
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
    fn left_trigger_clicks_with_double_tap() {
        let mut f = Forwarder::new(Config::default());
        let t0 = Instant::now();
        let dt = Duration::from_millis(50);
        let mut pulled = idle();
        pulled.axis[1].x = 0.8; // L2 pulled past click_on
        let mut dip = idle();
        dip.axis[1].x = 0.42;   // partial release into the double-tap band

        let c1 = f.step(Some(&pulled), None, t0, dt);
        assert_eq!(c1, vec!["click left".to_string()], "L2 pull clicks");
        let c2 = f.step(Some(&dip), None, t0 + dt, dt);
        assert!(c2.is_empty(), "the dip alone must not fire");
        let c3 = f.step(Some(&pulled), None, t0 + 2 * dt, dt);
        assert_eq!(c3, vec!["click left".to_string()], "L2 repull = 2nd click");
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
