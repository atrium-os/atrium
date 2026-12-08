#!/bin/sh
# game-mode-gpu-kmod-amd64-vm-check.sh: Wave 7 Track 3 Vaahana amd64 GPU kmod
# + userspace gate on FreeBSD 16.0-CURRENT (`ATRIUM-NODEBUG` + `Laminar`).
#
# Cross-builds `atrium_gpu_amd_pci.ko`, `atrium_gpu_amd.ko`, and
# `atrium_gpu_amd_display.ko` against `laminar-p2-amd64-obj` (cleaning the
# temporary kmod objdir immediately after staging) plus `x86_64-unknown-freebsd`
# `game_mode_contention` and `atrium-stutter`, boots `ATRIUM-NODEBUG` on
# `vaahana x86-sys` via `nextboot`, and verifies live `kldload` -> `kldstat` ->
# reverse-order `kldunload`, `game_mode_contention --dry-run --json`,
# `atrium-stutter --live --json`, zero kernel panics/missing symbols, ACPI S5
# poweroff, and disposable disk cleanup.
#
# Usage:
#   sh scripts/game-mode-gpu-kmod-amd64-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN      default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI_X86 default: $HOME/src/vaahana/guest/uefi/vaahana-uefi-x86.fd
#   BASE_RAW         default: $HOME/atrium-vm/vaahana-amd64/base.raw
#   KOBJ_ROOT        default: $HOME/atrium-vm/laminar-p2-amd64-obj
#   USER_SYSROOT     default: <repo>/sysroot-amd64
#   VAAHANA_LOCK     default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR     default: <repo>/scratch/game-mode-gpu-kmod-amd64-gate
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,25p' "$0"
            exit 0
            ;;
        *)
            printf 'game-mode-gpu-kmod-amd64-vm-check: unknown argument: %s\n' "$1" >&2
            exit 2
            ;;
    esac
    shift
done

RUST_TARGET="x86_64-unknown-freebsd"
VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
if [ ! -x "$VAAHANA_BIN" ]; then
    VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
fi
VAAHANA_UEFI_X86="${VAAHANA_UEFI_X86:-$HOME/src/vaahana/guest/uefi/vaahana-uefi-x86.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-amd64/base.raw}"
KOBJ_ROOT="${KOBJ_ROOT:-$HOME/atrium-vm/laminar-p2-amd64-obj}"
KOBJ_SYS="$KOBJ_ROOT$ROOT/freebsd-src/usr/src/amd64.amd64/sys/ATRIUM-NODEBUG"
KERNEL_BIN="${KERNEL_BIN:-$KOBJ_SYS/kernel}"
KMOD_TEMP_DIR="$KOBJ_SYS/modules$ROOT/atrium-gpu-amd"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot-amd64}"

LLVM_BIN="${LLVM_BIN:-/opt/homebrew/opt/llvm/bin}"
LLVM_NM="${LLVM_NM:-$LLVM_BIN/llvm-nm}"
LLVM_STRIP="${LLVM_STRIP:-$LLVM_BIN/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-gpu-kmod-amd64-gate}"

CONTENTION_BIN="$ROOT/atrium-gpu-rs/target/$RUST_TARGET/release/game_mode_contention"
STUTTER_BIN="$ROOT/atrium-inspect/target/$RUST_TARGET/release/atrium-stutter"

# 11 checks total:
#   1 prerequisites
#   2 host_kmod_and_userspace_build (3 amd64 .ko + kpi symbols + temp objdir cleaned + 2 rust bins)
#   3 guest_boot_atrium_nodebug
#   4 kldload_atrium_gpu_kmods
#   5 kldunload_atrium_gpu_kmods
#   6 game_mode_contention_dry_run_json
#   7 atrium_stutter_live_json
#   8 zero_kernel_panics
#   9 guest_teardown_clean
#  10 poweroff
#  11 cleanup
gate_begin game-mode-gpu-kmod-amd64-vm-check 11

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI_X86" ] || gate_abort "VAAHANA_UEFI_X86 missing: $VAAHANA_UEFI_X86"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] || gate_abort "ATRIUM-NODEBUG kernel missing: $KERNEL_BIN"
[ -f "$USER_SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$USER_SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "amd64 sysroot incomplete in $USER_SYSROOT"
[ -d "$ROOT/freebsd-src/usr/src/sys/rust" ] \
    || gate_abort "freebsd-kpi-rs missing in freebsd-src/usr/src/sys/rust"
[ -x "$LLVM_NM" ] && [ -x "$LLVM_STRIP" ] \
    || gate_abort "llvm-nm/llvm-strip missing under $LLVM_BIN"
command -v bindgen >/dev/null 2>&1 || gate_abort "bindgen missing"
command -v rust-lld >/dev/null 2>&1 || gate_abort "rust-lld missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] || gate_abort "disposable-vm-cleanup.py missing"

ok "prerequisites (vaahana x86-sys, uefi-x86, base.raw, ATRIUM-NODEBUG kernel, sysroot-amd64, rust-kpi, llvm, bindgen)"

WORK_DIR="$EVIDENCE_DIR/work"
KMOD_OUT="$EVIDENCE_DIR/kmods"
rm -rf "$WORK_DIR"
mkdir -p "$EVIDENCE_DIR" "$WORK_DIR" "$KMOD_OUT"

RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="gm-gpu-kmod-amd64-run-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/gm-gpu-kmod-amd64-stage-${RUN_ID}.tar"

cleanup_host() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" "$RUN_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
    if [ -d "$KMOD_TEMP_DIR" ] && [ ! -L "$KMOD_TEMP_DIR" ]; then
        rm -rf "$KMOD_TEMP_DIR"
    fi
}
trap cleanup_host EXIT INT TERM

if [ "$SKIP_BUILD" -eq 0 ]; then
    NCPU="$(sysctl -n hw.ncpu 2>/dev/null || echo 8)"
    if [ -d "$KMOD_TEMP_DIR" ] && [ ! -L "$KMOD_TEMP_DIR" ]; then
        rm -rf "$KMOD_TEMP_DIR"
    fi
    BUILD_ID="$(sh "$ROOT/atrium-gpu-amd/build-id.sh" 2>/dev/null || echo dev)"
    XLD_BIN="${XLD_BIN:-/opt/homebrew/opt/lld/bin/ld.lld}"
    [ -x "$XLD_BIN" ] || XLD_BIN="$(command -v ld.lld 2>/dev/null || true)"
    RUSTC_BIN="$(rustup which rustc)"
    RUSTFMT_BIN="$(rustup which rustfmt)"
    RUST_SRC_DIR="$(rustc --print sysroot)/lib/rustlib/src/rust"
    BINDGEN_BIN="$(command -v bindgen)"
    (cd "$ROOT/freebsd-src/usr/src" && \
        env MAKEOBJDIRPREFIX="$KOBJ_ROOT" \
        CC="$LLVM_BIN/clang" CXX="$LLVM_BIN/clang++" CPP="$LLVM_BIN/clang-cpp" \
        XAR="$LLVM_BIN/llvm-ar" XNM="$LLVM_BIN/llvm-nm" \
        XOBJCOPY="$LLVM_BIN/llvm-objcopy" XSIZE="$LLVM_BIN/llvm-size" \
        XSTRINGS="$LLVM_BIN/llvm-strings" XSTRIPBIN="$LLVM_BIN/llvm-strip" \
        XLD="$XLD_BIN" \
        BINDGEN="$BINDGEN_BIN" RUSTC="$RUSTC_BIN" RUSTFMT="$RUSTFMT_BIN" \
        RUST_LIB_SRC="$RUST_SRC_DIR" \
        python3 tools/build/make.py --cross-bindir="$LLVM_BIN" \
        TARGET=amd64 TARGET_ARCH=amd64 -j"$NCPU" \
        buildkernel KERNCONF=ATRIUM-NODEBUG -DKERNFAST -DWITHOUT_CLEAN \
        LOCAL_MODULES_DIR="$ROOT/atrium-gpu-amd" LOCAL_MODULES="base gpu display" \
        MODULES_OVERRIDE= ATRIUM_BUILD_ID="$BUILD_ID") \
        >"$EVIDENCE_DIR/kmod-build.log" 2>&1 \
        || { tail -n 40 "$EVIDENCE_DIR/kmod-build.log" >&2; gate_abort "amd64 gpu kmod build failed"; }

    for pair in \
        "base/atrium_gpu_amd_pci.ko" \
        "gpu/atrium_gpu_amd.ko" \
        "display/atrium_gpu_amd_display.ko"
    do
        src_ko="$KMOD_TEMP_DIR/$pair"
        [ -f "$src_ko" ] || gate_abort "missing built kmod: $src_ko"
        cp "$src_ko" "$KMOD_OUT/$(basename "$pair")"
    done
    if [ -d "$KMOD_TEMP_DIR" ] && [ ! -L "$KMOD_TEMP_DIR" ]; then
        rm -rf "$KMOD_TEMP_DIR"
    fi

    (cd "$ROOT/atrium-gpu-rs" && \
        cargo build --offline --release --target "$RUST_TARGET" --bin game_mode_contention) \
        || gate_abort "cross-build game_mode_contention ($RUST_TARGET) failed"
    (cd "$ROOT/atrium-inspect" && \
        cargo build --offline --release --target "$RUST_TARGET" --bin atrium-stutter) \
        || gate_abort "cross-build atrium-stutter ($RUST_TARGET) failed"
fi

for ko in atrium_gpu_amd_pci.ko atrium_gpu_amd.ko atrium_gpu_amd_display.ko; do
    [ -f "$KMOD_OUT/$ko" ] || gate_abort "staged kmod missing: $KMOD_OUT/$ko"
    file "$KMOD_OUT/$ko" | grep -q 'ELF 64-bit LSB relocatable, x86-64' \
        || gate_abort "unexpected ELF format for $ko"
done
"$LLVM_NM" "$KMOD_OUT/atrium_gpu_amd_pci.ko" | grep -q ' [tT] amd_si_power_lease_acquire$' \
    || gate_abort "atrium_gpu_amd_pci.ko missing amd_si_power_lease_acquire"
"$LLVM_NM" "$KMOD_OUT/atrium_gpu_amd.ko" | grep -q ' [tT] amd_rs_ioctl$' \
    || gate_abort "atrium_gpu_amd.ko missing amd_rs_ioctl"
"$LLVM_NM" "$KMOD_OUT/atrium_gpu_amd.ko" | grep -q ' [tT] amd_rs_power_lease_acquire$' \
    || gate_abort "atrium_gpu_amd.ko missing amd_rs_power_lease_acquire"
"$LLVM_NM" "$KMOD_OUT/atrium_gpu_amd_display.ko" | grep -q ' [tT] amd_disp_' \
    || gate_abort "atrium_gpu_amd_display.ko missing amd_disp_ symbols"
[ -x "$CONTENTION_BIN" ] || gate_abort "missing $CONTENTION_BIN"
[ -x "$STUTTER_BIN" ] || gate_abort "missing $STUTTER_BIN"
[ ! -e "$KMOD_TEMP_DIR" ] || gate_abort "temp kmod objdir still present: $KMOD_TEMP_DIR"

ok "host_kmod_and_userspace_build (3 amd64 .ko verified via llvm-nm, temp objdir cleaned, game_mode_contention + atrium-stutter ready)"

py_rc=0
python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI_X86" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$KERNEL_BIN" "$KMOD_OUT" "$CONTENTION_BIN" "$STUTTER_BIN" "$LLVM_STRIP" \
    "$EVIDENCE_DIR" "$WORK_DIR" "$RESULTS_FILE" "$VM_DIR" "$RUN_RAW_NAME" "$STAGE_TAR" <<'PY' || py_rc=$?
import fcntl
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from pathlib import Path

(
    ROOT_S, VAAHANA, UEFI_X86, BASE_RAW, LOCK_PATH,
    KERNEL_BIN_S, KMOD_OUT_S, CONTENTION_S, STUTTER_S, LLVM_STRIP,
    EVIDENCE_DIR_S, WORK_DIR_S, RESULTS_FILE_S, VM_DIR_S, RUN_RAW_NAME, STAGE_TAR_S,
) = sys.argv[1:17]

ROOT = Path(ROOT_S)
EVIDENCE_DIR = Path(EVIDENCE_DIR_S)
WORK = Path(WORK_DIR_S)
RESULTS_FILE = Path(RESULTS_FILE_S)
VM_DIR = Path(VM_DIR_S)
RUN_RAW = VM_DIR / RUN_RAW_NAME
STAGE_TAR = Path(STAGE_TAR_S)
KMOD_OUT = Path(KMOD_OUT_S)

GUEST_SCRIPT = r"""#!/bin/sh
set -u
D=/var/tmp/gm_gpu_amd64
RES="$D/guest_results.tsv"
rm -f "$RES"
rec() {
    printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"
    printf 'REC %s|%s|%s\n' "$1" "$2" "$3"
}

# 1. Verify booted into ATRIUM-NODEBUG amd64 with Laminar scheduler
UMACH="$(uname -m 2>/dev/null || echo ERR)"
KIDENT="$(uname -i 2>/dev/null || echo ERR)"
KVER="$(sysctl -n kern.version 2>/dev/null | tr '\n' ' ' || echo ERR)"
KFILE="$(sysctl -n kern.bootfile 2>/dev/null || echo ERR)"
KSCHED="$(sysctl -n kern.sched.name 2>/dev/null || echo ERR)"
if [ "$UMACH" = "amd64" ] && [ "$KIDENT" = "ATRIUM-NODEBUG" ] \
   && printf '%s' "$KVER" | grep -q 'ATRIUM-NODEBUG' \
   && printf '%s' "$KFILE" | grep -q 'kernel.gm_gpu' \
   && [ "$KSCHED" = "Laminar" ]; then
    rec "guest_boot_atrium_nodebug" 0 "uname -m=$UMACH uname -i=$KIDENT bootfile=$KFILE sched=$KSCHED"
else
    rec "guest_boot_atrium_nodebug" 1 "mach=$UMACH ident=$KIDENT file=$KFILE sched=$KSCHED ver=$KVER"
fi

# 2. Live kldload in dependency order: pci -> gpu -> display
LD_LOG="$D/kldload.log"
: > "$LD_LOG"
DMESG_BEFORE="$D/dmesg_before.log"
DMESG_AFTER="$D/dmesg_after.log"
dmesg > "$DMESG_BEFORE" 2>/dev/null || true

LD_OK=1
for m in atrium_gpu_amd_pci.ko atrium_gpu_amd.ko atrium_gpu_amd_display.ko; do
    if ! kldload "$D/$m" >> "$LD_LOG" 2>&1; then
        LD_OK=0
        printf 'FAILED_LOAD:%s\n' "$m" >> "$LD_LOG"
    fi
done
KLD_LOADED="$(kldstat 2>&1 || true)"
printf '%s\n' "$KLD_LOADED" > "$D/kldstat_loaded.log"
dmesg > "$DMESG_AFTER" 2>/dev/null || true

if [ "$LD_OK" -eq 1 ] \
   && printf '%s\n' "$KLD_LOADED" | grep -q 'atrium_gpu_amd_pci.ko' \
   && printf '%s\n' "$KLD_LOADED" | grep -q 'atrium_gpu_amd.ko' \
   && printf '%s\n' "$KLD_LOADED" | grep -q 'atrium_gpu_amd_display.ko' \
   && ! grep -qiE 'link_elf|undefined reference|missing symbol|KLD .* depends' "$DMESG_AFTER" "$LD_LOG" 2>/dev/null; then
    rec "kldload_atrium_gpu_kmods" 0 "all 3 amd64 GPU kmods loaded cleanly via kldload and verified via kldstat"
else
    rec "kldload_atrium_gpu_kmods" 1 "ld_ok=$LD_OK log=$(tr '\n' ' ' < "$LD_LOG") kldstat=$(printf '%s' "$KLD_LOADED" | grep atrium_gpu_amd | tr '\n' ' ')"
fi

# 3. Reverse-order kldunload: display -> gpu -> pci
ULD_LOG="$D/kldunload.log"
: > "$ULD_LOG"
ULD_OK=1
for m in atrium_gpu_amd_display.ko atrium_gpu_amd.ko atrium_gpu_amd_pci.ko; do
    if ! kldunload "$m" >> "$ULD_LOG" 2>&1; then
        ULD_OK=0
        printf 'FAILED_UNLOAD:%s\n' "$m" >> "$ULD_LOG"
    fi
done
KLD_AFTER="$(kldstat 2>&1 || true)"
printf '%s\n' "$KLD_AFTER" > "$D/kldstat_unloaded.log"
REM_GPU="$(printf '%s\n' "$KLD_AFTER" | grep 'atrium_gpu_amd' || true)"
if [ "$ULD_OK" -eq 1 ] && [ -z "$REM_GPU" ]; then
    rec "kldunload_atrium_gpu_kmods" 0 "clean reverse-order kldunload (display -> gpu -> pci); kldstat empty"
else
    rec "kldunload_atrium_gpu_kmods" 1 "uld_ok=$ULD_OK rem=[$REM_GPU] log=$(tr '\n' ' ' < "$ULD_LOG")"
fi

# 4. Run x86_64-unknown-freebsd game_mode_contention --dry-run --json
chmod 0755 "$D/game_mode_contention" "$D/atrium-stutter"
CONT_OUT="$D/contention.json"
CONT_ERR="$D/contention.err"
CONT_RC=0
"$D/game_mode_contention" --dry-run --json >"$CONT_OUT" 2>"$CONT_ERR" || CONT_RC=$?
printf 'CONT_RC=%d\n' "$CONT_RC"
printf 'CONT_JSON_BEGIN\n%s\nCONT_JSON_END\n' "$(cat "$CONT_OUT" 2>/dev/null || true)"
printf 'CONT_ERR:%s\n' "$(tr '\n' ' ' < "$CONT_ERR" 2>/dev/null || true)"

# 5. Query live FreeBSD 16 amd64 pressure/power sysctls + run atrium-stutter --live --json
PSI_AVG="$(sysctl -n kern.pressure.memory.avg10 2>/dev/null || echo ERR)"
PSI_FULL="$(sysctl -n kern.pressure.memory.full_avg10 2>/dev/null || echo ERR)"
PSI_NST="$(sysctl -n kern.pressure.memory.nstalled 2>/dev/null || echo ERR)"
PPOL="$(sysctl -n kern.sched.effective_power_policy 2>/dev/null || echo ERR)"
printf 'SYSCTL_PSI avg10=%s full_avg10=%s nstalled=%s effective_power_policy=%s\n' \
    "$PSI_AVG" "$PSI_FULL" "$PSI_NST" "$PPOL"

STUT_OUT="$D/stutter.json"
STUT_ERR="$D/stutter.err"
STUT_RC=0
"$D/atrium-stutter" --live --json >"$STUT_OUT" 2>"$STUT_ERR" || STUT_RC=$?
printf 'STUT_RC=%d\n' "$STUT_RC"
printf 'STUT_JSON_BEGIN\n%s\nSTUT_JSON_END\n' "$(cat "$STUT_OUT" 2>/dev/null || true)"
printf 'STUT_ERR:%s\n' "$(tr '\n' ' ' < "$STUT_ERR" 2>/dev/null || true)"

# 6. Zero panics / fatal traps / KASSERT / link_elf errors in dmesg
DMESG_FINAL="$D/dmesg_final.log"
dmesg > "$DMESG_FINAL" 2>/dev/null || true
PANICS="$(grep -iE 'panic:|fatal trap|kassert|witness_warn|link_elf|cannot load|symbol .* not found' "$DMESG_FINAL" 2>/dev/null | head -n 5 | tr '\n' ';' || true)"
if [ -z "$PANICS" ]; then
    rec "zero_kernel_panics" 0 "dmesg clean (0 panics, traps, KASSERTs, WITNESS or symbol errors)"
else
    rec "zero_kernel_panics" 1 "dmesg hit: $PANICS"
fi

# 7. Guest teardown
rm -rf "$D"
rm -f /boot/nextboot.conf
rec "guest_teardown_clean" 0 "removed /var/tmp/gm_gpu_amd64 and /boot/nextboot.conf"

printf '%s\n' '---RESULTS_BEGIN---'
cat "$RES" 2>/dev/null || true
printf '%s\n' '---RESULTS_END---'
"""

# Note: $RES was inside $D, so keep RESULTS outside $D or print before rm -rf $D.
GUEST_SCRIPT = GUEST_SCRIPT.replace('rm -rf "$D"\nrm -f /boot/nextboot.conf\nrec "guest_teardown_clean" 0 "removed /var/tmp/gm_gpu_amd64 and /boot/nextboot.conf"\n\nprintf \'%s\\n\' \'---RESULTS_BEGIN---\'\ncat "$RES" 2>/dev/null || true\nprintf \'%s\\n\' \'---RESULTS_END---\'',
"""rm -f "$D/atrium_gpu_amd_pci.ko" "$D/atrium_gpu_amd.ko" "$D/atrium_gpu_amd_display.ko" "$D/game_mode_contention" "$D/atrium-stutter"
rm -f /boot/nextboot.conf
rec "guest_teardown_clean" 0 "cleaned staged kmods, binaries, and /boot/nextboot.conf"

printf '%s\\n' '---RESULTS_BEGIN---'
cat "$RES" 2>/dev/null || true
printf '%s\\n' '---RESULTS_END---'
rm -rf "$D"
""")

with tempfile.TemporaryDirectory(prefix="gm-gpu-kmod-stage-") as td:
    tdp = Path(td)
    stage_files = [
        ("kernel", Path(KERNEL_BIN_S), False),
        ("atrium_gpu_amd_pci.ko", KMOD_OUT / "atrium_gpu_amd_pci.ko", False),
        ("atrium_gpu_amd.ko", KMOD_OUT / "atrium_gpu_amd.ko", False),
        ("atrium_gpu_amd_display.ko", KMOD_OUT / "atrium_gpu_amd_display.ko", False),
        ("game_mode_contention", Path(CONTENTION_S), True),
        ("atrium-stutter", Path(STUTTER_S), True),
    ]
    with tarfile.open(STAGE_TAR, "w") as tf:
        for arcname, src_path, do_strip in stage_files:
            dst = tdp / arcname
            shutil.copy2(src_path, dst)
            if do_strip:
                subprocess.run([LLVM_STRIP, "--strip-debug", str(dst)], check=True)
            tf.add(dst, arcname=arcname)
        drv = tdp / "run-gpu-kmod-amd64.sh"
        drv.write_text(GUEST_SCRIPT)
        drv.chmod(0o755)
        tf.add(drv, arcname="run-gpu-kmod-amd64.sh")

sz = STAGE_TAR.stat().st_size
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)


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


def send_cmd(proc, reader, cmd, marker, timeout_s=240):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i + 16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")


def extract_block(text, begin_tag, end_tag):
    m = re.search(re.escape(begin_tag) + r"\r?\n(.*?)\r?\n" + re.escape(end_tag), text, re.S)
    return m.group(1).strip() if m else ""


lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
rows = []
boot1_rc = -1
boot2_rc = -1

try:
    if platform.system() == "Darwin":
        subprocess.run(["cp", "-c", BASE_RAW, str(RUN_RAW)], check=True)
    else:
        subprocess.run(["cp", "--reflink=auto", "--sparse=always", BASE_RAW, str(RUN_RAW)], check=True)

    vmm_cmd = [VAAHANA, "x86-sys"]
    if platform.system() == "Linux" and platform.machine() == "x86_64":
        vmm_cmd += ["--accel", os.environ.get("VAAHANA_ACCEL", "auto")]
    vmm_cmd += [
        "--firmware", UEFI_X86,
        "--pci",
        "--smp", "2",
        "--mem", "2G",
        "--serial", "stdio",
        "--net", "--net-restrict",
        "--disk", str(RUN_RAW),
        "--disk", f"{STAGE_TAR},ro",
    ]

    # Boot 1: stage ATRIUM-NODEBUG kernel + Laminar tunable + nextboot
    with open(EVIDENCE_DIR / "boot1-serial.log", "wb") as logf1:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1)
        _, p = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"(?:root@.*#|\n# )", 90, start_pos=p)

        prep_cmd = (
            "mkdir -p /var/tmp/gm_gpu_amd64 /boot/kernel.gm_gpu && "
            "tar xf /dev/vtbd1 -C /var/tmp/gm_gpu_amd64 && "
            "cp /var/tmp/gm_gpu_amd64/kernel /boot/kernel.gm_gpu/kernel && "
            "chmod 555 /boot/kernel.gm_gpu/kernel && "
            "({ grep -v '^kern\\.sched\\.name=' /boot/loader.conf 2>/dev/null || true; "
            "printf 'kern.sched.name=\"Laminar\"\\n'; } > /tmp/lc.gm && mv /tmp/lc.gm /boot/loader.conf) && "
            "nextboot -k kernel.gm_gpu && echo STAGE_OK"
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 240)
        (EVIDENCE_DIR / "boot1-prep.log").write_text(prep_out)
        if not re.search(r"^STAGE_OK\r?$", prep_out, re.M):
            raise RuntimeError(f"boot1 staging failed:\n{prep_out}")

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        boot1_rc = proc.wait(timeout=180)
        if boot1_rc != 0:
            raise RuntimeError(f"boot1 shutdown -p now exited with {boot1_rc}")
        proc = None

    # Boot 2: run live kmod + userspace checks under ATRIUM-NODEBUG amd64
    with open(EVIDENCE_DIR / "boot2-serial.log", "wb") as logf2:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf2)
        _, p2 = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"(?:root@.*#|\n# )", 90, start_pos=p2)

        run_out = send_cmd(proc, reader, "sh /var/tmp/gm_gpu_amd64/run-gpu-kmod-amd64.sh", "RUN", 300)
        (EVIDENCE_DIR / "boot2-guest.log").write_text(run_out)

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        boot2_rc = proc.wait(timeout=180)
        proc = None

    # Parse direct guest REC rows
    in_res = False
    for line in run_out.splitlines():
        s = line.strip()
        if s == "---RESULTS_BEGIN---":
            in_res = True
            continue
        if s == "---RESULTS_END---":
            in_res = False
            continue
        if in_res and "|" in s:
            parts = s.split("|", 2)
            if len(parts) == 3:
                rows.append((parts[0], int(parts[1]), parts[2]))

    # Validate game_mode_contention --dry-run --json on host
    cont_m = re.search(r"^CONT_RC=(\d+)\r?$", run_out, re.M)
    cont_rc = int(cont_m.group(1)) if cont_m else -1
    cont_json_raw = extract_block(run_out, "CONT_JSON_BEGIN", "CONT_JSON_END")
    try:
        cont_obj = json.loads(cont_json_raw)
        if (
            cont_rc == 0
            and cont_obj.get("dry_run") is True
            and cont_obj.get("passed") is True
            and len(cont_obj.get("arms", [])) >= 2
            and len(cont_obj.get("checks", [])) >= 3
        ):
            rows.append((
                "game_mode_contention_dry_run_json",
                0,
                f"rc=0 dry_run=true passed=true arms={len(cont_obj['arms'])} checks={len(cont_obj['checks'])}",
            ))
        else:
            rows.append((
                "game_mode_contention_dry_run_json",
                1,
                f"rc={cont_rc} obj={cont_json_raw[:240]}",
            ))
    except Exception as exc:
        rows.append(("game_mode_contention_dry_run_json", 1, f"rc={cont_rc} json error={exc}: {cont_json_raw[:200]}"))

    # Validate live sysctls + atrium-stutter --live --json on host
    sysctl_m = re.search(
        r"^SYSCTL_PSI avg10=([^\s]+) full_avg10=([^\s]+) nstalled=([^\s]+) effective_power_policy=([^\s\r]+)",
        run_out,
        re.M,
    )
    stut_m = re.search(r"^STUT_RC=(\d+)\r?$", run_out, re.M)
    stut_rc = int(stut_m.group(1)) if stut_m else -1
    stut_json_raw = extract_block(run_out, "STUT_JSON_BEGIN", "STUT_JSON_END")
    try:
        stut_obj = json.loads(stut_json_raw)
        if not sysctl_m:
            raise ValueError("SYSCTL_PSI line missing")
        psi_avg, psi_full, psi_nst, ppol_s = sysctl_m.groups()
        for val in (psi_avg, psi_full, psi_nst, ppol_s):
            int(val)
        lam = stut_obj.get("laminar", {})
        mem = stut_obj.get("memory", {})
        if (
            stut_rc == 0
            and "class" in stut_obj
            and "effective_power_policy" in lam
            and str(lam["effective_power_policy"]) == ppol_s
            and "some_avg10_bp" in mem
            and "nstalled" in mem
        ):
            rows.append((
                "atrium_stutter_live_json",
                0,
                f"rc=0 class={stut_obj['class']} effective_power_policy={ppol_s} psi_avg10={psi_avg} psi_full10={psi_full} nstalled={psi_nst}",
            ))
        else:
            rows.append((
                "atrium_stutter_live_json",
                1,
                f"rc={stut_rc} sysctl=({psi_avg},{psi_full},{psi_nst},{ppol_s}) json={stut_json_raw[:240]}",
            ))
    except Exception as exc:
        rows.append(("atrium_stutter_live_json", 1, f"rc={stut_rc} error={exc}: {stut_json_raw[:200]}"))

    if boot1_rc == 0 and boot2_rc == 0:
        rows.append(("poweroff", 0, "ACPI S5 clean poweroff on boot1 and boot2 (rc=0,0)"))
    else:
        rows.append(("poweroff", 1, f"unexpected ACPI exit boot1={boot1_rc} boot2={boot2_rc}"))

finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    subprocess.run(
        ["python3", str(ROOT / "scripts/disposable-vm-cleanup.py"), str(VM_DIR), RUN_RAW.name],
        check=False,
    )
    if STAGE_TAR.exists():
        STAGE_TAR.unlink()
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

leftovers = sorted(p.name for p in VM_DIR.glob("gm-gpu-kmod-amd64-*"))
if not leftovers:
    rows.append(("cleanup", 0, "disposable clone and stage tar deleted; 0 gm-gpu-kmod-amd64-* leftovers"))
else:
    rows.append(("cleanup", 1, f"leftover VM artifacts: {leftovers}"))

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"CHECK\t{name}\t{rc}\t{summary}\n")

sys.exit(0 if rows and all(rc == 0 for _, rc, _ in rows) else 1)
PY

if [ -f "$RESULTS_FILE" ]; then
    while IFS="$(printf '\t')" read -r tag name rc summary; do
        [ "$tag" = "CHECK" ] || continue
        if [ "$rc" -eq 0 ]; then
            ok "$name: $summary"
        else
            bad "$name (rc=$rc): $summary"
        fi
    done < "$RESULTS_FILE"
else
    bad "guest_results_missing: $RESULTS_FILE not produced (python rc=$py_rc)"
fi

if [ "$py_rc" -ne 0 ] && [ "$GATE_FAILS" -eq 0 ]; then
    bad "harness exited non-zero (rc=$py_rc)"
fi

gate_end
