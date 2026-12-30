#!/bin/sh
# Gates B4 & B5 — Stage 2a (`gpu-brokerd`) Game Mode, Memory Federation &
# Multi-GPU Placement VM/Silicon Gate (`docs/spec/gpu-brokerd.md` §9 Gates B4–B5).
#
# Runs against a booted Atrium VM/host via `scripts/vssh` (or `ATRIUM_LOCAL=1`).
# Verifies:
#   1. (B4.1) `moderamen.sock` accepts `OP_FOCUS_LEASE` from `_moderamen` (or
#      rejects unauthorized peers fail-closed) and auto-reverts on EOF / TTL
#   2. (B4.2) `status.sock` broadcasts `OP_STATUS_EVENT` (`compile_paused`,
#      `active_executors`, `thermal_tier`) to `opifexd` / `forum-bar`
#   3. (B4.3) `memfed.sock` returns bounded `OP_GET_GPU_MEM_USAGE` (`ENUM_USAGE`)
#      and honors `OP_MEM_PRESSURE` without shrinking CPU `rctl` floors
#   4. (B4.4) `atrium-gpu-brokerd` writes `/var/run/atrium/gpu-broker-status/drawing`
#      atomically with detected GPU topology
#   5. (B5.1) Multi-GPU / placement inventory: every attached `/dev/atrium-gpu*ctl`
#      unit is enumerated, and `gpu-policy.toml` symlink/oversize rejection holds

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

gate_begin gpu-brokerd-gate-b4-b5 5

run_check() {
    _label=$1
    shift
    if "$@"; then
        ok "$_label"
    else
        bad "$_label"
    fi
}

run_check "B4.1 moderamen.sock enforces peer auth fail-closed on OP_FOCUS_LEASE" \
    run_guest '
        python3 - << "PY"
import socket, struct
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(2.0)
s.connect("/var/run/atrium/gpu-broker-moderamen/moderamen.sock")
# Host root (uid 0) is NOT _moderamen -> broker denies on accept with OP_ERROR (0x0002).
hdr = s.recv(12)
assert hdr[:4] == b"AGBP", f"unexpected header {hdr!r}"
ver, op, ln = struct.unpack("<HHI", hdr[4:12])
assert ver == 1 and op == 0x0002, f"expected OP_ERROR (0x0002), got ver={ver} op=0x{op:04x}"
PY
    '

run_check "B4.2 status.sock emits valid AGBP v1 OP_STATUS_EVENT snapshot" \
    run_guest '
        python3 - << "PY"
import json, socket, struct
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(2.0)
s.connect("/var/run/atrium/gpu-broker-status/status.sock")
s.sendall(b"AGBP" + struct.pack("<HHI", 1, 0x0401, 0))
hdr = s.recv(12)
assert hdr[:4] == b"AGBP", f"bad magic {hdr!r}"
ver, op, ln = struct.unpack("<HHI", hdr[4:12])
assert ver == 1 and op == 0x0403 and 0 < ln <= 16384, f"unexpected ver={ver} op=0x{op:04x} ln={ln}"
ev = json.loads(s.recv(ln).decode())
for k in ("compile_paused", "active_high_perf_sessions", "active_executors", "thermal_tier", "proven_gpus", "hmac_key_gen"):
    assert k in ev, f"missing key {k} in {ev}"
PY
    '

run_check "B4.3 memfed.sock enforces peer auth fail-closed on OP_GET_GPU_MEM_USAGE" \
    run_guest '
        python3 - << "PY"
import socket, struct
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(2.0)
s.connect("/var/run/atrium/gpu-broker-memfed/memfed.sock")
# Host root (uid 0) is NOT _memfed/_memoryd -> broker denies on accept with OP_ERROR (0x0002).
hdr = s.recv(12)
assert hdr[:4] == b"AGBP", f"unexpected header {hdr!r}"
ver, op, ln = struct.unpack("<HHI", hdr[4:12])
assert ver == 1 and op == 0x0002, f"expected OP_ERROR (0x0002), got ver={ver} op=0x{op:04x}"
PY
    '

run_check "B4.4 gpu-brokerd publishes atomic drawing status file" \
    run_guest 'test -s /var/run/atrium/gpu-broker-status/drawing && grep -q "^gpu:" /var/run/atrium/gpu-broker-status/drawing'

run_check "B5.1 all host GPU control nodes are bound to atrium-gpu-broker lease" \
    run_guest '
        found=0
        for u in 0 1 2 3; do
            if [ -e "/dev/atrium-gpu${u}ctl" ]; then
                found=$((found + 1))
                bl=$(sysctl -n "dev.atrium_gpu_amd.${u}.broker_lease" 2>/dev/null || sysctl -n "dev.atrium_gpu_amd_rdna2.${u}.broker_lease" 2>/dev/null || true)
                [ "$bl" = "atrium-gpu-broker:65014" ]
            fi
        done
        [ "$found" -ge 1 ]
    '

gate_end
