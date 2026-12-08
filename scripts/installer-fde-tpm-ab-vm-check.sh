#!/bin/sh
# installer-fde-tpm-ab-vm-check.sh: End-to-end live Conditor --fde tpm
# (OVMF Secure Boot Tier T PolicyAuthorize + NV HWM 0x01800041) A/B install
# -> unattended Slot A cold boot -> OOBE + arcad auto-discovery FDE_IMPORT
# -> live TKEY_FORMAT_FDE_SLOT Slot B clone + stage-ab --fde-slot-rootfs
# -> unattended Slot B cold boot WITHOUT TPM reseal -> privilege-separated
# commit-ab + TPM NV bump (1 -> 2) -> failed Slot A health-check trial
# -> unattended TPM2 fallback rollback to Slot B + arcad auto-discovery
# under Vaahana x86-sys.
#
# Usage:
#   sh scripts/installer-fde-tpm-ab-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,10p' "$0"
            exit 0
            ;;
        *)
            printf 'installer-fde-tpm-ab-vm-check: unknown argument: %s\n' "$1" >&2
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
ATRIUM_FDE_BIN="${ATRIUM_FDE_BIN:-$ROOT/atrium-fde/target/$RUST_TARGET/release/atrium-fde}"
ATRIUM_LIVEUPD_BIN="${ATRIUM_LIVEUPD_BIN:-$ROOT/atrium-liveupd/target/$RUST_TARGET/release/atrium-liveupd}"
MKFS_TESSERA="${MKFS_TESSERA:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera}"
TESSERA_FSCK="${TESSERA_FSCK:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck}"
DEVFS_RULES="${DEVFS_RULES:-$ROOT/etc/atrium.devfs.rules}"
BUILD_LIVE_SH="${BUILD_LIVE_SH:-$ROOT/scripts/build-live-installer.sh}"

LLVM_NM="${LLVM_NM:-/opt/homebrew/opt/llvm/bin/llvm-nm}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/installer-fde-tpm-ab-gate}"
FDE_SUITE="${FDE_SUITE:-xchacha}"

gate_begin installer-fde-tpm-ab-vm-check 14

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
[ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"
command -v cc >/dev/null 2>&1 || gate_abort "host cc missing"
command -v swtpm >/dev/null 2>&1 || gate_abort "swtpm missing"

file "$LOADER_LUA_EFI" | grep -q 'PE32+.*x86-64' \
    || gate_abort "LOADER_LUA_EFI is not PE32+ x86-64: $LOADER_LUA_EFI"
if [ -x "$LLVM_NM" ] && [ -f "${LOADER_LUA_EFI%.efi}.sym.full" ]; then
    "$LLVM_NM" "${LOADER_LUA_EFI%.efi}.sym.full" 2>/dev/null | grep -q 'atrium_fde_unlock' \
        || gate_abort "amd64 loader_lua is missing atrium_fde_unlock"
    "$LLVM_NM" "${LOADER_LUA_EFI%.efi}.sym.full" 2>/dev/null | grep -q 'atrium_fde_tpm_unseal_slot' \
        || gate_abort "amd64 loader_lua is missing atrium_fde_tpm_unseal_slot"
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
    (cd "$ROOT/atrium-fde" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-fde) \
        || gate_abort "cross-build atrium-fde ($RUST_TARGET) failed"
    (cd "$ROOT/atrium-liveupd" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-liveupd) \
        || gate_abort "cross-build atrium-liveupd ($RUST_TARGET) failed"
    if [ ! -x "$MKFS_TESSERA" ] || [ ! -x "$TESSERA_FSCK" ]; then
        TESSERA_CORE_LIB="${TESSERA_CORE_LIB:-$ROOT/atrium-tessera/core/build-cross-rs-amd64}"
        (cd "$ROOT/atrium-tessera/rs" && TESSERA_CORE_LIB="$TESSERA_CORE_LIB" cargo build --offline --release --target "$RUST_TARGET" -p tessera-tools --bin mkfs-tessera --bin tessera-fsck) \
            || gate_abort "cross-build tessera-tools ($RUST_TARGET) failed"
    fi
fi

for bin in "$CONDITORD_BIN" "$TUI_BIN" "$OOBE_BIN" "$ATRIUM_TPM_BIN" "$ARCAD_BIN" "$ARCA_PROBE_BIN" "$ATRIUM_FDE_BIN" "$ATRIUM_LIVEUPD_BIN" "$MKFS_TESSERA" "$TESSERA_FSCK"; do
    [ -x "$bin" ] || gate_abort "required amd64 binary missing: $bin"
done
ok "prerequisites (vaahana --efivars/--tpm-state/--nvme, OVMF-SB+TPM2, ATRIUM-NODEBUG, FDE loader_lua.efi)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR/work"
RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
PREP_RAW_NAME="inst-tpm-ab-prep-${RUN_ID}.raw"
LIVE_WORK_RAW_NAME="inst-tpm-ab-livework-${RUN_ID}.raw"
LIVE_MEDIA_RAW_NAME="inst-tpm-ab-livemedia-${RUN_ID}.raw"
TARGET_NVME_RAW_NAME="inst-tpm-ab-nvme-${RUN_ID}.raw"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" \
        "$VM_DIR" "$PREP_RAW_NAME" "$LIVE_WORK_RAW_NAME" "$LIVE_MEDIA_RAW_NAME" "$TARGET_NVME_RAW_NAME" >/dev/null 2>&1 || true
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$FBSD_SRC" "$VAAHANA_BIN" "$VAAHANA_UEFI_SB" "$BASE_RAW" \
    "$KERNEL_BIN" "$TESSERA_KO" "$ATRIUM_KSIG_KO" "$LOADER_LUA_EFI" \
    "$CONDITORD_BIN" "$TUI_BIN" "$OOBE_BIN" "$ATRIUM_TPM_BIN" "$ARCAD_BIN" \
    "$ARCA_PROBE_BIN" "$ATRIUM_FDE_BIN" "$ATRIUM_LIVEUPD_BIN" "$MKFS_TESSERA" \
    "$TESSERA_FSCK" "$DEVFS_RULES" "$BUILD_LIVE_SH" "$LLVM_STRIP" "$VAAHANA_LOCK" \
    "$EVIDENCE_DIR" "$RESULTS_FILE" "$FDE_SUITE" \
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
    KERNEL_BIN_S, TESSERA_KO_S, ATRIUM_KSIG_KO_S, LOADER_LUA_EFI_S,
    CONDITORD_BIN, TUI_BIN, OOBE_BIN, ATRIUM_TPM_BIN, ARCAD_BIN,
    ARCA_PROBE_BIN, ATRIUM_FDE_BIN, ATRIUM_LIVEUPD_BIN, MKFS_TESSERA,
    TESSERA_FSCK, DEVFS_RULES, BUILD_LIVE_SH, LLVM_STRIP, LOCK_PATH,
    EVIDENCE_DIR_S, RESULTS_FILE_S, FDE_SUITE,
    PREP_RAW_NAME, LIVE_WORK_RAW_NAME, LIVE_MEDIA_RAW_NAME, TARGET_NVME_RAW_NAME,
) = sys.argv[1:31]

ROOT = Path(ROOT_S)
SRC = Path(SRC_S)
BASE_RAW = Path(BASE_RAW_S)
VM_DIR = BASE_RAW.parent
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
STAGE_TAR = Path(tempfile.gettempdir()) / f"inst-tpm-ab-stage-{os.getpid()}.tar"
EFIVARS_FD = EVIDENCE_DIR / "efivars-tpm-ab.fd"
TPM_STATE_DIR = WORK / "swtpm-state"
LIVE_STAGE_DIR = WORK / "live-stage"

GIB = 1024 * 1024 * 1024
MIB = 1024 * 1024
CROCKFORD_6X5_RE = re.compile(r"^[0-9A-HJKMNP-TV-Z]{5}(?:-[0-9A-HJKMNP-TV-Z]{5}){5}$")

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

# ── Host fixtures: RSA-2048 PK/KEK/db + efisign loader_lua.efi + P-256 root.toml + Slot A/B manifests + fde-gate-helper ──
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
    now = datetime.datetime(2026, 12, 8, 9, 0, 0)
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

pk_key, pk_pem, pk_der = gen_rsa_cert("PK", "Atrium Inst TPM AB PK")
kek_key, kek_pem, kek_der = gen_rsa_cert("KEK", "Atrium Inst TPM AB KEK")
db_key, db_pem, db_der = gen_rsa_cert("db", "Atrium Inst TPM AB db")

bundles_dir = WORK / "bundles"
bundles_dir.mkdir(parents=True)
pk_esl = build_x509_esl(pk_der.read_bytes())
kek_esl = build_x509_esl(kek_der.read_bytes())
db_esl = build_x509_esl(db_der.read_bytes())
(bundles_dir / "db.auth").write_bytes(build_auth_var_v2("db", EFI_IMAGE_SECURITY_DATABASE_GUID, db_esl, kek_pem, kek_key))
(bundles_dir / "KEK.auth").write_bytes(build_auth_var_v2("KEK", EFI_GLOBAL_VARIABLE_GUID, kek_esl, pk_pem, pk_key))
(bundles_dir / "PK.auth").write_bytes(build_auth_var_v2("PK", EFI_GLOBAL_VARIABLE_GUID, pk_esl, pk_pem, pk_key))

if (SRC / "usr.sbin/efisign/efisign.c").exists():
    efisign_dir = SRC / "usr.sbin/efisign"
    efisign_main = "efisign.c"
else:
    efisign_dir = SRC / "usr.sbin/uefisign"
    efisign_main = "uefisign.c"
cflags, libs = find_libcrypto_flags()
efisign_bin = WORK / "efisign"
run_host([
    "cc", "-O2", "-Wall", f"-I{efisign_dir}", *cflags,
    "-o", str(efisign_bin),
    str(efisign_dir / efisign_main),
    str(efisign_dir / "child.c"),
    str(efisign_dir / "pe.c"),
    str(efisign_dir / "pkcs11.c"),
    *libs,
])
loader_signed_efi = WORK / "loader_lua.signed.efi"
loader_unsigned_efi = WORK / "loader_lua.unsigned.efi"
shutil.copy2(LOADER_LUA_EFI, loader_unsigned_efi)
run_host([
    str(efisign_bin),
    "-c", str(db_pem),
    "-k", str(db_key),
    "-o", str(loader_signed_efi),
    "-v", str(loader_unsigned_efi),
])
run_host([str(efisign_bin), "-V", str(loader_signed_efi)])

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
(WORK / "boot_keys_tunable.txt").write_text(f"{boot_key_id}:{sec1_uncomp.hex()}\n")

ec_sec1_der = subprocess.check_output(
    ["openssl", "ec", "-in", str(boot_priv), "-outform", "DER"],
    stderr=subprocess.DEVNULL,
)
assert ec_sec1_der[5:7] == b"\x04\x20", f"unexpected ECPrivateKey DER header: {ec_sec1_der[:10].hex()}"
boot_priv_hex = ec_sec1_der[7:39].hex()
(WORK / "boot_priv_hex.txt").write_text(boot_priv_hex + "\n")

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

def write_signed_manifest(tag: str, release_str: str):
    lines = ["atrium-boot-manifest/1", f"release {release_str}"]
    for p, h in boot_files:
        lines.append(f"file {p} {h}")
    for t in allowed_tunables:
        lines.append(f"allow-tunable {t}")
    mp = WORK / f"boot.manifest.{tag}"
    mp.write_bytes(("\n".join(lines) + "\n").encode("utf-8"))
    sig = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(mp)])
    sp = WORK / f"boot.manifest.{tag}.sig"
    sp.write_text(f"{boot_key_id} {base64.b64encode(sig).decode('ascii')}\n")
    return mp, sp

man_a, sig_a = write_signed_manifest("A", "16.0-atrium-fde-slot-a")
man_b, sig_b = write_signed_manifest("B", "16.0-atrium-fde-slot-b")

# Cross-built fde-gate-helper for PCR 4/7 read, PolicyAuthorize signing, & live TPM NV read
helper_dir = WORK / "fde_helper"
(helper_dir / "src").mkdir(parents=True)
shutil.copy2(ROOT / "atrium-fde/Cargo.lock", helper_dir / "Cargo.lock")
(helper_dir / "Cargo.toml").write_text(f"""[package]
name = "fde-gate-helper"
version = "0.1.0"
edition = "2021"

[dependencies]
atrium-fde = {{ path = "{ROOT}/atrium-fde" }}
atrium-tpm = {{ path = "{ROOT}/arca/atrium-tpm" }}
p256 = {{ version = "0.13", features = ["ecdsa"] }}
""")
(helper_dir / "src/main.rs").write_text("""use std::fs;
use std::path::Path;
use std::process::ExitCode;

use atrium_tpm::boot::{hex_encode, pcr_selection_with_pcr11};
use atrium_tpm::fde::{
    read_fde_nv_counter, sign_fde_boot_policies, FdeHwm, FDE_NV_HWM_INDEX, FDE_POLICY_REF,
};
use atrium_tpm::{BootManifest, DevTpm, TpmClient};
use p256::ecdsa::SigningKey;

fn decode_hex(h: &str) -> Vec<u8> {
    let s = h.trim().as_bytes();
    assert!(s.len() % 2 == 0, "even hex");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(std::str::from_utf8(&s[i..i + 2]).unwrap(), 16).unwrap())
        .collect()
}

fn decode_32(h: &str) -> [u8; 32] {
    decode_hex(h).try_into().expect("len32")
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("pcr") => {
            let dev = DevTpm::open_default().expect("open /dev/tpm0");
            let mut client = TpmClient::new(dev);
            let sel = pcr_selection_with_pcr11(true, true).expect("sel");
            let res = client.pcr_read(&sel).expect("pcr_read");
            assert_eq!(res.digests.len(), 4);
            println!("PCR4={}", hex_encode(&res.digests[0]));
            println!("PCR7={}", hex_encode(&res.digests[1]));
            println!("PCR9={}", hex_encode(&res.digests[2]));
            println!("PCR11={}", hex_encode(&res.digests[3]));
            ExitCode::SUCCESS
        }
        Some("sign-policies") => {
            let sk_raw = decode_32(&args[2]);
            let sk = SigningKey::from_slice(&sk_raw).expect("sk");
            let m_txt = fs::read_to_string(&args[3]).expect("read manifest");
            let manifest = BootManifest::parse(&m_txt).expect("parse manifest");
            let pcr4 = decode_32(&args[4]);
            let pcr7 = Some(decode_32(&args[5]));
            let mode = &args[6];
            let out_dir = Path::new(&args[7]);
            let (pre, post) = sign_fde_boot_policies(
                &sk, &manifest, &pcr4, pcr7.as_ref(), mode, FDE_POLICY_REF,
            )
            .expect("sign policies");
            let pre_b = pre.encode().expect("enc pre");
            let post_b = post.encode().expect("enc post");
            fs::write(out_dir.join("boot.policy"), &pre_b).expect("w pre");
            fs::write(out_dir.join("boot.policy.bak"), &pre_b).expect("w pre bak");
            fs::write(out_dir.join("boot-post.policy"), &post_b).expect("w post");
            fs::write(out_dir.join("boot-post.policy.bak"), &post_b).expect("w post bak");
            println!("SIGNED_POLICIES=1 pcr9={}", hex_encode(&manifest.expected_pcr9()));
            ExitCode::SUCCESS
        }
        Some("nv-read") => {
            let dev = DevTpm::open_default().expect("open /dev/tpm0");
            let mut client = TpmClient::new(dev);
            let val = read_fde_nv_counter(&mut client, FDE_NV_HWM_INDEX).expect("nv_read");
            println!("NV_HWM={val}");
            ExitCode::SUCCESS
        }
        Some("hwm-read") => {
            let bytes = fs::read(&args[2]).expect("read fde.hwm");
            let hwm = FdeHwm::decode_unverified(&bytes).expect("decode fde.hwm");
            println!("FILE_HWM={}", hwm.nv_counter);
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("unknown helper subcommand");
            ExitCode::from(2)
        }
    }
}
""")
run_host(["cargo", "build", "--offline", "--release", "--target", "x86_64-unknown-freebsd"], cwd=helper_dir)
helper_guest = WORK / "fde-gate-helper"
shutil.copy2(helper_dir / "target/x86_64-unknown-freebsd/release/fde-gate-helper", helper_guest)
run_host([LLVM_STRIP, "--strip-debug", str(helper_guest)])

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
s_fde = stage_stripped(ATRIUM_FDE_BIN, "atrium-fde")
s_liveupd = stage_stripped(ATRIUM_LIVEUPD_BIN, "atrium-liveupd")
s_mkfs = stage_stripped(MKFS_TESSERA, "mkfs-tessera")
s_fsck = stage_stripped(TESSERA_FSCK, "tessera-fsck")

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
assert (LIVE_STAGE_DIR / "root/usr/local/bin/conditord").exists(), "live-stage missing conditord"
assert (LIVE_STAGE_DIR / "esp/EFI/BOOT/BOOTX64.EFI").exists(), "live-stage missing BOOTX64.EFI"

add_row(
    "host_fixtures_and_live_stage",
    0,
    f"efisign loader_lua.efi, PK/KEK/db .auth, root.toml, Slot A/B manifests, fde-gate-helper built",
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

with tarfile.open(STAGE_TAR, "w") as tf:
    tf.add(LIVE_STAGE_DIR, arcname="live-stage")
    tf.add(BUILD_LIVE_SH, arcname="build-live-installer.sh")
    tf.add(DEVFS_RULES, arcname="atrium.devfs.rules")
    tf.add(KERNEL_BIN, arcname="kernel")
    tf.add(TESSERA_KO, arcname="tessera_fs.ko")
    tf.add(ATRIUM_KSIG_KO, arcname="atrium_ksig.ko")
    tf.add(loader_signed_efi, arcname="loader_lua.efi")
    tf.add(s_conditord, arcname="bin/conditord")
    tf.add(s_tui, arcname="bin/atrium-install-tui")
    tf.add(s_oobe, arcname="bin/atrium-oobe")
    tf.add(s_tpm, arcname="bin/atrium-tpm")
    tf.add(s_arcad, arcname="bin/arcad")
    tf.add(s_aprobe, arcname="bin/arca-probe")
    tf.add(s_fde, arcname="bin/atrium-fde")
    tf.add(s_liveupd, arcname="bin/atrium-liveupd")
    tf.add(s_mkfs, arcname="bin/mkfs-tessera")
    tf.add(s_fsck, arcname="bin/tessera-fsck")
    tf.add(helper_guest, arcname="bin/fde-gate-helper")
    tf.add(man_a, arcname="boot.manifest.A")
    tf.add(sig_a, arcname="boot.manifest.A.sig")
    tf.add(man_b, arcname="boot.manifest.B")
    tf.add(sig_b, arcname="boot.manifest.B.sig")
    tf.add(bundles_dir / "db.auth", arcname="sb/db.auth")
    tf.add(bundles_dir / "KEK.auth", arcname="sb/KEK.auth")
    tf.add(bundles_dir / "PK.auth", arcname="sb/PK.auth")
    tf.add(WORK / "root.toml", arcname="root.toml")
    tf.add(WORK / "boot_keys_tunable.txt", arcname="boot_keys_tunable.txt")
    tf.add(WORK / "boot_priv_hex.txt", arcname="boot_priv_hex.txt")

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
try:
    subprocess.run(["cp", "-c", str(BASE_RAW), str(PREP_RAW)], check=True)
    subprocess.run(["truncate", "-s", "8G", str(LIVE_WORK_RAW)], check=True)
    subprocess.run(["truncate", "-s", "2304M", str(LIVE_MEDIA_RAW)], check=True)
    subprocess.run(["truncate", "-s", str(16 * GIB), str(TARGET_NVME_RAW)], check=True)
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

    # ── Phase 1: Assemble standalone live installer disk with signed loader, SB auth bundles, & Slot B manifest ──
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
mkdir -p /mnt/livework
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

for dir in bin sbin lib libexec rescue etc; do
    tar --no-fflags -C / -cpf - "$dir" | tar --no-fflags -xpf - -C "$BASE_TREE"
done
mkdir -p "$BASE_TREE/root" "$BASE_TREE/usr" "$BASE_TREE/dev" "$BASE_TREE/proc" "$BASE_TREE/tmp" \
         "$BASE_TREE/mnt" "$BASE_TREE/var" "$BASE_TREE/var/tmp" "$BASE_TREE/usr/local/bin" \
         "$BASE_TREE/usr/local/etc/atrium" "$BASE_TREE/boot/kernel" "$BASE_TREE/boot/kernel.A" \
         "$BASE_TREE/boot/modules" "$BASE_TREE/boot/loader.conf.d" "$BASE_TREE/etc/atrium/opifex" \
         "$BASE_TREE/etc/atrium-test" "$BASE_TREE/etc/rc.d" "$BASE_TREE/var/db/atrium"
chmod 700 "$BASE_TREE/root" "$BASE_TREE/etc/atrium-test"
chmod 1777 "$BASE_TREE/tmp" "$BASE_TREE/var/tmp"
tar --no-fflags -C /usr -cpf - --exclude 'obj' --exclude 'src' --exclude 'tests' --exclude 'lib/debug' --exclude 'local/lib/debug' bin sbin lib libexec libdata share/misc | tar --no-fflags -xpf - -C "$BASE_TREE/usr"
mtree -deU -f /etc/mtree/BSD.var.dist -p "$BASE_TREE/var" >/dev/null 2>&1 || true

for kdir in "$BASE_TREE/boot/kernel" "$BASE_TREE/boot/kernel.A"; do
    cp /mnt/livework/kernel "$kdir/kernel"
    cp /mnt/livework/tessera_fs.ko "$kdir/tessera_fs.ko"
    cp /mnt/livework/atrium_ksig.ko "$kdir/atrium_ksig.ko"
    chmod 555 "$kdir/kernel" "$kdir/tessera_fs.ko" "$kdir/atrium_ksig.ko"
    cp /mnt/livework/boot.manifest.A "$kdir/boot.manifest"
    cp /mnt/livework/boot.manifest.A.sig "$kdir/boot.manifest.sig"
    chmod 644 "$kdir/boot.manifest" "$kdir/boot.manifest.sig"
    /usr/sbin/kldxref "$kdir"
done
cp /mnt/livework/boot.manifest.A "$BASE_TREE/boot/boot.manifest"
cp /mnt/livework/boot.manifest.A.sig "$BASE_TREE/boot/boot.manifest.sig"
cp /mnt/livework/root.toml "$BASE_TREE/etc/atrium/opifex/root.toml"
cp /mnt/livework/atrium.devfs.rules "$BASE_TREE/usr/local/etc/atrium/devfs.rules"
chmod 644 "$BASE_TREE/usr/local/etc/atrium/devfs.rules" "$BASE_TREE/etc/atrium/opifex/root.toml" \
          "$BASE_TREE/boot/boot.manifest" "$BASE_TREE/boot/boot.manifest.sig"

for b in atrium-oobe atrium-tpm arcad arca-probe atrium-fde atrium-liveupd tessera-fsck fde-gate-helper; do
    install -m 0755 "/mnt/livework/bin/$b" "$BASE_TREE/usr/local/bin/$b"
done

cp /mnt/livework/boot.manifest.B "$BASE_TREE/etc/atrium-test/boot.manifest.B"
cp /mnt/livework/boot.manifest.B.sig "$BASE_TREE/etc/atrium-test/boot.manifest.B.sig"
cp /mnt/livework/boot_priv_hex.txt "$BASE_TREE/etc/atrium-test/boot_priv_hex.txt"
chmod 600 "$BASE_TREE/etc/atrium-test/boot.manifest.B" "$BASE_TREE/etc/atrium-test/boot.manifest.B.sig" "$BASE_TREE/etc/atrium-test/boot_priv_hex.txt"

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

KVAL=$(tr -d '\r\n' < /mnt/livework/boot_keys_tunable.txt)
cat > "$BASE_TREE/boot/loader.conf" <<EOF
kernel="kernel"
module_path="/boot/kernel.A;/boot/kernel;/boot/modules"
console="comconsole,efi"
kern.klp.boot_keys="${KVAL}"
kern.kld.require_sig="1"
kern.sched.name="Laminar"
autoboot_delay="1"
EOF
chmod 644 "$BASE_TREE/boot/loader.conf"

pw -V "$BASE_TREE/etc" groupshow _arca >/dev/null 2>&1 || pw -V "$BASE_TREE/etc" groupadd _arca -g 65020
pw -V "$BASE_TREE/etc" usershow _arca >/dev/null 2>&1 || pw -V "$BASE_TREE/etc" useradd _arca -u 65020 -g _arca -d /nonexistent -s /usr/sbin/nologin
pw -V "$BASE_TREE/etc" groupshow _ostiarius >/dev/null 2>&1 || pw -V "$BASE_TREE/etc" groupadd _ostiarius -g 50093
pw -V "$BASE_TREE/etc" usershow _ostiarius >/dev/null 2>&1 || pw -V "$BASE_TREE/etc" useradd _ostiarius -u 50093 -g _ostiarius -d /nonexistent -s /usr/sbin/nologin
pw -V "$BASE_TREE/etc" groupshow u_fde >/dev/null 2>&1 || pw -V "$BASE_TREE/etc" groupadd u_fde -g 65071
pw -V "$BASE_TREE/etc" usershow u_fde >/dev/null 2>&1 || pw -V "$BASE_TREE/etc" useradd u_fde -u 65071 -g u_fde -d /nonexistent -s /usr/sbin/nologin
pw -V "$BASE_TREE/etc" groupshow u_liveupd >/dev/null 2>&1 || pw -V "$BASE_TREE/etc" groupadd u_liveupd -g 65073
pw -V "$BASE_TREE/etc" usershow u_liveupd >/dev/null 2>&1 || pw -V "$BASE_TREE/etc" useradd u_liveupd -u 65073 -g u_liveupd -d /nonexistent -s /usr/sbin/nologin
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
         "$RSTAGE/tmp" "$RSTAGE/var/tmp" "$RSTAGE/var/run" "$RSTAGE/var/log" "$RSTAGE/atrium/sockets/installer" \
         "$RSTAGE/etc/atrium/opifex" "$RSTAGE/etc/atrium-test/sb"
chmod 700 "$RSTAGE/root" "$RSTAGE/etc/atrium-test" "$RSTAGE/etc/atrium-test/sb"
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
cp /mnt/livework/boot.manifest.A "$RSTAGE/boot/boot.manifest"
cp /mnt/livework/boot.manifest.A.sig "$RSTAGE/boot/boot.manifest.sig"
cp /mnt/livework/root.toml "$RSTAGE/boot/root.toml"
cp /mnt/livework/root.toml "$RSTAGE/etc/atrium/opifex/root.toml"
chmod 555 "$RSTAGE/boot/kernel/kernel" "$RSTAGE/boot/kernel/tessera_fs.ko" "$RSTAGE/boot/kernel/atrium_ksig.ko"
chmod 644 "$RSTAGE/boot/boot.manifest" "$RSTAGE/boot/boot.manifest.sig" "$RSTAGE/boot/root.toml" "$RSTAGE/etc/atrium/opifex/root.toml"
/usr/sbin/kldxref "$RSTAGE/boot/kernel"

for b in conditord atrium-install-tui atrium-oobe atrium-tpm arcad arca-probe atrium-fde atrium-liveupd mkfs-tessera tessera-fsck fde-gate-helper; do
    install -m 0755 "/mnt/livework/bin/$b" "$RSTAGE/usr/local/bin/$b"
done

cp /mnt/livework/sb/db.auth /mnt/livework/sb/KEK.auth /mnt/livework/sb/PK.auth "$RSTAGE/etc/atrium-test/sb/"
cp /mnt/livework/boot_priv_hex.txt "$RSTAGE/etc/atrium-test/boot_priv_hex.txt"
cp /mnt/livework/boot.manifest.A "$RSTAGE/etc/atrium-test/boot.manifest.A"
chmod 600 "$RSTAGE/etc/atrium-test/sb/"* "$RSTAGE/etc/atrium-test/boot_priv_hex.txt" "$RSTAGE/etc/atrium-test/boot.manifest.A"

cp /mnt/livework/live-fstab.keep "$RSTAGE/etc/fstab"
cp /mnt/livework/live-rc.conf.keep "$RSTAGE/etc/rc.conf"
cat >> "$RSTAGE/etc/rc.conf" <<'EOF'
sendmail_submit_enable="NO"
sendmail_outbound_enable="NO"
sendmail_msp_queue_enable="NO"
cron_enable="NO"
EOF
cp /mnt/livework/live-loader.conf.keep "$RSTAGE/boot/loader.conf"
chmod 644 "$RSTAGE/boot/loader.conf"
cp /mnt/livework/live-menu.lua.keep "$RSTAGE/boot/lua/conditor-menu.lua"
mkdir -p "$RSTAGE/etc/atrium"
cp -R /mnt/livework/live-etc-atrium.keep/. "$RSTAGE/etc/atrium/"
cp /mnt/livework/live-conditord-rc.keep "$RSTAGE/etc/rc.d/conditord-live"
chmod 755 "$RSTAGE/etc/rc.d/conditord-live"

pw -V "$RSTAGE/etc" groupshow _installer >/dev/null 2>&1 || pw -V "$RSTAGE/etc" groupadd _installer
pw -V "$RSTAGE/etc" usershow _installer >/dev/null 2>&1 || pw -V "$RSTAGE/etc" useradd _installer -g _installer -d /nonexistent -s /usr/sbin/nologin
sed -i.bak -e 's#^root:[^:]*:#root::#' "$RSTAGE/etc/master.passwd" && rm -f "$RSTAGE/etc/master.passwd.bak"
pwd_mkdb -d "$RSTAGE/etc" -p "$RSTAGE/etc/master.passwd"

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
        add_row("phase1_build_live_installer_media", 0, f"built atrium-live-amd64.raw ({int(m_bld.group(1)) // MIB} MiB)")
    else:
        add_row("phase1_build_live_installer_media", 1, f"live media assembly failed rc={p1_rc}")
        raise RuntimeError("Phase 1 live image build failed")

    # ── Phase 2a: Enroll PK/KEK/db on live media & persist EFIVARS_FD ────────
    vmm_live_sb = x86_common + [
        "--tpm-state", str(TPM_STATE_DIR),
        "--efivars", str(EFIVARS_FD),
        "--disk", f"{LIVE_MEDIA_RAW},ro",
    ]
    with vm_session(vmm_live_sb, EVIDENCE_DIR / "phase2a-sb-enroll.log") as (proc, reader2a):
        _, p0 = reader2a.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader2a.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p0)

        sb_out = send_cmd(
            proc,
            reader2a,
            "/usr/local/bin/atrium-tpm sb-enroll --from-bundle-dir /etc/atrium-test/sb; echo SB_RC=$?; /usr/local/bin/atrium-tpm sb-status",
            "SBENROLL",
            90,
        )
        (EVIDENCE_DIR / "phase2a-enroll-verify.log").write_text(sb_out)
        p2a_rc = poweroff_vm(proc, pre_cmd="service conditord-live stop >/dev/null 2>&1 || true")

    ev_bytes = EFIVARS_FD.read_bytes() if EFIVARS_FD.exists() else b""
    if (
        p2a_rc == 0
        and "SB_RC=0" in sb_out
        and len(ev_bytes) == 1048576
        and ev_bytes[0x28:0x2c] == b"_FVH"
    ):
        add_row("phase2a_enroll_sb_on_live_media", 0, "live /dev/efi sb-enroll db->KEK->PK persisted 1 MiB _FVH")
    else:
        add_row("phase2a_enroll_sb_on_live_media", 1, f"live SB enroll failed rc={p2a_rc}: {sb_out[-350:]}")

    # ── Phase 2b: Boot live media under OVMF-SB (SecureBoot=1), run Conditor --fde tpm --fde-suite xchacha, stage Slot A policy ──
    vmm_live = x86_common + [
        "--tpm-state", str(TPM_STATE_DIR),
        "--efivars", str(EFIVARS_FD),
        "--disk", f"{LIVE_MEDIA_RAW},ro",
        "--nvme", str(TARGET_NVME_RAW),
    ]
    with vm_session(vmm_live, EVIDENCE_DIR / "phase2b-live-tpm-install.log") as (proc, reader2b):
        _, p0 = reader2b.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader2b.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p0)

        probe_out = send_cmd(
            proc,
            reader2b,
            "i=0; while [ $i -lt 40 ] && [ ! -S /atrium/sockets/installer/conditord.sock ]; do sleep 0.25; i=$((i+1)); done; "
            "/usr/local/bin/atrium-install-tui --socket /atrium/sockets/installer/conditord.sock --probe --json; echo PRB_RC=$?",
            "PRBSB",
            60,
        )

        plan = {
            "target_disk": "nda0",
            "strategy": {"mode": "guided-uefi"},
            "username": "alice",
            "full_name": "Alice TpmFde",
            "hostname": "atrium-tpm-ab",
            "timezone": "UTC",
            "keymap": "us",
            "work_persona": {"name": "work", "color_token": "teal"},
            "enable_gpu_trial": False,
            "enable_ab_roots": True,
            "payload_source": "/atrium/install-payload",
            "confirmation_phrase": "ERASE nda0",
        }
        plan_b64 = base64.b64encode(json.dumps(plan).encode()).decode()
        inst_cmd = (
            f"printf '%s' '{plan_b64}' | b64decode -r > /tmp/plan.json && "
            f"/usr/local/bin/atrium-install-tui --socket /atrium/sockets/installer/conditord.sock "
            f"--unattended /tmp/plan.json --fde tpm --fde-suite {FDE_SUITE} > /tmp/install.log 2>&1; "
            f"echo INST_RC=$?; cat /tmp/install.log"
        )
        inst_out = send_cmd(proc, reader2b, inst_cmd, "NVME_TPM_FDE", 480)
        (EVIDENCE_DIR / "phase2b-install.log").write_text(probe_out + "\n" + inst_out)
        m_rec = re.search(r"^\s*([0-9A-HJKMNP-TV-Z]{5}(?:-[0-9A-HJKMNP-TV-Z]{5}){5})\r?$", inst_out, re.M)

        p2b_pol_sh = r"""set -u
if /sbin/tunefs -p /dev/nda0p2 2>&1 | grep -qiE 'soft updates:.*enabled|soft updates journaling:.*enabled|gjournal.*enabled'; then SU_BAD=1; else SU_BAD=0; fi
PCR_OUT=$(/usr/local/bin/fde-gate-helper pcr 2>&1)
PCR4=$(echo "$PCR_OUT" | sed -n 's/^PCR4=//p')
PCR7=$(echo "$PCR_OUT" | sed -n 's/^PCR7=//p')
SK_HEX=$(tr -d '\r\n' < /etc/atrium-test/boot_priv_hex.txt)

mkdir -p /tmp/chkboot
mount -t ufs -o rw,sync,noatime /dev/nda0p2 /tmp/chkboot
MNT_RC=$?
POL_OUT=""
if [ "$MNT_RC" -eq 0 ] && [ -n "$PCR4" ] && [ -n "$PCR7" ]; then
    POL_OUT=$(/usr/local/bin/fde-gate-helper sign-policies "$SK_HEX" /tmp/chkboot/kernel.A/boot.manifest "$PCR4" "$PCR7" "tpm-sealed" /tmp/chkboot 2>&1)
    cp /tmp/chkboot/boot.policy /tmp/chkboot/kernel.A/boot.policy
    cp /tmp/chkboot/boot-post.policy /tmp/chkboot/kernel.A/boot-post.policy
    chmod 644 /tmp/chkboot/kernel.A/boot.policy /tmp/chkboot/kernel.A/boot-post.policy
    sync
    mount -u -o ro,noatime /tmp/chkboot
fi
STAT_JSON=$(/usr/local/bin/atrium-fde status --boot-dir /tmp/chkboot --json 2>&1 || true)
HWM_FILE=$(/usr/local/bin/fde-gate-helper hwm-read /tmp/chkboot/fde.hwm 2>&1 || true)
NV_CUR=$(/usr/local/bin/fde-gate-helper nv-read 2>&1 || true)
umount /tmp/chkboot || true
rmdir /tmp/chkboot 2>/dev/null || true
echo "P2B_BOOT su_bad=$SU_BAD mnt=$MNT_RC"
echo "LIVE_PCR4=$PCR4"
echo "LIVE_PCR7=$PCR7"
echo "$POL_OUT"
echo "$HWM_FILE"
echo "$NV_CUR"
echo "$STAT_JSON"
"""
        b64_p2b = base64.b64encode(p2b_pol_sh.encode()).decode()
        p2b_out = send_cmd(proc, reader2b, f"printf '%s' '{b64_p2b}' | b64decode -r > /tmp/p2b.sh && sh /tmp/p2b.sh", "P2BPOL", 90)
        (EVIDENCE_DIR / "phase2b-policy-stage.log").write_text(p2b_out)

        if (
            '"secure_boot": true' in probe_out
            and '"tier": "T"' in probe_out
            and "INST_RC=0" in inst_out
            and "100%" in inst_out
            and m_rec
            and CROCKFORD_6X5_RE.match(m_rec.group(1))
            and "P2B_BOOT su_bad=0 mnt=0" in p2b_out
            and "SIGNED_POLICIES=1" in p2b_out
            and "FILE_HWM=1" in p2b_out
            and "NV_HWM=1" in p2b_out
            and '"hdr_present": true' in p2b_out
            and '"hdr_nvols": 2' in p2b_out
            and '"tpm-sealed"' in p2b_out
            and '"recovery"' in p2b_out
        ):
            add_row("phase2b_conditor_tpm_fde_ab_install", 0, f"Conditor --fde tpm (suite={FDE_SUITE}) sealed PolicyAuthorize+NV HWM=1, staged Slot A policy")
        else:
            add_row("phase2b_conditor_tpm_fde_ab_install", 1, f"Conditor --fde tpm install/policy failed: {p2b_out[-500:]}")

        m_p4 = re.search(r"^LIVE_PCR4=([0-9a-f]+)", p2b_out, re.M)
        m_p7 = re.search(r"^LIVE_PCR7=([0-9a-f]+)", p2b_out, re.M)
        live_pcr4 = m_p4.group(1) if m_p4 else ""
        live_pcr7 = m_p7.group(1) if m_p7 else ""
        poweroff_vm(proc, pre_cmd="service conditord-live stop >/dev/null 2>&1 || true")

    if LIVE_MEDIA_RAW.exists():
        LIVE_MEDIA_RAW.unlink()

    # ── Phase 3: Unattended Slot A TPM2 cold boot -> OOBE FDE_IMPORT -> stage sealed Slot B ──
    vmm_nvme = x86_common + [
        "--tpm-state", str(TPM_STATE_DIR),
        "--efivars", str(EFIVARS_FD),
        "--nvme", str(TARGET_NVME_RAW),
    ]
    slotb_lbl = ""
    with vm_session(vmm_nvme, EVIDENCE_DIR / "phase3-slot-a-coldboot.log") as (proc, reader3):
        _, p_log = reader3.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader3.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p_log)

        p3a_out = send_cmd(
            proc,
            reader3,
            "FA=$(sysctl -n kern.tessera.fde_active); FM=$(sysctl -n kern.tessera.fde_mode); "
            "RM=$(mount -p | awk '$2==\"/\"{print $1\":\"$3\":\"$4}'); "
            "VM=$(mount -p | awk '$2==\"/var\"{print $1\":\"$3\":\"$4}'); "
            "BM=$(mount -p | awk '$2==\"/boot\"{print $1\":\"$3\":\"$4}'); "
            "echo \"P3A fa=$FA fm=$FM root=[$RM] var=[$VM] boot=[$BM] sb=$(kenv -q atrium.efi.secure_boot) sm=$(kenv -q atrium.efi.setup_mode) man=$(kenv -q atrium.boot.manifest_verified) pcr9=$(kenv -q atrium.tpm.pcr9_measured) bf=$(sysctl -n kern.bootfile)\"; "
            "/usr/local/bin/fde-gate-helper pcr",
            "P3ACHK",
            90,
        )
        (EVIDENCE_DIR / "phase3-slot-a-verify.log").write_text(p3a_out)
        m_a = re.search(
            r"P3A fa=(\S+) fm=(\S+) root=\[([^\]]+)\] var=\[([^\]]+)\] boot=\[([^\]]+)\] sb=(\S+) sm=(\S+) man=(\S+) pcr9=(\S+) bf=(\S+)",
            p3a_out,
        )
        if (
            m_a
            and m_a.group(1) == "1"
            and m_a.group(2) == "tpm-sealed"
            and re.match(r"^/dev/gpt/atrium-root-a-[0-9a-f]{8}:tessera:rw$", m_a.group(3))
            and re.match(r"^/dev/gpt/atrium-data-[0-9a-f]{8}:tessera:rw$", m_a.group(4))
            and re.match(r"^/dev/gpt/atrium-boot-[0-9a-f]{8}:ufs:ro,noatime$", m_a.group(5))
            and m_a.group(6) == "1"
            and m_a.group(7) == "0"
            and m_a.group(8) == "1"
            and m_a.group(9) == "1"
            and m_a.group(10) == "/boot/kernel.A/kernel"
        ):
            add_row("phase3_unattended_tpm_coldboot_slot_a", 0, "unattended TPM2 cold boot Slot A (sb=1 sm=0 mode=tpm-sealed, / & /var sealed rw, /boot ro,noatime)")
        else:
            add_row("phase3_unattended_tpm_coldboot_slot_a", 1, f"Slot A unattended cold boot mismatch: {p3a_out[-450:]}")

        # Update PCR4/PCR7 from actual booted Slot A if needed (should equal live media, read directly from live TPM too)
        m_p4_nv = re.search(r"^PCR4=([0-9a-f]+)", p3a_out, re.M)
        m_p7_nv = re.search(r"^PCR7=([0-9a-f]+)", p3a_out, re.M)
        nvme_pcr4 = m_p4_nv.group(1) if m_p4_nv else live_pcr4
        nvme_pcr7 = m_p7_nv.group(1) if m_p7_nv else live_pcr7

        # OOBE + arcad FDE_IMPORT
        oobe_arcad_sh = r"""set -u
AT=/tmp/oobe-arca
AS=/var/db/arca-tpm-ab
AK="$AT/sock/arcad.sock"
APID="$AT/logs/arcad.pid"
rm -rf "$AT" "$AS"
mkdir -p "$AT/sock" "$AT/logs" "$AT/oobe" "$AS"
chmod 0755 "$AT" "$AT/sock"
chmod 0700 "$AT/logs" "$AS"
chown _ostiarius:_ostiarius "$AT/oobe"
chmod 0700 "$AT/oobe"
: > "$AT/registry"; chmod 0644 "$AT/registry"

env ARCA_DIR="$AS" ARCA_SOCKET="$AK" ARCA_APP_REGISTRY="$AT/registry" \
    ARCA_SIGILLUM_SOCKET=none ARCA_VESTIBULUM_UID=50093 \
    ARCA_TPM_PATH=/dev/tpm0 ARCA_TESSERA_KEYRING=/dev/tesserakeys \
    ARCA_SERVICES="atrium-fde=65071,atrium-liveupd=65073" \
    daemon -p "$APID" -o "$AT/logs/arcad.log" /usr/local/bin/arcad
i=0; while [ $i -lt 40 ] && [ ! -S "$AK" ]; do sleep 0.25; i=$((i+1)); done
chmod 0777 "$AK"

cp /var/db/atrium/oobe/oobe-pending.toml "$AT/oobe/oobe-pending.toml"
printf '%s\n' 'Atrium-OOBE-TPM-AB-2026' > "$AT/oobe/pass1.txt"
chown _ostiarius:_ostiarius "$AT/oobe/oobe-pending.toml" "$AT/oobe/pass1.txt"
chmod 0600 "$AT/oobe/oobe-pending.toml" "$AT/oobe/pass1.txt"
rm -f "$AT/oobe/recovery.txt"
su -m _ostiarius -c "ARCA_SOCKET='$AK' /usr/local/bin/atrium-oobe --first-boot-cli --oobe-file '$AT/oobe/oobe-pending.toml' --passcode-file '$AT/oobe/pass1.txt' --recovery-out '$AT/oobe/recovery.txt'" > "$AT/oobe.log" 2>&1
FB_RC=$?
UHDR=$(dd if="$AS/users/alice/header" bs=8 count=1 2>/dev/null | tr -cd 'A-Z0-9' || echo MISSING)
FDE_STAT=$(su -m u_fde -c "ARCA_SOCKET='$AK' /usr/local/bin/atrium-fde status" 2>&1 || true)
echo "OOBE_TPM fb_rc=$FB_RC hdr=$UHDR"
echo "$FDE_STAT"
grep -E 'arcad: (auto-loaded|machine store)' "$AT/logs/arcad.log" || true
"""
        b64_oa = base64.b64encode(oobe_arcad_sh.encode()).decode()
        oa_out = send_cmd(proc, reader3, f"printf '%s' '{b64_oa}' | b64decode -r > /tmp/oa.sh && sh /tmp/oa.sh", "OOBETPM", 120)
        (EVIDENCE_DIR / "phase3-oobe-arcad.log").write_text(oa_out)
        if (
            "OOBE_TPM fb_rc=0 hdr=ARCAHDR3" in oa_out
            and "arca_mk:    present" in oa_out
            and "exported:   true" in oa_out
            and "auto-loaded boot policy /boot/kernel.A/boot-post.policy + manifest /boot/kernel.A/boot.manifest" in oa_out
        ):
            add_row("phase3_oobe_and_arcad_fde_import", 0, "OOBE sealed ARCAHDR3 & arcad auto-discovered Slot A policy/manifest for FDE_IMPORT under Tier T")
        else:
            add_row("phase3_oobe_and_arcad_fde_import", 1, f"OOBE/arcad FDE_IMPORT failed: {oa_out[-450:]}")

        # Format Slot B via TKEY_FORMAT_FDE_SLOT, clone /, upsert fde.hdr, stage Slot B kernel+policies+rootfs via stage-ab
        stage_b_sh = f"""set -u
AT=/tmp/oobe-arca
AK="$AT/sock/arcad.sock"
SLOTA_LBL=$(gpart show -l nda0 | awk '$3 == "3" {{print $4; exit}}')
SLOTB_LBL=$(gpart show -l nda0 | awk '$3 == "4" {{print $4; exit}}')
SLOTB_UUID="bbbbbbbbbbbbbbbbbbbbbbbbbbbb2026"
SLOTB_KID="cccccccccccccccccccccccccccc2026"

/usr/local/bin/atrium-liveupd format-fde-slot --format-only \\
    --role root-b --dev /dev/nda0p4 \\
    --uuid-hex "$SLOTB_UUID" --key-id-hex "$SLOTB_KID" > /tmp/fmt_slotb.log 2>&1
FMT_RC=$?

mkdir -p /tmp/slotb
mount -t tessera /dev/nda0p4 /tmp/slotb > /tmp/mnt_slotb.log 2>&1
MNT_RC=$?
if [ "$FMT_RC" -eq 0 ] && [ "$MNT_RC" -eq 0 ]; then
    tar --one-file-system --no-fflags -C / -cpf - bin sbin lib libexec rescue etc usr root home | tar --no-fflags -xpf - -C /tmp/slotb
    mkdir -p /tmp/slotb/dev /tmp/slotb/proc /tmp/slotb/tmp /tmp/slotb/var /tmp/slotb/boot /tmp/slotb/mnt /tmp/slotb/atrium
    chmod 0755 /tmp/slotb
    chmod 1777 /tmp/slotb/tmp
    chmod 0700 /tmp/slotb/root
    printf 'SLOT_B_SEALED_AB_OK\\n' > /tmp/slotb/etc/atrium/slot-b-marker
    sync
    umount /tmp/slotb
fi
rmdir /tmp/slotb 2>/dev/null || true

rm -rf /tmp/fdeb_live
mkdir -p /tmp/fdeb_live
cp -p /boot/fde.hdr /boot/fde.hdr.bak /boot/fde.hwm /boot/fde.hwm.bak /tmp/fdeb_live/
chown -R u_liveupd:u_liveupd /tmp/fdeb_live
su -m u_liveupd -c "ARCA_SOCKET='$AK' /usr/local/bin/atrium-liveupd update-fde-slot-hdr --boot-dir /tmp/fdeb_live --role root-b --label '$SLOTB_LBL' --uuid-hex '$SLOTB_UUID' --key-id-hex '$SLOTB_KID'" > /tmp/upd_hdr.log 2>&1
UPD_RC=$?
if [ "$UPD_RC" -eq 0 ]; then
    mount -u -o rw,sync,noatime /boot
    for f in fde.hdr; do
        install -m 0600 "/tmp/fdeb_live/$f" "/boot/$f.tmp" && mv -f "/boot/$f.tmp" "/boot/$f"
        install -m 0600 "/tmp/fdeb_live/$f.bak" "/boot/$f.bak.tmp" && mv -f "/boot/$f.bak.tmp" "/boot/$f.bak"
    done
    sync
    mount -u -o ro,noatime /boot
fi

rm -rf /tmp/slotb_bundle
mkdir -p /tmp/slotb_bundle
cp /boot/kernel.A/kernel /boot/kernel.A/tessera_fs.ko /boot/kernel.A/atrium_ksig.ko /tmp/slotb_bundle/
SK_HEX=$(tr -d '\\r\\n' < /etc/atrium-test/boot_priv_hex.txt)
/usr/local/bin/fde-gate-helper sign-policies "$SK_HEX" /etc/atrium-test/boot.manifest.B "{nvme_pcr4}" "{nvme_pcr7}" "tpm-sealed" /tmp/slotb_bundle > /tmp/sign_b.log 2>&1
SIGNB_RC=$?

/usr/local/bin/atrium-liveupd stage-ab \\
    --bundle-dir /tmp/slotb_bundle \\
    --manifest /etc/atrium-test/boot.manifest.B \\
    --sig /etc/atrium-test/boot.manifest.B.sig \\
    --root-toml /boot/root.toml \\
    --slot-a-root "/dev/gpt/$SLOTA_LBL" \\
    --slot-b-root "/dev/gpt/$SLOTB_LBL" \\
    --fde-slot-rootfs \\
    --tpm-tier T \\
    --reason "TPM FDE Slot B upgrade" > /tmp/stage_ab.log 2>&1
STAGE_RC=$?

KEXEC_RC=0
if /usr/local/bin/atrium-liveupd reboot-ab --kexec --dry-run > /tmp/kexec.log 2>&1; then
    KEXEC_RC=0
else
    KEXEC_RC=1
fi
BOOT_AFTER=$(mount -p | awk '$2 == "/boot" {{print $3 ":" $4; exit}}')
ROOT_FDE_JSON=$(/usr/local/bin/atrium-fde status --boot-dir /boot --json 2>&1 || true)
NB_TXT=$(cat /boot/nextboot.conf 2>/dev/null || true)
echo "STAGE_B fmt=$FMT_RC mnt=$MNT_RC upd=$UPD_RC signb=$SIGNB_RC stage=$STAGE_RC kexec_refused=$KEXEC_RC boot=[$BOOT_AFTER] slotb=[$SLOTB_LBL]"
echo "$NB_TXT"
echo "$ROOT_FDE_JSON"
if [ "$STAGE_RC" -ne 0 ] || [ "$UPD_RC" -ne 0 ] || [ "$SIGNB_RC" -ne 0 ]; then
    cat /tmp/upd_hdr.log /tmp/sign_b.log /tmp/stage_ab.log 2>/dev/null || true
fi
kill "$(cat "$AT/logs/arcad.pid" 2>/dev/null)" 2>/dev/null || true
"""
        b64_sb = base64.b64encode(stage_b_sh.encode()).decode()
        sb_out = send_cmd(proc, reader3, f"printf '%s' '{b64_sb}' | b64decode -r > /tmp/stage_b.sh && sh /tmp/stage_b.sh", "STAGEB", 180)
        (EVIDENCE_DIR / "phase3-stage-ab-slotb.log").write_text(sb_out)
        m_sb = re.search(r"slotb=\[([^\]]+)\]", sb_out)
        slotb_lbl = m_sb.group(1) if m_sb else ""
        if (
            "STAGE_B fmt=0 mnt=0 upd=0 signb=0 stage=0 kexec_refused=1 boot=[ufs:ro,noatime]" in sb_out
            and 'kernel="kernel.B"' in sb_out
            and f'vfs.root.mountfrom="tessera:/dev/gpt/{slotb_lbl}"' in sb_out
            and '"hdr_nvols": 3' in sb_out
        ):
            add_row("phase3_stage_ab_sealed_slot_b", 0, f"formatted Slot B, cloned /, upserted hdr_nvols=3, stage-ab --fde-slot-rootfs -> kernel.B & {slotb_lbl}, kexec refused")
        else:
            add_row("phase3_stage_ab_sealed_slot_b", 1, f"Slot B stage-ab failed: {sb_out[-500:]}")

        poweroff_vm(proc)

    # ── Phase 4: Unattended cold boot into Slot B WITHOUT TPM reseal -> commit-ab + NV bump (1 -> 2) ──
    with vm_session(vmm_nvme, EVIDENCE_DIR / "phase4-slot-b-coldboot.log") as (proc, reader4):
        _, p_log = reader4.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader4.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p_log)

        p4_sh = r"""set -u
FA=$(sysctl -n kern.tessera.fde_active)
FM=$(sysctl -n kern.tessera.fde_mode)
BF=$(sysctl -n kern.bootfile)
RM=$(mount -p | awk '$2=="/"{print $1":"$3":"$4}')
BOOT_MNT=$(mount -p | awk '$2=="/boot"{print $1":"$3":"$4}')
SLB_MARK=$(cat /etc/atrium/slot-b-marker 2>/dev/null || echo MISSING)
echo "P4_BOOT fa=$FA fm=$FM bf=$BF root=[$RM] boot=[$BOOT_MNT] mark=[$SLB_MARK] man=$(kenv -q atrium.boot.manifest_verified) pcr9=$(kenv -q atrium.tpm.pcr9_measured)"
"""
        b64_p4 = base64.b64encode(p4_sh.encode()).decode()
        p4_out = send_cmd(proc, reader4, f"printf '%s' '{b64_p4}' | b64decode -r > /tmp/p4.sh && sh /tmp/p4.sh", "P4SLOTB", 90)
        (EVIDENCE_DIR / "phase4-slot-b-verify.log").write_text(p4_out)
        m_b4 = re.search(
            r"P4_BOOT fa=(\S+) fm=(\S+) bf=(\S+) root=\[([^\]]+)\] boot=\[([^\]]+)\] mark=\[([^\]]+)\] man=(\S+) pcr9=(\S+)",
            p4_out,
        )
        if (
            m_b4
            and m_b4.group(1) == "1"
            and m_b4.group(2) == "tpm-sealed"
            and m_b4.group(3) == "/boot/kernel.B/kernel"
            and slotb_lbl
            and m_b4.group(4) == f"/dev/gpt/{slotb_lbl}:tessera:rw"
            and re.match(r"^/dev/gpt/atrium-boot-[0-9a-f]{8}:ufs:ro,noatime$", m_b4.group(5))
            and m_b4.group(6) == "SLOT_B_SEALED_AB_OK"
            and m_b4.group(7) == "1"
            and m_b4.group(8) == "1"
        ):
            add_row("phase4_unattended_tpm_coldboot_slot_b_no_reseal", 0, f"unattended Slot B cold boot WITHOUT TPM reseal (bf=/boot/kernel.B/kernel, root=/dev/gpt/{slotb_lbl}:tessera:rw, marker OK)")
        else:
            add_row("phase4_unattended_tpm_coldboot_slot_b_no_reseal", 1, f"Slot B cold boot mismatch: {p4_out[-500:]}")

        # Start arcad and exercise rc.d/atrium-ab-commit privilege-separated flow + NV HWM bump 1 -> 2
        commit_sh = r"""set -u
AT=/tmp/oobe-arca
AS=/var/db/arca-tpm-ab
AK="$AT/sock/arcad.sock"
APID="$AT/logs/arcad.pid"
rm -rf "$AT/sock" "$AT/logs"
mkdir -p "$AT/sock" "$AT/logs"
chmod 0755 "$AT" "$AT/sock"
chmod 0700 "$AT/logs"
: > "$AT/registry"
chmod 0644 "$AT/registry"
env ARCA_DIR="$AS" ARCA_SOCKET="$AK" ARCA_APP_REGISTRY="$AT/registry" \
    ARCA_SIGILLUM_SOCKET=none ARCA_VESTIBULUM_UID=50093 \
    ARCA_TPM_PATH=/dev/tpm0 ARCA_TESSERA_KEYRING=/dev/tesserakeys \
    ARCA_SERVICES="atrium-fde=65071,atrium-liveupd=65073" \
    daemon -p "$APID" -o "$AT/logs/arcad.log" /usr/local/bin/arcad
i=0; while [ $i -lt 40 ] && [ ! -S "$AK" ]; do sleep 0.25; i=$((i+1)); done
chmod 0777 "$AK"

ARCA_SOCKET="$AK" sh /etc/rc.d/atrium-ab-commit onestart > /tmp/commit_rc.log 2>&1
RC_RET=$?
if [ "$RC_RET" -eq 0 ]; then
    ARCA_SOCKET="$AK" sh /etc/rc.d/atrium-ab-commit onestart >> /tmp/commit_rc.log 2>&1
    RC_RET2=$?
else
    RC_RET2=1
fi
kill "$(cat "$APID" 2>/dev/null)" 2>/dev/null || true

AB_CONF=$(cat /boot/loader.conf.d/atrium-ab.conf 2>/dev/null || echo MISSING)
NB_EXISTS=0; test -e /boot/nextboot.conf && NB_EXISTS=1
FILE_HWM=$(/usr/local/bin/fde-gate-helper hwm-read /boot/fde.hwm 2>&1 || true)
NV_HWM=$(/usr/local/bin/fde-gate-helper nv-read 2>&1 || true)
BOOT_AFTER=$(mount -p | awk '$2=="/boot"{print $3":"$4; exit}')
DMESG_ERR=$(dmesg | grep -E 'panic:|fatal trap|instruction pointer|witness_' | wc -l | tr -d ' ')
echo "COMMIT_AB rc=$RC_RET rc2=$RC_RET2 nb=$NB_EXISTS boot=[$BOOT_AFTER] dmesg_err=$DMESG_ERR"
echo "$FILE_HWM"
echo "$NV_HWM"
grep -E 'arcad: (auto-loaded|machine store)' "$AT/logs/arcad.log" || true
echo "--- atrium-ab.conf ---"
echo "$AB_CONF"
if [ "$RC_RET" -ne 0 ] || [ "$RC_RET2" -ne 0 ]; then
    cat /tmp/commit_rc.log "$AT/logs/arcad.log" 2>/dev/null || true
fi
"""
        b64_cm = base64.b64encode(commit_sh.encode()).decode()
        cm_out = send_cmd(proc, reader4, f"printf '%s' '{b64_cm}' | b64decode -r > /tmp/cm.sh && sh /tmp/cm.sh", "COMMITAB", 120)
        (EVIDENCE_DIR / "phase4-commit-ab.log").write_text(cm_out)
        if (
            "COMMIT_AB rc=0 rc2=0 nb=0 boot=[ufs:ro,noatime]" in cm_out
            and "FILE_HWM=2" in cm_out
            and "NV_HWM=2" in cm_out
            and 'kernel="kernel.B"' in cm_out
            and f'vfs.root.mountfrom="tessera:/dev/gpt/{slotb_lbl}"' in cm_out
            and "auto-loaded boot policy /boot/kernel.B/boot-post.policy + manifest /boot/kernel.B/boot.manifest" in cm_out
        ):
            add_row("phase4_commit_ab_and_nv_hwm_bump", 0, "arcad auto-discovered Slot B policy, atrium-ab-commit promoted Slot B & bumped NV HWM (1 -> 2), /boot ro,noatime")
        else:
            add_row("phase4_commit_ab_and_nv_hwm_bump", 1, f"commit-ab / NV bump failed: {cm_out[-500:]}")

        # Stage a failing Slot A trial while keeping Slot B as committed fallback.
        # Note: stage-ab overwrites top-level /boot/boot.policy with Slot A's policy
        # while /boot/kernel.B/boot.policy retains Slot B's policy for fallback!
        stage_a_fail_sh = f"""set -u
SLOTA_LBL=$(gpart show -l nda0 | awk '$3 == "3" {{print $4; exit}}')
SLOTB_LBL=$(gpart show -l nda0 | awk '$3 == "4" {{print $4; exit}}')
mkdir -p /tmp/slota
mount -t tessera /dev/nda0p3 /tmp/slota > /tmp/mnt_slota.log 2>&1
MNT_RC=$?
if [ "$MNT_RC" -eq 0 ]; then
    mkdir -p /tmp/slota/usr/local/libexec
    printf '#!/bin/sh\\nexit 1\\n' > /tmp/slota/usr/local/libexec/atrium-test-fail-health.sh
    chmod 0755 /tmp/slota/usr/local/libexec/atrium-test-fail-health.sh
    printf '\\natrium_ab_commit_health_cmd="/usr/local/libexec/atrium-test-fail-health.sh"\\n' >> /tmp/slota/etc/rc.conf
    sync
    umount /tmp/slota
fi
rmdir /tmp/slota 2>/dev/null || true

rm -rf /tmp/slota_bundle
mkdir -p /tmp/slota_bundle
cp /boot/kernel.B/kernel /boot/kernel.B/tessera_fs.ko /boot/kernel.B/atrium_ksig.ko /tmp/slota_bundle/
cp /boot/kernel.A/boot.manifest /tmp/slota_bundle/boot.manifest.A
cp /boot/kernel.A/boot.manifest.sig /tmp/slota_bundle/boot.manifest.A.sig
SK_HEX=$(tr -d '\\r\\n' < /etc/atrium-test/boot_priv_hex.txt)
/usr/local/bin/fde-gate-helper sign-policies "$SK_HEX" /tmp/slota_bundle/boot.manifest.A "{nvme_pcr4}" "{nvme_pcr7}" "tpm-sealed" /tmp/slota_bundle > /tmp/sign_a.log 2>&1
SIGNA_RC=$?

/usr/local/bin/atrium-liveupd stage-ab \\
    --bundle-dir /tmp/slota_bundle \\
    --manifest /tmp/slota_bundle/boot.manifest.A \\
    --sig /tmp/slota_bundle/boot.manifest.A.sig \\
    --root-toml /boot/root.toml \\
    --slot-a-root "/dev/gpt/$SLOTA_LBL" \\
    --slot-b-root "/dev/gpt/$SLOTB_LBL" \\
    --fde-slot-rootfs \\
    --tpm-tier T \\
    --reason "Trial Slot A failing health check" > /tmp/stage_a_fail.log 2>&1
STAGEA_RC=$?
echo "STAGE_A_FAIL mnt=$MNT_RC signa=$SIGNA_RC stage=$STAGEA_RC slota=[$SLOTA_LBL]"
cat /boot/nextboot.conf 2>/dev/null || true
if [ "$MNT_RC" -ne 0 ] || [ "$SIGNA_RC" -ne 0 ] || [ "$STAGEA_RC" -ne 0 ]; then
    cat /tmp/mnt_slota.log /tmp/sign_a.log /tmp/stage_a_fail.log 2>/dev/null || true
fi
"""
        b64_saf = base64.b64encode(stage_a_fail_sh.encode()).decode()
        saf_out = send_cmd(proc, reader4, f"printf '%s' '{b64_saf}' | b64decode -r > /tmp/saf.sh && sh /tmp/saf.sh", "STAGEAFAIL", 120)
        (EVIDENCE_DIR / "phase4-stage-a-fail-trial.log").write_text(saf_out)
        m_sa = re.search(r"slota=\[([^\]]+)\]", saf_out)
        slota_lbl = m_sa.group(1) if m_sa else ""
        if not ("STAGE_A_FAIL mnt=0 signa=0 stage=0" in saf_out and 'kernel="kernel.A"' in saf_out):
            add_row("phase5_failed_trial_rejects_without_hwm_bump", 1, f"staging failing Slot A trial failed: {saf_out[-400:]}")
        p4_rc = poweroff_vm(proc)

    # ── Phase 5: Unattended Slot A trial boot -> rc.d/atrium-ab-commit health check fails -> nextboot cleared, NV HWM stays 2 ──
    with vm_session(vmm_nvme, EVIDENCE_DIR / "phase5-failed-slot-a-trial.log") as (proc, reader5):
        _, p_log = reader5.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader5.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p_log)

        p5_sh = r"""set -u
FA=$(sysctl -n kern.tessera.fde_active)
FM=$(sysctl -n kern.tessera.fde_mode)
BF=$(sysctl -n kern.bootfile)
NB_EXISTS=0; test -e /boot/nextboot.conf && NB_EXISTS=1
PEND_EXISTS=0; test -e /var/db/atrium/liveupd-fde-hwm-pending && PEND_EXISTS=1
BOOT_MNT=$(mount -p | awk '$2=="/boot"{print $3":"$4; exit}')
FILE_HWM=$(/usr/local/bin/fde-gate-helper hwm-read /boot/fde.hwm 2>&1 || true)
NV_HWM=$(/usr/local/bin/fde-gate-helper nv-read 2>&1 || true)
AB_CONF=$(cat /boot/loader.conf.d/atrium-ab.conf 2>/dev/null || echo MISSING)
AB_STAT=$(cat /var/db/atrium/liveupd/private/ab-state.json 2>/dev/null || true)
echo "P5_TRIAL fa=$FA fm=$FM bf=$BF nb=$NB_EXISTS pend=$PEND_EXISTS boot=[$BOOT_MNT]"
echo "$FILE_HWM"
echo "$NV_HWM"
echo "--- atrium-ab.conf ---"
echo "$AB_CONF"
echo "--- ab-state.json ---"
echo "$AB_STAT"
"""
        b64_p5 = base64.b64encode(p5_sh.encode()).decode()
        p5_out = send_cmd(proc, reader5, f"printf '%s' '{b64_p5}' | b64decode -r > /tmp/p5.sh && sh /tmp/p5.sh", "P5TRIAL", 90)
        (EVIDENCE_DIR / "phase5-trial-verify.log").write_text(p5_out)
        if not any(r[0] == "phase5_failed_trial_rejects_without_hwm_bump" for r in rows):
            if (
                "P5_TRIAL fa=1 fm=tpm-sealed bf=/boot/kernel.A/kernel nb=0 pend=0 boot=[ufs:ro,noatime]" in p5_out
                and "FILE_HWM=2" in p5_out
                and "NV_HWM=2" in p5_out
                and 'kernel="kernel.B"' in p5_out
                and f'vfs.root.mountfrom="tessera:/dev/gpt/{slotb_lbl}"' in p5_out
                and '"last_failed_slot": "A"' in p5_out
            ):
                add_row("phase5_failed_trial_rejects_without_hwm_bump", 0, f"Slot A trial failed health cmd -> nextboot cleared, ab.conf kept Slot B, NV HWM stayed 2")
            else:
                add_row("phase5_failed_trial_rejects_without_hwm_bump", 1, f"Slot A failed-trial state mismatch: {p5_out[-500:]}")
        poweroff_vm(proc)

    # ── Phase 6: Unattended TPM2 fallback rollback to Slot B (even with top-level /boot/boot.policy set to Slot A) ──
    with vm_session(vmm_nvme, EVIDENCE_DIR / "phase6-slot-b-fallback.log") as (proc, reader6):
        _, p_log = reader6.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader6.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p_log)

        p6_sh = r"""set -u
FA=$(sysctl -n kern.tessera.fde_active)
FM=$(sysctl -n kern.tessera.fde_mode)
BF=$(sysctl -n kern.bootfile)
RM=$(mount -p | awk '$2=="/"{print $1":"$3":"$4}')
BOOT_MNT=$(mount -p | awk '$2=="/boot"{print $3":"$4}')
SLB_MARK=$(cat /etc/atrium/slot-b-marker 2>/dev/null || echo MISSING)
FILE_HWM=$(/usr/local/bin/fde-gate-helper hwm-read /boot/fde.hwm 2>&1 || true)
NV_HWM=$(/usr/local/bin/fde-gate-helper nv-read 2>&1 || true)

AT=/tmp/oobe-arca
AS=/var/db/arca-tpm-ab
AK="$AT/sock/arcad.sock"
APID="$AT/logs/arcad.pid"
rm -rf "$AT/sock" "$AT/logs"
mkdir -p "$AT/sock" "$AT/logs"
chmod 0755 "$AT" "$AT/sock"
chmod 0700 "$AT/logs"
: > "$AT/registry"
chmod 0644 "$AT/registry"
env ARCA_DIR="$AS" ARCA_SOCKET="$AK" ARCA_APP_REGISTRY="$AT/registry" \
    ARCA_SIGILLUM_SOCKET=none ARCA_VESTIBULUM_UID=50093 \
    ARCA_TPM_PATH=/dev/tpm0 ARCA_TESSERA_KEYRING=/dev/tesserakeys \
    ARCA_SERVICES="atrium-fde=65071,atrium-liveupd=65073" \
    daemon -p "$APID" -o "$AT/logs/arcad.log" /usr/local/bin/arcad
i=0; while [ $i -lt 40 ] && [ ! -S "$AK" ]; do sleep 0.25; i=$((i+1)); done
chmod 0777 "$AK"
FDE_STAT=$(su -m u_fde -c "ARCA_SOCKET='$AK' /usr/local/bin/atrium-fde status" 2>&1 || true)
kill "$(cat "$APID" 2>/dev/null)" 2>/dev/null || true

DMESG_ERR=$(dmesg | grep -E 'panic:|fatal trap|instruction pointer|witness_' | wc -l | tr -d ' ')
echo "P6_FB fa=$FA fm=$FM bf=$BF root=[$RM] boot=[$BOOT_MNT] mark=[$SLB_MARK] dmesg_err=$DMESG_ERR"
echo "$FILE_HWM"
echo "$NV_HWM"
echo "$FDE_STAT"
grep -E 'arcad: (auto-loaded|machine store)' "$AT/logs/arcad.log" || true
"""
        b64_p6 = base64.b64encode(p6_sh.encode()).decode()
        p6_out = send_cmd(proc, reader6, f"printf '%s' '{b64_p6}' | b64decode -r > /tmp/p6.sh && sh /tmp/p6.sh", "P6FB", 90)
        (EVIDENCE_DIR / "phase6-fallback-verify.log").write_text(p6_out)
        if (
            f"P6_FB fa=1 fm=tpm-sealed bf=/boot/kernel.B/kernel root=[/dev/gpt/{slotb_lbl}:tessera:rw] boot=[ufs:ro,noatime] mark=[SLOT_B_SEALED_AB_OK]" in p6_out
            and "FILE_HWM=2" in p6_out
            and "NV_HWM=2" in p6_out
            and "arca_mk:    present" in p6_out
            and "auto-loaded boot policy /boot/kernel.B/boot-post.policy + manifest /boot/kernel.B/boot.manifest" in p6_out
        ):
            add_row("phase6_unattended_tpm_fallback_to_slot_b", 0, f"unattended TPM2 fallback rolled back to Slot B + arcad auto-loaded Slot B policy (NV HWM=2)")
        else:
            add_row("phase6_unattended_tpm_fallback_to_slot_b", 1, f"Slot B fallback rollback mismatch: {p6_out[-500:]}")

        m_de = re.search(r"dmesg_err=(\d+)", p6_out)
        dmesg_errs = int(m_de.group(1)) if m_de else 999
        p6_rc = poweroff_vm(proc)
        if p6_rc == 0 and dmesg_errs == 0 and p4_rc == 0:
            add_row("phase6_clean_poweroff", 0, "clean ACPI shutdown rc=0, 0 dmesg panics/traps")
        else:
            add_row("phase6_clean_poweroff", 1, f"poweroff p4={p4_rc} p6={p6_rc} dmesg_errs={dmesg_errs}")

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
    leftover_raws = [p.name for p in VM_DIR.glob("inst-tpm-ab-*.raw")]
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
        add_row("disposable_vm_cleanup", 0, "disposable-vm-cleanup.py removed all temp disks and swtpm state")
    else:
        add_row("disposable_vm_cleanup", 1, f"cleanup failed rc={clean.returncode} leftovers={leftover_raws}")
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
