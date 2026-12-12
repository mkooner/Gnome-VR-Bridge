// SPDX-License-Identifier: GPL-3.0-only
//! Action API input path (IVRInput) — the supported way to read SteamVR
//! controller state.
//!
//! Why not the legacy `GetControllerState` this forwarder used before:
//! openvr.h marks it deprecated ("in favor of the new IVRInput system"),
//! and against the PSVR2 Monado driver it never returned state at all —
//! the 2026-12-10 session had both controllers tracked and moving (poses
//! valid every sample, the dashboard laser following device 2) while
//! `GetControllerState` returned None for the entire session and not one
//! button/mouse event arrived. SteamVR's input system DID have the state
//! (the dashboard and every game read it through the action API); the
//! legacy synthesis simply never reached us.
//!
//! What this module does:
//!   1. Writes a tiny action manifest + default bindings next to the
//!      executable at startup (the convention for non-Steam apps; a stable
//!      path also lets SteamVR cache the bindings).
//!   2. Registers it with `SetActionManifestPath` — the header requires
//!      this before the first `PollNextEvent`/`UpdateActionState`, so the
//!      caller must construct the reader right after `VR_Init`, before any
//!      event polling starts.
//!   3. Reads per-frame action data (`UpdateActionState` + `Get*ActionData`)
//!      and packs it into the legacy `ControllerState` layout the mapping
//!      engine already consumes — axis0 = stick, axis1.x = trigger pull,
//!      button bit 2 = grip click — so the mapping, the held-button
//!      drag/double-click semantics, `sim` mode and all unit tests are
//!      unchanged.
//!
//! The bindings use the driver's NATIVE input paths (the same names the
//! driver's own binding files use — L2/R2 analog triggers, L1/R1 digital,
//! sticks with position) bound to controller_type "playstation_vr2_sense",
//! so no controller-type remapping is involved.

use std::path::PathBuf;

use openvr::input::{VRActionHandle, VRActionSetHandle, VRActiveActionSet,
                    VRInputValueHandle};
use openvr::{Context, ControllerAxis, ControllerState, Input};
use openvr_sys::VRActiveActionSet_t;

/// Action-manifest registration happens in [`ActionReader::new`]; reads are
/// restricted per hand (see the struct docs) — no device-restriction
/// constant needed.

/// Action manifest (embedded; written next to the executable at startup).
/// Actions mirror the mapping engine's inputs: vector2 = sticks,
/// vector1 = trigger pull (0..1), boolean = grip clicks.
pub const ACTION_MANIFEST: &str = r#"{
  "action_manifest_version": 1,
  "default_bindings": [
    {
      "controller_type": "playstation_vr2_sense",
      "binding_url": "bindings_psense.json"
    }
  ],
  "actions": [
    { "name": "/actions/main/in/pointer",   "type": "vector2" },
    { "name": "/actions/main/in/scroll",    "type": "vector2" },
    { "name": "/actions/main/in/trigger_r", "type": "vector1" },
    { "name": "/actions/main/in/trigger_l", "type": "vector1" },
    { "name": "/actions/main/in/click_r",   "type": "boolean" },
    { "name": "/actions/main/in/click_l",   "type": "boolean" }
  ],
  "action_sets": [
    { "name": "/actions/main", "usage": "leftright" }
  ],
  "default_action_set": "/actions/main"
}"#;

/// Default bindings on the driver's native input paths — the same path
/// names the driver's own legacy/vrcompositor binding files use, so no
/// remapping layer is involved. Modes per input (from those files):
/// sticks = joystick (position), L2/R2 = trigger (analog pull),
/// L1/R1 = trigger (digital click).
pub const BINDINGS_PSVR2: &str = r#"{
  "name": "GNOME VR Bridge PSVR2 bindings",
  "description": "Desktop pointer/click mapping on the PS VR2 Sense (gnome-vr-bridge).",
  "controller_type": "playstation_vr2_sense",
  "options": {},
  "bindings": {
    "/actions/main": {
      "sources": [
        {
          "path": "/user/hand/right/input/right_stick",
          "mode": "joystick",
          "inputs": {
            "position": { "output": "/actions/main/in/pointer" }
          }
        },
        {
          "path": "/user/hand/left/input/left_stick",
          "mode": "joystick",
          "inputs": {
            "position": { "output": "/actions/main/in/scroll" }
          }
        },
        {
          "path": "/user/hand/right/input/r2",
          "mode": "trigger",
          "inputs": {
            "pull": { "output": "/actions/main/in/trigger_r" }
          }
        },
        {
          "path": "/user/hand/left/input/l2",
          "mode": "trigger",
          "inputs": {
            "pull": { "output": "/actions/main/in/trigger_l" }
          }
        },
        {
          "path": "/user/hand/right/input/r1",
          "mode": "trigger",
          "inputs": {
            "click": { "output": "/actions/main/in/click_r" }
          }
        },
        {
          "path": "/user/hand/left/input/l1",
          "mode": "trigger",
          "inputs": {
            "click": { "output": "/actions/main/in/click_l" }
          }
        }
      ]
    }
  }
}"#;

/// Write manifest + bindings next to the executable (falling back to
/// $XDG_RUNTIME_DIR/vr-forward when the binary directory is read-only).
/// Files with identical content are left untouched — no mtime churn, so
/// SteamVR's binding cache is not invalidated on every restart.
/// Returns the manifest path for `SetActionManifestPath`.
pub fn write_bundle() -> std::io::Result<PathBuf> {
    let mut last_err = std::io::Error::new(std::io::ErrorKind::NotFound,
                                           "no candidate directory");
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.to_path_buf());
        }
    }
    if let Ok(runtime) = std::env::var("XDG_RUNTIME_DIR") {
        candidates.push(PathBuf::from(runtime).join("vr-forward"));
    }
    for dir in candidates {
        match write_bundle_in(&dir) {
            Ok(()) => return Ok(dir.join("action_manifest.json")),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

fn write_bundle_in(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    write_if_changed(&dir.join("action_manifest.json"), ACTION_MANIFEST)?;
    write_if_changed(&dir.join("bindings_psense.json"), BINDINGS_PSVR2)
}

fn write_if_changed(path: &std::path::Path, content: &str) -> std::io::Result<()> {
    if std::fs::read_to_string(path).map(|old| old == content).unwrap_or(false) {
        return Ok(());
    }
    std::fs::write(path, content)
}

/// One frame of controller input via the action API.
#[derive(Debug, Clone, Copy)]
pub struct ActionSample {
    pub pointer: ControllerAxis, // right stick (mapping: pointer)
    pub scroll: ControllerAxis,  // left stick  (mapping: scroll)
    pub trigger_r: f32,          // R2 pull, 0..1 (mapping: held click)
    pub trigger_l: f32,          // L2 pull, 0..1 (mapping: held click)
    pub click_r: bool,           // R1 (mapping: right-click)
    pub click_l: bool,           // L1 (mapping: right-click)
}

/// True when any physical input is visibly active (above sensor noise) —
/// the journal marker that input actually reaches us.
pub fn sample_active(s: &ActionSample) -> bool {
    const EPS: f32 = 0.02;
    s.trigger_r.abs() > EPS || s.trigger_l.abs() > EPS
        || s.pointer.x.abs() > EPS || s.pointer.y.abs() > EPS
        || s.scroll.x.abs() > EPS || s.scroll.y.abs() > EPS
        || s.click_r || s.click_l
}

/// Exact-equality check for frozen-value detection: identical bits mean the
/// runtime is not updating the actions (no live input source — e.g. the
/// controllers unconnected while defaults sat at small nonzero values).
pub fn sample_identical(a: &ActionSample, b: &ActionSample) -> bool {
    a.pointer.x == b.pointer.x && a.pointer.y == b.pointer.y
        && a.scroll.x == b.scroll.x && a.scroll.y == b.scroll.y
        && a.trigger_r == b.trigger_r && a.trigger_l == b.trigger_l
        && a.click_r == b.click_r && a.click_l == b.click_l
}

/// Packs a sample into the legacy `ControllerState` layout the mapping
/// engine consumes: axis0 = stick, axis1.x = trigger pull, button bit 2 =
/// grip click — the same slots `Config` already assumes (click_axis=1,
/// button_clicks bit 2), so `Forwarder::step` is unchanged.
pub fn to_legacy_state(right_hand: bool, s: &ActionSample) -> ControllerState {
    let mut axis = [ControllerAxis { x: 0.0, y: 0.0 }; 5];
    let (stick, trigger, click) = if right_hand {
        (s.pointer, s.trigger_r, s.click_r)
    } else {
        (s.scroll, s.trigger_l, s.click_l)
    };
    axis[0] = stick;
    axis[1].x = trigger;
    ControllerState {
        packet_num: 0,
        button_pressed: u64::from(click) << 2,
        button_touched: 0,
        axis,
    }
}

fn action_handle(input: &mut Input, name: &str) -> Result<VRActionHandle, String> {
    input
        .get_action_handle(name)
        .map_err(|e| format!("action {name}: {e:?}"))
}

/// Registered action-manifest reader. Construct via [`ActionReader::new`]
/// right after `VR_Init` (SetActionManifestPath must precede the first
/// event poll), then [`ActionReader::read`] per frame.
pub struct ActionReader {
    input: Input,
    active: VRActiveActionSet,
    /// Per-hand input-source restrictors. The action set is `usage:
    /// leftright` (per-hand actions); reading with k_ulInvalidInputSource
    /// Restrict ("any device") is ambiguous with two hands/role devices
    /// and can return a stale origin's data indefinitely (2026-12-10
    /// sessions: action values frozen while the controllers were active).
    /// Each action is read restricted to ITS hand's source.
    src_left: VRInputValueHandle,
    src_right: VRInputValueHandle,
    pointer: VRActionHandle,
    scroll: VRActionHandle,
    trigger_r: VRActionHandle,
    trigger_l: VRActionHandle,
    click_r: VRActionHandle,
    click_l: VRActionHandle,
}

impl ActionReader {
    pub fn new(ctx: &Context) -> Result<ActionReader, String> {
        let manifest = write_bundle()
            .map_err(|e| format!("write manifest bundle: {e}"))?;
        let mut input = ctx
            .input()
            .map_err(|e| format!("IVRInput unavailable: {e}"))?;
        input
            .set_action_manifest(&manifest)
            .map_err(|e| format!("SetActionManifestPath ({}): {e:?}",
                                 manifest.display()))?;
        let set: VRActionSetHandle = input
            .get_action_set_handle("/actions/main")
            .map_err(|e| format!("action set /actions/main: {e:?}"))?;
        let src_right = input
            .get_input_source_handle("/user/hand/right")
            .map_err(|e| format!("input source /user/hand/right: {e:?}"))?;
        let src_left = input
            .get_input_source_handle("/user/hand/left")
            .map_err(|e| format!("input source /user/hand/left: {e:?}"))?;
        let pointer = action_handle(&mut input, "/actions/main/in/pointer")?;
        let scroll = action_handle(&mut input, "/actions/main/in/scroll")?;
        let trigger_r = action_handle(&mut input, "/actions/main/in/trigger_r")?;
        let trigger_l = action_handle(&mut input, "/actions/main/in/trigger_l")?;
        let click_r = action_handle(&mut input, "/actions/main/in/click_r")?;
        let click_l = action_handle(&mut input, "/actions/main/in/click_l")?;
        let active = VRActiveActionSet(VRActiveActionSet_t {
            ulActionSet: set.0,
            ulRestrictedToDevice: 0, // k_ulInvalidInputValueHandle: all devices
            ulSecondaryActionSet: 0,
            unPadding: 0,
            nPriority: 0, // default priority
        });
        Ok(ActionReader {
            input, active, src_left, src_right,
            pointer, scroll, trigger_r, trigger_l, click_r, click_l,
        })
    }

    /// Re-resolve the per-hand input-source restrictors against the runtime's
    /// CURRENT devices.
    ///
    /// The handles from `new()` are resolved once, at forwarder startup. When
    /// a controller is re-enumerated mid-session (new tracked-device index —
    /// the 2026-12-11 00:30 session logged right 2→3, left 1→4), the old
    /// restrictors point at a dead/absent source and EVERY action read —
    /// trigger, stick, click — returns exactly 0.00 for the rest of the
    /// session, while pose (re-resolved every second) keeps working: the
    /// "cursor moves but the trigger never clicks" signature. The role
    /// re-resolution loop calls this whenever a device index changes, so the
    /// action reads follow the controllers to their new slots.
    pub fn refresh_sources(&mut self) -> Result<(), String> {
        self.src_right = self
            .input
            .get_input_source_handle("/user/hand/right")
            .map_err(|e| format!("re-resolve input source /user/hand/right: {e:?}"))?;
        self.src_left = self
            .input
            .get_input_source_handle("/user/hand/left")
            .map_err(|e| format!("re-resolve input source /user/hand/left: {e:?}"))?;
        Ok(())
    }

    /// Read one frame; `None` when the runtime returns no data (e.g. the
    /// manifest/binding did not load) — the caller falls back to the legacy
    /// path for that frame and warns if it persists.
    pub fn read(&mut self) -> Option<ActionSample> {
        let mut sets = [self.active];
        self.input.update_actions(&mut sets).ok()?;
        let p = self.input
            .get_analog_action_data(self.pointer, self.src_right).ok()?;
        let s = self.input
            .get_analog_action_data(self.scroll, self.src_left).ok()?;
        let tr = self.input
            .get_analog_action_data(self.trigger_r, self.src_right).ok()?;
        let tl = self.input
            .get_analog_action_data(self.trigger_l, self.src_left).ok()?;
        let cr = self.input
            .get_digital_action_data(self.click_r, self.src_right).ok()?;
        let cl = self.input
            .get_digital_action_data(self.click_l, self.src_left).ok()?;
        Some(ActionSample {
            pointer: ControllerAxis { x: p.0.x, y: p.0.y },
            scroll: ControllerAxis { x: s.0.x, y: s.0.y },
            trigger_r: tr.0.x,
            trigger_l: tl.0.x,
            click_r: cr.0.bState,
            click_l: cl.0.bState,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_and_bindings_parse() {
        let m: serde_json::Value =
            serde_json::from_str(ACTION_MANIFEST).expect("manifest JSON");
        let b: serde_json::Value =
            serde_json::from_str(BINDINGS_PSVR2).expect("bindings JSON");
        assert!(!m["actions"].as_array().map_or(true, Vec::is_empty));
        assert!(!b["bindings"]["/actions/main"]["sources"]
            .as_array().map_or(true, Vec::is_empty));
    }

    /// Regression: SteamVR rejects a binding file without a top-level
    /// `controller_type` member ("Binding config missing required
    /// 'controller_type' member") — every action then reads zero. The
    /// manifest's default_bindings controller_type is NOT a substitute.
    #[test]
    fn bindings_file_declares_controller_type_at_top_level() {
        let b: serde_json::Value = serde_json::from_str(BINDINGS_PSVR2).unwrap();
        assert_eq!(b["controller_type"].as_str().unwrap(), "playstation_vr2_sense");
        // and the manifest must reference the same controller type
        let m: serde_json::Value = serde_json::from_str(ACTION_MANIFEST).unwrap();
        assert_eq!(m["default_bindings"][0]["controller_type"].as_str().unwrap(),
                   "playstation_vr2_sense");
    }

    #[test]
    fn binding_outputs_and_manifest_actions_match_exactly() {
        let m: serde_json::Value = serde_json::from_str(ACTION_MANIFEST).unwrap();
        let b: serde_json::Value = serde_json::from_str(BINDINGS_PSVR2).unwrap();
        let declared: Vec<String> = m["actions"].as_array().unwrap().iter()
            .map(|a| a["name"].as_str().unwrap().to_string())
            .collect();
        let mut bound: Vec<String> = Vec::new();
        for src in b["bindings"]["/actions/main"]["sources"].as_array().unwrap() {
            for input in src["inputs"].as_object().unwrap().values() {
                let out = input["output"].as_str().unwrap().to_string();
                assert!(declared.contains(&out), "binding output {out} not declared");
                bound.push(out);
            }
        }
        // every declared action is bound exactly once (no dead actions,
        // no accidental duplicates)
        for d in &declared {
            let n = bound.iter().filter(|o| **o == *d).count();
            assert_eq!(n, 1, "action {d} bound {n} times");
        }
        assert_eq!(bound.len(), declared.len());
    }

    #[test]
    fn bindings_cover_every_physical_input_of_the_mapping() {
        let b: serde_json::Value = serde_json::from_str(BINDINGS_PSVR2).unwrap();
        let mut paths: Vec<&str> = Vec::new();
        for src in b["bindings"]["/actions/main"]["sources"].as_array().unwrap() {
            paths.push(src["path"].as_str().unwrap());
        }
        for want in ["/user/hand/right/input/right_stick",
                     "/user/hand/left/input/left_stick",
                     "/user/hand/right/input/r2",
                     "/user/hand/left/input/l2",
                     "/user/hand/right/input/r1",
                     "/user/hand/left/input/l1"] {
            assert!(paths.contains(&want), "missing binding for {want}");
        }
    }

    #[test]
    fn sample_packs_into_the_legacy_slots_the_mapping_reads() {
        let s = ActionSample {
            pointer: ControllerAxis { x: 0.5, y: -0.25 },
            scroll: ControllerAxis { x: 0.125, y: 0.75 },
            trigger_r: 0.9,
            trigger_l: 0.1,
            click_r: true,
            click_l: false,
        };
        // right hand: pointer on axis0, R2 pull on axis1.x, R1 -> grip bit 2
        let r = to_legacy_state(true, &s);
        assert_eq!(r.axis[0].x, 0.5);
        assert_eq!(r.axis[0].y, -0.25);
        assert_eq!(r.axis[1].x, 0.9);
        assert_ne!(r.button_pressed & (1 << 2), 0);
        // left hand: scroll on axis0.y, L2 pull on axis1.x, L1 released
        let l = to_legacy_state(false, &s);
        assert_eq!(l.axis[0].y, 0.75);
        assert_eq!(l.axis[1].x, 0.1);
        assert_eq!(l.button_pressed & (1 << 2), 0);
        // untouched axes stay zero (no ghost input)
        assert_eq!(l.axis[2].x, 0.0);
        assert_eq!(l.axis[2].y, 0.0);
    }

    #[test]
    fn active_detection_has_a_noise_floor() {
        let zero = ActionSample {
            pointer: ControllerAxis { x: 0.0, y: 0.0 },
            scroll: ControllerAxis { x: 0.0, y: 0.0 },
            trigger_r: 0.0,
            trigger_l: 0.0,
            click_r: false,
            click_l: false,
        };
        assert!(!sample_active(&zero));
        let mut s = zero;
        s.trigger_r = 0.03;
        assert!(sample_active(&s));
        let mut s = zero;
        s.click_l = true;
        assert!(sample_active(&s));
    }
}
