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

pub struct VrForwardSupervisor {
    child: Option<Child>,
    child_started: Option<Instant>,
    last_attempt: Option<Instant>,
    failures: u32,
    gave_up: bool,
    vr_was_up: bool,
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
            vr_was_up: false,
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

    /// True while the SteamVR runtime process (vrserver) exists.
    fn vrserver_running() -> bool {
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return false;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else { continue };
            if !name_str.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) {
                if comm.trim() == "vrserver" {
                    return true;
                }
            }
        }
        false
    }

    /// Called from the daemon main loop; self-throttles to CHECK_INTERVAL.
    pub fn tick(&mut self, session_ready: bool) {
        if self.last_check.elapsed() < CHECK_INTERVAL {
            return;
        }
        self.last_check = Instant::now();

        let up = Self::vrserver_running();
        if up != self.vr_was_up {
            self.vr_was_up = up;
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
                    if uptime >= STABLE_UPTIME {
                        // ran fine for a while: this exit is a real event,
                        // not a startup failure — next tick respawns fresh
                        self.failures = 0;
                        eprintln!("[bridge] vr-forward exited after {uptime:?} ({status}) — \
                                   SteamVR still running, respawning");
                    } else {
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
            None if self.vr_was_up => ("waiting", None),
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
        let a = VrForwardSupervisor::vrserver_running();
        let b = VrForwardSupervisor::vrserver_running();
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
        if !VrForwardSupervisor::vrserver_running() {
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
}
