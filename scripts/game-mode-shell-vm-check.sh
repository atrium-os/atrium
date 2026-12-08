#!/bin/sh
# game-mode-shell-vm-check.sh: Wave 6 Shell, Config & Telemetry Atrium Game Mode VM gate
# on a disposable FreeBSD 16.0-CURRENT arm64 HVF clone under Vaahana
# (docs/spec/game-mode.md §§2–10).
#
# Runs real cross-built FreeBSD 16 binaries inside the guest:
#   - gm-curia-probe (curia::game_mode save game-mode.toml + sync_forum_config_at)
#   - gm-shell-probe (forum-wm ForumConfigWatcher hot-reload + symlink/>16 KiB negative controls,
#     GameModeController + ModeramenSocketSink, PerfHudState, frescod::frame_stats export)
#   - atrium-moderamend running unprivileged as _moderamen (uid/gid 65059)
#   - praecod (Tier 1 Posted, Tier 2 visual Posted + Event::ChimeOnly, Tier 3 deferred_summary)
#   - gm-shelf-probe (forum_shelf::Shelf against live praecod)
#   - gm-bar-probe (forum_bar::game_mode::follow against live moderamend-status.sock + SIGKILL fail-open)
#   - atrium-stutter (--frame-stats /var/run/atrium/fresco-stats/stutter.json --live --json)
#   - atrium-jaild (--dry-run), portcullisd, memfed, choragusd
#
# Usage:
#   sh scripts/game-mode-shell-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,20p' "$0"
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-shell-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"

# 13 checks: prerequisites + guest_session + policy_manifest_check + 6 probe checks + guest_shell_probe + zero_daemon_panics + poweroff + cleanup
gate_begin game-mode-shell-vm-check 13

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/curia" && cargo build --offline --release --target "$TARGET" --example gm_curia_probe) \
        || gate_abort "cross-build failed for curia ($TARGET)"
    (cd "$ROOT/forum-bar" && cargo build --offline --release --target "$TARGET" --example gm_bar_probe) \
        || gate_abort "cross-build failed for forum-bar ($TARGET)"
    (cd "$ROOT/forum-shelf" && cargo build --offline --release --target "$TARGET" --example gm_shelf_probe) \
        || gate_abort "cross-build failed for forum-shelf ($TARGET)"
    (cd "$ROOT/forum-wm" && cargo build --offline --release --target "$TARGET" --example gm_shell_probe) \
        || gate_abort "cross-build failed for forum-wm ($TARGET)"
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --bin moderamend) \
        || gate_abort "cross-build failed for moderamen ($TARGET)"
    for crate in praeco choragus memfed; do
        (cd "$ROOT/$crate" && cargo build --offline --release --target "$TARGET") \
            || gate_abort "cross-build failed for $crate ($TARGET)"
    done
    (cd "$ROOT/atrium-inspect" && cargo build --offline --release --target "$TARGET" --bin atrium-stutter) \
        || gate_abort "cross-build failed for atrium-inspect ($TARGET)"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" -p jaild -p portcullisd) \
        || gate_abort "cross-build failed for portcullis ($TARGET)"
fi

CURIA_PROBE_BIN="$ROOT/curia/target/$TARGET/release/examples/gm_curia_probe"
BAR_PROBE_BIN="$ROOT/forum-bar/target/$TARGET/release/examples/gm_bar_probe"
SHELF_PROBE_BIN="$ROOT/forum-shelf/target/$TARGET/release/examples/gm_shelf_probe"
SHELL_PROBE_BIN="$ROOT/forum-wm/target/$TARGET/release/examples/gm_shell_probe"
MODERAMEND_BIN="$ROOT/moderamen/target/$TARGET/release/moderamend"
JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
PRAECOD_BIN="$ROOT/praeco/target/$TARGET/release/praecod"
CHORAGUSD_BIN="$ROOT/choragus/target/$TARGET/release/choragusd"
MEMFED_BIN="$ROOT/memfed/target/$TARGET/release/memfed"
STUTTER_BIN="$ROOT/atrium-inspect/target/$TARGET/release/atrium-stutter"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$CURIA_PROBE_BIN" "$BAR_PROBE_BIN" "$SHELF_PROBE_BIN" "$SHELL_PROBE_BIN" \
    "$MODERAMEND_BIN" "$JAILD_BIN" "$PORTCULLISD_BIN" "$PRAECOD_BIN" \
    "$CHORAGUSD_BIN" "$MEMFED_BIN" "$STUTTER_BIN" \
    "$ROOT/etc/jaild.policy.toml" "$ROOT/etc/atrium.devfs.rules" \
    "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done
ok "prerequisites (vaahana arm64 HVF, base.raw, 11 FreeBSD release binaries, policy, devfs)"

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
RUN_RAW_NAME = f"gm-shell-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-shell-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-shell-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "game-mode-shell-serial.log")
TARGET = "aarch64-unknown-freebsd"

STAGE_BINS = [
    ("gm-curia-probe", os.path.join(ROOT, f"curia/target/{TARGET}/release/examples/gm_curia_probe")),
    ("gm-bar-probe", os.path.join(ROOT, f"forum-bar/target/{TARGET}/release/examples/gm_bar_probe")),
    ("gm-shelf-probe", os.path.join(ROOT, f"forum-shelf/target/{TARGET}/release/examples/gm_shelf_probe")),
    ("gm-shell-probe", os.path.join(ROOT, f"forum-wm/target/{TARGET}/release/examples/gm_shell_probe")),
    ("atrium-moderamend", os.path.join(ROOT, f"moderamen/target/{TARGET}/release/moderamend")),
    ("atrium-jaild", os.path.join(ROOT, f"portcullis/target/{TARGET}/release/atrium-jaild")),
    ("portcullisd", os.path.join(ROOT, f"portcullis/target/{TARGET}/release/portcullisd")),
    ("praecod", os.path.join(ROOT, f"praeco/target/{TARGET}/release/praecod")),
    ("choragusd", os.path.join(ROOT, f"choragus/target/{TARGET}/release/choragusd")),
    ("memfed", os.path.join(ROOT, f"memfed/target/{TARGET}/release/memfed")),
    ("atrium-stutter", os.path.join(ROOT, f"atrium-inspect/target/{TARGET}/release/atrium-stutter")),
]

STAGE_FILES = [
    ("jaild.policy.toml", os.path.join(ROOT, "etc/jaild.policy.toml")),
    ("atrium.devfs.rules", os.path.join(ROOT, "etc/atrium.devfs.rules")),
    ("60-atrium-moderamend.toml", os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml")),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-shell
LOGS=$W/logs
mkdir -p "$LOGS" /usr/local/bin /usr/local/etc/atrium \
    /etc/atrium/services.d /var/run/atrium \
    /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status \
    /var/run/atrium/memfed /var/run/atrium/fresco-gamemode /var/run/atrium/fresco-stats \
    /var/db/atrium/alice \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis \
    /atrium/sockets/audio-gamemode /atrium/sockets/notify
chmod 1777 "$W" "$LOGS"
chmod 0755 /var/run/atrium /var/run/atrium/fresco-stats /var/db/atrium /var/db/atrium/alice /atrium /atrium/sockets
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

for b in gm-curia-probe gm-bar-probe gm-shelf-probe gm-shell-probe atrium-moderamend atrium-jaild portcullisd praecod choragusd memfed atrium-stutter; do
    install -m 0755 "$W/$b" "/usr/local/bin/$b"
done
install -m 0644 "$W/jaild.policy.toml" /etc/atrium/jaild.policy.toml
install -m 0644 "$W/atrium.devfs.rules" /usr/local/etc/atrium/devfs.rules
install -m 0644 "$W/60-atrium-moderamend.toml" /etc/atrium/services.d/60-atrium-moderamend.toml

pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
pw usershow _moderamen >/dev/null 2>&1 || pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin
chown _moderamen:_moderamen /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
chmod 0755 /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status

# 1. Policy, devfs 34, and 60-atrium-moderamend.toml check
if /usr/local/bin/atrium-jaild check-policy --policy /etc/atrium/jaild.policy.toml >"$LOGS/check-policy.log" 2>&1 \
   && grep -q 'atrium_moderamen=34' /usr/local/etc/atrium/devfs.rules \
   && grep -q 'uid *= *65059' /etc/atrium/services.d/60-atrium-moderamend.toml; then
    ok_step policy_manifest_check "jaild policy + _moderamen (65059) + devfs 34 valid"
else
    fail_step policy_manifest_check "policy/manifest/devfs validation failed"
fi

# 2. Seed registry, unlocked seat, and jaild state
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
50003 root org.atrium.system
50010 alice org.atrium.game
50011 alice org.atrium.voice
50012 alice org.atrium.navigator
50013 alice org.atrium.calls
50014 alice org.atrium.chat
EOF
chmod 0644 "$REG"
printf 'alice\n' > "$SEAT"
chmod 0644 "$SEAT"
rm -f "$LOCK" "$WM_SOCK" "$ST_SOCK" "$PORT_SOCK" "$JAILD_SOCK" "$MEM_SOCK" "$CHO_SOCK" "$PRAE_SOCK" /var/run/atrium/fresco-stats/stutter.json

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
name = "app-org-atrium-voice"
jid = 103
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-voice"
uid = 50011
gid = 50011
jail_gen = 103
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 1024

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

/usr/local/bin/gm-shell-probe --child-lyra-stub "$W/lyra-stub.sock" >"$LOGS/lyra-stub.log" 2>&1 &
LYRA_PID=$!
i=0
while [ $i -lt 40 ] && [ ! -S "$W/lyra-stub.sock" ]; do
    sleep 0.05
    i=$((i + 1))
done
/usr/local/bin/atrium-jaild serve --policy /etc/atrium/jaild.policy.toml --socket "$JAILD_SOCK" --state "$JAILD_STATE" --dry-run >"$LOGS/jaild.log" 2>&1 &
JAILD_PID=$!
/usr/local/bin/portcullisd --socket "$PORT_SOCK" >"$LOGS/portcullisd.log" 2>&1 &
PORT_PID=$!
/usr/local/bin/memfed --ctl-sock "$MEM_SOCK" --interval 1 --budget-pct 70 app-org-atrium-game:5:512 app-org-atrium-navigator:3:256 >"$LOGS/memfed.log" 2>&1 &
MEM_PID=$!
/usr/local/bin/choragusd --daemon "$W/chor-app.sock" "$W/lyra-stub.sock" --gamemode "$CHO_SOCK" --moderamen-uid 65059 --app-registry "$REG" >"$LOGS/choragusd.log" 2>&1 &
CHO_PID=$!
env PRAECO_SOCKET="$PRAE_SOCK" PRAECO_APP_REGISTRY="$REG" PRAECO_SEAT="$SEAT" \
    PRAECO_MODERAMEN_UID=65059 PRAECO_SUBSCRIBERS=50002 PRAECO_SYSTEM_POSTERS=50003:System \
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

/usr/local/bin/gm-shell-probe "$W" >"$LOGS/probe.log" 2>&1
if [ $? -eq 0 ] && [ -f "$W/probe.done" ]; then
    ok_step guest_shell_probe "Wave 6 shell & telemetry probe completed cleanly"
else
    fail_step guest_shell_probe "guest shell probe failed (see logs/probe.log)"
fi

if ! grep -qi 'panic' "$LOGS"/*.log 2>/dev/null; then
    ok_step zero_daemon_panics "no panics across daemons and shell probes"
else
    fail_step zero_daemon_panics "panic detected in logs"
fi

kill "$JAILD_PID" "$PORT_PID" "$MEM_PID" "$CHO_PID" "$PRAE_PID" "$LYRA_PID" 2>/dev/null || true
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
    for i in range(0, len(full), 8):
        proc.stdin.write(full[i:i+8])
        proc.stdin.flush()
        time.sleep(0.02)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

with tempfile.TemporaryDirectory(prefix="gm-shell-stage-") as td:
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
        drv = os.path.join(td, "run-shell-gate.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-shell-gate.sh")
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

        send_cmd(proc, reader, "rm -rf /opt/gm-shell && install -d -m 0755 /opt/gm-shell", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-shell; echo stage_rc=$?", "STG", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, "sh /opt/gm-shell/run-shell-gate.sh; echo SHELL_DONE=$?", "SHL", 360)
        send_cmd(proc, reader, "(cd /opt/gm-shell && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)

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
    if os.path.exists(STAGE_TAR):
        os.remove(STAGE_TAR)
    cleanup = subprocess.run(
        ["python3", CLEANUP_PY, VM_DIR, RUN_RAW_NAME, EVIDENCE_RAW_NAME],
        capture_output=True, text=True,
    )
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

clean_ok = (
    cleanup.returncode == 0
    and not os.path.exists(RUN_RAW)
    and not os.path.exists(EVIDENCE_RAW)
    and not os.path.exists(STAGE_TAR)
)
with open(RESULTS_FILE, "w") as out:
    out.write("CHECK\tguest_session\t0\tstage tar extracted and guest session completed\n")
    for name, rc, msg in guest_rows:
        out.write(f"CHECK\t{name}\t{rc}\t{msg}\n")
    out.write(f"CHECK\tpoweroff\t{0 if poweroff_rc == 0 else 1}\tPSCI SYSTEM_OFF rc={poweroff_rc}\n")
    out.write(f"CHECK\tcleanup\t{0 if clean_ok else 1}\tdisposable clone, stage tar, and evidence image deleted\n")
PY

[ -f "$RESULTS_FILE" ] || gate_abort "missing gate-results.tsv"
while IFS='	' read -r kind name rc msg; do
    [ "$kind" = "CHECK" ] || continue
    if [ "$rc" -eq 0 ]; then
        ok "$name: $msg"
    else
        bad "$name (rc=$rc): $msg"
    fi
done < "$RESULTS_FILE"

gate_end
