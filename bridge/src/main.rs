// SPDX-License-Identifier: GPL-3.0-only
// GNOME VR Bridge — background service.
//
// Holds a long-lived XDG RemoteDesktop portal session (EIS/libei), exposes a
// unix-socket VR input interface, injects virtual pointer/keyboard input into
// the Mutter default seat, and reconnects with backoff on failures.
//
// See docs/VR_INPUT_PROTOCOL.md for the socket protocol and
// docs/RESEARCH.md for the architecture.

mod dbus;
mod eis;
mod eis_ffi;
mod keycode;
mod protocol;
mod screen;
mod socket;
mod vrwatch;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use eis::{EisSession, SessionState};
use protocol::Command;
use socket::{SocketServer, DISCONNECTED};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);
static CMD_SEQ: AtomicU64 = AtomicU64::new(0);
static START: OnceLock<Instant> = OnceLock::new();

/// Monotonic ms since daemon start — for log timestamps.
fn now_ms() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

extern "C" fn handle_signal(_sig: libc::c_int) {
    SHUTDOWN.store(true, Ordering::SeqCst);
}

struct Args {
    socket_path: std::path::PathBuf,
    debug: bool,
    no_dbus: bool,
}

fn default_socket_path() -> std::path::PathBuf {
    let runtime = std::env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/tmp/gnome-vr-bridge-{}", unsafe { libc::getuid() }));
    std::path::Path::new(&runtime).join("gnome-vr-bridge").join("input.sock")
}

fn parse_args() -> Result<Args, String> {
    let mut socket_path = default_socket_path();
    let mut debug = false;
    let mut no_dbus = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--socket" => {
                socket_path = args.next().map(std::path::PathBuf::from)
                    .ok_or("--socket needs a path")?;
            }
            "--debug" => debug = true,
            "--no-dbus" => no_dbus = true,
            "--version" => {
                println!("gnome-vr-bridge {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-h" | "--help" => {
                println!("gnome-vr-bridge — EIS virtual input service for GNOME Wayland\n\n\
                          options:\n\
                          \x20 --socket PATH   unix socket for the VR input interface\n\
                          \x20 --debug         verbose logging to stderr\n\
                          \x20 --no-dbus       disable the D-Bus service\n\
                          \x20 --version       print version");
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }
    Ok(Args { socket_path, debug, no_dbus })
}

fn execute_command(session: &mut EisSession, server: &mut SocketServer,
                   client_idx: usize, line: &str,
                   vrwatch: &vrwatch::VrForwardSupervisor) -> String {
    session.stats.commands_total += 1;
    let cmd = match protocol::parse_line(line) {
        Ok(c) => c,
        Err(e) => return format!("ERR {e}\n"),
    };
    match cmd {
        Command::Status => format!("{}\n", add_screen(add_vr_forward(session.status_json(), vrwatch))),
        Command::Ping => "pong\n".into(),
        Command::Idle => {
            // VR client declared idle (bug 6: the forwarder's pointing gate
            // — controllers down / ray off the virtual screen). Release held
            // keys/buttons FIRST (libei contract: logical state must be up
            // before stop_emulating; the devices are still emulating here),
            // then stop the emulation transactions so the idle virtual
            // devices + their held abs position stop sharing the pointer
            // with the physical mouse. Idempotent — vr-forward re-sends
            // `idle` every 5 s while idle holds. Accepted even when not
            // Ready: recording the intent is what defers emulation on the
            // next DEVICE_RESUMED.
            if session.state == SessionState::Ready {
                let (keys, buttons) = server.take_held_all();
                release_held(session, keys, buttons, "VR idle");
            }
            session.release_emulation("VR idle");
            "OK\n".into()
        }
        other => {
            if session.state != SessionState::Ready {
                session.stats.dropped_not_ready += 1;
                return format!("ERR session not ready (state={})\n",
                               session.state.as_str());
            }
            let r: Result<(), String> = match other {
                Command::Abs(x, y) => session.move_abs(x, y),
                Command::Rel(dx, dy) => session.move_rel(dx, dy),
                Command::Click(btn) => session.click(btn),
                Command::ButtonDown(btn) => {
                    let r = session.button_down(btn);
                    // R6: remember held buttons so a client that dies mid-drag
                    // gets its button released on disconnect.
                    if r.is_ok() {
                        server.note_button(client_idx, btn, true);
                    }
                    r
                }
                Command::ButtonUp(btn) => {
                    let r = session.button_up(btn);
                    if r.is_ok() {
                        server.note_button(client_idx, btn, false);
                    }
                    r
                }
                Command::Scroll(steps) => session.scroll(steps),
                Command::Key(code, press) => {
                    let r = session.key(code, press);
                    // R6: remember the key only once actually injected, so a
                    // client that dies before its key-up can be cleaned up.
                    if r.is_ok() {
                        server.note_key(client_idx, code, press);
                    }
                    r
                }
                Command::Mod(name, press) => {
                    match keycode::modifier_keycode(&name) {
                        Some(code) => session.key(code, press),
                        None => Err(format!("unknown modifier '{name}'")),
                    }
                }
                Command::Type(text) => {
                    match session.type_text(&text) {
                        Ok(n) => {
                            if (n as usize) < text.chars().count() {
                                // partial typing — report but succeed
                            }
                            Ok(())
                        }
                        Err(e) => Err(e),
                    }
                }
                Command::Hold(code, ms) => session.hold(code, ms),
                Command::Combo(mods, key) => {
                    let mod_refs: Vec<&str> = mods.iter().map(|s| s.as_str()).collect();
                    session.combo(&mod_refs, &key)
                }
                Command::Status | Command::Ping | Command::Idle => Ok(()), // handled above
            };
            match r {
                Ok(()) => "OK\n".into(),
                Err(e) => format!("ERR {e}\n"),
            }
        }
    }
}

/// Attach the forwarder state to a status JSON (shared by the socket
/// `status` command and the D-Bus snapshot — one source of truth).
fn add_vr_forward(mut json: serde_json::Value,
                  w: &vrwatch::VrForwardSupervisor) -> serde_json::Value {
    let (state, pid) = w.status();
    json["vr_forward"] = serde_json::json!({ "state": state, "pid": pid });
    json
}

// ---- screen geometry (for the forwarder's laser mode) ----

static SCREEN: OnceLock<Mutex<Option<screen::ScreenInfo>>> = OnceLock::new();

fn screen_cell() -> &'static Mutex<Option<screen::ScreenInfo>> {
    SCREEN.get_or_init(|| Mutex::new(None))
}

fn lock_screen() -> std::sync::MutexGuard<'static, Option<screen::ScreenInfo>> {
    screen_cell().lock().unwrap_or_else(|e| e.into_inner())
}

/// Query Mutter once and cache the result (called at startup; failures are
/// retried lazily by `add_screen` on each status request).
fn refresh_screen() {
    if let Some(info) = screen::query() {
        *lock_screen() = Some(info);
        eprintln!("[bridge] screen: {}x{} @{}x (Mutter DisplayConfig)",
                  info.phys_w, info.phys_h, info.scale);
    } else {
        eprintln!("[bridge] screen geometry unavailable (no session bus?); \
                   laser mode will fall back until a status retry succeeds");
    }
}

/// Attach `screen` to a status JSON; queries Mutter lazily when not cached.
fn add_screen(mut json: serde_json::Value) -> serde_json::Value {
    let cur = *lock_screen();
    let cur = match cur {
        Some(c) => Some(c),
        None => screen::query().inspect(|i| {
            eprintln!("[bridge] screen (late): {}x{} @{}x", i.phys_w, i.phys_h, i.scale);
            *lock_screen() = Some(*i);
        }),
    };
    json["screen"] = match cur {
        Some(s) => serde_json::json!({
            "phys_w": s.phys_w, "phys_h": s.phys_h, "scale": s.scale }),
        None => serde_json::Value::Null,
    };
    json
}

/// Inject up-events for everything a client left held (R6 cleanup on
/// disconnect, and the `idle` release — libei requires logical state
/// released before stop_emulating): stuck keys AND stuck buttons.
fn release_held(session: &mut EisSession, keys: Vec<u32>, buttons: Vec<u32>,
                why: &str) {
    if keys.is_empty() && buttons.is_empty() {
        return;
    }
    eprintln!("[bridge] {why}: {} key(s)/{} button(s) held — releasing (t={}ms)",
              keys.len(), buttons.len(), now_ms());
    for code in keys {
        if let Err(e) = session.key(code, false) {
            eprintln!("[bridge] held-key release failed (keycode {code}): {e}");
        }
    }
    for btn in buttons {
        if let Err(e) = session.button_up(btn) {
            eprintln!("[bridge] held-button release failed (button 0x{:x}): {e}", btn);
        }
    }
}

fn main() {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("gnome-vr-bridge: {e}");
            std::process::exit(2);
        }
    };

    // signals → graceful shutdown
    unsafe {
        libc::signal(libc::SIGINT, handle_signal as libc::sighandler_t);
        libc::signal(libc::SIGTERM, handle_signal as libc::sighandler_t);
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let mut server = match SocketServer::bind(&args.socket_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!(
                "gnome-vr-bridge: cannot bind socket {:?}: {e}",
                args.socket_path
            );
            // Exit code 3 = "another daemon is already running" — the
            // extension supervisor recognises it and does NOT respawn.
            std::process::exit(if e.kind() == std::io::ErrorKind::AddrInUse {
                3
            } else {
                1
            });
        }
    };
    eprintln!("[bridge] VR input socket: {:?}", args.socket_path);

    if args.no_dbus {
        eprintln!("[bridge] D-Bus service disabled (--no-dbus)");
    }

    // D-Bus service plumbing: status flows main→dbus (tokio unbounded),
    // commands flow dbus→main (std mpsc, polled each iteration).
    let (status_tx, status_rx) = tokio::sync::mpsc::unbounded_channel::<dbus::StatusSnapshot>();
    let (cmd_rx, _dbus_handle): (
        std::sync::mpsc::Receiver<dbus::BridgeCmd>,
        Option<std::thread::JoinHandle<()>>,
    ) = if args.no_dbus {
        let (tx, rx) = std::sync::mpsc::channel::<dbus::BridgeCmd>();
        drop(tx);
        (rx, None)
    } else {
        let (rx, handle) = dbus::spawn(status_rx, args.debug);
        (rx, Some(handle))
    };
    let mut last_status_push = Instant::now()
        - Duration::from_secs(10); // push immediately on first iterations

    let mut session = EisSession::new(args.debug);
    session.start();

    // SteamVR watcher: runs `vr-forward` exactly while the VR runtime lives
    let mut vrwatch = vrwatch::VrForwardSupervisor::new();

    let mut last_state = session.state;
    let mut drops_seen: u64 = 0;
    let mut reconnect_at: Option<Instant> = None;
    let mut backoff = Duration::from_secs(2);
    let max_backoff = Duration::from_secs(30);

    eprintln!("[bridge] started (pid {})", std::process::id());
    refresh_screen();

    while !SHUTDOWN.load(Ordering::SeqCst) {
        // ---- D-Bus commands (Reconnect / SetDebug / Quit) ----
        match cmd_rx.try_recv() {
            Ok(dbus::BridgeCmd::Reconnect) => {
                eprintln!("[bridge] reconnect requested via D-Bus");
                session.teardown();
                session.state = SessionState::Disconnected;
                reconnect_at = None;
                backoff = Duration::from_secs(2);
                session.start();
            }
            Ok(dbus::BridgeCmd::SetDebug(on)) => {
                session.debug = on;
                eprintln!("[bridge] debug logging {on}");
            }
            Ok(dbus::BridgeCmd::Quit) => {
                eprintln!("[bridge] quit requested via D-Bus");
                break;
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                // D-Bus service gone (or disabled); keep serving the socket.
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }

        // ---- build poll set ----
        let oeffis_fd = session.oeffis_fd();
        let ei_fd = session.ei_fd();
        let client_fds = server.client_fds();

        let mut fds: Vec<libc::pollfd> = Vec::with_capacity(3 + client_fds.len());
        if oeffis_fd >= 0 {
            fds.push(libc::pollfd { fd: oeffis_fd, events: libc::POLLIN, revents: 0 });
        }
        if ei_fd >= 0 {
            fds.push(libc::pollfd { fd: ei_fd, events: libc::POLLIN, revents: 0 });
        }
        fds.push(libc::pollfd { fd: server.fd(), events: libc::POLLIN, revents: 0 });
        let listener_slot = fds.len() - 1;
        let client_base = fds.len();
        for &fd in &client_fds {
            // POLLIN always; POLLOUT only when a response is pending
            fds.push(libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        }

        // ---- timeout: wake for reconnect timer or every 100 ms ----
        let timeout_ms = match reconnect_at {
            Some(at) => {
                let now = Instant::now();
                if at <= now {
                    0
                } else {
                    at.duration_since(now).as_millis().min(100) as i32
                }
            }
            None => 100,
        };

        let ret = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
        if ret < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                eprintln!("[bridge] poll error: {e}");
                break;
            }
            continue;
        }

        // ---- handle sources ----
        #[allow(unused_assignments)]
        let mut session_broke = false;

        // oeffis events (slot 0 if fd valid)
        if oeffis_fd >= 0 && fds[0].revents != 0 {
            if let Err(msg) = session.handle_oeffis() {
                session.note_error(&msg);
                session.teardown();
                session.state = SessionState::Disconnected;
                reconnect_at = Some(Instant::now() + backoff);
                eprintln!("[bridge] session lost ({msg}); reconnect in {:?}, attempt #{}",
                          backoff, session.stats.reconnects + 1);
                session_broke = true;
            }
        }

        // EIS events
        if !session_broke && ei_fd >= 0 {
            // ei fd slot: index 1 if oeffis_fd >= 0 else 0
            let ei_slot = if oeffis_fd >= 0 { 1 } else { 0 };
            if fds[ei_slot].revents != 0 {
                if let Err(msg) = session.handle_ei() {
                    session.note_error(&msg);
                    session.teardown();
                    session.state = SessionState::Disconnected;
                    reconnect_at = Some(Instant::now() + backoff);
                    eprintln!("[bridge] EIS lost ({msg}); reconnecting with backoff");
                }
            }
        }

        // listener
        if fds[listener_slot].revents != 0 {
            server.accept_pending();
        }

        // clients
        for i in 0..client_fds.len() {
            let idx = client_base + i;
            if idx >= fds.len() {
                continue; // client list shifted (shouldn't happen within an iteration)
            }
            let revents = fds[idx].revents;
            if revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP) != 0 {
                let lines = server.read_client(i);
                if lines.len() == 1 && lines[0] == DISCONNECTED {
                    let (keys, buttons) = server.remove_client(i);
                    release_held(&mut session, keys, buttons, "client disconnect");
                    // NO clients left → nobody is using the virtual devices:
                    // release them so the physical mouse never fights a held
                    // idle device (the SIGKILL-proof counterpart of the
                    // forwarder's `idle` — covers crashes and vrwatch kills).
                    // With other clients still connected, their emulation
                    // stands (a test client going away must not release the
                    // forwarder's devices).
                    if server.client_count() == 0 {
                        session.release_emulation("client disconnect");
                    }
                    continue;
                }
                for line in lines {
                    if line == DISCONNECTED {
                        let (keys, buttons) = server.remove_client(i);
                        release_held(&mut session, keys, buttons, "client disconnect");
                        if server.client_count() == 0 {
                            session.release_emulation("client disconnect");
                        }
                        break;
                    }
                    let resp = execute_command(&mut session, &mut server, i, &line, &vrwatch);
                    if session.debug {
                        let seq = CMD_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
                        eprintln!("[bridge][cmd t={}ms #{} c{}] {:?} -> {}",
                                  now_ms(), seq, server.client_id(i),
                                  line.trim_end(), resp.trim_end());
                    }
                    server.queue_response(i, &resp);
                }
            }
            if revents & libc::POLLOUT != 0 && server.client_has_pending(i) {
                server.flush_pending(i);
            }
        }

        // ---- state tracking / reconnect ----
        let state_changed = session.state != last_state;
        if state_changed {
            eprintln!("[bridge] state: {} -> {}", last_state.as_str(), session.state.as_str());
            last_state = session.state;
            if session.state == SessionState::Ready {
                backoff = Duration::from_secs(2); // reset on success
                let d = session.stats.dropped_not_ready.saturating_sub(drops_seen);
                if d > 0 {
                    eprintln!("[bridge] {d} command(s) were dropped while not ready (total {})",
                              session.stats.dropped_not_ready);
                }
                drops_seen = session.stats.dropped_not_ready;
            }
        }

        // ---- SteamVR watcher: forwarder lifecycle (self-throttled) ----
        vrwatch.tick(session.state == SessionState::Ready);

        // ---- push status snapshot to D-Bus thread (every 2 s or on change) ----
        if state_changed || last_status_push.elapsed() >= Duration::from_secs(2) {
            last_status_push = Instant::now();
            let status = add_screen(add_vr_forward(session.status_json(), &vrwatch));
            let snap = dbus::StatusSnapshot {
                state: session.state.as_str().to_string(),
                awaiting_approval: session.awaiting_approval(),
                status_json: status.to_string(),
            };
            let _ = status_tx.send(snap); // unbounded; Err only if receiver dropped
        }

        if let Some(at) = reconnect_at {
            if Instant::now() >= at {
                reconnect_at = None;
                session.stats.reconnects += 1;
                session.start();
                backoff = (backoff * 2).min(max_backoff);
            }
        }
    }

    eprintln!("[bridge] shutting down");
    vrwatch.shutdown();
    session.teardown();
    let _ = std::fs::remove_file(&args.socket_path);
}
