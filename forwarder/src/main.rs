// SPDX-License-Identifier: GPL-3.0-only
//! vr-forward — SteamVR controller input forwarder for gnome-vr-bridge.
//!
//! Modes:
//!   probe [seconds]  — measure the input surface: connect to the running
//!                      SteamVR session, enumerate devices, print legacy
//!                      controller-state changes (see below).
//!   forward          — live forwarding: read controller state and send the
//!                      mapped pointer/click/scroll/key commands to the bridge
//!                      socket (docs/VR_INPUT_PROTOCOL.md). Needs a running
//!                      SteamVR session + the bridge daemon.
//!   sim              — feed scripted synthetic controller states through the
//!                      SAME mapping and send real bridge commands; lets the
//!                      whole pipeline (mapping -> socket -> EIS -> app) be
//!                      exercised without a VR session.
//!
//! Chain: PSVR2 controllers -> SteamVR -> vr-forward -> bridge socket -> EIS
//! -> GNOME. Mapping reference: docs/PSVR2_INPUT_SURFACE.md.

mod forward;

use std::time::{Duration, Instant};

use openvr::button_id;
use openvr::property;
use openvr::{init as vr_init, ApplicationType, ControllerState, TrackedControllerRole,
            TrackedDeviceClass, TrackedDeviceIndex};

const MAX_DEVICES: u32 = 16;

/// bit -> human name for the legacy button ids this crate knows about.
fn button_legend() -> Vec<(u64, &'static str)> {
    vec![
        (1 << button_id::SYSTEM as u32, "System"),
        (1 << button_id::APPLICATION_MENU as u32, "AppMenu"),
        (1 << button_id::GRIP as u32, "Grip"),
        (1 << button_id::DPAD_LEFT as u32, "DPadL"),
        (1 << button_id::DPAD_UP as u32, "DPadU"),
        (1 << button_id::DPAD_RIGHT as u32, "DPadR"),
        (1 << button_id::DPAD_DOWN as u32, "DPadD"),
        (1 << button_id::A as u32, "A"),
        (1 << button_id::PROXIMITY_SENSOR as u32, "Proximity"),
        (1 << button_id::AXIS0 as u32, "Axis0(click?)"),
        (1 << button_id::AXIS1 as u32, "Axis1"),
        (1 << button_id::AXIS2 as u32, "Axis2"),
        (1 << button_id::AXIS3 as u32, "Axis3"),
        (1 << button_id::AXIS4 as u32, "Axis4"),
        (1 << button_id::STEAM_VR_TOUCHPAD as u32, "Touchpad(click)"),
        (1 << button_id::STEAM_VR_TRIGGER as u32, "Trigger"),
        (1 << button_id::DASHBOARD_BACK as u32, "DashboardBack"),
    ]
}

fn legend_name(bit: u32, legend: &[(u64, &'static str)]) -> String {
    let m = 1u64 << bit;
    match legend.iter().find(|(v, _)| *v == m) {
        Some((_, name)) => format!(" = {name}"),
        None => String::new(),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mode = args.get(1).map(|s| s.as_str()).unwrap_or("probe");
    match mode {
        "probe" => {
            let duration_s: u64 = args
                .get(2)
                .and_then(|s| s.parse().ok())
                .unwrap_or(15);
            run_probe(duration_s);
        }
        "forward" => forward::run_forward(),
        "sim" => forward::run_sim(),
        "laser-test" => forward::run_laser_test(),
        other => {
            eprintln!("vr-forward: unknown mode '{other}' (probe|forward|sim|laser-test)");
            std::process::exit(2);
        }
    }
}

/// Connects to the SteamVR that is running, and never starts one: VR_Init as
/// `Other` launches SteamVR when there is none, so the forwarder brought it
/// back while the user was closing it (2026-12-13). `Background` fails
/// instead, so that asks first; the session itself stays `Other`, which the
/// input actions are known to work with.
pub(crate) fn connect_running() -> Result<openvr::Context, openvr::InitError> {
    drop(unsafe { vr_init(ApplicationType::Background) }?);
    unsafe { vr_init(ApplicationType::Other) }
}

fn run_probe(duration_s: u64) {
    // 1. Connect to the running SteamVR session.
    let ctx = connect_running();
    let ctx = match ctx {
        Ok(c) => c,
        Err(e) => {
            eprintln!("VR_Init failed: {e}");
            eprintln!("-> Is SteamVR running? Start your VR session, then re-run.");
            std::process::exit(1);
        }
    };
    println!("[probe] connected to the SteamVR runtime");

    let sys = match ctx.system() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("IVRSystem unavailable: {e}");
            std::process::exit(1);
        }
    };

    // 2. Wait for devices (the runtime may still be initializing the driver).
    println!("[probe] waiting for tracked devices (driver init can take a while)...");
    let waited = Instant::now();
    loop {
        let mut any = false;
        for i in 0..MAX_DEVICES {
            if sys.is_tracked_device_connected(TrackedDeviceIndex(i)) {
                any = true;
                break;
            }
        }
        if any || waited.elapsed() > Duration::from_secs(30) {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    println!("[probe] devices appeared after {:.1}s:", waited.elapsed().as_secs_f32());

    // 3. Enumerate tracked devices.
    let legend = button_legend();
    println!("[probe] devices:");
    let mut found_any = false;
    for i in 0..MAX_DEVICES {
        let idx = TrackedDeviceIndex(i);
        if !sys.is_tracked_device_connected(idx) {
            continue;
        }
        found_any = true;
        let class = match sys.tracked_device_class(idx) {
            TrackedDeviceClass::HMD => "HMD",
            TrackedDeviceClass::Controller => "Controller",
            TrackedDeviceClass::GenericTracker => "Tracker",
            TrackedDeviceClass::TrackingReference => "Ref",
            TrackedDeviceClass::DisplayRedirect => "Redirect",
            _ => "Other",
        };
        let model = sys
            .string_tracked_device_property(idx, property::ModelNumber_String)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "?".into());
        let tsys = sys
            .string_tracked_device_property(idx, property::TrackingSystemName_String)
            .map(|c| c.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "?".into());
        let role = match sys.get_controller_role_for_tracked_device_index(idx) {
            Some(TrackedControllerRole::LeftHand) => " LEFT",
            Some(TrackedControllerRole::RightHand) => " RIGHT",
            _ => "",
        };
        println!("  [{i}] {class}{role}: model={model} system={tsys}");
    }
    if !found_any {
        println!("  (no connected devices)");
    }

    let left = sys.tracked_device_index_for_controller_role(TrackedControllerRole::LeftHand);
    let right = sys.tracked_device_index_for_controller_role(TrackedControllerRole::RightHand);
    println!(
        "[probe] controller role lookup: left={left:?} right={right:?}"
    );
    if left.is_none() && right.is_none() {
        println!("[probe] WARNING: no controller roles found — legacy input may be absent;\n\
                  the driver may expose input only through the action API (next probe phase).");
    }

    // 3. Watch legacy controller state for changes.
    println!(
        "[probe] watching legacy controller state for {duration_s}s — \
         press every button, move every stick, tap/scroll touchpads.\n\
         [probe] unknown bit numbers are expected for PSVR2 (mapping is empirical);"
    );
    println!("[probe] report which control you pressed for each printed bit/axis.");

    let mut last: [Option<ControllerState>; 2] = [None, None];
    let mut warned: [bool; 2] = [false, false];
    let hands: [(&str, Option<TrackedDeviceIndex>); 2] = [("left", left), ("right", right)];
    let start = Instant::now();
    let mut last_beat = Instant::now();

    while start.elapsed() < Duration::from_secs(duration_s) {
        for (hi, (name, idx_opt)) in hands.iter().enumerate() {
            let Some(idx) = idx_opt else { continue };
            match sys.controller_state(*idx) {
                None => {
                    if !warned[hi] {
                        println!("  {name}: controller_state() returned None \
                                  (no legacy state from this driver)");
                        warned[hi] = true;
                    }
                }
                Some(st) => {
                    if let Some(prev) = last[hi] {
                        let diff = st.button_pressed ^ prev.button_pressed;
                        for bit in 0..64 {
                            if diff & (1u64 << bit) != 0 {
                                let state = if st.button_pressed & (1u64 << bit) != 0 {
                                    "PRESSED"
                                } else {
                                    "released"
                                };
                                println!("  [{:>6.1}s] {name}: button bit {bit:>2} {state}{}",
                                         start.elapsed().as_secs_f32(),
                                         legend_name(bit, &legend));
                            }
                        }
                        let tdiff = st.button_touched ^ prev.button_touched;
                        for bit in 0..64 {
                            if tdiff & (1u64 << bit) != 0 {
                                let state = if st.button_touched & (1u64 << bit) != 0 {
                                    "touch"
                                } else {
                                    "untouch"
                                };
                                println!("  [{:>6.1}s] {name}: touched bit {bit:>2} {state}{}",
                                         start.elapsed().as_secs_f32(),
                                         legend_name(bit, &legend));
                            }
                        }
                        for (ai, ax) in st.axis.iter().enumerate() {
                            let pax = &prev.axis[ai];
                            if (ax.x - pax.x).abs() > 0.01 || (ax.y - pax.y).abs() > 0.01 {
                                println!("  [{:>6.1}s] {name}: axis{ai} = ({:+.2}, {:+.2})",
                                         start.elapsed().as_secs_f32(), ax.x, ax.y);
                            }
                        }
                    }
                    last[hi] = Some(st);
                }
            }
        }
        if last_beat.elapsed() >= Duration::from_secs(2) {
            let beats: Vec<String> = hands
                .iter()
                .map(|(name, idx)| {
                    let pkt = idx
                        .and_then(|i| sys.controller_state(i))
                        .map(|s| s.packet_num)
                        .unwrap_or(0);
                    format!("{name}={pkt}")
                })
                .collect();
            println!("  [heartbeat {}s] packets: {}", start.elapsed().as_secs(), beats.join(" "));
            last_beat = Instant::now();
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    println!("[probe] done.");
}
