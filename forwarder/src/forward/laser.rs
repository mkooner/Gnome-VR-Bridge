// Laser pointing: map the right controller's pointing DIRECTION onto the
// screen → absolute pointer coordinates (physical pixels) for the bridge's
// `abs` command.
//
// Why this exists (root cause, 2026-12-10 session forensics):
//   Mutter has ONE pointer state (docs/MUTTER_POINTER_ARCHITECTURE.md).
//   The "VR cursor" the user sees is a laser overlay SteamVR renders in
//   the headset from the controller pose — it is NOT a pointer and has no
//   click state. Before laser mode, controller input moved the pointer
//   only via the right stick, so a trigger click always landed at the
//   physical mouse's position: "VR moves one cursor, clicks work on the
//   other". Driving the single shared pointer from the laser direction
//   makes the two rendered cursors converge into one, and the physical
//   mouse keeps working (shared pointer — last motion wins, by Mutter design).
//
// Geometry — direction-only ("air mouse"), NOT ray/plane intersection:
//   * The screen is an angular map in front of the user: the reference
//     "straight ahead" is the head's YAW direction (pitch/roll ignored so
//     the mapping stays stable when the user tilts their head). Pointing
//     straight ahead → screen center.
//   * A `cone_half_deg` pointing cone around forward maps to the full
//     screen width; the vertical cone follows the screen's aspect ratio so
//     one degree maps to equal physical size on both axes.
//   * The controller's POSITION is irrelevant on purpose: a ray from the
//     controller's actual position would put the pointer below center for
//     a chest-height hold (parallax), forcing an eye-height grip. The
//     direction-only map works from any comfortable hold and is
//     jitter-stable; the SteamVR laser overlay still shows the true ray,
//     and both agree on direction.
//   * Controller forward = −Z column of the OpenVR pose matrix (the same
//     axis the driver's own lasermouse pose binding uses).
//
// All math is pure (unit-testable); `LaserPointer` adds the stateful
// jitter smoothing + deadband gating used by the live loop.

/// Tunables (defaults chosen for a seated desktop replacement; the study
/// logging records hit values so the next session can refine them).
#[derive(Clone, Copy, Debug)]
pub struct LaserCfg {
    /// Half-angle of the pointing cone that maps to the full screen width,
    /// degrees. (The plane distance only mattered for ray intersection;
    /// direction-only mapping is distance-independent.)
    pub cone_half_deg: f32,
    /// EMA factor for hand-jitter smoothing (0..1; 1 = no smoothing).
    pub smooth_alpha: f32,
    /// Minimum movement (px) before an `abs` command is sent.
    pub deadband_px: f64,
    /// Minimum controller-forward·plane-normal before the mapping is
    /// considered valid (rejects pointing behind / parallel to the screen).
    pub min_fwd_dot: f32,
}

impl Default for LaserCfg {
    fn default() -> Self {
        LaserCfg {
            cone_half_deg: 40.0,
            smooth_alpha: 0.35,
            deadband_px: 1.5,
            min_fwd_dot: 0.15,
        }
    }
}

/// OpenVR pose matrix as `[[row][col]; 3]` (openvr crate convention:
/// translation = column 3, forward = −column 2).
pub type Mat34 = [[f32; 4]; 3];

/// (right, up, forward, position) basis vectors of a pose matrix.
fn basis(m: &Mat34) -> ((f32, f32, f32), (f32, f32, f32), (f32, f32, f32), (f32, f32, f32)) {
    (
        (m[0][0], m[1][0], m[2][0]),    // right   = col 0
        (m[0][1], m[1][1], m[2][1]),    // up      = col 1
        (-m[0][2], -m[1][2], -m[2][2]), // forward = −col 2
        (m[0][3], m[1][3], m[2][3]),    // pos     = col 3
    )
}

/// Head yaw direction (x, z), or None when degenerate (looking straight
/// up/down — the yaw is undefined there).
pub fn head_yaw(hmd: &Mat34) -> Option<(f32, f32)> {
    let (_, _, f, _) = basis(hmd);
    let n = (f.0 * f.0 + f.2 * f.2).sqrt();
    if n < 0.2 {
        None
    } else {
        Some((f.0 / n, f.2 / n))
    }
}

/// Pure direction→screen mapping → physical pixels, clamped to the screen.
///
/// `yaw` is the head-yaw reference (x, z) — the caller latches it from the
/// head pose whenever available, so a momentarily invalid head pose does not
/// kill the mapping. None means no reference was ever established.
pub fn raw_hit(yaw: Option<(f32, f32)>, ctl: &Mat34, phys_w: f64, phys_h: f64,
               cfg: &LaserCfg) -> Option<(f64, f64)> {
    let (_, _, cf, _) = basis(ctl);

    // Screen frame: normal = head yaw (vertical reference plane), right =
    // n × world_up, up = world up.
    let (yx, zy) = yaw?;
    let ny = (yx * yx + zy * zy).sqrt();
    if ny < 0.2 {
        return None;
    }
    let n = (yx as f64 / ny as f64, 0.0f64, zy as f64 / ny as f64); // f64 unit normal
    let r = (-n.2, 0.0f64, n.0);        // n × (0,1,0)

    // Angular mapping: project the controller direction onto the plane
    // frame; the tangents (d·axis / d·n) are the pointing angles.
    let dn = cf.0 as f64 * n.0 + cf.2 as f64 * n.2; // dir.y · n.y = 0 (n horizontal)
    if dn < cfg.min_fwd_dot as f64 {
        return None; // pointing behind or (near-)parallel to the screen plane
    }
    let su = (cf.0 as f64 * r.0 + cf.2 as f64 * r.2) / dn; // tan of horizontal angle
    let sv = cf.1 as f64 / dn;                             // tan of vertical angle

    // Cone → screen: full cone half-width maps to the full screen; the
    // vertical cone follows the screen aspect so pixels stay square.
    let tan_cone = cfg.cone_half_deg.to_radians().tan() as f64;
    let tan_cone_v = tan_cone * (phys_h / phys_w);
    let x = (su / tan_cone * 0.5 + 0.5) * phys_w;
    let y = (0.5 - sv / tan_cone_v * 0.5) * phys_h;
    Some((x.clamp(0.0, phys_w), y.clamp(0.0, phys_h)))
}

/// Stateful laser pointer: remembers the last good head yaw, smooths hand
/// jitter (EMA), and gates `abs` commands with a deadband so a still hand
/// does not spam the socket.
pub struct LaserPointer {
    snapped: bool,
    smoothed: Option<(f64, f64)>,
    last_sent: Option<(f64, f64)>,
    last_yaw: Option<(f32, f32)>,
    /// Last computed hit — for beat/study logging.
    pub last_hit: Option<(f64, f64)>,
    /// Consecutive frames where the ray was unusable (tracking lost /
    /// pointing away).
    pub invalid_streak: u32,
    /// Pipeline counters (audit: docs/STEAMVR_GNOME_POINTER_FORWARDING_AUDIT.md):
    /// `step_calls` = movement callbacks invoked (frames with a usable
    /// controller pose); `hits` = pointer position updates generated.
    pub step_calls: u64,
    pub hits: u64,
}

impl LaserPointer {
    pub fn new() -> Self {
        LaserPointer {
            snapped: false,
            smoothed: None,
            last_sent: None,
            last_yaw: None,
            last_hit: None,
            invalid_streak: 0,
            step_calls: 0,
            hits: 0,
        }
    }

    /// Advance one frame. `hmd` is the head pose matrix when valid this
    /// frame (None → reuse the latched yaw reference); `ctl` the controller
    /// pose (the pointer source — must be valid); `phys_w`/`phys_h` the
    /// screen's physical resolution. Returns the value for an `abs` command
    /// when one should be sent this frame.
    pub fn step(&mut self, hmd: Option<&Mat34>, ctl: &Mat34, phys_w: f64,
                phys_h: f64, cfg: &LaserCfg) -> Option<(f64, f64)> {
        self.step_calls += 1;
        // Latch the head yaw whenever the head pose is available; frames
        // without it (tracking flicker / headset idle) reuse the reference.
        if let Some(h) = hmd {
            if let Some(y) = head_yaw(h) {
                self.last_yaw = Some(y);
            }
        }
        let raw = match raw_hit(self.last_yaw, ctl, phys_w, phys_h, cfg) {
            Some(r) => r,
            None => {
                self.invalid_streak += 1;
                return None;
            }
        };
        self.invalid_streak = 0;
        self.hits += 1;
        self.last_hit = Some(raw);

        // EMA smoothing (first hit snaps — no stale initial value).
        let a = cfg.smooth_alpha.clamp(0.05, 1.0) as f64;
        let s = if !self.snapped || self.smoothed.is_none() {
            raw
        } else {
            let (ox, oy) = self.smoothed.unwrap();
            (a * raw.0 + (1.0 - a) * ox, a * raw.1 + (1.0 - a) * oy)
        };
        self.snapped = true;
        self.smoothed = Some(s);

        // Deadband gate: only send when the pointer actually moved.
        let moved = match self.last_sent {
            None => true,
            Some((lx, ly)) => (s.0 - lx).hypot(s.1 - ly) >= cfg.deadband_px,
        };
        if moved {
            self.last_sent = Some(s);
            Some(s)
        } else {
            None
        }
    }

    /// Call periodically: after a long invalid streak, forget the smoothed
    /// value so re-acquisition snaps to the new position instead of gliding
    /// from a stale one.
    pub fn reset_smoothing(&mut self) {
        if self.invalid_streak > 30 {
            self.smoothed = None;
            self.snapped = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a pose matrix [[row][col];3] from basis vectors.
    /// forward = −col 2 (OpenVR convention), translation = col 3.
    fn mat(right: (f32, f32, f32), up: (f32, f32, f32),
           fwd: (f32, f32, f32), pos: (f32, f32, f32)) -> Mat34 {
        [
            [right.0, up.0, -fwd.0, pos.0],
            [right.1, up.1, -fwd.1, pos.1],
            [right.2, up.2, -fwd.2, pos.2],
        ]
    }

    fn ident(pos: (f32, f32, f32)) -> Mat34 {
        mat((1.0, 0.0, 0.0), (0.0, 1.0, 0.0), (0.0, 0.0, -1.0), pos)
    }

    fn right_of(fwd: (f32, f32, f32), up: (f32, f32, f32)) -> (f32, f32, f32) {
        // fwd × up: (0,0,−1)×(0,1,0) = (1,0,0) ✓
        (fwd.1 * up.2 - fwd.2 * up.1,
         fwd.2 * up.0 - fwd.0 * up.2,
         fwd.0 * up.1 - fwd.1 * up.0)
    }

    /// Rotate a (forward, right) frame around world Y by `deg`
    /// (positive = toward −X, i.e. left when facing −Z).
    fn yaw_frame(deg: f32) -> ((f32, f32, f32), (f32, f32, f32)) {
        let (s, c) = deg.to_radians().sin_cos();
        let f = (0.0f32, 0.0, -1.0);
        let r = right_of(f, (0.0, 1.0, 0.0));
        let rot = |v: (f32, f32, f32)| (v.0 * c + v.2 * s, v.1, -v.0 * s + v.2 * c);
        (rot(f), rot(r))
    }

    /// Yaw reference of a head matrix facing −Z (the common test case).
    fn yaw_ahead() -> Option<(f32, f32)> {
        Some((0.0, -1.0))
    }

    const W: f64 = 3840.0;
    const H: f64 = 2160.0;

    #[test]
    fn pointing_straight_ahead_maps_to_screen_center() {
        let cfg = LaserCfg::default();
        let ctl = ident((0.2, 1.2, -0.3));
        let (x, y) = raw_hit(yaw_ahead(), &ctl, W, H, &cfg).unwrap();
        assert!((x - W / 2.0).abs() < 1.0, "x={x}");
        assert!((y - H / 2.0).abs() < 1.0, "y={y}");
    }

    #[test]
    fn position_does_not_matter_direction_only() {
        let cfg = LaserCfg::default();
        let low = ident((0.3, 1.0, -0.2));
        let high = ident((0.3, 1.7, -0.2));
        let a = raw_hit(yaw_ahead(), &low, W, H, &cfg).unwrap();
        let b = raw_hit(yaw_ahead(), &high, W, H, &cfg).unwrap();
        assert!((a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01);
    }

    #[test]
    fn cone_edge_maps_to_screen_edge() {
        let cfg = LaserCfg::default(); // ±40° cone
        let (f, r) = yaw_frame(40.0); // 40° to the left
        let ctl = mat(r, (0.0, 1.0, 0.0), f, (0.0, 1.4, 0.0));
        let (x, _y) = raw_hit(yaw_ahead(), &ctl, W, H, &cfg).unwrap();
        assert!(x.abs() < 2.0, "40° left should land at the left edge, x={x}");
    }

    #[test]
    fn pointing_up_maps_toward_top_and_is_clamped() {
        let cfg = LaserCfg::default();
        // pitch 40° up: vertical cone is ≈25° for 16:9 → beyond the top edge
        let s = 40.0f32.to_radians().sin();
        let c = 40.0f32.to_radians().cos();
        let ctl = mat((1.0, 0.0, 0.0), (0.0, c, s), (0.0, s, -c), (0.0, 1.4, 0.0));
        let (_x, y) = raw_hit(yaw_ahead(), &ctl, W, H, &cfg).unwrap();
        assert_eq!(y, 0.0, "y={y}");
    }

    #[test]
    fn pointing_down_maps_toward_bottom_and_is_clamped() {
        let cfg = LaserCfg::default();
        let s = 40.0f32.to_radians().sin();
        let c = 40.0f32.to_radians().cos();
        let ctl = mat((1.0, 0.0, 0.0), (0.0, c, -s), (0.0, -s, -c), (0.0, 1.4, 0.0));
        let (_x, y) = raw_hit(yaw_ahead(), &ctl, W, H, &cfg).unwrap();
        assert_eq!(y, H, "y={y}");
    }

    #[test]
    fn ray_away_from_plane_returns_none() {
        let cfg = LaserCfg::default();
        // controller facing +Z (behind the user)
        let ctl = mat((1.0, 0.0, 0.0), (0.0, 1.0, 0.0), (0.0, 0.0, 1.0), (0.0, 1.4, 0.0));
        assert!(raw_hit(yaw_ahead(), &ctl, W, H, &cfg).is_none());
    }

    #[test]
    fn ray_parallel_to_plane_returns_none() {
        let cfg = LaserCfg::default();
        // controller pointing straight up (parallel to the screen plane)
        let ctl = mat((1.0, 0.0, 0.0), (0.0, 0.0, 1.0), (0.0, 1.0, 0.0), (0.0, 1.4, 0.0));
        assert!(raw_hit(yaw_ahead(), &ctl, W, H, &cfg).is_none());
    }

    #[test]
    fn no_yaw_reference_returns_none() {
        let cfg = LaserCfg::default();
        let ctl = ident((0.0, 1.4, 0.0));
        assert!(raw_hit(None, &ctl, W, H, &cfg).is_none());
    }

    #[test]
    fn degenerate_head_yaw_yields_no_reference() {
        // head looking straight down: forward = (0, −1, 0) → yaw undefined
        let hmd_down = mat((1.0, 0.0, 0.0), (0.0, 0.0, 1.0), (0.0, -1.0, 0.0), (0.0, 1.6, 0.0));
        assert!(head_yaw(&hmd_down).is_none());
    }

    #[test]
    fn yaw_latch_survives_invalid_head_frames() {
        // 2026-12-10 session lesson: the head pose can be momentarily
        // invalid while the controller is live — the latched yaw must keep
        // the mapping working instead of killing it.
        let mut lp = LaserPointer::new();
        let cfg = LaserCfg { smooth_alpha: 1.0, deadband_px: 0.0, ..Default::default() };
        let hmd = ident((0.0, 1.6, 0.0));
        let ctl = ident((0.2, 1.4, -0.3));
        assert!(lp.step(Some(&hmd), &ctl, W, H, &cfg).is_some());
        let sent = lp.last_sent.unwrap();
        // head pose unavailable this frame (None) — latched yaw still maps
        let out = lp.step(None, &ctl, W, H, &cfg);
        // same direction, smoothing off, deadband off → same position;
        // deadband 0.0 means "send everything", so Some at the same spot
        assert!(out.is_some());
        let (ox, oy) = out.unwrap();
        assert!((ox - sent.0).abs() < 0.01 && (oy - sent.1).abs() < 0.01);
    }

    #[test]
    fn head_yaw_follows_the_head() {
        // head turned 90° left (facing −X)
        let (f, _) = yaw_frame(90.0);
        let hmd = mat((0.0, 0.0, -1.0), (0.0, 1.0, 0.0), f, (0.0, 1.6, 0.0));
        let y = head_yaw(&hmd).unwrap();
        assert!((y.0 + 1.0).abs() < 0.01 && y.1.abs() < 0.01, "yaw={y:?}");
    }

    #[test]
    fn head_yaw_rotates_the_screen_with_it() {
        // head turned 60° left; a controller still facing the OLD forward
        // (−Z) now points 60° to the right of the new screen frame →
        // beyond the ±40° cone → clamped to the right edge.
        let cfg = LaserCfg::default();
        let (f, _) = yaw_frame(60.0);
        let hmd = mat((0.0, 0.0, -1.0), (0.0, 1.0, 0.0), f, (0.0, 1.6, 0.0));
        let yaw = head_yaw(&hmd);
        let ctl = ident((0.0, 1.4, 0.0)); // facing −Z
        let (x, _y) = raw_hit(yaw, &ctl, W, H, &cfg).unwrap();
        assert!((x - W).abs() < 2.0, "x={x}");
        // at exactly 90° the direction is parallel to the plane → None
        let (f90, _) = yaw_frame(90.0);
        let hmd90 = mat((0.0, 0.0, -1.0), (0.0, 1.0, 0.0), f90, (0.0, 1.6, 0.0));
        assert!(raw_hit(head_yaw(&hmd90), &ctl, W, H, &cfg).is_none());
    }

    #[test]
    fn deadband_gates_idle_frames_and_smooths_jitter() {
        let mut lp = LaserPointer::new();
        let cfg = LaserCfg { smooth_alpha: 0.5, deadband_px: 1.5, ..Default::default() };
        let hmd = ident((0.0, 1.6, 0.0));
        let ctl_a = ident((0.2, 1.4, -0.3));
        let (f, r) = yaw_frame(5.0);
        let ctl_b = mat(r, (0.0, 1.0, 0.0), f, (0.2, 1.4, -0.3));

        // first hit always sends (no stale position to compare against)
        assert!(lp.step(Some(&hmd), &ctl_a, W, H, &cfg).is_some());
        let sent = lp.last_sent.unwrap();
        // identical frame again → within deadband → no command
        assert!(lp.step(Some(&hmd), &ctl_a, W, H, &cfg).is_none());
        // moved > deadband → command
        let out = lp.step(Some(&hmd), &ctl_b, W, H, &cfg).unwrap();
        assert!((out.0 - sent.0).abs() > 1.5 || (out.1 - sent.1).abs() > 1.5);
        // smoothing: emitted x stays between the old and the new raw hit
        let raw_b = raw_hit(lp.last_yaw, &ctl_b, W, H, &cfg).unwrap();
        let lo = sent.0.min(raw_b.0);
        let hi = sent.0.max(raw_b.0);
        assert!(out.0 >= lo - 0.01 && out.0 <= hi + 0.01, "EMA out of bounds");
    }

    #[test]
    fn invalid_ray_holds_position_and_tracks_streak() {
        let mut lp = LaserPointer::new();
        let cfg = LaserCfg::default();
        let hmd = ident((0.0, 1.6, 0.0));
        let good = ident((0.2, 1.4, -0.3));
        let away = mat((1.0, 0.0, 0.0), (0.0, 1.0, 0.0), (0.0, 0.0, 1.0), (0.0, 1.4, 0.0));
        assert!(lp.step(Some(&hmd), &good, W, H, &cfg).is_some());
        assert!(lp.step(Some(&hmd), &away, W, H, &cfg).is_none()); // pointing away
        assert_eq!(lp.invalid_streak, 1);
        lp.reset_smoothing();
        assert!(lp.smoothed.is_some()); // streak ≤ 30: keep smoothing state
        for _ in 0..40 {
            lp.step(Some(&hmd), &away, W, H, &cfg);
        }
        lp.reset_smoothing();
        assert!(lp.smoothed.is_none()); // long loss: forget, snap on re-acquire
    }

    #[test]
    fn aspect_ratio_keeps_pixels_square() {
        // The same pointing angle on a 16:9 and a 4:3 screen (same width)
        // must land the same PIXEL DISTANCE from center — the vertical cone
        // scales with aspect, so one degree maps to equal physical size on
        // both axes (no stretching).
        let cfg = LaserCfg::default();
        let s = 20.0f32.to_radians().sin();
        let c = 20.0f32.to_radians().cos();
        let ctl = mat((1.0, 0.0, 0.0), (0.0, c, s), (0.0, s, -c), (0.0, 1.4, 0.0));
        let (_, y169) = raw_hit(yaw_ahead(), &ctl, 3840.0, 2160.0, &cfg).unwrap();
        let (_, y43) = raw_hit(yaw_ahead(), &ctl, 3840.0, 2880.0, &cfg).unwrap();
        let d169 = (2160.0 / 2.0 - y169).abs();
        let d43 = (2880.0 / 2.0 - y43).abs();
        assert!((d169 - d43).abs() < 1.0,
                "center distance differs: {d169} vs {d43}");
    }
}
