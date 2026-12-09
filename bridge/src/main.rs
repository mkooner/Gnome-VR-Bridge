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
mod socket;

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use eis::{EisSession, SessionState};
use protocol::Command;
use socket::{SocketServer, DISCONNECTED};

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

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

fn execute_command(session: &mut EisSession, line: &str) -> String {
    session.stats.commands_total += 1;
    let cmd = match protocol::parse_line(line) {
        Ok(c) => c,
        Err(e) => return format!("ERR {e}\n"),
    };
    match cmd {
        Command::Status => format!("{}\n", session.status_json()),
        Command::Ping => "pong\n".into(),
        other => {
            if session.state != SessionState::Ready {
                return format!("ERR session not ready (state={})\n",
                               session.state.as_str());
            }
            let r: Result<(), String> = match other {
                Command::Abs(x, y) => session.move_abs(x, y),
                Command::Rel(dx, dy) => session.move_rel(dx, dy),
                Command::Click(btn) => session.click(btn),
                Command::Scroll(steps) => session.scroll(steps),
                Command::Key(code, press) => session.key(code, press),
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
                Command::Status | Command::Ping => Ok(()), // handled above
            };
            match r {
                Ok(()) => "OK\n".into(),
                Err(e) => format!("ERR {e}\n"),
            }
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

    let mut last_state = session.state;
    let mut reconnect_at: Option<Instant> = None;
    let mut backoff = Duration::from_secs(2);
    let max_backoff = Duration::from_secs(30);

    eprintln!("[bridge] started (pid {})", std::process::id());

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
                    server.remove_client(i);
                    continue;
                }
                for line in lines {
                    if line == DISCONNECTED {
                        server.remove_client(i);
                        break;
                    }
                    let resp = execute_command(&mut session, &line);
                    if session.debug {
                        eprintln!("[bridge][cmd] {:?} -> {}", line.trim_end(), resp.trim_end());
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
            }
        }

        // ---- push status snapshot to D-Bus thread (every 2 s or on change) ----
        if state_changed || last_status_push.elapsed() >= Duration::from_secs(2) {
            last_status_push = Instant::now();
            let snap = dbus::StatusSnapshot {
                state: session.state.as_str().to_string(),
                awaiting_approval: session.awaiting_approval(),
                status_json: session.status_json().to_string(),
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
    session.teardown();
    let _ = std::fs::remove_file(&args.socket_path);
}
