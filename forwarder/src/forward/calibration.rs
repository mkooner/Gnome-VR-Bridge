// SPDX-License-Identifier: GPL-3.0-only
//! Probe-driven laser→pointer calibration ("two cursors, one spot").
//!
//! The XSECT probe (`ComputeOverlayIntersection`) returns the laser ray's
//! intersection with the desktop overlay as UV ∈ [0,1]². To drive the GNOME
//! pointer onto the VR laser's TRUE screen position, that UV must be mapped to
//! screen pixels. The mapping cannot be assumed: the 2026-12-10 23:11 session
//! log showed the desktop overlay's V spanning only [0.44, 0.89] (not 0..1)
//! and `UV×screen` diverging from the mapped position by up to ~1400 px, with
//! no still-window to fit from. So it is calibrated ONCE against a known
//! reference — the user's own eyes:
//!
//!   1. The forwarder parks the GNOME arrow at a known screen position
//!      (both arrows are visible in the headset: Mutter's Adwaita arrow on the
//!      mirrored desktop + SteamVR's laser arrow/splat).
//!   2. The user points the controller so the VR laser arrow sits ON the GNOME
//!      arrow and holds still. At alignment the laser's UV (probe) corresponds
//!      to the arrow's screen position (the forwarder parked it) — one
//!      (UV, screen) anchor.
//!   3. Repeat at a second, well-separated spot. Two anchors solve the
//!      axis-aligned affine map  screen_x = sx·u + tx,  screen_y = sy·v + ty
//!      (a negative scale absorbs a V flip).
//!
//! Thereafter every frame maps probe UV → screen px directly and sends `abs`
//! there, so the GNOME arrow lands exactly on the VR laser. The cone mapping
//! (forward::laser) remains the fallback for frames where the probe misses.
//!
//! The desktop-overlay handle is identified during calibration: several
//! overlays may be hit (SteamVR UI), but only the desktop's UV→screen affine
//! maps the unit square to a screen-sized rectangle. Candidates are scored by
//! that plausibility (see `plausible_rect`).

/// Axis-aligned affine map: overlay UV (parameter space) → screen pixels.
/// `screen = (sx·u + tx, sy·v + ty)`. A negative `sy` encodes a V flip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AffineMap {
    pub sx: f64,
    pub tx: f64,
    pub sy: f64,
    pub ty: f64,
}

impl AffineMap {
    /// Map a UV to screen pixels (unclamped — the caller clamps to the screen).
    pub fn apply(&self, u: f64, v: f64) -> (f64, f64) {
        (self.sx * u + self.tx, self.sy * v + self.ty)
    }

    /// The screen rectangle the unit UV square [0,1]² maps to:
    /// ((min_x, min_y), (max_x, max_y)). Used for plausibility checks.
    pub fn unit_rect(&self) -> ((f64, f64), (f64, f64)) {
        let (x0, y0) = self.apply(0.0, 0.0);
        let (x1, y1) = self.apply(1.0, 1.0);
        (
            (x0.min(x1), y0.min(y1)),
            (x0.max(x1), y0.max(y1)),
        )
    }
}

/// Fit the axis-aligned affine map from two (UV, screen) anchors.
///
/// Returns `None` when the fit is degenerate or nonsensical:
///   * the two UVs are (nearly) equal on either axis — the scale is unsolvable;
///   * the resulting scale/offset are not finite;
///   * the implied screen rectangle is not a plausible fraction of `w×h`
///     (a UI overlay's UVs would give a wildly wrong extent).
///
/// `min_sep_uv` is the smallest |Δu|/|Δv| accepted (guards against a noisy
/// "still" hand producing two nearly-identical UVs → huge, unstable scale).
pub fn fit_affine(
    uv1: (f64, f64),
    s1: (f64, f64),
    uv2: (f64, f64),
    s2: (f64, f64),
    w: f64,
    h: f64,
    min_sep_uv: f64,
) -> Option<AffineMap> {
    let du = uv2.0 - uv1.0;
    let dv = uv2.1 - uv1.1;
    if du.abs() < min_sep_uv || dv.abs() < min_sep_uv {
        return None; // degenerate: anchors too close on an axis
    }
    let sx = (s2.0 - s1.0) / du;
    let sy = (s2.1 - s1.1) / dv;
    let tx = s1.0 - sx * uv1.0;
    let ty = s1.1 - sy * uv1.1;
    if ![sx, sy, tx, ty].iter().all(|x| x.is_finite()) {
        return None;
    }
    let m = AffineMap { sx, tx, sy, ty };
    if !plausible_rect(&m, w, h) {
        return None;
    }
    Some(m)
}

/// Is the rectangle the unit UV square maps to a plausible fraction of the
/// screen? The desktop overlay spans (roughly) the whole screen, so |sx|,|sy|
/// are within a small factor of w,h — but the overlay's UV range is compressed
/// (the 2026-12-10 23:11 log: V spans only [0.44,0.89]), so the scale can
/// legitimately exceed the screen by ~2×. An ILL-CONDITIONED fit (two anchors
/// barely separated in UV) instead produces a PATHOLOGICAL scale: the
/// 2026-12-11 01:24 inversion fitted sx=-12515 (4.07× the screen WIDTH) from a
/// Δu of 0.098, which drove the pointer backwards on both axes. The old 8×
/// bound admitted it; the 3× width / 4× height bound rejects it while keeping
/// every observed genuine fit (≤1.3× width, ≤3.1× height). A false reject is
/// always safe — the caller falls back to the cone mapping.
pub fn plausible_rect(m: &AffineMap, w: f64, h: f64) -> bool {
    let ((x0, y0), (x1, y1)) = m.unit_rect();
    let rw = x1 - x0;
    let rh = y1 - y0;
    rw.is_finite() && rh.is_finite()
        && rw >= w / 8.0 && rw <= 3.0 * w
        && rh >= h / 8.0 && rh <= 4.0 * h
}

/// The persisted calibration (written to
/// `$XDG_RUNTIME_DIR/gnome-vr-bridge/laser-calibration.json`, mirrored by the
/// extension into ~/.config so it survives reboots). `desktop_handle` is the
/// overlay the UVs were calibrated against; `screen_w/h` record the geometry
/// the fit assumed (a resolution change invalidates it → recalibrate).
#[derive(Clone, Copy, Debug)]
pub struct StoredCalibration {
    pub sx: f64,
    pub tx: f64,
    pub sy: f64,
    pub ty: f64,
    pub desktop_handle: u64,
    pub screen_w: f64,
    pub screen_h: f64,
    pub calibrated_at: u64,
}

/// Manual JSON (this crate depends on serde_json only — no serde derive).
impl StoredCalibration {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "sx": self.sx, "tx": self.tx, "sy": self.sy, "ty": self.ty,
            "desktop_handle": self.desktop_handle,
            "screen_w": self.screen_w, "screen_h": self.screen_h,
            "calibrated_at": self.calibrated_at,
        })
    }

    /// Parse a calibration file; `None` on any missing/malformed field (the
    /// live loop must never die on a bad file — it just stays uncalibrated).
    pub fn from_json(v: &serde_json::Value) -> Option<StoredCalibration> {
        let g = |k: &str| v.get(k);
        Some(StoredCalibration {
            sx: g("sx")?.as_f64()?,
            tx: g("tx")?.as_f64()?,
            sy: g("sy")?.as_f64()?,
            ty: g("ty")?.as_f64()?,
            desktop_handle: g("desktop_handle")?.as_u64()?,
            screen_w: g("screen_w")?.as_f64()?,
            screen_h: g("screen_h")?.as_f64()?,
            calibrated_at: g("calibrated_at")?.as_u64()?,
        })
    }
}

impl StoredCalibration {
    pub fn to_affine(&self) -> AffineMap {
        AffineMap { sx: self.sx, tx: self.tx, sy: self.sy, ty: self.ty }
    }

    pub fn from_fit(
        m: &AffineMap,
        desktop_handle: u64,
        screen_w: f64,
        screen_h: f64,
    ) -> Self {
        StoredCalibration {
            sx: m.sx,
            tx: m.tx,
            sy: m.sy,
            ty: m.ty,
            desktop_handle,
            screen_w,
            screen_h,
            calibrated_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        }
    }

    /// Is this calibration still valid for the current screen geometry AND a
    /// plausible UV→screen map? (A resolution/scale change invalidates the
    /// fit.) The plausibility gate also rejects a POISONED persisted
    /// calibration — the 2026-12-11 inversion (sx=-12515) survived in
    /// ~/.config and was re-loaded every session; failing it here makes the
    /// forwarder ignore it and fall back to the reliable cone mapping instead
    /// of driving the pointer backwards.
    pub fn valid_for(&self, w: f64, h: f64) -> bool {
        (self.screen_w - w).abs() < 0.5 && (self.screen_h - h).abs() < 0.5
            && plausible_rect(&self.to_affine(), w, h)
    }
}

/// Default anchor positions as fractions of (width, height): well separated
/// along the diagonal so both Δu and Δv are large (stable scale), but inside
/// the screen where the desktop overlay is reachable.
pub fn default_anchors(w: f64, h: f64) -> [(f64, f64); 2] {
    [(0.30 * w, 0.30 * h), (0.70 * w, 0.70 * h)]
}

/// Accumulates XSECT samples for ONE calibration anchor (the user holding the
/// laser on the parked arrow). Several overlays may be hit (SteamVR UI); we
/// keep per-handle hit counts + a running UV mean so the desktop handle can be
/// identified afterwards (the one present at BOTH anchors whose affine maps the
/// unit square to a screen-sized rectangle).
#[derive(Default)]
pub struct AnchorAccum {
    hits: std::collections::HashMap<u64, u32>,
    uv_sum: std::collections::HashMap<u64, (f64, f64)>,
    frames: u32,
    /// UV of the currently-dominant handle on recent frames, for stability.
    last_dom_uv: Option<(f64, f64)>,
    stable_since: Option<std::time::Instant>,
}

impl AnchorAccum {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one frame's XSECT result with the default stability epsilon.
    #[allow(dead_code)] // used by tests; the runner calls add_cfg directly
    pub fn add(&mut self, hits: &[(u64, (f64, f64))], now: std::time::Instant) {
        self.add_cfg(hits, now, 0.004);
    }

    /// Record one frame's XSECT result: `hits` = (handle, UV) pairs that
    /// intersected this frame. `frames` counts sampled frames (for the
    /// minimum-window / stability logic), independent of how many handles hit.
    /// `stable_eps` is the per-frame UV jitter (≈ screen px / screen size)
    /// that counts as "still" on the dominant handle.
    pub fn add_cfg(&mut self, hits: &[(u64, (f64, f64))], now: std::time::Instant, stable_eps: f64) {
        self.frames += 1;
        for &(h, uv) in hits {
            *self.hits.entry(h).or_insert(0) += 1;
            let e = self.uv_sum.entry(h).or_insert((0.0, 0.0));
            e.0 += uv.0;
            e.1 += uv.1;
        }
        // stability probe on the dominant handle (most hits so far): if its
        // per-frame UV stays within `stable_eps` the user is holding still.
        if let Some(dom) = self.dominant() {
            if let Some(cur) = hits.iter().find(|&&(h, _)| h == dom).map(|&(_, uv)| uv) {
                let stable = match self.last_dom_uv {
                    None => false,
                    Some((lu, lv)) => (cur.0 - lu).hypot(cur.1 - lv) < stable_eps,
                };
                if stable {
                    if self.stable_since.is_none() {
                        self.stable_since = Some(now);
                    }
                } else {
                    self.stable_since = None;
                }
                self.last_dom_uv = Some(cur);
            }
        }
    }

    /// The handle with the most hits (the persistent surface = desktop view).
    pub fn dominant(&self) -> Option<u64> {
        self.hits
            .iter()
            .max_by_key(|&(_, n)| *n)
            .map(|(&h, _)| h)
    }

    /// Mean UV for a handle (None if it never hit).
    pub fn mean_uv(&self, h: u64) -> Option<(f64, f64)> {
        let n = *self.hits.get(&h)? as f64;
        let (su, sv) = *self.uv_sum.get(&h)?;
        Some((su / n, sv / n))
    }

    /// All (handle, mean_uv, hits) with at least `min_hits` hits, sorted by
    /// hits descending.
    pub fn candidates(&self, min_hits: u32) -> Vec<(u64, (f64, f64), u32)> {
        let mut v: Vec<(u64, (f64, f64), u32)> = self
            .hits
            .iter()
            .filter(|&(_, n)| *n >= min_hits)
            .filter_map(|(&h, _)| self.mean_uv(h).map(|uv| (h, uv, self.hits[&h])))
            .collect();
        v.sort_by(|a, b| b.2.cmp(&a.2));
        v
    }

    /// Journal diagnostic: EVERY hit handle (no min_hits filter) with its hit
    /// count + mean UV, sorted by hits descending. Lets the journal show which
    /// surfaces the aim ray actually crossed at this anchor and whether their
    /// UVs separate between anchors (the desktop does; a near stationary
    /// surface does not). 2026-12-11: the calibration's own hits were never
    /// logged, so a "no plausible fit" could not be traced.
    pub fn diag_summary(&self) -> Vec<(u64, u32, (f64, f64))> {
        let mut v: Vec<(u64, u32, (f64, f64))> = self
            .hits
            .iter()
            .filter_map(|(&h, &n)| self.mean_uv(h).map(|uv| (h, n, uv)))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        v
    }

    #[allow(dead_code)] // diagnostic; exercised by tests
    pub fn frames(&self) -> u32 {
        self.frames
    }

    /// Has the dominant handle's UV been stable for `dur`?
    /// (Vestigial since the fixed-window calibration rewrite — kept for the
    /// accumulator test; the live runner no longer gates on stillness.)
    #[allow(dead_code)]
    pub fn is_stable(&self, dur: std::time::Duration, now: std::time::Instant) -> bool {
        self.stable_since
            .map(|t| now.duration_since(t) >= dur)
            .unwrap_or(false)
    }
}

/// Pick the desktop handle + fitted affine from the two anchors' accumulators.
///
/// A candidate must be present (≥ `min_hits`) at BOTH anchors; its affine is
/// fitted from the mean UVs and must pass `plausible_rect`. Among passing
/// candidates the one with the most combined hits wins (the desktop view is
/// the persistent, dominant surface). Returns the handle + affine, or None.
pub fn pick_candidate(
    acc1: &AnchorAccum,
    acc2: &AnchorAccum,
    s1: (f64, f64),
    s2: (f64, f64),
    w: f64,
    h: f64,
    min_hits: u32,
    min_sep_uv: f64,
) -> Option<(u64, AffineMap)> {
    let c1 = acc1.candidates(min_hits);
    let mut best: Option<(u64, AffineMap, u32)> = None;
    for &(h1, uv1, n1) in &c1 {
        let Some(uv2) = acc2.mean_uv(h1) else { continue };
        let n2 = acc2.hits.get(&h1).copied().unwrap_or(0);
        if n2 < min_hits {
            continue;
        }
        let Some(m) = fit_affine(uv1, s1, uv2, s2, w, h, min_sep_uv) else {
            continue;
        };
        let combined = n1 + n2;
        if best.as_ref().map(|(_, _, b)| combined > *b).unwrap_or(true) {
            best = Some((h1, m, combined));
        }
    }
    best.map(|(h, m, _)| (h, m))
}

// ---------------------------------------------------------------- runner

/// Tuning for the interactive calibration runner.
#[derive(Clone, Copy)]
pub struct CalibCfg {
    /// Fixed sampling window per anchor. The user aims the laser on the parked
    /// arrow and HOLDS (jitter is fine — the mean absorbs it) for this long;
    /// then the anchor is captured and the next one parked. A FIXED window (not
    /// a "hold still" stability gate) because a human hand cannot be perfectly
    /// still: the old stability gate acquired an anchor the instant the UV
    /// happened to be momentarily stable, racing through both anchors in ~1 s
    /// before the user could re-aim at the moved arrow (2026-12-11 12:22 —
    /// both anchors sampled the SAME UV, a degenerate no-signal fit).
    pub sample_window: std::time::Duration,
    /// Per-frame UV jitter (≈ px) that counts as "still" (diagnostics only).
    pub stable_uv_eps: f64,
    /// A handle must hit at least this many frames to be a candidate.
    pub min_hits: u32,
    /// Smallest |Δu|/|Δv| accepted between anchors.
    pub min_sep_uv: f64,
}

impl Default for CalibCfg {
    fn default() -> Self {
        CalibCfg {
            // Long enough to see the arrow move, re-aim, and settle (~4 s);
            // short enough that two anchors + parks stay under ~12 s total.
            sample_window: std::time::Duration::from_secs(4),
            stable_uv_eps: 0.004,
            min_hits: 5,
            min_sep_uv: 0.01,
        }
    }
}

/// What the runner wants the live loop to do this frame.
#[derive(Debug, PartialEq)]
pub enum CalibStep {
    /// Park the GNOME arrow at this screen position (send `abs`), phase index.
    Park(usize, f64, f64),
    /// Keep sampling XSECT (the arrow stays parked; laser-driving is paused).
    Sampling,
    /// Calibration finished. `Some((handle, affine))` on success.
    Complete(Option<(u64, AffineMap)>),
}

/// The interactive two-anchor calibration state machine. The live loop feeds
/// it each frame's XSECT hits; it decides when to park the arrow, when an
/// anchor is acquired, and the final fit. Pure logic (no OpenVR/socket) so it
/// is unit-testable with synthetic hits.
pub struct CalibRunner {
    cfg: CalibCfg,
    anchors: [(f64, f64); 2],
    screen: (f64, f64),
    acc: [AnchorAccum; 2],
    phase: usize,
    parked: [bool; 2],
    phase_started: std::time::Instant,
    done: bool,
    result: Option<(u64, AffineMap)>,
}

impl CalibRunner {
    pub fn new(anchors: [(f64, f64); 2], screen: (f64, f64), cfg: CalibCfg) -> Self {
        let now = std::time::Instant::now();
        CalibRunner {
            cfg,
            anchors,
            screen,
            acc: [AnchorAccum::new(), AnchorAccum::new()],
            phase: 0,
            parked: [false, false],
            phase_started: now,
            done: false,
            result: None,
        }
    }

    #[allow(dead_code)] // diagnostic; exercised by tests
    pub fn phase(&self) -> usize {
        self.phase
    }

    #[allow(dead_code)] // diagnostic; exercised by tests
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Advance one frame with this frame's XSECT hits (handle, UV) pairs.
    pub fn feed(&mut self, hits: &[(u64, (f64, f64))], now: std::time::Instant) -> CalibStep {
        if self.done {
            return CalibStep::Complete(self.result);
        }
        let ph = self.phase;
        // First frame of a phase: park the arrow at the anchor (once).
        if !self.parked[ph] {
            self.parked[ph] = true;
            self.phase_started = now;
            let a = self.anchors[ph];
            return CalibStep::Park(ph, a.0, a.1);
        }
        // Sample CONTINUOUSLY through the fixed window. The anchor's UV is the
        // mean of every sample, so hand jitter averages itself out — the user
        // never has to hold perfectly still, just keep the laser on the arrow.
        self.acc[ph].add_cfg(hits, now, self.cfg.stable_uv_eps);
        let elapsed = now.duration_since(self.phase_started);
        let acquired = elapsed >= self.cfg.sample_window;
        if acquired {
            if ph == 0 {
                self.phase = 1;
                CalibStep::Sampling // next frame will park phase 1
            } else {
                self.done = true;
                self.result = pick_candidate(
                    &self.acc[0], &self.acc[1],
                    self.anchors[0], self.anchors[1],
                    self.screen.0, self.screen.1,
                    self.cfg.min_hits, self.cfg.min_sep_uv,
                );
                CalibStep::Complete(self.result)
            }
        } else {
            CalibStep::Sampling
        }
    }

    /// Journal diagnostic: per-anchor hit summaries + the anchor screen points
    /// + the fitted scale each anchor pair implies. Printed on Complete so a
    /// "no plausible fit" can be traced to the actual UV data (2026-12-11 the
    /// calibration's own hits were never logged, leaving failures untraceable).
    pub fn diagnostics(&self) -> String {
        let fmt = |acc: &AnchorAccum| -> String {
            let s = acc.diag_summary();
            if s.is_empty() {
                return "no hits".to_string();
            }
            s.iter()
                .map(|(h, n, uv)| format!("{h}: {n} hits uv=({:.3},{:.3})", uv.0, uv.1))
                .collect::<Vec<_>>()
                .join(" | ")
        };
        format!(
            "anchor1 [{}] → ({:.0},{:.0})  ||  anchor2 [{}] → ({:.0},{:.0})",
            fmt(&self.acc[0]), self.anchors[0].0, self.anchors[0].1,
            fmt(&self.acc[1]), self.anchors[1].0, self.anchors[1].1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: f64 = 3072.0;
    const H: f64 = 1728.0;

    /// An "identity-ish" desktop: UV (0,0)→(0,0), (1,1)→(W,H), no flip.
    fn identity_map() -> AffineMap {
        AffineMap { sx: W, tx: 0.0, sy: H, ty: 0.0 }
    }

    #[test]
    fn fit_recovers_identity() {
        // Two anchors on the identity map: UV(0.3,0.3)→(0.3W,0.3H), UV(0.7,0.7)→(0.7W,0.7H)
        let m = identity_map();
        let uv1 = (0.3, 0.3);
        let s1 = m.apply(uv1.0, uv1.1);
        let uv2 = (0.7, 0.7);
        let s2 = m.apply(uv2.0, uv2.1);
        let fit = fit_affine(uv1, s1, uv2, s2, W, H, 0.01).expect("fit");
        assert!((fit.sx - W).abs() < 1e-6, "sx {} ≈ {}", fit.sx, W);
        assert!((fit.sy - H).abs() < 1e-6, "sy {} ≈ {}", fit.sy, H);
        assert!(fit.tx.abs() < 1e-6, "tx {}", fit.tx);
        assert!(fit.ty.abs() < 1e-6, "ty {}", fit.ty);
    }

    #[test]
    fn fit_recovers_offset_and_flip() {
        // A map with an offset and a V flip: screen = (u·W + 100, -v·H + H)
        let truth = AffineMap { sx: W, tx: 100.0, sy: -H, ty: H };
        let uv1 = (0.2, 0.2);
        let s1 = truth.apply(uv1.0, uv1.1);
        let uv2 = (0.8, 0.6);
        let s2 = truth.apply(uv2.0, uv2.1);
        let fit = fit_affine(uv1, s1, uv2, s2, W, H, 0.01).expect("fit");
        assert!((fit.sx - W).abs() < 1e-6);
        assert!((fit.tx - 100.0).abs() < 1e-6);
        assert!((fit.sy + H).abs() < 1e-6, "sy {} ≈ -H (flip)", fit.sy);
        assert!((fit.ty - H).abs() < 1e-6);
    }

    #[test]
    fn fit_rejects_degenerate_anchors() {
        let m = identity_map();
        // Same UV on both anchors → scale unsolvable
        let uv = (0.5, 0.5);
        let s = m.apply(uv.0, uv.1);
        assert!(fit_affine(uv, s, uv, s, W, H, 0.01).is_none(), "identical UVs");
        // Δu below min_sep
        let uv1 = (0.5, 0.5);
        let uv2 = (0.505, 0.9); // Δu = 0.005 < 0.01
        assert!(fit_affine(uv1, m.apply(0.5, 0.5), uv2, m.apply(0.505, 0.9), W, H, 0.01).is_none());
    }

    #[test]
    fn fit_rejects_implausible_rect() {
        // A tiny UI overlay: UV spans the full screen but its true extent is tiny.
        // Simulate by giving anchors whose implied scale is ~1 px per UV unit.
        let uv1 = (0.0, 0.0);
        let s1 = (0.0, 0.0);
        let uv2 = (1.0, 1.0);
        let s2 = (2.0, 2.0); // implied 2×2 px screen → far below W/8
        assert!(fit_affine(uv1, s1, uv2, s2, W, H, 0.01).is_none(), "tiny rect");
    }

    #[test]
    fn plausible_rect_accepts_desktop_rejects_ui() {
        assert!(plausible_rect(&identity_map(), W, H));
        // flipped + offset desktop still plausible
        let f = AffineMap { sx: W, tx: 0.0, sy: -H, ty: H };
        assert!(plausible_rect(&f, W, H));
        // a 2×2 px "overlay" is not
        let tiny = AffineMap { sx: 2.0, tx: 0.0, sy: 2.0, ty: 0.0 };
        assert!(!plausible_rect(&tiny, W, H));
    }

    /// The exact degenerate fit from the 2026-12-11 01:24 session (sx=-12515,
    /// sy=-3910 — 4× screen width, both axes flipped) MUST be rejected, both
    /// as a fresh fit and as a persisted calibration. This is the regression
    /// test for the "cursor moves opposite to the laser" inversion.
    #[test]
    fn rejects_the_2026_12_11_degenerate_inversion() {
        let bad = AffineMap {
            sx: -12515.36, tx: 12285.64,
            sy: -3910.55, ty: 2058.67,
        };
        assert!(!plausible_rect(&bad, W, H), "degenerate 4×-width fit rejected");
        // a persisted calibration carrying those numbers fails valid_for →
        // the forwarder ignores it and the cone mapping drives.
        let stored = StoredCalibration {
            sx: bad.sx, tx: bad.tx, sy: bad.sy, ty: bad.ty,
            desktop_handle: 90194313223, screen_w: W, screen_h: H,
            calibrated_at: 0,
        };
        assert!(!stored.valid_for(W, H), "poisoned persisted calibration rejected");
        // ... while a genuine fit for the same geometry stays valid.
        let good = StoredCalibration::from_fit(&identity_map(), 1, W, H);
        assert!(good.valid_for(W, H), "genuine calibration valid");
    }

    /// A fit whose scales are within bounds but whose axes are merely flipped
    /// (a legitimate V-flip) is still plausible — the gate must reject
    /// DEGENERATE magnitudes, not orientation.
    #[test]
    fn plausible_rect_allows_legitimate_flip() {
        // V flipped, magnitude == screen: sy = -H (rw=W, rh=H)
        let flip = AffineMap { sx: W, tx: 0.0, sy: -H, ty: H };
        assert!(plausible_rect(&flip, W, H));
        // both axes flipped at screen magnitude (a real 180° overlay) is also
        // plausible — only the MAGNITUDE bounds reject, not the sign.
        let both = AffineMap { sx: -W, tx: W, sy: -H, ty: H };
        assert!(plausible_rect(&both, W, H));
    }

    #[test]
    fn stored_roundtrips_and_validates() {
        let m = identity_map();
        let stored = StoredCalibration::from_fit(&m, 47244640263, W, H);
        let json = stored.to_json();
        let text = serde_json::to_string(&json).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        let back = StoredCalibration::from_json(&parsed).expect("roundtrip");
        assert_eq!(back.desktop_handle, 47244640263);
        assert!(back.valid_for(W, H), "same geometry valid");
        assert!(!back.valid_for(1920.0, 1080.0), "resized geometry invalid");
        assert_eq!(back.to_affine(), m);
        // malformed → None, never a panic
        assert!(StoredCalibration::from_json(&serde_json::json!({"sx": 1})).is_none());
        assert!(StoredCalibration::from_json(&serde_json::json!("garbage")).is_none());
    }

    #[test]
    fn default_anchors_are_separated_and_inside() {
        let a = default_anchors(W, H);
        assert!(a[0].0 < a[1].0 && a[0].1 < a[1].1, "diagonally separated");
        for (x, y) in a {
            assert!(x > 0.0 && x < W && y > 0.0 && y < H, "inside screen");
        }
        // Δu, Δv in UV terms must exceed min_sep_uv (0.01)
        let du = (a[1].0 - a[0].0) / W;
        let dv = (a[1].1 - a[0].1) / H;
        assert!(du > 0.01 && dv > 0.01, "anchors well separated in UV");
    }

    #[test]
    fn accumulator_tracks_hits_and_means() {
        let mut acc = AnchorAccum::new();
        let t0 = std::time::Instant::now();
        // desktop handle 100 hits all 10 frames; a UI overlay 200 hits 2 frames
        for i in 0..10 {
            let u = 0.30 + 0.001 * i as f64;
            let mut hits = vec![(100u64, (u, 0.30))];
            if i < 2 {
                hits.push((200, (0.9, 0.9)));
            }
            acc.add(&hits, t0);
        }
        assert_eq!(acc.dominant(), Some(100), "desktop is the persistent hit");
        let m = acc.mean_uv(100).unwrap();
        assert!((m.0 - 0.3045).abs() < 1e-3, "mean u {}", m.0);
        assert_eq!(acc.mean_uv(999), None, "unknown handle");
        assert_eq!(acc.frames(), 10);
    }

    #[test]
    fn accumulator_stability() {
        let mut acc = AnchorAccum::new();
        let t0 = std::time::Instant::now();
        // 0.2 s of jitter, then 0.8 s of stillness on the dominant handle
        let mut t = t0;
        for i in 0..100 {
            t += std::time::Duration::from_millis(10);
            let u = if i < 20 { 0.3 + 0.01 * ((i % 5) as f64) } else { 0.5 };
            acc.add(&[(100, (u, 0.5))], t);
        }
        // stillness began ~frame 21; by frame 100 that's ~0.79 s > 0.5 s
        assert!(acc.is_stable(std::time::Duration::from_millis(500), t),
                "still UV detected as stable");
        // but a fresh accumulator with only jitter is NOT stable
        let mut acc2 = AnchorAccum::new();
        let mut t2 = t0;
        for i in 0..50 {
            t2 += std::time::Duration::from_millis(10);
            let u = 0.3 + 0.01 * ((i % 5) as f64);
            acc2.add(&[(100, (u, 0.5))], t2);
        }
        assert!(!acc2.is_stable(std::time::Duration::from_millis(500), t2),
                "jitter not stable");
    }

    #[test]
    fn pick_candidate_selects_desktop_over_ui() {
        // True map: identity. Desktop handle 100, UI overlay 200.
        let s1 = (0.30 * W, 0.30 * H); // anchor 1 screen pos
        let s2 = (0.70 * W, 0.70 * H); // anchor 2 screen pos
        let mut acc1 = AnchorAccum::new();
        let mut acc2 = AnchorAccum::new();
        let t0 = std::time::Instant::now();
        // anchor 1: desktop hits 20× near UV(0.3,0.3); UI hits 3× at a WRONG spot
        for i in 0..20 {
            let u = 0.30 + 0.0005 * i as f64;
            acc1.add(&[(100, (u, 0.30)), (200, (0.05, 0.05))], t0);
        }
        // anchor 2: desktop hits 20× near UV(0.7,0.7); UI hits 3× elsewhere
        for i in 0..20 {
            let u = 0.70 + 0.0005 * i as f64;
            acc2.add(&[(100, (u, 0.70)), (200, (0.06, 0.06))], t0);
        }
        let (h, fit) = pick_candidate(&acc1, &acc2, s1, s2, W, H, 5, 0.01)
            .expect("a candidate");
        assert_eq!(h, 100, "desktop handle wins");
        assert!((fit.sx - W).abs() < 1.0, "sx {}", fit.sx);
        assert!((fit.sy - H).abs() < 1.0, "sy {}", fit.sy);
    }

    #[test]
    fn pick_candidate_rejects_ui_only() {
        // Only a tiny UI overlay hits at both anchors → no plausible affine.
        let mut acc1 = AnchorAccum::new();
        let mut acc2 = AnchorAccum::new();
        let t0 = std::time::Instant::now();
        for _ in 0..10 {
            acc1.add(&[(200, (0.05, 0.05))], t0);
            acc2.add(&[(200, (0.06, 0.06))], t0);
        }
        // UV span 0.01 over a 1-px screen delta → implausible → rejected
        assert!(pick_candidate(&acc1, &acc2, (0.0, 0.0), (1.0, 1.0), W, H, 5, 0.005)
            .is_none(), "UI-only rejected");
    }

    /// Drive the runner with synthetic "perfect hold" hits and check the
    /// full sequence: park → sample → (park → sample) → complete with the
    /// right handle + a fit matching the synthetic identity map.
    #[test]
    fn runner_completes_two_anchor_calibration() {
        let anchors = [(0.30 * W, 0.30 * H), (0.70 * W, 0.70 * H)];
        let mut runner = CalibRunner::new(anchors, (W, H), CalibCfg::default());
        let mut t = std::time::Instant::now();
        let dt = std::time::Duration::from_millis(10);
        let mut saw_park = [false; 2];
        let mut final_step = None;
        // feed up to 2000 frames (~20 s) or until done
        for _ in 0..2000 {
            t += dt;
            // current phase's anchor UV (identity map: uv = screen/(W,H))
            let ph = runner.phase();
            let uv = (anchors[ph].0 / W, anchors[ph].1 / H);
            let step = runner.feed(&[(100, uv)], t);
            match step {
                CalibStep::Park(p, x, y) => {
                    saw_park[p] = true;
                    assert!((x - anchors[p].0).abs() < 1e-6);
                    assert!((y - anchors[p].1).abs() < 1e-6);
                }
                CalibStep::Complete(r) => {
                    final_step = Some(r);
                    break;
                }
                CalibStep::Sampling => {}
            }
        }
        assert!(saw_park[0] && saw_park[1], "both anchors parked");
        let (handle, fit) = final_step.expect("completed").expect("a fit");
        assert_eq!(handle, 100);
        assert!((fit.sx - W).abs() < 1.0, "sx {}", fit.sx);
        assert!((fit.sy - H).abs() < 1.0, "sy {}", fit.sy);
        assert!(runner.is_done());
    }

    /// A degenerate fit (same UV at both anchors) → completes with None
    /// (calibration failed) rather than hanging.
    #[test]
    fn runner_completes_with_none_on_degenerate_fit() {
        let anchors = [(0.30 * W, 0.30 * H), (0.70 * W, 0.70 * H)];
        let cfg = CalibCfg { sample_window: std::time::Duration::from_millis(500), ..Default::default() };
        let mut runner = CalibRunner::new(anchors, (W, H), cfg);
        let mut t = std::time::Instant::now();
        let dt = std::time::Duration::from_millis(10);
        let mut result = None;
        for _ in 0..500 {
            t += dt;
            // a UI overlay that hits but at a implausible 1-px-per-UV scale,
            // and only ~2 frames (below min_hits) → no candidate
            let step = runner.feed(&[(200, (0.05, 0.05))], t);
            if let CalibStep::Complete(r) = step {
                result = Some(r);
                break;
            }
        }
        assert!(result.is_some(), "completed (failed) rather than hanging");
        assert!(result.unwrap().is_none(), "no candidate → None");
    }

    /// The journal diagnostic must expose each anchor's hit handles + mean UVs
    /// so a "no plausible fit" can be traced to the actual data (2026-12-11:
    /// the calibration's own XSECT hits were logged nowhere, leaving the failure
    /// untraceable). Reproduces that case: a stationary near surface hit at
    /// nearly the same UV at both anchors → degenerate fit → None.
    #[test]
    fn diagnostics_expose_anchor_hits_and_uvs() {
        let anchors = [(0.30 * W, 0.30 * H), (0.70 * W, 0.70 * H)];
        let cfg = CalibCfg { sample_window: std::time::Duration::from_millis(500), ..Default::default() };
        let mut runner = CalibRunner::new(anchors, (W, H), cfg);
        let mut t = std::time::Instant::now();
        let dt = std::time::Duration::from_millis(10);
        let mut diag = String::new();
        for _ in 0..500 {
            t += dt;
            // stationary surface: same UV every frame (the 2026-12-11 case)
            let step = runner.feed(&[(51539607559, (0.488, 0.292))], t);
            if let CalibStep::Complete(_) = step {
                diag = runner.diagnostics();
                break;
            }
        }
        assert!(!diag.is_empty(), "diagnostics produced");
        assert!(diag.contains("51539607559"), "handle listed: {diag}");
        assert!(diag.contains("0.488"), "mean UV listed: {diag}");
        assert!(diag.contains("anchor1") && diag.contains("anchor2"),
                "both anchors labelled: {diag}");
    }
}