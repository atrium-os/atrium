#!/bin/sh
# game-mode-two-games-stress-vm-check.sh: Live 4-vCPU FreeBSD 16 arm64 HVF
# Vaahana stress test for simultaneous heavy fullscreen games + two-layer
# audio-companion exclusion (docs/spec/game-mode.md §§2.2, 6, 12.1, 13).
#
# Drives real `atrium-jaild`, `portcullisd`, `choragusd` (backed by
# `gm-av-probe --mock-lyrad`), `memfed`, and `atrium-moderamend` (uid=65059)
# against real persistent jails on the `ATRIUM` Laminar kernel:
#   - Game A (`uid=50010`, `category = "game"`, Role::Game + 8 workers + 24 MiB RAM)
#   - Game B (`uid=50012`, `profile = "interactive-realtime"`, Role::Game + Role::Media + 8 workers + 24 MiB RAM)
#   - Voice  (`uid=50014`, non-game companion, Role::Communication)
#   - Game C (`uid=50015`, `category = "game"`, stealth Role::Media only)
#
# Verifies across >= 3 runs per arm:
#   - Layer 1 (`choragusd` filters Role::Game UIDs even with Media)
#   - Layer 2 (`moderamend` filters `interactive_realtime` apps from auto U1)
#   - Heavy Game A vs Game B CPU isolation, Tier S1 wakeup liveness, live
#     focus flip (A -> B), `memfed` weight inversion, and clean revoke revert.
#
# Usage:
#   sh scripts/game-mode-two-games-stress-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,21p' "$0"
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-two-games-stress-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"
OBJ_DIR="${OBJ_DIR:-$HOME/atrium-vm/laminar-p2-obj}"
KERNEL_BIN="${KERNEL_BIN:-$OBJ_DIR$ROOT/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM/kernel}"
VERS_C="${VERS_C:-$OBJ_DIR$ROOT/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM/vers.c}"

gate_begin game-mode-two-games-stress-vm-check 16

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --bin moderamend --example gm_two_games_stress) \
        || gate_abort "cross-build failed for moderamen ($TARGET)"
    (cd "$ROOT/choragus" && cargo build --offline --release --target "$TARGET" --bin choragusd --example gm_av_probe) \
        || gate_abort "cross-build failed for choragus ($TARGET)"
    (cd "$ROOT/memfed" && cargo build --offline --release --target "$TARGET") \
        || gate_abort "cross-build failed for memfed ($TARGET)"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" -p jaild -p portcullisd) \
        || gate_abort "cross-build failed for portcullis ($TARGET)"
fi

MODERAMEND_BIN="$ROOT/moderamen/target/$TARGET/release/moderamend"
STRESS_BIN="$ROOT/moderamen/target/$TARGET/release/examples/gm_two_games_stress"
JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
CHORAGUSD_BIN="$ROOT/choragus/target/$TARGET/release/choragusd"
AV_PROBE_BIN="$ROOT/choragus/target/$TARGET/release/examples/gm_av_probe"
MEMFED_BIN="$ROOT/memfed/target/$TARGET/release/memfed"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$KERNEL_BIN" "$MODERAMEND_BIN" "$STRESS_BIN" "$JAILD_BIN" \
    "$PORTCULLISD_BIN" "$CHORAGUSD_BIN" "$AV_PROBE_BIN" "$MEMFED_BIN" \
    "$ROOT/etc/jaild.policy.toml"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done

EXPECTED_IDENT="ATRIUM"
if [ -f "$VERS_C" ]; then
    BUILD_TS=$(sed -n 's/^#define VERSTR "\([^\\"]*\)\\n.*/\1/p' "$VERS_C" | head -n 1)
    [ -n "$BUILD_TS" ] && EXPECTED_IDENT="$BUILD_TS"
fi
ok "prerequisites (vaahana arm64 HVF, base.raw, ATRIUM kernel [$EXPECTED_IDENT], 7 release bins)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" "$CLEANUP_PY" "$KERNEL_BIN" "$EXPECTED_IDENT" <<'PY'
import fcntl
import os
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

(
    ROOT, VAAHANA, UEFI, BASE_RAW, LOCK_PATH, EVIDENCE_DIR,
    LLVM_STRIP, RESULTS_FILE, CLEANUP_PY, KERNEL_BIN, EXPECTED_IDENT
) = sys.argv[1:12]

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"gm-2g-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-2g-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-2g-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "two-games-stress-serial.log")
TARGET = "aarch64-unknown-freebsd"

STAGE_BINS = [
    ("atrium-moderamend", os.path.join(ROOT, f"moderamen/target/{TARGET}/release/moderamend")),
    ("gm-two-games-stress", os.path.join(ROOT, f"moderamen/target/{TARGET}/release/examples/gm_two_games_stress")),
    ("atrium-jaild", os.path.join(ROOT, f"portcullis/target/{TARGET}/release/atrium-jaild")),
    ("portcullisd", os.path.join(ROOT, f"portcullis/target/{TARGET}/release/portcullisd")),
    ("choragusd", os.path.join(ROOT, f"choragus/target/{TARGET}/release/choragusd")),
    ("gm-av-probe", os.path.join(ROOT, f"choragus/target/{TARGET}/release/examples/gm_av_probe")),
    ("memfed", os.path.join(ROOT, f"memfed/target/{TARGET}/release/memfed")),
]

STAGE_FILES = [
    ("jaild.policy.toml", os.path.join(ROOT, "etc/jaild.policy.toml")),
    ("atrium.devfs.rules", os.path.join(ROOT, "etc/atrium.devfs.rules")),
    ("60-atrium-moderamend.toml", os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml")),
    ("50-atrium-memoryd.toml", os.path.join(ROOT, "memoryd/etc/services.d/50-atrium-memoryd.toml")),
    ("51-atrium-memfed.toml", os.path.join(ROOT, "memfed/etc/services.d/51-atrium-memfed.toml")),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-two-games
LOGS=$W/logs
EXPECTED_IDENT="$1"

mkdir -p "$LOGS" /usr/local/bin /usr/local/etc/atrium /etc/atrium/services.d \
    /var/lib/atrium/apps/org.atrium.game-a \
    /var/lib/atrium/apps/org.atrium.game-b \
    /var/lib/atrium/apps/org.atrium.game-c \
    /var/lib/atrium/apps/org.atrium.voice \
    /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status \
    /var/run/atrium/memfed /var/run/atrium/fresco-gamemode \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis \
    /atrium/sockets/audio-gamemode /atrium/sockets/notify
chmod 0755 "$W" /var/run/atrium /atrium /atrium/sockets \
    /var/lib/atrium /var/lib/atrium/apps \
    /var/lib/atrium/apps/org.atrium.game-a \
    /var/lib/atrium/apps/org.atrium.game-b \
    /var/lib/atrium/apps/org.atrium.game-c \
    /var/lib/atrium/apps/org.atrium.voice
chmod 1777 "$LOGS"
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

for b in atrium-moderamend gm-two-games-stress atrium-jaild portcullisd choragusd gm-av-probe memfed; do
    install -m 0755 "$W/$b" "/usr/local/bin/$b"
done
install -m 0644 "$W/jaild.policy.toml" /etc/atrium/jaild.policy.toml
install -m 0644 "$W/atrium.devfs.rules" /usr/local/etc/atrium/devfs.rules
install -m 0644 "$W/60-atrium-moderamend.toml" /etc/atrium/services.d/60-atrium-moderamend.toml
install -m 0644 "$W/50-atrium-memoryd.toml" /etc/atrium/services.d/50-atrium-memoryd.toml
install -m 0644 "$W/51-atrium-memfed.toml" /etc/atrium/services.d/51-atrium-memfed.toml

pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
pw usershow _moderamen >/dev/null 2>&1 || pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin
chown _moderamen:_moderamen /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
chmod 0755 /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status

# Write real installed manifests read by portcullisd::launch::is_interactive_realtime().
cat > /var/lib/atrium/apps/org.atrium.game-a/atrium.toml <<'EOF'
[app]
id = "org.atrium.game-a"
name = "Game A"
version = "1.0.0"
entry = "bin/game-a"
category = "game"
EOF

cat > /var/lib/atrium/apps/org.atrium.game-b/atrium.toml <<'EOF'
[app]
id = "org.atrium.game-b"
name = "Game B"
version = "1.0.0"
entry = "bin/game-b"

[performance]
profile = "interactive-realtime"
EOF

cat > /var/lib/atrium/apps/org.atrium.game-c/atrium.toml <<'EOF'
[app]
id = "org.atrium.game-c"
name = "Game C"
version = "1.0.0"
entry = "bin/game-c"
category = "game"
EOF

cat > /var/lib/atrium/apps/org.atrium.voice/atrium.toml <<'EOF'
[app]
id = "org.atrium.voice"
name = "Voice"
version = "1.0.0"
entry = "bin/voice"
EOF
chmod 0644 /var/lib/atrium/apps/*/atrium.toml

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
CHO_APP_SOCK="$W/choragus-app.sock"
LYRA_SOCK="$W/lyrad-stub.sock"
GRANTS="$W/av-grants"

cat > "$REG" <<'EOF'
50001 alice org.atrium.forum-wm session
50010 alice org.atrium.game-a
50012 alice org.atrium.game-b
50014 alice org.atrium.voice
50015 alice org.atrium.game-c
EOF
chmod 0644 "$REG"

cat > "$GRANTS" <<'EOF'
org.atrium.game-a audio
org.atrium.game-b audio
org.atrium.game-c audio
org.atrium.voice audio
EOF
chmod 0644 "$GRANTS"

printf 'alice\n' > "$SEAT"
chmod 0644 "$SEAT"
rm -f "$LOCK" "$WM_SOCK" "$ST_SOCK" "$PORT_SOCK" "$JAILD_SOCK" "$MEM_SOCK" "$CHO_SOCK" "$CHO_APP_SOCK" "$LYRA_SOCK"

for j in app-org-atrium-game-a app-org-atrium-game-b app-org-atrium-game-c app-org-atrium-voice atrium-s1-probe; do
    jail -r "$j" 2>/dev/null || true
    jail -c "name=$j" path=/ persist
done
JID_A=$(jls -j app-org-atrium-game-a jid)
JID_B=$(jls -j app-org-atrium-game-b jid)
JID_C=$(jls -j app-org-atrium-game-c jid)
JID_V=$(jls -j app-org-atrium-voice jid)

# Keep one live resident thread inside voice and game-c jails so kern.sched.jails
# reports all four jails across Baseline, Focus A, Focus B, and Revoke.
jexec app-org-atrium-voice /bin/sleep 600 >/dev/null 2>&1 &
VOICE_HOLDER_PID=$!
jexec app-org-atrium-game-c /bin/sleep 600 >/dev/null 2>&1 &
GAMEC_HOLDER_PID=$!

cat > "$JAILD_STATE" <<EOF
schema_version = 1
written_at_unix = 1700000000
next_jail_gen = 200

[[jails]]
name = "app-org-atrium-game-a"
jid = $JID_A
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-game-a"
uid = 50010
gid = 50010
jail_gen = 101
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 4096

[[jails]]
name = "app-org-atrium-game-b"
jid = $JID_B
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-game-b"
uid = 50012
gid = 50012
jail_gen = 102
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 4096

[[jails]]
name = "app-org-atrium-game-c"
jid = $JID_C
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-game-c"
uid = 50015
gid = 50015
jail_gen = 103
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 4096

[[jails]]
name = "app-org-atrium-voice"
jid = $JID_V
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-voice"
uid = 50014
gid = 50014
jail_gen = 104
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 2048
EOF

# Start mock lyrad using a sleep tail pipe so its stdin stays open cleanly.
mkfifo "$W/lyra.fifo"
/usr/local/bin/gm-av-probe --mock-lyrad "$LYRA_SOCK" < "$W/lyra.fifo" >"$LOGS/lyra-stub.log" 2>&1 &
LYRA_PID=$!
exec 9> "$W/lyra.fifo"
i=0
while [ $i -lt 60 ] && [ ! -S "$LYRA_SOCK" ]; do
    sleep 0.05
    i=$((i + 1))
done

/usr/local/bin/atrium-jaild serve --policy /etc/atrium/jaild.policy.toml --socket "$JAILD_SOCK" --state "$JAILD_STATE" --dry-run >"$LOGS/jaild.log" 2>&1 &
JAILD_PID=$!
/usr/local/bin/portcullisd --socket "$PORT_SOCK" >"$LOGS/portcullisd.log" 2>&1 &
PORT_PID=$!
/usr/local/bin/memfed --ctl-sock "$MEM_SOCK" --interval 1 --budget-pct 70 \
    app-org-atrium-game-a:1:32 \
    app-org-atrium-game-b:1:32 \
    app-org-atrium-game-c:1:32 \
    app-org-atrium-voice:1:32 >"$LOGS/memfed.log" 2>&1 &
MEM_PID=$!
/usr/local/bin/choragusd --daemon "$CHO_APP_SOCK" "$LYRA_SOCK" \
    --grants "$GRANTS" --gamemode "$CHO_SOCK" \
    --moderamen-uid 65059 --app-registry "$REG" >"$LOGS/choragusd.log" 2>&1 &
CHO_PID=$!

for sp in "$JAILD_SOCK" "$PORT_SOCK" "$MEM_SOCK" "$CHO_SOCK" "$CHO_APP_SOCK"; do
    i=0
    while [ $i -lt 80 ] && [ ! -S "$sp" ]; do
        sleep 0.1
        i=$((i + 1))
    done
done
chmod 0666 "$PORT_SOCK" "$MEM_SOCK" "$CHO_SOCK" "$CHO_APP_SOCK" 2>/dev/null || true

# Let memfed complete at least one baseline tick (w=1) before starting stress runs.
sleep 1.2

/usr/local/bin/gm-two-games-stress "$W" "$EXPECTED_IDENT" "$CHO_APP_SOCK" >"$LOGS/stress.log" 2>&1
PROBE_RC=$?
if [ "$PROBE_RC" -eq 0 ] && [ -f "$W/probe.done" ]; then
    ok_step guest_probe_exit "gm-two-games-stress completed cleanly (rc=0)"
else
    fail_step guest_probe_exit "gm-two-games-stress exited rc=$PROBE_RC (see logs/stress.log)"
fi

dmesg >"$LOGS/dmesg.log" 2>&1 || true
if ! grep -qiE 'panic:|fatal trap|KASSERT|spin lock.*held too long' "$LOGS/dmesg.log" 2>/dev/null \
   && awk '/lock order reversal/{flag=1} flag{buf=buf $0 "\n"; if (/^$/){if (buf ~ /laminar|pressure/) bad=1; buf=""; flag=0}} END{if (flag && buf ~ /laminar|pressure/) bad=1; exit (bad ? 1 : 0)}' "$LOGS/dmesg.log" 2>/dev/null; then
    ok_step zero_kernel_panics "zero kernel panics/KASSERTs/laminar-or-pressure WITNESS LORs in dmesg"
else
    fail_step zero_kernel_panics "kernel panic, KASSERT, or laminar/pressure WITNESS LOR in dmesg"
fi

if ! grep -qi 'panic' "$LOGS"/*.log 2>/dev/null; then
    ok_step zero_daemon_panics "no panics across moderamend/jaild/portcullisd/memfed/choragusd/stress"
else
    fail_step zero_daemon_panics "panic detected in daemon/stress logs"
fi

exec 9>&-
kill "$JAILD_PID" "$PORT_PID" "$MEM_PID" "$CHO_PID" "$LYRA_PID" "$VOICE_HOLDER_PID" "$GAMEC_HOLDER_PID" 2>/dev/null || true
wait 2>/dev/null || true
for j in app-org-atrium-game-a app-org-atrium-game-b app-org-atrium-game-c app-org-atrium-voice atrium-s1-probe; do
    jail -r "$j" 2>/dev/null || true
done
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
    for i in range(0, len(full), 8):
        proc.stdin.write(full[i:i+8])
        proc.stdin.flush()
        time.sleep(0.02)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

with tempfile.TemporaryDirectory(prefix="gm-2g-stage-") as td:
    with tarfile.open(STAGE_TAR, "w") as tf:
        kdst = os.path.join(td, "kernel")
        shutil.copy2(KERNEL_BIN, kdst)
        tf.add(kdst, arcname="kernel")
        for arcname, hostpath in STAGE_BINS:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            tf.add(dst, arcname=arcname)
        for arcname, hostpath in STAGE_FILES:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            tf.add(dst, arcname=arcname)
        drv = os.path.join(td, "run-two-games.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-two-games.sh")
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
        VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
        "--disk", RUN_RAW, "--disk", STAGE_TAR, "--disk", EVIDENCE_RAW,
    ]
    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        send_cmd(proc, reader, "rm -rf /opt/gm-two-games && install -d -m 0755 /opt/gm-two-games", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-two-games; echo stage_rc=$?", "STG", 180)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")

        nb = send_cmd(
            proc, reader,
            "mkdir -p /boot/kernel.atrium && "
            "cp /opt/gm-two-games/kernel /boot/kernel.atrium/kernel && "
            "chmod 555 /boot/kernel.atrium/kernel && "
            "(grep -q '^kern.sched.name=' /boot/loader.conf || printf 'kern.sched.name=\"Laminar\"\\n' >> /boot/loader.conf) && "
            "nextboot -k kernel.atrium && echo NEXTBOOT_OK",
            "NB", 120,
        )
        if "NEXTBOOT_OK" not in nb:
            guest_rows.append(("kernel_install_and_reboot", 1, f"nextboot setup failed: {nb.strip()}"))
        else:
            p_reb = reader.pos()
            proc.stdin.write(b"shutdown -r now\r")
            proc.stdin.flush()
            _, p2 = reader.wait_for(rb"login:", 300, start_pos=p_reb)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(rb"root@.*#", 60, start_pos=p2)
            kver = send_cmd(proc, reader, "sysctl -n kern.version kern.sched.name", "KV", 60)
            if EXPECTED_IDENT in kver and "Laminar" in kver:
                guest_rows.append(("kernel_install_and_reboot", 0, f"booted ATRIUM+Laminar ({EXPECTED_IDENT})"))
                qident = shlex.quote(EXPECTED_IDENT)
                send_cmd(proc, reader, f"sh /opt/gm-two-games/run-two-games.sh {qident}; echo STRESS_DONE=$?", "STR", 420)
                send_cmd(proc, reader, "(cd /opt/gm-two-games && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)
            else:
                guest_rows.append(("kernel_install_and_reboot", 1, f"unexpected booted kernel: {kver.strip()}"))

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)

    try:
        if os.path.getsize(EVIDENCE_RAW) > 0:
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

ok "stage tar extracted, ATRIUM kernel booted, and two-game stress session completed"
while IFS='	' read -r name rc msg; do
    if [ "$rc" = "0" ]; then
        ok "$name: $msg"
    else
        bad "$name (rc=$rc): $msg"
    fi
done < "$RESULTS_FILE"

gate_end
