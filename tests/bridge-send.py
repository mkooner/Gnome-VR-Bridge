#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
"""
bridge-send.py — send commands to the GNOME VR Bridge unix socket.

Usage:
  bridge-send.py [--socket PATH] <command> [args...]
  bridge-send.py [--socket PATH] --interactive     (read commands from stdin)

Example:
  bridge-send.py abs 1536 864
  bridge-send.py type "hello vr"
  bridge-send.py status
"""
import os
import socket
import sys


def default_socket():
    runtime = os.environ.get("XDG_RUNTIME_DIR", f"/tmp/gnome-vr-bridge-{os.getuid()}")
    return os.path.join(runtime, "gnome-vr-bridge", "input.sock")


def main():
    sock_path = default_socket()
    args = sys.argv[1:]
    if args and args[0] == "--socket":
        sock_path = args[1]
        args = args[2:]

    interactive = bool(args) and args[0] == "--interactive"
    if interactive:
        args = args[1:]

    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(sock_path)
    s.settimeout(5.0)

    def send_line(line):
        s.sendall((line + "\n").encode())
        # read one response line (status/ping may return payload; commands OK/ERR)
        buf = b""
        while not buf.endswith(b"\n"):
            chunk = s.recv(65536)
            if not chunk:
                break
            buf += chunk
        return buf.decode(errors="replace").rstrip("\n")

    if interactive:
        for line in sys.stdin:
            line = line.rstrip("\n")
            if not line:
                continue
            print(send_line(line), flush=True)
            if line.strip() == "quit":
                break
    else:
        if not args:
            print("ERR no command", file=sys.stderr)
            return 2
        if len(args) == 1:
            # single argument: treat as a full command line
            line = args[0]
        else:
            cmd = args[0]
            if cmd == "type":
                line = "type " + " ".join(args[1:])
            else:
                line = " ".join(args)
        print(send_line(line))
    s.close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
