#!/bin/sh
# bootless-update-amd64-vm-check.sh: Swarm 2 End-to-End Vaahana amd64 VM gate
# for Atrium Kernel Live Patching (KLP) + in-kernel ECDSA P-256 verifier
# (`atrium_ksig.ko`) + host builder (`atrium-klp`) + guest CLI (`klpctl`).
#
# Usage:
#   sh scripts/bootless-update-amd64-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN      default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI_X86 default: $HOME/src/vaahana/guest/uefi/vaahana-uefi-x86.fd
#   BASE_RAW         default: $HOME/atrium-vm/vaahana-amd64/base.raw
#   KLP_OBJ_ROOT     default: $HOME/atrium-vm/klp-obj-amd64
#   ATRIUM_KLP_BIN   default: <repo>/atrium-klp/target/release/atrium-klp
#   KLPCTL_BIN       default: <repo>/atrium-klp/target/x86_64-unknown-freebsd/release/klpctl
#   ATRIUM_KSIG_KO   default: $HOME/atrium-vm/klp-obj-amd64/atrium_ksig.ko
#   MKFS_TESSERA     default: <repo>/atrium-tessera/rs/target/x86_64-unknown-freebsd/release/mkfs-tessera
#   TESSERA_CORE_LIB default: <repo>/atrium-tessera/core/build-cross-rs-amd64
#   USER_SYSROOT     default: <repo>/sysroot-amd64
#   VAAHANA_LOCK     default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR     default: <repo>/scratch/bootless-update-w2-gate/amd64
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,23p' "$0"
            exit 0
            ;;
        *)
            printf 'bootless-update-amd64-vm-check: unknown argument: %s\n' "$1" >&2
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
KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/atrium-vm/klp-obj-amd64}"
KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/sys/ATRIUM-NODEBUG}"
KLP_TESSERA_OBJ="${KLP_TESSERA_OBJ:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-tessera/kmod}"
KLP_SYSROOT="${KLP_SYSROOT:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/tmp}"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot-amd64}"

ATRIUM_KLP_BIN="${ATRIUM_KLP_BIN:-$ROOT/atrium-klp/target/release/atrium-klp}"
KLPCTL_BIN="${KLPCTL_BIN:-$ROOT/atrium-klp/target/$RUST_TARGET/release/klpctl}"
ATRIUM_KSIG_KO="${ATRIUM_KSIG_KO:-$KLP_OBJ_ROOT/atrium_ksig.ko}"
MKFS_TESSERA="${MKFS_TESSERA:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera}"
TESSERA_CORE_LIB="${TESSERA_CORE_LIB:-$ROOT/atrium-tessera/core/build-cross-rs-amd64}"
CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/bootless-update-w2-gate/amd64}"

KERNEL_BIN="$KLP_KERNEL_OBJ/kernel"
KERNEL_FULL="$KLP_KERNEL_OBJ/kernel.full"
TESSERA_KO="$KLP_TESSERA_OBJ/tessera_fs.ko"
TESSERA_FULL="$KLP_TESSERA_OBJ/tessera_fs.ko.full"

# 35 checks total:
#   1 prereqs
#   + 3 host (fixtures build, DWARF ABI reject, klp_* denylist reject)
#   + 6 boot/verifier (kernel/uname-m, klp.enabled, require_sig, verifier_registered, /dev/klp perms, klpctl status)
#   + 8 kernel patch (baseline arch, 3x apply+revert cycles, 4-thread stress)
#   + 5 tessera live patch (mount+io, pre-apply counter, patch apply, positive control climb, revert+freeze)
#   + 9 runtime negatives (8 failure modes + state unchanged)
#   + 1 non-interference + 1 ACPI poweroff + 1 disposable cleanup
gate_begin bootless-update-amd64-vm-check 35

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI_X86" ] || gate_abort "VAAHANA_UEFI_X86 missing: $VAAHANA_UEFI_X86"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] && [ -f "$KERNEL_FULL" ] \
    || gate_abort "ATRIUM-NODEBUG kernel/kernel.full missing under $KLP_KERNEL_OBJ"
[ -f "$TESSERA_KO" ] && [ -f "$TESSERA_FULL" ] \
    || gate_abort "tessera_fs.ko/tessera_fs.ko.full missing under $KLP_TESSERA_OBJ"
[ -f "$ATRIUM_KSIG_KO" ] || gate_abort "atrium_ksig.ko missing: $ATRIUM_KSIG_KO"
[ -f "$USER_SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$USER_SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $USER_SYSROOT"
[ -x "$CLANG" ] && [ -x "$LLVM_STRIP" ] || gate_abort "clang/llvm-strip missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] || gate_abort "disposable-vm-cleanup.py missing"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --bin atrium-klp) \
        || gate_abort "host build atrium-klp failed"
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --target "$RUST_TARGET" --bin klpctl) \
        || gate_abort "cross-build klpctl ($RUST_TARGET) failed"
    [ -f "$TESSERA_CORE_LIB/libtessera_core.a" ] \
        || gate_abort "TESSERA_CORE_LIB/libtessera_core.a missing: $TESSERA_CORE_LIB"
    (cd "$ROOT/atrium-tessera/rs" && TESSERA_CORE_LIB="$TESSERA_CORE_LIB" \
        cargo build --offline --release --target "$RUST_TARGET" -p tessera-tools --bin mkfs-tessera) \
        || gate_abort "cross-build mkfs-tessera ($RUST_TARGET) failed"
fi

[ -x "$ATRIUM_KLP_BIN" ] || gate_abort "atrium-klp binary missing: $ATRIUM_KLP_BIN"
[ -x "$KLPCTL_BIN" ] || gate_abort "klpctl binary missing: $KLPCTL_BIN"
[ -x "$MKFS_TESSERA" ] || gate_abort "mkfs-tessera binary missing: $MKFS_TESSERA"
ok "prerequisites (amd64, vaahana x86-sys, uefi-x86, base.raw, klp-obj-amd64, atrium-klp, klpctl, atrium_ksig.ko, mkfs-tessera, clang, llvm-strip)"

WORK_DIR="$EVIDENCE_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$EVIDENCE_DIR" "$WORK_DIR"

RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="klp-amd64-gate-run-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/klp-amd64-gate-stage-${RUN_ID}.tar"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" "$RUN_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI_X86" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$KLP_KERNEL_OBJ" "$KLP_TESSERA_OBJ" "$KLP_SYSROOT" "$USER_SYSROOT" \
    "$ATRIUM_KLP_BIN" "$KLPCTL_BIN" "$ATRIUM_KSIG_KO" "$MKFS_TESSERA" \
    "$CLANG" "$LLVM_STRIP" "$EVIDENCE_DIR" "$WORK_DIR" "$RESULTS_FILE" \
    "$VM_DIR" "$RUN_RAW_NAME" "$STAGE_TAR" <<'PY' || py_rc=$?
import base64
import fcntl
import hashlib
import os
import platform
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import threading
import time
from pathlib import Path

(
    ROOT_S, VAAHANA, UEFI_X86, BASE_RAW, LOCK_PATH,
    KLP_KERNEL_OBJ_S, KLP_TESSERA_OBJ_S, KLP_SYSROOT, USER_SYSROOT,
    ATRIUM_KLP, KLPCTL, ATRIUM_KSIG_KO, MKFS_TESSERA,
    CLANG, LLVM_STRIP, EVIDENCE_DIR_S, WORK_DIR_S, RESULTS_FILE_S,
    VM_DIR_S, RUN_RAW_NAME, STAGE_TAR_S,
) = sys.argv[1:22]

ROOT = Path(ROOT_S)
SRC = ROOT / "freebsd-src/usr/src"
KOBJ = Path(KLP_KERNEL_OBJ_S)
TOBJ = Path(KLP_TESSERA_OBJ_S)
KERNEL_BIN = KOBJ / "kernel"
KERNEL_FULL = KOBJ / "kernel.full"
TESSERA_KO = TOBJ / "tessera_fs.ko"
TESSERA_FULL = TOBJ / "tessera_fs.ko.full"
EVIDENCE_DIR = Path(EVIDENCE_DIR_S)
WORK = Path(WORK_DIR_S)
RESULTS_FILE = Path(RESULTS_FILE_S)
VM_DIR = Path(VM_DIR_S)
RUN_RAW = VM_DIR / RUN_RAW_NAME
STAGE_TAR = Path(STAGE_TAR_S)
SERIAL_LOG = EVIDENCE_DIR / "vaahana-klp-amd64-serial.log"

rows = []


def add_row(name, rc, summary):
    rows.append((name, rc, summary))


def run_host(cmd, cwd=None, check=True):
    res = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True)
    if check and res.returncode != 0:
        raise RuntimeError(
            f"command failed (rc={res.returncode}): {' '.join(map(str, cmd))}\n"
            f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    return res


# ---------------------------------------------------------------------------
# 1. Generate ephemeral P-256 keys & build real host + negative amd64 fixtures
# ---------------------------------------------------------------------------
keys_dir = WORK / "keys"
keys_dir.mkdir(parents=True)
boot_priv = keys_dir / "boot_priv.pem"
boot_pub = keys_dir / "boot_pub.pem"
wrong_priv = keys_dir / "wrong_priv.pem"
wrong_pub = keys_dir / "wrong_pub.pem"

run_host(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", str(boot_priv)])
run_host(["openssl", "pkey", "-in", str(boot_priv), "-pubout", "-out", str(boot_pub)])
run_host(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", str(wrong_priv)])
run_host(["openssl", "pkey", "-in", str(wrong_priv), "-pubout", "-out", str(wrong_pub)])

spki_der = subprocess.check_output(["openssl", "pkey", "-pubin", "-in", str(boot_pub), "-outform", "DER"])
boot_key_id = hashlib.sha256(spki_der).hexdigest()
uncomp_der = subprocess.check_output(
    ["openssl", "ec", "-pubin", "-in", str(boot_pub), "-conv_form", "uncompressed", "-outform", "DER"],
    stderr=subprocess.DEVNULL,
)
sec1_uncomp = uncomp_der[-65:]
assert len(sec1_uncomp) == 65 and sec1_uncomp[0] == 0x04, "unexpected SPKI DER layout for P-256"
boot_keys_tunable = f"{boot_key_id}:{sec1_uncomp.hex()}"
(WORK / "boot_keys_tunable.txt").write_text(boot_keys_tunable + "\n")

kern_base_dir = WORK / "kern_base"
kern_patch_dir = WORK / "kern_patch"
tess_base_dir = WORK / "tess_base"
tess_patch_dir = WORK / "tess_patch"
stage_dir = WORK / "stage"
for d in (kern_base_dir, kern_patch_dir, tess_base_dir, tess_patch_dir, stage_dir):
    d.mkdir(parents=True)

kern_flags = [
    CLANG, "-target", "x86_64-unknown-freebsd16.0",
    f"--sysroot={KLP_SYSROOT}", f"-B{KLP_SYSROOT}/usr/bin",
    "-c", "-O2", "-pipe", "-fno-strict-aliasing", "-g", "-nostdinc",
    f"-I{KOBJ}", f"-I{SRC}/sys", f"-I{SRC}/sys/contrib/ck/include",
    f"-I{SRC}/sys/contrib/libfdt",
    "-D_KERNEL", "-DHAVE_KERNEL_OPTION_HEADERS", "-include", f"{KOBJ}/opt_global.h",
    "-fno-common", "-fno-omit-frame-pointer", "-mno-omit-leaf-frame-pointer",
    f"-fdebug-prefix-map=./machine={SRC}/sys/amd64/include",
    f"-fdebug-prefix-map=./x86={SRC}/sys/x86/include",
    f"-fdebug-prefix-map=./i386={SRC}/sys/i386/include",
    "-mcmodel=kernel", "-mno-red-zone", "-mno-mmx", "-mno-sse", "-msoft-float",
    "-fno-asynchronous-unwind-tables", "-fpatchable-function-entry=5,0",
    "-ffreestanding", "-fwrapv", "-fstack-protector-strong",
    "-ftrivial-auto-var-init=zero", "-DKERN_INIT_ALL", "-gdwarf-4",
    "-ffunction-sections", "-fdata-sections",
    "-mno-aes", "-mno-avx",
    "-Wall", "-Wstrict-prototypes", "-Wmissing-prototypes", "-Wpointer-arith",
    "-Wcast-qual", "-Wundef", "-Wno-pointer-sign", "-D__printf__=__freebsd_kprintf__",
    "-Wmissing-include-dirs", "-fdiagnostics-show-option", "-Wno-unknown-pragmas",
    "-Wswitch", "-Wno-error=tautological-compare", "-Wno-error=empty-body",
    "-Wno-error=parentheses-equality", "-Wno-error=unused-function",
    "-Wno-error=pointer-sign", "-Wno-error=shift-negative-value",
    "-Wno-address-of-packed-member", "-Wno-format-zero-length", "-std=gnu17", "-Werror",
]

# Kernel baseline + patched kern_mib.c (all edits strictly in WORK)
kmib_orig = (SRC / "sys/kern/kern_mib.c").read_text()
old_kmib = """\tsupported_archs =
#ifdef COMPAT_FREEBSD32
\t    compat_freebsd_32bit ? MACHINE_ARCH " " MACHINE_ARCH32 :
#endif
\t    MACHINE_ARCH;"""
new_kmib = """\tsupported_archs =
#ifdef COMPAT_FREEBSD32
\t    compat_freebsd_32bit ? MACHINE_ARCH " " MACHINE_ARCH32 :
#endif
\t    MACHINE_ARCH " klp_v1";"""
assert old_kmib in kmib_orig
(kern_base_dir / "kern_mib.c").write_text(kmib_orig)
(kern_patch_dir / "kern_mib.c").write_text(kmib_orig.replace(old_kmib, new_kmib, 1))

run_host(kern_flags + [f"-ffile-prefix-map={kern_base_dir}=ksrc", str(kern_base_dir / "kern_mib.c"), "-o", str(kern_base_dir / "kern_mib.o")], cwd=KOBJ)
run_host(kern_flags + [f"-ffile-prefix-map={kern_patch_dir}=ksrc", str(kern_patch_dir / "kern_mib.c"), "-o", str(kern_patch_dir / "kern_mib.o")], cwd=KOBJ)

kern_klp = stage_dir / "kern_fix.klp.ko"
res = run_host([
    ATRIUM_KLP, "build",
    "--base-dir", str(kern_base_dir),
    "--patched-dir", str(kern_patch_dir),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--name", "kern-mib-v1",
    "--output", str(kern_klp),
])
(EVIDENCE_DIR / "kern_fix_build.log").write_text(
    res.stdout + run_host([ATRIUM_KLP, "inspect", str(kern_klp)]).stdout
)

for ep in range(1, 4):
    sig_p = stage_dir / f"kern_fix_e{ep}.sig"
    run_host([
        ATRIUM_KLP, "sign",
        "--patch", str(kern_klp),
        "--target-elf", str(KERNEL_FULL),
        "--target-name", "kernel",
        "--key", str(boot_priv),
        "--epoch", str(ep),
        "--kind", "klp",
        "--output", str(sig_p),
    ])
run_host([
    ATRIUM_KLP, "verify",
    "--patch", str(kern_klp),
    "--sig", str(stage_dir / "kern_fix_e1.sig"),
    "--pubkey", str(boot_pub),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--min-epoch", "0",
])

# Tessera baseline + patched tessera_fs.c (preserving line numbers + __FILE__ map)
tfs_orig = (ROOT / "atrium-tessera/kmod/tessera_fs.c").read_text()
old_tfs = "static int\ntessera_vop_close(struct vop_close_args *ap)\n{ (void)ap; return (0); }"
new_tfs = "static int\ntessera_vop_close(struct vop_close_args *ap)\n{ (void)ap; __atomic_fetch_add(&tessera_stat_vnode_blob_refused, 1UL, __ATOMIC_RELAXED); return (0); }"
assert old_tfs in tfs_orig
(tess_base_dir / "tessera_fs.c").write_text(tfs_orig)
(tess_patch_dir / "tessera_fs.c").write_text(tfs_orig.replace(old_tfs, new_tfs, 1))

kmod_flags = [
    CLANG, "-target", "x86_64-unknown-freebsd16.0",
    f"--sysroot={KLP_SYSROOT}", f"-B{KLP_SYSROOT}/usr/bin",
    "-c", "-O2", "-pipe", "-fno-common", "-fno-strict-aliasing", "-g", "-gdwarf-4", "-nostdinc",
    f"-I{ROOT}/atrium-tessera/kmod",
    f"-I{ROOT}/atrium-tessera/core/include", f"-I{ROOT}/atrium-tessera/core/src",
    f"-I{TOBJ}", f"-I{SRC}/sys", f"-I{SRC}/sys/contrib/ck/include", f"-I{KOBJ}",
    "-DTESSERA_KERNEL=1", "-DTESSERA_RUST_DECODE", "-DBLAKE3_USE_X86=1",
    "-D_KERNEL", "-DKLD_MODULE", "-DKLD_TIED", "-DHAVE_KERNEL_OPTION_HEADERS",
    "-include", f"{KOBJ}/opt_global.h",
    "-fno-omit-frame-pointer", "-mno-omit-leaf-frame-pointer",
    f"-fdebug-prefix-map=./machine={SRC}/sys/amd64/include",
    f"-fdebug-prefix-map=./x86={SRC}/sys/x86/include",
    f"-fdebug-prefix-map=./i386={SRC}/sys/i386/include",
    "-mcmodel=kernel", "-mno-red-zone", "-mno-mmx", "-mno-sse", "-msoft-float",
    "-fno-asynchronous-unwind-tables", "-ffreestanding", "-fwrapv", "-fstack-protector-strong",
    "-ffunction-sections", "-fdata-sections",
    "-fpatchable-function-entry=5,0",
    "-mno-aes", "-mno-avx",
    "-Wall", "-Wstrict-prototypes", "-Wmissing-prototypes", "-Wpointer-arith",
    "-Wcast-qual", "-Wundef", "-Wno-pointer-sign", "-D__printf__=__freebsd_kprintf__",
    "-Wmissing-include-dirs", "-fdiagnostics-show-option", "-Wno-unknown-pragmas",
    "-Wswitch", "-Wno-error=tautological-compare", "-Wno-error=empty-body",
    "-Wno-error=parentheses-equality", "-Wno-error=unused-function",
    "-Wno-error=pointer-sign", "-Wno-error=shift-negative-value",
    "-Wno-address-of-packed-member", "-Wno-format-zero-length", "-std=gnu17", "-Werror",
]

run_host(kmod_flags + [f"-ffile-prefix-map={tess_base_dir}=tess_src", str(tess_base_dir / "tessera_fs.c"), "-o", str(tess_base_dir / "tessera_fs.o")], cwd=TOBJ)
run_host(kmod_flags + [f"-ffile-prefix-map={tess_patch_dir}=tess_src", str(tess_patch_dir / "tessera_fs.c"), "-o", str(tess_patch_dir / "tessera_fs.o")], cwd=TOBJ)

tess_klp = stage_dir / "tess_fix.klp.ko"
res_t = run_host([
    ATRIUM_KLP, "build",
    "--base-dir", str(tess_base_dir),
    "--patched-dir", str(tess_patch_dir),
    "--target-elf", str(TESSERA_FULL),
    "--target-name", "tessera_fs.ko",
    "--name", "tessera-vop-close-v1",
    "--output", str(tess_klp),
])
(EVIDENCE_DIR / "tess_fix_build.log").write_text(
    res_t.stdout + run_host([ATRIUM_KLP, "inspect", str(tess_klp)]).stdout
)
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(tess_klp),
    "--target-elf", str(TESSERA_FULL),
    "--target-name", "tessera_fs.ko",
    "--key", str(boot_priv),
    "--epoch", "6",
    "--kind", "klp",
    "--output", str(stage_dir / "tess_fix_e6.sig"),
])

# Build 4-thread concurrent stress tool (`klp-stress`) for x86_64-unknown-freebsd
stress_c = WORK / "klp_stress.c"
stress_c.write_text(r"""
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/sysctl.h>
#include <unistd.h>

static const char *g_base;
static const char *g_patch;
static atomic_int g_stop = 0;
static atomic_int g_want = 0; /* 0=idle, 1=patch, 2=base */
static atomic_uint_fast64_t g_total[4];
static atomic_uint_fast64_t g_hits[4];
static atomic_uint_fast64_t g_bad = 0;

static void *worker(void *arg) {
    int tid = (int)(intptr_t)arg;
    char buf[128];
    while (!atomic_load_explicit(&g_stop, memory_order_relaxed)) {
        size_t len = sizeof(buf) - 1;
        if (sysctlbyname("kern.supported_archs", buf, &len, NULL, 0) != 0) {
            atomic_fetch_add_explicit(&g_bad, 1, memory_order_relaxed);
            continue;
        }
        buf[len] = '\0';
        int is_base = (strcmp(buf, g_base) == 0);
        int is_patch = (strcmp(buf, g_patch) == 0);
        if (!is_base && !is_patch) {
            atomic_fetch_add_explicit(&g_bad, 1, memory_order_relaxed);
            continue;
        }
        atomic_fetch_add_explicit(&g_total[tid], 1, memory_order_relaxed);
        int w = atomic_load_explicit(&g_want, memory_order_acquire);
        if ((w == 1 && is_patch) || (w == 2 && is_base)) {
            atomic_fetch_add_explicit(&g_hits[tid], 1, memory_order_relaxed);
        }
    }
    return NULL;
}

int main(int argc, char **argv) {
    if (argc != 4) return 2;
    g_base = argv[1];
    g_patch = argv[2];
    const char *ctrl = argv[3];

    pthread_t th[4];
    for (int i = 0; i < 4; i++) {
        if (pthread_create(&th[i], NULL, worker, (void *)(intptr_t)i) != 0) return 3;
    }

    char path_ready[256], path_want[256], path_ack[256], path_tmp[256];
    snprintf(path_ready, sizeof(path_ready), "%s/ready", ctrl);
    snprintf(path_want, sizeof(path_want), "%s/want", ctrl);
    snprintf(path_ack, sizeof(path_ack), "%s/ack", ctrl);
    snprintf(path_tmp, sizeof(path_tmp), "%s/ack.tmp", ctrl);

    FILE *rf = fopen(path_ready, "w");
    if (!rf) return 4;
    fprintf(rf, "ready\n");
    fclose(rf);

    char last_req[128] = "";
    for (;;) {
        FILE *wf = fopen(path_want, "r");
        if (wf) {
            char req[128] = "";
            if (fgets(req, sizeof(req), wf)) {
                size_t l = strlen(req);
                while (l > 0 && (req[l - 1] == '\n' || req[l - 1] == '\r')) req[--l] = '\0';
                if (strcmp(req, "stop") == 0) {
                    fclose(wf);
                    break;
                }
                if (req[0] != '\0' && strcmp(req, last_req) != 0) {
                    int mode = 0;
                    if (strncmp(req, "patch ", 6) == 0) mode = 1;
                    else if (strncmp(req, "base ", 5) == 0) mode = 2;
                    if (mode != 0) {
                        atomic_store(&g_want, 0);
                        for (int i = 0; i < 4; i++) atomic_store(&g_hits[i], 0);
                        atomic_store_explicit(&g_want, mode, memory_order_release);
                        for (;;) {
                            int ok_all = 1;
                            for (int i = 0; i < 4; i++) {
                                if (atomic_load_explicit(&g_hits[i], memory_order_relaxed) < 200) {
                                    ok_all = 0;
                                    break;
                                }
                            }
                            if (ok_all || atomic_load(&g_bad) > 0) break;
                            FILE *sf = fopen(path_want, "r");
                            if (sf) {
                                char sbuf[32] = "";
                                if (fgets(sbuf, sizeof(sbuf), sf) && strncmp(sbuf, "stop", 4) == 0) {
                                    fclose(sf);
                                    break;
                                }
                                fclose(sf);
                            }
                            usleep(2000);
                        }
                        FILE *af = fopen(path_tmp, "w");
                        if (af) {
                            fprintf(af, "%s\n", req);
                            fclose(af);
                            rename(path_tmp, path_ack);
                        }
                        snprintf(last_req, sizeof(last_req), "%s", req);
                    }
                }
            }
            fclose(wf);
        }
        usleep(5000);
    }

    atomic_store(&g_stop, 1);
    for (int i = 0; i < 4; i++) pthread_join(th[i], NULL);
    unsigned long long tot = 0;
    for (int i = 0; i < 4; i++) tot += (unsigned long long)atomic_load(&g_total[i]);
    unsigned long long bad = (unsigned long long)atomic_load(&g_bad);
    printf("total_reads=%llu bad_reads=%llu\n", tot, bad);
    return bad == 0 ? 0 : 1;
}
""")
stress_bin = stage_dir / "klp-stress"
run_host([
    CLANG, "--target=x86_64-unknown-freebsd16.0",
    f"--sysroot={USER_SYSROOT}", "-fuse-ld=lld", "-O2", "-pthread", "-Wall", "-Werror",
    str(stress_c), "-o", str(stress_bin),
])

# Runtime negative fixtures
(stage_dir / "neg_garbage.sig").write_bytes(os.urandom(320))
(stage_dir / "neg_trunc.sig").write_bytes(b"atrium-klp")

run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(kern_klp),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--key", str(boot_priv),
    "--epoch", "10",
    "--kind", "klp",
    "--output", str(stage_dir / "neg_tampered.sig"),
])
tampered_bytes = bytearray(kern_klp.read_bytes())
tampered_bytes[-1] ^= 0xFF
(stage_dir / "neg_tampered.klp.ko").write_bytes(bytes(tampered_bytes))

run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(kern_klp),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--key", str(wrong_priv),
    "--epoch", "10",
    "--kind", "klp",
    "--output", str(stage_dir / "neg_wrongkey.sig"),
])
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(kern_klp),
    "--target-elf", str(TESSERA_FULL),
    "--target-name", "kernel",
    "--key", str(boot_priv),
    "--epoch", "10",
    "--kind", "klp",
    "--output", str(stage_dir / "neg_wrongbid.sig"),
])


def make_denylist_klp(src_elf: Path, dst_elf: Path, target_fn: bytes):
    data = bytearray(src_elf.read_bytes())
    e_shoff = struct.unpack_from("<Q", data, 40)[0]
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", data, 58)
    str_off, str_sz = struct.unpack_from("<QQ", data, e_shoff + e_shstrndx * e_shentsize + 24)
    shstr = bytes(data[str_off:str_off + str_sz])
    found = False
    for idx in range(e_shnum):
        off = e_shoff + idx * e_shentsize
        sh_name, _sh_type = struct.unpack_from("<II", data, off)
        sh_offset, sh_size = struct.unpack_from("<QQ", data, off + 24)
        end = shstr.find(b"\x00", sh_name)
        name = shstr[sh_name:end].decode("ascii", "ignore")
        if name == ".klp.funcs":
            assert sh_size >= 240
            magic = struct.unpack_from("<I", data, sh_offset)[0]
            assert magic == 0x4B4C5046
            padded = target_fn + b"\x00" * (128 - len(target_fn))
            data[sh_offset + 72:sh_offset + 200] = padded
            struct.pack_into("<Q", data, sh_offset + 200, 0)
            found = True
            break
    assert found, ".klp.funcs section not found"
    dst_elf.write_bytes(bytes(data))


neg_deny_klp = stage_dir / "neg_denylist.klp.ko"
make_denylist_klp(kern_klp, neg_deny_klp, b"klp_init")
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(neg_deny_klp),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--key", str(boot_priv),
    "--epoch", "10",
    "--kind", "klp",
    "--output", str(stage_dir / "neg_denylist.sig"),
])

add_row("host_fixtures", 0, "amd64 kern_fix e1..e3, tess_fix e6, klp-stress, and runtime negative artifacts built")

# ---------------------------------------------------------------------------
# 2. Host negative checks (DWARF ABI layout change + denylist klp_*)
# ---------------------------------------------------------------------------
neg_dwarf_dir = WORK / "neg_dwarf"
(neg_dwarf_dir / "inc/sys").mkdir(parents=True)
sysctl_h = (SRC / "sys/sys/sysctl.h").read_text()
old_sreq = "struct sysctl_req {\n\tstruct thread\t*td;"
new_sreq = "struct sysctl_req {\n\tint\t\t klp_abi_break;\n\tstruct thread\t*td;"
assert old_sreq in sysctl_h
(neg_dwarf_dir / "inc/sys/sysctl.h").write_text(sysctl_h.replace(old_sreq, new_sreq, 1))
(neg_dwarf_dir / "kern_mib.c").write_text(kmib_orig.replace(old_kmib, new_kmib, 1))
neg_dwarf_flags = list(kern_flags)
neg_dwarf_flags.insert(neg_dwarf_flags.index(f"-I{SRC}/sys"), f"-I{neg_dwarf_dir}/inc")
run_host(neg_dwarf_flags + [f"-ffile-prefix-map={neg_dwarf_dir}=ksrc", str(neg_dwarf_dir / "kern_mib.c"), "-o", str(neg_dwarf_dir / "kern_mib.o")], cwd=KOBJ)
dwarf_neg_res = run_host([
    ATRIUM_KLP, "build",
    "--base-dir", str(kern_base_dir),
    "--patched-dir", str(neg_dwarf_dir),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--output", str(WORK / "should_fail_dwarf.klp.ko"),
], check=False)
if dwarf_neg_res.returncode != 0 and ("ABI" in dwarf_neg_res.stderr or "layout" in dwarf_neg_res.stderr):
    add_row("host_neg_dwarf", 0, "atrium-klp build refused DWARF struct sysctl_req layout change (amd64)")
else:
    add_row("host_neg_dwarf", 1, f"unexpected rc={dwarf_neg_res.returncode}: {dwarf_neg_res.stderr.strip()}")

neg_deny_b = WORK / "neg_deny_b"
neg_deny_p = WORK / "neg_deny_p"
neg_deny_b.mkdir(parents=True)
neg_deny_p.mkdir(parents=True)
(neg_deny_b / "d.c").write_text("int klp_test_func(int x) { return x + 1; }\n")
(neg_deny_p / "d.c").write_text("int klp_test_func(int x) { return x + 2; }\n")
tiny_flags = [
    CLANG, "--target=x86_64-unknown-freebsd16.0", "-c", "-O2", "-gdwarf-4",
    "-ffunction-sections", "-fdata-sections", "-fpatchable-function-entry=5,0",
]
run_host(tiny_flags + [str(neg_deny_b / "d.c"), "-o", str(neg_deny_b / "d.o")])
run_host(tiny_flags + [str(neg_deny_p / "d.c"), "-o", str(neg_deny_p / "d.o")])
deny_neg_res = run_host([
    ATRIUM_KLP, "build",
    "--base-dir", str(neg_deny_b),
    "--patched-dir", str(neg_deny_p),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--output", str(WORK / "should_fail_deny.klp.ko"),
], check=False)
if deny_neg_res.returncode != 0 and "denylist" in deny_neg_res.stderr:
    add_row("host_neg_denylist", 0, "atrium-klp build refused denylisted klp_* function (amd64)")
else:
    add_row("host_neg_denylist", 1, f"unexpected rc={deny_neg_res.returncode}: {deny_neg_res.stderr.strip()}")

# ---------------------------------------------------------------------------
# 3. Pack STAGE_TAR for disposable Vaahana amd64 guest
# ---------------------------------------------------------------------------
stage_files = [
    ("kernel", KERNEL_BIN, False),
    ("tessera_fs.ko", TESSERA_KO, False),
    ("atrium_ksig.ko", Path(ATRIUM_KSIG_KO), False),
    ("klpctl", Path(KLPCTL), True),
    ("mkfs-tessera", Path(MKFS_TESSERA), True),
    ("klp-stress", stress_bin, True),
    ("boot_keys_tunable.txt", WORK / "boot_keys_tunable.txt", False),
]
for p in sorted(stage_dir.iterdir()):
    if p.name not in ("klp-stress",):
        stage_files.append((p.name, p, False))

tmp_stage = WORK / "tar_stage"
tmp_stage.mkdir(parents=True)
with tarfile.open(STAGE_TAR, "w") as tf:
    for arcname, src_path, do_strip in stage_files:
        dst = tmp_stage / arcname
        shutil.copy2(src_path, dst)
        if do_strip:
            subprocess.run([LLVM_STRIP, "--strip-debug", str(dst)], check=True)
        tf.add(dst, arcname=arcname)
sz = STAGE_TAR.stat().st_size
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)


# ---------------------------------------------------------------------------
# 4. Boot disposable cloned Vaahana amd64 VM & execute guest verification
# ---------------------------------------------------------------------------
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


lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
poweroff_rc = -1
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
        "--smp", "4",
        "--mem", "4G",
        "--serial", "stdio",
        "--net", "--net-restrict",
        "--disk", str(RUN_RAW),
        "--disk", f"{STAGE_TAR},ro",
    ]

    with open(EVIDENCE_DIR / "vaahana-klp-amd64-boot1-serial.log", "wb") as logf1:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1)
        _, p = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 90, start_pos=p)

        prep_cmd = (
            "mkdir -p /var/tmp/klp /boot/kernel.klp && "
            "tar xf /dev/vtbd1 -C /var/tmp/klp && "
            "cp /var/tmp/klp/kernel /var/tmp/klp/tessera_fs.ko /var/tmp/klp/atrium_ksig.ko /boot/kernel.klp/ && "
            "chmod 555 /boot/kernel.klp/kernel /boot/kernel.klp/tessera_fs.ko /boot/kernel.klp/atrium_ksig.ko && "
            "chmod 755 /var/tmp/klp/klpctl /var/tmp/klp/mkfs-tessera /var/tmp/klp/klp-stress && "
            "cp /var/tmp/klp/klpctl /sbin/klpctl && chmod 755 /sbin/klpctl && "
            "KVAL=$(cat /var/tmp/klp/boot_keys_tunable.txt) && "
            "printf 'module_path=\"/boot/kernel.klp;/boot/kernel;/boot/modules\"\\natrium_ksig_load=\"YES\"\\nkern.klp.boot_keys=\"%s\"\\n' \"$KVAL\" > /boot/loader.conf && "
            "nextboot -k kernel.klp && echo STAGE_OK"
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 240)
        if not re.search(r"^STAGE_OK\r?$", prep_out, re.M):
            raise RuntimeError(f"staging failed:\n{prep_out}")

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        boot1_rc = proc.wait(timeout=180)
        if boot1_rc != 0:
            raise RuntimeError(f"boot1 shutdown -p now exited with {boot1_rc}")
        proc = None

    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p2 = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 90, start_pos=p2)

        guest_script = r"""#!/bin/sh
set -u
D=/var/tmp/klp
RES=$D/guest_results.tsv
rm -f "$RES"
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$3"; }

# 1. Boot + verifier checks
UMACH=$(uname -m)
KIDENT=$(uname -i)
KFILE=$(sysctl -n kern.bootfile)
if [ "$UMACH" = "amd64" ] && [ "$KIDENT" = "ATRIUM-NODEBUG" ] && echo "$KFILE" | grep -q "kernel.klp"; then
    rec "boot_custom_kernel" 0 "uname -m=$UMACH uname -i=$KIDENT bootfile=$KFILE"
else
    rec "boot_custom_kernel" 1 "uname -m=$UMACH uname -i=$KIDENT bootfile=$KFILE"
fi

EN=$(sysctl -n kern.klp.enabled 2>/dev/null || echo ERR)
RS=$(sysctl -n kern.klp.require_sig 2>/dev/null || echo ERR)
VR=$(sysctl -n kern.klp.verifier_registered 2>/dev/null || echo ERR)
KS_REG=$(sysctl -n kern.atrium_ksig.registered 2>/dev/null || echo ERR)
KS_CNT=$(sysctl -n kern.atrium_ksig.key_count 2>/dev/null || echo ERR)
DEV_MODE=$(stat -f '%OLp %Su:%Sg' /dev/klp 2>/dev/null || echo ERR)

[ "$EN" = "1" ] && rec "sysctl_klp_enabled" 0 "kern.klp.enabled=1" || rec "sysctl_klp_enabled" 1 "got $EN"
[ "$RS" = "1" ] && rec "sysctl_klp_require_sig" 0 "kern.klp.require_sig=1" || rec "sysctl_klp_require_sig" 1 "got $RS"
[ "$VR" = "1" ] && rec "sysctl_klp_verifier" 0 "kern.klp.verifier_registered=1" || rec "sysctl_klp_verifier" 1 "got $VR"
[ "$DEV_MODE" = "600 root:wheel" ] && rec "dev_klp_perms" 0 "/dev/klp is 0600 root:wheel" || rec "dev_klp_perms" 1 "got $DEV_MODE"

ST_TXT=$(klpctl status 2>&1)
ST_JSON=$(klpctl status --json 2>&1)
if [ "$KS_REG" = "1" ] && [ "$KS_CNT" = "1" ] && echo "$ST_JSON" | grep -q '"verifier_registered":true' && echo "$ST_JSON" | grep -q '"require_sig":true'; then
    rec "klpctl_status_ksig" 0 "atrium_ksig registered=1 key_count=1; $ST_JSON"
else
    rec "klpctl_status_ksig" 1 "ks_reg=$KS_REG ks_cnt=$KS_CNT status=$ST_TXT"
fi

# 2. Real amd64 kernel live patch + 4-thread concurrent stress x3 + revert
BASE_ARCH=$(sysctl -n kern.supported_archs)
[ "$BASE_ARCH" = "amd64" ] && rec "kernel_baseline_arch" 0 "kern.supported_archs=$BASE_ARCH" || rec "kernel_baseline_arch" 1 "got $BASE_ARCH"

CTRL=$D/stress_ctrl
rm -rf "$CTRL"; mkdir -p "$CTRL"
$D/klp-stress "amd64" "amd64 klp_v1" "$CTRL" > "$D/stress.log" 2>&1 &
SPID=$!
n=0; while [ $n -lt 100 ] && [ ! -f "$CTRL/ready" ]; do sleep 0.05; n=$((n + 1)); done

wait_ack() {
    want=$1
    n=0
    while [ $n -lt 400 ]; do
        if [ -f "$CTRL/ack" ] && grep -qx "$want" "$CTRL/ack" 2>/dev/null; then
            return 0
        fi
        sleep 0.05; n=$((n + 1))
    done
    return 1
}

c=1
while [ $c -le 3 ]; do
    echo "STEP cycle_${c}_apply"
    AO=$(klpctl apply "$D/kern_fix.klp.ko" "$D/kern_fix_e${c}.sig" 2>&1)
    ARC=$?
    AC=$(sysctl -n kern.klp.active_count)
    ME=$(sysctl -n kern.klp.min_epoch)
    TO=$(sysctl -n kern.klp.transitions_ok)
    printf 'patch %d\n' "$c" > "$CTRL/want.tmp" && mv "$CTRL/want.tmp" "$CTRL/want"
    if [ $ARC -eq 0 ] && [ "$AC" = "1" ] && [ "$ME" = "$c" ] && wait_ack "patch $c"; then
        rec "kern_cycle_${c}_apply" 0 "epoch=$c active_count=$AC min_epoch=$ME transitions_ok=$TO all 4 threads saw 'amd64 klp_v1'"
    else
        rec "kern_cycle_${c}_apply" 1 "arc=$ARC ac=$AC me=$ME out=$AO"
    fi

    echo "STEP cycle_${c}_revert"
    RO=$(klpctl revert kern-mib-v1 2>&1)
    RRC=$?
    AC2=$(sysctl -n kern.klp.active_count)
    ME2=$(sysctl -n kern.klp.min_epoch)
    TO2=$(sysctl -n kern.klp.transitions_ok)
    printf 'base %d\n' "$c" > "$CTRL/want.tmp" && mv "$CTRL/want.tmp" "$CTRL/want"
    if [ $RRC -eq 0 ] && [ "$AC2" = "0" ] && [ "$ME2" = "$c" ] && wait_ack "base $c"; then
        rec "kern_cycle_${c}_revert" 0 "active_count=$AC2 min_epoch=$ME2 transitions_ok=$TO2 all 4 threads restored 'amd64'"
    else
        rec "kern_cycle_${c}_revert" 1 "rrc=$RRC ac=$AC2 me=$ME2 out=$RO"
    fi
    c=$((c + 1))
done

echo "STEP stress_stop"
printf 'stop\n' > "$CTRL/want.tmp" && mv "$CTRL/want.tmp" "$CTRL/want"
wait $SPID
SRC_EXIT=$?
SLINE=$(cat "$D/stress.log" | tr '\n' ' ')
if [ $SRC_EXIT -eq 0 ] && echo "$SLINE" | grep -q "bad_reads=0"; then
    rec "kern_stress_4thread" 0 "$SLINE"
else
    rec "kern_stress_4thread" 1 "exit=$SRC_EXIT $SLINE"
fi

# 3. Live tessera_fs.ko patch on mounted Tessera volume (zero unmount)
echo "STEP tessera_kldload"
kldstat -q -n tessera_fs || kldload /boot/kernel.klp/tessera_fs.ko
rm -f /var/tmp/tess_io_stop /var/tmp/tess_io.err
mkdir -p /mnt/tessera
echo "STEP tessera_mkfs"
$D/mkfs-tessera --create -s 128 /var/tmp/tessera-gate.img > "$D/mkfs.log" 2>&1
TMD=$(mdconfig -a -t vnode -f /var/tmp/tessera-gate.img)
echo "STEP tessera_mount $TMD"
if mount -t tessera "/dev/$TMD" /mnt/tessera && dd if=/dev/zero of=/mnt/tessera/seed.bin bs=4096 count=16 >/dev/null 2>&1; then
    (
        while [ ! -f /var/tmp/tess_io_stop ]; do
            cat /mnt/tessera/seed.bin >/dev/null || { echo CAT_ERR >> /var/tmp/tess_io.err; break; }
            stat /mnt/tessera/seed.bin >/dev/null || { echo STAT_ERR >> /var/tmp/tess_io.err; break; }
            dd if=/dev/zero of=/mnt/tessera/work.bin bs=4096 count=2 conv=notrunc >/dev/null 2>&1 || { echo DD_ERR >> /var/tmp/tess_io.err; break; }
        done
    ) &
    IOPID=$!
    sleep 1
    MNT_CHK=$(mount -p | grep -c '/mnt/tessera.*tessera')
    [ "$MNT_CHK" = "1" ] && rec "tessera_mount_io" 0 "mounted /dev/$TMD at /mnt/tessera with active I/O loop" || rec "tessera_mount_io" 1 "mount missing"

    V0=$(sysctl -n kern.tessera.vnode_blob_refused)
    [ "$V0" = "0" ] && rec "tessera_pre_apply_counter" 0 "vnode_blob_refused=0 before apply" || rec "tessera_pre_apply_counter" 1 "got $V0"

    TAO=$(klpctl apply "$D/tess_fix.klp.ko" "$D/tess_fix_e6.sig" 2>&1)
    TARC=$?
    echo "STEP tessera_apply rc=$TARC"
    TAC=$(sysctl -n kern.klp.active_count)
    TME=$(sysctl -n kern.klp.min_epoch)
    MNT_A=$(mount -p | grep -c '/mnt/tessera.*tessera')
    if [ $TARC -eq 0 ] && [ "$TAC" = "1" ] && [ "$TME" = "6" ] && [ "$MNT_A" = "1" ]; then
        rec "tessera_patch_apply" 0 "epoch=6 active_count=1 min_epoch=6 mount intact"
    else
        rec "tessera_patch_apply" 1 "tarc=$TARC ac=$TAC me=$TME mnt=$MNT_A out=$TAO"
    fi

    sleep 1
    V1=$(sysctl -n kern.tessera.vnode_blob_refused)
    sleep 1
    V2=$(sysctl -n kern.tessera.vnode_blob_refused)
    if [ "$V1" -gt 0 ] && [ "$V2" -gt "$V1" ]; then
        rec "tessera_positive_control" 0 "vnode_blob_refused climbed under active I/O: $V1 -> $V2"
    else
        rec "tessera_positive_control" 1 "did not climb: V1=$V1 V2=$V2"
    fi

    TRO=$(klpctl revert tessera-vop-close-v1 2>&1)
    TRRC=$?
    sleep 1
    R1=$(sysctl -n kern.tessera.vnode_blob_refused)
    sleep 1
    R2=$(sysctl -n kern.tessera.vnode_blob_refused)
    MNT_R=$(mount -p | grep -c '/mnt/tessera.*tessera')
    touch /var/tmp/tess_io_stop
    wait $IOPID
    if [ $TRRC -eq 0 ] && [ "$R1" = "$R2" ] && [ "$MNT_R" = "1" ] && [ ! -f /var/tmp/tess_io.err ]; then
        rec "tessera_patch_revert" 0 "reverted cleanly, counter frozen at $R2, zero unmount, zero I/O errors"
    else
        rec "tessera_patch_revert" 1 "trrc=$TRRC R1=$R1 R2=$R2 mnt=$MNT_R err=$(cat /var/tmp/tess_io.err 2>/dev/null)"
    fi
    umount /mnt/tessera
    mdconfig -d -u "${TMD#md}"
else
    rec "tessera_mount_io" 1 "mount tessera failed"
fi

# 4. Negative runtime gates (must ALL fail closed and leave kern.klp state unchanged)
neg_run() {
    name=$1; patch=$2; sig=$3; expect=$4
    OUT=$(klpctl apply "$patch" "$sig" 2>&1)
    RC=$?
    if [ $RC -ne 0 ] && echo "$OUT" | grep -qiE "$expect"; then
        rec "$name" 0 "refused (rc=$RC): $OUT"
    else
        rec "$name" 1 "unexpected rc=$RC out=$OUT"
    fi
}

neg_run "neg_missing_sig" "$D/kern_fix.klp.ko" "$D/does_not_exist.sig" "open signature|No such file"
neg_run "neg_garbage_sig" "$D/kern_fix.klp.ko" "$D/neg_garbage.sig" "EACCES|EINVAL|rejected"
neg_run "neg_trunc_sig" "$D/kern_fix.klp.ko" "$D/neg_trunc.sig" "EACCES|EINVAL|rejected"
neg_run "neg_tampered_elf" "$D/neg_tampered.klp.ko" "$D/neg_tampered.sig" "EACCES|rejected"
neg_run "neg_wrong_key" "$D/kern_fix.klp.ko" "$D/neg_wrongkey.sig" "EACCES|rejected"
neg_run "neg_epoch_replay" "$D/kern_fix.klp.ko" "$D/kern_fix_e1.sig" "EACCES|rejected"
neg_run "neg_wrong_build_id" "$D/kern_fix.klp.ko" "$D/neg_wrongbid.sig" "EACCES|rejected"
neg_run "neg_denylist_klp" "$D/neg_denylist.klp.ko" "$D/neg_denylist.sig" "EINVAL|EACCES|rejected"

AC_FIN=$(sysctl -n kern.klp.active_count)
ME_FIN=$(sysctl -n kern.klp.min_epoch)
if [ "$AC_FIN" = "0" ] && [ "$ME_FIN" = "6" ]; then
    rec "neg_state_unchanged" 0 "active_count=0 min_epoch=6"
else
    rec "neg_state_unchanged" 1 "got active_count=$AC_FIN min_epoch=$ME_FIN"
fi

# 5. Non-interference check
BOOTCONF="absent"
[ -e /boot/boot.conf ] && BOOTCONF="present"
PANIC_HITS=$(dmesg | grep -ciE 'panic:|fatal trap|klp_md_check_thread_stack.*unexpected' || true)
KENV_OK=$(kenv | grep -c 'currdev=' || true)
if [ "$BOOTCONF" = "absent" ] && [ "$PANIC_HITS" = "0" ] && [ "$KENV_OK" -ge 1 ]; then
    rec "non_interference" 0 "boot.conf=absent, kenv intact, dmesg faults=0"
else
    rec "non_interference" 1 "boot.conf=$BOOTCONF panic_hits=$PANIC_HITS kenv_ok=$KENV_OK"
fi

klpctl status --json > "$D/final_status.json" 2>&1
sysctl kern.klp kern.atrium_ksig > "$D/final_sysctls.txt" 2>&1
dmesg > "$D/guest_dmesg.txt" 2>&1
"""
        b64 = base64.b64encode(guest_script.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/klp/run_gate.sh && chmod 755 /var/tmp/klp/run_gate.sh", "WRSCR", 60)
        guest_out = send_cmd(proc, reader, "sh /var/tmp/klp/run_gate.sh; echo GUEST_DONE=$?", "GRUN", 360)
        (EVIDENCE_DIR / "guest-run.log").write_text(guest_out)

        dump_out = send_cmd(proc, reader, "echo '---RESULTS_BEGIN---'; cat /var/tmp/klp/guest_results.tsv; echo '---RESULTS_END---'; echo '---STATUS---'; cat /var/tmp/klp/final_status.json; echo '---SYSCTLS---'; cat /var/tmp/klp/final_sysctls.txt", "GDUMP", 60)
        (EVIDENCE_DIR / "guest-summary.txt").write_text(dump_out)
        in_res = False
        for ln in dump_out.splitlines():
            s = ln.rstrip("\r")
            if s == "---RESULTS_BEGIN---":
                in_res = True
                continue
            if s == "---RESULTS_END---":
                in_res = False
                continue
            if in_res and "|" in s:
                parts = s.split("|", 2)
                if len(parts) == 3:
                    add_row(parts[0], int(parts[1]), parts[2])

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)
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

cleanup_ok = 0 if (not RUN_RAW.exists() and not STAGE_TAR.exists()) else 1
add_row("acpi_poweroff", poweroff_rc, "ACPI S5 clean poweroff")
add_row("disposable_cleanup", cleanup_ok, "disposable-vm-cleanup.py removed RUN_RAW and stage tar cleaned")

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
PY
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "bootless-update-amd64 gate runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
