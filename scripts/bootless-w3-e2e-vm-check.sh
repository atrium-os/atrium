#!/bin/sh
# bootless-w3-e2e-vm-check.sh: Swarm 3 End-to-End Vaahana Arm64 HVF VM gate
# covering:
#   1. Host verification (cross-builds + aqueduct-gpu-host GPU Protocol A hotswap tests)
#   2. In-kernel kern_linker.c signed-kmod gate under kern.kld.require_sig=1 & securelevel=1
#   3. End-to-end Opifex catalog (kind="klp") -> opifexd -> atrium-liveupd -> /dev/klp
#      (including non-"boot" / third-party catalog refusals)
#   4. Multi-reboot A/B trial, health-failed automatic fallback to A, and healthy commit to B
#
# Usage:
#   sh scripts/bootless-w3-e2e-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN     default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI    default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW        default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   KLP_OBJ_ROOT    default: $HOME/atrium-vm/klp-obj (read-only)
#   USER_SYSROOT    default: <repo>/sysroot
#   VAAHANA_LOCK    default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR    default: <repo>/scratch/bootless-w3-gate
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
            printf 'bootless-w3-e2e-vm-check: unknown argument: %s\n' "$1" >&2
            exit 2
            ;;
    esac
    shift
done

RUST_TARGET="aarch64-unknown-freebsd"
VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
if [ ! -x "$VAAHANA_BIN" ]; then
    VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
fi
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/atrium-vm/klp-obj}"
KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG}"
KLP_SYSROOT="${KLP_SYSROOT:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/tmp}"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot}"

ATRIUM_KLP_BIN="${ATRIUM_KLP_BIN:-$ROOT/atrium-klp/target/release/atrium-klp}"
KLPCTL_BIN="${KLPCTL_BIN:-$ROOT/atrium-klp/target/$RUST_TARGET/release/klpctl}"
LIVEUPD_BIN="${LIVEUPD_BIN:-$ROOT/atrium-liveupd/target/$RUST_TARGET/release/atrium-liveupd}"
OPIFEX_HOST_BIN="${OPIFEX_HOST_BIN:-$ROOT/portcullis/target/release/opifex}"
OPIFEX_BIN="${OPIFEX_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/opifex}"
OPIFEXD_BIN="${OPIFEXD_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/opifexd}"
OPIFEX_CHECK_BIN="${OPIFEX_CHECK_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/opifex-check}"
RC_AB_COMMIT="${RC_AB_COMMIT:-$ROOT/etc/rc.d/atrium-ab-commit}"

CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLD="${LLD:-/opt/homebrew/opt/lld/bin/ld.lld}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/bootless-w3-gate}"

KERNEL_BIN="$KLP_KERNEL_OBJ/kernel"
KERNEL_FULL="$KLP_KERNEL_OBJ/kernel.full"
ATRIUM_KSIG_KO="${ATRIUM_KSIG_KO:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko}"

# 26 checks total:
#   1 prerequisites + cross-builds
#   + 2 host aqueduct-gpu-host tests (gpu_hotswap + routing_backend)
#   + 2 host fixtures + opifex kind="klp" third-party/non-boot refusals
#   + 1 boot slot A ATRIUM-NODEBUG arm64
#   + 6 kern_linker.c signed-kmod gate under kern.kld.require_sig=1 & securelevel=1
#   + 4 Opifex catalog -> opifexd -> atrium-liveupd -> /dev/klp E2E
#   + 8 multi-reboot A/B trial, failed health auto-fallback to A, healthy commit to B, persistence
#   + 2 PSCI poweroff + disposable cleanup
gate_begin bootless-w3-e2e-vm-check 26

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] && [ -f "$KERNEL_FULL" ] \
    || gate_abort "ATRIUM-NODEBUG kernel/kernel.full missing under $KLP_KERNEL_OBJ"
[ -f "$ATRIUM_KSIG_KO" ] || gate_abort "atrium_ksig.ko missing: $ATRIUM_KSIG_KO"
[ -f "$USER_SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$USER_SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $USER_SYSROOT"
[ -x "$CLANG" ] && [ -x "$LLD" ] && [ -x "$LLVM_STRIP" ] \
    || gate_abort "clang/ld.lld/llvm-strip missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] || gate_abort "disposable-vm-cleanup.py missing"
[ -f "$RC_AB_COMMIT" ] || gate_abort "etc/rc.d/atrium-ab-commit missing"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --bin atrium-klp) \
        || gate_abort "host build atrium-klp failed"
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --target "$RUST_TARGET" --bin klpctl) \
        || gate_abort "cross-build klpctl ($RUST_TARGET) failed"
    (cd "$ROOT/atrium-liveupd" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-liveupd) \
        || gate_abort "cross-build atrium-liveupd ($RUST_TARGET) failed"
    (cd "$ROOT/portcullis/opifex" && cargo build --offline --release --bin opifex) \
        || gate_abort "host build opifex failed"
    (cd "$ROOT/portcullis/opifex" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin opifex --bin opifexd --bin opifex-check) \
        || gate_abort "cross-build opifex/opifexd/opifex-check ($RUST_TARGET) failed"
fi

[ -x "$ATRIUM_KLP_BIN" ] || gate_abort "atrium-klp binary missing: $ATRIUM_KLP_BIN"
[ -x "$KLPCTL_BIN" ] || gate_abort "klpctl binary missing: $KLPCTL_BIN"
[ -x "$LIVEUPD_BIN" ] || gate_abort "atrium-liveupd binary missing: $LIVEUPD_BIN"
[ -x "$OPIFEX_HOST_BIN" ] || gate_abort "host opifex binary missing: $OPIFEX_HOST_BIN"
[ -x "$OPIFEX_BIN" ] || gate_abort "opifex binary missing: $OPIFEX_BIN"
[ -x "$OPIFEXD_BIN" ] || gate_abort "opifexd binary missing: $OPIFEXD_BIN"
[ -x "$OPIFEX_CHECK_BIN" ] || gate_abort "opifex-check binary missing: $OPIFEX_CHECK_BIN"
ok "prerequisites (arm64 HVF, klp-obj read-only, atrium-klp, klpctl, atrium-liveupd, opifex, opifexd, opifex-check)"

WORK_DIR="$EVIDENCE_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$EVIDENCE_DIR" "$WORK_DIR"

GPU_HS_LOG="$EVIDENCE_DIR/host-gpu-hotswap.log"
if (cd "$ROOT/aqueduct-gpu-host" && cargo test --offline --test gpu_hotswap) >"$GPU_HS_LOG" 2>&1; then
    hs_sum="$(grep 'test result:' "$GPU_HS_LOG" | tail -n 1)"
    ok "host_gpu_hotswap_tests ($hs_sum)"
else
    bad "host_gpu_hotswap_tests (see $GPU_HS_LOG)"
fi

GPU_RB_LOG="$EVIDENCE_DIR/host-routing-backend.log"
if (cd "$ROOT/aqueduct-gpu-host" && cargo test --offline --lib routing_backend) >"$GPU_RB_LOG" 2>&1; then
    rb_sum="$(grep 'test result:' "$GPU_RB_LOG" | tail -n 1)"
    ok "host_routing_backend_tests ($rb_sum)"
else
    bad "host_routing_backend_tests (see $GPU_RB_LOG)"
fi

RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="w3-e2e-arm64-run-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/w3-e2e-arm64-stage-${RUN_ID}.tar"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" "$RUN_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$KLP_KERNEL_OBJ" "$ATRIUM_KSIG_KO" "$KLP_SYSROOT" "$USER_SYSROOT" \
    "$ATRIUM_KLP_BIN" "$KLPCTL_BIN" "$LIVEUPD_BIN" "$OPIFEX_HOST_BIN" "$OPIFEX_BIN" "$OPIFEXD_BIN" "$OPIFEX_CHECK_BIN" "$RC_AB_COMMIT" \
    "$CLANG" "$LLD" "$LLVM_STRIP" "$EVIDENCE_DIR" "$WORK_DIR" "$RESULTS_FILE" \
    "$VM_DIR" "$RUN_RAW_NAME" "$STAGE_TAR" <<'PY' || py_rc=$?
import base64
import fcntl
import hashlib
import os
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
    ROOT_S, VAAHANA, UEFI, BASE_RAW, LOCK_PATH,
    KLP_KERNEL_OBJ_S, ATRIUM_KSIG_KO_S, KLP_SYSROOT, USER_SYSROOT,
    ATRIUM_KLP, KLPCTL, LIVEUPD, OPIFEX_HOST, OPIFEX, OPIFEXD, OPIFEX_CHECK, RC_AB_COMMIT,
    CLANG, LLD, LLVM_STRIP, EVIDENCE_DIR_S, WORK_DIR_S, RESULTS_FILE_S,
    VM_DIR_S, RUN_RAW_NAME, STAGE_TAR_S,
) = sys.argv[1:27]

ROOT = Path(ROOT_S)
SRC = ROOT / "freebsd-src/usr/src"
KOBJ = Path(KLP_KERNEL_OBJ_S)
KERNEL_BIN = KOBJ / "kernel"
KERNEL_FULL = KOBJ / "kernel.full"
ATRIUM_KSIG_KO = Path(ATRIUM_KSIG_KO_S)
EVIDENCE_DIR = Path(EVIDENCE_DIR_S)
WORK = Path(WORK_DIR_S)
RESULTS_FILE = Path(RESULTS_FILE_S)
VM_DIR = Path(VM_DIR_S)
RUN_RAW = VM_DIR / RUN_RAW_NAME
STAGE_TAR = Path(STAGE_TAR_S)
SERIAL_LOG = EVIDENCE_DIR / "vaahana-w3-e2e-serial.log"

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


def flip_elf_text_byte(src_ko: Path, dst_ko: Path):
    """Flip 1 byte in .text so NT_GNU_BUILD_ID remains intact while payload SHA-256 fails."""
    data = bytearray(src_ko.read_bytes())
    e_shoff = struct.unpack_from("<Q", data, 40)[0]
    e_shentsize, e_shnum, e_shstrndx = struct.unpack_from("<HHH", data, 58)
    str_off, str_sz = struct.unpack_from("<QQ", data, e_shoff + e_shstrndx * e_shentsize + 24)
    shstr = bytes(data[str_off:str_off + str_sz])
    flipped = False
    for idx in range(e_shnum):
        off = e_shoff + idx * e_shentsize
        sh_name = struct.unpack_from("<I", data, off)[0]
        sh_offset, sh_size = struct.unpack_from("<QQ", data, off + 24)
        end = shstr.find(b"\x00", sh_name)
        name = shstr[sh_name:end].decode("ascii", "ignore")
        if name in (".text", ".rodata", ".data") and sh_size > 0:
            data[sh_offset] ^= 0x01
            flipped = True
            break
    assert flipped, f"no patchable ELF section found in {src_ko}"
    dst_ko.write_bytes(bytes(data))


# ---------------------------------------------------------------------------
# 1. Keys, kmod fixtures, KLP patch, signed Opifex catalog, A/B slot B bundle
# ---------------------------------------------------------------------------
keys_dir = WORK / "keys"
keys_dir.mkdir(parents=True)
boot_priv = keys_dir / "boot_priv.pem"
boot_pub = keys_dir / "boot_pub.pem"
wrong_priv = keys_dir / "wrong_priv.pem"
wrong_pub = keys_dir / "wrong_pub.pem"
root_priv = keys_dir / "root_priv.pem"
root_pub = keys_dir / "root_pub.pem"
cat_priv = keys_dir / "cat_priv.pem"
cat_pub = keys_dir / "cat_pub.pem"
plat_priv = keys_dir / "plat_priv.pem"
plat_pub = keys_dir / "plat_pub.pem"

for priv, pub in (
    (boot_priv, boot_pub),
    (wrong_priv, wrong_pub),
    (root_priv, root_pub),
    (cat_priv, cat_pub),
    (plat_priv, plat_pub),
):
    run_host(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", str(priv)])
    run_host(["openssl", "pkey", "-in", str(priv), "-pubout", "-out", str(pub)])

spki_der = subprocess.check_output(["openssl", "pkey", "-pubin", "-in", str(boot_pub), "-outform", "DER"])
boot_key_id = hashlib.sha256(spki_der).hexdigest()
uncomp_der = subprocess.check_output(
    ["openssl", "ec", "-pubin", "-in", str(boot_pub), "-conv_form", "uncompressed", "-outform", "DER"],
    stderr=subprocess.DEVNULL,
)
sec1_uncomp = uncomp_der[-65:]
assert len(sec1_uncomp) == 65 and sec1_uncomp[0] == 0x04
boot_keys_tunable = f"{boot_key_id}:{sec1_uncomp.hex()}"
(WORK / "boot_keys_tunable.txt").write_text(boot_keys_tunable + "\n")

kmod_cflags = [
    CLANG, "-target", "aarch64-unknown-freebsd16.0",
    f"--sysroot={KLP_SYSROOT}", f"-B{KLP_SYSROOT}/usr/bin",
    "-c", "-O2", "-pipe", "-fno-common", "-fno-strict-aliasing", "-g", "-gdwarf-4", "-nostdinc",
    f"-I{KOBJ}", f"-I{SRC}/sys", f"-I{SRC}/sys/contrib/ck/include",
    "-D_KERNEL", "-DKLD_MODULE", "-DHAVE_KERNEL_OPTION_HEADERS",
    "-include", f"{KOBJ}/opt_global.h",
    "-mstack-protector-guard=sysreg", "-mstack-protector-guard-reg=sp_el0",
    "-mstack-protector-guard-offset=0", "-fno-omit-frame-pointer", "-mno-omit-leaf-frame-pointer",
    "-fPIC", "-ffixed-x18", "-mbranch-protection=standard", "-mno-outline-atomics",
    "-ffreestanding", "-fwrapv", "-fstack-protector-strong",
    "-fpatchable-function-entry=2,0", "-std=gnu17", "-Werror", "-Wno-unused-parameter", "-Wno-unused-function",
]

fresco_orig = (ROOT / "fresco-kmod/fresco.c").read_text()
kmod_dirs = {
    "v1": WORK / "kmods/v1",
    "v2": WORK / "kmods/v2",
    "tampered": WORK / "kmods/tampered",
    "wrongkey": WORK / "kmods/wrongkey",
    "rogue": WORK / "kmods/rogue",
}
for d in kmod_dirs.values():
    d.mkdir(parents=True)


def build_fresco_kmod(ver: int, out_ko: Path, modname_suffix: str = ""):
    bd = WORK / f"fresco_build_{ver}_{modname_suffix}"
    bd.mkdir(parents=True)
    src = fresco_orig + (
        f'\n#include <sys/sysctl.h>\n'
        f'static int fresco_gate_ver = {ver};\n'
        f'SYSCTL_NODE(_kern, OID_AUTO, fresco_gate, CTLFLAG_RD | CTLFLAG_MPSAFE, 0, "fresco_gate");\n'
        f'SYSCTL_INT(_kern_fresco_gate, OID_AUTO, version, CTLFLAG_RD, &fresco_gate_ver, 0, "version");\n'
    )
    if modname_suffix:
        src = src.replace("DECLARE_MODULE(fresco,", f"DECLARE_MODULE({modname_suffix},")
    (bd / "fresco.c").write_text(src)
    run_host(kmod_cflags + [f"-I{ROOT}/fresco-kmod", str(bd / "fresco.c"), "-o", str(bd / "fresco.o")], cwd=KOBJ)
    run_host([LLD, "-m", "aarch64elf", "--build-id=sha1", "--no-relax", "-warn-common", "-r",
              "-o", str(bd / "fresco.kld"), str(bd / "fresco.o")])
    run_host([LLD, "-m", "aarch64elf", "-Bshareable", "-znotext", "-znorelro", "--build-id=sha1", "--no-relax", "-warn-common",
              "-o", str(out_ko), str(bd / "fresco.kld")])


fresco_v1 = kmod_dirs["v1"] / "fresco.ko"
fresco_v2 = kmod_dirs["v2"] / "fresco.ko"
build_fresco_kmod(1, fresco_v1)
build_fresco_kmod(2, fresco_v2)
build_fresco_kmod(99, kmod_dirs["rogue"] / "rogue_unsigned.ko", "rogue_unsigned")

run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(fresco_v1), "--target-elf", str(fresco_v1), "--target-name", "fresco.ko",
    "--key", str(boot_priv), "--epoch", "1", "--kind", "kmod",
    "--output", str(kmod_dirs["v1"] / "fresco.ko.sig"),
])
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(fresco_v2), "--target-elf", str(fresco_v2), "--target-name", "fresco.ko",
    "--key", str(boot_priv), "--epoch", "2", "--kind", "kmod",
    "--output", str(kmod_dirs["v2"] / "fresco.ko.sig"),
])

# Tampered: 1-byte flip in .text with valid v1 .sig
flip_elf_text_byte(fresco_v1, kmod_dirs["tampered"] / "fresco.ko")
shutil.copy2(kmod_dirs["v1"] / "fresco.ko.sig", kmod_dirs["tampered"] / "fresco.ko.sig")

# Wrong-key signed: valid v1 .ko signed by wrong_priv
shutil.copy2(fresco_v1, kmod_dirs["wrongkey"] / "fresco.ko")
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(kmod_dirs["wrongkey"] / "fresco.ko"),
    "--target-elf", str(kmod_dirs["wrongkey"] / "fresco.ko"),
    "--target-name", "fresco.ko",
    "--key", str(wrong_priv), "--epoch", "1", "--kind", "kmod",
    "--output", str(kmod_dirs["wrongkey"] / "fresco.ko.sig"),
])

# Build KLP patch for ATRIUM-NODEBUG (`kern.supported_archs` -> `aarch64 w3_opifex_v1`)
kern_base_dir = WORK / "kern_base"
kern_patch_dir = WORK / "kern_patch"
kern_base_dir.mkdir(parents=True)
kern_patch_dir.mkdir(parents=True)

kern_flags = [
    CLANG, "-target", "aarch64-unknown-freebsd16.0",
    f"--sysroot={KLP_SYSROOT}", f"-B{KLP_SYSROOT}/usr/bin",
    "-c", "-O2", "-pipe", "-fno-strict-aliasing", "-g", "-nostdinc",
    f"-I{KOBJ}", f"-I{SRC}/sys", f"-I{SRC}/sys/contrib/ck/include",
    f"-I{SRC}/sys/contrib/libfdt", f"-I{SRC}/sys/contrib/device-tree/include",
    "-D_KERNEL", "-DHAVE_KERNEL_OPTION_HEADERS", "-include", f"{KOBJ}/opt_global.h",
    "-fno-common", '-DLINUX_DTS_VERSION="7.1"',
    "-mstack-protector-guard=sysreg", "-mstack-protector-guard-reg=sp_el0",
    "-mstack-protector-guard-offset=0", "-fno-omit-frame-pointer",
    "-mno-omit-leaf-frame-pointer",
    f"-fdebug-prefix-map=./machine={SRC}/sys/arm64/include",
    "-mgeneral-regs-only", "-ffixed-x18", "-mbranch-protection=standard",
    "-mno-outline-atomics", "-ffreestanding", "-fwrapv", "-fstack-protector-strong",
    "-ftrivial-auto-var-init=zero", "-DKERN_INIT_ALL", "-gdwarf-4",
    "-ffunction-sections", "-fdata-sections", "-fpatchable-function-entry=2,0",
    "-Wall", "-Wstrict-prototypes", "-Wmissing-prototypes", "-Wpointer-arith",
    "-Wcast-qual", "-Wundef", "-Wno-pointer-sign", "-D__printf__=__freebsd_kprintf__",
    "-Wmissing-include-dirs", "-fdiagnostics-show-option", "-Wno-unknown-pragmas",
    "-Wswitch", "-Wno-error=tautological-compare", "-Wno-error=empty-body",
    "-Wno-error=parentheses-equality", "-Wno-error=unused-function",
    "-Wno-error=pointer-sign", "-Wno-error=shift-negative-value",
    "-Wno-address-of-packed-member", "-Wno-format-zero-length", "-std=gnu17", "-Werror",
]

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
\t    MACHINE_ARCH " w3_opifex_v1";"""
assert old_kmib in kmib_orig
(kern_base_dir / "kern_mib.c").write_text(kmib_orig)
(kern_patch_dir / "kern_mib.c").write_text(kmib_orig.replace(old_kmib, new_kmib, 1))

run_host(kern_flags + [f"-ffile-prefix-map={kern_base_dir}=ksrc", str(kern_base_dir / "kern_mib.c"), "-o", str(kern_base_dir / "kern_mib.o")], cwd=KOBJ)
run_host(kern_flags + [f"-ffile-prefix-map={kern_patch_dir}=ksrc", str(kern_patch_dir / "kern_mib.c"), "-o", str(kern_patch_dir / "kern_mib.o")], cwd=KOBJ)

klp_ko = WORK / "w3_opifex_v1.klp.ko"
klp_sig = WORK / "w3_opifex_v1.sig"
run_host([
    ATRIUM_KLP, "build",
    "--base-dir", str(kern_base_dir),
    "--patched-dir", str(kern_patch_dir),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--name", "kern-mib-w3-v1",
    "--output", str(klp_ko),
])
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(klp_ko),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--key", str(boot_priv),
    "--epoch", "1",
    "--kind", "klp",
    "--output", str(klp_sig),
])

# Build signed Atrium Opifex catalog carrying `org.atrium.klp.w3-v1`
atrium_cat = WORK / "atrium_cat"
run_host([
    OPIFEX_HOST, "catalog", "root-new", str(atrium_cat),
    "--name", "Atrium",
    "--root", str(root_priv),
    "--catalog", str(cat_priv),
    "--platform", str(plat_priv),
    "--boot", str(boot_priv),
    "--threshold", "1",
])
run_host([OPIFEX_HOST, "catalog", "root-sign", str(atrium_cat), "--key", str(root_priv)])

klp_insula_tmp = WORK / "w3-v1.insula"
run_host([
    OPIFEX_HOST, "catalog", "klp-add", str(atrium_cat),
    "--id", "org.atrium.klp.w3-v1",
    "--arch", "aarch64",
    "--ko", str(klp_ko),
    "--sig", str(klp_sig),
    "--archive", str(klp_insula_tmp),
    "--url", "https://atrium.local/klp/w3-v1.insula",
])
run_host([OPIFEX_HOST, "catalog", "head", str(atrium_cat), "--key", str(cat_priv), "--days", "14"])
klp_insula_sha = hashlib.sha256(klp_insula_tmp.read_bytes()).hexdigest()
(WORK / "klp_archive_sha.txt").write_text(klp_insula_sha + "\n")

# Build Slot B signed `atrium-boot-manifest/1` bundle
slot_b_bundle = WORK / "slot_b_bundle"
slot_b_kdir = slot_b_bundle / "boot/kernel"
slot_b_kdir.mkdir(parents=True)
shutil.copy2(KERNEL_BIN, slot_b_kdir / "kernel")
shutil.copy2(ATRIUM_KSIG_KO, slot_b_kdir / "atrium_ksig.ko")
(slot_b_kdir / "slot-b.tag").write_text("atrium-w3-slot-b-r2\n")

boot_files = [
    ("/boot/kernel/atrium_ksig.ko", hashlib.sha256((slot_b_kdir / "atrium_ksig.ko").read_bytes()).hexdigest()),
    ("/boot/kernel/kernel", hashlib.sha256((slot_b_kdir / "kernel").read_bytes()).hexdigest()),
    ("/boot/kernel/slot-b.tag", hashlib.sha256((slot_b_kdir / "slot-b.tag").read_bytes()).hexdigest()),
]
boot_files.sort(key=lambda x: x[0])
manifest_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-w3-slotB"]
for p, h in boot_files:
    manifest_lines.append(f"file {p} {h}")
manifest_lines.append("allow-tunable kern.hz")
manifest_text = "\n".join(manifest_lines) + "\n"
boot_manifest_p = WORK / "boot-b.manifest"
boot_manifest_p.write_text(manifest_text)
der_sig = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(boot_manifest_p)])
sig_b64 = base64.b64encode(der_sig).decode("ascii")
(WORK / "boot-b.manifest.sig").write_text(f"{boot_key_id} {sig_b64}\n")

add_row("host_fixtures", 0, f"fresco v1/v2/tampered/wrongkey/rogue, w3_opifex_v1.klp.ko, catalog sha={klp_insula_sha[:16]}..., boot-b.manifest signed")

# ---------------------------------------------------------------------------
# 2. Host negative Opifex checks: third-party & non-"boot" key KLP refusal
# ---------------------------------------------------------------------------
third_cat = WORK / "third_cat"
third_keys = WORK / "third_keys"
run_host([OPIFEX_HOST, "catalog", "init", str(third_cat), "--name", "CommunityApps", "--keys", str(third_keys), "--roots", "1", "--threshold", "1"])
neg_third = run_host([
    OPIFEX_HOST, "catalog", "klp-add", str(third_cat),
    "--id", "org.thirdparty.klp.rogue", "--arch", "aarch64",
    "--ko", str(klp_ko), "--sig", str(klp_sig),
    "--archive", str(WORK / "rogue.insula"),
    "--url", "https://rogue.example/rogue.insula",
], check=False)

# Also verify `klp-add` and `catalog sync` refuse a KLP signed by a non-"boot" ("platform") key
plat_klp_sig = WORK / "plat_signed_klp.sig"
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(klp_ko), "--target-elf", str(KERNEL_FULL), "--target-name", "kernel",
    "--key", str(plat_priv), "--epoch", "2", "--kind", "klp",
    "--output", str(plat_klp_sig),
])
neg_nonboot_add = run_host([
    OPIFEX_HOST, "catalog", "klp-add", str(atrium_cat),
    "--id", "org.atrium.klp.plat-smuggle", "--arch", "aarch64",
    "--ko", str(klp_ko), "--sig", str(plat_klp_sig),
    "--archive", str(WORK / "plat-smuggle.insula"),
    "--url", "https://atrium.local/klp/plat-smuggle.insula",
], check=False)

# Tamper synced root copy so boot_pub has role="platform" instead of "boot", then sync
bad_root_toml = (atrium_cat / "root.toml").read_text().replace('roles = ["boot"]', 'roles = ["platform"]\nprefixes = ["org.atrium."]\nkinds = ["app"]')
bad_root_p = WORK / "bad_root.toml"
bad_root_p.write_text(bad_root_toml)
neg_sync_state = WORK / "neg_sync_state"
neg_sync = run_host([
    OPIFEX_HOST, "catalog", "sync", str(neg_sync_state),
    "--from", str(atrium_cat), "--root", str(bad_root_p),
], check=False)

if neg_third.returncode != 0 and neg_nonboot_add.returncode != 0 and neg_sync.returncode != 0:
    add_row(
        "host_opifex_klp_refusals",
        0,
        "opifex refused third-party klp-add, non-boot platform-signed klp-add, and catalog sync without boot role",
    )
else:
    add_row(
        "host_opifex_klp_refusals",
        1,
        f"third_rc={neg_third.returncode} add_rc={neg_nonboot_add.returncode} sync_rc={neg_sync.returncode}",
    )

# ---------------------------------------------------------------------------
# 3. Pack STAGE_TAR
# ---------------------------------------------------------------------------
tmp_stage = WORK / "tar_stage"
tmp_stage.mkdir(parents=True)
stage_items = [
    ("kernel", KERNEL_BIN, False),
    ("atrium_ksig.ko", ATRIUM_KSIG_KO, False),
    ("klpctl", Path(KLPCTL), True),
    ("atrium-liveupd", Path(LIVEUPD), True),
    ("opifex", Path(OPIFEX), True),
    ("opifexd", Path(OPIFEXD), True),
    ("opifex-check", Path(OPIFEX_CHECK), True),
    ("atrium-ab-commit", Path(RC_AB_COMMIT), False),
    ("boot_pub.pem", boot_pub, False),
    ("boot_keys_tunable.txt", WORK / "boot_keys_tunable.txt", False),
    ("klp_archive_sha.txt", WORK / "klp_archive_sha.txt", False),
    ("w3-v1.insula", klp_insula_tmp, False),
    ("boot-b.manifest", boot_manifest_p, False),
    ("boot-b.manifest.sig", WORK / "boot-b.manifest.sig", False),
]

with tarfile.open(STAGE_TAR, "w") as tf:
    for arcname, src_path, do_strip in stage_items:
        dst = tmp_stage / arcname
        shutil.copy2(src_path, dst)
        if do_strip:
            subprocess.run([LLVM_STRIP, "--strip-debug", str(dst)], check=True)
        tf.add(dst, arcname=arcname)
    for variant, d in kmod_dirs.items():
        for f in sorted(d.iterdir()):
            tf.add(f, arcname=f"kmods/{variant}/{f.name}")
    tf.add(atrium_cat, arcname="atrium_cat")
    tf.add(slot_b_bundle, arcname="slot_b_bundle")

sz = STAGE_TAR.stat().st_size
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)


# ---------------------------------------------------------------------------
# 4. Boot disposable cloned Vaahana arm64 HVF VM & run multi-reboot E2E gate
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


def send_cmd(proc, reader, cmd, marker, timeout_s=180):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i + 16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")


def reboot_and_login(proc, reader, timeout_s=240):
    p_reb = reader.pos()
    proc.stdin.write(b"shutdown -r now\r")
    proc.stdin.flush()
    _, p_login = reader.wait_for(rb"login:", timeout_s, start_pos=p_reb)
    proc.stdin.write(b"root\r")
    proc.stdin.flush()
    reader.wait_for(rb"root@.*#", 60, start_pos=p_login)


def run_guest_block(proc, reader, name, script_body, timeout_s=180):
    b64 = base64.b64encode(script_body.encode()).decode()
    path = f"/var/tmp/w3/{name}.sh"
    send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > {path} && chmod 755 {path}", f"WR_{name}", 60)
    out = send_cmd(proc, reader, f"sh {path}; echo {name}_RC=$?", f"RUN_{name}", timeout_s)
    (EVIDENCE_DIR / f"guest-{name}.log").write_text(out)
    return out


lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
poweroff_rc = -1
try:
    subprocess.run(["cp", "-c", BASE_RAW, str(RUN_RAW)], check=True)
    vmm_cmd = [VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4", "--disk", str(RUN_RAW), "--disk", str(STAGE_TAR)]
    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p0)

        prep_cmd = (
            "mkdir -p /var/tmp/w3 /boot/kernel.A /boot/loader.conf.d /boot/modules /usr/local/bin /usr/local/libexec "
            "/etc/atrium/opifex /etc/rc.d /atrium/sockets/opifex /var/lib/atrium /var/db/atrium/opifex/dl /var/db/atrium/liveupd/private && "
            "tar xf /dev/vtbd1 -C /var/tmp/w3 && "
            "cp /var/tmp/w3/kernel /var/tmp/w3/atrium_ksig.ko /boot/kernel.A/ && "
            "chmod 555 /boot/kernel.A/kernel /boot/kernel.A/atrium_ksig.ko && "
            "install -m 0755 /var/tmp/w3/klpctl /sbin/klpctl && "
            "install -m 0755 /var/tmp/w3/atrium-liveupd /usr/local/bin/atrium-liveupd && "
            "install -m 0755 /var/tmp/w3/opifex /usr/local/bin/opifex && "
            "install -m 0755 /var/tmp/w3/opifexd /usr/local/bin/opifexd && "
            "install -m 0755 /var/tmp/w3/opifex-check /usr/local/libexec/opifex-check && "
            "install -m 0555 /var/tmp/w3/atrium-ab-commit /etc/rc.d/atrium-ab-commit && "
            "install -m 0644 /var/tmp/w3/boot_pub.pem /etc/atrium/boot-keys.pem && "
            "install -m 0644 /var/tmp/w3/atrium_cat/root.toml /etc/atrium/opifex/root.toml && "
            "(pw groupshow _opifex >/dev/null 2>&1 || pw groupadd _opifex -g 65041) && "
            "(pw usershow _opifex >/dev/null 2>&1 || pw useradd _opifex -u 65041 -g _opifex -d /nonexistent -s /usr/sbin/nologin) && "
            "SHA=$(cat /var/tmp/w3/klp_archive_sha.txt) && "
            "install -m 0644 /var/tmp/w3/w3-v1.insula \"/var/db/atrium/opifex/dl/${SHA}.insula\" && "
            "rm -f /boot/nextboot.conf && "
            "printf 'kernel=\"kernel.A\"\\n' > /boot/loader.conf.d/atrium-ab.conf && "
            "KVAL=$(cat /var/tmp/w3/boot_keys_tunable.txt) && "
            "printf 'module_path=\"/boot/kernel;/boot/modules\"\\natrium_ksig_load=\"YES\"\\nkern.klp.boot_keys=\"%s\"\\n' \"$KVAL\" > /boot/loader.conf && "
            "sysrc atrium_ab_commit_enable=NO >/dev/null 2>&1 || printf 'atrium_ab_commit_enable=\"NO\"\\n' >> /etc/rc.conf && "
            "echo STAGE_OK"
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 120)
        if not re.search(r"^STAGE_OK\r?$", prep_out, re.M):
            raise RuntimeError(f"staging failed:\n{prep_out}")

        # Reboot into Slot A (/boot/kernel.A/kernel)
        reboot_and_login(proc, reader)

        phase1_script = r"""#!/bin/sh
set -u
D=/var/tmp/w3
RES=$D/guest_results.tsv
rm -f "$RES"
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$3"; }

# 1. Boot Slot A verification
UMACH=$(uname -m)
KIDENT=$(uname -i)
KFILE=$(sysctl -n kern.bootfile)
EN=$(sysctl -n kern.klp.enabled 2>/dev/null || echo ERR)
RS=$(sysctl -n kern.klp.require_sig 2>/dev/null || echo ERR)
VR=$(sysctl -n kern.klp.verifier_registered 2>/dev/null || echo ERR)
KS=$(sysctl -n kern.atrium_ksig.registered 2>/dev/null || echo ERR)
KSD=$(sysctl -n kern.atrium_ksig.kld_registered 2>/dev/null || echo ERR)
if [ "$UMACH" = "arm64" ] && [ "$KIDENT" = "ATRIUM-NODEBUG" ] && [ "$KFILE" = "/boot/kernel.A/kernel" ] && \
   [ "$EN" = "1" ] && [ "$RS" = "1" ] && [ "$VR" = "1" ] && [ "$KS" = "1" ] && [ "$KSD" = "1" ]; then
    rec "boot_slot_a_atrium" 0 "uname -m=$UMACH uname -i=$KIDENT bootfile=$KFILE klp=1 ksig_kld=1"
else
    rec "boot_slot_a_atrium" 1 "m=$UMACH i=$KIDENT bf=$KFILE en=$EN rs=$RS vr=$VR ks=$KS ksd=$KSD"
fi

# 2. kern_linker.c signed-kmod gate under kern.kld.require_sig=1 & securelevel=1
sysctl kern.kld.require_sig=1 >/dev/null
sysctl kern.securelevel=1 >/dev/null
KLD_RS=$(sysctl -n kern.kld.require_sig)
SL=$(sysctl -n kern.securelevel)
LOWER_OUT=$(sysctl kern.kld.require_sig=0 2>&1)
LOWER_RC=$?
UNLOAD_KSIG_OUT=$(kldunload atrium_ksig 2>&1)
UNLOAD_KSIG_RC=$?
if [ "$KLD_RS" = "1" ] && [ "$SL" = "1" ] && [ $LOWER_RC -ne 0 ] && [ $UNLOAD_KSIG_RC -ne 0 ]; then
    rec "kld_require_sig_securelevel_lockin" 0 "require_sig=1 securelevel=1 locked in; lower_rc=$LOWER_RC ksig_unload_rc=$UNLOAD_KSIG_RC"
else
    rec "kld_require_sig_securelevel_lockin" 1 "kld_rs=$KLD_RS sl=$SL lower_rc=$LOWER_RC ksig_unload_rc=$UNLOAD_KSIG_RC ($LOWER_OUT / $UNLOAD_KSIG_OUT)"
fi

kldstat -q -n fresco && kldunload fresco >/dev/null 2>&1 || true
kldstat -q -n rogue_unsigned && kldunload rogue_unsigned >/dev/null 2>&1 || true

OUT_UNS=$(kldload "$D/kmods/rogue/rogue_unsigned.ko" 2>&1)
RC_UNS=$?
if [ $RC_UNS -ne 0 ] && ! kldstat -q -n rogue_unsigned; then
    rec "kld_neg_unsigned_refused" 0 "refused unsigned kmod (rc=$RC_UNS): $OUT_UNS"
else
    rec "kld_neg_unsigned_refused" 1 "rc=$RC_UNS out=$OUT_UNS"
fi

OUT_TAMP=$(kldload "$D/kmods/tampered/fresco.ko" 2>&1)
RC_TAMP=$?
if [ $RC_TAMP -ne 0 ] && ! kldstat -q -n fresco; then
    rec "kld_neg_tampered_refused" 0 "refused 1-byte tampered kmod (rc=$RC_TAMP): $OUT_TAMP"
else
    rec "kld_neg_tampered_refused" 1 "rc=$RC_TAMP out=$OUT_TAMP"
fi

OUT_WK=$(kldload "$D/kmods/wrongkey/fresco.ko" 2>&1)
RC_WK=$?
if [ $RC_WK -ne 0 ] && ! kldstat -q -n fresco; then
    rec "kld_neg_wrongkey_refused" 0 "refused wrong-key signed kmod (rc=$RC_WK): $OUT_WK"
else
    rec "kld_neg_wrongkey_refused" 1 "rc=$RC_WK out=$OUT_WK"
fi

OUT_V1=$(kldload "$D/kmods/v1/fresco.ko" 2>&1)
RC_V1=$?
FV1=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
OK_V1=$(sysctl -n kern.kld.verifies_ok 2>/dev/null || echo 0)
if [ $RC_V1 -eq 0 ] && kldstat -q -n fresco && [ "$FV1" = "1" ] && [ "$OK_V1" -ge 1 ]; then
    rec "kld_pos_signed_v1_load" 0 "signed fresco.ko v1 loaded at securelevel=1 (version=$FV1 verifies_ok=$OK_V1)"
else
    rec "kld_pos_signed_v1_load" 1 "rc=$RC_V1 fv1=$FV1 ok=$OK_V1 out=$OUT_V1"
fi

OUT_UNL=$(kldunload fresco 2>&1)
RC_UNL=$?
OUT_V2=$(kldload "$D/kmods/v2/fresco.ko" 2>&1)
RC_V2=$?
FV2=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
OK_V2=$(sysctl -n kern.kld.verifies_ok 2>/dev/null || echo 0)
if [ $RC_UNL -eq 0 ] && [ $RC_V2 -eq 0 ] && kldstat -q -n fresco && [ "$FV2" = "2" ] && [ "$OK_V2" -ge 2 ]; then
    rec "kld_pos_signed_v2_hotswap" 0 "unloaded v1 & loaded signed v2 at securelevel=1 (version=$FV2 verifies_ok=$OK_V2)"
else
    rec "kld_pos_signed_v2_hotswap" 1 "unl_rc=$RC_UNL v2_rc=$RC_V2 fv2=$FV2 ok=$OK_V2 ($OUT_UNL / $OUT_V2)"
fi
kldstat -q -n fresco && kldunload fresco >/dev/null 2>&1 || true

# 3. End-to-End Opifex Catalog -> opifexd -> atrium-liveupd -> /dev/klp
OPIFEX_DAILY=0 PRAECO_SOCKET=none OPIFEX_SHEET_UID=none \
    daemon -f -P "$D/opifexd.pid" -o "$D/opifexd.log" /usr/local/bin/opifexd
i=0; while [ $i -lt 50 ] && [ ! -S /atrium/sockets/opifex/opifex.sock ]; do sleep 0.1; i=$((i + 1)); done

SYNC_OUT=$(/usr/local/bin/opifex sync "$D/atrium_cat" 2>&1)
SYNC_RC=$?
if [ $SYNC_RC -eq 0 ] && echo "$SYNC_OUT" | grep -q "1 klp"; then
    rec "opifex_sync_klp_catalog" 0 "$SYNC_OUT"
else
    rec "opifex_sync_klp_catalog" 1 "rc=$SYNC_RC out=$SYNC_OUT"
fi

LIST_OUT=$(/usr/local/bin/opifex klp-list 2>&1)
LIST_RC=$?
if [ $LIST_RC -eq 0 ] && echo "$LIST_OUT" | grep -q "org.atrium.klp.w3-v1" && echo "$LIST_OUT" | grep -q "pending"; then
    rec "opifex_klp_list_pending" 0 "$(echo "$LIST_OUT" | tr '\n' ';')"
else
    rec "opifex_klp_list_pending" 1 "rc=$LIST_RC out=$LIST_OUT"
fi

APPLY_OUT=$(/usr/local/bin/opifex klp-apply org.atrium.klp.w3-v1 2>&1)
APPLY_RC=$?
SUPP=$(sysctl -n kern.supported_archs 2>/dev/null || echo ERR)
STAT_JSON=$(cat /var/db/atrium/liveupd/status.json 2>/dev/null || echo "")
if [ $APPLY_RC -eq 0 ] && [ "$SUPP" = "aarch64 w3_opifex_v1" ] && \
   echo "$STAT_JSON" | grep -q '"kern-mib-w3-v1"' && echo "$STAT_JSON" | grep -q '"active_count":1'; then
    rec "opifex_klp_apply_e2e" 0 "supported_archs='$SUPP'; status.json updated"
else
    rec "opifex_klp_apply_e2e" 1 "rc=$APPLY_RC supp='$SUPP' out=$APPLY_OUT stat=$STAT_JSON"
fi

LIST2_OUT=$(/usr/local/bin/opifex klp-list 2>&1)
LIST2_RC=$?
if [ $LIST2_RC -eq 0 ] && echo "$LIST2_OUT" | grep -q "org.atrium.klp.w3-v1" && echo "$LIST2_OUT" | grep -q "applied"; then
    rec "opifex_klp_applied_status" 0 "$(echo "$LIST2_OUT" | tr '\n' ';')"
else
    rec "opifex_klp_applied_status" 1 "rc=$LIST2_RC out=$LIST2_OUT"
fi

[ -f "$D/opifexd.pid" ] && kill "$(cat "$D/opifexd.pid")" 2>/dev/null || true

# 4a. Stage Slot B via atrium-liveupd stage-ab
STAGE1_OUT=$(/usr/local/bin/atrium-liveupd stage-ab \
    --bundle-dir "$D/slot_b_bundle" \
    --manifest "$D/boot-b.manifest" \
    --sig "$D/boot-b.manifest.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --reason "w3 e2e slot B trial 1" 2>&1)
STAGE1_RC=$?
NB_TXT=$(cat /boot/nextboot.conf 2>/dev/null | tr '\n' ' ')
ST1=$(cat /var/db/atrium/liveupd/status.json 2>/dev/null || echo "")
if [ $STAGE1_RC -eq 0 ] && echo "$NB_TXT" | grep -q 'nextboot_enable="YES"' && \
   echo "$NB_TXT" | grep -q 'kernel="kernel.B"' && [ -f /boot/kernel.B/kernel ] && \
   [ -f /boot/kernel.B/atrium_ksig.ko ] && [ -f /boot/kernel.B/slot-b.tag ] && \
   echo "$ST1" | grep -q '"reboot_required":true'; then
    rec "ab_stage_b_trial1" 0 "$STAGE1_OUT"
else
    rec "ab_stage_b_trial1" 1 "rc=$STAGE1_RC nb='$NB_TXT' st='$ST1' out=$STAGE1_OUT"
fi
"""
        run_guest_block(proc, reader, "phase1", phase1_script, 180)

        # Reboot 1: should boot into Slot B via nextboot.conf
        reboot_and_login(proc, reader)

        phase2_script = r"""#!/bin/sh
set -u
D=/var/tmp/w3
RES=$D/guest_results.tsv
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$3"; }

KFILE=$(sysctl -n kern.bootfile)
EN=$(sysctl -n kern.klp.enabled 2>/dev/null || echo ERR)
VR=$(sysctl -n kern.klp.verifier_registered 2>/dev/null || echo ERR)
TAG=$(cat /boot/kernel.B/slot-b.tag 2>/dev/null || echo ERR)
if [ "$KFILE" = "/boot/kernel.B/kernel" ] && [ "$EN" = "1" ] && [ "$VR" = "1" ] && [ "$TAG" = "atrium-w3-slot-b-r2" ]; then
    rec "ab_reboot1_in_slot_b" 0 "bootfile=$KFILE tag=$TAG klp=1 verifier=1"
else
    rec "ab_reboot1_in_slot_b" 1 "bf=$KFILE en=$EN vr=$VR tag=$TAG"
fi

if [ -x /usr/bin/false ]; then
    FALSE_BIN=/usr/bin/false
else
    printf '#!/bin/sh\nexit 1\n' > "$D/fail-health.sh"
    chmod 0755 "$D/fail-health.sh"
    FALSE_BIN="$D/fail-health.sh"
fi
FAIL_OUT=$(/usr/local/bin/atrium-liveupd commit-ab --health-cmd "$FALSE_BIN" 2>&1)
FAIL_RC=$?
ABCONF=$(cat /boot/loader.conf.d/atrium-ab.conf 2>/dev/null | tr '\n' ' ')
ABSTAT=$(/usr/local/bin/atrium-liveupd ab-status --json 2>&1)
if [ $FAIL_RC -ne 0 ] && echo "$FAIL_OUT" | grep -q "exited with" && echo "$ABCONF" | grep -q 'kernel="kernel.A"' && [ ! -e /boot/nextboot.conf ] && \
   echo "$ABSTAT" | grep -q '"active_slot":"A"' && echo "$ABSTAT" | grep -q '"last_failed_slot":"B"'; then
    rec "ab_commit_failed_keeps_a" 0 "health-fail ($FALSE_BIN) rc=$FAIL_RC kept atrium-ab.conf=kernel.A, nextboot cleared"
else
    rec "ab_commit_failed_keeps_a" 1 "rc=$FAIL_RC conf='$ABCONF' nb=$(ls -l /boot/nextboot.conf 2>&1) abstat='$ABSTAT' out=$FAIL_OUT"
fi
"""
        run_guest_block(proc, reader, "phase2", phase2_script, 120)

        # Reboot 2: must automatically fall back to Slot A
        reboot_and_login(proc, reader)

        phase3_script = r"""#!/bin/sh
set -u
D=/var/tmp/w3
RES=$D/guest_results.tsv
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$3"; }

KFILE=$(sysctl -n kern.bootfile)
if [ "$KFILE" = "/boot/kernel.A/kernel" ]; then
    rec "ab_auto_fallback_to_a" 0 "auto fallback restored bootfile=$KFILE"
else
    rec "ab_auto_fallback_to_a" 1 "expected /boot/kernel.A/kernel got $KFILE"
fi

STAGE2_OUT=$(/usr/local/bin/atrium-liveupd stage-ab \
    --bundle-dir "$D/slot_b_bundle" \
    --manifest "$D/boot-b.manifest" \
    --sig "$D/boot-b.manifest.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --reason "w3 e2e slot B healthy trial" 2>&1)
STAGE2_RC=$?
NB_TXT=$(cat /boot/nextboot.conf 2>/dev/null | tr '\n' ' ')
ST2=$(cat /var/db/atrium/liveupd/status.json 2>/dev/null || echo "")
if [ $STAGE2_RC -eq 0 ] && echo "$NB_TXT" | grep -q 'kernel="kernel.B"' && echo "$ST2" | grep -q '"reboot_required":true'; then
    rec "ab_stage_b_trial2" 0 "$STAGE2_OUT"
else
    rec "ab_stage_b_trial2" 1 "rc=$STAGE2_RC nb='$NB_TXT' st='$ST2' out=$STAGE2_OUT"
fi
"""
        run_guest_block(proc, reader, "phase3", phase3_script, 120)

        # Reboot 3: boot into Slot B and run healthy commit (via rc.d script)
        reboot_and_login(proc, reader)

        phase4_script = r"""#!/bin/sh
set -u
D=/var/tmp/w3
RES=$D/guest_results.tsv
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$3"; }

KFILE=$(sysctl -n kern.bootfile)
if [ "$KFILE" = "/boot/kernel.B/kernel" ]; then
    rec "ab_reboot3_in_slot_b" 0 "bootfile=$KFILE"
else
    rec "ab_reboot3_in_slot_b" 1 "expected /boot/kernel.B/kernel got $KFILE"
fi

COMM_OUT=$(sh /etc/rc.d/atrium-ab-commit onestart 2>&1)
COMM_RC=$?
ABCONF=$(cat /boot/loader.conf.d/atrium-ab.conf 2>/dev/null | tr '\n' ' ')
ST3=$(cat /var/db/atrium/liveupd/status.json 2>/dev/null || echo "")
ABSTAT=$(/usr/local/bin/atrium-liveupd ab-status --json 2>&1)
if [ $COMM_RC -eq 0 ] && echo "$ABCONF" | grep -q 'kernel="kernel.B"' && [ ! -e /boot/nextboot.conf ] && \
   echo "$ST3" | grep -q '"reboot_required":false' && echo "$ABSTAT" | grep -q '"active_slot":"B"'; then
    rec "ab_commit_healthy_promotes_b" 0 "promoted atrium-ab.conf=kernel.B & reboot_required=false: $COMM_OUT"
else
    rec "ab_commit_healthy_promotes_b" 1 "rc=$COMM_RC conf='$ABCONF' st='$ST3' abstat='$ABSTAT' out=$COMM_OUT"
fi
"""
        run_guest_block(proc, reader, "phase4", phase4_script, 120)

        # Reboot 4: verify Slot B persists cleanly without nextboot.conf
        reboot_and_login(proc, reader)

        phase5_script = r"""#!/bin/sh
set -u
D=/var/tmp/w3
RES=$D/guest_results.tsv
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$3"; }

KFILE=$(sysctl -n kern.bootfile)
EN=$(sysctl -n kern.klp.enabled 2>/dev/null || echo ERR)
VR=$(sysctl -n kern.klp.verifier_registered 2>/dev/null || echo ERR)
KSD=$(sysctl -n kern.atrium_ksig.kld_registered 2>/dev/null || echo ERR)
ABSTAT=$(/usr/local/bin/atrium-liveupd ab-status --json 2>&1)
if [ "$KFILE" = "/boot/kernel.B/kernel" ] && [ "$EN" = "1" ] && [ "$VR" = "1" ] && [ "$KSD" = "1" ] && \
   echo "$ABSTAT" | grep -q '"booted_slot":"B"' && echo "$ABSTAT" | grep -q '"active_slot":"B"'; then
    rec "ab_reboot4_persists_slot_b" 0 "persistent boot in kernel.B ($ABSTAT)"
else
    rec "ab_reboot4_persists_slot_b" 1 "bf=$KFILE en=$EN vr=$VR ksd=$KSD abstat='$ABSTAT'"
fi
"""
        run_guest_block(proc, reader, "phase5", phase5_script, 120)

        dump_out = send_cmd(
            proc,
            reader,
            "echo '---RESULTS_BEGIN---'; cat /var/tmp/w3/guest_results.tsv; echo '---RESULTS_END---'; "
            "echo '---STATUS_JSON---'; cat /var/db/atrium/liveupd/status.json; echo ''; "
            "echo '---AB_STATUS---'; /usr/local/bin/atrium-liveupd ab-status --json; "
            "echo '---OPIFEXD_LOG---'; tail -n 40 /var/tmp/w3/opifexd.log",
            "GDUMP",
            60,
        )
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
add_row("psci_poweroff", poweroff_rc, "PSCI SYSTEM_OFF clean poweroff")
add_row("disposable_cleanup", cleanup_ok, "disposable-vm-cleanup.py removed RUN_RAW and stage tar cleaned")

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
PY
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "bootless-w3-e2e gate runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
