#!/bin/sh
# game-mode-p2-ab-vm-check.sh: Phase 2 Laminar 4-vCPU A/B contention (>= 3 paired
# runs OFF vs ON with 16 Tier U2 spinners), asymmetric cpu0=50 capacity/cpubias,
# and 1-vCPU / 2-vCPU Vaahana HVF boot gate (docs/spec/game-mode.md §12.1, §13).
#
# All timings are explicitly relative VM A/B sanity checks, not bare-metal
# product numbers.
#
# Usage:
#   sh scripts/game-mode-p2-ab-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,12p' "$0"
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-p2-ab-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"
OBJ_DIR="${OBJ_DIR:-$HOME/atrium-vm/laminar-p2-obj}"
KERNEL_BIN="${KERNEL_BIN:-$OBJ_DIR$ROOT/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM/kernel}"
VERS_C="${VERS_C:-$OBJ_DIR$ROOT/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM/vers.c}"

gate_begin game-mode-p2-ab-vm-check 16

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --example gm_p2_ab_bench) \
        || gate_abort "cross-build failed for moderamen gm_p2_ab_bench ($TARGET)"
fi

AB_BENCH_BIN="$ROOT/moderamen/target/$TARGET/release/examples/gm_p2_ab_bench"
for f in "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" "$KERNEL_BIN" "$AB_BENCH_BIN"; do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done

EXPECTED_IDENT="ATRIUM"
if [ -f "$VERS_C" ]; then
    BUILD_TS=$(sed -n 's/^#define VERSTR "\([^\\"]*\)\\n.*/\1/p' "$VERS_C" | head -n 1)
    [ -n "$BUILD_TS" ] && EXPECTED_IDENT="$BUILD_TS"
fi
ok "prerequisites (vaahana arm64 HVF, base.raw, ATRIUM kernel [$EXPECTED_IDENT], gm_p2_ab_bench)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" "$CLEANUP_PY" "$KERNEL_BIN" "$AB_BENCH_BIN" "$EXPECTED_IDENT" <<'PY'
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
    LLVM_STRIP, RESULTS_FILE, CLEANUP_PY, KERNEL_BIN, AB_BENCH_BIN, EXPECTED_IDENT
) = sys.argv[1:13]

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"gm-p2-ab-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-p2-ab-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-p2-ab-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)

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

def check_dmesg_cmd(label):
    return (
        f"dmesg > /opt/gm-ab/logs/{label}-dmesg.log 2>&1; "
        f"if ! grep -qiE 'panic:|fatal trap|KASSERT|spin lock.*held too long' /opt/gm-ab/logs/{label}-dmesg.log "
        f"&& awk '/lock order reversal/{{flag=1}} flag{{buf=buf $0 \"\\n\"; if (/^$/){{if (buf ~ /laminar|pressure/) bad=1; buf=\"\"; flag=0}}}} END{{if (flag && buf ~ /laminar|pressure/) bad=1; exit (bad ? 1 : 0)}}' /opt/gm-ab/logs/{label}-dmesg.log; "
        f"then printf 'CHECK\\t{label}_zero_kernel_panics\\t0\\tzero kernel panics/KASSERTs/laminar-or-pressure WITNESS LORs in dmesg\\n' >> /opt/gm-ab/results.tsv; "
        f"else printf 'CHECK\\t{label}_zero_kernel_panics\\t1\\tkernel panic, KASSERT, or WITNESS LOR in dmesg\\n' >> /opt/gm-ab/results.tsv; fi"
    )

with tempfile.TemporaryDirectory(prefix="gm-p2-ab-stage-") as td:
    with tarfile.open(STAGE_TAR, "w") as tf:
        kdst = os.path.join(td, "kernel")
        shutil.copy2(KERNEL_BIN, kdst)
        subprocess.run([LLVM_STRIP, "--strip-debug", kdst], check=True)
        tf.add(kdst, arcname="kernel")
        bdst = os.path.join(td, "gm-p2-ab-bench")
        shutil.copy2(AB_BENCH_BIN, bdst)
        subprocess.run([LLVM_STRIP, "--strip-debug", bdst], check=True)
        tf.add(bdst, arcname="gm-p2-ab-bench")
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
poweroff_smp4 = -1
poweroff_smp2 = -1
poweroff_smp1 = -1
guest_rows = []
qident = shlex.quote(EXPECTED_IDENT)

try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)

    # Boot 1: 4-vCPU install ATRIUM kernel + A/B contention + asymmetric capacity
    cmd4 = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
        "--disk", RUN_RAW, "--disk", STAGE_TAR, "--disk", EVIDENCE_RAW,
    ]
    with open(os.path.join(EVIDENCE_DIR, "serial-smp4.log"), "wb") as logf:
        proc = subprocess.Popen(cmd4, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        send_cmd(proc, reader, "rm -rf /opt/gm-ab && install -d -m 0755 /opt/gm-ab /opt/gm-ab/logs /usr/local/bin", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-ab; echo stage_rc=$?", "STG", 180)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        inst = send_cmd(proc, reader, "install -m 0755 /opt/gm-ab/gm-p2-ab-bench /usr/local/bin/gm-p2-ab-bench && : > /opt/gm-ab/results.tsv && echo INST_OK", "INST", 30)
        if "INST_OK" not in inst:
            raise RuntimeError(f"install failed: {inst}")

        nb = send_cmd(
            proc, reader,
            "mkdir -p /boot/kernel.atrium && "
            "cp /opt/gm-ab/kernel /boot/kernel.atrium/kernel && "
            "chmod 555 /boot/kernel.atrium/kernel && "
            "touch /boot/loader.conf && "
            "sed -i '' '/^kernel=/d;/^kern\\.sched\\.name=/d' /boot/loader.conf && "
            "printf 'kern.sched.name=\"Laminar\"\\n' >> /boot/loader.conf && "
            "nextboot -k kernel.atrium && echo LOADER_OK",
            "NB", 120,
        )
        smp4_ready = False
        if "LOADER_OK" not in nb:
            clean_nb = " ".join(nb.split())
            guest_rows.append(("smp4_kernel_install_and_reboot", 1, f"loader setup failed: {clean_nb}"))
        else:
            p_reb = reader.pos()
            proc.stdin.write(b"shutdown -r now\r")
            proc.stdin.flush()
            _, p2 = reader.wait_for(rb"login:", 300, start_pos=p_reb)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(rb"root@.*#", 60, start_pos=p2)
            kver = send_cmd(proc, reader, "sysctl -n kern.version kern.sched.name hw.ncpu", "KV4", 60)
            if EXPECTED_IDENT in kver and "Laminar" in kver:
                smp4_ready = True
                guest_rows.append(("smp4_kernel_install_and_reboot", 0, f"booted ATRIUM+Laminar ({EXPECTED_IDENT})"))
                send_cmd(proc, reader, f"/usr/local/bin/gm-p2-ab-bench ab4 /opt/gm-ab {qident} > /opt/gm-ab/logs/ab4.log 2>&1; echo AB4_DONE=$?", "AB4", 360)
                send_cmd(proc, reader, check_dmesg_cmd("smp4"), "DM4", 60)
                send_cmd(proc, reader, "nextboot -k kernel.atrium && echo NB2_OK", "NB2", 30)
            else:
                clean_kv = " ".join(kver.split())
                guest_rows.append(("smp4_kernel_install_and_reboot", 1, f"unexpected booted kernel: {clean_kv}"))

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_smp4 = proc.wait(timeout=180)
        proc = None

    if smp4_ready:
        # Boot 2: 2-vCPU boot (`audio_preferred_cpu == 1` + EDF reserve)
        cmd2 = [
            VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "2",
            "--disk", RUN_RAW, "--disk", STAGE_TAR, "--disk", EVIDENCE_RAW,
        ]
        with open(os.path.join(EVIDENCE_DIR, "serial-smp2.log"), "wb") as logf:
            proc = subprocess.Popen(cmd2, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            reader = SerialReader(proc, logf)
            _, p = reader.wait_for(rb"login:", 300)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(rb"root@.*#", 60, start_pos=p)
            send_cmd(proc, reader, f"/usr/local/bin/gm-p2-ab-bench smp2 /opt/gm-ab {qident} > /opt/gm-ab/logs/smp2.log 2>&1; echo SMP2_DONE=$?", "SMP2", 180)
            send_cmd(proc, reader, check_dmesg_cmd("smp2"), "DM2", 60)
            send_cmd(proc, reader, "nextboot -k kernel.atrium && echo NB1_OK", "NB1", 30)
            proc.stdin.write(b"shutdown -p now\r")
            proc.stdin.flush()
            poweroff_smp2 = proc.wait(timeout=180)
            proc = None

        # Boot 3: 1-vCPU boot (`audio_preferred_cpu == -1` + EDF admission) + archive evidence
        cmd1 = [
            VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "1",
            "--disk", RUN_RAW, "--disk", STAGE_TAR, "--disk", EVIDENCE_RAW,
        ]
        with open(os.path.join(EVIDENCE_DIR, "serial-smp1.log"), "wb") as logf:
            proc = subprocess.Popen(cmd1, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            reader = SerialReader(proc, logf)
            _, p = reader.wait_for(rb"login:", 300)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(rb"root@.*#", 60, start_pos=p)
            send_cmd(proc, reader, f"/usr/local/bin/gm-p2-ab-bench smp1 /opt/gm-ab {qident} > /opt/gm-ab/logs/smp1.log 2>&1; echo SMP1_DONE=$?", "SMP1", 180)
            send_cmd(proc, reader, check_dmesg_cmd("smp1"), "DM1", 60)
            send_cmd(proc, reader, "(cd /opt/gm-ab && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)
            proc.stdin.write(b"shutdown -p now\r")
            proc.stdin.flush()
            poweroff_smp1 = proc.wait(timeout=180)
            proc = None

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
    rf.write(f"poweroff_smp4\t{poweroff_smp4}\tPSCI SYSTEM_OFF clean poweroff (4-vCPU)\n")
    rf.write(f"poweroff_smp2\t{poweroff_smp2}\tPSCI SYSTEM_OFF clean poweroff (2-vCPU)\n")
    rf.write(f"poweroff_smp1\t{poweroff_smp1}\tPSCI SYSTEM_OFF clean poweroff (1-vCPU)\n")
    rf.write(f"cleanup\t{cleanup_ok}\tdisposable clone, stage tar, and evidence image deleted\n")
PY
py_rc=$?
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

ok "all 1/2/4-vCPU ATRIUM+Laminar boots and A/B benchmarks completed"
while IFS='	' read -r name rc msg; do
    if [ "$rc" = "0" ]; then
        ok "$name: $msg"
    else
        bad "$name (rc=$rc): $msg"
    fi
done < "$RESULTS_FILE"

gate_end
