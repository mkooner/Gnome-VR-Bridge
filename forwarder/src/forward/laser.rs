// SPDX-License-Identifier: GPL-3.0-only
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
//   * Pointing direction = the controller's AIM axis, NOT the raw pose
//     forward. The pose the runtime reports for the PSVR2 Sense is the
//     driver's "root"; the driver's own pose chain (pssense_driver.c,
//     T_steamvrroot_xraim = X-rot(−39.4°)) puts the aim axis 39.4° below
//     the root's forward, around the root's right axis. Using the raw
//     forward (the 2026-12-10 17:56 session) reported every aim ~39° too
//     high: X still tracked (rotation about the right axis preserves the
//     horizontal azimuth) but Y saturated the top edge — "moves only on
//     X, locked to the top row".
//
// All math is pure (unit-testable); `LaserPointer` adds the stateful
// jitter smoothing + deadband gating used by the live loop.

/// PSVR2 Sense: angle (deg) between the reported root pose's forward axis
/// and the controller's true aim axis, from the driver's pose chain
/// (T_steamvrroot_xraim = X-rot(−39.4°): aim = root · X-rot(−39.4°)).
pub const PSVR2_AIM_TILT_DEG: f32 = 39.4;

/// Tunables (defaults chosen for a seated desktop replacement; the study
/// logging records hit values so the next session can refine them).
#[derive(Clone, Copy, Debug)]
pub struct LaserCfg {
    /// Half-angle of the pointing cone that maps to the full screen width,
    /// degrees. (The plane distance only mattered for ray intersection;
    /// direction-only mapping is distance-independent.)
    pub cone_half_deg: f32,
    /// EMA factor for hand-jitter smoothing (0..1; 1 = no smoothing).
    ///
    /// Default 1.0 — RAW passthrough, NO smoothing. The XSECT UV is the same
    /// ray/overlay intersection SteamVR draws the laser splat from, so the
    /// splat and the UV jitter together: hand tremor is signal, not noise,
    /// and the cursor MUST track it to stay on the splat. Any EMA < 1 is a
    /// low-pass filter on a signal the splat follows exactly — it breaks the
    /// 1:1 alignment twice over: the cursor LAGS the splat while the laser
    /// moves (measured ~24px at alpha 0.35 on a fast sweep) and DIVERGES from
    /// the trembling splat while aiming (the splat shakes, the smoothed
    /// cursor does not). "Perfect 1:1 with the laser" (the user's rule:
    /// aligned at the calibrate point, holds always) is only achievable at
    /// alpha = 1.0; the deadband below is the sole filter left.
    pub smooth_alpha: f32,
    /// Minimum movement (px) before an `abs` command is sent.
    ///
    /// 0.5px: tight enough that the cursor is never further than half a pixel
    /// from the splat while aiming, loose enough to still gate true rest
    /// (XSECT events only fire on movement, so a perfectly still hand sends
    /// nothing regardless).
    pub deadband_px: f64,
    /// Minimum controller-forward·plane-normal before the mapping is
    /// considered valid (rejects pointing behind / parallel to the screen).
    pub min_fwd_dot: f32,
}

impl Default for LaserCfg {
    fn default() -> Self {
        LaserCfg {
            cone_half_deg: 40.0,
            smooth_alpha: 1.0,
            deadband_px: 0.5,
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

/// The controller's pointing (AIM) direction from its pose matrix.
///
/// The runtime reports the PSVR2 Sense driver's ROOT pose; the driver's own
/// pose chain places the aim axis at X-rot(−39.4°) from the root
/// (pssense_driver.c: T_steamvrroot_xraim), i.e. aim = root · X-rot(−39.4°).
/// Expanding that rotation on the root basis (right = col 0, up = col 1,
/// forward = −col 2): aim = forward·cos(tilt) − up·sin(tilt) — the forward
/// axis tilted `PSVR2_AIM_TILT_DEG` downward around the right axis. The
/// rotation leaves the horizontal azimuth unchanged, which is why the raw
/// forward mapped X correctly but pinned Y to the top edge (2026-12-10
/// 17:56 session).
pub fn aim_forward(ctl: &Mat34) -> (f32, f32, f32) {
    let (_, u, f, _) = basis(ctl);
    let (s, c) = PSVR2_AIM_TILT_DEG.to_radians().sin_cos();
    (f.0 * c - u.0 * s, f.1 * c - u.1 * s, f.2 * c - u.2 * s)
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
    let cf = aim_forward(ctl);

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
    //
    // Clamp to W−1 / H−1, NOT W / H: the valid absolute-pointer range is
    // [0, W) × [0, H) — Mutter APPLIES values < H (truncating to H−1) but
    // DISCARDS events at exactly H and above (boundary mapped 2026-12-10:
    // y=1727.9 → applied at 1727; y=1728.0 → discarded, pointer frozen at
    // its previous position). Clamping inclusively made every aim at or
    // beyond the bottom/right edge emit an undeliverable coordinate.
    let tan_cone = cfg.cone_half_deg.to_radians().tan() as f64;
    let tan_cone_v = tan_cone * (phys_h / phys_w);
    let x = (su / tan_cone * 0.5 + 0.5) * phys_w;
    let y = (0.5 - sv / tan_cone_v * 0.5) * phys_h;
    Some((x.clamp(0.0, phys_w - 1.0), y.clamp(0.0, phys_h - 1.0)))
}

/// Stateful laser pointer: remembers the last good head yaw, smooths hand
/// jitter (EMA), and gates `abs` commands with a deadband so a still hand
/// does not spam the socket.
pub struct LaserPointer {
    snapped: bool,
    smoothed: Option<(f64, f64)>,
    /// Last `abs` position SENT to the pointer (post-EMA, post-deadband) —
    /// where the pointer is as far as my code knows. Pub: the click-edge log
    /// reports this (with `last_sent_at`) so a click landing on a STALE
    /// position is visible in the journal at a glance.
    pub last_sent: Option<(f64, f64)>,
    /// When `last_sent` was sent — its age exposes stale-position clicks.
    pub last_sent_at: Option<std::time::Instant>,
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
            last_sent_at: None,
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
        self.feed_raw(raw, cfg)
    }

    /// Feed a raw screen-space hit through the shared EMA + deadband pipeline
    /// and return the value for an `abs` command this frame (None inside the
    /// deadband). In the live loop the ONLY source is the XSECT probe's
    /// UV→screen affine (the laser's TRUE position on the virtual screen):
    /// the cone mapping (`step`, above) was removed from the pointer path by
    /// the 2026-12-11 pointing gate — a cone position is not a real "point"
    /// (it is fabricated from raw direction even when the ray is nowhere
    /// near the screen), so it must never move the cursor. `step` remains
    /// for tests and session replay. The caller owns `step_calls` (a frame
    /// with a usable pose); this does not bump it.
    pub fn feed_raw(&mut self, raw: (f64, f64), cfg: &LaserCfg) -> Option<(f64, f64)> {
        self.invalid_streak = 0;
        self.hits += 1;
        self.last_hit = Some(raw);

        // A FRESH hit (first after release()/long-loss reset) always emits,
        // regardless of the deadband: re-acquiring means "I am pointing here
        // NOW", and the cursor must snap to the laser — even when the re-
        // acquire position is within the deadband of the PRE-release
        // last_sent (the 2026-12-11 re-acquire hole: a mouse yank while
        // released + re-pointing at the exact same spot with a still hand
        // would otherwise leave the cursor stranded, because the deadband
        // references the stale pre-release position).
        let fresh = !self.snapped;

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
        let moved = fresh || match self.last_sent {
            None => true,
            Some((lx, ly)) => (s.0 - lx).hypot(s.1 - ly) >= cfg.deadband_px,
        };
        if moved {
            self.last_sent = Some(s);
            self.last_sent_at = Some(std::time::Instant::now());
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

    /// Record a frame whose right-controller pose PASSED the caller's pose
    /// gate (usable: valid + OK/fallback-rotation-only). The streak counts
    /// CONSECUTIVE unusable frames — the live loop increments it when the
    /// pose gate fails, so a usable frame must end it. Pre-fix the streak
    /// only ever went UP: the beat logged a frozen `invalid×883` for the
    /// rest of a session while `trk=R:OK` (2026-12-11 22:06→22:11), because
    /// nothing reset it on pose recovery.
    pub fn note_pose_usable(&mut self) {
        self.invalid_streak = 0;
    }

    /// The laser is NOT pointing at the virtual screen (the ray missed the
    /// desktop view). Release the pointer: forget the EMA smoothing state so
    /// the next hit SNAPS to the new position instead of gliding from a stale
    /// one. No `abs` is sent here — the caller emits nothing this frame, so the
    /// physical mouse keeps the pointer uncontested. (2026-12-11 pointing gate.)
    ///
    /// `last_hit` is cleared too: `force_emit` falls back to it, and a
    /// released pointer must NOT be resurrectable by the re-assert paths
    /// (offset-change, drift servo) — that would let a stale position fight
    /// the physical mouse. `last_sent` stays: it is where the pointer LAST
    /// was (deadband reference + click-staleness log), not a source.
    pub fn release(&mut self) {
        self.snapped = false;
        self.smoothed = None;
        self.last_hit = None;
    }

    /// Force-emit the current smoothed position, bypassing the deadband.
    ///
    /// Used when the dial-in offset changes: the deadband would otherwise
    /// suppress the `abs` while the hand is still, so the offset change would
    /// be invisible until the controller moved. Forcing a re-send makes the
    /// offset respond immediately (the arrow steps by the offset delta even
    /// with a perfectly still hand). Returns the pre-offset position (the
    /// caller applies the offset) and refreshes `last_sent` so the next
    /// frame's deadband references this position.
    pub fn force_emit(&mut self) -> Option<(f64, f64)> {
        let s = self.smoothed.or(self.last_hit)?;
        self.last_sent = Some(s);
        self.last_sent_at = Some(std::time::Instant::now());
        Some(s)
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

    /// Root pose matrix whose AIM direction is `aim` (unit): the mapping
    /// under test consumes the aim, so the root's forward/up axes are the
    /// aim rotated back by PSVR2_AIM_TILT_DEG around the right axis
    /// (inverse of aim = f·cos − u·sin). `w` is any unit vector ⊥ `aim`;
    /// it fixes the roll.
    fn root_with_aim(aim: (f32, f32, f32), w: (f32, f32, f32),
                     pos: (f32, f32, f32)) -> Mat34 {
        let (s, c) = PSVR2_AIM_TILT_DEG.to_radians().sin_cos();
        let f = (c * aim.0 + s * w.0, c * aim.1 + s * w.1, c * aim.2 + s * w.2);
        let u = (c * w.0 - s * aim.0, c * w.1 - s * aim.1, c * w.2 - s * aim.2);
        let r = right_of(f, u); // f × u = right (identity check above)
        mat(r, u, f, pos)
    }

    /// Root matrix from a logged root-forward vector (the study lines
    /// record only forward), assuming no roll: up = the world-up component
    /// perpendicular to fwd. Used to replay live-session data.
    fn root_from_logged_fwd(fwd: (f32, f32, f32)) -> Mat34 {
        let d = fwd.1; // fwd · world_up
        let mut u = (-fwd.0 * d, 1.0 - fwd.1 * d, -fwd.2 * d);
        let n = (u.0 * u.0 + u.1 * u.1 + u.2 * u.2).sqrt();
        u = (u.0 / n, u.1 / n, u.2 / n);
        let r = right_of(fwd, u);
        mat(r, u, fwd, (0.0, 1.4, 0.0))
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
        let ctl = root_with_aim((0.0, 0.0, -1.0), (1.0, 0.0, 0.0), (0.2, 1.2, -0.3));
        let (x, y) = raw_hit(yaw_ahead(), &ctl, W, H, &cfg).unwrap();
        assert!((x - W / 2.0).abs() < 1.0, "x={x}");
        assert!((y - H / 2.0).abs() < 1.0, "y={y}");
    }

    #[test]
    fn position_does_not_matter_direction_only() {
        let cfg = LaserCfg::default();
        let low = root_with_aim((0.0, 0.0, -1.0), (1.0, 0.0, 0.0), (0.3, 1.0, -0.2));
        let high = root_with_aim((0.0, 0.0, -1.0), (1.0, 0.0, 0.0), (0.3, 1.7, -0.2));
        let a = raw_hit(yaw_ahead(), &low, W, H, &cfg).unwrap();
        let b = raw_hit(yaw_ahead(), &high, W, H, &cfg).unwrap();
        assert!((a.0 - b.0).abs() < 0.01 && (a.1 - b.1).abs() < 0.01);
    }

    #[test]
    fn cone_edge_maps_to_screen_edge() {
        let cfg = LaserCfg::default(); // ±40° cone
        let (f, _r) = yaw_frame(40.0); // 40° to the left
        let ctl = root_with_aim(f, (0.0, 1.0, 0.0), (0.0, 1.4, 0.0));
        let (x, _y) = raw_hit(yaw_ahead(), &ctl, W, H, &cfg).unwrap();
        assert!(x.abs() < 2.0, "40° left should land at the left edge, x={x}");
    }

    #[test]
    fn pointing_up_maps_toward_top_and_is_clamped() {
        let cfg = LaserCfg::default();
        // aim 40° up: vertical cone is ≈25° for 16:9 → beyond the top edge
        let s = 40.0f32.to_radians().sin();
        let c = 40.0f32.to_radians().cos();
        let ctl = root_with_aim((0.0, s, -c), (0.0, c, s), (0.0, 1.4, 0.0));
        let (_x, y) = raw_hit(yaw_ahead(), &ctl, W, H, &cfg).unwrap();
        assert_eq!(y, 0.0, "y={y}");
    }

    #[test]
    fn pointing_down_maps_toward_bottom_and_is_clamped() {
        let cfg = LaserCfg::default();
        let s = 40.0f32.to_radians().sin();
        let c = 40.0f32.to_radians().cos();
        let ctl = root_with_aim((0.0, -s, -c), (0.0, c, -s), (0.0, 1.4, 0.0));
        let (_x, y) = raw_hit(yaw_ahead(), &ctl, W, H, &cfg).unwrap();
        // Clamp is EXCLUSIVE of the max: Mutter discards absolute events at
        // exactly H and above (boundary mapped 2026-12-10), so the lowest
        // deliverable position is H−1.
        assert_eq!(y, H - 1.0, "y={y}");
    }

    #[test]
    fn emitted_positions_are_always_deliverable() {
        // Regression (2026-12-10 sweep): the valid absolute range is
        // [0, W) × [0, H); an event at exactly W/H is DISCARDED by Mutter
        // and the pointer freezes. No aim direction may ever emit one.
        let cfg = LaserCfg::default();
        let pitches = [-80.0f32, -40.0, -25.3, 0.0, 25.3, 40.0, 80.0];
        let yaws = [-80.0f32, -40.0, 0.0, 40.0, 80.0];
        for p in pitches {
            for yw in yaws {
                let (pr, yr) = (p.to_radians(), yw.to_radians());
                let aim = (yr.sin() * pr.cos(), pr.sin(), -yr.cos() * pr.cos());
                let ctl = root_with_aim(aim, (0.0, 1.0, 0.0), (0.0, 1.4, 0.0));
                if let Some((x, y)) = raw_hit(yaw_ahead(), &ctl, W, H, &cfg) {
                    assert!(x >= 0.0 && x < W, "x={x} not deliverable (aim {yw},{p})");
                    assert!(y >= 0.0 && y < H, "y={y} not deliverable (aim {yw},{p})");
                }
            }
        }
    }

    /// Screen-edge saturation (2026-12-10 edge-audit): there are NO bounds
    /// on pointer movement other than the screen itself — an aim beyond the
    /// cone on BOTH axes must land exactly on the corner (the last
    /// deliverable pixel), and the pointer stays pinned there while the aim
    /// points past the edge. Vertical cone half-width ≈ 25.3° (16:9), so
    /// ±50° pitch and ±45° yaw are past both cones.
    #[test]
    fn beyond_cone_aims_saturate_at_screen_corners() {
        let cfg = LaserCfg::default();
        let corners = [
            (45.0f32, 50.0f32, W - 1.0, 0.0),     // upper-right
            (-45.0, 50.0, 0.0, 0.0),              // upper-left
            (45.0, -50.0, W - 1.0, H - 1.0),      // lower-right
            (-45.0, -50.0, 0.0, H - 1.0),         // lower-left
        ];
        for (yaw, pitch, ex, ey) in corners {
            let (pr, yr) = (pitch.to_radians(), yaw.to_radians());
            let aim = (yr.sin() * pr.cos(), pr.sin(), -yr.cos() * pr.cos());
            let ctl = root_with_aim(aim, (0.0, 1.0, 0.0), (0.25, 1.1, -0.35));
            let (x, y) = raw_hit(yaw_ahead(), &ctl, W, H, &cfg).unwrap();
            assert!((x - ex).abs() < 1e-6 && (y - ey).abs() < 1e-6,
                    "aim ({yaw},{pitch}) → ({x},{y}), want corner ({ex},{ey})");
        }
    }

    #[test]
    fn ray_away_from_plane_returns_none() {
        let cfg = LaserCfg::default();
        // controller aiming +Z (behind the user)
        let ctl = root_with_aim((0.0, 0.0, 1.0), (1.0, 0.0, 0.0), (0.0, 1.4, 0.0));
        assert!(raw_hit(yaw_ahead(), &ctl, W, H, &cfg).is_none());
    }

    #[test]
    fn ray_parallel_to_plane_returns_none() {
        let cfg = LaserCfg::default();
        // controller aiming straight up (parallel to the screen plane)
        let ctl = root_with_aim((0.0, 1.0, 0.0), (0.0, 0.0, -1.0), (0.0, 1.4, 0.0));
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
        let ctl_a = root_with_aim((0.0, 0.0, -1.0), (1.0, 0.0, 0.0), (0.2, 1.4, -0.3));
        let (f, _r) = yaw_frame(5.0);
        let ctl_b = root_with_aim(f, (0.0, 1.0, 0.0), (0.2, 1.4, -0.3));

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

    /// Perfect 1:1 tracking (2026-12-11): the live pointer path is XSECT UV →
    /// screen with RAW passthrough (default cfg: alpha 1.0, deadband 0.5px).
    /// The splat is drawn from the same ray/overlay intersection as the UV,
    /// so every emitted position must EQUAL the raw hit of that frame — no
    /// lag while moving, exact convergence while holding. This pins the two
    /// properties the alpha-0.35 EMA broke (lag while moving, divergence from
    /// the trembling splat while aiming).
    #[test]
    fn raw_passthrough_tracks_the_splat_exactly() {
        let mut lp = LaserPointer::new();
        let cfg = LaserCfg::default(); // alpha 1.0, deadband 0.5
        assert_eq!(cfg.smooth_alpha, 1.0, "default must be raw passthrough");

        // 1) MOVING: every emitted position equals the frame's raw hit —
        // zero lag, even on a fast sweep (the old EMA trailed ~24px here).
        let mut prev: Option<(f64, f64)> = None;
        for i in 0..60 {
            let t = i as f64 / 60.0;
            let raw = (1536.0 + 1200.0 * (2.0 * std::f64::consts::PI * t).sin(),
                       864.0 + 700.0 * (2.0 * std::f64::consts::PI * 0.7 * t).cos());
            if let Some(out) = lp.feed_raw(raw, &cfg) {
                assert!((out.0 - raw.0).abs() < 1e-9 && (out.1 - raw.1).abs() < 1e-9,
                        "lag on frame {i}: emitted {out:?} != raw {raw:?}");
                prev = Some(out);
            }
        }
        assert!(prev.is_some(), "sweep must emit");

        // 2) HOLDING with hand tremor: the cursor follows the trembling raw
        // hit (the splat trembles with it) — emitted positions never drift
        // away from the raw sequence by more than the deadband.
        lp.release();
        let mut rng = 0x5eedu64;
        let mut jitterous = |(mut x): u64| { // xorshift for a deterministic tremor
            x ^= x << 13; x ^= x >> 7; x ^= x << 17; x
        };
        let center = (1000.0, 800.0);
        for _ in 0..200 {
            rng = jitterous(rng);
            let jx = (rng % 1001) as f64 / 1000.0 - 0.5; // ±0.5px tremor
            rng = jitterous(rng);
            let jy = (rng % 1001) as f64 / 1000.0 - 0.5;
            let raw = (center.0 + jx, center.1 + jy);
            if let Some(out) = lp.feed_raw(raw, &cfg) {
                let d = (out.0 - raw.0).hypot(out.1 - raw.1);
                assert!(d < 1e-9, "hold: emitted {out:?} != raw {raw:?}");
            }
        }
        // final emitted position is within the deadband of the hold center
        let sent = lp.last_sent.unwrap();
        assert!((sent.0 - center.0).hypot(sent.1 - center.1) <= cfg.deadband_px + 1.0);
    }

    /// The 2026-12-11 re-acquire hole: after release() (ray off the virtual
    /// screen), the deadband still references the PRE-release last_sent. A
    /// mouse yank while released + re-pointing at the exact same spot with a
    /// still hand would suppress the snap (|raw − last_sent| < deadband) and
    /// strand the cursor. A fresh hit must ALWAYS emit — re-acquiring means
    /// "pointing here NOW", and the cursor must snap to the laser.
    #[test]
    fn reacquire_after_release_snaps_even_within_deadband() {
        let mut lp = LaserPointer::new();
        let cfg = LaserCfg::default();
        let spot = (1500.0, 900.0);

        // pointing: first hit emits, identical frames are deadband-gated
        assert!(lp.feed_raw(spot, &cfg).is_some());
        assert!(lp.feed_raw(spot, &cfg).is_none(), "still hand: deadband holds");

        // ray leaves the screen → release (the live loop calls this every
        // miss frame). The physical mouse yanks the cursor meanwhile —
        // invisible to the forwarder; last_sent stays at the old spot.
        lp.release();
        assert!(lp.smoothed.is_none() && !lp.snapped);

        // re-point at the EXACT same spot with a still hand: the raw hit is
        // within the deadband of the stale last_sent — but the fresh snap
        // must still emit, pulling the cursor back onto the laser.
        let out = lp.feed_raw(spot, &cfg);
        assert!(out.is_some(), "re-acquire must snap, not strand the cursor");
        let (x, y) = out.unwrap();
        assert!((x - spot.0).abs() < 1e-9 && (y - spot.1).abs() < 1e-9);
        // and subsequent still frames are gated again (no spam)
        assert!(lp.feed_raw(spot, &cfg).is_none());

        // same guarantee after a long invalid streak (reset_smoothing path)
        lp.invalid_streak = 31;
        lp.reset_smoothing();
        assert!(lp.smoothed.is_none());
        assert!(lp.feed_raw(spot, &cfg).is_some(),
                "re-acquire after long loss must also snap");
    }

    #[test]
    fn invalid_ray_holds_position_and_tracks_streak() {
        let mut lp = LaserPointer::new();
        let cfg = LaserCfg::default();
        let hmd = ident((0.0, 1.6, 0.0));
        let good = ident((0.2, 1.4, -0.3));
        let away = root_with_aim((0.0, 0.0, 1.0), (1.0, 0.0, 0.0), (0.0, 1.4, 0.0));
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

    /// Bug B (2026-12-12): the pose-gated streak only ever went UP pre-fix —
    /// a usable pose must end it, or the beat logs a frozen `invalid×N` for
    /// the rest of the session (2026-12-11: ×883 frozen while trk=R:OK).
    #[test]
    fn pose_recovery_ends_the_invalid_streak() {
        let mut lp = LaserPointer::new();
        lp.invalid_streak = 883; // the exact frozen value from the 22:06 session
        lp.note_pose_usable();
        assert_eq!(lp.invalid_streak, 0, "a usable pose ends the streak");
        // and the streak still accumulates again on the next unusable frames
        lp.invalid_streak += 1;
        assert_eq!(lp.invalid_streak, 1);
        // feed_raw (a real hit) also ends it — both paths must agree
        lp.invalid_streak = 50;
        let cfg = LaserCfg::default();
        lp.feed_raw((100.0, 100.0), &cfg);
        assert_eq!(lp.invalid_streak, 0);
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
        let ctl = root_with_aim((0.0, s, -c), (0.0, c, s), (0.0, 1.4, 0.0));
        let (_, y169) = raw_hit(yaw_ahead(), &ctl, 3840.0, 2160.0, &cfg).unwrap();
        let (_, y43) = raw_hit(yaw_ahead(), &ctl, 3840.0, 2880.0, &cfg).unwrap();
        let d169 = (2160.0 / 2.0 - y169).abs();
        let d43 = (2880.0 / 2.0 - y43).abs();
        assert!((d169 - d43).abs() < 1.0,
                "center distance differs: {d169} vs {d43}");
    }

    #[test]
    fn aim_tilt_matches_the_driver_chain() {
        // Driver chain (pssense_driver.c): aim = root · X-rot(−39.4°)
        // (T_steamvrroot_xraim). Identity root → aim tilted DOWN by the
        // tilt angle around the root's right axis.
        let id = ident((0.0, 1.4, 0.0));
        let a = aim_forward(&id);
        let t = PSVR2_AIM_TILT_DEG.to_radians();
        assert!(a.0.abs() < 1e-4 && (a.1 + t.sin()).abs() < 1e-4
                    && (a.2 + t.cos()).abs() < 1e-4, "aim={a:?}");
        // Round-trip: any aim direction survives root construction.
        let aims: [(f32, f32, f32); 5] = [(0.0, 0.0, -1.0), (0.3, -0.2, -0.93),
                                          (-0.5, 0.4, -0.77), (0.0, 1.0, 0.0),
                                          (0.0, -1.0, 0.0)];
        for aim in aims {
            let n = (aim.0 * aim.0 + aim.1 * aim.1 + aim.2 * aim.2).sqrt();
            let aim = (aim.0 / n, aim.1 / n, aim.2 / n);
            let mut w = if aim.0.abs() < 0.9 { (1.0, 0.0, 0.0) } else { (0.0, 1.0, 0.0) };
            let d = w.0 * aim.0 + w.1 * aim.1 + w.2 * aim.2;
            w = (w.0 - aim.0 * d, w.1 - aim.1 * d, w.2 - aim.2 * d);
            let wn = (w.0 * w.0 + w.1 * w.1 + w.2 * w.2).sqrt();
            let w = (w.0 / wn, w.1 / wn, w.2 / wn);
            let ctl = root_with_aim(aim, w, (0.0, 1.4, 0.0));
            let got = aim_forward(&ctl);
            assert!((got.0 - aim.0).abs() < 1e-4 && (got.1 - aim.1).abs() < 1e-4
                        && (got.2 - aim.2).abs() < 1e-4,
                    "aim {aim:?} → {got:?}");
        }
    }

    #[test]
    fn session_replay_aim_fix_unlocks_vertical() {
        // 2026-12-10 17:56 session, study lines (right-controller ROOT
        // forward as logged). The user aimed at the monitor throughout, but
        // the raw-forward mapping reported every aim ~39° too high and
        // pinned y to the top edge ("locked to the top row", y=0 in every
        // beat while x swept 388→3072). With the driver's aim tilt the same
        // hand directions spread across the vertical axis instead.
        let cfg = LaserCfg::default();
        let yaw = yaw_ahead();
        // t=6107: hand low, aim slightly downward → lower-middle screen
        let low = root_from_logged_fwd((0.120, 0.357, -0.926));
        // t=8347: hand raised, aim upward → upper screen
        let high = root_from_logged_fwd((0.149, 0.827, -0.543));
        let (_x1, y1) = raw_hit(yaw, &low, W, H, &cfg).unwrap();
        let (_x2, y2) = raw_hit(yaw, &high, W, H, &cfg).unwrap();
        assert!(y1 > 0.75 * H && y1 < H, "low aim should sit lower screen, y={y1}");
        assert!(y2 > 0.0 && y2 < 0.5 * H && y2 < y1,
                "high aim should sit upper screen, y2={y2} vs y1={y1}");
        // …and the raw forward these poses report is what pinned y to 0:
        let raw_low_sv = 0.357f64 / 0.926; // fwd.y / fwd·n
        let tan_cone_v = cfg.cone_half_deg.to_radians().tan() as f64 * (H / W);
        assert!(0.5 - raw_low_sv / tan_cone_v * 0.5 < 0.15,
                "sanity: raw-forward mapping was near the top edge");
    }

    /// force_emit bypasses the deadband: with a still hand the normal step is
    /// suppressed, but an offset-dial change must still move the arrow. This
    /// is what makes "change the offset → cursors separate in real time" work
    /// even when the controller is held perfectly still.
    #[test]
    fn force_emit_bypasses_deadband() {
        let mut lp = LaserPointer::new();
        let cfg = LaserCfg { smooth_alpha: 1.0, deadband_px: 50.0, ..Default::default() };
        let hmd = ident((0.0, 1.6, 0.0));
        let ctl = ident((0.2, 1.4, -0.3));
        // first step sends (last_sent was None → moved)
        let first = lp.step(Some(&hmd), &ctl, W, H, &cfg).expect("first send");
        // identical pose again: the 50 px deadband blocks a still hand
        assert!(lp.step(Some(&hmd), &ctl, W, H, &cfg).is_none(),
                "deadband suppresses a still hand");
        // force_emit cuts through the deadband and returns the current spot
        let forced = lp.force_emit().expect("force_emit returns a position");
        assert!((forced.0 - first.0).abs() < 0.01 && (forced.1 - first.1).abs() < 0.01,
                "force_emit returns the current position ({forced:?} vs {first:?})");
        // …and refreshes last_sent so the next deadband is consistent
        assert_eq!(lp.last_sent, Some(forced));
    }

    /// Pointing gate (2026-12-11): after release() — the ray left the virtual
    /// screen — the pointer is DEAD: force_emit returns None (the offset /
    /// drift re-assert paths cannot resurrect a stale position and fight the
    /// physical mouse), and the next hit SNAPS to the new raw value instead
    /// of gliding from the released EMA state.
    #[test]
    fn release_kills_force_emit_and_snaps_next_hit() {
        let mut lp = LaserPointer::new();
        let cfg = LaserCfg { smooth_alpha: 0.5, deadband_px: 50.0, ..Default::default() };
        // A pointing session: the first hit emits (snap), state is live.
        assert_eq!(lp.feed_raw((1000.0, 500.0), &cfg), Some((1000.0, 500.0)));
        assert!(lp.smoothed.is_some() && lp.last_hit.is_some());
        // Ray leaves the virtual screen → release.
        lp.release();
        assert!(lp.smoothed.is_none() && lp.last_hit.is_none());
        // The re-assert paths must find a dead pointer…
        assert!(lp.force_emit().is_none(),
                "a released pointer must not be force-emitted");
        // …and re-acquisition SNAPS to the NEW raw hit (no glide from the
        // pre-release EMA state): with alpha 0.5 a glide would land halfway
        // between (1000,500) and (2000,900); a snap lands exactly on it.
        let again = lp.feed_raw((2000.0, 900.0), &cfg);
        assert_eq!(again, Some((2000.0, 900.0)),
                "re-acquire must snap to the new hit, not glide");
    }
}
