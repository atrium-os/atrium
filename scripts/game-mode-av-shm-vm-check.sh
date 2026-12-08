#!/bin/sh
# game-mode-av-shm-vm-check.sh: Wave 7 A/V, GPU, and Sealed-SHM Atrium Game Mode VM gate
# on a disposable FreeBSD 16.0-CURRENT arm64 HVF clone under Vaahana
# (docs/spec/game-mode.md §§2.3, 5, 7, 11, 12.1; peregrinus.md §3.1).
#
# Runs real cross-built FreeBSD 16 binaries inside the guest:
#   - real choragusd (--daemon --gamemode --moderamen-uid 65059 --app-registry)
#   - gm-av-probe (non-_moderamen denied, uid=65059 QueryCompanions same-owner isolation,
#     AcquireLease target_fill_frames tighten + duck_protected with 0 reopens,
#     SIGKILL EOF & SIGSTOP 5 s TTL revert)
#   - gm-shm-probe (OP_SLOT_SET_SHM / EV_SLOT_RELEASED over real FreeBSD memfd_create +
#     F_ADD_SEALS SHRINK|GROW|SEAL + SCM_RIGHTS; rejects unsealed & > 96 MiB slots)
#   - gm-frescod-probe (frescod::game_mode getpeereid auth, KeepScreenOn/Release,
#     Gap-7 SetGpuPriority u0=HIGH/u1=NORMAL/u2=LOW & compositor CRITICAL,
#     EvictBackgroundVram max=LOW, ClearGpuPriority, EOF & SIGSTOP 250 ms poll TTL revert)
#
# Usage:
#   sh scripts/game-mode-av-shm-vm-check.sh [--skip-build]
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-av-shm-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"

# 11 checks: prerequisites + guest_session + 5 probe checks + guest_av_shm_probes + zero_daemon_panics + poweroff + cleanup
gate_begin game-mode-av-shm-vm-check 11

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/choragus" && cargo build --offline --release --target "$TARGET" --bin choragusd --example gm_av_probe --example gm_frescod_probe) \
        || gate_abort "cross-build failed for choragus ($TARGET)"
    (cd "$ROOT/peregrinus/peregrinus-bridge" && cargo build --offline --release --target "$TARGET" --example gm_shm_probe) \
        || gate_abort "cross-build failed for peregrinus-bridge ($TARGET)"
fi

CHORAGUSD_BIN="$ROOT/choragus/target/$TARGET/release/choragusd"
AV_PROBE_BIN="$ROOT/choragus/target/$TARGET/release/examples/gm_av_probe"
FRESCOD_PROBE_BIN="$ROOT/choragus/target/$TARGET/release/examples/gm_frescod_probe"
SHM_PROBE_BIN="$ROOT/peregrinus/peregrinus-bridge/target/$TARGET/release/examples/gm_shm_probe"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$CHORAGUSD_BIN" "$AV_PROBE_BIN" "$FRESCOD_PROBE_BIN" "$SHM_PROBE_BIN"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done
ok "prerequisites (vaahana arm64 HVF, base.raw, 4 FreeBSD release binaries)"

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
RUN_RAW_NAME = f"gm-av-shm-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-av-shm-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-av-shm-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "game-mode-av-shm-serial.log")
TARGET = "aarch64-unknown-freebsd"

STAGE_BINS = [
    ("choragusd", os.path.join(ROOT, f"choragus/target/{TARGET}/release/choragusd")),
    ("gm-av-probe", os.path.join(ROOT, f"choragus/target/{TARGET}/release/examples/gm_av_probe")),
    ("gm-frescod-probe", os.path.join(ROOT, f"choragus/target/{TARGET}/release/examples/gm_frescod_probe")),
    ("gm-shm-probe", os.path.join(ROOT, f"peregrinus/peregrinus-bridge/target/{TARGET}/release/examples/gm_shm_probe")),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-av-shm
LOGS=$W/logs
mkdir -p "$LOGS" /usr/local/bin /atrium/sockets/audio-gamemode /var/run/atrium/fresco-gamemode
chmod 1777 "$W" "$LOGS"
chmod 0755 /atrium /atrium/sockets /atrium/sockets/audio-gamemode /var/run/atrium /var/run/atrium/fresco-gamemode
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

for b in choragusd gm-av-probe gm-frescod-probe gm-shm-probe; do
    install -m 0755 "$W/$b" "/usr/local/bin/$b"
done

pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
pw usershow _moderamen >/dev/null 2>&1 || pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin

/usr/local/bin/gm-av-probe "$W" >"$LOGS/av-probe.log" 2>&1
AV_RC=$?
/usr/local/bin/gm-shm-probe "$W" >"$LOGS/shm-probe.log" 2>&1
SHM_RC=$?
/usr/local/bin/gm-frescod-probe "$W" >"$LOGS/frescod-probe.log" 2>&1
FRE_RC=$?

if [ "$AV_RC" -eq 0 ] && [ "$SHM_RC" -eq 0 ] && [ "$FRE_RC" -eq 0 ] \
   && [ -f "$W/av.done" ] && [ -f "$W/shm.done" ] && [ -f "$W/frescod.done" ]; then
    ok_step guest_av_shm_probes "AV (rc=$AV_RC), SHM (rc=$SHM_RC), and frescod (rc=$FRE_RC) probes completed"
else
    fail_step guest_av_shm_probes "probe failure av=$AV_RC shm=$SHM_RC frescod=$FRE_RC"
fi

if ! grep -qi 'panic' "$LOGS"/*.log 2>/dev/null; then
    ok_step zero_daemon_panics "no panics across choragusd and guest probes"
else
    fail_step zero_daemon_panics "panic detected in logs"
fi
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

with tempfile.TemporaryDirectory(prefix="gm-av-shm-stage-") as td:
    with tarfile.open(STAGE_TAR, "w") as tf:
        for arcname, hostpath in STAGE_BINS:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            tf.add(dst, arcname=arcname)
        drv = os.path.join(td, "run-av-shm-gate.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-av-shm-gate.sh")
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

        send_cmd(proc, reader, "rm -rf /opt/gm-av-shm && install -d -m 0755 /opt/gm-av-shm", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-av-shm; echo stage_rc=$?", "STG", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, "sh /opt/gm-av-shm/run-av-shm-gate.sh; echo AV_SHM_DONE=$?", "AVS", 360)
        send_cmd(proc, reader, "(cd /opt/gm-av-shm && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)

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
