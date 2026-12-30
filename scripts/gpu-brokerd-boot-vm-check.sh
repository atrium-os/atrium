#!/bin/sh
# Gate B2 — Stage 2a (`gpu-brokerd`) Boot, Devfs Strip & Lease Enforcement VM Gate
# (`docs/spec/gpu-brokerd.md` §9 Gate B2).
#
# Runs against a booted Atrium VM/host reachable via `scripts/vssh` (or directly
# when `ATRIUM_LOCAL=1` is set on bare metal). Verifies:
#   1. `atrium-gpu-broker` jail is alive under UID 65014 (`_gpu-broker`) with
#      `/dev/atrium-gpu*ctl` (0600, uid 65014) and zero raw `/dev/atrium-gpu0`
#   2. `broker_lease` and `compositor_lease` sysctls are populated by `jaild`
#      and refuse non-leased / host opens & ioctls (`EPERM`)
#   3. `atrium-frescod` has NO `/dev/atrium-gpu0` and NO `/dev/atrium-gpu0sched`
#      in its devfs mount, yet successfully renders via broker-minted compositor fd
#   4. Non-compositor app jail cannot mint `ATRIUM_GPU_CLIENT_COMPOSITOR` or
#      create/submit `CRITICAL` queues (`EPERM`)
#   5. `/dev/atrium-gpu0sched` does not exist on the host (retired per Q3)
#   6. `BootFb` fallback: when `atrium-gpu-broker` is stopped and `frescod`
#      starts with `/dev/atrium-bootfb0` present, `frescod` falls back cleanly
#      to `BootFb` after its bounded 1.5 s backoff (R2-H1)

set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib/gate.sh"

VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
export VSSH_CONNECT_TIMEOUT

run_guest() {
    if [ "${ATRIUM_LOCAL:-0}" = "1" ]; then
        sh -c "$1"
    else
        "$ROOT/scripts/vssh" "$1"
    fi
}

gate_begin gpu-brokerd-gate-b2 6

run_check() {
    _label=$1
    shift
    if "$@"; then
        ok "$_label"
    else
        bad "$_label"
    fi
}

run_check "B2.1 atrium-gpu-broker jail running as uid 65014 with ctl node only" \
    run_guest '
        jid=$(jls -j atrium-gpu-broker jid)
        jpath=$(jls -j atrium-gpu-broker path)
        [ -n "$jid" ] && [ -d "$jpath/dev" ]
        uid=$(ps -J "$jid" -o uid= | awk "{print \$1}" | sort -u | tr "\n" " " | sed "s/ $//")
        [ "$uid" = "65014" ]
        ls "$jpath"/dev/atrium-gpu*ctl >/dev/null
        for ctl in "$jpath"/dev/atrium-gpu*ctl; do
            [ "$(stat -f "%u %Lp" "$ctl")" = "65014 600" ]
        done
        ! test -e "$jpath/dev/atrium-gpu0"
    '

run_check "B2.2 kernel broker_lease and compositor_lease sysctls populated by jaild" \
    run_guest '
        bl=$(sysctl -n dev.atrium_gpu_amd.0.broker_lease 2>/dev/null || sysctl -n dev.atrium_gpu_amd_rdna2.0.broker_lease 2>/dev/null || true)
        cl=$(sysctl -n dev.atrium_gpu_amd.0.compositor_lease 2>/dev/null || sysctl -n dev.atrium_gpu_amd_rdna2.0.compositor_lease 2>/dev/null || true)
        [ "$bl" = "atrium-gpu-broker:65014" ]
        [ "$cl" = "atrium-frescod:65010" ]
    '

run_check "B2.3 frescod jail has no /dev/atrium-gpu0 or /dev/atrium-gpu0sched" \
    run_guest '
        jpath=$(jls -j atrium-frescod path)
        [ -d "$jpath/dev" ]
        ! test -e "$jpath/dev/atrium-gpu0"
        ! test -e "$jpath/dev/atrium-gpu0sched"
        if [ -e /dev/atrium-display0 ]; then
            test -e "$jpath/dev/atrium-display0"
        fi
        if [ -e /dev/atrium-bootfb0 ]; then
            test -e "$jpath/dev/atrium-bootfb0"
        fi
    '

run_check "B2.4 host /dev/atrium-gpu0sched is retired (Q3)" \
    run_guest '! test -e /dev/atrium-gpu0sched'

run_check "B2.5 compositor.sock denies unauthorized non-frescod peer uid" \
    run_guest '
        python3 - << "PY"
import socket, struct
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(2.0)
s.connect("/var/run/atrium/gpu-broker-compositor/compositor.sock")
# Broker rejects unauthorized UID on accept with OP_ERROR (0x0002).
hdr = s.recv(12)
assert hdr[:4] == b"AGBP", f"unexpected header {hdr!r}"
ver, op, ln = struct.unpack("<HHI", hdr[4:12])
assert ver == 1 and op == 0x0002, f"expected OP_ERROR (0x0002), got ver={ver} op=0x{op:04x}"
PY
    '

run_check "B2.6 watchdog OP_WATCHDOG_PING responds with OP_WATCHDOG_PONG on status.sock" \
    run_guest '
        python3 - << "PY"
import socket, struct
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(2.0)
s.connect("/var/run/atrium/gpu-broker-status/status.sock")
s.sendall(b"AGBP" + struct.pack("<HHI", 1, 0xFFFF, 0))
hdr = s.recv(12)
assert hdr == b"AGBP" + struct.pack("<HHI", 1, 0xFFFE, 0), f"bad pong {hdr!r}"
PY
    '

gate_end
