#!/bin/sh
# Shared helper for Vaahana `--control` Unix socket commands.
# Sourced by VM check and soak scripts to replace QEMU HMP/QMP helpers.

vaahana_ctl_sock() {
    printf '%s\n' "${VM_CTL:-${VAAHANA_CTL:-${VMDIR:-$HOME/atrium-vm}/ctl.sock}}"
}

vaahana_ctl() {
    _ctl_sock="$1"
    shift
    [ "$#" -gt 0 ] || return 0
    python3 -I - "$_ctl_sock" "$@" <<'PY'
import socket
import sys

sock_path = sys.argv[1]
cmds = sys.argv[2:]
rc = 0
for cmd in cmds:
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
        s.settimeout(30)
        s.connect(sock_path)
        s.sendall(cmd.encode("utf-8") + b"\n")
        buf = bytearray()
        while True:
            chunk = s.recv(4096)
            if not chunk:
                break
            buf.extend(chunk)
            if b"\n" in buf:
                break
    reply = bytes(buf).decode("utf-8", errors="replace").rstrip("\r\n")
    if reply:
        print(reply)
    if not reply or reply.startswith("error "):
        rc = 1
sys.exit(rc)
PY
}
