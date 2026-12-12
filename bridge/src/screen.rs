// SPDX-License-Identifier: GPL-3.0-only
// Screen geometry from Mutter's DisplayConfig.
//
// The forwarder's laser mode maps the controller's pointing direction to
// absolute pointer coordinates in PHYSICAL pixels (the bridge's `abs`
// command space, verified by the app-matrix tests), so it needs the real
// resolution. The daemon reports it in its status JSON (`screen` object);
// this module is the single source of that number.
//
// Source: org.gnome.Mutter.DisplayConfig.GetCurrentState → per-monitor mode
// list; we take the mode flagged 'is-current' on the first monitor that has
// one (single-monitor setups: unambiguous; multi-monitor: first found —
// documented limitation, the laser mapping assumes one screen).
//
// The query runs on a short-lived current-thread tokio runtime (same pattern
// as the D-Bus service thread) so it can be called from the daemon's main
// thread, which has no runtime of its own.

use std::collections::HashMap;

use zbus::zvariant::OwnedValue;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScreenInfo {
    pub phys_w: u32,
    pub phys_h: u32,
    /// Fractional scale factor (for reference; `abs` uses physical pixels).
    pub scale: f64,
}

type Props = HashMap<String, OwnedValue>;
// mode = (name, width, height, refresh, scale, scales, props{is-current,...})
//   signature fragment: siiddada{sv} = s,i,i,d,d,ad,a{sv}
type Mode = (String, i32, i32, f64, f64, Vec<f64>, Props);
// monitor = ((connector, vendor, product, serial), modes, props)
//   signature fragment (Mutter 51): (ssss)a(siiddada{sv})a{sv} — the four
//   identity strings are a NESTED struct, not flat fields.
type Monitor = ((String, String, String, String), Vec<Mode>, Props);
// logical monitor (Mutter 51) = (x, y, scale, transform, primary, monitors, props)
type LogicalMonitor = (i32, i32, f64, u32, bool,
                       Vec<(String, String, String, String)>, Props);
type CurrentState = (u32, Vec<Monitor>, Vec<LogicalMonitor>, Props);

/// Query the current mode's physical resolution. None when the session bus
/// is unavailable or no monitor reports a current mode.
pub fn query() -> Option<ScreenInfo> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(async {
        let conn = zbus::Connection::session().await.ok()?;
        let reply = conn
            .call_method(
                Some("org.gnome.Mutter.DisplayConfig"),
                "/org/gnome/Mutter/DisplayConfig",
                Some("org.gnome.Mutter.DisplayConfig"),
                "GetCurrentState",
                &(),
            )
            .await
            .ok()?;
        let state: CurrentState = reply.body().deserialize().ok()?;
        let scale = state.2.first().map(|l| l.2).unwrap_or(1.0);
        for mon in &state.1 {
            for mode in &mon.1 {
                let is_current = mode.6
                    .get("is-current")
                    .and_then(|v| v.downcast_ref::<bool>().ok())
                    .unwrap_or(false);
                if is_current && mode.1 > 0 && mode.2 > 0 {
                    return Some(ScreenInfo {
                        phys_w: mode.1 as u32,
                        phys_h: mode.2 as u32,
                        scale,
                    });
                }
            }
        }
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_is_safe_without_a_session_bus() {
        // Must not panic even if the bus is missing; result may be None.
        let _ = query();
    }

    /// Live check (needs a GNOME session bus): run with
    /// `cargo test -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_query_reports_the_current_mode() {
        let s = query().expect("GetCurrentState query failed");
        println!("screen: {:?}", s);
        assert!(s.phys_w >= 1920 && s.phys_h >= 1080, "implausible: {s:?}");
        assert!(s.scale > 0.0);
    }
}