// SPDX-License-Identifier: GPL-3.0-only
// D-Bus service for the GNOME extension and other system integrations.
//
// Bus name:  io.github.gnomevrbridge
// Path:      /io/github/gnomevrbridge
// Interface: io.github.gnomevrbridge.Service1
//
// The service runs on a dedicated thread with a current-thread tokio runtime.
// The main thread communicates via:
//   - std::sync::mpsc (dbus → main): BridgeCmd (Reconnect / SetDebug / Quit)
//   - tokio unbounded (main → dbus): StatusSnapshot updates
//
// v1 does not emit PropertiesChanged signals; clients poll properties or
// call GetStatus (the extension polls every few seconds).

use std::sync::{Arc, Mutex};

use zbus::interface;

pub const BUS_NAME: &str = "io.github.gnomevrbridge";
pub const OBJECT_PATH: &str = "/io/github/gnomevrbridge";
// The #[interface] macro requires a string literal, so the interface name is
// repeated there; this constant documents/uses it elsewhere (e.g. tests).
#[allow(dead_code)]
pub const IFACE_NAME: &str = "io.github.gnomevrbridge.Service1";

/// Commands from the D-Bus thread to the main (EIS) thread.
#[derive(Debug)]
pub enum BridgeCmd {
    Reconnect,
    SetDebug(bool),
    Quit,
}

/// Status snapshot pushed from the main thread.
#[derive(Debug, Clone, Default)]
pub struct StatusSnapshot {
    pub state: String,
    pub awaiting_approval: bool,
    pub status_json: String,
}

struct ServiceIface {
    snap: Arc<Mutex<StatusSnapshot>>,
    debug: Arc<Mutex<bool>>,
    cmd_tx: std::sync::mpsc::Sender<BridgeCmd>,
}

#[interface(interface = "io.github.gnomevrbridge.Service1")]
impl ServiceIface {
    /// Current session state: disconnected|connecting|eis-connecting|ready|failed
    #[zbus(property(emits_changed_signal = "false"))]
    fn state(&self) -> String {
        self.snap.lock().map(|s| s.state.clone()).unwrap_or_default()
    }

    /// True while the portal consent dialog is pending.
    #[zbus(property(emits_changed_signal = "false"))]
    fn awaiting_approval(&self) -> bool {
        self.snap.lock().map(|s| s.awaiting_approval).unwrap_or(false)
    }

    /// Full status as JSON (same schema as the socket `status` command).
    #[zbus(property(emits_changed_signal = "false"))]
    fn status_json(&self) -> String {
        self.snap.lock().map(|s| s.status_json.clone()).unwrap_or_else(|_| "{}".into())
    }

    /// Debug logging toggle (get/set).
    #[zbus(property(emits_changed_signal = "false"))]
    fn debug_logging(&self) -> bool {
        *self.debug.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[zbus(property)]
    fn set_debug_logging(&self, enabled: bool) {
        *self.debug.lock().unwrap_or_else(|e| e.into_inner()) = enabled;
        let _ = self.cmd_tx.send(BridgeCmd::SetDebug(enabled));
    }

    /// Number of connected socket clients is not tracked here; this method
    /// exists for symmetry/future use.
    fn get_status(&self) -> String {
        self.snap.lock().map(|s| s.status_json.clone()).unwrap_or_else(|_| "{}".into())
    }

    /// Trigger a session reconnect (raises a new consent dialog if needed).
    async fn reconnect(&self) {
        if let Err(e) = self.cmd_tx.send(BridgeCmd::Reconnect) {
            eprintln!("[bridge][dbus] reconnect command failed: {e}");
        }
    }

    /// Request a graceful shutdown of the daemon (same security domain as
    /// the input socket — session-bus peers of the same user only).
    async fn quit(&self) {
        let _ = self.cmd_tx.send(BridgeCmd::Quit);
    }
}

/// Spawn the D-Bus service thread. Returns the command receiver for the main
/// thread and the thread join handle.
pub fn spawn(
    status_rx: tokio::sync::mpsc::UnboundedReceiver<StatusSnapshot>,
    debug: bool,
) -> (std::sync::mpsc::Receiver<BridgeCmd>, std::thread::JoinHandle<()>) {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<BridgeCmd>();

    let handle = std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                eprintln!("[bridge][dbus] failed to create tokio runtime: {e}");
                return;
            }
        };
        rt.block_on(async move {
            let builder = match zbus::connection::Builder::session()
                .and_then(|b| b.name(BUS_NAME))
            {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("[bridge][dbus] failed to build session connection: {e}");
                    return;
                }
            };
            let conn = match builder.build().await {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[bridge][dbus] failed to connect/own {BUS_NAME}: {e}");
                    return;
                }
            };

            let snap = Arc::new(Mutex::new(StatusSnapshot::default()));
            let dbg = Arc::new(Mutex::new(debug));

            // status update pump
            let snap_for_pump = snap.clone();
            tokio::spawn(async move {
                let mut rx = status_rx;
                while let Some(s) = rx.recv().await {
                    if let Ok(mut cur) = snap_for_pump.lock() {
                        *cur = s;
                    }
                }
            });

            let iface = ServiceIface {
                snap,
                debug: dbg,
                cmd_tx,
            };
            if let Err(e) = conn.object_server().at(OBJECT_PATH, iface).await {
                eprintln!("[bridge][dbus] failed to register object: {e}");
                return;
            }
            eprintln!("[bridge][dbus] service up: {BUS_NAME} {OBJECT_PATH}");

            // keep the connection alive until the main thread quits
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        });
    });

    (cmd_rx, handle)
}
