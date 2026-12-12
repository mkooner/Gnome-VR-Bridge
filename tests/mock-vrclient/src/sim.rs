// SPDX-License-Identifier: GPL-3.0-only
//! Scripted session for the mock runtime: trajectory, pose construction,
//! action values. Pure data — no ABI here (see lib.rs).
use openvr_sys as sys;

/// Driver root→aim tilt (pssense_driver.c T_steamvrroot_xraim = X-rot(−39.4°)):
/// aim = f·cos − u·sin. Root poses below are built by inverting this, so the
/// forwarder's aim correction maps the scripted aim to the intended screen
/// position.
pub const AIM_TILT_DEG: f32 = 39.4;

/// Right-controller AIM at sim time t (seconds): degrees, yaw + right, pitch + up.
pub fn aim_deg(t: f32) -> (f32, f32) {
    let tau = std::f32::consts::PI * 2.0;
    if t < 4.0 {
        (0.0, 0.0) // center hold
    } else if t < 10.0 {
        (25.0 * ((t - 4.0) / 6.0 * tau).sin(), 0.0) // horizontal sweep
    } else if t < 16.0 {
        (0.0, 20.0 * ((t - 10.0) / 6.0 * tau).sin()) // vertical sweep
    } else if t < 22.0 {
        let u = (t - 16.0) / 6.0 * tau;
        (18.0 * u.sin(), 18.0 * u.cos()) // circle
    } else if t < 24.0 {
        (-20.0, 15.0) // diagonal hold: upper-left
    } else if t < 26.0 {
        (20.0, -15.0) // diagonal hold: lower-right
    } else if t < 27.5 {
        (0.0, 24.0) // near top edge (y ≈ 49)
    } else if t < 29.0 {
        (0.0, -24.0) // near bottom edge (y ≈ 1679)
    } else if t < 30.5 {
        (0.0, 50.0) // beyond the vertical cone (≈25.3°) → y=0: TRUE top edge
    } else if t < 32.0 {
        (0.0, -50.0) // beyond the vertical cone → y=H−1: TRUE bottom edge
    } else if t < 33.5 {
        (-45.0, 50.0) // corner: upper-left (0, 0)
    } else if t < 35.0 {
        (45.0, 50.0) // corner: upper-right (W−1, 0)
    } else if t < 36.5 {
        (-45.0, -50.0) // corner: lower-left (0, H−1)
    } else if t < 38.0 {
        (45.0, -50.0) // corner: lower-right (W−1, H−1)
    } else {
        (0.0, 0.0) // center recovery; trigger pulse 40.5–40.9
    }
}

/// Analog trigger_r: 1.0 during the click pulse window.
pub fn trigger_r(t: f32) -> f32 {
    if (40.5..40.9).contains(&t) {
        1.0
    } else {
        0.0
    }
}

/// R1/L1 grip buttons (the DIGITAL click_r/click_l actions' sources —
/// bindings: click_r ← /user/hand/right/input/r1, click_l ← l1). NOT the
/// trigger: conflating them double-fired clicks in the first simulation
/// run (analog tap → left-click AND grip edge → right-click = +2). No
/// grip presses in the scripted session: a trigger pulse must yield
/// exactly one click.
pub fn grip_r(_t: f32) -> f32 {
    0.0
}

pub fn grip_l(_t: f32) -> f32 {
    0.0
}

/// Right-controller role index: flips 2 → 3 at t = 3 s (proves the
/// forwarder's per-second role re-resolution in the live loop).
pub fn right_index(t: f32) -> u32 {
    if t < 3.0 {
        2
    } else {
        3
    }
}

fn unit(v: (f32, f32, f32)) -> (f32, f32, f32) {
    let n = (v.0 * v.0 + v.1 * v.1 + v.2 * v.2).sqrt();
    (v.0 / n, v.1 / n, v.2 / n)
}

fn cross(a: (f32, f32, f32), b: (f32, f32, f32)) -> (f32, f32, f32) {
    (a.1 * b.2 - a.2 * b.1, a.2 * b.0 - a.0 * b.2, a.0 * b.1 - a.1 * b.0)
}

/// Root pose matrix whose AIM direction is `aim` (unit): inverse of
/// aim = f·cos − u·sin  →  f = c·aim + s·w, u = c·w − s·aim, r = f×u,
/// with w = world-up component ⊥ aim (fixes the roll).
pub fn root_from_aim(aim: (f32, f32, f32), pos: (f32, f32, f32)) -> sys::HmdMatrix34_t {
    let (s, c) = AIM_TILT_DEG.to_radians().sin_cos();
    let d = aim.1; // aim · world_up
    let w = unit((-aim.0 * d, 1.0 - aim.1 * d, -aim.2 * d));
    let f = (c * aim.0 + s * w.0, c * aim.1 + s * w.1, c * aim.2 + s * w.2);
    let u = (c * w.0 - s * aim.0, c * w.1 - s * aim.1, c * w.2 - s * aim.2);
    let r = cross(f, u);
    let mut m = sys::HmdMatrix34_t { m: [[0.0; 4]; 3] };
    let comp = |(a, b, c): (f32, f32, f32)| [a, b, c];
    let (rc_, uc, fc, pc) = (comp(r), comp(u), comp(f), comp(pos));
    for i in 0..3 {
        m.m[i][0] = rc_[i];
        m.m[i][1] = uc[i];
        m.m[i][2] = -fc[i];
        m.m[i][3] = pc[i];
    }
    m
}

/// Fill the pose array for sim time t: 0 = HMD (identity, facing −Z),
/// 1 = left controller (idle), 2/3 = right controller (scripted aim; both
/// stay valid — the role query flips between them). Live micro-jitter on
/// every device so no frozen-data detector can fire. Unused slots are
/// zeroed + invalid.
pub unsafe fn fill_poses(arr: *mut sys::TrackedDevicePose_t, count: u32) {
    let t = crate::t();
    let jit = |ph: f32, f: f32| 0.002 * (t * f + ph).sin();
    let ok = |p: &mut sys::TrackedDevicePose_t| {
        p.eTrackingResult = sys::ETrackingResult_TrackingResult_Running_OK;
        p.bPoseIsValid = true;
        p.bDeviceIsConnected = true;
    };
    for i in 0..(count as usize).min(64) {
        let p = &mut *arr.add(i);
        p.mDeviceToAbsoluteTracking = sys::HmdMatrix34_t { m: [[0.0; 4]; 3] };
        p.vVelocity = sys::HmdVector3_t { v: [0.0; 3] };
        p.vAngularVelocity = sys::HmdVector3_t { v: [0.0; 3] };
        p.eTrackingResult = sys::ETrackingResult_TrackingResult_Uninitialized;
        p.bPoseIsValid = false;
        p.bDeviceIsConnected = false;
        match i {
            0 => {
                p.mDeviceToAbsoluteTracking.m =
                    [[1.0, 0.0, 0.0, 0.0], [0.0, 1.0, 0.0, 1.6], [0.0, 0.0, 1.0, 0.05]];
                ok(p);
            }
            1 => {
                p.mDeviceToAbsoluteTracking = root_from_aim(
                    (0.0, 0.0, -1.0),
                    (-0.25 + jit(0.0, 7.0), 1.0 + jit(1.0, 9.0), -0.3 + jit(2.0, 11.0)),
                );
                ok(p);
            }
            2 | 3 => {
                let (yaw, pitch) = aim_deg(t);
                let (yr, pr) = (yaw.to_radians(), pitch.to_radians());
                let aim = (yr.sin() * pr.cos(), pr.sin(), -yr.cos() * pr.cos());
                p.mDeviceToAbsoluteTracking = root_from_aim(
                    aim,
                    (0.25 + jit(0.5, 7.3), 1.1 + jit(1.5, 9.7), -0.35 + jit(2.5, 11.3)),
                );
                ok(p);
            }
            _ => {}
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// Pins the phase script against tests/vr-sim-analysis.py's aim_deg
    /// mirror — the continuous audit only means something if both sides
    /// encode the SAME trajectory. Change one, change both.
    #[test]
    fn aim_phases_pinned() {
        let cases: [(f32, f32, f32); 18] = [
            (0.5, 0.0, 0.0),    // center hold
            (3.9, 0.0, 0.0),
            (4.0, 0.0, 0.0),    // horizontal sweep start (sin 0)
            (5.5, 25.0, 0.0),   // sweep peak
            (10.0, 0.0, 0.0),   // vertical sweep start
            (11.5, 0.0, 20.0),  // vertical peak
            (16.0, 0.0, 18.0),  // circle start (sin 0, cos 1)
            (23.0, -20.0, 15.0),  // diagonal upper-left hold
            (25.0, 20.0, -15.0),  // diagonal lower-right hold
            (27.0, 0.0, 24.0),    // near top edge
            (28.0, 0.0, -24.0),   // near bottom edge
            (29.5, 0.0, 50.0),    // beyond vertical cone: true top edge
            (31.0, 0.0, -50.0),   // beyond vertical cone: true bottom edge
            (32.5, -45.0, 50.0),  // corner upper-left
            (34.0, 45.0, 50.0),   // corner upper-right
            (35.5, -45.0, -50.0), // corner lower-left
            (37.0, 45.0, -50.0),  // corner lower-right
            (40.0, 0.0, 0.0),    // center recovery
        ];
        for (t, ey, ep) in cases {
            let (y, p) = aim_deg(t);
            assert!((y - ey).abs() < 0.01 && (p - ep).abs() < 0.01,
                    "t={t}: got ({y:.3},{p:.3}) want ({ey},{ep})");
        }
        // Phase continuity where the script promises it: the sin-based
        // sweeps start/end at 0 (t=4, 10). The transitions at t=16 (sweep →
        // circle: 0° → 18° pitch) and at the hold changes (t=22/24/26/…)
        // are INTENTIONAL repositioning steps — a real hand moves quickly
        // between gestures; the EMA glides them (the stall check covers
        // the glide: divergence never exceeds 120 px for 1.5 s).
        for b in [4.0f32, 10.0] {
            let (y1, p1) = aim_deg(b - 0.001);
            let (y2, p2) = aim_deg(b + 0.001);
            assert!((y1 - y2).abs() < 0.1 && (p1 - p2).abs() < 0.1,
                    "discontinuity at t={b}: ({y1},{p1}) -> ({y2},{p2})");
        }
        // trigger pulse window
        assert_eq!(trigger_r(40.4), 0.0);
        assert_eq!(trigger_r(40.7), 1.0);
        assert_eq!(trigger_r(41.0), 0.0);
        // grips: never pressed in the scripted session (bindings: click_r
        // comes from R1, NOT the trigger — conflating them double-fired)
        assert_eq!(grip_r(40.7), 0.0);
        assert_eq!(grip_l(40.7), 0.0);
    }

    /// Round-trip: the root matrices this mock emits must carry the scripted
    /// AIM through the forwarder's aim transform (aim = f·cos − u·sin, the
    /// driver's T_steamvrroot_xraim composition). If the forwarder's
    /// aim_forward differs from this inverse, the simulation's expected
    /// positions would not be reached — this pins the mock's half.
    #[test]
    fn root_matrices_carry_the_scripted_aim() {
        for t in [1.0f32, 5.5, 11.5, 17.0, 23.0, 25.0, 27.0, 28.0,
                  29.5, 31.0, 32.5, 34.0, 35.5, 37.0, 40.0] {
            let (yaw, pitch) = aim_deg(t);
            let (yr, pr) = (yaw.to_radians(), pitch.to_radians());
            let aim = (yr.sin() * pr.cos(), pr.sin(), -yr.cos() * pr.cos());
            let m = root_from_aim(aim, (0.25, 1.1, -0.35));
            // forwarder's basis(): right=col0, up=col1, forward=−col2
            let f = (-m.m[0][2], -m.m[1][2], -m.m[2][2]);
            let u = (m.m[0][1], m.m[1][1], m.m[2][1]);
            let (s, c) = AIM_TILT_DEG.to_radians().sin_cos();
            let got = (f.0 * c - u.0 * s, f.1 * c - u.1 * s, f.2 * c - u.2 * s);
            let err = ((got.0 - aim.0).abs() + (got.1 - aim.1).abs()
                     + (got.2 - aim.2).abs());
            assert!(err < 1e-4, "t={t}: aim {aim:?} round-tripped to {got:?}");
        }
    }
}
