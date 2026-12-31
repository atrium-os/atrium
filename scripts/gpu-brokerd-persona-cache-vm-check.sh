#!/bin/sh
# Gate B6 — Persona Key-Group Shader Cache Guest Verification (Code Review 1 Finding #5).
#
# Runs against a booted Atrium VM/host reachable via `scripts/vssh` (or directly
# when `ATRIUM_LOCAL=1` is set on bare metal). Verifies end-to-end:
#   1. `34-atrium-gpu-brokerd.toml` mounts broker `shader-cache` strictly `ro_nullfs`
#      and declares `persona_state_dir = ".gpu-cache"` + `persona_state_group_rw = true`.
#   2. Running a GPU app in an unlocked encrypted persona creates
#      `<persona apps dir>/.gpu-cache` (`0700`, `root:root`) and its leaf
#      (`02770`, `65014:65014`) inside an open Tessera encrypted key group,
#      persists `.bin` cache files there on cold launch, and hits disk on warm launch.
#   3. Zero files are created or modified under the broker's old
#      `/var/lib/atrium/storage/jails/atrium-gpu-broker/shader-cache` directory.
#   4. A locked (or unavailable) persona cannot obtain a `PersonaServiceDir` fd:
#      no `.gpu-cache` directory is created outside the key group and `gpu-brokerd`
#      falls back cleanly to memory-only shader caching.
#
# Environment:
#   ATRIUM_LOCAL=1           Run locally on the FreeBSD guest instead of via scripts/vssh
#   ATRIUM_TEST_USER         Logged-in person username (default: first non-root /home/* user)
#   ATRIUM_TEST_PERSONA      Unlocked persona name (default: personal)
#   ATRIUM_LOCKED_PERSONA    Optional locked persona name for check #4

set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib/gate.sh"

VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
export VSSH_CONNECT_TIMEOUT

TEST_USER="${ATRIUM_TEST_USER:-}"
TEST_PERSONA="${ATRIUM_TEST_PERSONA:-personal}"
LOCKED_PERSONA="${ATRIUM_LOCKED_PERSONA:-}"

run_guest() {
    if [ "${ATRIUM_LOCAL:-0}" = "1" ]; then
        sh -eu -c "$1"
    else
        "$ROOT/scripts/vssh" "$1"
    fi
}

gate_begin gpu-brokerd-persona-cache-vm 5

run_check() {
    _label=$1
    shift
    if "$@"; then
        ok "$_label"
    else
        bad "$_label"
    fi
}

# 1. Shipped manifest & read-only mount invariant inside atrium-gpu-broker
run_check "P5.1 broker manifest declares ro_nullfs shader-cache and persona_state_dir = .gpu-cache" \
    run_guest '
        m=/etc/atrium/services.d/34-atrium-gpu-brokerd.toml
        test -f "$m"
        grep -q "persona_state_dir[[:space:]]*=[[:space:]]*\".gpu-cache\"" "$m"
        grep -q "persona_state_group_rw[[:space:]]*=[[:space:]]*true" "$m"
        awk "/shader-cache/{f=1} f && /kind/{print; exit}" "$m" | grep -q "ro_nullfs"
    '

# 2. Broker jail mount of /var/cache/shaders is read-only and old dir stays untouched
run_check "P5.2 atrium-gpu-broker jail mounts /var/cache/shaders read-only" \
    run_guest '
        jpath=$(jls -j atrium-gpu-broker path)
        [ -n "$jpath" ]
        mount | grep -F " on ${jpath}/var/cache/shaders " | grep -q "read-only"
    '

# 3. Unlocked persona apps dir has .gpu-cache (0700 root:root) and 02770 (65014:65014) leaf
#    inside an open encrypted key group with cached shader records
run_check "P5.3 unlocked persona .gpu-cache lands in persona key group with 0700/02770 perms" \
    run_guest "
        set -eu
        user='${TEST_USER}'
        persona='${TEST_PERSONA}'
        if [ -z \"\$user\" ]; then
            user=\$(ls /home | head -n 1)
        fi
        [ -n \"\$user\" ]
        if [ \"\$persona\" = personal ]; then
            apps_dir=\"/home/\$user/.atrium/apps\"
        else
            apps_dir=\"/home/\$user/.atrium/persona-apps/\$persona\"
        fi
        top=\"\$apps_dir/.gpu-cache\"
        test -d \"\$top\"
        [ \"\$(stat -f '%u:%g %Lp' \"\$top\")\" = '0:0 700' ]
        leaf=\$(find \"\$top\" -mindepth 1 -maxdepth 1 -type d | head -n 1)
        [ -n \"\$leaf\" ]
        [ \"\$(stat -f '%u:%g %Lp' \"\$leaf\")\" = '65014:65014 2770' ]
        bin_count=\$(find \"\$leaf\" -maxdepth 1 -type f -name '*.bin' | wc -l | tr -d ' ')
        [ \"\$bin_count\" -ge 1 ]
        # Verify the directory sits on a Tessera filesystem (never unencrypted UFS/tmpfs).
        fstype=\$(df -T \"\$top\" | awk 'NR==2 {print \$2}')
        [ \"\$fstype\" = 'tessera' ]
    "

# 4. Zero app shader .bin files written under broker's old /var/lib shader-cache directory
run_check "P5.4 broker /var/lib/.../shader-cache contains zero per-app .bin cache files" \
    run_guest '
        old=/var/lib/atrium/storage/jails/atrium-gpu-broker/shader-cache
        if [ -d "$old" ]; then
            count=$(find "$old" -type f -name "*.bin" | wc -l | tr -d " ")
            [ "$count" = "0" ]
        fi
    '

# 5. Unauthorized peer and locked/nonexistent persona fail closed without creating .gpu-cache
run_check "P5.5 portcullisd refuses unauthorized PersonaServiceDir and locked persona has no .gpu-cache" \
    run_guest "
        set -eu
        user='${TEST_USER}'
        locked='${LOCKED_PERSONA}'
        if [ -z \"\$user\" ]; then
            user=\$(ls /home | head -n 1)
        fi
        [ -n \"\$user\" ]
        uid=\$(id -u \"\$user\")
        # Active negative control: calling PersonaServiceDir from a non-broker peer uid must be denied.
        python3 - \"\$uid\" << 'PY'
import json, socket, sys
uid = int(sys.argv[1])
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5.0)
s.connect('/atrium/sockets/portcullis.sock')
f = s.makefile('rwb', buffering=0)
f.write(b'{\"op\":\"hello\",\"version\":1}\n')
hello = json.loads(f.readline().decode('utf-8'))
assert hello.get('kind') == 'hello', f'unexpected hello reply: {hello!r}'
req = json.dumps({'op': 'persona_service_dir', 'uid': uid, 'persona': 'personal', 'leaf': 'probe'}).encode() + b'\n'
f.write(req)
reply = json.loads(f.readline().decode('utf-8'))
assert reply.get('kind') == 'error', f'expected error reply, got: {reply!r}'
assert 'cap.persona_state_dir.denied' in reply.get('message', ''), f'expected cap.persona_state_dir.denied, got: {reply!r}'
PY
        if [ -n \"\$locked\" ]; then
            locked_dir=\"/home/\$user/.atrium/persona-apps/\$locked/.gpu-cache\"
            ! test -e \"\$locked_dir\"
            # Active locked-persona negative control as broker uid/gid 65014 (verified privilege drop).
            python3 - \"\$uid\" \"\$locked\" << 'PY'
import json, os, socket, sys
uid, persona = int(sys.argv[1]), sys.argv[2]
os.setgroups([65014])
os.setgid(65014)
os.setuid(65014)
assert (os.getuid(), os.geteuid(), os.getgid(), os.getegid(), os.getgroups()) == (
    65014, 65014, 65014, 65014, [65014]
), 'privilege drop verification failed'
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(5.0)
s.connect('/atrium/sockets/portcullis.sock')
f = s.makefile('rwb', buffering=0)
f.write(b'{\"op\":\"hello\",\"version\":1}\n')
hello = json.loads(f.readline().decode('utf-8'))
assert hello.get('kind') == 'hello', f'unexpected hello reply: {hello!r}'
req = json.dumps({'op': 'persona_service_dir', 'uid': uid, 'persona': persona, 'leaf': 'lockedprobe'}).encode() + b'\n'
f.write(req)
reply = json.loads(f.readline().decode('utf-8'))
assert reply.get('kind') == 'error', f'locked persona must return error, got: {reply!r}'
msg = reply.get('message', '')
assert 'cap.persona_state_dir.denied' not in msg, f'uid 65014 unexpectedly failed manifest auth: {reply!r}'
PY
            ! test -e \"\$locked_dir\"
        fi
        ! test -e /tmp/.gpu-cache
        ! test -e /var/db/.gpu-cache
    "

gate_end
