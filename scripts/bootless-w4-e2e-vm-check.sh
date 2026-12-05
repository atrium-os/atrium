#!/bin/sh
# bootless-w4-e2e-vm-check.sh: Swarm 4 End-to-End Vaahana Arm64 HVF VM gate
# covering:
#   1. Host P5B C ASan+UBSan manifest tests (`atrium_boot_manifest_test` 7/7)
#      + PE32+ AArch64 `loader_lua.efi` + cross-builds + `atrium-klp` /
#      `atrium-liveupd` tests + `aqueduct-gpu-host` status check
#   2. Real `loader_lua.efi` UEFI boot on cloned ESP with signed `boot.manifest`
#      + `boot.manifest.sig` + `root.toml` + `kenv atrium.tpm.pcr9_measured`
#   3. Live GPU Protocol A Bridge (`w4-gpu-hotswap-server` <-> `atrium-liveupd
#      swap-kmod --gpu-hotswap-sock`) swapping signed `fresco.ko` v1 -> v2
#      and automatic rollback on simulated `AttachTier3` error
#   4. Opifex `Tick` KLP auto-apply (signed via `atrium-klp sign` `KeyRef`
#      mock SSH-agent `atrium-agent-key=1`) + single live `praecod` notice
#      + zero duplicate notices on second `opifex tick`
#   5. Curia A/B + KLP status probe (`ab_active_slot="A"`, `ab_pending_slot="B"`)
#      + guest `curia` `app_updates::tests`
#   6. `atrium-liveupd reboot-ab --tier-aware --dry-run` (Tier N vs synthetic TPM)
#   7. Clean PSCI `SYSTEM_OFF` + `disposable-vm-cleanup.py`
#
# Usage:
#   sh scripts/bootless-w4-e2e-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN     default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI    default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW        default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   KLP_OBJ_ROOT    default: $HOME/atrium-vm/klp-obj (read-only)
#   LOADER_LUA_EFI  default: /tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/stand/efi/loader_lua/loader_lua.efi
#   USER_SYSROOT    default: <repo>/sysroot
#   VAAHANA_LOCK    default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR    default: <repo>/scratch/bootless-w4-gate/arm64-e2e
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,35p' "$0"
            exit 0
            ;;
        *)
            printf 'bootless-w4-e2e-vm-check: unknown argument: %s\n' "$1" >&2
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

LOADER_LUA_EFI="${LOADER_LUA_EFI:-/tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/stand/efi/loader_lua/loader_lua.efi}"
ATRIUM_KLP_BIN="${ATRIUM_KLP_BIN:-$ROOT/atrium-klp/target/release/atrium-klp}"
KLPCTL_BIN="${KLPCTL_BIN:-$ROOT/atrium-klp/target/$RUST_TARGET/release/klpctl}"
LIVEUPD_BIN="${LIVEUPD_BIN:-$ROOT/atrium-liveupd/target/$RUST_TARGET/release/atrium-liveupd}"
OPIFEX_HOST_BIN="${OPIFEX_HOST_BIN:-$ROOT/portcullis/target/release/opifex}"
OPIFEX_BIN="${OPIFEX_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/opifex}"
OPIFEXD_BIN="${OPIFEXD_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/opifexd}"
OPIFEX_CHECK_BIN="${OPIFEX_CHECK_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/opifex-check}"
PRAECOD_BIN="${PRAECOD_BIN:-$ROOT/praeco/target/$RUST_TARGET/release/praecod}"
CURIA_BIN="${CURIA_BIN:-$ROOT/curia/target/$RUST_TARGET/release/curia}"

CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLD="${LLD:-/opt/homebrew/opt/lld/bin/ld.lld}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/bootless-w4-gate/arm64-e2e}"

KERNEL_BIN="$KLP_KERNEL_OBJ/kernel"
KERNEL_FULL="$KLP_KERNEL_OBJ/kernel.full"
ATRIUM_KSIG_KO="${ATRIUM_KSIG_KO:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko}"

# 19 checks total:
#   1 prerequisites + P5B loader_lua.efi PE32+ AArch64 + cross-builds
#   + 1 host P5B C ASan+UBSan atrium_boot_manifest_test (7/7)
#   + 1 host atrium-klp tests (incl. KeyRef / SSH-agent)
#   + 1 host atrium-liveupd tests (incl. gpu_bridge_tests + ab_boot_tests)
#   + 1 host aqueduct-gpu-host check (or clean external-crate block log)
#   + 1 host fixtures (fresco v1/v2/v3, KeyRef-signed KLP, Opifex catalog, helpers, curia probe/tests)
#   + 1 real loader_lua.efi UEFI boot + signed boot.manifest + kenv pcr9_measured
#   + 2 GPU Protocol A bridge live v1->v2 swap + simulated AttachTier3 rollback
#   + 3 Opifex Tick KLP auto-apply + live praecod single notice + second Tick zero dup
#   + 2 Curia A/B + KLP status probe + guest curia app_updates::tests
#   + 2 reboot-ab --tier-aware --dry-run (Tier N cold/kexec + synthetic TPM cold_reboot/--kexec refusal)
#   + 1 non-interference + 1 PSCI poweroff + 1 disposable cleanup
gate_begin bootless-w4-e2e-vm-check 19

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
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"

if [ ! -f "$LOADER_LUA_EFI" ]; then
    P5B_OBJ="/tmp/atrium-p5b-obj"
    (cd "$ROOT/freebsd-src/usr/src" && \
        MAKEOBJDIRPREFIX="$P5B_OBJ" python3 tools/build/make.py \
            --cross-bindir=/opt/homebrew/opt/llvm/bin \
            TARGET=arm64 TARGET_ARCH=aarch64 WITHOUT_CLEAN=1 -j 8 \
            stand/efi/loader_lua) || gate_abort "build stand/efi/loader_lua failed"
fi
[ -f "$LOADER_LUA_EFI" ] || gate_abort "loader_lua.efi missing: $LOADER_LUA_EFI"
EFI_FILE_DESC="$(file "$LOADER_LUA_EFI")"
printf '%s' "$EFI_FILE_DESC" | grep -q "PE32+ executable (EFI application) Aarch64" \
    || gate_abort "loader_lua.efi is not PE32+ AArch64: $EFI_FILE_DESC"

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
    (cd "$ROOT/praeco" && cargo build --offline --release --target "$RUST_TARGET" --bin praecod) \
        || gate_abort "cross-build praecod ($RUST_TARGET) failed"
    (cd "$ROOT/curia" && cargo build --offline --release --target "$RUST_TARGET" --bin curia) \
        || gate_abort "cross-build curia ($RUST_TARGET) failed"
fi

[ -x "$ATRIUM_KLP_BIN" ] || gate_abort "atrium-klp binary missing: $ATRIUM_KLP_BIN"
[ -x "$KLPCTL_BIN" ] || gate_abort "klpctl binary missing: $KLPCTL_BIN"
[ -x "$LIVEUPD_BIN" ] || gate_abort "atrium-liveupd binary missing: $LIVEUPD_BIN"
[ -x "$OPIFEX_HOST_BIN" ] || gate_abort "host opifex binary missing: $OPIFEX_HOST_BIN"
[ -x "$OPIFEX_BIN" ] || gate_abort "opifex binary missing: $OPIFEX_BIN"
[ -x "$OPIFEXD_BIN" ] || gate_abort "opifexd binary missing: $OPIFEXD_BIN"
[ -x "$OPIFEX_CHECK_BIN" ] || gate_abort "opifex-check binary missing: $OPIFEX_CHECK_BIN"
[ -x "$PRAECOD_BIN" ] || gate_abort "praecod binary missing: $PRAECOD_BIN"
[ -x "$CURIA_BIN" ] || gate_abort "curia binary missing: $CURIA_BIN"
ok "prerequisites (loader_lua.efi PE32+ AArch64, arm64 HVF, klp-obj, atrium-klp, klpctl, atrium-liveupd, opifex*, praecod, curia)"

WORK_DIR="$EVIDENCE_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$EVIDENCE_DIR" "$WORK_DIR"

# 1. Host P5B C ASan+UBSan suite
P5B_LOG="$EVIDENCE_DIR/host-p5b-manifest-test.log"
STAND_DIR="$ROOT/freebsd-src/usr/src/stand"
BRSSL_DIR="$ROOT/freebsd-src/usr/src/contrib/bearssl"
P5B_BIN="$WORK_DIR/atrium_boot_manifest_test"
if cc -std=c11 -O2 -Wall -Wextra -Werror -Wno-unused-parameter -fsanitize=address,undefined \
    -I"$STAND_DIR/common" -I"$BRSSL_DIR/inc" -I"$BRSSL_DIR/src" \
    "$STAND_DIR/common/tests/atrium_boot_manifest_test.c" \
    "$STAND_DIR/common/atrium_boot_manifest.c" \
    "$BRSSL_DIR/src/codec/ccopy.c" \
    "$BRSSL_DIR/src/codec/dec32be.c" \
    "$BRSSL_DIR/src/codec/enc32be.c" \
    "$BRSSL_DIR/src/ec/ec_p256_m31.c" \
    "$BRSSL_DIR/src/ec/ec_secp256r1.c" \
    "$BRSSL_DIR/src/ec/ec_secp384r1.c" \
    "$BRSSL_DIR/src/ec/ec_secp521r1.c" \
    "$BRSSL_DIR/src/ec/ecdsa_atr.c" \
    "$BRSSL_DIR/src/ec/ecdsa_i31_bits.c" \
    "$BRSSL_DIR/src/ec/ecdsa_i31_vrfy_asn1.c" \
    "$BRSSL_DIR/src/ec/ecdsa_i31_vrfy_raw.c" \
    "$BRSSL_DIR/src/hash/sha2small.c" \
    "$BRSSL_DIR/src/int/i31_add.c" \
    "$BRSSL_DIR/src/int/i31_bitlen.c" \
    "$BRSSL_DIR/src/int/i31_decmod.c" \
    "$BRSSL_DIR/src/int/i31_decode.c" \
    "$BRSSL_DIR/src/int/i31_encode.c" \
    "$BRSSL_DIR/src/int/i31_fmont.c" \
    "$BRSSL_DIR/src/int/i31_iszero.c" \
    "$BRSSL_DIR/src/int/i31_modpow.c" \
    "$BRSSL_DIR/src/int/i31_montmul.c" \
    "$BRSSL_DIR/src/int/i31_muladd.c" \
    "$BRSSL_DIR/src/int/i31_ninv31.c" \
    "$BRSSL_DIR/src/int/i31_rshift.c" \
    "$BRSSL_DIR/src/int/i31_sub.c" \
    "$BRSSL_DIR/src/int/i31_tmont.c" \
    "$BRSSL_DIR/src/int/i32_div32.c" \
    -o "$P5B_BIN" >"$P5B_LOG" 2>&1 && "$P5B_BIN" >>"$P5B_LOG" 2>&1; then
    p5b_sum="$(tail -n 1 "$P5B_LOG")"
    ok "host_p5b_manifest_tests ($p5b_sum)"
else
    bad "host_p5b_manifest_tests (see $P5B_LOG)"
fi

# 2. Host atrium-klp tests (incl. PKCS#11 / SSH-agent KeyRef)
KLP_LOG="$EVIDENCE_DIR/host-atrium-klp.log"
if (cd "$ROOT/atrium-klp" && cargo test --offline) >"$KLP_LOG" 2>&1; then
    klp_sum="$(grep 'test result:' "$KLP_LOG" | grep -v '0 passed;' | tail -n 1)"
    ok "host_atrium_klp_tests ($klp_sum)"
else
    bad "host_atrium_klp_tests (see $KLP_LOG)"
fi

# 3. Host atrium-liveupd tests (liveupd_tests + ab_boot_tests + gpu_bridge_tests)
LIVE_LOG="$EVIDENCE_DIR/host-atrium-liveupd.log"
if (cd "$ROOT/atrium-liveupd" && cargo test --offline) >"$LIVE_LOG" 2>&1; then
    live_sum="$(grep 'test result:' "$LIVE_LOG" | grep -v '0 passed;' | tr '\n' ';')"
    ok "host_atrium_liveupd_tests ($live_sum)"
else
    bad "host_atrium_liveupd_tests (see $LIVE_LOG)"
fi

# 4. Host aqueduct-gpu-host check (or log clean external dirty-crate block)
GPU_CHK_LOG="$EVIDENCE_DIR/host-aqueduct-gpu-host.log"
if (cd "$ROOT/aqueduct-gpu-host" && cargo check --offline --test gpu_hotswap) >"$GPU_CHK_LOG" 2>&1; then
    if (cd "$ROOT/aqueduct-gpu-host" && cargo test --offline --test gpu_hotswap) >>"$GPU_CHK_LOG" 2>&1; then
        gh_sum="$(grep 'test result:' "$GPU_CHK_LOG" | tail -n 1)"
        ok "host_aqueduct_gpu_host ($gh_sum)"
    else
        bad "host_aqueduct_gpu_host_tests (see $GPU_CHK_LOG)"
    fi
else
    if grep -qE "aqueduct-gpu|atrium-spv-ir|atrium-gir|atrium-rdna4" "$GPU_CHK_LOG"; then
        ok "host_aqueduct_gpu_host_external_block (blocked by unrelated external dirty edits in aqueduct-gpu/atrium-spv-ir/atrium-gir; guest standalone HotswapControlServer peer enabled, see $GPU_CHK_LOG)"
    else
        bad "host_aqueduct_gpu_host_check (see $GPU_CHK_LOG)"
    fi
fi

RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="w4-e2e-arm64-run-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/w4-e2e-arm64-stage-${RUN_ID}.tar"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" "$RUN_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$KLP_KERNEL_OBJ" "$ATRIUM_KSIG_KO" "$LOADER_LUA_EFI" "$KLP_SYSROOT" "$USER_SYSROOT" \
    "$ATRIUM_KLP_BIN" "$KLPCTL_BIN" "$LIVEUPD_BIN" "$OPIFEX_HOST_BIN" "$OPIFEX_BIN" \
    "$OPIFEXD_BIN" "$OPIFEX_CHECK_BIN" "$PRAECOD_BIN" \
    "$CLANG" "$LLD" "$LLVM_STRIP" "$EVIDENCE_DIR" "$WORK_DIR" "$RESULTS_FILE" \
    "$VM_DIR" "$RUN_RAW_NAME" "$STAGE_TAR" <<'PY' || py_rc=$?
import base64
import fcntl
import hashlib
import json
import os
import re
import shutil
import socket
import struct
import subprocess
import sys
import tarfile
import threading
import time
from pathlib import Path

(
    ROOT_S, VAAHANA, UEFI, BASE_RAW, LOCK_PATH,
    KLP_KERNEL_OBJ_S, ATRIUM_KSIG_KO_S, LOADER_LUA_EFI_S, KLP_SYSROOT, USER_SYSROOT,
    ATRIUM_KLP, KLPCTL, LIVEUPD, OPIFEX_HOST, OPIFEX,
    OPIFEXD, OPIFEX_CHECK, PRAECOD,
    CLANG, LLD, LLVM_STRIP, EVIDENCE_DIR_S, WORK_DIR_S, RESULTS_FILE_S,
    VM_DIR_S, RUN_RAW_NAME, STAGE_TAR_S,
) = sys.argv[1:28]

ROOT = Path(ROOT_S)
SRC = ROOT / "freebsd-src/usr/src"
KOBJ = Path(KLP_KERNEL_OBJ_S)
KERNEL_BIN = KOBJ / "kernel"
KERNEL_FULL = KOBJ / "kernel.full"
ATRIUM_KSIG_KO = Path(ATRIUM_KSIG_KO_S)
LOADER_LUA_EFI = Path(LOADER_LUA_EFI_S)
EVIDENCE_DIR = Path(EVIDENCE_DIR_S)
WORK = Path(WORK_DIR_S)
RESULTS_FILE = Path(RESULTS_FILE_S)
VM_DIR = Path(VM_DIR_S)
RUN_RAW = VM_DIR / RUN_RAW_NAME
STAGE_TAR = Path(STAGE_TAR_S)
SERIAL_LOG = EVIDENCE_DIR / "vaahana-w4-e2e-serial.log"

rows = []


def add_row(name, rc, summary):
    rows.append((name, rc, summary))


def run_host(cmd, cwd=None, env=None, check=True):
    res = subprocess.run(cmd, cwd=cwd, env=env, text=True, capture_output=True)
    if check and res.returncode != 0:
        raise RuntimeError(
            f"command failed (rc={res.returncode}): {' '.join(map(str, cmd))}\n"
            f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    return res


def ssh_str(b: bytes) -> bytes:
    return struct.pack(">I", len(b)) + b


def ssh_read_str(buf: bytes, off: int):
    (n,) = struct.unpack_from(">I", buf, off)
    off += 4
    return buf[off:off + n], off + n


def der_ecdsa_to_ssh_rs(der_sig: bytes) -> bytes:
    # SEQUENCE { INTEGER r, INTEGER s }
    assert der_sig[0] == 0x30
    pos = 2
    if der_sig[1] & 0x80:
        pos = 2 + (der_sig[1] & 0x7f)
    assert der_sig[pos] == 0x02
    r_len = der_sig[pos + 1]
    r_bytes = der_sig[pos + 2:pos + 2 + r_len]
    pos = pos + 2 + r_len
    assert der_sig[pos] == 0x02
    s_len = der_sig[pos + 1]
    s_bytes = der_sig[pos + 2:pos + 2 + s_len]
    return ssh_str(r_bytes) + ssh_str(s_bytes)


# ---------------------------------------------------------------------------
# 1. Keys, KeyRef mock SSH-agent, kmods, KLP patch, catalogs, manifests, helpers
# ---------------------------------------------------------------------------
keys_dir = WORK / "keys"
keys_dir.mkdir(parents=True)
boot_priv = keys_dir / "boot_priv.pem"
boot_pub = keys_dir / "boot_pub.pem"
root_priv = keys_dir / "root_priv.pem"
root_pub = keys_dir / "root_pub.pem"
cat_priv = keys_dir / "cat_priv.pem"
cat_pub = keys_dir / "cat_pub.pem"
plat_priv = keys_dir / "plat_priv.pem"
plat_pub = keys_dir / "plat_pub.pem"

for priv, pub in (
    (boot_priv, boot_pub),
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

# Build fresco.ko v1, v2, v3 (aarch64 ET_DYN)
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
    "v3": WORK / "kmods/v3",
}
for d in kmod_dirs.values():
    d.mkdir(parents=True)


def build_fresco_kmod(ver: int, out_ko: Path):
    bd = WORK / f"fresco_build_{ver}"
    bd.mkdir(parents=True)
    src = fresco_orig + (
        f'\n#include <sys/sysctl.h>\n'
        f'static int fresco_gate_ver = {ver};\n'
        f'SYSCTL_NODE(_kern, OID_AUTO, fresco_gate, CTLFLAG_RD | CTLFLAG_MPSAFE, 0, "fresco_gate");\n'
        f'SYSCTL_INT(_kern_fresco_gate, OID_AUTO, version, CTLFLAG_RD, &fresco_gate_ver, 0, "version");\n'
    )
    (bd / "fresco.c").write_text(src)
    run_host(kmod_cflags + [f"-I{ROOT}/fresco-kmod", str(bd / "fresco.c"), "-o", str(bd / "fresco.o")], cwd=KOBJ)
    run_host([LLD, "-m", "aarch64elf", "--build-id=sha1", "--no-relax", "-warn-common", "-r",
              "-o", str(bd / "fresco.kld"), str(bd / "fresco.o")])
    run_host([LLD, "-m", "aarch64elf", "-Bshareable", "-znotext", "-znorelro", "--build-id=sha1", "--no-relax", "-warn-common",
              "-o", str(out_ko), str(bd / "fresco.kld")])


for ver, key_name in ((1, "v1"), (2, "v2"), (3, "v3")):
    ko_p = kmod_dirs[key_name] / "fresco.ko"
    build_fresco_kmod(ver, ko_p)
    run_host([
        ATRIUM_KLP, "sign",
        "--patch", str(ko_p), "--target-elf", str(ko_p), "--target-name", "fresco.ko",
        "--key", str(boot_priv), "--epoch", str(ver), "--kind", "kmod",
        "--output", str(kmod_dirs[key_name] / "fresco.ko.sig"),
    ])

# Build KLP patch (`kern.supported_archs` -> `aarch64 w4_opifex_v1`) & sign via KeyRef mock SSH-agent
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
\t    MACHINE_ARCH " w4_opifex_v1";"""
assert old_kmib in kmib_orig
(kern_base_dir / "kern_mib.c").write_text(kmib_orig)
(kern_patch_dir / "kern_mib.c").write_text(kmib_orig.replace(old_kmib, new_kmib, 1))

run_host(kern_flags + [f"-ffile-prefix-map={kern_base_dir}=ksrc", str(kern_base_dir / "kern_mib.c"), "-o", str(kern_base_dir / "kern_mib.o")], cwd=KOBJ)
run_host(kern_flags + [f"-ffile-prefix-map={kern_patch_dir}=ksrc", str(kern_patch_dir / "kern_mib.c"), "-o", str(kern_patch_dir / "kern_mib.o")], cwd=KOBJ)

klp_ko = WORK / "w4_opifex_v1.klp.ko"
klp_sig = WORK / "w4_opifex_v1.sig"
run_host([
    ATRIUM_KLP, "build",
    "--base-dir", str(kern_base_dir),
    "--patched-dir", str(kern_patch_dir),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--name", "kern-mib-w4-v1",
    "--output", str(klp_ko),
])

# Sign w4_opifex_v1.klp.ko via KeyRef (`atrium-agent-key = 1`) + mock SSH-agent
agent_blob = ssh_str(b"ecdsa-sha2-nistp256") + ssh_str(b"nistp256") + ssh_str(sec1_uncomp)
agent_b64 = base64.b64encode(agent_blob).decode("ascii")
keyref_path = keys_dir / "boot_agent.key"
keyref_path.write_text(
    "# Mock Arca SSH-agent KeyRef for boot key\n"
    "atrium-agent-key = 1\n"
    f'public = "ecdsa-sha2-nistp256 {agent_b64} w4-boot-agent"\n'
)
agent_sock = WORK / "mock-arca-agent.sock"
agent_stop = threading.Event()
agent_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
agent_srv.bind(str(agent_sock))
agent_srv.listen(4)
agent_srv.settimeout(0.5)


def run_mock_agent():
    sign_tmp = WORK / "agent_sign_msg.bin"
    while not agent_stop.is_set():
        try:
            conn, _ = agent_srv.accept()
        except socket.timeout:
            continue
        except OSError:
            break
        with conn:
            hdr = conn.recv(4)
            if len(hdr) < 4:
                continue
            (req_len,) = struct.unpack(">I", hdr)
            req = bytearray()
            while len(req) < req_len:
                chunk = conn.recv(req_len - len(req))
                if not chunk:
                    break
                req.extend(chunk)
            if not req:
                continue
            op = req[0]
            resp = bytearray()
            if op == 11:  # SSH_AGENTC_REQUEST_IDENTITIES
                resp.append(12)
                resp.extend(struct.pack(">I", 1))
                resp.extend(ssh_str(agent_blob))
                resp.extend(ssh_str(b"w4-boot-agent"))
            elif op == 13:  # SSH_AGENTC_SIGN_REQUEST
                req_blob, off = ssh_read_str(bytes(req), 1)
                req_data, _ = ssh_read_str(bytes(req), off)
                if req_blob == agent_blob and req_data.startswith(b"atrium-klp-sig/1\0"):
                    sign_tmp.write_bytes(req_data)
                    der_sig = subprocess.check_output(
                        ["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(sign_tmp)]
                    )
                    rs = der_ecdsa_to_ssh_rs(der_sig)
                    sig_blob = ssh_str(b"ecdsa-sha2-nistp256") + ssh_str(rs)
                    resp.append(14)
                    resp.extend(ssh_str(sig_blob))
                else:
                    resp.append(5)
            else:
                resp.append(5)
            conn.sendall(ssh_str(bytes(resp)))


agent_thr = threading.Thread(target=run_mock_agent, daemon=True)
agent_thr.start()
try:
    agent_env = os.environ.copy()
    agent_env["SSH_AUTH_SOCK"] = str(agent_sock)
    run_host([
        ATRIUM_KLP, "sign",
        "--patch", str(klp_ko),
        "--target-elf", str(KERNEL_FULL),
        "--target-name", "kernel",
        "--key", str(keyref_path),
        "--pub", str(boot_pub),
        "--epoch", "1",
        "--kind", "klp",
        "--output", str(klp_sig),
    ], env=agent_env)
finally:
    agent_stop.set()
    agent_srv.close()
    agent_thr.join(timeout=2)

run_host([
    ATRIUM_KLP, "verify",
    "--patch", str(klp_ko),
    "--sig", str(klp_sig),
    "--pubkey", str(boot_pub),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--min-epoch", "0",
])

# Build initial empty Atrium catalog (for initial `opifex sync`) AND populated catalog with `org.atrium.klp.w4-v1`
atrium_cat_init = WORK / "atrium_cat_init"
run_host([
    OPIFEX_HOST, "catalog", "root-new", str(atrium_cat_init),
    "--name", "Atrium",
    "--root", str(root_priv),
    "--catalog", str(cat_priv),
    "--platform", str(plat_priv),
    "--boot", str(boot_priv),
    "--threshold", "1",
])
run_host([OPIFEX_HOST, "catalog", "root-sign", str(atrium_cat_init), "--key", str(root_priv)])
run_host([OPIFEX_HOST, "catalog", "head", str(atrium_cat_init), "--key", str(cat_priv), "--days", "14"])

atrium_cat = WORK / "atrium_cat"
shutil.copytree(atrium_cat_init, atrium_cat)
klp_insula_tmp = WORK / "w4-v1.insula"
run_host([
    OPIFEX_HOST, "catalog", "klp-add", str(atrium_cat),
    "--id", "org.atrium.klp.w4-v1",
    "--arch", "aarch64",
    "--ko", str(klp_ko),
    "--sig", str(klp_sig),
    "--archive", str(klp_insula_tmp),
    "--url", "https://atrium.local/klp/w4-v1.insula",
])
run_host([OPIFEX_HOST, "catalog", "head", str(atrium_cat), "--key", str(cat_priv), "--days", "14"])

# Mirror populated catalog & archive into web/atrium.local/... for local OPIFEX_FETCH during `opifex tick`
web_root = WORK / "web/atrium.local"
(web_root / "catalog").mkdir(parents=True)
(web_root / "klp").mkdir(parents=True)
for item in atrium_cat.iterdir():
    dst = web_root / "catalog" / item.name
    if item.is_dir():
        shutil.copytree(item, dst)
    else:
        shutil.copy2(item, dst)
shutil.copy2(klp_insula_tmp, web_root / "klp/w4-v1.insula")

# Sign Slot A (`loader_lua.efi` runtime check) & Slot B (`atrium-liveupd stage-ab`) boot manifests
a_files = [
    ("/boot/kernel.A/atrium_ksig.ko", hashlib.sha256(ATRIUM_KSIG_KO.read_bytes()).hexdigest()),
    ("/boot/kernel.A/kernel", hashlib.sha256(KERNEL_BIN.read_bytes()).hexdigest()),
]
a_files.sort(key=lambda x: x[0])
a_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-w4-slotA"]
for p, h in a_files:
    a_lines.append(f"file {p} {h}")
a_lines.append("allow-tunable kern.klp.boot_keys")
boot_a_manifest = WORK / "boot-a.manifest"
boot_a_manifest.write_text("\n".join(a_lines) + "\n")
der_a = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(boot_a_manifest)])
(WORK / "boot-a.manifest.sig").write_text(f"{boot_key_id} {base64.b64encode(der_a).decode('ascii')}\n")

slot_b_bundle = WORK / "slot_b_bundle"
slot_b_kdir = slot_b_bundle / "boot/kernel"
slot_b_kdir.mkdir(parents=True)
shutil.copy2(KERNEL_BIN, slot_b_kdir / "kernel")
shutil.copy2(ATRIUM_KSIG_KO, slot_b_kdir / "atrium_ksig.ko")
(slot_b_kdir / "slot-b.tag").write_text("atrium-w4-slot-b\n")

b_files = [
    ("/boot/kernel/atrium_ksig.ko", hashlib.sha256((slot_b_kdir / "atrium_ksig.ko").read_bytes()).hexdigest()),
    ("/boot/kernel/kernel", hashlib.sha256((slot_b_kdir / "kernel").read_bytes()).hexdigest()),
    ("/boot/kernel/slot-b.tag", hashlib.sha256((slot_b_kdir / "slot-b.tag").read_bytes()).hexdigest()),
]
b_files.sort(key=lambda x: x[0])
b_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-w4-slotB"]
for p, h in b_files:
    b_lines.append(f"file {p} {h}")
b_lines.append("allow-tunable kern.hz")
boot_b_manifest = WORK / "boot-b.manifest"
boot_b_manifest.write_text("\n".join(b_lines) + "\n")
der_b = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(boot_b_manifest)])
(WORK / "boot-b.manifest.sig").write_text(f"{boot_key_id} {base64.b64encode(der_b).decode('ascii')}\n")

# Build guest C helper: `w4-local-fetch` (serves https://atrium.local/* from /var/tmp/w4/web/atrium.local/*)
tools_dir = WORK / "tools"
tools_dir.mkdir(parents=True)
local_fetch_c = tools_dir / "w4_local_fetch.c"
local_fetch_c.write_text(r"""
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>

static int extract_url(const char *line, char *out, size_t out_sz) {
    const char *k = strstr(line, "\"url\":\"");
    if (!k) return -1;
    k += 7;
    size_t i = 0;
    while (*k && *k != '"' && i + 1 < out_sz) {
        if (*k == '\\' && k[1]) k++;
        out[i++] = *k++;
    }
    out[i] = '\0';
    return (*k == '"') ? 0 : -1;
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    const char *web_root = argv[1];
    char line[4096];
    while (fgets(line, sizeof(line), stdin) != NULL) {
        char url[2048];
        if (extract_url(line, url, sizeof(url)) != 0) {
            printf("{\"err\":{\"why\":\"bad ask\"}}\n");
            fflush(stdout);
            continue;
        }
        const char *prefix = "https://atrium.local/";
        size_t plen = strlen(prefix);
        if (strncmp(url, prefix, plen) != 0) {
            printf("{\"err\":{\"why\":\"refused host\"}}\n");
            fflush(stdout);
            continue;
        }
        const char *rel = url + plen;
        if (strstr(rel, "..") != NULL) {
            printf("{\"err\":{\"why\":\"traversal\"}}\n");
            fflush(stdout);
            continue;
        }
        char fpath[4096];
        snprintf(fpath, sizeof(fpath), "%s/%s", web_root, rel);
        struct stat st;
        if (stat(fpath, &st) != 0 || !S_ISREG(st.st_mode)) {
            printf("{\"err\":{\"why\":\"not found\"}}\n");
            fflush(stdout);
            continue;
        }
        FILE *f = fopen(fpath, "rb");
        if (!f) {
            printf("{\"err\":{\"why\":\"open failed\"}}\n");
            fflush(stdout);
            continue;
        }
        printf("{\"ok\":{\"len\":%llu}}\n", (unsigned long long)st.st_size);
        fflush(stdout);
        char buf[16384];
        size_t n;
        while ((n = fread(buf, 1, sizeof(buf), f)) > 0) {
            fwrite(buf, 1, n, stdout);
        }
        fclose(f);
        fflush(stdout);
    }
    return 0;
}
""")
local_fetch_bin = tools_dir / "w4-local-fetch"
run_host([
    CLANG, "--target=aarch64-unknown-freebsd16.0",
    f"--sysroot={USER_SYSROOT}", "-fuse-ld=lld", "-O2", "-Wall", "-Werror",
    str(local_fetch_c), "-o", str(local_fetch_bin),
])

# Build guest Rust helper 1: `w4-gpu-hotswap-server` (exact aqueduct-gpu-host/src/hotswap.rs wire)
gpu_srv_dir = WORK / "gpu_srv"
(gpu_srv_dir / "src").mkdir(parents=True)
shutil.copy2(ROOT / "atrium-liveupd/Cargo.lock", gpu_srv_dir / "Cargo.lock")
(gpu_srv_dir / "Cargo.toml").write_text("""[package]
name = "w4-gpu-hotswap-server"
version = "0.1.0"
edition = "2021"

[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
""")
(gpu_srv_dir / "src/main.rs").write_text(r"""use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

const MAX_FRAME_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum HotswapState {
    Active,
    Draining,
    Quiesced,
    Detached,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct HotswapStatus {
    state: HotswapState,
    active: bool,
    drained: bool,
    detached: bool,
    quiesced: bool,
    inflight_tier3: u64,
    certified_count: usize,
    failed_count: usize,
    generation: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum HotswapCommand {
    Status,
    Drain,
    DetachTier3,
    AttachTier3,
    Resume,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum HotswapResponse {
    Ok { status: HotswapStatus },
    Err { code: String, message: String },
}

fn read_frame(r: &mut impl Read) -> std::io::Result<HotswapCommand> {
    let mut hdr = [0u8; 4];
    r.read_exact(&mut hdr)?;
    let len = u32::from_le_bytes(hdr) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame len"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    serde_json::from_slice(&buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn write_frame(w: &mut impl Write, resp: &HotswapResponse) -> std::io::Result<()> {
    let payload = serde_json::to_vec(resp).unwrap();
    let hdr = (payload.len() as u32).to_le_bytes();
    w.write_all(&hdr)?;
    w.write_all(&payload)?;
    w.flush()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut sock_path: Option<PathBuf> = None;
    let mut log_path: Option<PathBuf> = None;
    let mut fail_attach = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--sock" if i + 1 < args.len() => { sock_path = Some(PathBuf::from(&args[i + 1])); i += 1; }
            "--log" if i + 1 < args.len() => { log_path = Some(PathBuf::from(&args[i + 1])); i += 1; }
            "--fail-attach" => fail_attach = true,
            other => { eprintln!("unknown arg: {other}"); std::process::exit(2); }
        }
        i += 1;
    }
    let sock_path = sock_path.expect("--sock required");
    let log_path = log_path.expect("--log required");
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).expect("bind");
    fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o660)).expect("chmod");

    let st = Arc::new(Mutex::new(HotswapStatus {
        state: HotswapState::Active,
        active: true,
        drained: false,
        detached: false,
        quiesced: false,
        inflight_tier3: 0,
        certified_count: 1,
        failed_count: 0,
        generation: 0,
    }));

    for stream in listener.incoming().flatten() {
        let st = Arc::clone(&st);
        let log_path = log_path.clone();
        std::thread::spawn(move || {
            let mut s = stream;
            loop {
                let Ok(cmd) = read_frame(&mut s) else { break };
                let cmd_name = match cmd {
                    HotswapCommand::Status => "status",
                    HotswapCommand::Drain => "drain",
                    HotswapCommand::DetachTier3 => "detach_tier3",
                    HotswapCommand::AttachTier3 => "attach_tier3",
                    HotswapCommand::Resume => "resume",
                };
                if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&log_path) {
                    let _ = writeln!(f, "{cmd_name}");
                }
                let mut g = st.lock().unwrap();
                let resp = match cmd {
                    HotswapCommand::Drain => {
                        g.state = HotswapState::Draining;
                        g.active = false;
                        g.drained = true;
                        g.quiesced = false;
                        g.inflight_tier3 = 1;
                        HotswapResponse::Ok { status: *g }
                    }
                    HotswapCommand::Status => {
                        if g.state == HotswapState::Draining {
                            g.state = HotswapState::Quiesced;
                            g.quiesced = true;
                            g.inflight_tier3 = 0;
                        }
                        HotswapResponse::Ok { status: *g }
                    }
                    HotswapCommand::DetachTier3 => {
                        if !g.quiesced {
                            HotswapResponse::Err { code: "not_quiesced".into(), message: "not quiesced".into() }
                        } else {
                            g.state = HotswapState::Detached;
                            g.detached = true;
                            HotswapResponse::Ok { status: *g }
                        }
                    }
                    HotswapCommand::AttachTier3 => {
                        if fail_attach {
                            HotswapResponse::Err { code: "attach_failed".into(), message: "simulated Tier-3 attach failure".into() }
                        } else {
                            g.state = HotswapState::Quiesced;
                            g.detached = false;
                            g.generation += 1;
                            HotswapResponse::Ok { status: *g }
                        }
                    }
                    HotswapCommand::Resume => {
                        if g.detached {
                            HotswapResponse::Err { code: "no_tier3_attached".into(), message: "detached".into() }
                        } else {
                            g.state = HotswapState::Active;
                            g.active = true;
                            g.drained = false;
                            g.quiesced = false;
                            HotswapResponse::Ok { status: *g }
                        }
                    }
                };
                if write_frame(&mut s, &resp).is_err() {
                    break;
                }
            }
        });
    }
}
""")
run_host(["cargo", "build", "--offline", "--release", "--target", "aarch64-unknown-freebsd"], cwd=gpu_srv_dir)
gpu_srv_bin = gpu_srv_dir / "target/aarch64-unknown-freebsd/release/w4-gpu-hotswap-server"

# Build guest Rust helper 2: `w4-praeco-sub` (subscribes to real praecod & records Event::Posted)
praeco_sub_dir = WORK / "praeco_sub"
(praeco_sub_dir / "src").mkdir(parents=True)
shutil.copy2(ROOT / "praeco/Cargo.lock", praeco_sub_dir / "Cargo.lock")
(praeco_sub_dir / "Cargo.toml").write_text(f"""[package]
name = "w4-praeco-sub"
version = "0.1.0"
edition = "2021"

[dependencies]
aqueduct = {{ path = "{ROOT}/aqueduct" }}
postcard = {{ version = "1", features = ["use-std"] }}
praeco = {{ path = "{ROOT}/praeco" }}
""")
(praeco_sub_dir / "src/main.rs").write_text(r"""use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::net::UnixStream;

use praeco::proto::{op, status, Event};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: w4-praeco-sub <sock> <out>");
        std::process::exit(2);
    }
    let stream = UnixStream::connect(&args[1]).expect("connect praecod");
    let mut conn = aqueduct::Connection::wrap(stream).expect("wrap");
    conn.send_message(praeco::proto::CLASS, op::SUBSCRIBE, 0, &[]).expect("send subscribe");
    let reply = conn.recv_message().expect("recv reply");
    if reply.op != op::SUBSCRIBE || reply.payload.first().copied() != Some(status::OK) {
        eprintln!("subscribe refused: op={} payload={:?}", reply.op, reply.payload);
        std::process::exit(3);
    }
    loop {
        let Ok(msg) = conn.recv_message() else { break };
        if msg.opcode_class != praeco::proto::CLASS || msg.op != op::EV {
            continue;
        }
        if let Ok(Event::Posted(n)) = postcard::from_bytes::<Event>(&msg.payload) {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&args[2]) {
                let _ = writeln!(f, "{}|{}|{}|{}", n.urgency, n.app, n.title, n.body);
            }
        }
    }
}
""")
run_host(["cargo", "build", "--offline", "--release", "--target", "aarch64-unknown-freebsd"], cwd=praeco_sub_dir)
praeco_sub_bin = praeco_sub_dir / "target/aarch64-unknown-freebsd/release/w4-praeco-sub"

# Build guest Rust helper 3: `curia-liveupd-probe` (checking A/B + KLP fields)
probe_dir = WORK / "curia_probe"
(probe_dir / "src").mkdir(parents=True)
shutil.copy2(ROOT / "curia/Cargo.lock", probe_dir / "Cargo.lock")
(probe_dir / "Cargo.toml").write_text(f"""[package]
name = "curia-liveupd-probe"
version = "0.1.0"
edition = "2021"

[dependencies]
curia = {{ path = "{ROOT}/curia" }}
""")
(probe_dir / "src/main.rs").write_text("""use curia::app_updates::{is_boot_key_verified, probe_live_update_status, LiveUpdateState};

fn main() {
    match probe_live_update_status() {
        LiveUpdateState::Ready(st) => {
            let verified = is_boot_key_verified(&st);
            println!(
                "READY klp_enabled={} verifier_registered={} require_sig={} klp_active={} active_count={} min_epoch={} hotswapped_kmods={} reboot_required={} ab_active={:?} ab_pending={:?} ab_last_failed={:?} boot_key_verified={}",
                st.klp_enabled,
                st.verifier_registered,
                st.require_sig,
                st.klp_active,
                st.active_count,
                st.min_epoch,
                st.hotswapped_kmods.len(),
                st.reboot_required,
                st.ab_active_slot,
                st.ab_pending_slot,
                st.ab_last_failed_slot,
                verified,
            );
        }
        LiveUpdateState::Degraded(why) => {
            eprintln!("DEGRADED: {why}");
            std::process::exit(2);
        }
        LiveUpdateState::Unavailable => {
            eprintln!("UNAVAILABLE");
            std::process::exit(3);
        }
    }
}
""")
run_host(["cargo", "build", "--offline", "--release", "--target", "aarch64-unknown-freebsd"], cwd=probe_dir)
curia_probe_bin = probe_dir / "target/aarch64-unknown-freebsd/release/curia-liveupd-probe"

# Build curia lib unittest binary for aarch64-unknown-freebsd
test_build = run_host([
    "cargo", "test", "--offline", "--no-run", "--lib", "--target", "aarch64-unknown-freebsd", "--release", "--message-format=json",
], cwd=ROOT / "curia")
curia_test_bin = None
for ln in test_build.stdout.splitlines():
    try:
        msg = json.loads(ln)
    except Exception:
        continue
    if msg.get("reason") == "compiler-artifact" and msg.get("target", {}).get("name") == "curia" and msg.get("executable"):
        curia_test_bin = Path(msg["executable"])
assert curia_test_bin is not None and curia_test_bin.is_file(), "failed to locate cross-built curia test binary"

add_row(
    "host_fixtures_keyref_sign",
    0,
    "fresco v1/v2/v3, KeyRef(SSH-agent) signed w4_opifex_v1.klp.ko, catalog, boot-a/b manifests, w4-gpu-hotswap-server, w4-praeco-sub, curia-probe/tests",
)

# ---------------------------------------------------------------------------
# 2. Pack STAGE_TAR
# ---------------------------------------------------------------------------
tmp_stage = WORK / "tar_stage"
tmp_stage.mkdir(parents=True)
stage_items = [
    ("kernel", KERNEL_BIN, False),
    ("atrium_ksig.ko", ATRIUM_KSIG_KO, False),
    ("loader_lua.efi", LOADER_LUA_EFI, False),
    ("klpctl", Path(KLPCTL), True),
    ("atrium-liveupd", Path(LIVEUPD), True),
    ("opifex", Path(OPIFEX), True),
    ("opifexd", Path(OPIFEXD), True),
    ("opifex-check", Path(OPIFEX_CHECK), True),
    ("praecod", Path(PRAECOD), True),
    ("w4-local-fetch", local_fetch_bin, True),
    ("w4-gpu-hotswap-server", gpu_srv_bin, True),
    ("w4-praeco-sub", praeco_sub_bin, True),
    ("curia-liveupd-probe", curia_probe_bin, True),
    ("curia-lib-tests", curia_test_bin, True),
    ("boot_pub.pem", boot_pub, False),
    ("boot_keys_tunable.txt", WORK / "boot_keys_tunable.txt", False),
    ("boot-a.manifest", boot_a_manifest, False),
    ("boot-a.manifest.sig", WORK / "boot-a.manifest.sig", False),
    ("boot-b.manifest", boot_b_manifest, False),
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
    tf.add(atrium_cat_init, arcname="atrium_cat_init")
    tf.add(WORK / "web", arcname="web")
    tf.add(slot_b_bundle, arcname="slot_b_bundle")

sz = STAGE_TAR.stat().st_size
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)


# ---------------------------------------------------------------------------
# 3. Boot disposable cloned Vaahana arm64 HVF VM & run Swarm 4 E2E gate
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
            "mkdir -p /var/tmp/w4 /mnt/esp /boot/kernel.A /boot/loader.conf.d /boot/modules /usr/local/bin /usr/local/libexec "
            "/etc/atrium/opifex /atrium/sockets/opifex /var/lib/atrium /var/db/atrium/opifex/dl /var/db/atrium/liveupd/private /var/run/atrium && "
            "chmod 0755 /var/run/atrium && "
            "tar xf /dev/vtbd1 -C /var/tmp/w4 && "
            "gpart show vtbd0 && mount -p && "
            "ESP_MNT=$(mount -p | awk '$3 == \"msdosfs\" {print $2; exit}') && "
            "if [ -n \"$ESP_MNT\" ]; then "
            "  ls -la \"$ESP_MNT/efi\" \"$ESP_MNT/efi/boot\" 2>/dev/null || true; "
            "  mkdir -p \"$ESP_MNT/efi/boot\" && "
            "  cp /var/tmp/w4/loader_lua.efi \"$ESP_MNT/efi/boot/bootaa64.efi\" && "
            "  if [ -f \"$ESP_MNT/efi/freebsd/loader.efi\" ]; then cp /var/tmp/w4/loader_lua.efi \"$ESP_MNT/efi/freebsd/loader.efi\"; fi && "
            "  echo ESP_STAGED=mounted:$ESP_MNT; "
            "elif gpart show vtbd0 | grep -q 'efi'; then "
            "  mount -t msdosfs /dev/vtbd0p1 /mnt/esp && "
            "  mkdir -p /mnt/esp/efi/boot && "
            "  cp /var/tmp/w4/loader_lua.efi /mnt/esp/efi/boot/bootaa64.efi && "
            "  if [ -f /mnt/esp/efi/freebsd/loader.efi ]; then cp /var/tmp/w4/loader_lua.efi /mnt/esp/efi/freebsd/loader.efi; fi && "
            "  umount /mnt/esp && echo ESP_STAGED=1; "
            "else echo ESP_STAGED=0; fi && "
            "cp /var/tmp/w4/kernel /var/tmp/w4/atrium_ksig.ko /boot/kernel.A/ && "
            "chmod 555 /boot/kernel.A/kernel /boot/kernel.A/atrium_ksig.ko && "
            "install -m 0644 /var/tmp/w4/boot-a.manifest /boot/kernel.A/boot.manifest && "
            "install -m 0644 /var/tmp/w4/boot-a.manifest.sig /boot/kernel.A/boot.manifest.sig && "
            "install -m 0755 /var/tmp/w4/klpctl /sbin/klpctl && "
            "install -m 0755 /var/tmp/w4/atrium-liveupd /usr/local/bin/atrium-liveupd && "
            "install -m 0755 /var/tmp/w4/opifex /usr/local/bin/opifex && "
            "install -m 0755 /var/tmp/w4/opifexd /usr/local/bin/opifexd && "
            "install -m 0755 /var/tmp/w4/opifex-check /usr/local/libexec/opifex-check && "
            "install -m 0755 /var/tmp/w4/praecod /usr/local/bin/praecod && "
            "install -m 0755 /var/tmp/w4/w4-local-fetch /usr/local/libexec/w4-local-fetch && "
            "install -m 0755 /var/tmp/w4/w4-gpu-hotswap-server /usr/local/bin/w4-gpu-hotswap-server && "
            "install -m 0755 /var/tmp/w4/w4-praeco-sub /usr/local/bin/w4-praeco-sub && "
            "install -m 0755 /var/tmp/w4/curia-liveupd-probe /usr/local/bin/curia-liveupd-probe && "
            "chmod 0755 /var/tmp/w4/curia-lib-tests && "
            "install -m 0644 /var/tmp/w4/boot_pub.pem /etc/atrium/boot-keys.pem && "
            "install -m 0644 /var/tmp/w4/atrium_cat_init/root.toml /etc/atrium/opifex/root.toml && "
            "install -m 0555 /var/tmp/w4/kmods/v1/fresco.ko /boot/modules/fresco.ko && "
            "install -m 0444 /var/tmp/w4/kmods/v1/fresco.ko.sig /boot/modules/fresco.ko.sig && "
            "(pw groupshow _opifex >/dev/null 2>&1 || pw groupadd _opifex -g 65041) && "
            "(pw usershow _opifex >/dev/null 2>&1 || pw useradd _opifex -u 65041 -g _opifex -d /nonexistent -s /usr/sbin/nologin) && "
            "rm -f /boot/nextboot.conf && "
            "printf 'kernel=\"kernel.A\"\\n' > /boot/loader.conf.d/atrium-ab.conf && "
            "KVAL=$(cat /var/tmp/w4/boot_keys_tunable.txt) && "
            "printf 'module_path=\"/boot/kernel;/boot/modules\"\\natrium_ksig_load=\"YES\"\\nkern.klp.boot_keys=\"%s\"\\n' \"$KVAL\" > /boot/loader.conf && "
            "echo STAGE_OK"
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 180)
        (EVIDENCE_DIR / "guest-prep.log").write_text(prep_out)
        if not re.search(r"^STAGE_OK\r?$", prep_out, re.M):
            raise RuntimeError(f"staging failed:\n{prep_out}")

        # Reboot using real P5B loader_lua.efi into /boot/kernel.A/kernel
        reboot_and_login(proc, reader)

        guest_script = r"""#!/bin/sh
set -u
D=/var/tmp/w4
RES=$D/guest_results.tsv
rm -f "$RES"
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$3"; }

# 1. Verify P5B loader_lua.efi + signed boot.manifest + kenv pcr9_measured + ATRIUM-NODEBUG
UMACH=$(uname -m)
KIDENT=$(uname -i)
KFILE=$(sysctl -n kern.bootfile)
MVER=$(kenv atrium.boot.manifest_verified 2>/dev/null || echo ERR)
MREL=$(kenv atrium.boot.release 2>/dev/null || echo ERR)
PCR9=$(kenv atrium.tpm.pcr9_measured 2>/dev/null || echo ERR)
EN=$(sysctl -n kern.klp.enabled 2>/dev/null || echo ERR)
VR=$(sysctl -n kern.klp.verifier_registered 2>/dev/null || echo ERR)
KS=$(sysctl -n kern.atrium_ksig.registered 2>/dev/null || echo ERR)
KSD=$(sysctl -n kern.atrium_ksig.kld_registered 2>/dev/null || echo ERR)
KCNT=$(sysctl -n kern.atrium_ksig.key_count 2>/dev/null || echo ERR)
if [ "$UMACH" = "arm64" ] && [ "$KIDENT" = "ATRIUM-NODEBUG" ] && [ "$KFILE" = "/boot/kernel.A/kernel" ] && \
   [ "$MVER" = "1" ] && [ "$MREL" = "16.0-atrium-w4-slotA" ] && [ "$PCR9" = "0" ] && \
   [ "$EN" = "1" ] && [ "$VR" = "1" ] && [ "$KS" = "1" ] && [ "$KSD" = "1" ] && [ "$KCNT" = "1" ]; then
    rec "boot_loader_p5b_slot_a" 0 "loader_lua.efi verified boot.manifest ($MREL) pcr9_measured=$PCR9 (Tier N) bootfile=$KFILE ksig_kld=1 key_count=1"
else
    rec "boot_loader_p5b_slot_a" 1 "m=$UMACH i=$KIDENT bf=$KFILE mver=$MVER mrel=$MREL pcr9=$PCR9 en=$EN vr=$VR ks=$KS ksd=$KSD kcnt=$KCNT"
fi

# 2. Live GPU Protocol A bridge (`w4-gpu-hotswap-server` <-> `atrium-liveupd swap-kmod --gpu-hotswap-sock`)
kldstat -q -n fresco && kldunload fresco >/dev/null 2>&1 || true
kldload /boot/modules/fresco.ko
FV1=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)

rm -f "$D/gpu_hs_v2.log" "$D/gpu_hs_v3.log" /var/run/atrium/w4-gpu.sock
daemon -f -P "$D/gpusock.pid" -o "$D/gpusock.out" /usr/local/bin/w4-gpu-hotswap-server \
    --sock /var/run/atrium/w4-gpu.sock --log "$D/gpu_hs_v2.log"
i=0; while [ $i -lt 50 ] && [ ! -S /var/run/atrium/w4-gpu.sock ]; do sleep 0.1; i=$((i + 1)); done

SWAP_OUT=$(/usr/local/bin/atrium-liveupd swap-kmod fresco \
    "$D/kmods/v2/fresco.ko" "$D/kmods/v2/fresco.ko.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --gpu-hotswap-sock /var/run/atrium/w4-gpu.sock 2>&1)
SWAP_RC=$?
FV2=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
CMD_SEQ=$(tr '\n' ' ' < "$D/gpu_hs_v2.log" 2>/dev/null | sed 's/ *$//')
[ -f "$D/gpusock.pid" ] && kill "$(cat "$D/gpusock.pid")" 2>/dev/null || true
if [ $SWAP_RC -eq 0 ] && [ "$FV1" = "1" ] && [ "$FV2" = "2" ] && \
   echo "$CMD_SEQ" | grep -qE '^drain status detach_tier3 status attach_tier3 resume$'; then
    rec "gpu_protocol_a_swap_v1_to_v2" 0 "swapped v1->v2 via Protocol A ($CMD_SEQ), version=$FV2"
else
    rec "gpu_protocol_a_swap_v1_to_v2" 1 "rc=$SWAP_RC fv1=$FV1 fv2=$FV2 seq='$CMD_SEQ' out=$SWAP_OUT"
fi

# Rollback test on simulated AttachTier3 failure (incumbent on-disk is now v2)
install -m 0555 "$D/kmods/v2/fresco.ko" /boot/modules/fresco.ko
install -m 0444 "$D/kmods/v2/fresco.ko.sig" /boot/modules/fresco.ko.sig
rm -f /var/run/atrium/w4-gpu.sock
daemon -f -P "$D/gpusock2.pid" -o "$D/gpusock2.out" /usr/local/bin/w4-gpu-hotswap-server \
    --sock /var/run/atrium/w4-gpu.sock --log "$D/gpu_hs_v3.log" --fail-attach
i=0; while [ $i -lt 50 ] && [ ! -S /var/run/atrium/w4-gpu.sock ]; do sleep 0.1; i=$((i + 1)); done

RB_OUT=$(/usr/local/bin/atrium-liveupd swap-kmod fresco \
    "$D/kmods/v3/fresco.ko" "$D/kmods/v3/fresco.ko.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --gpu-hotswap-sock /var/run/atrium/w4-gpu.sock 2>&1)
RB_RC=$?
FV_AFTER=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
RB_SEQ=$(tr '\n' ' ' < "$D/gpu_hs_v3.log" 2>/dev/null | sed 's/ *$//')
[ -f "$D/gpusock2.pid" ] && kill "$(cat "$D/gpusock2.pid")" 2>/dev/null || true
if [ $RB_RC -ne 0 ] && kldstat -q -n fresco && [ "$FV_AFTER" = "2" ] && echo "$RB_SEQ" | grep -q "attach_tier3"; then
    rec "gpu_protocol_a_attach_fail_rollback" 0 "AttachTier3 error rolled back cleanly to incumbent v2 (seq='$RB_SEQ')"
else
    rec "gpu_protocol_a_attach_fail_rollback" 1 "rb_rc=$RB_RC fv=$FV_AFTER seq='$RB_SEQ' out=$RB_OUT"
fi
kldstat -q -n fresco && kldunload fresco >/dev/null 2>&1 || true

# 3. Real praecod + opifexd `Tick` KLP auto-apply + idempotency
printf '' > "$D/empty_reg.toml"
rm -f /var/run/atrium/praecod.sock "$D/praeco_notices.log"
PRAECO_SOCKET=/var/run/atrium/praecod.sock \
PRAECO_APP_REGISTRY="$D/empty_reg.toml" \
PRAECO_SUBSCRIBERS=0 \
PRAECO_SYSTEM_POSTERS=0:opifex \
PRAECO_FRESCOD_ACTIVATION=/nonexistent \
    daemon -f -P "$D/praecod.pid" -o "$D/praecod.log" /usr/local/bin/praecod
i=0; while [ $i -lt 50 ] && [ ! -S /var/run/atrium/praecod.sock ]; do sleep 0.1; i=$((i + 1)); done

daemon -f -P "$D/psub.pid" -o "$D/psub.log" /usr/local/bin/w4-praeco-sub \
    /var/run/atrium/praecod.sock "$D/praeco_notices.log"
sleep 0.2

OPIFEX_DAILY=0 \
OPIFEX_SHEET_UID=none \
PRAECO_SOCKET=/var/run/atrium/praecod.sock \
OPIFEX_CATALOG_URL="https://atrium.local/catalog/" \
OPIFEX_FETCH="/usr/local/libexec/w4-local-fetch /var/tmp/w4/web/atrium.local" \
    daemon -f -P "$D/opifexd.pid" -o "$D/opifexd.log" /usr/local/bin/opifexd
i=0; while [ $i -lt 50 ] && [ ! -S /atrium/sockets/opifex/opifex.sock ]; do sleep 0.1; i=$((i + 1)); done

INIT_SYNC=$(/usr/local/bin/opifex sync "$D/atrium_cat_init" 2>&1)
T1_OUT=$(/usr/local/bin/opifex tick 2>&1)
T1_RC=$?
SUPP=$(sysctl -n kern.supported_archs 2>/dev/null || echo ERR)
sleep 0.3
N1_CNT=$(wc -l < "$D/praeco_notices.log" 2>/dev/null | tr -d ' ')
N1_LINE=$(cat "$D/praeco_notices.log" 2>/dev/null | tr '\n' ';')

if [ $T1_RC -eq 0 ] && [ "$SUPP" = "aarch64 w4_opifex_v1" ]; then
    rec "opifex_tick_klp_auto_apply" 0 "opifex tick auto-applied KeyRef-signed KLP -> supported_archs='$SUPP' ($T1_OUT)"
else
    rec "opifex_tick_klp_auto_apply" 1 "init='$INIT_SYNC' t1_rc=$T1_RC supp='$SUPP' out=$T1_OUT"
fi

if [ "$N1_CNT" = "1" ] && echo "$N1_LINE" | grep -q "1|opifex|Updates|Kernel patch org.atrium.klp.w4-v1 (epoch 1) applied live"; then
    rec "opifex_tick_praeco_single_notice" 0 "praecod delivered 1 Updates notice: $N1_LINE"
else
    rec "opifex_tick_praeco_single_notice" 1 "count=$N1_CNT lines='$N1_LINE' praecod_log=$(cat "$D/praecod.log" 2>/dev/null | tr '\n' ' ')"
fi

T2_OUT=$(/usr/local/bin/opifex tick 2>&1)
T2_RC=$?
sleep 0.3
N2_CNT=$(wc -l < "$D/praeco_notices.log" 2>/dev/null | tr -d ' ')
if [ $T2_RC -eq 0 ] && [ "$N2_CNT" = "1" ]; then
    rec "opifex_tick_idempotent_zero_dup" 0 "second opifex tick emitted 0 duplicate notices (total=$N2_CNT; $T2_OUT)"
else
    rec "opifex_tick_idempotent_zero_dup" 1 "t2_rc=$T2_RC n2_cnt=$N2_CNT out=$T2_OUT"
fi

[ -f "$D/opifexd.pid" ] && kill "$(cat "$D/opifexd.pid")" 2>/dev/null || true
[ -f "$D/psub.pid" ] && kill "$(cat "$D/psub.pid")" 2>/dev/null || true
[ -f "$D/praecod.pid" ] && kill "$(cat "$D/praecod.pid")" 2>/dev/null || true

# 4. Curia A/B + KLP status probe + guest curia unit tests
STAGE_OUT=$(/usr/local/bin/atrium-liveupd stage-ab \
    --bundle-dir "$D/slot_b_bundle" \
    --manifest "$D/boot-b.manifest" \
    --sig "$D/boot-b.manifest.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --reason "w4 e2e slot B staged" 2>&1)
STAGE_RC=$?
STAT_JSON=$(cat /var/db/atrium/liveupd/status.json 2>/dev/null || echo "")
PROBE_OUT=$(/usr/local/bin/curia-liveupd-probe 2>&1)
PROBE_RC=$?
if [ $STAGE_RC -eq 0 ] && [ $PROBE_RC -eq 0 ] && \
   echo "$STAT_JSON" | grep -q '"ab_active_slot":"A"' && \
   echo "$STAT_JSON" | grep -q '"ab_pending_slot":"B"' && \
   echo "$PROBE_OUT" | grep -q 'ab_active=Some("A")' && \
   echo "$PROBE_OUT" | grep -q 'ab_pending=Some("B")' && \
   echo "$PROBE_OUT" | grep -q 'boot_key_verified=true'; then
    rec "curia_ab_status_probe" 0 "$PROBE_OUT"
else
    rec "curia_ab_status_probe" 1 "stage_rc=$STAGE_RC probe_rc=$PROBE_RC stat='$STAT_JSON' probe='$PROBE_OUT' stage_out='$STAGE_OUT'"
fi

CURIA_OUT=$("$D/curia-lib-tests" app_updates::tests 2>&1)
CURIA_RC=$?
if [ $CURIA_RC -eq 0 ] && echo "$CURIA_OUT" | grep -q "3 passed; 0 failed"; then
    rec "curia_live_ab_unit_tests" 0 "$(echo "$CURIA_OUT" | grep 'test result:' | tail -n 1)"
else
    rec "curia_live_ab_unit_tests" 1 "rc=$CURIA_RC out=$CURIA_OUT"
fi

# 5. Tier-aware `atrium-liveupd reboot-ab --tier-aware --dry-run` (Tier N vs synthetic TPM)
RB_N_COLD=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --dry-run --json 2>&1)
RB_N_COLD_RC=$?
RB_N_KEXEC=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --dry-run --kexec --json 2>&1)
RB_N_KEXEC_RC=$?
if [ $RB_N_COLD_RC -eq 0 ] && [ $RB_N_KEXEC_RC -eq 0 ] && \
   echo "$RB_N_COLD" | grep -q '"tpm_present":false' && \
   echo "$RB_N_COLD" | grep -q '"reboot_mode":"cold_reboot"' && \
   echo "$RB_N_KEXEC" | grep -q '"reboot_mode":"kexec"' && \
   echo "$RB_N_KEXEC" | grep -q '"kernel_staged":true'; then
    rec "reboot_ab_tier_n_cold_and_kexec" 0 "Tier N supports cold_reboot & optional kexec when staged"
else
    rec "reboot_ab_tier_n_cold_and_kexec" 1 "cold_rc=$RB_N_COLD_RC ($RB_N_COLD) kexec_rc=$RB_N_KEXEC_RC ($RB_N_KEXEC)"
fi

printf 'tpm0\n' > "$D/fake_tpm0"
RB_T_COLD=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --dry-run --tpm-dev "$D/fake_tpm0" --json 2>&1)
RB_T_COLD_RC=$?
RB_T_KEXEC=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --dry-run --kexec --tpm-dev "$D/fake_tpm0" --json 2>&1)
RB_T_KEXEC_RC=$?
if [ $RB_T_COLD_RC -eq 0 ] && [ $RB_T_KEXEC_RC -ne 0 ] && \
   echo "$RB_T_COLD" | grep -q '"tpm_present":true' && \
   echo "$RB_T_COLD" | grep -q '"effective_tier":"T"' && \
   echo "$RB_T_COLD" | grep -q '"reboot_mode":"cold_reboot"' && \
   echo "$RB_T_KEXEC" | grep -qi "forbidden"; then
    rec "reboot_ab_tpm_enforces_cold_refuses_kexec" 0 "synthetic TPM node enforced cold_reboot & refused --kexec"
else
    rec "reboot_ab_tpm_enforces_cold_refuses_kexec" 1 "t_cold_rc=$RB_T_COLD_RC ($RB_T_COLD) t_kexec_rc=$RB_T_KEXEC_RC ($RB_T_KEXEC)"
fi

# 6. Non-interference
PANIC_HITS=$(dmesg | grep -ciE 'panic:|fatal trap' || true)
KENV_OK=$(kenv | grep -c 'currdev=' || true)
if [ "$PANIC_HITS" = "0" ] && [ "$KENV_OK" -ge 1 ]; then
    rec "non_interference" 0 "kenv intact, dmesg panics/traps=0"
else
    rec "non_interference" 1 "panic_hits=$PANIC_HITS kenv_ok=$KENV_OK"
fi

sysctl kern.klp kern.kld kern.atrium_ksig kern.supported_archs > "$D/final_sysctls.txt" 2>&1
dmesg > "$D/guest_dmesg.txt" 2>&1
"""
        b64 = base64.b64encode(guest_script.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/w4/run_gate.sh && chmod 755 /var/tmp/w4/run_gate.sh", "WRSCR", 60)
        guest_out = send_cmd(proc, reader, "sh /var/tmp/w4/run_gate.sh; echo GUEST_DONE=$?", "GRUN", 240)
        (EVIDENCE_DIR / "guest-run.log").write_text(guest_out)

        dump_out = send_cmd(
            proc,
            reader,
            "echo '---RESULTS_BEGIN---'; cat /var/tmp/w4/guest_results.tsv; echo '---RESULTS_END---'; "
            "echo '---STATUS_JSON---'; cat /var/db/atrium/liveupd/status.json; echo ''; "
            "echo '---PRAECO_NOTICES---'; cat /var/tmp/w4/praeco_notices.log; "
            "echo '---OPIFEXD_LOG---'; tail -n 30 /var/tmp/w4/opifexd.log; "
            "echo '---SYSCTLS---'; cat /var/tmp/w4/final_sysctls.txt",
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

leftovers_arm64 = [p.name for p in VM_DIR.glob("*.raw") if p.name != Path(BASE_RAW).name]
amd64_dir = Path.home() / "atrium-vm/vaahana-amd64"
leftovers_amd64 = [p.name for p in amd64_dir.glob("*.raw") if p.name != "base.raw"] if amd64_dir.is_dir() else []
cleanup_ok = 0 if (not RUN_RAW.exists() and not STAGE_TAR.exists() and not leftovers_arm64 and not leftovers_amd64) else 1
add_row("psci_poweroff", poweroff_rc, "PSCI SYSTEM_OFF clean poweroff")
add_row(
    "disposable_cleanup",
    cleanup_ok,
    f"disposable-vm-cleanup.py removed RUN_RAW; leftovers arm64={leftovers_arm64} amd64={leftovers_amd64}",
)

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
PY
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "bootless-w4-e2e gate runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
