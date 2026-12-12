// SPDX-License-Identifier: GPL-3.0-only
// Non-blocking logging for the live loop.
//
// Root-cause fix (2026-12-10 session forensics): forwarder pid 693802 went
// silent for 66 s mid-session (beats are every 5 s; last beat 16:41:12,
// killed ~16:42:20). The loop's only unbounded operation was `println!` —
// stdout is line-buffered and BLOCKING: when the journal pipeline applied
// backpressure (the study logger was emitting a reserved-event flood —
// 227k lines of VREvent_Reserved_0114 in a single 16:03 session), every
// println in the live loop stalled, taking forwarding down with it.
//
// Fix: a dedicated logger thread owns stdout. The live loop only does
// `try_send` on a BOUNDED channel — when the channel is full the line is
// dropped and counted (reported periodically), never blocked on. The live
// loop can therefore no longer be killed by log backpressure, whatever the
// journal does.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Bounded so backpressure manifests as counted drops, never as blocking.
const QUEUE_CAP: usize = 8192;

static TX: OnceLock<SyncSender<String>> = OnceLock::new();
static DROPPED: AtomicU64 = AtomicU64::new(0);
/// Set by [`shutdown`]: the logger thread stops its receive loop at the next
/// tick (<=200 ms) and drains the queue before exiting.
static STOP: AtomicBool = AtomicBool::new(false);
/// The logger thread, so [`shutdown`] can wait for the drain. Mutex-wrapped:
/// `JoinHandle::join` consumes the handle, and it must be taken out exactly
/// once (a second shutdown would find None and skip the join).
static HANDLE: OnceLock<Mutex<Option<std::thread::JoinHandle<()>>>> = OnceLock::new();

/// Start the logger thread. Call once, early. Before this, `line` writes
/// directly (startup ordering is preserved: those writes are synchronous).
pub fn init() {
    let (tx, rx): (SyncSender<String>, Receiver<String>) = mpsc::sync_channel(QUEUE_CAP);
    if TX.set(tx).is_err() {
        return; // already initialized
    }
    let handle = std::thread::spawn(move || {
        let mut report_at = Instant::now() + Duration::from_secs(10);
        loop {
            // recv_timeout keeps the thread responsive to drop reports;
            // a blocked stdout write here delays ONLY logging, never input.
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(line) => {
                    // Lock PER WRITE, never held across the loop: a
                    // permanently held stdout lock deadlocked any other
                    // writer in the process (found by the first laser-test
                    // run — its println! blocked on this thread's lock).
                    let mut out = std::io::stdout().lock();
                    let _ = writeln!(out, "{line}");
                    let _ = out.flush();
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if STOP.load(Ordering::Relaxed) {
                        break; // shutdown(): drain below, then exit
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if DROPPED.load(Ordering::Relaxed) > 0 && Instant::now() >= report_at {
                let n = DROPPED.swap(0, Ordering::Relaxed);
                let mut out = std::io::stdout().lock();
                let _ = writeln!(out,
                    "[forward] WARNING: {n} log line(s) dropped (stdout backpressure — \
                     input forwarding unaffected)");
                let _ = out.flush();
                report_at = Instant::now() + Duration::from_secs(10);
            }
        }
        // drain whatever is queued, then exit
        while let Ok(line) = rx.try_recv() {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}");
        }
        let _ = std::io::stdout().flush();
    });
    let _ = HANDLE.get_or_init(|| Mutex::new(None));
    if let Some(holder) = HANDLE.get() {
        *holder.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
    }
}

/// Stop logging and flush everything queued, blocking until the logger
/// thread has drained and exited. Call this immediately before a process
/// exit so the final evidence lines reach the journal — `process::exit`
/// kills every other thread instantly, mid-queue (the quit-exit proof of
/// 2026-12-12 depends on this: the VREvent_Quit line must be visible).
///
/// Bounded in practice: the thread notices STOP within 200 ms and the drain
/// is capped at QUEUE_CAP lines. A permanently wedged stdout would hold the
/// join — the pre-fix behaviour (SIGKILL at the runtime's grace period) is
/// the fallback there anyway, so nothing regresses.
pub fn shutdown() {
    STOP.store(true, Ordering::Relaxed);
    if let Some(holder) = HANDLE.get() {
        if let Some(h) = holder.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = h.join();
        }
    }
}

/// Log one line. Never blocks: drops (and counts) when the queue is full.
pub fn line(msg: &str) {
    match TX.get() {
        Some(tx) => {
            if tx.try_send(msg.to_string()).is_err() {
                // full (or receiver gone): count, never block
                DROPPED.fetch_add(1, Ordering::Relaxed);
            }
        }
        None => println!("{msg}"), // pre-init / test context: direct write
    }
}
