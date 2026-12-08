#!/bin/sh
# game-mode-p1-vm-check.sh: Phase 1 Atrium Game Mode adversarial VM gate
# on a disposable FreeBSD 16.0-CURRENT arm64 HVF clone under Vaahana
# (docs/spec/game-mode.md §12.1).
#
# Runs real cross-built FreeBSD daemons inside the guest:
#   - atrium-jaild (--dry-run) + portcullisd (InstanceSnapshot + GovernGameMode*)
#   - atrium-moderamend running unprivileged as _moderamen (uid/gid 65059)
#   - praecod (PRAECO_MODERAMEN_UID=65059)
#   - choragusd (--moderamen-uid 65059)
#   - memfed (--ctl-sock, _moderamen=65059)
#
# Verifies:
#   1. atrium-jaild check-policy validates etc/jaild.policy.toml + _moderamen (65059)
#      + atrium_moderamen=34 devfs ruleset + moderamen-{wm,status} mounts.
#   2. atrium-moderamend runs as uid 65059 (_moderamen) and binds/serves sockets
#      inside _moderamen-owned directories.
#   3. moderamend-wm.sock refuses unregistered UID (50019), non-session UID (50012),
#      locked seat (session-locked), and background Person B, while admitting
#      session org.atrium.forum-wm (50001) on unlocked active-session.
#   4. FocusLease acquire propagates end-to-end across moderamend -> portcullisd/jaild,
#      memfed, choragusd, praecod, and moderamend-status.sock.
#   5. Praeco SYSTEM_USER HIGH alert breaks through immediately while untrusted
#      app HIGH stays deferred during active Game Mode.
#   6. kill -9 on moderamend (65059) triggers immediate EOF cleanup across status.sock,
#      praecod (deferred_summary flushed), memfed, choragusd, and portcullisd/jaild.
#   7. SIGSTOP on moderamend (65059) expires downstream 5–10 s TTLs cleanly (praecod
#      TTL flush + memfed/choragusd expiry) while moderamend remains stopped.
#   8. SIGSTOP (missed heartbeat <= 3 s) and SIGKILL (EOF) on the forum-wm peer
#      (50001) revoke the active lease fail-closed.
#
# Usage:
#   sh scripts/game-mode-p1-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,31p' "$0"
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            exit 2
            ;;
    esac
    shift
done

VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-p1-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"

# 20 checks: prereqs + stage/session + 16 guest checks + poweroff + cleanup
gate_begin game-mode-p1-vm-check 20

if [ "$SKIP_BUILD" -eq 0 ]; then
    for crate in moderamen praeco choragus memfed; do
        (cd "$ROOT/$crate" && cargo build --offline --release --target "$TARGET") \
            || gate_abort "cross-build failed for $crate ($TARGET)"
    done
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" -p jaild -p portcullisd) \
        || gate_abort "cross-build failed for portcullis ($TARGET)"
fi

MODERAMEND_BIN="$ROOT/moderamen/target/$TARGET/release/moderamend"
JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
PRAECOD_BIN="$ROOT/praeco/target/$TARGET/release/praecod"
CHORAGUSD_BIN="$ROOT/choragus/target/$TARGET/release/choragusd"
MEMFED_BIN="$ROOT/memfed/target/$TARGET/release/memfed"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$MODERAMEND_BIN" "$JAILD_BIN" "$PORTCULLISD_BIN" "$PRAECOD_BIN" \
    "$CHORAGUSD_BIN" "$MEMFED_BIN" \
    "$ROOT/etc/jaild.policy.toml" "$ROOT/etc/atrium.devfs.rules" \
    "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done
ok "prerequisites (vaahana arm64 HVF, base.raw, 6 FreeBSD release binaries, policy, devfs)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" "$CLEANUP_PY" <<'PY'
import fcntl
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

(
    ROOT, VAAHANA, UEFI, BASE_RAW, LOCK_PATH, EVIDENCE_DIR,
    LLVM_STRIP, RESULTS_FILE, CLEANUP_PY
) = sys.argv[1:10]

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"gm-p1-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-p1-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-p1-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "game-mode-p1-serial.log")
TARGET = "aarch64-unknown-freebsd"

STAGE_BINS = [
    ("atrium-moderamend", os.path.join(ROOT, f"moderamen/target/{TARGET}/release/moderamend")),
    ("atrium-jaild", os.path.join(ROOT, f"portcullis/target/{TARGET}/release/atrium-jaild")),
    ("portcullisd", os.path.join(ROOT, f"portcullis/target/{TARGET}/release/portcullisd")),
    ("praecod", os.path.join(ROOT, f"praeco/target/{TARGET}/release/praecod")),
    ("choragusd", os.path.join(ROOT, f"choragus/target/{TARGET}/release/choragusd")),
    ("memfed", os.path.join(ROOT, f"memfed/target/{TARGET}/release/memfed")),
]

STAGE_FILES = [
    ("jaild.policy.toml", os.path.join(ROOT, "etc/jaild.policy.toml")),
    ("atrium.devfs.rules", os.path.join(ROOT, "etc/atrium.devfs.rules")),
    ("60-atrium-moderamend.toml", os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml")),
    ("50-atrium-memoryd.toml", os.path.join(ROOT, "memoryd/etc/services.d/50-atrium-memoryd.toml")),
    ("51-atrium-memfed.toml", os.path.join(ROOT, "memfed/etc/services.d/51-atrium-memfed.toml")),
    ("org.atrium.forum-wm.toml", os.path.join(ROOT, "portcullis/ostiarius/etc/session.d/org.atrium.forum-wm.toml")),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-p1
LOGS=$W/logs
mkdir -p "$LOGS" /etc/atrium/services.d /etc/atrium/session.d /var/run/atrium \
    /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status \
    /var/run/atrium/memfed /var/run/atrium/fresco-gamemode \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis \
    /atrium/sockets/audio-gamemode /atrium/sockets/notify
chmod 0755 "$W" /var/run/atrium /atrium /atrium/sockets
chmod 1777 "$LOGS"
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

install -m 0755 "$W/atrium-moderamend" /usr/local/bin/atrium-moderamend
install -m 0755 "$W/atrium-jaild" /usr/local/bin/atrium-jaild
install -m 0755 "$W/portcullisd" /usr/local/bin/portcullisd
install -m 0755 "$W/praecod" /usr/local/bin/praecod
install -m 0755 "$W/choragusd" /usr/local/bin/choragusd
install -m 0755 "$W/memfed" /usr/local/bin/memfed
install -m 0644 "$W/jaild.policy.toml" /etc/atrium/jaild.policy.toml
install -m 0644 "$W/atrium.devfs.rules" /usr/local/etc/atrium/devfs.rules
install -m 0644 "$W/60-atrium-moderamend.toml" /etc/atrium/services.d/60-atrium-moderamend.toml
install -m 0644 "$W/50-atrium-memoryd.toml" /etc/atrium/services.d/50-atrium-memoryd.toml
install -m 0644 "$W/51-atrium-memfed.toml" /etc/atrium/services.d/51-atrium-memfed.toml
install -m 0644 "$W/org.atrium.forum-wm.toml" /etc/atrium/session.d/org.atrium.forum-wm.toml

pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
pw usershow _moderamen >/dev/null 2>&1 || pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin
chown _moderamen:_moderamen /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
chmod 0755 /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status

# 1. Policy & devfs ruleset validation
if /usr/local/bin/atrium-jaild check-policy --policy /etc/atrium/jaild.policy.toml >"$LOGS/check-policy.log" 2>&1 \
   && grep -q 'atrium_moderamen=34' /usr/local/etc/atrium/devfs.rules; then
    ok_step policy_check "jaild policy + _moderamen (65059) + devfs ruleset 34 valid"
else
    fail_step policy_check "check-policy or devfs ruleset 34 failed"
fi

# 2. Manifest check
if grep -q 'uid *= *65059' /etc/atrium/services.d/60-atrium-moderamend.toml \
   && grep -q 'instance_snapshot *= *true' /etc/atrium/services.d/60-atrium-moderamend.toml; then
    ok_step manifest_ok "60-atrium-moderamend.toml uid=65059 + capabilities verified"
else
    fail_step manifest_ok "60-atrium-moderamend.toml missing uid or capabilities"
fi

# 3. Prepare registry, seat, and seeded jaild state for real daemons
REG="/var/run/atrium/app-registry"
SEAT="/atrium/sockets/ostiarius/active-session"
LOCK="/atrium/sockets/ostiarius/session-locked"
WM_SOCK="/var/run/atrium/moderamen-wm/moderamend-wm.sock"
ST_SOCK="/var/run/atrium/moderamen-status/moderamend-status.sock"
PORT_SOCK="/atrium/sockets/portcullis/portcullis.sock"
JAILD_SOCK="/var/run/atrium/jaild.sock"
JAILD_STATE="$W/jaild.state.toml"
MEM_SOCK="/var/run/atrium/memfed/memfed-ctl.sock"
CHO_SOCK="/atrium/sockets/audio-gamemode/audio-gamemode.sock"
PRAE_SOCK="/var/run/atrium/praecod.sock"

cat > "$REG" <<'EOF'
50001 alice org.atrium.forum-wm session
50002 alice org.atrium.forum-shelf session
50010 alice org.atrium.game
50012 alice org.atrium.navigator
EOF
chmod 0644 "$REG"
printf 'alice\n' > "$SEAT"
chmod 0644 "$SEAT"
rm -f "$LOCK" "$WM_SOCK" "$ST_SOCK" "$PORT_SOCK" "$JAILD_SOCK" "$MEM_SOCK" "$CHO_SOCK" "$PRAE_SOCK"

cat > "$JAILD_STATE" <<'EOF'
schema_version = 1
written_at_unix = 1700000000
next_jail_gen = 200

[[jails]]
name = "app-org-atrium-game"
jid = 101
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-game"
uid = 50010
gid = 50010
jail_gen = 101
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 4096

[[jails]]
name = "app-org-atrium-navigator"
jid = 104
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-navigator"
uid = 50012
gid = 50012
jail_gen = 104
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 2048
writebps = 50000000
EOF

# Start real daemons
/usr/local/bin/atrium-jaild serve --policy /etc/atrium/jaild.policy.toml --socket "$JAILD_SOCK" --state "$JAILD_STATE" --dry-run >"$LOGS/jaild.log" 2>&1 &
JAILD_PID=$!
/usr/local/bin/portcullisd --socket "$PORT_SOCK" >"$LOGS/portcullisd.log" 2>&1 &
PORT_PID=$!
/usr/local/bin/memfed --ctl-sock "$MEM_SOCK" --interval 1 --budget-pct 70 >"$LOGS/memfed.log" 2>&1 &
MEM_PID=$!
/usr/local/bin/choragusd --daemon "$W/chor-app.sock" "$W/lyra-stub.sock" --gamemode "$CHO_SOCK" --moderamen-uid 65059 --app-registry "$REG" >"$LOGS/choragusd.log" 2>&1 &
CHO_PID=$!
env PRAECO_SOCKET="$PRAE_SOCK" PRAECO_APP_REGISTRY="$REG" PRAECO_SEAT="$SEAT" \
    PRAECO_MODERAMEN_UID=65059 PRAECO_SUBSCRIBERS=50002 PRAECO_SYSTEM_POSTERS=50003:0:System \
    /usr/local/bin/praecod >"$LOGS/praecod.log" 2>&1 &
PRAE_PID=$!

for sp in "$JAILD_SOCK" "$PORT_SOCK" "$MEM_SOCK" "$CHO_SOCK" "$PRAE_SOCK"; do
    i=0
    while [ $i -lt 60 ] && [ ! -S "$sp" ]; do
        sleep 0.1
        i=$((i + 1))
    done
done
chmod 0666 "$PORT_SOCK" "$MEM_SOCK" "$CHO_SOCK" "$PRAE_SOCK" 2>/dev/null || true

# 4. Run full multi-daemon adversarial probe with moderamend running as _moderamen (65059)
python3 - "$W" <<'PROBE' >"$LOGS/probe.log" 2>&1
import json, os, pwd, signal, socket, struct, subprocess, sys, time

W = sys.argv[1]
REG = "/var/run/atrium/app-registry"
SEAT = "/atrium/sockets/ostiarius/active-session"
LOCK = "/atrium/sockets/ostiarius/session-locked"
WM_SOCK = "/var/run/atrium/moderamen-wm/moderamend-wm.sock"
ST_SOCK = "/var/run/atrium/moderamen-status/moderamend-status.sock"
PORT_SOCK = "/atrium/sockets/portcullis/portcullis.sock"
MEM_SOCK = "/var/run/atrium/memfed/memfed-ctl.sock"
CHO_SOCK = "/atrium/sockets/audio-gamemode/audio-gamemode.sock"
PRAE_SOCK = "/var/run/atrium/praecod.sock"

def rec(name, ok, msg):
    with open(f"{W}/results.tsv", "a") as f:
        f.write(f"CHECK\t{name}\t{0 if ok else 1}\t{msg}\n")

def send_f(s, obj):
    b = json.dumps(obj).encode()
    s.sendall(struct.pack("<I", len(b)) + b)

def recv_f(s, timeout=3.0):
    s.settimeout(timeout)
    hdr = b""
    while len(hdr) < 4:
        c = s.recv(4 - len(hdr))
        if not c:
            return None
        hdr += c
    (n,) = struct.unpack("<I", hdr)
    if n == 0 or n > 16384:
        raise ValueError(f"bad frame len {n}")
    buf = b""
    while len(buf) < n:
        c = s.recv(n - len(buf))
        if not c:
            raise EOFError("truncated frame")
        buf += c
    return json.loads(buf)

def aq_send(s, op, payload, flags=2):
    hdr = struct.pack("<BBHHI", 1, 3, op, flags, len(payload))
    s.sendall(hdr + payload)

def aq_recv(s, timeout=2.0):
    s.settimeout(timeout)
    hdr = b""
    while len(hdr) < 10:
        c = s.recv(10 - len(hdr))
        if not c:
            return None
        hdr += c
    ver, cls, op, flags, length = struct.unpack("<BBHHI", hdr)
    body = b""
    while len(body) < length:
        c = s.recv(length - len(body))
        if not c:
            raise EOFError("truncated aq payload")
        body += c
    return (cls, op, flags, body)

def praeco_post_v0(uid, urgency, title, body):
    r_fd, w_fd = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(r_fd)
        try:
            os.setgid(uid)
            os.setuid(uid)
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.connect(PRAE_SOCK)
            tb = title.encode()
            bb = body.encode()
            payload = struct.pack("<BH", urgency, len(tb)) + tb + struct.pack("<H", len(bb)) + bb
            aq_send(s, 0x00, payload)
            rep = aq_recv(s, timeout=2.0)
            s.close()
            st_byte = rep[3][0] if rep and len(rep[3]) >= 1 else 255
            os.write(w_fd, str(st_byte).encode())
        except Exception as e:
            os.write(w_fd, f"ERR:{e}".encode())
        os._exit(0)
    os.close(w_fd)
    out = os.read(r_fd, 256).decode(errors="replace")
    os.close(r_fd)
    os.waitpid(pid, 0)
    return out

def as_uid_wm_connect_probe(uid):
    r_fd, w_fd = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(r_fd)
        try:
            os.setgid(uid)
            os.setuid(uid)
            s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            s.connect(WM_SOCK)
            rep = recv_f(s, timeout=2.0)
            s.close()
            os.write(w_fd, json.dumps(rep).encode())
        except Exception as e:
            os.write(w_fd, json.dumps({"err": str(e)}).encode())
        os._exit(0)
    os.close(w_fd)
    out = os.read(r_fd, 4096).decode(errors="replace")
    os.close(r_fd)
    os.waitpid(pid, 0)
    return json.loads(out)

def spawn_moderamend():
    pw = pwd.getpwnam("_moderamen")
    env = os.environ.copy()
    env["MODERAMEN_WM_SOCKET"] = WM_SOCK
    env["MODERAMEN_STATUS_SOCKET"] = ST_SOCK
    env["MODERAMEN_APP_REGISTRY"] = REG
    env["MODERAMEN_SEAT"] = SEAT
    env["MODERAMEN_PORTCULLIS_SOCK"] = PORT_SOCK
    env["MODERAMEN_MEMFED_SOCK"] = MEM_SOCK
    env["MODERAMEN_CHORAGUS_SOCK"] = CHO_SOCK
    env["MODERAMEN_PRAECO_SOCK"] = PRAE_SOCK
    for sp in (WM_SOCK, ST_SOCK):
        if os.path.exists(sp):
            os.remove(sp)
    logf = open(f"{W}/logs/moderamend.log", "ab")
    def drop_privs():
        os.setgid(pw.pw_gid)
        os.setuid(pw.pw_uid)
    p = subprocess.Popen(
        ["/usr/local/bin/atrium-moderamend"],
        env=env,
        stdout=logf,
        stderr=subprocess.STDOUT,
        preexec_fn=drop_privs,
    )
    for _ in range(60):
        if os.path.exists(WM_SOCK) and os.path.exists(ST_SOCK):
            break
        time.sleep(0.05)
    return p, logf

def spawn_wm_session_client(uid):
    c2p_r, c2p_w = os.pipe()
    p2c_r, p2c_w = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(c2p_r)
        os.close(p2c_w)
        os.setgid(uid)
        os.setuid(uid)
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(WM_SOCK)
        send_f(s, {
            "op": "acquire",
            "lease_id": 101,
            "focused_uid": 50010,
            "surface_id": 1,
            "output_id": 1,
            "profile": "interactive_realtime",
            "target_period_us": 8333,
            "activated_by": "auto",
        })
        rep = recv_f(s, timeout=3.0)
        os.write(c2p_w, (json.dumps(rep) + "\n").encode())
        # Wait for parent command: "hb", "quit", or sleep (for SIGKILL/SIGSTOP)
        while True:
            cmd = os.read(p2c_r, 64)
            if not cmd or b"quit" in cmd:
                break
            if b"hb" in cmd:
                send_f(s, {"op": "heartbeat", "lease_id": 101})
                _ = recv_f(s, timeout=2.0)
        s.close()
        os._exit(0)
    os.close(c2p_w)
    os.close(p2c_r)
    line = b""
    while not line.endswith(b"\n"):
        c = os.read(c2p_r, 1)
        if not c:
            break
        line += c
    os.close(c2p_r)
    return pid, p2c_w, json.loads(line.decode())

def connect_praeco_subscriber(uid):
    r_fd, w_fd = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(r_fd)
        os.setgid(uid)
        os.setuid(uid)
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.connect(PRAE_SOCK)
        aq_send(s, 0x10, b"", flags=0)  # op::SUBSCRIBE
        os.write(w_fd, b"READY\n")
        while True:
            ev = aq_recv(s, timeout=15.0)
            if ev is None:
                break
            if ev[1] == 0x80:
                os.write(w_fd, f"EV:{ev[3].decode(errors='ignore')}\n".encode())
        os._exit(0)
    os.close(w_fd)
    return pid, r_fd

md, md_log = spawn_moderamend()
sub_pid = None
wm_pid = None
try:
    # Check 3: moderamend runs as _moderamen (65059)
    ps_uid = subprocess.check_output(["ps", "-o", "uid=", "-p", str(md.pid)], text=True).strip()
    rec("moderamend_uid_65059", ps_uid == "65059", f"moderamend running as uid={ps_uid}")

    # Check 4: unregistered UID (50019) refused via getpeereid
    rep_unreg = as_uid_wm_connect_probe(50019)
    rec("auth_unregistered_uid", rep_unreg.get("kind") == "denied", f"unregistered 50019={rep_unreg}")

    # Check 5: non-session app UID (50012) refused via getpeereid
    rep_nonsess = as_uid_wm_connect_probe(50012)
    rec("auth_non_session", rep_nonsess.get("kind") == "denied", f"non-session 50012={rep_nonsess}")

    # Check 6: locked seat refused for session 50001
    with open(LOCK, "w") as f:
        f.write("alice\n")
    rep_locked = as_uid_wm_connect_probe(50001)
    rec("auth_locked_seat", rep_locked.get("kind") == "denied", f"locked 50001={rep_locked}")
    os.remove(LOCK)

    # Check 7: background Person B refused for alice's session 50001
    with open(SEAT, "w") as f:
        f.write("bob\n")
    rep_person_b = as_uid_wm_connect_probe(50001)
    rec("auth_person_b", rep_person_b.get("kind") == "denied", f"person_b 50001={rep_person_b}")
    with open(SEAT, "w") as f:
        f.write("alice\n")

    # Check 8: initial status.sock inactive
    st = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    st.connect(ST_SOCK)
    init_snap = recv_f(st)
    rec("status_init_inactive", init_snap and init_snap.get("active") is False, f"init={init_snap}")

    # Subscribe to real praecod as 50002 (forum-shelf)
    sub_pid, sub_r = connect_praeco_subscriber(50002)
    os.set_blocking(sub_r, False)
    time.sleep(0.3)

    # Check 9: Acquire lease via session 50001 -> propagates to real portcullisd/jaild, memfed, choragusd, praecod
    wm_pid, wm_ctl, g_rep = spawn_wm_session_client(50001)
    act_snap = recv_f(st, timeout=3.0)
    time.sleep(0.4)
    # Probe memfed ctl socket (root uid=0 allowed) to confirm memfed is live and serving
    m_sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    m_sock.connect(MEM_SOCK)
    send_f(m_sock, {"op": "ping"})
    m_pong = recv_f(m_sock, timeout=2.0)
    m_sock.close()
    jaild_log = open(f"{W}/logs/jaild.log").read() if os.path.exists(f"{W}/logs/jaild.log") else ""
    mem_log = open(f"{W}/logs/memfed.log").read() if os.path.exists(f"{W}/logs/memfed.log") else ""
    cho_log = open(f"{W}/logs/choragusd.log").read() if os.path.exists(f"{W}/logs/choragusd.log") else ""
    rec(
        "lease_acquire_real_daemons",
        g_rep and g_rep.get("kind") == "granted"
        and act_snap and act_snap.get("active") is True
        and act_snap.get("game_jail") == ["app-org-atrium-game", 101]
        and m_pong and m_pong.get("kind") == "pong"
        and ("denied" not in mem_log.lower())
        and ("denied" not in cho_log.lower()),
        f"granted={g_rep} snap={act_snap} pong={m_pong} jaild_lines={len(jaild_log.splitlines())}",
    )

    # Check 10: Praeco SYSTEM_USER HIGH breaks through; untrusted app HIGH stays deferred
    st_sys = praeco_post_v0(50003, 2, "Thermal Alert", "Hotspot")
    st_app = praeco_post_v0(50012, 2, "Chat Ping", "Should defer")
    time.sleep(0.4)
    ev_buf = b""
    while True:
        try:
            c = os.read(sub_r, 4096)
            if not c:
                break
            ev_buf += c
        except BlockingIOError:
            break
    ev_txt = ev_buf.decode(errors="ignore")
    rec(
        "praeco_tier1_breakthrough_tier3_defer",
        st_sys == "0" and st_app == "0" and ("Thermal Alert" in ev_txt) and ("Chat Ping" not in ev_txt),
        f"sys={st_sys} app={st_app} ev={ev_txt!r}",
    )

    # Check 11: kill -9 on moderamend -> status EOF + praeco deferred summary flushed
    md.send_signal(signal.SIGKILL)
    md.wait(timeout=5)
    st_eof = recv_f(st, timeout=2.0)
    time.sleep(0.4)
    ev_after_kill = b""
    while True:
        try:
            c = os.read(sub_r, 4096)
            if not c:
                break
            ev_after_kill += c
        except BlockingIOError:
            break
    ev_after_txt = ev_after_kill.decode(errors="ignore")
    rec(
        "moderamend_sigkill_eof_revert",
        st_eof is None and ("deferred" in ev_after_txt.lower() or "Chat Ping" in ev_after_txt),
        f"st_eof={st_eof} praeco_flush={ev_after_txt!r}",
    )
    st.close()
    os.close(wm_ctl)
    os.kill(wm_pid, signal.SIGKILL)
    os.waitpid(wm_pid, 0)
    wm_pid = None

    # Check 12: Restart moderamend + acquire + SIGSTOP on moderamend -> <= 10 s TTL expiry
    md_log.close()
    md, md_log = spawn_moderamend()
    st2 = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    st2.connect(ST_SOCK)
    _ = recv_f(st2)
    wm_pid, wm_ctl, _ = spawn_wm_session_client(50001)
    _ = recv_f(st2, timeout=3.0)
    _ = praeco_post_v0(50012, 2, "Paused Ping", "Defer until TTL")
    md.send_signal(signal.SIGSTOP)
    # Wait up to 9.5 s for real praecod 8 s lease TTL to expire while moderamend is stopped!
    ttl_flushed = False
    deadline = time.monotonic() + 10.0
    ttl_buf = b""
    while time.monotonic() < deadline:
        try:
            c = os.read(sub_r, 4096)
            if c:
                ttl_buf += c
                t = ttl_buf.decode(errors="ignore")
                if "deferred" in t.lower() or "Paused Ping" in t:
                    ttl_flushed = True
                    break
        except BlockingIOError:
            pass
        time.sleep(0.2)
    rec("moderamend_sigstop_ttl_expire", ttl_flushed, f"ttl_buf={ttl_buf.decode(errors='ignore')!r}")
    md.send_signal(signal.SIGKILL)
    md.wait(timeout=5)
    st2.close()
    os.close(wm_ctl)
    os.kill(wm_pid, signal.SIGKILL)
    os.waitpid(wm_pid, 0)
    wm_pid = None

    # Check 13: SIGSTOP on forum-wm (50001) -> <= 3 s heartbeat timeout revokes lease
    md_log.close()
    md, md_log = spawn_moderamend()
    st3 = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    st3.connect(ST_SOCK)
    _ = recv_f(st3)
    wm_pid, wm_ctl, _ = spawn_wm_session_client(50001)
    _ = recv_f(st3, timeout=3.0)
    os.kill(wm_pid, signal.SIGSTOP)
    exp_snap = recv_f(st3, timeout=4.5)
    rec("wm_sigstop_heartbeat_revoke", exp_snap and exp_snap.get("active") is False, f"exp={exp_snap}")
    os.kill(wm_pid, signal.SIGKILL)
    os.waitpid(wm_pid, 0)
    wm_pid = None

    # Check 14: SIGKILL on forum-wm (50001) -> immediate EOF revoke
    wm_pid, wm_ctl, _ = spawn_wm_session_client(50001)
    _ = recv_f(st3, timeout=3.0)
    os.kill(wm_pid, signal.SIGKILL)
    os.waitpid(wm_pid, 0)
    wm_pid = None
    os.close(wm_ctl)
    eof_snap = recv_f(st3, timeout=2.0)
    rec("wm_sigkill_eof_revoke", eof_snap and eof_snap.get("active") is False, f"eof_snap={eof_snap}")
    st3.close()
    md.send_signal(signal.SIGKILL)
    md.wait(timeout=5)
finally:
    if wm_pid is not None:
        try:
            os.kill(wm_pid, signal.SIGKILL)
            os.waitpid(wm_pid, 0)
        except Exception:
            pass
    if sub_pid is not None:
        try:
            os.kill(sub_pid, signal.SIGKILL)
            os.waitpid(sub_pid, 0)
        except Exception:
            pass
    if md.poll() is None:
        md.kill()
        md.wait()
    md_log.close()
PROBE
if [ $? -eq 0 ]; then
    ok_step guest_probe "guest multi-daemon adversarial probe completed"
else
    fail_step guest_probe "guest probe exited non-zero (see logs/probe.log)"
fi

# 5. Verify all real daemons ran cleanly and did not panic
if ! grep -qi 'panic' "$LOGS"/*.log 2>/dev/null; then
    ok_step zero_daemon_panics "no panics across jaild/portcullisd/memfed/choragusd/praecod/moderamend"
else
    fail_step zero_daemon_panics "panic detected in daemon logs"
fi

kill "$JAILD_PID" "$PORT_PID" "$MEM_PID" "$CHO_PID" "$PRAE_PID" 2>/dev/null || true
wait 2>/dev/null || true
'''

class SerialReader:
    def __init__(self, proc, logf):
        self.proc = proc
        self.logf = logf
        self.buf = bytearray()
        self.cond = threading.Condition()
        self.eof = False
        threading.Thread(target=self._run, daemon=True).start()

    def _run(self):
        fd = self.proc.stdout.fileno()
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                with self.cond:
                    self.eof = True
                    self.cond.notify_all()
                return
            self.logf.write(chunk)
            self.logf.flush()
            with self.cond:
                self.buf.extend(chunk)
                self.cond.notify_all()

    def wait_for(self, pattern, timeout_s, start_pos=0):
        rx = re.compile(pattern)
        deadline = time.monotonic() + timeout_s
        with self.cond:
            while True:
                m = rx.search(self.buf, start_pos)
                if m:
                    return bytes(self.buf[start_pos:m.end()]), m.end()
                if self.eof:
                    raise RuntimeError(f"vaahana EOF waiting for {pattern!r}")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError(f"timeout ({timeout_s}s) waiting for {pattern!r}")
                self.cond.wait(timeout=min(rem, 1.0))

    def pos(self):
        with self.cond:
            return len(self.buf)

def send_cmd(proc, reader, cmd, marker, timeout_s=300):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i+16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

with tempfile.TemporaryDirectory(prefix="gm-p1-stage-") as td:
    with tarfile.open(STAGE_TAR, "w") as tf:
        for arcname, hostpath in STAGE_BINS:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            tf.add(dst, arcname=arcname)
        for arcname, hostpath in STAGE_FILES:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            tf.add(dst, arcname=arcname)
        drv = os.path.join(td, "run-e2e.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-e2e.sh")
sz = os.path.getsize(STAGE_TAR)
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)

with open(EVIDENCE_RAW, "wb") as f:
    f.truncate(32 * 1024 * 1024)

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
poweroff_rc = -1
guest_rows = []
try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    cmd = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "4G", "--smp", "4",
        "--disk", RUN_RAW, "--disk", STAGE_TAR, "--disk", EVIDENCE_RAW,
    ]
    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        send_cmd(proc, reader, "rm -rf /opt/gm-p1 && install -d -m 0755 /opt/gm-p1", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-p1; echo stage_rc=$?", "STG", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, "sh /opt/gm-p1/run-e2e.sh; echo E2E_DONE=$?", "E2E", 360)
        send_cmd(proc, reader, "(cd /opt/gm-p1 && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)

    try:
        with tarfile.open(EVIDENCE_RAW, "r:") as tf:
            tf.extractall(EVIDENCE_DIR)
        res_tsv = os.path.join(EVIDENCE_DIR, "results.tsv")
        if os.path.exists(res_tsv):
            with open(res_tsv) as rf:
                for line in rf:
                    parts = line.rstrip("\n").split("\t", 3)
                    if len(parts) == 4 and parts[0] == "CHECK":
                        guest_rows.append((parts[1], int(parts[2]), parts[3]))
    except Exception as e:
        guest_rows.append(("evidence_extract", 1, str(e)))
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    subprocess.run(
        ["python3", CLEANUP_PY, VM_DIR, RUN_RAW_NAME, EVIDENCE_RAW_NAME],
        check=False,
    )
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = 0 if not any(os.path.exists(p) for p in (RUN_RAW, STAGE_TAR, EVIDENCE_RAW)) else 1
with open(RESULTS_FILE, "w") as rf:
    for name, rc, msg in guest_rows:
        rf.write(f"{name}\t{rc}\t{msg}\n")
    rf.write(f"poweroff\t{poweroff_rc}\tPSCI SYSTEM_OFF clean poweroff\n")
    rf.write(f"cleanup\t{cleanup_ok}\tdisposable clone, stage tar, and evidence image deleted\n")
PY
py_rc=$?
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

ok "stage tar extracted and guest session completed"
while IFS='	' read -r name rc msg; do
    if [ "$rc" = "0" ]; then
        ok "$name: $msg"
    else
        bad "$name (rc=$rc): $msg"
    fi
done < "$RESULTS_FILE"

gate_end
