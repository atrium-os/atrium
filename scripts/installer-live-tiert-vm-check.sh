#!/bin/sh
# installer-live-tiert-vm-check.sh: End-to-end Atrium standalone live
# installer -> blank NVMe -> Conditor guided install -> detach live media ->
# autonomous cold-boot -> OOBE account/TPM provisioning -> live /dev/efi
# Secure Boot enrolment -> Tier T cold-boot VM gate under Vaahana x86-sys.
#
# Usage:
#   sh scripts/installer-live-tiert-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,8p' "$0"
            exit 0
            ;;
        *)
            printf 'installer-live-tiert-vm-check: unknown argument: %s\n' "$1" >&2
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
VAAHANA_UEFI_SB="${VAAHANA_UEFI_SB:-$HOME/src/vaahana/guest/uefi/vaahana-uefi-x86-tpm2-sb.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-amd64/base.raw}"
FBSD_SRC="${FBSD_SRC:-$ROOT/freebsd-src/usr/src}"
KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/atrium-vm/klp-obj-amd64}"
KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/sys/ATRIUM-NODEBUG}"
KLP_SYSROOT="${KLP_SYSROOT:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/tmp}"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot-amd64}"
KERNEL_BIN="${KERNEL_BIN:-$KLP_KERNEL_OBJ/kernel}"
TESSERA_KO="${TESSERA_KO:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-tessera/kmod/tessera_fs.ko}"
if [ -z "${ATRIUM_KSIG_KO:-}" ]; then
    if [ -f "$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko" ]; then
        ATRIUM_KSIG_KO="$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko"
    else
        ATRIUM_KSIG_KO="$KLP_OBJ_ROOT/atrium_ksig.ko"
    fi
fi
LOADER_LUA_EFI="${LOADER_LUA_EFI:-/tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/stand/efi/loader_lua/loader_lua.efi}"

CONDITORD_BIN="${CONDITORD_BIN:-$ROOT/conditor/target/$RUST_TARGET/release/conditord}"
TUI_BIN="${TUI_BIN:-$ROOT/conditor/target/$RUST_TARGET/release/atrium-install-tui}"
OOBE_BIN="${OOBE_BIN:-$ROOT/atrium-oobe/target/$RUST_TARGET/release/atrium-oobe}"
ATRIUM_TPM_BIN="${ATRIUM_TPM_BIN:-$ROOT/arca/atrium-tpm/target/$RUST_TARGET/release/atrium-tpm}"
ARCAD_BIN="${ARCAD_BIN:-$ROOT/arca/arcad/target/$RUST_TARGET/release/arcad}"
ARCA_PROBE_BIN="${ARCA_PROBE_BIN:-$ROOT/arca/arcad/target/$RUST_TARGET/release/arca-probe}"
MKFS_TESSERA="${MKFS_TESSERA:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera}"
TESSERA_FSCK="${TESSERA_FSCK:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck}"
DEVFS_RULES="${DEVFS_RULES:-$ROOT/etc/atrium.devfs.rules}"
BUILD_LIVE_SH="${BUILD_LIVE_SH:-$ROOT/scripts/build-live-installer.sh}"

CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLD="${LLD:-/opt/homebrew/opt/lld/bin/ld.lld}"
LLVM_NM="${LLVM_NM:-/opt/homebrew/opt/llvm/bin/llvm-nm}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/installer-live-tiert-gate}"

gate_begin installer-live-tiert-vm-check 16

[ -x "$VAAHANA_BIN" ] || gate_abort "vaahana missing: $VAAHANA_BIN"
"$VAAHANA_BIN" x86-sys --help 2>&1 | grep -q -- '--efivars' \
    || gate_abort "vaahana x86-sys missing --efivars support: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI_SB" ] || gate_abort "OVMF-SB firmware missing: $VAAHANA_UEFI_SB"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] || gate_abort "KERNEL_BIN missing: $KERNEL_BIN"
[ -f "$TESSERA_KO" ] || gate_abort "TESSERA_KO missing: $TESSERA_KO"
[ -f "$ATRIUM_KSIG_KO" ] || gate_abort "ATRIUM_KSIG_KO missing: $ATRIUM_KSIG_KO"
[ -f "$LOADER_LUA_EFI" ] || gate_abort "LOADER_LUA_EFI missing: $LOADER_LUA_EFI"
[ -f "$DEVFS_RULES" ] || gate_abort "atrium.devfs.rules missing: $DEVFS_RULES"
[ -f "$BUILD_LIVE_SH" ] || gate_abort "build-live-installer.sh missing: $BUILD_LIVE_SH"
[ -f "$USER_SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$USER_SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot-amd64 incomplete: $USER_SYSROOT"
[ -x "$CLANG" ] && [ -x "$LLD" ] && [ -x "$LLVM_STRIP" ] || gate_abort "llvm tools missing"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"
command -v cc >/dev/null 2>&1 || gate_abort "host cc missing"
command -v swtpm >/dev/null 2>&1 || gate_abort "swtpm missing"

file "$LOADER_LUA_EFI" | grep -q 'PE32+.*x86-64' \
    || gate_abort "LOADER_LUA_EFI is not PE32+ x86-64: $LOADER_LUA_EFI"
if [ -x "$LLVM_NM" ] && [ -f "${LOADER_LUA_EFI%.efi}.sym.full" ]; then
    "$LLVM_NM" "${LOADER_LUA_EFI%.efi}.sym.full" 2>/dev/null | grep -q 'efi_atrium_secure_boot_init' \
        || gate_abort "amd64 loader_lua is missing efi_atrium_secure_boot_init"
    "$LLVM_NM" "${LOADER_LUA_EFI%.efi}.sym.full" 2>/dev/null | grep -q 'tessera_fsops' \
        || gate_abort "amd64 loader_lua is missing tessera_fsops"
fi

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/conditor" && cargo build --offline --release --target "$RUST_TARGET" --bin conditord --bin atrium-install-tui) \
        || gate_abort "cross-build conditord/atrium-install-tui ($RUST_TARGET) failed"
    (cd "$ROOT/atrium-oobe" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-oobe) \
        || gate_abort "cross-build atrium-oobe ($RUST_TARGET) failed"
    (cd "$ROOT/arca/atrium-tpm" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-tpm) \
        || gate_abort "cross-build atrium-tpm ($RUST_TARGET) failed"
    (cd "$ROOT/arca/arcad" && cargo build --offline --release --target "$RUST_TARGET" --bin arcad --bin arca-probe) \
        || gate_abort "cross-build arcad/arca-probe ($RUST_TARGET) failed"
    if [ ! -x "$MKFS_TESSERA" ] || [ ! -x "$TESSERA_FSCK" ]; then
        TESSERA_CORE_LIB="${TESSERA_CORE_LIB:-$ROOT/atrium-tessera/core/build-cross-rs-amd64}"
        (cd "$ROOT/atrium-tessera/rs" && TESSERA_CORE_LIB="$TESSERA_CORE_LIB" cargo build --offline --release --target "$RUST_TARGET" -p tessera-tools --bin mkfs-tessera --bin tessera-fsck) \
            || gate_abort "cross-build tessera-tools ($RUST_TARGET) failed"
    fi
fi

for bin in "$CONDITORD_BIN" "$TUI_BIN" "$OOBE_BIN" "$ATRIUM_TPM_BIN" "$ARCAD_BIN" "$ARCA_PROBE_BIN" "$MKFS_TESSERA" "$TESSERA_FSCK"; do
    [ -x "$bin" ] || gate_abort "required amd64 binary missing: $bin"
done
ok "prerequisites (vaahana --efivars/--nvme, OVMF-SB+TPM2, ATRIUM-NODEBUG, loader_lua.efi, conditor/oobe/arca/tessera tools)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR/work"
RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
PREP_RAW_NAME="inst-tiert-prep-${RUN_ID}.raw"
LIVE_WORK_RAW_NAME="inst-tiert-livework-${RUN_ID}.raw"
LIVE_MEDIA_RAW_NAME="inst-tiert-livemedia-${RUN_ID}.raw"
TARGET_NVME_RAW_NAME="inst-tiert-nvme-${RUN_ID}.raw"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" \
        "$VM_DIR" "$PREP_RAW_NAME" "$LIVE_WORK_RAW_NAME" "$LIVE_MEDIA_RAW_NAME" "$TARGET_NVME_RAW_NAME" >/dev/null 2>&1 || true
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$FBSD_SRC" "$VAAHANA_BIN" "$VAAHANA_UEFI_SB" "$BASE_RAW" \
    "$KLP_KERNEL_OBJ" "$KLP_SYSROOT" "$KERNEL_BIN" "$TESSERA_KO" "$ATRIUM_KSIG_KO" \
    "$LOADER_LUA_EFI" "$CONDITORD_BIN" "$TUI_BIN" "$OOBE_BIN" "$ATRIUM_TPM_BIN" \
    "$ARCAD_BIN" "$ARCA_PROBE_BIN" "$MKFS_TESSERA" "$TESSERA_FSCK" "$DEVFS_RULES" \
    "$BUILD_LIVE_SH" "$CLANG" "$LLD" "$LLVM_STRIP" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$RESULTS_FILE" \
    "$PREP_RAW_NAME" "$LIVE_WORK_RAW_NAME" "$LIVE_MEDIA_RAW_NAME" "$TARGET_NVME_RAW_NAME" <<'PY' || py_rc=$?
import base64
import contextlib
import datetime
import fcntl
import hashlib
import json
import os
import platform
import re
import shlex
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import uuid
from pathlib import Path

(
    ROOT_S, SRC_S, VAAHANA, UEFI_SB, BASE_RAW_S,
    KOBJ_S, KSYSROOT, KERNEL_BIN_S, TESSERA_KO_S, ATRIUM_KSIG_KO_S,
    LOADER_LUA_EFI_S, CONDITORD_BIN, TUI_BIN, OOBE_BIN, ATRIUM_TPM_BIN,
    ARCAD_BIN, ARCA_PROBE_BIN, MKFS_TESSERA, TESSERA_FSCK, DEVFS_RULES,
    BUILD_LIVE_SH, CLANG, LLD, LLVM_STRIP, LOCK_PATH, EVIDENCE_DIR_S, RESULTS_FILE_S,
    PREP_RAW_NAME, LIVE_WORK_RAW_NAME, LIVE_MEDIA_RAW_NAME, TARGET_NVME_RAW_NAME,
) = sys.argv[1:32]

ROOT = Path(ROOT_S)
SRC = Path(SRC_S)
BASE_RAW = Path(BASE_RAW_S)
VM_DIR = BASE_RAW.parent
KOBJ = Path(KOBJ_S)
KERNEL_BIN = Path(KERNEL_BIN_S)
TESSERA_KO = Path(TESSERA_KO_S)
ATRIUM_KSIG_KO = Path(ATRIUM_KSIG_KO_S)
LOADER_LUA_EFI = Path(LOADER_LUA_EFI_S)
EVIDENCE_DIR = Path(EVIDENCE_DIR_S)
RESULTS_FILE = Path(RESULTS_FILE_S)
WORK = EVIDENCE_DIR / "work"

PREP_RAW = VM_DIR / PREP_RAW_NAME
LIVE_WORK_RAW = VM_DIR / LIVE_WORK_RAW_NAME
LIVE_MEDIA_RAW = VM_DIR / LIVE_MEDIA_RAW_NAME
TARGET_NVME_RAW = VM_DIR / TARGET_NVME_RAW_NAME
STAGE_TAR = Path(tempfile.gettempdir()) / f"inst-tiert-stage-{os.getpid()}.tar"
EFIVARS_FD = EVIDENCE_DIR / "efivars-live-tiert.fd"
TPM_STATE_DIR = WORK / "swtpm-state"
LIVE_STAGE_DIR = WORK / "live-stage"

CROCKFORD_6X5_RE = re.compile(r"^[0-9A-HJKMNP-TV-Z]{5}(?:-[0-9A-HJKMNP-TV-Z]{5}){5}$")
GIB = 1024 * 1024 * 1024
MIB = 1024 * 1024

rows = []

def add_row(name, rc, summary):
    clean = " ".join(str(summary).replace("\t", " ").split())
    rows.append((name, rc, clean))

def run_host(cmd, cwd=None, env=None):
    res = subprocess.run(cmd, cwd=cwd, env=env, text=True, capture_output=True)
    if res.returncode != 0:
        raise RuntimeError(
            f"host cmd failed (rc={res.returncode}): {' '.join(map(str, cmd))}\n"
            f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    return res

def find_libcrypto_flags():
    try:
        c_res = subprocess.run(["pkg-config", "--cflags", "libcrypto"], text=True, capture_output=True)
        l_res = subprocess.run(["pkg-config", "--libs", "libcrypto"], text=True, capture_output=True)
        if c_res.returncode == 0 and l_res.returncode == 0:
            return shlex.split(c_res.stdout), shlex.split(l_res.stdout)
    except OSError:
        pass
    for prefix in (
        "/opt/homebrew/opt/openssl@3",
        "/opt/homebrew/opt/openssl",
        "/usr/local/opt/openssl@3",
        "/usr/local/opt/openssl",
    ):
        p = Path(prefix)
        if (p / "include/openssl/pkcs7.h").exists():
            return ([f"-I{p / 'include'}"], [f"-L{p / 'lib'}", "-lcrypto"])
    return ([], ["-lcrypto"])

# ── Check 2: Host fixtures + live installer staging ─────────────────────────
EFI_GLOBAL_VARIABLE_GUID = uuid.UUID("8be4df61-93ca-11d2-aa0d-00e098032b8c").bytes_le
EFI_IMAGE_SECURITY_DATABASE_GUID = uuid.UUID("d719b2cb-3d3a-4596-a3bc-dad00e67656f").bytes_le
EFI_CERT_X509_GUID = uuid.UUID("a5c059a1-94e4-4aa7-87b5-ab155c2bf072").bytes_le
EFI_CERT_TYPE_PKCS7_GUID = uuid.UUID("4aafd29d-68df-49ee-8aa9-347d375665a7").bytes_le
ATRIUM_OWNER_GUID = uuid.UUID("a7b4c8d1-5e23-4a9b-8c12-41545249554d").bytes_le
EFI_VAR_ATTR_TIME_AUTH = 0x27

def build_x509_esl(cert_der: bytes, owner_guid: bytes = ATRIUM_OWNER_GUID) -> bytes:
    sig_size = 16 + len(cert_der)
    list_size = 28 + sig_size
    return EFI_CERT_X509_GUID + struct.pack("<III", list_size, 0, sig_size) + owner_guid + cert_der

def build_auth_var_v2(var_name: str, vendor_guid: bytes, esl_bytes: bytes, signer_pem: Path, signer_key: Path) -> bytes:
    now = datetime.datetime(2026, 12, 6, 8, 30, 0)
    efi_time = struct.pack(
        "<HBBBBBBIBBBB",
        now.year, now.month, now.day, now.hour, now.minute, now.second,
        0, 0, 0, 0, 0, 0,
    )
    name_utf16_no_nul = var_name.encode("utf-16le")
    preimage = name_utf16_no_nul + vendor_guid + struct.pack("<I", EFI_VAR_ATTR_TIME_AUTH) + efi_time + esl_bytes
    preimage_path = WORK / f"{var_name}_preimage.bin"
    p7_path = WORK / f"{var_name}_sig.p7"
    preimage_path.write_bytes(preimage)
    run_host([
        "openssl", "smime", "-sign",
        "-binary", "-outform", "DER",
        "-signer", str(signer_pem),
        "-inkey", str(signer_key),
        "-md", "sha256",
        "-noattr",
        "-in", str(preimage_path),
        "-out", str(p7_path),
    ])
    p7 = p7_path.read_bytes()
    dw_len = 24 + len(p7)
    win_cert = struct.pack("<IHH", dw_len, 0x0200, 0x0EF1) + EFI_CERT_TYPE_PKCS7_GUID + p7
    return efi_time + win_cert + esl_bytes

keys_dir = WORK / "keys"
keys_dir.mkdir(parents=True)

def gen_rsa_cert(name: str, cn: str):
    key = keys_dir / f"{name}.key"
    pem = keys_dir / f"{name}.pem"
    der = keys_dir / f"{name}.der"
    run_host([
        "openssl", "req", "-newkey", "rsa:2048", "-nodes",
        "-keyout", str(key),
        "-x509", "-sha256", "-days", "3650",
        "-subj", f"/CN={cn}",
        "-out", str(pem),
    ])
    run_host(["openssl", "x509", "-in", str(pem), "-outform", "DER", "-out", str(der)])
    return key, pem, der

pk_key, pk_pem, pk_der = gen_rsa_cert("PK", "Atrium Live TierT PK")
kek_key, kek_pem, kek_der = gen_rsa_cert("KEK", "Atrium Live TierT KEK")
db_key, db_pem, db_der = gen_rsa_cert("db", "Atrium Live TierT db")

bundles_dir = WORK / "bundles"
bundles_dir.mkdir(parents=True)
pk_esl = build_x509_esl(pk_der.read_bytes())
kek_esl = build_x509_esl(kek_der.read_bytes())
db_esl = build_x509_esl(db_der.read_bytes())
(bundles_dir / "db.auth").write_bytes(build_auth_var_v2("db", EFI_IMAGE_SECURITY_DATABASE_GUID, db_esl, kek_pem, kek_key))
(bundles_dir / "KEK.auth").write_bytes(build_auth_var_v2("KEK", EFI_GLOBAL_VARIABLE_GUID, kek_esl, pk_pem, pk_key))
(bundles_dir / "PK.auth").write_bytes(build_auth_var_v2("PK", EFI_GLOBAL_VARIABLE_GUID, pk_esl, pk_pem, pk_key))

# Host efisign/uefisign + signed amd64 loader_lua.efi
if (SRC / "usr.sbin/efisign/efisign.c").exists():
    uefisign_dir = SRC / "usr.sbin/efisign"
    uefisign_main = "efisign.c"
else:
    uefisign_dir = SRC / "usr.sbin/uefisign"
    uefisign_main = "uefisign.c"
cflags, libs = find_libcrypto_flags()
uefisign_bin = WORK / "uefisign"
run_host([
    "cc", "-O2", "-Wall", f"-I{uefisign_dir}", *cflags,
    "-o", str(uefisign_bin),
    str(uefisign_dir / uefisign_main),
    str(uefisign_dir / "child.c"),
    str(uefisign_dir / "pe.c"),
    str(uefisign_dir / "pkcs11.c"),
    *libs,
])
loader_signed_efi = WORK / "loader_lua.signed.efi"
run_host([
    str(uefisign_bin),
    "-c", str(db_pem),
    "-k", str(db_key),
    "-o", str(loader_signed_efi),
    "-v", str(LOADER_LUA_EFI),
])
run_host([str(uefisign_bin), "-V", str(loader_signed_efi)])
signed_loader_sha = hashlib.sha256(loader_signed_efi.read_bytes()).hexdigest()

# P-256 boot keypair + signed boot.manifest
boot_priv = keys_dir / "boot_priv.pem"
boot_pub = keys_dir / "boot_pub.pem"
root_priv = keys_dir / "root_priv.pem"
root_pub = keys_dir / "root_pub.pem"
cat_priv = keys_dir / "cat_priv.pem"
cat_pub = keys_dir / "cat_pub.pem"
for priv, pub in ((boot_priv, boot_pub), (root_priv, root_pub), (cat_priv, cat_pub)):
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
    f'pem = """\n{boot_pub.read_text()}"""\n'
    'roles = ["boot"]\n'
)
(WORK / "root.toml").write_text(root_toml)

boot_files = sorted([
    ("/boot/kernel/atrium_ksig.ko", hashlib.sha256(ATRIUM_KSIG_KO.read_bytes()).hexdigest()),
    ("/boot/kernel/kernel", hashlib.sha256(KERNEL_BIN.read_bytes()).hexdigest()),
    ("/boot/kernel/tessera_fs.ko", hashlib.sha256(TESSERA_KO.read_bytes()).hexdigest()),
], key=lambda x: x[0])

allowed_tunables = sorted([
    "acpi.rsdt",
    "acpi.xsdt",
    "acpi.xsdt_length",
    "autoboot_delay",
    "boot_serial",
    "comconsole_pcidev",
    "comconsole_port",
    "comconsole_speed",
    "hint.atrtc.0.at",
    "hint.atrtc.0.irq",
    "hint.atrtc.0.port",
    "hint.attimer.0.at",
    "hint.attimer.0.irq",
    "hint.attimer.0.port",
    "hint.uart.0.at",
    "hint.uart.0.flags",
    "hint.uart.0.port",
    "kern.kld.require_sig",
    "kern.klp.boot_keys",
    "kern.sched.name",
])
m_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-installer-tier-t"]
for p, h in boot_files:
    m_lines.append(f"file {p} {h}")
for t in allowed_tunables:
    m_lines.append(f"allow-tunable {t}")
manifest_path = WORK / "boot.manifest"
manifest_bytes = ("\n".join(m_lines) + "\n").encode("utf-8")
manifest_path.write_bytes(manifest_bytes)
der_sig = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(manifest_path)])
sig_path = WORK / "boot.manifest.sig"
sig_path.write_text(f"{boot_key_id} {base64.b64encode(der_sig).decode('ascii')}\n")
expected_pcr9 = hashlib.sha256(b"\x00" * 32 + hashlib.sha256(manifest_bytes).digest()).hexdigest()
(WORK / "expected_pcr9.txt").write_text(expected_pcr9 + "\n")

rogue_dir = WORK / "rogue"
rogue_dir.mkdir(parents=True)
rogue_c = rogue_dir / "rogue_unsigned.c"
rogue_c.write_text("""#include <sys/param.h>
#include <sys/kernel.h>
#include <sys/module.h>

static int
rogue_modevent(module_t mod __unused, int type, void *data __unused)
{
    return (type == MOD_LOAD || type == MOD_UNLOAD) ? 0 : EOPNOTSUPP;
}

static moduledata_t rogue_mod = { "rogue_unsigned", rogue_modevent, NULL };
DECLARE_MODULE(rogue_unsigned, rogue_mod, SI_SUB_DRIVERS, SI_ORDER_MIDDLE);
MODULE_VERSION(rogue_unsigned, 1);
""")
rogue_ko = WORK / "rogue_unsigned.ko"
run_host([
    CLANG, "-target", "x86_64-unknown-freebsd16.0",
    f"--sysroot={KSYSROOT}", f"-B{KSYSROOT}/usr/bin",
    "-c", "-O2", "-pipe", "-fno-common", "-fno-strict-aliasing", "-g", "-gdwarf-4", "-nostdinc",
    f"-I{KOBJ}", f"-I{SRC}/sys", f"-I{SRC}/sys/contrib/ck/include",
    "-D_KERNEL", "-DKLD_MODULE", "-DHAVE_KERNEL_OPTION_HEADERS",
    "-include", f"{KOBJ}/opt_global.h",
    "-fno-omit-frame-pointer", "-mno-omit-leaf-frame-pointer",
    "-mcmodel=kernel", "-mno-red-zone", "-mno-mmx", "-mno-sse", "-msoft-float",
    "-fno-asynchronous-unwind-tables", "-ffreestanding", "-fwrapv", "-fstack-protector-strong",
    "-fpatchable-function-entry=5,0", "-mno-aes", "-mno-avx", "-std=gnu17", "-Werror",
    str(rogue_c), "-o", str(rogue_dir / "rogue_unsigned.o"),
], cwd=KOBJ)
run_host([
    LLD, "-m", "elf_x86_64_fbsd", "-warn-common", "--build-id=sha1",
    "-T", str(SRC / "sys/conf/ldscript.kmod.amd64"), "-r",
    "-o", str(rogue_ko), str(rogue_dir / "rogue_unsigned.o"),
])

pcr_tool_dir = WORK / "pcr_tool"
(pcr_tool_dir / "src").mkdir(parents=True)
shutil.copy2(ROOT / "arca/atrium-tpm/Cargo.lock", pcr_tool_dir / "Cargo.lock")
(pcr_tool_dir / "Cargo.toml").write_text(f"""[package]
name = "inst-pcr-tool"
version = "0.1.0"
edition = "2021"

[dependencies]
atrium-tpm = {{ path = "{ROOT}/arca/atrium-tpm" }}
""")
(pcr_tool_dir / "src/main.rs").write_text("""use std::fs;
use std::process::ExitCode;
use atrium_tpm::boot::{hex_encode, pcr_selection};
use atrium_tpm::crypto::ct_eq;
use atrium_tpm::{BootManifest, DevTpm, TpmClient};

fn main() -> ExitCode {
    let manifest_text = fs::read_to_string("/boot/kernel/boot.manifest").expect("read boot.manifest");
    let manifest = BootManifest::parse(&manifest_text).expect("parse boot.manifest");
    let dev = DevTpm::open_default().expect("open /dev/tpm0");
    let mut client = TpmClient::new(dev);
    let sel = pcr_selection(true).expect("pcr_selection");
    let res = client.pcr_read(&sel).expect("TPM2_PCR_Read");
    assert_eq!(res.digests.len(), 3);
    let exp_pcr9 = manifest.expected_pcr9();
    let matched = ct_eq(&res.digests[2], &exp_pcr9);
    println!("PCR4={}", hex_encode(&res.digests[0]));
    println!("PCR7={}", hex_encode(&res.digests[1]));
    println!("LIVE_PCR9={}", hex_encode(&res.digests[2]));
    println!("EXPECTED_PCR9={}", hex_encode(&exp_pcr9));
    println!("PCR9_MATCH={}", if matched { 1 } else { 0 });
    if matched { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
""")
run_host(["cargo", "build", "--offline", "--release", "--target", "x86_64-unknown-freebsd"], cwd=pcr_tool_dir)
pcr_tool_bin = pcr_tool_dir / "target/x86_64-unknown-freebsd/release/inst-pcr-tool"

stripped_dir = WORK / "stripped"
stripped_dir.mkdir(parents=True)
def stage_stripped(src_path, name):
    dst = stripped_dir / name
    shutil.copy2(src_path, dst)
    run_host([LLVM_STRIP, "--strip-debug", str(dst)])
    return dst

s_conditord = stage_stripped(CONDITORD_BIN, "conditord")
s_tui = stage_stripped(TUI_BIN, "atrium-install-tui")
s_oobe = stage_stripped(OOBE_BIN, "atrium-oobe")
s_tpm = stage_stripped(ATRIUM_TPM_BIN, "atrium-tpm")
s_arcad = stage_stripped(ARCAD_BIN, "arcad")
s_aprobe = stage_stripped(ARCA_PROBE_BIN, "arca-probe")
s_mkfs = stage_stripped(MKFS_TESSERA, "mkfs-tessera")
s_fsck = stage_stripped(TESSERA_FSCK, "tessera-fsck")
s_pcr = stage_stripped(pcr_tool_bin, "inst-pcr-tool")

# Run build-live-installer.sh --stage-only with our signed loader_lua.efi!
shutil.rmtree(LIVE_STAGE_DIR, ignore_errors=True)
run_host([
    "sh", BUILD_LIVE_SH,
    "--arch", "amd64",
    "--stage-dir", str(LIVE_STAGE_DIR),
    "--stage-only",
    "--esp-mib", "512",
    "--root-mib", "1600",
    "--loader", str(loader_signed_efi),
])
assert (LIVE_STAGE_DIR / "root/usr/local/bin/atrium-tpm").exists(), "live-stage missing atrium-tpm"
assert (LIVE_STAGE_DIR / "root/usr/local/bin/conditord").exists(), "live-stage missing conditord"
assert (LIVE_STAGE_DIR / "esp/EFI/BOOT/BOOTX64.EFI").exists(), "live-stage missing signed BOOTX64.EFI"

add_row(
    "host_fixtures_and_live_stage",
    0,
    f"signed loader sha={signed_loader_sha[:12]}.. live-stage built cleanly",
)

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
            try:
                if not self.logf.closed:
                    self.logf.write(chunk)
                    self.logf.flush()
            except ValueError:
                pass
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
    cmd_clean = cmd.rstrip()
    full = f"{cmd_clean}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i + 16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

def poweroff_vm(proc, pre_cmd=None, timeout_s=180):
    cmd = f"{pre_cmd}; sync; shutdown -p now\r" if pre_cmd else "sync; shutdown -p now\r"
    proc.stdin.write(cmd.encode())
    proc.stdin.flush()
    return proc.wait(timeout=timeout_s)

@contextlib.contextmanager
def vm_session(cmd, log_path):
    logf = open(log_path, "wb")
    p = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    reader = SerialReader(p, logf)
    try:
        yield p, reader
    finally:
        if p.poll() is None:
            p.kill()
            p.wait()
        logf.close()

# Pack everything needed to assemble the real standalone live installer GPT image
with tarfile.open(STAGE_TAR, "w") as tf:
    tf.add(LIVE_STAGE_DIR, arcname="live-stage")
    tf.add(BUILD_LIVE_SH, arcname="build-live-installer.sh")
    tf.add(DEVFS_RULES, arcname="atrium.devfs.rules")
    tf.add(KERNEL_BIN, arcname="kernel")
    tf.add(TESSERA_KO, arcname="tessera_fs.ko")
    tf.add(ATRIUM_KSIG_KO, arcname="atrium_ksig.ko")
    tf.add(loader_signed_efi, arcname="loader_lua.signed.efi")
    tf.add(s_conditord, arcname="bin/conditord")
    tf.add(s_tui, arcname="bin/atrium-install-tui")
    tf.add(s_oobe, arcname="bin/atrium-oobe")
    tf.add(s_tpm, arcname="bin/atrium-tpm")
    tf.add(s_arcad, arcname="bin/arcad")
    tf.add(s_aprobe, arcname="bin/arca-probe")
    tf.add(s_mkfs, arcname="bin/mkfs-tessera")
    tf.add(s_fsck, arcname="bin/tessera-fsck")
    tf.add(s_pcr, arcname="bin/inst-pcr-tool")
    tf.add(manifest_path, arcname="boot.manifest")
    tf.add(sig_path, arcname="boot.manifest.sig")
    tf.add(WORK / "root.toml", arcname="root.toml")
    tf.add(WORK / "boot_keys_tunable.txt", arcname="boot_keys_tunable.txt")
    tf.add(WORK / "expected_pcr9.txt", arcname="expected_pcr9.txt")
    tf.add(rogue_ko, arcname="rogue_unsigned.ko")
    tf.add(bundles_dir / "db.auth", arcname="bundles/db.auth")
    tf.add(bundles_dir / "KEK.auth", arcname="bundles/KEK.auth")
    tf.add(bundles_dir / "PK.auth", arcname="bundles/PK.auth")

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
try:
    subprocess.run(["cp", "-c", str(BASE_RAW), str(PREP_RAW)], check=True)
    subprocess.run(["truncate", "-s", "8G", str(LIVE_WORK_RAW)], check=True)
    subprocess.run(["truncate", "-s", "2304M", str(LIVE_MEDIA_RAW)], check=True)
    subprocess.run(["truncate", "-s", "8G", str(TARGET_NVME_RAW)], check=True)
    TPM_STATE_DIR.mkdir(parents=True, exist_ok=True)
    os.chmod(TPM_STATE_DIR, 0o700)

    x86_base = [VAAHANA, "x86-sys"]
    if platform.system() == "Linux" and platform.machine() == "x86_64":
        x86_base += ["--accel", os.environ.get("VAAHANA_ACCEL", "auto")]
    x86_common = x86_base + [
        "--firmware", UEFI_SB,
        "--pci",
        "--smp", "2",
        "--mem", "2G",
        "--serial", "stdio",
        "--net", "--net-restrict",
    ]

    # ── Phase 1: Assemble the standalone bootable GPT live installer disk ───
    vmm_prep = x86_common + [
        "--disk", str(PREP_RAW),
        "--disk", str(LIVE_WORK_RAW),
        "--disk", str(LIVE_MEDIA_RAW),
        "--disk", f"{STAGE_TAR},ro",
    ]
    with vm_session(vmm_prep, EVIDENCE_DIR / "phase1-build-live.log") as (proc, reader1):
        _, p0 = reader1.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader1.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p0)

        build_live_guest_sh = r"""set -eu
mkdir -p /mnt/livework /mnt/stgtar
gpart destroy -F vtbd1 >/dev/null 2>&1 || true
gpart create -s gpt vtbd1 >/dev/null
gpart add -t freebsd-ufs -l livework -a 1m vtbd1 >/dev/null
newfs -U /dev/vtbd1p1 >/dev/null 2>&1
mount /dev/vtbd1p1 /mnt/livework

tar xf /dev/vtbd3 -C /mnt/livework
STAGE=/mnt/livework/live-stage
RSTAGE="$STAGE/root"
PDIR="$RSTAGE/atrium/install-payload"
BASE_TREE=/mnt/livework/base-tree
rm -rf "$BASE_TREE"
mkdir -p "$BASE_TREE"

# 1. Copy FreeBSD base userland into BASE_TREE (excluding conditord & live-media markers)
for dir in bin sbin lib libexec rescue etc; do
    tar --no-fflags -C / -cpf - "$dir" | tar --no-fflags -xpf - -C "$BASE_TREE"
done
mkdir -p "$BASE_TREE/root" "$BASE_TREE/usr" "$BASE_TREE/dev" "$BASE_TREE/proc" "$BASE_TREE/tmp" \
         "$BASE_TREE/mnt" "$BASE_TREE/var" "$BASE_TREE/var/tmp" "$BASE_TREE/usr/local/bin" \
         "$BASE_TREE/usr/local/etc/atrium" "$BASE_TREE/boot/kernel" "$BASE_TREE/boot/modules" \
         "$BASE_TREE/etc/atrium/opifex" "$BASE_TREE/etc/rc.d" "$BASE_TREE/var/db/atrium" \
         "$BASE_TREE/var/tmp/sb-bundles"
chmod 700 "$BASE_TREE/root"
chmod 1777 "$BASE_TREE/tmp" "$BASE_TREE/var/tmp"
tar --no-fflags -C /usr -cpf - --exclude 'obj' --exclude 'src' --exclude 'tests' --exclude 'lib/debug' --exclude 'local/lib/debug' bin sbin lib libexec libdata share/misc | tar --no-fflags -xpf - -C "$BASE_TREE/usr"
mtree -deU -f /etc/mtree/BSD.var.dist -p "$BASE_TREE/var" >/dev/null 2>&1 || true

# Merge stripped payload binaries from live-stage + installer tools
cp /mnt/livework/kernel "$BASE_TREE/boot/kernel/kernel"
cp /mnt/livework/tessera_fs.ko "$BASE_TREE/boot/kernel/tessera_fs.ko"
cp /mnt/livework/atrium_ksig.ko "$BASE_TREE/boot/kernel/atrium_ksig.ko"
chmod 555 "$BASE_TREE/boot/kernel/kernel" "$BASE_TREE/boot/kernel/tessera_fs.ko" "$BASE_TREE/boot/kernel/atrium_ksig.ko"
cp /mnt/livework/boot.manifest "$BASE_TREE/boot/kernel/boot.manifest"
cp /mnt/livework/boot.manifest.sig "$BASE_TREE/boot/kernel/boot.manifest.sig"
cp /mnt/livework/root.toml "$BASE_TREE/etc/atrium/opifex/root.toml"
cp /mnt/livework/expected_pcr9.txt "$BASE_TREE/var/tmp/expected_pcr9.txt"
cp /mnt/livework/rogue_unsigned.ko "$BASE_TREE/var/tmp/rogue_unsigned.ko"
cp /mnt/livework/bundles/db.auth "$BASE_TREE/var/tmp/sb-bundles/db.auth"
cp /mnt/livework/bundles/KEK.auth "$BASE_TREE/var/tmp/sb-bundles/KEK.auth"
cp /mnt/livework/bundles/PK.auth "$BASE_TREE/var/tmp/sb-bundles/PK.auth"
cp /mnt/livework/atrium.devfs.rules "$BASE_TREE/usr/local/etc/atrium/devfs.rules"
chmod 644 "$BASE_TREE/usr/local/etc/atrium/devfs.rules" "$BASE_TREE/etc/atrium/opifex/root.toml" \
          "$BASE_TREE/boot/kernel/boot.manifest" "$BASE_TREE/boot/kernel/boot.manifest.sig"
chmod 555 "$BASE_TREE/var/tmp/rogue_unsigned.ko"

for b in atrium-oobe atrium-tpm arcad arca-probe tessera-fsck inst-pcr-tool; do
    install -m 0755 "/mnt/livework/bin/$b" "$BASE_TREE/usr/local/bin/$b"
done
# Preserve payload binaries/rc.d scripts staged by build-live-installer.sh
if [ -f "$PDIR/base-os.tar" ]; then
    mkdir -p /mnt/livework/orig-payload
    tar -xf "$PDIR/base-os.tar" -C /mnt/livework/orig-payload
    for d in etc/rc.d usr/share/fonts usr/local/share/atrium etc/atrium; do
        if [ -e "/mnt/livework/orig-payload/$d" ]; then
            tar -C /mnt/livework/orig-payload -cpf - "$d" | tar -xpf - -C "$BASE_TREE"
        fi
    done
    rm -rf /mnt/livework/orig-payload
fi
rm -f "$BASE_TREE/etc/atrium/live-media" "$BASE_TREE/etc/atrium/live-media.marker" \
      "$BASE_TREE/etc/atrium/live-session.env" "$BASE_TREE/usr/local/bin/conditord" \
      "$BASE_TREE/etc/rc.d/conditord-live"

mkdir -p "$BASE_TREE/boot/lua" "$BASE_TREE/boot/defaults"
cp -a /boot/lua/. "$BASE_TREE/boot/lua/"
cp -a /boot/defaults/. "$BASE_TREE/boot/defaults/"
[ -f /boot/device.hints ] && cp -a /boot/device.hints "$BASE_TREE/boot/device.hints" || true
/usr/sbin/kldxref "$BASE_TREE/boot/kernel"

KVAL=$(tr -d '\r\n' < /mnt/livework/boot_keys_tunable.txt)
cat > "$BASE_TREE/boot/loader.conf" <<EOF
kernel="kernel"
module_path="/boot/kernel;/boot/modules"
console="comconsole,efi"
kern.klp.boot_keys="${KVAL}"
kern.kld.require_sig="1"
kern.sched.name="Laminar"
autoboot_delay="1"
EOF
chmod 644 "$BASE_TREE/boot/loader.conf"

# Create _arca (65020) and _ostiarius (50093) + passwordless root inside installed payload
pw -V "$BASE_TREE/etc" groupshow _arca >/dev/null 2>&1 || pw -V "$BASE_TREE/etc" groupadd _arca -g 65020
pw -V "$BASE_TREE/etc" usershow _arca >/dev/null 2>&1 || pw -V "$BASE_TREE/etc" useradd _arca -u 65020 -g _arca -d /nonexistent -s /usr/sbin/nologin
pw -V "$BASE_TREE/etc" groupshow _ostiarius >/dev/null 2>&1 || pw -V "$BASE_TREE/etc" groupadd _ostiarius -g 50093
pw -V "$BASE_TREE/etc" usershow _ostiarius >/dev/null 2>&1 || pw -V "$BASE_TREE/etc" useradd _ostiarius -u 50093 -g _ostiarius -d /nonexistent -s /usr/sbin/nologin
sed -i.bak -e 's#^root:[^:]*:#root::#' "$BASE_TREE/etc/master.passwd" && rm -f "$BASE_TREE/etc/master.passwd.bak"
pwd_mkdb -d "$BASE_TREE/etc" -p "$BASE_TREE/etc/master.passwd"

rm -f "$PDIR/base-os.tar"
tar --no-fflags -cf "$PDIR/base-os.tar" -C "$BASE_TREE" .
chmod 644 "$PDIR/base-os.tar"
PSHA=$(sha256 -q "$PDIR/base-os.tar")
printf '%s  base-os.tar\n' "$PSHA" > "$PDIR/MANIFEST.sha256"
chmod 644 "$PDIR/MANIFEST.sha256"
sed -i.bak -e "s/^payload_sha256=.*/payload_sha256=$PSHA/" "$STAGE/STAGING_SUMMARY.txt" && rm -f "$STAGE/STAGING_SUMMARY.txt.bak"
chflags -R noschg "$BASE_TREE" 2>/dev/null || true
rm -rf "$BASE_TREE"

# 2. Populate LIVE_STAGE root with FreeBSD base userland while keeping live-stage's
#    own etc/fstab, etc/rc.conf, etc/rc.d/conditord-live, etc/atrium/*, boot/loader.conf, boot/lua/conditor-menu.lua
cp "$RSTAGE/etc/fstab" /mnt/livework/live-fstab.keep
cp "$RSTAGE/etc/rc.conf" /mnt/livework/live-rc.conf.keep
cp "$RSTAGE/boot/loader.conf" /mnt/livework/live-loader.conf.keep
cp "$RSTAGE/boot/lua/conditor-menu.lua" /mnt/livework/live-menu.lua.keep
cp -R "$RSTAGE/etc/atrium" /mnt/livework/live-etc-atrium.keep
cp "$RSTAGE/etc/rc.d/conditord-live" /mnt/livework/live-conditord-rc.keep

for dir in bin sbin lib libexec rescue etc; do
    tar --no-fflags -C / -cpf - "$dir" | tar --no-fflags -xpf - -C "$RSTAGE"
done
mkdir -p "$RSTAGE/usr" "$RSTAGE/boot/kernel" "$RSTAGE/boot/modules" "$RSTAGE/dev" "$RSTAGE/proc" "$RSTAGE/root" "$RSTAGE/mnt" \
         "$RSTAGE/tmp" "$RSTAGE/var/tmp" "$RSTAGE/var/run" "$RSTAGE/var/log" "$RSTAGE/atrium/sockets/installer"
chmod 700 "$RSTAGE/root"
chmod 1777 "$RSTAGE/tmp" "$RSTAGE/var/tmp"
tar --no-fflags -C /usr -cpf - --exclude 'obj' --exclude 'src' --exclude 'tests' --exclude 'lib/debug' --exclude 'local/lib/debug' bin sbin lib libexec libdata share/misc | tar --no-fflags -xpf - -C "$RSTAGE/usr"
mtree -deU -f /etc/mtree/BSD.var.dist -p "$RSTAGE/var" >/dev/null 2>&1 || true

mkdir -p "$RSTAGE/boot/lua" "$RSTAGE/boot/defaults"
cp -a /boot/lua/. "$RSTAGE/boot/lua/"
cp -a /boot/defaults/. "$RSTAGE/boot/defaults/"
[ -f /boot/device.hints ] && cp -a /boot/device.hints "$RSTAGE/boot/device.hints" || true
cp /mnt/livework/kernel "$RSTAGE/boot/kernel/kernel"
cp /mnt/livework/tessera_fs.ko "$RSTAGE/boot/kernel/tessera_fs.ko"
cp /mnt/livework/atrium_ksig.ko "$RSTAGE/boot/kernel/atrium_ksig.ko"
chmod 555 "$RSTAGE/boot/kernel/kernel" "$RSTAGE/boot/kernel/tessera_fs.ko" "$RSTAGE/boot/kernel/atrium_ksig.ko"
/usr/sbin/kldxref "$RSTAGE/boot/kernel"

for b in conditord atrium-install-tui atrium-oobe atrium-tpm arcad arca-probe mkfs-tessera tessera-fsck; do
    install -m 0755 "/mnt/livework/bin/$b" "$RSTAGE/usr/local/bin/$b"
done

cp /mnt/livework/live-fstab.keep "$RSTAGE/etc/fstab"
cp /mnt/livework/live-rc.conf.keep "$RSTAGE/etc/rc.conf"
cat >> "$RSTAGE/etc/rc.conf" <<'EOF'
sendmail_submit_enable="NO"
sendmail_outbound_enable="NO"
sendmail_msp_queue_enable="NO"
cron_enable="NO"
EOF
cp /mnt/livework/live-loader.conf.keep "$RSTAGE/boot/loader.conf"
cp /mnt/livework/live-menu.lua.keep "$RSTAGE/boot/lua/conditor-menu.lua"
mkdir -p "$RSTAGE/etc/atrium"
cp -R /mnt/livework/live-etc-atrium.keep/. "$RSTAGE/etc/atrium/"
cp /mnt/livework/live-conditord-rc.keep "$RSTAGE/etc/rc.d/conditord-live"
chmod 755 "$RSTAGE/etc/rc.d/conditord-live"

# Pre-create _installer user/group inside live image (since etc is ro!)
pw -V "$RSTAGE/etc" groupshow _installer >/dev/null 2>&1 || pw -V "$RSTAGE/etc" groupadd _installer
pw -V "$RSTAGE/etc" usershow _installer >/dev/null 2>&1 || pw -V "$RSTAGE/etc" useradd _installer -g _installer -d /nonexistent -s /usr/sbin/nologin
sed -i.bak -e 's#^root:[^:]*:#root::#' "$RSTAGE/etc/master.passwd" && rm -f "$RSTAGE/etc/master.passwd.bak"
pwd_mkdb -d "$RSTAGE/etc" -p "$RSTAGE/etc/master.passwd"

# Assemble real bootable GPT disk image using FreeBSD makefs + mkimg via build-live-installer.sh --from-stage
OUT_IMG=/mnt/livework/atrium-live-amd64.raw
mkdir -p /mnt/livework/tmp
TMPDIR=/mnt/livework/tmp sh /mnt/livework/build-live-installer.sh \
    --arch amd64 \
    --from-stage "$STAGE" \
    --esp-mib 512 \
    --root-mib 1600 \
    -o "$OUT_IMG"

dd if="$OUT_IMG" of=/dev/vtbd2 bs=1m conv=sync status=none
sync
IMG_SZ=$(stat -f '%z' "$OUT_IMG")
echo "LIVE_IMG_BUILT bytes=$IMG_SZ sha=$(sha256 -q "$OUT_IMG")"
umount /mnt/livework
"""
        b64_build = base64.b64encode(build_live_guest_sh.encode()).decode()
        send_cmd(proc, reader1, f"printf '%s' '{b64_build}' | b64decode -r > /var/tmp/build_live.sh && sh /var/tmp/build_live.sh", "BLDLIVE", 480)
        p1_rc = poweroff_vm(proc)

    if PREP_RAW.exists():
        PREP_RAW.unlink()
    if LIVE_WORK_RAW.exists():
        LIVE_WORK_RAW.unlink()

    build_log = (EVIDENCE_DIR / "phase1-build-live.log").read_text(errors="replace")
    m_bld = re.search(r"^LIVE_IMG_BUILT bytes=(\d+) sha=([0-9a-fA-F]+)\r?$", build_log, re.M)
    if p1_rc == 0 and m_bld and int(m_bld.group(1)) >= 1024 * MIB:
        add_row("phase1_build_live_installer_media", 0, f"built bootable atrium-live-amd64.raw via makefs+mkimg ({int(m_bld.group(1)) // MIB} MiB)")
    else:
        add_row("phase1_build_live_installer_media", 1, f"live media assembly failed rc={p1_rc}")
        raise RuntimeError("Phase 1 live image build failed")

    # ── Phase 2: Boot standalone LIVE_MEDIA_RAW,ro + blank --nvme TARGET_NVME_RAW ──
    vmm_live = x86_common + [
        "--tpm-state", str(TPM_STATE_DIR),
        "--efivars", str(EFIVARS_FD),
        "--disk", f"{LIVE_MEDIA_RAW},ro",
        "--nvme", str(TARGET_NVME_RAW),
    ]
    with vm_session(vmm_live, EVIDENCE_DIR / "phase2-live-installer.log") as (proc, reader2):
        _, p0 = reader2.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader2.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p0)

        live_chk_out = send_cmd(
            proc,
            reader2,
            "mount -p | awk '$2==\"/\"'; test -f /etc/atrium/live-media.marker && echo MARKER=1; i=0; while [ $i -lt 40 ] && [ ! -S /atrium/sockets/installer/conditord.sock ]; do sleep 0.25; i=$((i+1)); done; stat -f '%Lp %Su:%Sg' /atrium/sockets/installer/conditord.sock 2>/dev/null || echo SOCK_MISSING",
            "LIVECHK",
            60,
        )
        if "atrium-live" in live_chk_out and "ufs" in live_chk_out and "ro" in live_chk_out and "MARKER=1" in live_chk_out and "660 root:_installer" in live_chk_out:
            add_row("phase2_boot_standalone_live_media", 0, "booted standalone ro atrium-live UFS2 with live conditord socket 0660")
        else:
            add_row("phase2_boot_standalone_live_media", 1, f"live boot invariant failed: {live_chk_out[-300:]}")

        probe_out = send_cmd(
            proc,
            reader2,
            "/usr/local/bin/atrium-install-tui --socket /atrium/sockets/installer/conditord.sock --probe --json; echo PROBE_RC=$?; /usr/local/bin/atrium-install-tui --socket /atrium/sockets/installer/conditord.sock --list-disks --json; echo DISKS_RC=$?",
            "PROBEJSON",
            60,
        )
        (EVIDENCE_DIR / "phase2-probe-disks.log").write_text(probe_out)
        if (
            "PROBE_RC=0" in probe_out
            and "DISKS_RC=0" in probe_out
            and '"setup_mode": true' in probe_out
            and '"secure_boot": false' in probe_out
            and '"present": true' in probe_out
            and '"tier": "M"' in probe_out
            and '"dev_node": "nda0"' in probe_out
            and '"LiveMedia"' in probe_out
        ):
            add_row("phase2_conditord_probe_setup_mode_and_nvme", 0, "conditord reported uefi, setup_mode=true, secure_boot=false, tpm tier=M, vtbd0 LiveMedia, nda0 available")
        else:
            add_row("phase2_conditord_probe_setup_mode_and_nvme", 1, f"conditord probe/disks mismatch: {probe_out[-400:]}")

        plan = {
            "target_disk": "nda0",
            "strategy": {"mode": "guided-uefi"},
            "username": "alice",
            "full_name": "Alice Atrium",
            "hostname": "atrium-tiert-nvme",
            "timezone": "UTC",
            "keymap": "us",
            "work_persona": {"name": "work", "color_token": "teal"},
            "enable_gpu_trial": False,
            "payload_source": "/atrium/install-payload",
            "confirmation_phrase": "ERASE nda0",
        }
        plan_b64 = base64.b64encode(json.dumps(plan).encode()).decode()
        inst_cmd = (
            f"printf '%s' '{plan_b64}' | b64decode -r > /tmp/plan.json && "
            f"/usr/local/bin/atrium-install-tui --socket /atrium/sockets/installer/conditord.sock --unattended /tmp/plan.json "
            f"> /tmp/install.log 2>&1; echo INST_RC=$?; cat /tmp/install.log"
        )
        inst_out = send_cmd(proc, reader2, inst_cmd, "NVMEINST", 420)
        (EVIDENCE_DIR / "phase2-install.log").write_text(inst_out)
        if "INST_RC=0" in inst_out and "100%" in inst_out:
            add_row("phase2_conditor_offline_guided_nvme_install", 0, "offline Conditor guided UEFI install onto NVMe nda0 completed (100%)")
        else:
            add_row("phase2_conditor_offline_guided_nvme_install", 1, f"NVMe install failed: {inst_out[-400:]}")

        poweroff_vm(proc, pre_cmd="service conditord-live stop >/dev/null 2>&1 || true")

    # Detach and delete live media so Phase 3 proves autonomous cold-boot off NVMe alone
    if LIVE_MEDIA_RAW.exists():
        LIVE_MEDIA_RAW.unlink()

    # ── Phase 3: Autonomous cold boot off --nvme TARGET_NVME_RAW ONLY ─────────
    vmm_nvme = x86_common + [
        "--tpm-state", str(TPM_STATE_DIR),
        "--efivars", str(EFIVARS_FD),
        "--nvme", str(TARGET_NVME_RAW),
    ]
    with vm_session(vmm_nvme, EVIDENCE_DIR / "phase3-oobe-coldboot.log") as (proc, reader3):
        _, p0 = reader3.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader3.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p0)

        p3_chk = r"""set -u
ROOT_MNT=$(mount -p | awk '$2 == "/" {print $1 ":" $3 ":" $4; exit}')
DF_FS=$(df -T / | awk 'NR==2 {print $2}')
ROOT_MODE=$(stat -f '%Lp' /)
LIVE_MARK=0; test -e /etc/atrium/live-media.marker && LIVE_MARK=1
COND_BIN=0; test -e /usr/local/bin/conditord && COND_BIN=1
ESP_KERN=0
mkdir -p /tmp/esp_chk
if mount -t msdosfs -o ro /dev/nda0p1 /tmp/esp_chk; then
    ESP_KERN=$(find /tmp/esp_chk -name 'kernel' -o -name '*.ko' -o -name 'boot.manifest*' | wc -l | tr -d ' ')
    umount /tmp/esp_chk || true
fi
rmdir /tmp/esp_chk 2>/dev/null || true
echo "P3_ROOT fs=$DF_FS mnt=$ROOT_MNT mode=$ROOT_MODE livemark=$LIVE_MARK cond=$COND_BIN esp_kern=$ESP_KERN"

ID_OUT=$(id alice 2>/dev/null || echo NOUSER)
FGRP=0; pw groupshow files-alice >/dev/null 2>&1 && FGRP=1
POL=0; test -f /var/db/atrium/alice/policy.toml && POL=1
WPERS=0; test -d /home/alice/.atrium/personas/work && WPERS=1
HHOME=0; test -d /home/alice/Documents && HHOME=1
HWTOML=0; test -f /etc/atrium/hardware.toml && HWTOML=1
OOBE_HANDOFF=0; test -f /var/db/atrium/oobe/oobe-pending.toml && OOBE_HANDOFF=1
echo "P3_OOBE id=[$ID_OUT] fgrp=$FGRP pol=$POL wpers=$WPERS home=$HHOME hw=$HWTOML handoff=$OOBE_HANDOFF kman=$(kenv -q atrium.boot.manifest_verified) kpcr9=$(kenv -q atrium.tpm.pcr9_measured)"
"""
        b64_p3 = base64.b64encode(p3_chk.encode()).decode()
        p3_out = send_cmd(proc, reader3, f"printf '%s' '{b64_p3}' | b64decode -r > /tmp/p3.sh && sh /tmp/p3.sh", "P3CHK", 90)
        (EVIDENCE_DIR / "phase3-verify.log").write_text(p3_out)

        m_p3r = re.search(r"P3_ROOT fs=(\S+) mnt=(\S+) mode=(\S+) livemark=(\d+) cond=(\d+) esp_kern=(\d+)", p3_out)
        if (
            m_p3r
            and m_p3r.group(1) == "tessera"
            and re.match(r"^/dev/gpt/atrium-[0-9a-f]{8}:tessera:rw$", m_p3r.group(2))
            and m_p3r.group(3) == "755"
            and m_p3r.group(4) == "0"
            and m_p3r.group(5) == "0"
            and m_p3r.group(6) == "0"
        ):
            add_row("phase3_autonomous_coldboot_nvme", 0, f"NVMe nda0 Tessera / ({m_p3r.group(2)}) mode=755 no live artifacts")
        else:
            add_row("phase3_autonomous_coldboot_nvme", 1, f"Phase 3 NVMe root mismatch: {p3_out[-350:]}")

        m_p3o = re.search(r"P3_OOBE id=\[([^\]]+)\] fgrp=(\d+) pol=(\d+) wpers=(\d+) home=(\d+) hw=(\d+) handoff=(\d+) kman=(\S+) kpcr9=(\S+)", p3_out)
        if (
            m_p3o
            and "uid=" in m_p3o.group(1)
            and m_p3o.group(2) == "1"
            and m_p3o.group(3) == "1"
            and m_p3o.group(4) == "1"
            and m_p3o.group(5) == "1"
            and m_p3o.group(6) == "1"
            and m_p3o.group(7) == "1"
            and m_p3o.group(8) == "1"
            and m_p3o.group(9) == "1"
        ):
            add_row("phase3_oobe_account_provisioned_on_boot", 0, "atrium-oobe provisioned alice + home/personas + handoff + P5B manifest/PCR9=1")
        else:
            add_row("phase3_oobe_account_provisioned_on_boot", 1, f"OOBE provision check failed: {p3_out[-350:]}")

        # Check 9: Start arcad with TPM devfs rule 32 (loaded at boot via rc.conf devfs_rulesets),
        # run atrium-oobe --first-boot-cli + arca-probe.
        oobe_tpm_sh = r"""set -u
AT=/tmp/oobe-arca
AS=/var/db/arca-gate
AD="$AT/devfs"
AK="$AT/sock/arcad.sock"
APID="$AT/logs/arcad.pid"
umount "$AD" 2>/dev/null || true
rm -rf "$AT" "$AS"
mkdir -p "$AD" "$AT/sock" "$AT/logs" "$AT/oobe" "$AS"
chmod 0711 "$AT"
chmod 0755 "$AD" "$AT/sock"
chown _arca:_arca "$AS" "$AT/sock" "$AT/logs"
chmod 0700 "$AS" "$AT/logs"
chown _ostiarius:_ostiarius "$AT/oobe"
chmod 0700 "$AT/oobe"
: > "$AT/registry"; chmod 0644 "$AT/registry"
mount -t devfs devfs "$AD"
devfs -m "$AD" rule -s 32 applyset
SHELL=/bin/sh su -m _arca -c "ARCA_DIR='$AS' ARCA_SOCKET='$AK' ARCA_APP_REGISTRY='$AT/registry' ARCA_SIGILLUM_SOCKET=none ARCA_VESTIBULUM_UID=50093 ARCA_TPM_PATH='$AD/tpm0' /usr/local/bin/arcad >'$AT/logs/arcad.log' 2>&1 & echo \$! > '$APID'"
i=0; while [ $i -lt 40 ] && [ ! -S "$AK" ]; do sleep 0.25; i=$((i+1)); done
cp /var/db/atrium/oobe/oobe-pending.toml "$AT/oobe/oobe-pending.toml"
printf '%s\n' 'Atrium-OOBE-Pass-2026' > "$AT/oobe/pass1.txt"
chown _ostiarius:_ostiarius "$AT/oobe/oobe-pending.toml" "$AT/oobe/pass1.txt"
chmod 0600 "$AT/oobe/oobe-pending.toml" "$AT/oobe/pass1.txt"
rm -f "$AT/oobe/recovery.txt"
SHELL=/bin/sh su -m _ostiarius -c "ARCA_SOCKET='$AK' /usr/local/bin/atrium-oobe --first-boot-cli --oobe-file '$AT/oobe/oobe-pending.toml' --passcode-file '$AT/oobe/pass1.txt' --recovery-out '$AT/oobe/recovery.txt'" > "$AT/oobe.log" 2>&1
FB_RC=$?
if [ "$FB_RC" -ne 0 ]; then
    echo "=== ARCAD LOG ==="
    cat "$AT/logs/arcad.log" 2>/dev/null || true
    echo "=== OOBE LOG ==="
    cat "$AT/oobe.log" 2>/dev/null || true
fi
REC_VAL=$(tr -d '\r\n' < "$AT/oobe/recovery.txt" 2>/dev/null || echo MISSING)
UHDR=$(dd if="$AS/users/alice/header" bs=8 count=1 2>/dev/null | tr -cd 'A-Z0-9' || echo MISSING)
LCK=$(SHELL=/bin/sh su -m _ostiarius -c "/usr/local/bin/arca-probe '$AK' lock alice")
BAD=$(SHELL=/bin/sh su -m _ostiarius -c "/usr/local/bin/arca-probe '$AK' unlock alice Wrong-Pass-999")
OK1=$(SHELL=/bin/sh su -m _ostiarius -c "/usr/local/bin/arca-probe '$AK' unlock alice 'Atrium-OOBE-Pass-2026'")
kill "$(cat "$APID" 2>/dev/null)" 2>/dev/null || true
umount "$AD" 2>/dev/null || true
printf 'P3_TPM_SEAL fb_rc=%s rec=%s hdr=%s lck=[%s] bad=[%s] ok=[%s]\n' "$FB_RC" "$REC_VAL" "$UHDR" "$LCK" "$BAD" "$OK1"
"""
        b64_tpm = base64.b64encode(oobe_tpm_sh.encode()).decode()
        tpm_out = send_cmd(proc, reader3, f"printf '%s' '{b64_tpm}' | b64decode -r > /tmp/oobe_tpm.sh && sh /tmp/oobe_tpm.sh", "OOBETPM", 120)
        m_seal = re.search(
            r"P3_TPM_SEAL fb_rc=(\d+) rec=(\S+) hdr=(\S+) lck=\[([^\]]*)\] bad=\[([^\]]*)\] ok=\[([^\]]*)\]",
            tpm_out,
        )
        if (
            m_seal
            and m_seal.group(1) == "0"
            and CROCKFORD_6X5_RE.match(m_seal.group(2))
            and m_seal.group(3) == "ARCAHDR3"
            and "Refused" in m_seal.group(5)
            and "unlocked Existing" in m_seal.group(6)
        ):
            add_row("phase3_oobe_arcad_tpm_vault_seal", 0, "arcad + OOBE first-boot-cli sealed ARCAHDR3 TPM vault; wrong pass refused, pass1 unlocked")
        else:
            add_row("phase3_oobe_arcad_tpm_vault_seal", 1, f"OOBE TPM seal failed: {tpm_out[-350:]}")

        # Check 10: Live /dev/efi Secure Boot enrolment + clean poweroff persisting --efivars
        sb_pre = send_cmd(proc, reader3, "/usr/local/bin/atrium-tpm sb-status", "SBS3A", 60)
        sb_enr = send_cmd(proc, reader3, "/usr/local/bin/atrium-tpm sb-enroll --from-bundle-dir /var/tmp/sb-bundles; rc=$?; echo ENROLL_RC=$rc; /usr/local/bin/atrium-tpm sb-status", "SBEN3", 60)
        p3_rc = poweroff_vm(proc)

        ev_bytes = EFIVARS_FD.read_bytes() if EFIVARS_FD.exists() else b""
        if (
            "secure_boot: off" in sb_pre
            and "setup_mode: true" in sb_pre
            and "ENROLL_RC=0" in sb_enr
            and "setup_mode: false" in sb_enr
            and "pk_present: true" in sb_enr
            and "kek_present: true" in sb_enr
            and "db_present: true" in sb_enr
            and p3_rc == 0
            and len(ev_bytes) == 1048576
            and ev_bytes[0x28:0x2c] == b"_FVH"
        ):
            add_row("phase3_live_efi_sb_enroll_and_persist", 0, "live /dev/efi sb-enroll db->KEK->PK transitioned SetupMode to false and persisted 1 MiB _FVH")
        else:
            add_row("phase3_live_efi_sb_enroll_and_persist", 1, f"live enroll/persist failed rc={p3_rc} hdr={ev_bytes[0x28:0x2c]!r}")

    # ── Phase 4: Tier T cold boot off --nvme TARGET_NVME_RAW + persisted --efivars + swtpm ──
    with vm_session(vmm_nvme, EVIDENCE_DIR / "phase4-tiert-coldboot.log") as (proc, reader4):
        _, p0 = reader4.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader4.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p0)

        p4_sh = r"""set -u
ROOT_MNT=$(mount -p | awk '$2 == "/" {print $1 ":" $3 ":" $4; exit}')
DF_FS=$(df -T / | awk 'NR==2 {print $2}')
echo "P4_ROOT fs=$DF_FS mnt=$ROOT_MNT"
echo "P4_KENV sb=$(kenv -q atrium.efi.secure_boot) sm=$(kenv -q atrium.efi.setup_mode) man=$(kenv -q atrium.boot.manifest_verified) pcr9=$(kenv -q atrium.tpm.pcr9_measured)"
echo "=== SBSTAT ==="
/usr/local/bin/atrium-tpm sb-status
echo "=== PROBE ==="
/usr/local/bin/atrium-tpm probe
echo "=== PCRS ==="
/usr/local/bin/inst-pcr-tool
REQ_SIG=$(sysctl -n kern.kld.require_sig 2>/dev/null || echo "")
KLD_FAIL=0
if ! kldload /var/tmp/rogue_unsigned.ko >/tmp/rogue.err 2>&1; then
    KLD_FAIL=1
fi
ID_ALICE=$(id alice 2>/dev/null || echo NOUSER)
HWTOML=0; test -f /etc/atrium/hardware.toml && HWTOML=1
DMESG_ERR=$(dmesg | grep -E 'panic:|fatal trap|instruction pointer|witness_' | wc -l | tr -d ' ')
echo "P4_SYS req_sig=$REQ_SIG rogue_refused=$KLD_FAIL alice=[$ID_ALICE] hw=$HWTOML dmesg_err=$DMESG_ERR"
"""
        b64_p4 = base64.b64encode(p4_sh.encode()).decode()
        p4_out = send_cmd(proc, reader4, f"printf '%s' '{b64_p4}' | b64decode -r > /tmp/p4.sh && sh /tmp/p4.sh", "P4VER", 180)
        (EVIDENCE_DIR / "phase4-verify.log").write_text(p4_out)

        m_p4r = re.search(r"P4_ROOT fs=(\S+) mnt=(\S+)", p4_out)
        if m_p4r and m_p4r.group(1) == "tessera" and re.match(r"^/dev/gpt/atrium-[0-9a-f]{8}:tessera:rw$", m_p4r.group(2)):
            add_row("phase4_tiert_coldboot_nvme", 0, f"OVMF-SB cold-booted Conditor NVMe nda0 Tessera / ({m_p4r.group(2)})")
        else:
            add_row("phase4_tiert_coldboot_nvme", 1, f"Phase 4 cold boot mismatch: {p4_out[-300:]}")

        if (
            "P4_KENV sb=1 sm=0 man=1 pcr9=1" in p4_out
            and "secure_boot: on" in p4_out
            and "setup_mode: false" in p4_out
            and "pk_present: true" in p4_out
            and "kek_present: true" in p4_out
            and "db_present: true" in p4_out
        ):
            add_row("phase4_tiert_kenv_and_sb_status", 0, "kenv sb=1 sm=0 man=1 pcr9=1; atrium-tpm sb-status secure_boot=on setup_mode=false")
        else:
            add_row("phase4_tiert_kenv_and_sb_status", 1, f"Phase 4 kenv/sb-status failed: {p4_out[-400:]}")

        m_p4 = re.search(r"PCR4=([0-9a-f]+)", p4_out)
        m_p7 = re.search(r"PCR7=([0-9a-f]+)", p4_out)
        m_p9 = re.search(r"LIVE_PCR9=([0-9a-f]+)", p4_out)
        zero64 = "0" * 64
        ff64 = "f" * 64
        if (
            "tier: T" in p4_out
            and "loader_measured: true" in p4_out
            and "PCR9_MATCH=1" in p4_out
            and m_p4 and m_p4.group(1) not in (zero64, ff64)
            and m_p7 and m_p7.group(1) not in (zero64, ff64)
            and m_p9 and m_p9.group(1) not in (zero64, ff64)
        ):
            add_row(
                "phase4_tiert_probe_and_pcrs",
                0,
                f"tier=T pcr4={m_p4.group(1)[:12]}.. pcr7={m_p7.group(1)[:12]}.. pcr9={m_p9.group(1)[:12]}.. match=1",
            )
        else:
            add_row("phase4_tiert_probe_and_pcrs", 1, f"Phase 4 tier T / PCR verification failed: {p4_out[-400:]}")

        m_sys = re.search(r"P4_SYS req_sig=(\S+) rogue_refused=(\d+) alice=\[([^\]]+)\] hw=(\d+) dmesg_err=(\d+)", p4_out)
        if m_sys and m_sys.group(1) == "1" and m_sys.group(2) == "1" and "uid=" in m_sys.group(3) and m_sys.group(4) == "1":
            add_row("phase4_kld_require_sig_and_user_preserved", 0, "kern.kld.require_sig=1, rogue_unsigned.ko refused, alice + hardware.toml preserved")
        else:
            add_row("phase4_kld_require_sig_and_user_preserved", 1, f"Phase 4 kernel/user check failed: {p4_out[-300:]}")

        dmesg_errs = int(m_sys.group(5)) if m_sys else 999
        p4_rc = poweroff_vm(proc)
        if p4_rc == 0 and dmesg_errs == 0:
            add_row("phase4_clean_poweroff", 0, "clean ACPI shutdown rc=0, 0 dmesg panics/traps")
        else:
            add_row("phase4_clean_poweroff", 1, f"Phase 4 shutdown rc={p4_rc} dmesg_errs={dmesg_errs}")

finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    if STAGE_TAR.exists():
        STAGE_TAR.unlink()
    if TPM_STATE_DIR.exists():
        shutil.rmtree(TPM_STATE_DIR, ignore_errors=True)
    clean = subprocess.run(
        [
            "python3",
            str(ROOT / "scripts/disposable-vm-cleanup.py"),
            str(VM_DIR),
            PREP_RAW_NAME,
            LIVE_WORK_RAW_NAME,
            LIVE_MEDIA_RAW_NAME,
            TARGET_NVME_RAW_NAME,
        ],
        text=True,
        capture_output=True,
    )
    leftover_raws = [p.name for p in VM_DIR.glob("*.raw") if p.name != BASE_RAW.name]
    if (
        clean.returncode == 0
        and not PREP_RAW.exists()
        and not LIVE_WORK_RAW.exists()
        and not LIVE_MEDIA_RAW.exists()
        and not TARGET_NVME_RAW.exists()
        and not TPM_STATE_DIR.exists()
        and not STAGE_TAR.exists()
        and not leftover_raws
    ):
        add_row("disposable_vm_cleanup", 0, f"disposable-vm-cleanup.py removed all temp disks and swtpm state; leftovers={leftover_raws}")
    else:
        add_row("disposable_vm_cleanup", 1, f"cleanup failed rc={clean.returncode} leftovers={leftover_raws}: {clean.stdout} {clean.stderr}")
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

with open(RESULTS_FILE, "w") as rf:
    for name, rc, msg in rows:
        rf.write(f"{name}\t{rc}\t{msg}\n")
PY

if [ ! -f "$RESULTS_FILE" ]; then
    gate_abort "python runner failed before producing $RESULTS_FILE (rc=$py_rc)"
fi

while IFS='	' read -r cname crc cmsg; do
    if [ "$crc" = "0" ]; then
        ok "$cname ($cmsg)"
    else
        bad "$cname ($cmsg)"
    fi
done < "$RESULTS_FILE"

gate_end
