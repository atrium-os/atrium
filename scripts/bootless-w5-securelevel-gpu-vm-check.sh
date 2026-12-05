#!/bin/sh
# bootless-w5-securelevel-gpu-vm-check.sh: Swarm 5 Gate 2 — disposable arm64
# HVF Vaahana VM gate verifying simultaneous `kern.kld.require_sig=1` AND
# `kern.securelevel=1` enforcement across:
#   - ATRIUM-NODEBUG arm64 + `atrium_ksig.ko` + `kern.klp.boot_keys` (`key_count=1`)
#   - 3 distinct signed `fresco.ko` versions (`v1`, `v2`, `v3`) + Protocol A
#     GPU hot-swap (`v1 -> v2`) using co-staged `.ko` + `.ko.sig`
#   - Simulated `AttachTier3` failure on `v3` triggering automatic rollback
#     `v3 -> v2` using co-staged backup `old/fresco.ko` + `old/fresco.ko.sig`
#     under `kern.kld.require_sig=1 && kern.securelevel=1`
#   - Missing incumbent `.ko.sig` refusal in `BackupIncumbent` BEFORE
#     `Drain`/`UnloadOld` (`fresco.ko` remains loaded untouched)
#   - Tampered `.ko` rejection (pre-check BEFORE `Drain` AND direct `kldload` in ring 0)
#   - Tier-N `atrium-liveupd reboot-ab --tier-aware --kexec --dry-run` against
#     live guest `sysctl -n vm.phys_segs`
#
# Usage:
#   sh scripts/bootless-w5-securelevel-gpu-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN     default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI    default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW        default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   KLP_OBJ_ROOT    default: $HOME/atrium-vm/klp-obj (read-only)
#   LOADER_LUA_EFI  default: /tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/stand/efi/loader_lua/loader_lua.efi
#   USER_SYSROOT    default: <repo>/sysroot
#   VAAHANA_LOCK    default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR    default: <repo>/scratch/bootless-w5-gate/securelevel-gpu
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,28p' "$0"
            exit 0
            ;;
        *)
            printf 'bootless-w5-securelevel-gpu-vm-check: unknown argument: %s\n' "$1" >&2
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
LIVEUPD_BIN="${LIVEUPD_BIN:-$ROOT/atrium-liveupd/target/$RUST_TARGET/release/atrium-liveupd}"

CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLD="${LLD:-/opt/homebrew/opt/lld/bin/ld.lld}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/bootless-w5-gate/securelevel-gpu}"

KERNEL_BIN="$KLP_KERNEL_OBJ/kernel"
ATRIUM_KSIG_KO="${ATRIUM_KSIG_KO:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko}"

# 12 checks total:
#   1 prerequisites + cross-builds
#   + 1 host fixtures (fresco v1/v2/v3 + .sig + tampered, kexec ELF64 fixture, boot manifests, w5-gpu-hotswap-server)
#   + 1 boot ATRIUM-NODEBUG arm64 + atrium_ksig.ko + kern.kld.require_sig=1 + kern.securelevel=1 + boot_keys=1
#   + 1 load signed fresco.ko v1 at require_sig=1 && securelevel=1
#   + 1 GPU Protocol A hot-swap v1 -> v2 with co-staged .ko + .ko.sig at require_sig=1 && securelevel=1
#   + 1 simulated AttachTier3 failure on v3 -> automatic rollback v3 -> v2 via backup old/fresco.ko{,.sig}
#   + 1 missing incumbent .ko.sig refused in BackupIncumbent BEFORE Drain/UnloadOld (fresco untouched)
#   + 1 tampered .ko rejected (pre-check BEFORE Drain AND direct ring-0 kldload at securelevel=1)
#   + 1 Tier-N reboot-ab --tier-aware --kexec --dry-run validated against live guest vm.phys_segs
#   + 1 non-interference (dmesg panics/traps=0, kenv intact)
#   + 1 PSCI SYSTEM_OFF clean poweroff
#   + 1 disposable cleanup (zero leftover .raw)
gate_begin bootless-w5-securelevel-gpu-vm-check 12

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] || gate_abort "ATRIUM-NODEBUG kernel missing: $KERNEL_BIN"
[ -f "$ATRIUM_KSIG_KO" ] || gate_abort "atrium_ksig.ko missing: $ATRIUM_KSIG_KO"
[ -f "$LOADER_LUA_EFI" ] || gate_abort "arm64 P5B loader_lua.efi missing: $LOADER_LUA_EFI"
EFI_FILE_DESC="$(file "$LOADER_LUA_EFI")"
printf '%s' "$EFI_FILE_DESC" | grep -q "PE32+ executable.*Aarch64" \
    || gate_abort "loader_lua.efi is not PE32+ AArch64: $EFI_FILE_DESC"
[ -f "$USER_SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$USER_SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $USER_SYSROOT"
[ -x "$CLANG" ] && [ -x "$LLD" ] && [ -x "$LLVM_STRIP" ] \
    || gate_abort "clang/ld.lld/llvm-strip missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] || gate_abort "disposable-vm-cleanup.py missing"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --bin atrium-klp) \
        || gate_abort "host build atrium-klp failed"
    (cd "$ROOT/atrium-liveupd" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-liveupd) \
        || gate_abort "cross-build atrium-liveupd ($RUST_TARGET) failed"
fi

[ -x "$ATRIUM_KLP_BIN" ] || gate_abort "atrium-klp missing: $ATRIUM_KLP_BIN"
[ -x "$LIVEUPD_BIN" ] || gate_abort "atrium-liveupd missing: $LIVEUPD_BIN"
ok "prerequisites (arm64 HVF, klp-obj, P5B loader_lua.efi, atrium-klp, atrium-liveupd)"

WORK_DIR="$EVIDENCE_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$EVIDENCE_DIR" "$WORK_DIR"

RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="w5-securelevel-gpu-run-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/w5-securelevel-gpu-stage-${RUN_ID}.tar"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" "$RUN_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$KLP_KERNEL_OBJ" "$ATRIUM_KSIG_KO" "$LOADER_LUA_EFI" "$KLP_SYSROOT" "$USER_SYSROOT" \
    "$ATRIUM_KLP_BIN" "$LIVEUPD_BIN" \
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
    KLP_KERNEL_OBJ_S, ATRIUM_KSIG_KO_S, LOADER_LUA_EFI_S, KLP_SYSROOT, USER_SYSROOT,
    ATRIUM_KLP, LIVEUPD,
    CLANG, LLD, LLVM_STRIP, EVIDENCE_DIR_S, WORK_DIR_S, RESULTS_FILE_S,
    VM_DIR_S, RUN_RAW_NAME, STAGE_TAR_S,
) = sys.argv[1:22]

ROOT = Path(ROOT_S)
SRC = ROOT / "freebsd-src/usr/src"
KOBJ = Path(KLP_KERNEL_OBJ_S)
KERNEL_BIN = KOBJ / "kernel"
ATRIUM_KSIG_KO = Path(ATRIUM_KSIG_KO_S)
LOADER_LUA_EFI = Path(LOADER_LUA_EFI_S)
EVIDENCE_DIR = Path(EVIDENCE_DIR_S)
WORK = Path(WORK_DIR_S)
RESULTS_FILE = Path(RESULTS_FILE_S)
VM_DIR = Path(VM_DIR_S)
RUN_RAW = VM_DIR / RUN_RAW_NAME
STAGE_TAR = Path(STAGE_TAR_S)
SERIAL_BOOT1 = EVIDENCE_DIR / "vaahana-w5-securelevel-gpu-boot1-serial.log"
SERIAL_LOG = EVIDENCE_DIR / "vaahana-w5-securelevel-gpu-serial.log"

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


def flip_elf_text_byte(src_ko: Path, dst_ko: Path):
    """Flip 1 byte in .text so NT_GNU_BUILD_ID stays intact while payload SHA-256 fails."""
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


def build_kexec_elf64(entry: int, paddr1: int, paddr2: int) -> bytes:
    """Build a valid 4K-aligned EM_AARCH64 ELF64 kernel image for kexec dry-run."""
    total_size = 8192
    phdrs = [
        (1, 5, 0, 0xffff_0000_0000_0000, paddr1, 4096, 8192),
        (1, 6, 4096, 0xffff_0000_0010_0000, paddr2, 4096, 4096),
    ]
    buf = bytearray(total_size)
    buf[0:4] = b"\x7fELF"
    buf[4] = 2   # ELFCLASS64
    buf[5] = 1   # ELFDATA2LSB
    buf[6] = 1   # EV_CURRENT
    buf[7] = 9   # ELFOSABI_FREEBSD
    struct.pack_into("<HHI", buf, 16, 2, 183, 1)  # ET_EXEC, EM_AARCH64, EV_CURRENT
    struct.pack_into("<QQ", buf, 24, entry, 64)   # e_entry, e_phoff
    struct.pack_into("<HHH", buf, 52, 64, 56, len(phdrs))
    for idx, (pt, pf, off, va, pa, fsz, msz) in enumerate(phdrs):
        struct.pack_into("<IIQQQQQQ", buf, 64 + idx * 56, pt, pf, off, va, pa, fsz, msz, 4096)
    return bytes(buf)


# ---------------------------------------------------------------------------
# 1. Keys, fresco.ko v1/v2/v3 + tampered, Slot A/B manifests, GPU server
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

root_toml = (
    'schema = "atrium-catalog-root/1"\n'
    'name = "Atrium"\n'
    'version = 1\n'
    'expires = 2000000000\n'
    'threshold = 1\n\n'
    '[[key]]\n'
    f'pem = """\n{root_pub.read_text()}"""\n'
    'roles = ["root"]\n\n'
    '[[key]]\n'
    f'pem = """\n{cat_pub.read_text()}"""\n'
    'roles = ["catalog"]\n\n'
    '[[key]]\n'
    f'pem = """\n{plat_pub.read_text()}"""\n'
    'roles = ["platform"]\n'
    'prefixes = ["org.atrium."]\n'
    'kinds = ["app"]\n\n'
    '[[key]]\n'
    f'pem = """\n{boot_pub.read_text()}"""\n'
    'roles = ["boot"]\n'
)
(WORK / "root.toml").write_text(root_toml)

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
    "tampered": WORK / "kmods/tampered",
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

flip_elf_text_byte(kmod_dirs["v1"] / "fresco.ko", kmod_dirs["tampered"] / "fresco.ko")
shutil.copy2(kmod_dirs["v1"] / "fresco.ko.sig", kmod_dirs["tampered"] / "fresco.ko.sig")

# Sign Slot A boot.manifest
a_files = [
    ("/boot/kernel.A/atrium_ksig.ko", hashlib.sha256(ATRIUM_KSIG_KO.read_bytes()).hexdigest()),
    ("/boot/kernel.A/kernel", hashlib.sha256(KERNEL_BIN.read_bytes()).hexdigest()),
]
a_files.sort(key=lambda x: x[0])
a_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-w5-slotA"]
for p, h in a_files:
    a_lines.append(f"file {p} {h}")
a_lines.append("allow-tunable kern.klp.boot_keys")
boot_a_manifest = WORK / "boot-a.manifest"
boot_a_manifest.write_text("\n".join(a_lines) + "\n")
der_a = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(boot_a_manifest)])
(WORK / "boot-a.manifest.sig").write_text(f"{boot_key_id} {base64.b64encode(der_a).decode('ascii')}\n")

# Build Slot B bundle with physical-addressed arm64 ELF64 kernel (0x60000000..0x60102000 inside Vaahana 2G DRAM 0x40000000..0xc0000000)
# PLUS copy real ATRIUM-NODEBUG kernel into /boot/kernel/kernel for differential kexec observation.
slot_b_bundle = WORK / "slot_b_bundle"
slot_b_kdir = slot_b_bundle / "boot/kernel"
slot_b_kdir.mkdir(parents=True)
kexec_elf = build_kexec_elf64(0xffff_0000_0000_1080, 0x6000_0000, 0x6010_0000)
(slot_b_kdir / "kernel").write_bytes(kexec_elf)
shutil.copy2(ATRIUM_KSIG_KO, slot_b_kdir / "atrium_ksig.ko")

b_files = [
    ("/boot/kernel/atrium_ksig.ko", hashlib.sha256((slot_b_kdir / "atrium_ksig.ko").read_bytes()).hexdigest()),
    ("/boot/kernel/kernel", hashlib.sha256((slot_b_kdir / "kernel").read_bytes()).hexdigest()),
]
b_files.sort(key=lambda x: x[0])
b_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-w5-slotB"]
for p, h in b_files:
    b_lines.append(f"file {p} {h}")
b_lines.append("allow-tunable kern.kld.require_sig")
boot_b_manifest = WORK / "boot-b.manifest"
boot_b_manifest.write_text("\n".join(b_lines) + "\n")
der_b = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(boot_b_manifest)])
(WORK / "boot-b.manifest.sig").write_text(f"{boot_key_id} {base64.b64encode(der_b).decode('ascii')}\n")

# Build guest Protocol A GPU hotswap IPC server (`w5-gpu-hotswap-server`, exact aqueduct-gpu-host/src/hotswap.rs wire)
gpu_srv_dir = WORK / "gpu_srv"
(gpu_srv_dir / "src").mkdir(parents=True)
shutil.copy2(ROOT / "atrium-liveupd/Cargo.lock", gpu_srv_dir / "Cargo.lock")
(gpu_srv_dir / "Cargo.toml").write_text("""[package]
name = "w5-gpu-hotswap-server"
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
gpu_srv_bin = gpu_srv_dir / "target/aarch64-unknown-freebsd/release/w5-gpu-hotswap-server"

add_row(
    "host_fixtures",
    0,
    "arm64 fresco.ko v1/v2/v3 signed + tampered, Slot A/B manifests, kexec ELF64, w5-gpu-hotswap-server",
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
    ("atrium-liveupd", Path(LIVEUPD), True),
    ("w5-gpu-hotswap-server", gpu_srv_bin, True),
    ("root.toml", WORK / "root.toml", False),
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
    tf.add(slot_b_bundle, arcname="slot_b_bundle")

sz = STAGE_TAR.stat().st_size
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)


# ---------------------------------------------------------------------------
# 3. Boot Vaahana arm64 HVF VM & run securelevel=1 + require_sig=1 GPU gate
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


lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
poweroff_rc = -1
try:
    subprocess.run(["cp", "-c", BASE_RAW, str(RUN_RAW)], check=True)
    vmm_cmd = [VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4", "--disk", str(RUN_RAW), "--disk", str(STAGE_TAR)]
    with open(SERIAL_BOOT1, "wb") as logf1:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1)
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p0)

        prep_cmd = (
            "mkdir -p /var/tmp/w5gpu /mnt/esp /boot/kernel.A /boot/loader.conf.d /boot/modules /usr/local/bin "
            "/etc/atrium/opifex /var/db/atrium/liveupd/private /var/run/atrium && "
            "chmod 0755 /var/run/atrium && "
            "tar xf /dev/vtbd1 -C /var/tmp/w5gpu && "
            "ESP_MNT=$(mount -p | awk '$3 == \"msdosfs\" {print $2; exit}') && "
            "if [ -n \"$ESP_MNT\" ]; then "
            "  mkdir -p \"$ESP_MNT/efi/boot\" && "
            "  cp /var/tmp/w5gpu/loader_lua.efi \"$ESP_MNT/efi/boot/bootaa64.efi\" && "
            "  if [ -d \"$ESP_MNT/efi/freebsd\" ]; then cp /var/tmp/w5gpu/loader_lua.efi \"$ESP_MNT/efi/freebsd/loader.efi\"; fi && "
            "  echo ESP_STAGED=mounted:$ESP_MNT; "
            "elif gpart show vtbd0 | grep -q 'efi'; then "
            "  mount -t msdosfs /dev/vtbd0p1 /mnt/esp && "
            "  mkdir -p /mnt/esp/efi/boot && "
            "  cp /var/tmp/w5gpu/loader_lua.efi /mnt/esp/efi/boot/bootaa64.efi && "
            "  if [ -d /mnt/esp/efi/freebsd ]; then cp /var/tmp/w5gpu/loader_lua.efi /mnt/esp/efi/freebsd/loader.efi; fi && "
            "  umount /mnt/esp && echo ESP_STAGED=vtbd0p1; "
            "else echo ESP_STAGED=0; fi && "
            "cp /var/tmp/w5gpu/kernel /var/tmp/w5gpu/atrium_ksig.ko /boot/kernel.A/ && "
            "chmod 555 /boot/kernel.A/kernel /boot/kernel.A/atrium_ksig.ko && "
            "install -m 0644 /var/tmp/w5gpu/boot-a.manifest /boot/kernel.A/boot.manifest && "
            "install -m 0644 /var/tmp/w5gpu/boot-a.manifest.sig /boot/kernel.A/boot.manifest.sig && "
            "install -m 0755 /var/tmp/w5gpu/atrium-liveupd /usr/local/bin/atrium-liveupd && "
            "install -m 0755 /var/tmp/w5gpu/w5-gpu-hotswap-server /usr/local/bin/w5-gpu-hotswap-server && "
            "install -m 0644 /var/tmp/w5gpu/boot_pub.pem /etc/atrium/boot-keys.pem && "
            "install -m 0644 /var/tmp/w5gpu/root.toml /etc/atrium/opifex/root.toml && "
            "install -m 0555 /var/tmp/w5gpu/kmods/v1/fresco.ko /boot/modules/fresco.ko && "
            "install -m 0444 /var/tmp/w5gpu/kmods/v1/fresco.ko.sig /boot/modules/fresco.ko.sig && "
            "rm -f /boot/nextboot.conf && "
            "printf 'kernel=\"kernel.A\"\\n' > /boot/loader.conf.d/atrium-ab.conf && "
            "KVAL=$(cat /var/tmp/w5gpu/boot_keys_tunable.txt) && "
            "printf 'module_path=\"/boot/kernel;/boot/modules\"\\natrium_ksig_load=\"YES\"\\nkern.klp.boot_keys=\"%s\"\\n' \"$KVAL\" > /boot/loader.conf && "
            "sync && echo STAGE_OK"
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 180)
        (EVIDENCE_DIR / "guest-prep.log").write_text(prep_out)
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
        _, p2 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p2)

        guest_script = r"""#!/bin/sh
set -u
D=/var/tmp/w5gpu
RES=$D/guest_results.tsv
rm -f "$RES"
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$3"; }

# 1. Verify ATRIUM-NODEBUG arm64 + atrium_ksig.ko + boot_keys + require_sig=1 + securelevel=1 lock-in
UMACH=$(uname -m)
KIDENT=$(uname -i)
KFILE=$(sysctl -n kern.bootfile)
MVER=$(kenv atrium.boot.manifest_verified 2>/dev/null || echo ERR)
PCR9=$(kenv atrium.tpm.pcr9_measured 2>/dev/null || echo ERR)
KSD=$(sysctl -n kern.atrium_ksig.kld_registered 2>/dev/null || echo ERR)
KCNT=$(sysctl -n kern.atrium_ksig.key_count 2>/dev/null || echo ERR)
sysctl kern.kld.require_sig=1 >/dev/null
sysctl kern.securelevel=1 >/dev/null
RS=$(sysctl -n kern.kld.require_sig 2>/dev/null || echo ERR)
SL=$(sysctl -n kern.securelevel 2>/dev/null || echo ERR)
LOWER_RC=0
sysctl kern.kld.require_sig=0 >/dev/null 2>&1 || LOWER_RC=$?
UNLOAD_KSIG_RC=0
kldunload atrium_ksig >/dev/null 2>&1 || UNLOAD_KSIG_RC=$?

if [ "$UMACH" = "arm64" ] && [ "$KIDENT" = "ATRIUM-NODEBUG" ] && [ "$KFILE" = "/boot/kernel.A/kernel" ] && \
   [ "$MVER" = "1" ] && [ "$PCR9" = "0" ] && [ "$KSD" = "1" ] && [ "$KCNT" = "1" ] && \
   [ "$RS" = "1" ] && [ "$SL" = "1" ] && \
   [ $LOWER_RC -ne 0 ] && [ $UNLOAD_KSIG_RC -ne 0 ]; then
    rec "boot_arm64_ksig_require_sig_securelevel1" 0 "arm64 ATRIUM-NODEBUG manifest_verified=1 require_sig=1 securelevel=1 key_count=1 locked in"
else
    rec "boot_arm64_ksig_require_sig_securelevel1" 1 "m=$UMACH i=$KIDENT bf=$KFILE mver=$MVER pcr9=$PCR9 ksd=$KSD kcnt=$KCNT rs=$RS sl=$SL lower_rc=$LOWER_RC unl_rc=$UNLOAD_KSIG_RC"
fi

# 2. Load signed fresco.ko v1 at kern.kld.require_sig=1 && kern.securelevel=1
kldstat -q -n fresco && kldunload fresco >/dev/null 2>&1 || true
LD1_OUT=$(kldload /boot/modules/fresco.ko 2>&1)
LD1_RC=$?
FV1=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
OK1=$(sysctl -n kern.kld.verifies_ok 2>/dev/null || echo 0)
if [ $LD1_RC -eq 0 ] && kldstat -q -n fresco && [ "$FV1" = "1" ] && [ "$OK1" -ge 1 ]; then
    rec "load_signed_v1_at_securelevel1" 0 "loaded signed fresco.ko v1 under require_sig=1 && securelevel=1 (verifies_ok=$OK1)"
else
    rec "load_signed_v1_at_securelevel1" 1 "rc=$LD1_RC fv1=$FV1 ok1=$OK1 out='$LD1_OUT'"
fi

# 3. Protocol A hot-swap v1 -> v2 using co-staged .ko + .ko.sig at require_sig=1 && securelevel=1
rm -f "$D/gpu_hs_v2.log" /var/run/atrium/w5-gpu.sock
daemon -f -P "$D/gpusock.pid" -o "$D/gpusock.out" /usr/local/bin/w5-gpu-hotswap-server \
    --sock /var/run/atrium/w5-gpu.sock --log "$D/gpu_hs_v2.log"
i=0; while [ $i -lt 50 ] && [ ! -S /var/run/atrium/w5-gpu.sock ]; do sleep 0.1; i=$((i + 1)); done

SWAP_OUT=$(/usr/local/bin/atrium-liveupd swap-kmod fresco \
    "$D/kmods/v2/fresco.ko" "$D/kmods/v2/fresco.ko.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --gpu-hotswap-sock /var/run/atrium/w5-gpu.sock 2>&1)
SWAP_RC=$?
FV2=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
OK2=$(sysctl -n kern.kld.verifies_ok 2>/dev/null || echo 0)
SEQ_V2=$(tr '\n' ' ' < "$D/gpu_hs_v2.log" 2>/dev/null | sed 's/ *$//')
[ -f "$D/gpusock.pid" ] && kill "$(cat "$D/gpusock.pid")" 2>/dev/null || true
if [ $SWAP_RC -eq 0 ] && [ "$FV2" = "2" ] && [ "$OK2" -ge 2 ] && \
   echo "$SEQ_V2" | grep -qE '^drain status detach_tier3 status attach_tier3 resume$'; then
    rec "gpu_protocol_a_swap_v1_to_v2" 0 "swapped v1->v2 via Protocol A ($SEQ_V2) at require_sig=1 & securelevel=1 (ver=$FV2 verifies_ok=$OK2)"
else
    rec "gpu_protocol_a_swap_v1_to_v2" 1 "rc=$SWAP_RC fv2=$FV2 ok2=$OK2 seq='$SEQ_V2' out='$SWAP_OUT'"
fi

# 4. Simulated AttachTier3 failure on v3 -> automatic rollback v3 -> v2 using co-staged old/fresco.ko{,.sig}
install -m 0555 "$D/kmods/v2/fresco.ko" /boot/modules/fresco.ko
install -m 0444 "$D/kmods/v2/fresco.ko.sig" /boot/modules/fresco.ko.sig
rm -f "$D/gpu_hs_v3.log" /var/run/atrium/w5-gpu.sock
daemon -f -P "$D/gpusock2.pid" -o "$D/gpusock2.out" /usr/local/bin/w5-gpu-hotswap-server \
    --sock /var/run/atrium/w5-gpu.sock --log "$D/gpu_hs_v3.log" --fail-attach
i=0; while [ $i -lt 50 ] && [ ! -S /var/run/atrium/w5-gpu.sock ]; do sleep 0.1; i=$((i + 1)); done

RB_OUT=$(/usr/local/bin/atrium-liveupd swap-kmod fresco \
    "$D/kmods/v3/fresco.ko" "$D/kmods/v3/fresco.ko.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --gpu-hotswap-sock /var/run/atrium/w5-gpu.sock 2>&1)
RB_RC=$?
FV_RB=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
OK_RB=$(sysctl -n kern.kld.verifies_ok 2>/dev/null || echo 0)
SEQ_RB=$(tr '\n' ' ' < "$D/gpu_hs_v3.log" 2>/dev/null | sed 's/ *$//')
[ -f "$D/gpusock2.pid" ] && kill "$(cat "$D/gpusock2.pid")" 2>/dev/null || true
if [ $RB_RC -ne 0 ] && kldstat -q -n fresco && [ "$FV_RB" = "2" ] && [ "$OK_RB" -ge 4 ] && \
   echo "$SEQ_RB" | grep -q "attach_tier3"; then
    rec "gpu_protocol_a_attach_fail_rollback" 0 "AttachTier3 failure on v3 auto-rolled back to signed v2 at securelevel=1 (ver=$FV_RB verifies_ok=$OK_RB)"
else
    rec "gpu_protocol_a_attach_fail_rollback" 1 "rb_rc=$RB_RC fv_rb=$FV_RB ok_rb=$OK_RB seq='$SEQ_RB' out='$RB_OUT'"
fi

# 5. Missing incumbent .ko.sig refuses in BackupIncumbent BEFORE Drain/UnloadOld (fresco untouched)
rm -f /boot/modules/fresco.ko.sig "$D/gpu_hs_nosig.log" /var/run/atrium/w5-gpu.sock
daemon -f -P "$D/gpusock3.pid" -o "$D/gpusock3.out" /usr/local/bin/w5-gpu-hotswap-server \
    --sock /var/run/atrium/w5-gpu.sock --log "$D/gpu_hs_nosig.log"
i=0; while [ $i -lt 50 ] && [ ! -S /var/run/atrium/w5-gpu.sock ]; do sleep 0.1; i=$((i + 1)); done

NOSIG_OUT=$(/usr/local/bin/atrium-liveupd swap-kmod fresco \
    "$D/kmods/v3/fresco.ko" "$D/kmods/v3/fresco.ko.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --gpu-hotswap-sock /var/run/atrium/w5-gpu.sock 2>&1)
NOSIG_RC=$?
FV_NOSIG=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
NOSIG_LINES=0
[ -f "$D/gpu_hs_nosig.log" ] && NOSIG_LINES=$(wc -l < "$D/gpu_hs_nosig.log" | tr -d ' ')
[ -f "$D/gpusock3.pid" ] && kill "$(cat "$D/gpusock3.pid")" 2>/dev/null || true
install -m 0444 "$D/kmods/v2/fresco.ko.sig" /boot/modules/fresco.ko.sig
if [ $NOSIG_RC -ne 0 ] && kldstat -q -n fresco && [ "$FV_NOSIG" = "2" ] && [ "$NOSIG_LINES" = "0" ] && \
   echo "$NOSIG_OUT" | grep -qi "missing while kern.kld.require_sig=1"; then
    rec "missing_incumbent_sig_refused_before_drain" 0 "BackupIncumbent refused missing incumbent .ko.sig before Drain/UnloadOld (drain_cmds=0 ver=$FV_NOSIG)"
else
    rec "missing_incumbent_sig_refused_before_drain" 1 "rc=$NOSIG_RC fv=$FV_NOSIG lines=$NOSIG_LINES out='$NOSIG_OUT'"
fi

# 6. Tampered .ko rejected by BOTH liveupd pre-check AND direct ring-0 kldload at require_sig=1 && securelevel=1
rm -f "$D/gpu_hs_tamp.log" /var/run/atrium/w5-gpu.sock
daemon -f -P "$D/gpusock4.pid" -o "$D/gpusock4.out" /usr/local/bin/w5-gpu-hotswap-server \
    --sock /var/run/atrium/w5-gpu.sock --log "$D/gpu_hs_tamp.log"
i=0; while [ $i -lt 50 ] && [ ! -S /var/run/atrium/w5-gpu.sock ]; do sleep 0.1; i=$((i + 1)); done

TAMP_SWAP_OUT=$(/usr/local/bin/atrium-liveupd swap-kmod fresco \
    "$D/kmods/tampered/fresco.ko" "$D/kmods/tampered/fresco.ko.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --gpu-hotswap-sock /var/run/atrium/w5-gpu.sock 2>&1)
TAMP_SWAP_RC=$?
TAMP_LINES=0
[ -f "$D/gpu_hs_tamp.log" ] && TAMP_LINES=$(wc -l < "$D/gpu_hs_tamp.log" | tr -d ' ')
[ -f "$D/gpusock4.pid" ] && kill "$(cat "$D/gpusock4.pid")" 2>/dev/null || true

kldunload fresco >/dev/null 2>&1 || true
FAIL_BEFORE=$(sysctl -n kern.kld.verifies_fail 2>/dev/null || echo 0)
TAMP_KLD_OUT=$(kldload "$D/kmods/tampered/fresco.ko" 2>&1)
TAMP_KLD_RC=$?
FAIL_AFTER=$(sysctl -n kern.kld.verifies_fail 2>/dev/null || echo 0)
if [ $TAMP_SWAP_RC -ne 0 ] && [ "$TAMP_LINES" = "0" ] && \
   [ $TAMP_KLD_RC -ne 0 ] && ! kldstat -q -n fresco && [ "$FAIL_AFTER" -gt "$FAIL_BEFORE" ]; then
    rec "tampered_ko_rejected_precheck_and_ring0" 0 "tampered .ko rejected in pre-check (cmds=0) and ring-0 kldload (verifies_fail $FAIL_BEFORE->$FAIL_AFTER)"
else
    rec "tampered_ko_rejected_precheck_and_ring0" 1 "swap_rc=$TAMP_SWAP_RC lines=$TAMP_LINES kld_rc=$TAMP_KLD_RC fail=$FAIL_BEFORE->$FAIL_AFTER out='$TAMP_SWAP_OUT' / '$TAMP_KLD_OUT'"
fi

# 7. Tier-N reboot-ab --tier-aware --kexec --dry-run:
#    Positive: physical-addressed EM_AARCH64 ELF64 inside live guest vm.phys_segs
#    Negative: virtual-addressed /boot/kernel.A/kernel (0xffff000000000800) refused cleanly
sysctl -n vm.phys_segs > "$D/vm_phys_segs.txt"
STAGE_B_OUT=$(/usr/local/bin/atrium-liveupd stage-ab \
    --bundle-dir "$D/slot_b_bundle" \
    --manifest "$D/boot-b.manifest" \
    --sig "$D/boot-b.manifest.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --tpm-tier N \
    --reason "w5 kexec phys_segs gate" 2>&1)
STAGE_B_RC=$?
KEXEC_OUT=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --kexec --dry-run --json 2>&1)
KEXEC_RC=$?
cp /boot/kernel.A/kernel /boot/kernel.B/kernel
KEXEC_VIRT_OUT=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --kexec --dry-run --json 2>&1)
KEXEC_VIRT_RC=$?
if [ $STAGE_B_RC -eq 0 ] && [ $KEXEC_RC -eq 0 ] && \
   echo "$KEXEC_OUT" | grep -q '"tpm_present":false' && \
   echo "$KEXEC_OUT" | grep -q '"effective_tier":"N"' && \
   echo "$KEXEC_OUT" | grep -q '"reboot_mode":"kexec"' && \
   echo "$KEXEC_OUT" | grep -q '"action":"kexec_dry_run"' && \
   echo "$KEXEC_OUT" | grep -q '"segment_count":2' && \
   [ $KEXEC_VIRT_RC -ne 0 ] && echo "$KEXEC_VIRT_OUT" | grep -qiE "not 4096-byte aligned|invalid kernel ELF64"; then
    rec "reboot_ab_tier_n_kexec_dry_run_phys_segs" 0 "Tier-N reboot-ab --kexec --dry-run passed physical ELF64 against live vm.phys_segs ($KEXEC_OUT) and refused virtual-paddr kernel ($KEXEC_VIRT_OUT)"
else
    rec "reboot_ab_tier_n_kexec_dry_run_phys_segs" 1 "stage_rc=$STAGE_B_RC ($STAGE_B_OUT) kexec_rc=$KEXEC_RC ($KEXEC_OUT) virt_rc=$KEXEC_VIRT_RC ($KEXEC_VIRT_OUT)"
fi

# 8. Non-interference
PANIC_HITS=$(dmesg | grep -ciE 'panic:|fatal trap' || true)
KENV_OK=$(kenv | grep -c 'currdev=' || true)
if [ "$PANIC_HITS" = "0" ] && [ "$KENV_OK" -ge 1 ]; then
    rec "non_interference" 0 "kenv intact, dmesg panics/traps=0"
else
    rec "non_interference" 1 "panic_hits=$PANIC_HITS kenv_ok=$KENV_OK"
fi

sysctl kern.klp kern.kld kern.atrium_ksig kern.securelevel > "$D/final_sysctls.txt" 2>&1
dmesg > "$D/guest_dmesg.txt" 2>&1
"""
        b64 = base64.b64encode(guest_script.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/w5gpu/run_gate.sh && chmod 755 /var/tmp/w5gpu/run_gate.sh", "WRSCR", 60)
        guest_out = send_cmd(proc, reader, "sh /var/tmp/w5gpu/run_gate.sh; echo GUEST_DONE=$?", "GRUN", 240)
        (EVIDENCE_DIR / "guest-run.log").write_text(guest_out)

        dump_out = send_cmd(
            proc,
            reader,
            "echo '---RESULTS_BEGIN---'; cat /var/tmp/w5gpu/guest_results.tsv 2>/dev/null || true; echo '---RESULTS_END---'; "
            "echo '---PHYS_SEGS---'; cat /var/tmp/w5gpu/vm_phys_segs.txt 2>/dev/null || true; "
            "echo '---SYSCTLS---'; cat /var/tmp/w5gpu/final_sysctls.txt 2>/dev/null || true",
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

leftover_raws = [p.name for p in VM_DIR.glob("*.raw") if p.name != Path(BASE_RAW).name]
cleanup_ok = 0 if (not RUN_RAW.exists() and not STAGE_TAR.exists() and not leftover_raws) else 1
add_row("psci_poweroff", poweroff_rc, "PSCI SYSTEM_OFF clean poweroff")
add_row("disposable_cleanup", cleanup_ok, f"disposable-vm-cleanup.py removed RUN_RAW; leftovers={leftover_raws}")

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
PY
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "bootless-w5-securelevel-gpu gate runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
