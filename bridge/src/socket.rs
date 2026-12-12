// SPDX-License-Identifier: GPL-3.0-only
// Unix socket server for the VR input interface.
//
// Multi-client, line-based, non-blocking. Socket is created 0600 inside a
// 0700 runtime dir — only the same user can inject input (documented in
// docs/VR_INPUT_PROTOCOL.md).

use std::collections::HashSet;
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

const MAX_CLIENTS: usize = 16;
const MAX_LINE: usize = 64 * 1024;

/// Marker line returned by read_client() when a client disconnected.
pub const DISCONNECTED: &str = "\x00DISCONNECT";

struct Client {
    id: u64,
    stream: UnixStream,
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
    /// Keycodes this client pressed but never released (R6 cleanup: on
    /// disconnect the daemon injects key-up for each, so a crashed or
    /// Ctrl-C'd client cannot leave a key stuck down in Mutter).
    held_keys: HashSet<u32>,
    /// Pointer buttons this client pressed but never released (same cleanup
    /// rationale as held_keys — a dangling `button down` would stick).
    held_buttons: HashSet<u32>,
}

pub struct SocketServer {
    listener: UnixListener,
    #[allow(dead_code)]
    path: PathBuf,
    clients: Vec<Client>,
    next_id: u64,
}

impl SocketServer {
    pub fn bind(path: &Path) -> std::io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
        if path.symlink_metadata().is_ok() {
            // Liveness check before stealing the path: if a live daemon is
            // accepting on this socket, refuse to start (prevents two
            // daemons when the extension spawns one while a manual one
            // runs). A stale socket file (dead daemon) is removed.
            match UnixStream::connect(path) {
                Ok(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AddrInUse,
                        "another gnome-vr-bridge daemon is already running \
                         (live socket); stop it first or use --socket PATH",
                    ));
                }
                Err(_) => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let listener = UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;
        Ok(SocketServer {
            listener,
            path: path.to_path_buf(),
            clients: Vec::new(),
            next_id: 1,
        })
    }

    pub fn fd(&self) -> libc::c_int {
        self.listener.as_raw_fd()
    }

    #[allow(dead_code)]
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    pub fn accept_pending(&mut self) {
        loop {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    if self.clients.len() >= MAX_CLIENTS {
                        eprintln!("[bridge][sock] max clients reached — rejecting");
                        continue;
                    }
                    stream.set_nonblocking(true).ok();
                    let id = self.next_id;
                    self.next_id += 1;
                    eprintln!("[bridge][sock] client {id} connected");
                    self.clients.push(Client {
                        id,
                        stream,
                        read_buf: Vec::with_capacity(1024),
                        write_buf: Vec::new(),
                        held_keys: HashSet::new(),
                        held_buttons: HashSet::new(),
                    });
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => {
                    eprintln!("[bridge][sock] accept error: {e}");
                    break;
                }
            }
        }
    }

    pub fn client_fds(&self) -> Vec<libc::c_int> {
        self.clients.iter().map(|c| c.stream.as_raw_fd()).collect()
    }

    /// Read from client `idx`; returns complete lines plus a DISCONNECTED
    /// marker if the client went away.
    pub fn read_client(&mut self, idx: usize) -> Vec<String> {
        let mut lines = Vec::new();
        let mut eof = false;
        if idx >= self.clients.len() {
            return lines;
        }
        let client = &mut self.clients[idx];
        let mut buf = [0u8; 4096];
        loop {
            match client.stream.read(&mut buf) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    if client.read_buf.len() + n > MAX_LINE {
                        eprintln!("[bridge][sock] line overflow — dropping buffer");
                        client.read_buf.clear();
                    }
                    client.read_buf.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) => {
                    eof = true;
                    break;
                }
            }
        }
        while let Some(pos) = client.read_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = client.read_buf.drain(..=pos).collect();
            let mut s = String::from_utf8_lossy(&line[..line.len() - 1]).into_owned();
            s.push('\n');
            lines.push(s);
        }
        if eof {
            lines.push(DISCONNECTED.to_string());
        }
        lines
    }

    pub fn queue_response(&mut self, idx: usize, response: &str) {
        if idx >= self.clients.len() {
            return;
        }
        let client = &mut self.clients[idx];
        client.write_buf.extend_from_slice(response.as_bytes());
        self.flush_client(idx);
    }

    fn flush_client(&mut self, idx: usize) {
        if idx >= self.clients.len() {
            return;
        }
        let client = &mut self.clients[idx];
        while !client.write_buf.is_empty() {
            match client.stream.write(&client.write_buf) {
                Ok(0) => {
                    client.write_buf.clear();
                    break;
                }
                Ok(n) => {
                    client.write_buf.drain(..n);
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(_) => {
                    client.write_buf.clear();
                    break;
                }
            }
        }
    }

    pub fn flush_pending(&mut self, idx: usize) {
        self.flush_client(idx);
    }

    pub fn client_has_pending(&self, idx: usize) -> bool {
        self.clients.get(idx).map(|c| !c.write_buf.is_empty()).unwrap_or(false)
    }

    /// Stable per-connection id (for log attribution). 0 if idx is invalid.
    pub fn client_id(&self, idx: usize) -> u64 {
        self.clients.get(idx).map(|c| c.id).unwrap_or(0)
    }

    /// Record a key state change for client `idx` (R6: keys pressed but
    /// never released are cleaned up when the client goes away).
    pub fn note_key(&mut self, idx: usize, keycode: u32, press: bool) {
        if let Some(c) = self.clients.get_mut(idx) {
            if press {
                c.held_keys.insert(keycode);
            } else {
                c.held_keys.remove(&keycode);
            }
        }
    }

    /// Record a pointer-button state change for client `idx` (same cleanup
    /// rationale as note_key — a dangling `button down` would stick).
    pub fn note_button(&mut self, idx: usize, button: u32, press: bool) {
        if let Some(c) = self.clients.get_mut(idx) {
            if press {
                c.held_buttons.insert(button);
            } else {
                c.held_buttons.remove(&button);
            }
        }
    }

    /// Collect (and clear) every key/button held across ALL clients. Used
    /// by the `idle` command: libei requires the caller to release held
    /// buttons/keys BEFORE stop_emulating, and the devices are still
    /// emulating at that point.
    pub fn take_held_all(&mut self) -> (Vec<u32>, Vec<u32>) {
        let mut keys = Vec::new();
        let mut buttons = Vec::new();
        for c in self.clients.iter_mut() {
            keys.extend(std::mem::take(&mut c.held_keys));
            buttons.extend(std::mem::take(&mut c.held_buttons));
        }
        keys.sort_unstable();
        buttons.sort_unstable();
        (keys, buttons)
    }

    /// Remove client `idx` and return the keys and buttons it left held, so
    /// the caller can inject the matching up events (R6).
    pub fn remove_client(&mut self, idx: usize) -> (Vec<u32>, Vec<u32>) {
        if idx < self.clients.len() {
            let c = self.clients.remove(idx);
            eprintln!("[bridge][sock] client {} disconnected", c.id);
            (
                c.held_keys.into_iter().collect(),
                c.held_buttons.into_iter().collect(),
            )
        } else {
            (Vec::new(), Vec::new())
        }
    }
}
