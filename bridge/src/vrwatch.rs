// SPDX-License-Identifier: GPL-3.0-only
// SteamVR watcher: keeps `vr-forward` alive exactly while the SteamVR
// runtime (vrserver) runs, and stops it when SteamVR exits.
//
// This makes "enable VR input" actually mean VR input: the extension
// spawns the daemon; the daemon spawns the forwarder when a VR session
// starts. No manual steps, no systemd. The forwarder binary is expected
// next to this executable (extension bin/vr-forward); override with the
// VR_FORWARD_BIN environment variable (dev runs from the repo).
//
// Lifecycle rules:
//   * vrserver appears + session Ready  → spawn `vr-forward forward`
//   * forwarder exits while vrserver up → retry (5 s spacing; the VR
//     runtime needs time to come up after vrserver starts)
//   * forwarder ran stably (>60 s)     → failure counter resets
//   * 10 failures in a row             → give up until vrserver restarts
//   * SteamVR asked the forwarder to quit → none for that vrserver any
//     more: it is shutting down; the next vrserver (another pid) gets one
//   * vrserver exits                   → SIGTERM (2 s grace) then SIGKILL
//   * daemon shutdown                  → same teardown (no orphans; the
//     forwarder also self-exits if the bridge socket dies)

use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

const CHECK_INTERVAL: Duration = Duration::from_secs(2);
const RETRY_SPACING: Duration = Duration::from_secs(5);
const STABLE_UPTIME: Duration = Duration::from_secs(60);
const MAX_FAILURES: u32 = 10;
const KILL_GRACE: Duration = Duration::from_secs(2);

/// Exit code vr-forward uses when SteamVR itself requested shutdown
/// (VREvent_Quit → acknowledge → clean exit; forwarder's EXIT_RUNTIME_QUIT).
/// A quit-driven exit is the runtime's doing, NOT a forwarder failure —
/// proven 2026-12-11: three SIGKILLs (21:18:43, 21:21:22, 22:11:29), each
/// 6 s after a Quit event the pre-fix forwarder ignored; the 24 s one even
/// counted "failure 1/10" against the give-up streak.
const EXIT_RUNTIME_QUIT: i32 = 3;

/// How to read a forwarder exit:
///  * `RuntimeQuit` — the runtime asked for it (VREvent_Quit): neither a
///    failure nor a stability signal; the counter stays untouched. That
///    vrserver gets no forwarder again, only its successor does: it takes
///    seconds to exit, and the one respawned meanwhile retried VR_Init until
///    it was gone, which STARTED SteamVR again (2026-12-13: closing SteamVR
///    brought it back 3 s later, every time, until it was killed).
///  * `Stable` — ran ≥ STABLE_UPTIME: a real event; the failure streak resets.
///  * `Early` — died young: counts toward the give-up streak.
#[derive(Debug, PartialEq, Eq)]
enum ExitKind {
    RuntimeQuit,
    Stable,
    Early,
}

fn classify_exit(status: &std::process::ExitStatus, uptime: Duration) -> ExitKind {
    if status.code() == Some(EXIT_RUNTIME_QUIT) {
        ExitKind::RuntimeQuit
    } else if uptime >= STABLE_UPTIME {
        ExitKind::Stable
    } else {
        ExitKind::Early
    }
}

pub struct VrForwardSupervisor {
    child: Option<Child>,
    child_started: Option<Instant>,
    last_attempt: Option<Instant>,
    failures: u32,
    gave_up: bool,
    /// The running vrserver, as of the last tick.
    vr_pid: Option<u32>,
    /// The vrserver the child was started for.
    child_vr_pid: Option<u32>,
    /// The vrserver that asked the forwarder to quit: it is shutting down.
    quitting_pid: Option<u32>,
    logged_wait_ready: bool,
    binary: Option<PathBuf>,
    binary_resolved: bool,
    last_check: Instant,
}

impl VrForwardSupervisor {
    pub fn new() -> Self {
        VrForwardSupervisor {
            child: None,
            child_started: None,
            last_attempt: None,
            failures: 0,
            gave_up: false,
            vr_pid: None,
            child_vr_pid: None,
            quitting_pid: None,
            logged_wait_ready: false,
            binary: None,
            binary_resolved: false,
            last_check: Instant::now() - CHECK_INTERVAL,
        }
    }

    /// Resolve the forwarder binary: $VR_FORWARD_BIN, else `vr-forward`
    /// next to this executable (the packaged extension layout).
    fn resolve_binary(&mut self) -> Option<PathBuf> {
        if self.binary_resolved {
            return self.binary.clone();
        }
        self.binary_resolved = true;
        if let Ok(p) = std::env::var("VR_FORWARD_BIN") {
            let path = PathBuf::from(&p);
            if path.is_file() {
                self.binary = Some(path);
                return self.binary.clone();
            }
            eprintln!("[bridge] VR_FORWARD_BIN={p} is not a file — falling back to sibling lookup");
        }
        if let Ok(exe) = std::fs::read_link("/proc/self/exe") {
            if let Some(dir) = exe.parent() {
                let cand = dir.join("vr-forward");
                if cand.is_file() {
                    self.binary = Some(cand);
                    return self.binary.clone();
                }
            }
        }
        eprintln!("[bridge] vr-forward binary not found next to the daemon — \
                   VR input auto-start disabled (reinstall the extension, or set VR_FORWARD_BIN)");
        None
    }

    /// The SteamVR runtime process (vrserver), if there is one.
    fn vrserver_pid() -> Option<u32> {
        let entries = std::fs::read_dir("/proc").ok()?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else { continue };
            if !name_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) {
                if comm.trim() == "vrserver" {
                    return name_str.parse().ok();
                }
            }
        }
        None
    }

    /// Called from the daemon main loop; self-throttles to CHECK_INTERVAL.
    pub fn tick(&mut self, session_ready: bool) {
        if self.last_check.elapsed() < CHECK_INTERVAL {
            return;
        }
        self.last_check = Instant::now();

        self.update(Self::vrserver_pid(), session_ready);
    }

    /// One tick with the vrserver there is now.
    fn update(&mut self, pid: Option<u32>, session_ready: bool) {
        let up = pid.is_some();
        // Another pid is another session, whether or not a tick saw the gap.
        if pid != self.vr_pid {
            self.vr_pid = pid;
            if up {
                eprintln!("[bridge] SteamVR runtime detected — VR input will start automatically");
                // fresh session: reset the failure streak
                self.failures = 0;
                self.gave_up = false;
            } else {
                eprintln!("[bridge] SteamVR runtime exited");
            }
        }

        if up {
            self.maybe_spawn(session_ready);
        } else {
            self.stop_child("SteamVR exited");
        }
    }

    fn maybe_spawn(&mut self, session_ready: bool) {
        // reap an exited child first
        if let Some(child) = self.child.as_mut() {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let uptime = self
                        .child_started
                        .map(|t| t.elapsed())
                        .unwrap_or_default();
                    self.child = None;
                    self.child_started = None;
                    match classify_exit(&status, uptime) {
                        ExitKind::RuntimeQuit => {
                            self.quitting_pid = self.child_vr_pid;
                            // SteamVR sent VREvent_Quit and the forwarder
                            // exited cleanly: the runtime is shutting down
                            // (or the user is restarting it). Not a failure —
                            // the counter stays untouched either way.
                            eprintln!("[bridge] vr-forward exited cleanly at SteamVR's \
                                       request (after {uptime:?}) — waiting for the \
                                       next SteamVR session");
                        }
                        ExitKind::Stable => {
                            // ran fine for a while: this exit is a real event,
                            // not a startup failure — next tick respawns fresh
                            self.failures = 0;
                            eprintln!("[bridge] vr-forward exited after {uptime:?} ({status}) — \
                                       SteamVR still running, respawning");
                        }
                        ExitKind::Early => {
                            self.failures += 1;
                            eprintln!("[bridge] vr-forward exited early ({status}) after {uptime:?} \
                                       — failure {}/{MAX_FAILURES}", self.failures);
                            if self.failures >= MAX_FAILURES {
                                self.gave_up = true;
                                eprintln!("[bridge] vr-forward keeps failing — giving up until the \
                                           SteamVR runtime restarts (check: journalctl --user -o cat \
                                           | grep '\\[forward\\]')");
                            }
                        }
                    }
                }
                Ok(None) => return, // still running — nothing to do
                Err(e) => {
                    eprintln!("[bridge] vr-forward wait error: {e}");
                    self.child = None;
                }
            }
        }

        if self.gave_up {
            return;
        }
        if self.vr_pid.is_some() && self.vr_pid == self.quitting_pid {
            return; // shutting down: a forwarder started now would bring SteamVR back
        }
        if !session_ready {
            if !self.logged_wait_ready {
                self.logged_wait_ready = true;
                eprintln!("[bridge] SteamVR up but bridge session not ready yet — \
                           forwarder starts once ready");
            }
            return;
        }
        self.logged_wait_ready = false;

        // retry spacing (covers the VR-runtime startup window after vrserver
        // appears: VR_Init fails until the runtime is fully up)
        if let Some(at) = self.last_attempt {
            if at.elapsed() < RETRY_SPACING {
                return;
            }
        }

        let bin = match self.resolve_binary() {
            Some(b) => b,
            None => return, // logged once in resolve_binary
        };

        match Command::new(&bin).arg("forward").spawn() {
            Ok(child) => {
                eprintln!("[bridge] started vr-forward (pid {})", child.id());
                self.child = Some(child);
                self.child_started = Some(Instant::now());
                self.child_vr_pid = self.vr_pid;
                self.last_attempt = Some(Instant::now());
            }
            Err(e) => {
                eprintln!("[bridge] cannot spawn vr-forward ({bin:?}): {e}");
                self.last_attempt = Some(Instant::now());
                self.failures += 1;
                if self.failures >= MAX_FAILURES {
                    self.gave_up = true;
                }
            }
        }
    }

    /// SIGTERM the child, wait out KILL_GRACE, then SIGKILL.
    fn stop_child(&mut self, why: &str) {
        let Some(mut child) = self.child.take() else {
            self.child_started = None;
            return;
        };
        let pid = child.id() as libc::pid_t;
        eprintln!("[bridge] stopping vr-forward (pid {pid}) — {why}");
        unsafe {
            libc::kill(pid, libc::SIGTERM);
        }
        let deadline = Instant::now() + KILL_GRACE;
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Ok(None) => {
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                    let _ = child.wait();
                    break;
                }
                Err(_) => break,
            }
        }
        self.child = None;
        self.child_started = None;
    }

    /// Daemon shutdown: never leave a forwarder orphaned.
    pub fn shutdown(&mut self) {
        self.stop_child("daemon shutting down");
    }

    /// Status for the D-Bus/extension UI: (state, pid). Does not reap the
    /// child (tick() owns reaping) — a just-exited forwarder reports
    /// "running" for at most one tick interval.
    pub fn status(&self) -> (&'static str, Option<u32>) {
        match &self.child {
            Some(c) => ("running", Some(c.id())),
            None if self.gave_up => ("gave_up", None),
            None if self.vr_pid.is_some() => ("waiting", None),
            None => ("stopped", None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vrserver_detection_runs_without_panic() {
        // whatever the machine, the scan must complete and be consistent
        let a = VrForwardSupervisor::vrserver_pid();
        let b = VrForwardSupervisor::vrserver_pid();
        assert_eq!(a, b);
    }

    #[test]
    fn fresh_supervisor_is_stopped() {
        let s = VrForwardSupervisor::new();
        let (state, pid) = s.status();
        assert_eq!(state, "stopped");
        assert_eq!(pid, None);
    }

    #[test]
    fn tick_without_vrserver_spawns_nothing() {
        let mut s = VrForwardSupervisor::new();
        // force the throttle open and tick with SteamVR "up" only if it
        // really is; the safe universal assertion: no child appears when
        // vrserver is absent
        s.last_check = Instant::now() - CHECK_INTERVAL;
        if VrForwardSupervisor::vrserver_pid().is_none() {
            s.tick(true);
            assert!(s.child.is_none());
            assert_eq!(s.status().0, "stopped");
        }
    }

    #[test]
    fn shutdown_is_safe_without_child() {
        let mut s = VrForwardSupervisor::new();
        s.shutdown(); // must not panic or block
    }

    // ---- SteamVR closing (2026-12-13) ----

    /// A supervisor whose forwarder is this shell command.
    fn with_forwarder(name: &str, script: &str) -> (VrForwardSupervisor, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::temp_dir().join(format!("gvrb-test-{name}-{}", std::process::id()));
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut s = VrForwardSupervisor::new();
        s.binary = Some(path.clone());
        s.binary_resolved = true;
        (s, path)
    }

    /// Ticks with this vrserver for a while, without the retry spacing.
    fn run(s: &mut VrForwardSupervisor, pid: Option<u32>, ticks: u32) {
        for _ in 0..ticks {
            s.last_attempt = None;
            s.update(pid, true);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn closing_steamvr_gets_no_new_forwarder() {
        let (mut s, path) = with_forwarder("quit", &format!("exit {EXIT_RUNTIME_QUIT}"));
        run(&mut s, Some(1000), 1);
        assert!(s.child.is_some(), "a running SteamVR gets its forwarder");
        // It quits at SteamVR's request; vrserver 1000 takes a while to exit.
        run(&mut s, Some(1000), 25);
        assert!(s.child.is_none(), "a forwarder started now brings SteamVR back");
        assert_eq!(s.failures, 0);
        assert_eq!(s.status().0, "waiting");
        run(&mut s, None, 2);
        assert_eq!(s.status().0, "stopped");
        // The user starts SteamVR again.
        run(&mut s, Some(2000), 1);
        assert!(s.child.is_some(), "the next SteamVR gets one");
        s.shutdown();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn restarted_steamvr_gets_one_even_if_no_tick_saw_the_gap() {
        let (mut s, path) = with_forwarder("restart", &format!("exit {EXIT_RUNTIME_QUIT}"));
        run(&mut s, Some(1000), 1);
        std::thread::sleep(Duration::from_millis(200));
        run(&mut s, Some(2000), 1); // reaps the old one; its vrserver was 1000
        assert!(s.child.is_some());
        s.shutdown();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn crashed_forwarder_is_still_replaced() {
        let (mut s, path) = with_forwarder("crash", "exit 1");
        run(&mut s, Some(1000), 1);
        std::thread::sleep(Duration::from_millis(200));
        run(&mut s, Some(1000), 1);
        assert!(s.child.is_some(), "SteamVR is still running");
        assert_eq!(s.failures, 1);
        s.shutdown();
        let _ = std::fs::remove_file(path);
    }

    // ---- exit classification (bug A, 2026-12-12) ----

    fn status_exited(code: i32) -> std::process::ExitStatus {
        // unix wait-status encoding: the exit code lives in bits 8..15
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(code << 8)
    }

    fn status_signaled(sig: i32) -> std::process::ExitStatus {
        // unix wait-status encoding: a terminating signal lives in the low bits
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(sig)
    }

    #[test]
    fn quit_exit_is_runtime_quit_at_any_uptime() {
        // The 2026-12-11 shapes: a VREvent_Quit-driven clean exit must never
        // count toward the give-up streak — short (the 21:18:43 case, which
        // pre-fix logged "failure 1/10" at 24 s) or long alike.
        assert_eq!(classify_exit(&status_exited(EXIT_RUNTIME_QUIT),
                                 Duration::from_secs(5)),
                   ExitKind::RuntimeQuit);
        assert_eq!(classify_exit(&status_exited(EXIT_RUNTIME_QUIT),
                                 Duration::from_secs(300)),
                   ExitKind::RuntimeQuit);
    }

    #[test]
    fn signal_and_error_exits_keep_their_old_meaning() {
        // 21:18:43 shape: SIGKILL after 24 s → early (counted)
        assert_eq!(classify_exit(&status_signaled(9), Duration::from_secs(24)),
                   ExitKind::Early);
        // 22:11:29 shape: SIGKILL after 340 s → stable (counter resets)
        assert_eq!(classify_exit(&status_signaled(9), Duration::from_secs(340)),
                   ExitKind::Stable);
        // ordinary error exits
        assert_eq!(classify_exit(&status_exited(1), Duration::from_secs(10)),
                   ExitKind::Early);
        assert_eq!(classify_exit(&status_exited(0), Duration::from_secs(120)),
                   ExitKind::Stable);
        // boundary: exactly STABLE_UPTIME is stable
        assert_eq!(classify_exit(&status_exited(1), STABLE_UPTIME),
                   ExitKind::Stable);
    }
}
