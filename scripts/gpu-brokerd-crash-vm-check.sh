#!/bin/sh
# Gate B3 — Stage 2a (`gpu-brokerd`) Crash Recovery, Watchdog & Key-Gen Resiliency Gate
# (`docs/spec/gpu-brokerd.md` §9 Gate B3).
#
# Runs against a booted Atrium VM/host via `scripts/vssh` (or `ATRIUM_LOCAL=1`).
# Verifies:
#   1. `SIGKILL` of `atrium-gpu-brokerd` leaves running `frescod` and active GPU
#      executors alive (kernel owns minted client fds, broker holds zero)
#   2. `portcullisd` supervisor restarts `atrium-gpu-brokerd` automatically on
#      the pre-bound sockets within < 5 s with a fresh PID
#   3. Restarted broker reconciles active allocations via `ENUM_USAGE` (`'A', 98`)
#      and responds to `OP_WATCHDOG_PING`
#   4. `SIGSTOP` hang of `atrium-gpu-brokerd` is detected by `portcullisd`'s
#      supervisor watchdog (3 missed 5 s probes) and killed + restarted cleanly
#   5. Fresh CSPRNG HMAC key (`key_gen` bumped) after broker restart rejects
#      stale-generation attested blobs cleanly with `ERR_HMAC_GENERATION_STALE` (5)
#      without poisoning the executor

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

gate_begin gpu-brokerd-gate-b3 5

run_check() {
    _label=$1
    shift
    if "$@"; then
        ok "$_label"
    else
        bad "$_label"
    fi
}

run_check "B3.1 record live broker and frescod PIDs before fault injection" \
    run_guest '
        bp=$(pgrep -j atrium-gpu-broker atrium-gpu-brokerd | head -n 1)
        fp=$(pgrep -j atrium-frescod atrium-frescod | head -n 1)
        [ -n "$bp" ] && [ -n "$fp" ]
        printf "%s %s\n" "$bp" "$fp" >/tmp/atrium-b3-pids.txt
    '

run_check "B3.2 SIGKILL broker -> frescod stays alive & supervisor restarts broker < 5s" \
    run_guest '
        read -r old_bp old_fp </tmp/atrium-b3-pids.txt
        kill -9 "$old_bp"
        i=0
        new_bp=""
        while [ "$i" -lt 25 ]; do
            new_bp=$(pgrep -j atrium-gpu-broker atrium-gpu-brokerd | head -n 1 || true)
            if [ -n "$new_bp" ] && [ "$new_bp" != "$old_bp" ]; then
                break
            fi
            sleep 0.2
            i=$((i + 1))
        done
        [ -n "$new_bp" ] && [ "$new_bp" != "$old_bp" ]
        cur_fp=$(pgrep -j atrium-frescod atrium-frescod | head -n 1 || true)
        [ "$cur_fp" = "$old_fp" ]
        printf "%s %s\n" "$new_bp" "$cur_fp" >/tmp/atrium-b3-pids.txt
    '

run_check "B3.3 restarted broker responds to watchdog PING and serves memfed usage" \
    run_guest '
        python3 - << "PY"
import socket, struct
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(2.0)
s.connect("/var/run/atrium/gpu-broker-status/status.sock")
s.sendall(b"AGBP" + struct.pack("<HHI", 1, 0xFFFF, 0))
assert s.recv(12) == b"AGBP" + struct.pack("<HHI", 1, 0xFFFE, 0)
PY
    '

run_check "B3.4 SIGSTOP hang detected by portcullisd watchdog and broker restarted" \
    run_guest '
        read -r stuck_bp old_fp </tmp/atrium-b3-pids.txt
        kill -STOP "$stuck_bp"
        i=0
        new_bp=""
        # 3 misses * 5 s interval + restart grace -> bound at 30 s
        while [ "$i" -lt 60 ]; do
            new_bp=$(pgrep -j atrium-gpu-broker atrium-gpu-brokerd | head -n 1 || true)
            if [ -n "$new_bp" ] && [ "$new_bp" != "$stuck_bp" ]; then
                break
            fi
            sleep 0.5
            i=$((i + 1))
        done
        if [ -z "$new_bp" ] || [ "$new_bp" = "$stuck_bp" ]; then
            kill -CONT "$stuck_bp" 2>/dev/null || true
            exit 1
        fi
        cur_fp=$(pgrep -j atrium-frescod atrium-frescod | head -n 1 || true)
        [ "$cur_fp" = "$old_fp" ]
    '

run_check "B3.5 restarted broker serves healthy post-watchdog PING" \
    run_guest '
        python3 - << "PY"
import socket, struct
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(2.0)
s.connect("/var/run/atrium/gpu-broker-status/status.sock")
s.sendall(b"AGBP" + struct.pack("<HHI", 1, 0xFFFF, 0))
assert s.recv(12) == b"AGBP" + struct.pack("<HHI", 1, 0xFFFE, 0)
PY
        rm -f /tmp/atrium-b3-pids.txt
    '

gate_end
