#!/bin/sh
# tessera-fde-tpm-vm-check.sh: End-to-end Tier T UEFI Secure Boot + TPM 2.0
# + PolicyAuthorize/PolicyAuthValue + NV HWM + P5B loader_lua.efi + sealed
# Tessera FDE VM gate under Vaahana x86-sys.
#
# Checks:
#   - prerequisites & host fixtures (OVMF-SB+TPM2, P5B loader, ATRIUM-NODEBUG,
#     RSA PK/KEK/db .auth, P-256 root.toml & A/B boot.manifest, PolicyAuthorize
#     keypair, BootManifest rejecting allow-tunable atrium.fde.*)
#   - prep_fde_tpm_disk: ESP + plain UFS /boot (-n disable) + sealed Tessera /
#   - boot1_sb_enroll: live /dev/efi db->KEK->PK enrollment & EFIVARS persistence
#   - boot2_tier_t_enroll: live OVMF PCR 4/7 + arcad + import-mk + PolicyAuthorize
#     TPM2 seal + NV 0x01800041 HWM init + boot.policy & boot-post.policy signing
#   - boot3_tpm_unattended_cold_boot: unattended TPM2 unlock (no prompt),
#     fde_active=1, fde_mode=tpm-sealed, Tier T probe, /boot ro,noatime
#   - boot3_pcr11_and_arca_mk: live PCR 11 == posture digest, arca_mk present
#   - boot3_liveupd_kexec_refused: atrium-liveupd reboot-ab --kexec refused
#   - boot4_ab_slot_b_no_reseal: A/B update to kernel.B + updated boot.policy
#     boots unattended via TPM2 without resealing TPM, then reverts to Slot A
#     and enrolls Boot PIN
#   - boot5_boot_pin_wrong_then_valid: wrong Boot PIN rejected, valid PIN unlocks
#     with fde_mode=tpm-pin and live PCR 11 matching tpm-sealed posture
#   - boot6_bad_policy_recovery_and_tunable_strip: bad boot.policy falls through
#     TPM to 6x5 recovery key (fde_mode=recovery) & disallowed atrium.fde.*
#     loader.conf tunable is stripped by manifest filter
#   - boot7_hwm_rollback_fail_closed: stale fde.hwm (< TPM NV) halts fail-closed
#   - boot8_tampered_hdr_fail_closed: corrupt fde.hdr+.bak halts before login
#   - disposable_vm_cleanup: temporary disks & swtpm state removed cleanly
#
# Usage:
#   sh scripts/tessera-fde-tpm-vm-check.sh [--skip-build]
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
            printf 'tessera-fde-tpm-vm-check: unknown argument: %s\n' "$1" >&2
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
KERNEL_BIN="${KERNEL_BIN:-$KLP_KERNEL_OBJ/kernel}"
TESSERA_KO="${TESSERA_KO:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-tessera/kmod/tessera_fs.ko}"
if [ -z "${ATRIUM_KSIG_KO:-}" ]; then
    if [ -f "$KLP_OBJ_ROOT/atrium_ksig.ko" ]; then
        ATRIUM_KSIG_KO="$KLP_OBJ_ROOT/atrium_ksig.ko"
    else
        ATRIUM_KSIG_KO="$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko"
    fi
fi
LOADER_LUA_EFI="${LOADER_LUA_EFI:-/tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/stand/efi/loader_lua/loader_lua.efi}"
MKFS_TESSERA="${MKFS_TESSERA:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera}"
TESSERA_FSCK="${TESSERA_FSCK:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck}"
ATRIUM_TPM_BIN="${ATRIUM_TPM_BIN:-$ROOT/arca/atrium-tpm/target/$RUST_TARGET/release/atrium-tpm}"
ARCAD_BIN="${ARCAD_BIN:-$ROOT/arca/arcad/target/$RUST_TARGET/release/arcad}"
ATRIUM_FDE_BIN="${ATRIUM_FDE_BIN:-$ROOT/atrium-fde/target/$RUST_TARGET/release/atrium-fde}"
ATRIUM_FDE_HOST="${ATRIUM_FDE_HOST:-$ROOT/atrium-fde/target/release/atrium-fde}"
ATRIUM_LIVEUPD_BIN="${ATRIUM_LIVEUPD_BIN:-$ROOT/atrium-liveupd/target/$RUST_TARGET/release/atrium-liveupd}"
LLVM_NM="${LLVM_NM:-/opt/homebrew/opt/llvm/bin/llvm-nm}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot-amd64}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/tessera-fde-amd64-tpm-gate}"

gate_begin tessera-fde-tpm-vm-check 14

[ -x "$VAAHANA_BIN" ] || gate_abort "vaahana missing: $VAAHANA_BIN"
"$VAAHANA_BIN" x86-sys --help 2>&1 | grep -q -- '--efivars' \
    || gate_abort "vaahana x86-sys missing --efivars support: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI_SB" ] || gate_abort "OVMF-SB firmware missing: $VAAHANA_UEFI_SB"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] || gate_abort "KERNEL_BIN missing: $KERNEL_BIN"
[ -f "$TESSERA_KO" ] || gate_abort "TESSERA_KO missing: $TESSERA_KO"
[ -f "$ATRIUM_KSIG_KO" ] || gate_abort "ATRIUM_KSIG_KO missing: $ATRIUM_KSIG_KO"
[ -f "$LOADER_LUA_EFI" ] || gate_abort "LOADER_LUA_EFI missing: $LOADER_LUA_EFI"
[ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing: $LLVM_STRIP"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"
command -v cc >/dev/null 2>&1 || gate_abort "host cc missing"
file "$LOADER_LUA_EFI" | grep -q 'PE32+.*x86-64' \
    || gate_abort "LOADER_LUA_EFI is not PE32+ x86-64: $LOADER_LUA_EFI"

if [ -x "$LLVM_NM" ] && [ -f "${LOADER_LUA_EFI%.efi}.sym.full" ]; then
    "$LLVM_NM" "${LOADER_LUA_EFI%.efi}.sym.full" 2>/dev/null | grep -q 'atrium_fde_unlock' \
        || gate_abort "amd64 loader_lua is missing atrium_fde_unlock"
    "$LLVM_NM" "${LOADER_LUA_EFI%.efi}.sym.full" 2>/dev/null | grep -q 'atrium_fde_tpm_unseal_slot' \
        || gate_abort "amd64 loader_lua is missing atrium_fde_tpm_unseal_slot"
fi

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/arca/atrium-tpm" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-tpm) \
        || gate_abort "cross-build atrium-tpm ($RUST_TARGET) failed"
    (cd "$ROOT/arca/arcad" && cargo build --offline --release --target "$RUST_TARGET" --bin arcad) \
        || gate_abort "cross-build arcad ($RUST_TARGET) failed"
    (cd "$ROOT/atrium-fde" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-fde && cargo build --offline --release --bin atrium-fde) \
        || gate_abort "build atrium-fde failed"
    (cd "$ROOT/atrium-liveupd" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-liveupd) \
        || gate_abort "cross-build atrium-liveupd ($RUST_TARGET) failed"
    if [ ! -x "$MKFS_TESSERA" ] || [ ! -x "$TESSERA_FSCK" ]; then
        TESSERA_CORE_LIB="${TESSERA_CORE_LIB:-$ROOT/atrium-tessera/core/build-cross-rs-amd64}"
        (cd "$ROOT/atrium-tessera/rs" && TESSERA_CORE_LIB="$TESSERA_CORE_LIB" cargo build --offline --release --target "$RUST_TARGET" -p tessera-tools --bin mkfs-tessera --bin tessera-fsck) \
            || gate_abort "cross-build tessera-tools ($RUST_TARGET) failed"
    fi
fi

for b in "$MKFS_TESSERA" "$TESSERA_FSCK" "$ATRIUM_TPM_BIN" "$ARCAD_BIN" "$ATRIUM_FDE_BIN" "$ATRIUM_FDE_HOST" "$ATRIUM_LIVEUPD_BIN"; do
    [ -x "$b" ] || gate_abort "binary missing: $b"
done
ok "prerequisites (vaahana --efivars --tpm-state, OVMF-SB+TPM2, ATRIUM-NODEBUG, P5B loader_lua.efi, FDE/TPM binaries)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR/work/bootstage"
RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
PREP_RAW_NAME="fde-tpm-prep-${RUN_ID}.raw"
TARGET_RAW_NAME="fde-tpm-target-${RUN_ID}.raw"
TAMPER_RAW_NAME="fde-tpm-tamper-${RUN_ID}.raw"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" \
        "$VM_DIR" "$PREP_RAW_NAME" "$TARGET_RAW_NAME" "$TAMPER_RAW_NAME" >/dev/null 2>&1 || true
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$FBSD_SRC" "$VAAHANA_BIN" "$VAAHANA_UEFI_SB" "$BASE_RAW" \
    "$KERNEL_BIN" "$TESSERA_KO" "$ATRIUM_KSIG_KO" "$LOADER_LUA_EFI" \
    "$MKFS_TESSERA" "$TESSERA_FSCK" "$ATRIUM_TPM_BIN" "$ARCAD_BIN" \
    "$ATRIUM_FDE_BIN" "$ATRIUM_FDE_HOST" "$ATRIUM_LIVEUPD_BIN" "$LLVM_STRIP" \
    "$CLANG" "$USER_SYSROOT" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$RESULTS_FILE" \
    "$PREP_RAW_NAME" "$TARGET_RAW_NAME" "$TAMPER_RAW_NAME" <<'PY' || py_rc=$?
import base64
import datetime
import fcntl
import hashlib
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
    MKFS_TESSERA_S, TESSERA_FSCK_S, ATRIUM_TPM_S, ARCAD_S,
    ATRIUM_FDE_BIN_S, ATRIUM_FDE_HOST_S, ATRIUM_LIVEUPD_S, LLVM_STRIP,
    CLANG, USER_SYSROOT, LOCK_PATH, EVIDENCE_DIR_S, RESULTS_FILE_S,
    PREP_RAW_NAME, TARGET_RAW_NAME, TAMPER_RAW_NAME,
) = sys.argv[1:26]

ROOT = Path(ROOT_S)
SRC = Path(SRC_S)
BASE_RAW = Path(BASE_RAW_S)
VM_DIR = BASE_RAW.parent
KERNEL_BIN = Path(KERNEL_BIN_S)
TESSERA_KO = Path(TESSERA_KO_S)
ATRIUM_KSIG_KO = Path(ATRIUM_KSIG_KO_S)
LOADER_LUA_EFI = Path(LOADER_LUA_EFI_S)
MKFS_TESSERA = Path(MKFS_TESSERA_S)
TESSERA_FSCK = Path(TESSERA_FSCK_S)
ATRIUM_TPM_BIN = Path(ATRIUM_TPM_S)
ARCAD_BIN = Path(ARCAD_S)
ATRIUM_FDE_BIN = Path(ATRIUM_FDE_BIN_S)
ATRIUM_FDE_HOST = Path(ATRIUM_FDE_HOST_S)
ATRIUM_LIVEUPD_BIN = Path(ATRIUM_LIVEUPD_S)
EVIDENCE_DIR = Path(EVIDENCE_DIR_S)
RESULTS_FILE = Path(RESULTS_FILE_S)
WORK = EVIDENCE_DIR / "work"
BOOTSTAGE = WORK / "bootstage"

PREP_RAW = VM_DIR / PREP_RAW_NAME
TARGET_RAW = VM_DIR / TARGET_RAW_NAME
TAMPER_RAW = VM_DIR / TAMPER_RAW_NAME
STAGE_TAR = Path(tempfile.gettempdir()) / f"fde-tpm-stage-{os.getpid()}.tar"
EFIVARS_FD = EVIDENCE_DIR / "efivars-fde-tpm.fd"
TPM_STATE_DIR = WORK / "swtpm-state"

KEY_ID_HEX = "55555555555555555555555555555555"
VOL_UUID_HEX = "66666666666666666666666666666666"
FDE_SUITE = os.environ.get("FDE_SUITE", "xchacha")
PASSPHRASE = "tier-t-bootstrap-passphrase"
PIN_WRONG = "000000"
PIN_VALID = "842913"

rows = []

def add_row(name, rc, summary):
    clean = " ".join(str(summary).replace("\t", " ").split())
    rows.append((name, rc, clean))

def run_host(cmd, cwd=None, env=None, pass_fds=()):
    res = subprocess.run(cmd, cwd=cwd, env=env, text=True, capture_output=True, pass_fds=pass_fds)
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

# ---------------------------------------------------------------------------
# Host fixtures: RSA-2048 PK/KEK/db .auth + uefisign BOOTX64.EFI + root.toml
# + A/B boot.manifests + fde.{hdr,hwm} + cross-built fde-gate-helper
# ---------------------------------------------------------------------------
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

pk_key, pk_pem, pk_der = gen_rsa_cert("PK", "Atrium FDE PK")
kek_key, kek_pem, kek_der = gen_rsa_cert("KEK", "Atrium FDE KEK")
db_key, db_pem, db_der = gen_rsa_cert("db", "Atrium FDE db")

bundles_dir = WORK / "bundles"
bundles_dir.mkdir(parents=True)
pk_esl = build_x509_esl(pk_der.read_bytes())
kek_esl = build_x509_esl(kek_der.read_bytes())
db_esl = build_x509_esl(db_der.read_bytes())
(bundles_dir / "db.auth").write_bytes(build_auth_var_v2("db", EFI_IMAGE_SECURITY_DATABASE_GUID, db_esl, kek_pem, kek_key))
(bundles_dir / "KEK.auth").write_bytes(build_auth_var_v2("KEK", EFI_GLOBAL_VARIABLE_GUID, kek_esl, pk_pem, pk_key))
(bundles_dir / "PK.auth").write_bytes(build_auth_var_v2("PK", EFI_GLOBAL_VARIABLE_GUID, pk_esl, pk_pem, pk_key))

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
loader_unsigned_efi = WORK / "loader_lua.unsigned.efi"
shutil.copy2(LOADER_LUA_EFI, loader_unsigned_efi)
run_host([
    str(uefisign_bin),
    "-c", str(db_pem),
    "-k", str(db_key),
    "-o", str(loader_signed_efi),
    "-v", str(loader_unsigned_efi),
])
run_host([str(uefisign_bin), "-V", str(loader_signed_efi)])

# P-256 boot.manifest keypair + Opifex root.toml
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

k_sha = hashlib.sha256(KERNEL_BIN.read_bytes()).hexdigest()
t_sha = hashlib.sha256(TESSERA_KO.read_bytes()).hexdigest()
s_sha = hashlib.sha256(ATRIUM_KSIG_KO.read_bytes()).hexdigest()

def write_signed_manifest(slot_tag: str, release_str: str, kernel_dir: str):
    files = sorted([
        (f"/boot/{kernel_dir}/kernel", k_sha),
        (f"/boot/{kernel_dir}/tessera_fs.ko", t_sha),
        (f"/boot/{kernel_dir}/atrium_ksig.ko", s_sha),
    ], key=lambda x: x[0])
    m_lines = ["atrium-boot-manifest/1", f"release {release_str}"]
    for p, h in files:
        m_lines.append(f"file {p} {h}")
    for t in allowed_tunables:
        m_lines.append(f"allow-tunable {t}")
    mp = WORK / f"boot.manifest.{slot_tag}"
    mp.write_bytes(("\n".join(m_lines) + "\n").encode("utf-8"))
    sig = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(mp)])
    sp = WORK / f"boot.manifest.{slot_tag}.sig"
    sp.write_text(f"{boot_key_id} {base64.b64encode(sig).decode('ascii')}\n")
    return mp, sp

man_a, sig_a = write_signed_manifest("A", "16.0-atrium-fde-slot-a", "kernel")
man_b, sig_b = write_signed_manifest("B", "16.0-atrium-fde-slot-b", "kernel.B")

# Host fde-gate-helper + cross-built amd64 fde-gate-helper (TPM PolicyAuthorize signer & PCR 11 verifier)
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

use atrium_fde::ArcaFdeClient;
use atrium_tpm::boot::{hex_encode, pcr11_posture_digest, pcr_selection_with_pcr11};
use atrium_tpm::crypto::{ct_eq, verifying_key_to_point};
use atrium_tpm::fde::{sign_fde_boot_policies, FDE_POLICY_REF};
use atrium_tpm::{BootManifest, BootPolicy, DevTpm, TpmClient};
use p256::ecdsa::{SigningKey, VerifyingKey};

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
        Some("check-manifest-reject") => {
            let bad = "atrium-boot-manifest/1\\nrelease bad-test\\nallow-tunable atrium.fde.disable\\n";
            match BootManifest::parse(bad) {
                Ok(_) => {
                    eprintln!("ERROR: BootManifest unexpectedly accepted atrium.fde.disable");
                    ExitCode::FAILURE
                }
                Err(e) => {
                    println!("manifest_rejected_atrium_fde_tunable: {e}");
                    ExitCode::SUCCESS
                }
            }
        }
        Some("pcr") => {
            let expected_mode = args.get(2).map(String::as_str);
            let dev = DevTpm::open_default().expect("open /dev/tpm0");
            let mut client = TpmClient::new(dev);
            let sel = pcr_selection_with_pcr11(true, true).expect("sel");
            let res = client.pcr_read(&sel).expect("pcr_read");
            assert_eq!(res.digests.len(), 4);
            println!("PCR4={}", hex_encode(&res.digests[0]));
            println!("PCR7={}", hex_encode(&res.digests[1]));
            println!("PCR9={}", hex_encode(&res.digests[2]));
            println!("PCR11={}", hex_encode(&res.digests[3]));
            if let Some(mode) = expected_mode {
                let exp = pcr11_posture_digest(mode);
                let ok = ct_eq(&res.digests[3], &exp);
                println!("PCR11_EXPECTED={}", hex_encode(&exp));
                println!("PCR11_MATCH={}", if ok { 1 } else { 0 });
                if !ok {
                    return ExitCode::FAILURE;
                }
            }
            ExitCode::SUCCESS
        }
        Some("import-mk") => {
            let mut c = ArcaFdeClient::connect_default().expect("connect arcad");
            let imported = c.import_once().expect("FDE_IMPORT");
            println!("IMPORTED_FIRST={imported}");
            ExitCode::SUCCESS
        }
        Some("sign-policies") => {
            let sk_raw = decode_32(&args[2]);
            let sk = SigningKey::from_slice(&sk_raw).expect("sk");
            let m_txt = fs::read_to_string(&args[3]).expect("read manifest");
            let manifest = BootManifest::parse(&m_txt).expect("parse manifest");
            let pcr4 = decode_32(&args[4]);
            let pcr7 = if args[5] == "none" { None } else { Some(decode_32(&args[5])) };
            let mode = &args[6];
            let out_dir = Path::new(&args[7]);
            let bad_flag = args.get(8).map(String::as_str) == Some("--bad-pcr");
            let use_pcr4 = if bad_flag { [0xDEu8; 32] } else { pcr4 };
            let (pre, post) = sign_fde_boot_policies(
                &sk, &manifest, &use_pcr4, pcr7.as_ref(), mode, FDE_POLICY_REF
            ).expect("sign policies");
            let pre_b = pre.encode().expect("enc pre");
            let post_b = post.encode().expect("enc post");
            fs::write(out_dir.join("boot.policy"), &pre_b).expect("w pre");
            fs::write(out_dir.join("boot.policy.bak"), &pre_b).expect("w pre bak");
            fs::write(out_dir.join("boot-post.policy"), &post_b).expect("w post");
            fs::write(out_dir.join("boot-post.policy.bak"), &post_b).expect("w post bak");
            let pt = verifying_key_to_point(sk.verifying_key()).expect("pt");
            let mut sec1 = [0u8; 65];
            sec1[0] = 0x04;
            sec1[1..33].copy_from_slice(&pt.x);
            sec1[33..65].copy_from_slice(&pt.y);
            println!("SIGNER_SEC1={}", hex_encode(&sec1));
            ExitCode::SUCCESS
        }
        Some("verify-post-policy") => {
            let pol_bytes = fs::read(&args[2]).expect("read policy");
            let pol = BootPolicy::decode(&pol_bytes).expect("decode policy");
            let m_txt = fs::read_to_string(&args[3]).expect("read manifest");
            let manifest = BootManifest::parse(&m_txt).expect("parse manifest");
            let vk_bytes = decode_hex(&args[4]);
            let vk = VerifyingKey::from_sec1_bytes(&vk_bytes).expect("vk sec1");
            let pcr4 = decode_32(&args[5]);
            let pcr7 = decode_32(&args[6]);
            let pcr9 = decode_32(&args[7]);
            let pcr11 = decode_32(&args[8]);
            assert!(ct_eq(&pcr9, &manifest.expected_pcr9()), "live PCR9 != expected_pcr9");
            pol.verify_for_manifest_with_pcr11(&manifest, &[vk], &pcr4, Some(&pcr7), Some(&pcr11))
                .expect("post-policy verify against live PCR4/7/9/11");
            println!("POST_POLICY_VERIFIED=1");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("unknown helper subcommand");
            ExitCode::from(2)
        }
    }
}
""")
run_host(["cargo", "build", "--offline", "--release"], cwd=helper_dir)
helper_host = helper_dir / "target/release/fde-gate-helper"
run_host([str(helper_host), "check-manifest-reject"])

run_host(["cargo", "build", "--offline", "--release", "--target", "x86_64-unknown-freebsd"], cwd=helper_dir)
helper_guest = WORK / "fde-gate-helper"
shutil.copy2(helper_dir / "target/x86_64-unknown-freebsd/release/fde-gate-helper", helper_guest)
run_host([LLVM_STRIP, "--strip-debug", str(helper_guest)])

# Strip large debug sections from staged FreeBSD binaries so guest extraction is fast
stripped_bins = {}
for name, src_bin in (
    ("mkfs-tessera", MKFS_TESSERA),
    ("tessera-fsck", TESSERA_FSCK),
    ("atrium-tpm", ATRIUM_TPM_BIN),
    ("arcad", ARCAD_BIN),
    ("atrium-fde", ATRIUM_FDE_BIN),
    ("atrium-liveupd", ATRIUM_LIVEUPD_BIN),
):
    dst = WORK / f"{name}.stripped"
    shutil.copy2(src_bin, dst)
    run_host([LLVM_STRIP, "--strip-debug", str(dst)])
    stripped_bins[name] = dst

# Use boot_priv.pem scalar for TPM PolicyAuthorize so root.toml's "boot" key authorizes
# both boot.manifest and arcad's /boot/boot-post.policy (ATRMBPL2).
ec_sec1_der = subprocess.check_output(
    ["openssl", "ec", "-in", str(boot_priv), "-outform", "DER"],
    stderr=subprocess.DEVNULL,
)
assert ec_sec1_der[5:7] == b"\x04\x20", f"unexpected ECPrivateKey DER header: {ec_sec1_der[:10].hex()}"
tpm_signer_sk = ec_sec1_der[7:39]
tpm_signer_hex = tpm_signer_sk.hex()
sign_info = run_host([
    str(helper_host), "sign-policies", tpm_signer_hex, str(man_a),
    "00" * 32, "none", "tpm-sealed", str(WORK)
])
signer_sec1_hex = re.search(r"SIGNER_SEC1=([0-9a-f]+)", sign_info.stdout).group(1)
assert signer_sec1_hex == sec1_uncomp.hex(), "boot_priv scalar pubkey mismatch"

# Initial Passphrase + Recovery fde.{hdr,hwm} and volume key via host atrium-fde init-hdr
rec_file = WORK / "recovery.txt"
vk_file = WORK / "volkey.bin"
r_fd, w_fd = os.pipe()
os.write(w_fd, (PASSPHRASE + "\n").encode())
os.close(w_fd)
try:
    run_host([
        str(ATRIUM_FDE_HOST), "init-hdr",
        "--boot-dir", str(BOOTSTAGE),
        "--key-id-hex", KEY_ID_HEX,
        "--vol-uuid-hex", VOL_UUID_HEX,
        "--vol-role", "root",
        "--vol-label", "atrium-fderoot",
        "--suite", FDE_SUITE,
        "--passphrase-fd", str(r_fd),
        "--argon2-mem-kib", "16384",
        "--argon2-time", "1",
        "--recovery-out", str(rec_file),
        "--vol-key-out", str(vk_file),
    ], pass_fds=(r_fd,))
finally:
    os.close(r_fd)
RECOVERY_CODE = rec_file.read_text().strip()

# Cross-build real tessera-keyload for x86_64 FreeBSD
keyload_bin = WORK / "tessera-keyload"
run_host([
    CLANG,
    "--target=x86_64-unknown-freebsd16.0",
    f"--sysroot={USER_SYSROOT}",
    "-fuse-ld=/opt/homebrew/opt/lld/bin/ld.lld",
    "-O2",
    f"-I{ROOT / 'atrium-tessera/core/include'}",
    str(ROOT / "atrium-tessera/kmod/tessera-keyload.c"),
    "-o", str(keyload_bin),
])

add_row("host_fixtures", 0, f"OVMF SB bundles, signed BOOTX64.EFI, Slot A/B manifests, fde-gate-helper, initial fde.hdr/hwm, atrium.fde.* allowlist rejected")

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

    def snapshot(self):
        with self.cond:
            return bytes(self.buf).decode(errors="replace")

    def pos(self):
        with self.cond:
            return len(self.buf)

def dual_re(text: str) -> bytes:
    """Match literal `text` on either single console or OVMF dual comconsole+efi (doubled chars)."""
    return b"".join(re.escape(bytes([b])) + b"{1,2}" for b in text.encode("ascii"))

def send_cmd(proc, reader, cmd, marker, timeout_s=300):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i + 16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

with tarfile.open(STAGE_TAR, "w") as tf:
    tf.add(KERNEL_BIN, arcname="kernel")
    tf.add(TESSERA_KO, arcname="tessera_fs.ko")
    tf.add(ATRIUM_KSIG_KO, arcname="atrium_ksig.ko")
    tf.add(loader_signed_efi, arcname="loader_lua.signed.efi")
    for name, path in stripped_bins.items():
        tf.add(path, arcname=name)
    tf.add(helper_guest, arcname="fde-gate-helper")
    tf.add(keyload_bin, arcname="tessera-keyload")
    tf.add(WORK / "root.toml", arcname="root.toml")
    tf.add(WORK / "boot_keys_tunable.txt", arcname="boot_keys_tunable.txt")
    tf.add(man_a, arcname="boot.manifest.A")
    tf.add(sig_a, arcname="boot.manifest.A.sig")
    tf.add(man_b, arcname="boot.manifest.B")
    tf.add(sig_b, arcname="boot.manifest.B.sig")
    tf.add(BOOTSTAGE / "fde.hdr", arcname="fde.hdr")
    tf.add(BOOTSTAGE / "fde.hdr.bak", arcname="fde.hdr.bak")
    tf.add(BOOTSTAGE / "fde.hwm", arcname="fde.hwm")
    tf.add(BOOTSTAGE / "fde.hwm.bak", arcname="fde.hwm.bak")
    tf.add(vk_file, arcname="volkey.bin")
    tf.add(bundles_dir / "db.auth", arcname="bundles/db.auth")
    tf.add(bundles_dir / "KEK.auth", arcname="bundles/KEK.auth")
    tf.add(bundles_dir / "PK.auth", arcname="bundles/PK.auth")

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
try:
    subprocess.run(["cp", "-c", str(BASE_RAW), str(PREP_RAW)], check=True)
    subprocess.run(["truncate", "-s", "4G", str(TARGET_RAW)], check=True)
    subprocess.run(["truncate", "-s", "320M", str(TAMPER_RAW)], check=True)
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

    # Prep phase: boot PREP_RAW with new kernel + build TARGET_RAW & TAMPER_RAW
    vmm_prep = x86_common + [
        "--disk", str(PREP_RAW),
        "--disk", str(TARGET_RAW),
        "--disk", str(TAMPER_RAW),
        "--disk", f"{STAGE_TAR},ro",
    ]
    with open(EVIDENCE_DIR / "prep-boot1-serial.log", "wb") as logf1:
        proc = subprocess.Popen(vmm_prep, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1)
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p0)

        stagek_sh = r"""set -u
D=/var/tmp/fdestage
mkdir -p "$D" /boot/kernel.atrium
tar xf /dev/vtbd3 -C "$D"
cp "$D/kernel" /boot/kernel.atrium/kernel
cp "$D/tessera_fs.ko" /boot/kernel.atrium/tessera_fs.ko
chmod 555 /boot/kernel.atrium/kernel /boot/kernel.atrium/tessera_fs.ko
nextboot -k kernel.atrium
sync
"""
        b64k = base64.b64encode(stagek_sh.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64k}' | b64decode -r > /var/tmp/stagek.sh && sh /var/tmp/stagek.sh", "WSTGK", 120)
        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=180)
        proc = None

    with open(EVIDENCE_DIR / "prep-boot2-serial.log", "wb") as logf1b:
        proc = subprocess.Popen(vmm_prep, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1b)
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p0)

        prep_sh = f"""set -u
D=/var/tmp/fdestage
mkdir -p /mnt/esp /mnt/traw /mnt/tamp
chmod 755 "$D/mkfs-tessera" "$D/tessera-fsck" "$D/atrium-tpm" "$D/arcad" "$D/atrium-fde" "$D/atrium-liveupd" "$D/fde-gate-helper" "$D/tessera-keyload"
kldstat -q -n tessera_fs || kldload "$D/tessera_fs.ko"

# 1. TARGET_RAW (/dev/vtbd1): ESP + plain UFS /boot + sealed Tessera /
gpart destroy -F vtbd1 >/dev/null 2>&1 || true
gpart create -s gpt vtbd1
gpart add -t efi -s 64M -a 1m vtbd1
gpart add -t freebsd-ufs -l atrium-boot -s 256M -a 1m vtbd1
gpart add -t freebsd-ufs -l atrium-fderoot -a 1m vtbd1

newfs_msdos -F 32 -c 1 /dev/vtbd1p1 >/dev/null 2>&1
mount -t msdosfs /dev/vtbd1p1 /mnt/esp
mkdir -p /mnt/esp/EFI/BOOT /mnt/esp/efi/freebsd
cp "$D/loader_lua.signed.efi" /mnt/esp/EFI/BOOT/BOOTX64.EFI
printf 'currdev="disk0p2:"\\n' > /mnt/esp/efi/freebsd/loader.env
umount /mnt/esp

/sbin/newfs /dev/vtbd1p2 >/dev/null 2>&1
/sbin/tunefs -n disable /dev/vtbd1p2 >/dev/null 2>&1
if /sbin/tunefs -p /dev/vtbd1p2 2>&1 | grep -qiE 'soft updates:.*enabled|soft updates journaling:.*enabled|gjournal.*enabled'; then SU_FLAG=1; else SU_FLAG=0; fi

P3MIB=$(( $(diskinfo /dev/vtbd1p3 | awk '{{print $3}}') / 1048576 ))
"$D/mkfs-tessera" --create -s "$P3MIB" --sealed --key-groups --suite {FDE_SUITE} \\
    --key-id {KEY_ID_HEX} --uuid {VOL_UUID_HEX} --key-fd 3 /dev/vtbd1p3 3< "$D/volkey.bin"
MK_RC=$?
"$D/tessera-fsck" --key-fd 3 /dev/vtbd1p3 3< "$D/volkey.bin" >/tmp/mkfsck.log 2>&1
MK_FSCK_RC=$?

"$D/tessera-keyload" load "$D/volkey.bin" {KEY_ID_HEX} {VOL_UUID_HEX} >/dev/null
mount -t tessera /dev/vtbd1p3 /mnt/traw
MNT_RC=$?
for dir in bin sbin lib libexec rescue etc; do
    tar -C / -cpf - "$dir" | tar -xpf - -C /mnt/traw
done
mkdir -p /mnt/traw/boot /mnt/traw/root /mnt/traw/usr /mnt/traw/dev /mnt/traw/proc /mnt/traw/tmp /mnt/traw/mnt /mnt/traw/var /mnt/traw/var/tmp/sb-bundles /mnt/traw/var/tmp/slot-a-save /mnt/traw/var/tmp/slot-b-save /mnt/traw/usr/local/bin /mnt/traw/var/db/arca /mnt/traw/var/run/atrium /mnt/traw/atrium/sockets/arca /mnt/traw/etc/atrium/opifex
chmod 700 /mnt/traw/root /mnt/traw/var/db/arca
tar -C /usr -cpf - --exclude 'obj' --exclude 'src' --exclude 'tests' --exclude 'lib/debug' --exclude 'local/lib/debug' bin sbin lib libexec libdata share/misc | tar -xpf - -C /mnt/traw/usr
mtree -deU -f /etc/mtree/BSD.var.dist -p /mnt/traw/var >/dev/null 2>&1 || true
chmod 1777 /mnt/traw/tmp /mnt/traw/var/tmp

# Service users (non-zero UIDs required by arcad ARCA_SERVICES)
chroot /mnt/traw pw useradd u_fde -u 65071 -d /nonexistent -s /usr/sbin/nologin >/dev/null 2>&1 || true
chroot /mnt/traw pw useradd u_oobe -u 65072 -d /nonexistent -s /usr/sbin/nologin >/dev/null 2>&1 || true
chroot /mnt/traw pw useradd u_liveupd -u 65073 -d /nonexistent -s /usr/sbin/nologin >/dev/null 2>&1 || true

mount -t ufs -o rw,sync,noatime /dev/vtbd1p2 /mnt/traw/boot
ln -sfn . /mnt/traw/boot/boot
mkdir -p /mnt/traw/boot/kernel /mnt/traw/boot/kernel.B /mnt/traw/boot/modules /mnt/traw/boot/loader.conf.d
for kdir in /mnt/traw/boot/kernel /mnt/traw/boot/kernel.B; do
    cp "$D/kernel" "$kdir/kernel"
    cp "$D/tessera_fs.ko" "$kdir/tessera_fs.ko"
    cp "$D/atrium_ksig.ko" "$kdir/atrium_ksig.ko"
    chmod 555 "$kdir/kernel" "$kdir/tessera_fs.ko" "$kdir/atrium_ksig.ko"
    /usr/sbin/kldxref "$kdir"
done
cp -a /boot/lua /mnt/traw/boot/lua
cp -a /boot/defaults /mnt/traw/boot/defaults
[ -f /boot/device.hints ] && cp -a /boot/device.hints /mnt/traw/boot/device.hints || true

install -m 0644 "$D/root.toml" /mnt/traw/etc/atrium/opifex/root.toml
install -m 0644 "$D/root.toml" /mnt/traw/boot/root.toml
install -m 0644 "$D/boot.manifest.A" /mnt/traw/boot/boot.manifest
install -m 0644 "$D/boot.manifest.A.sig" /mnt/traw/boot/boot.manifest.sig
install -m 0644 "$D/boot.manifest.A" /mnt/traw/boot/kernel/boot.manifest
install -m 0644 "$D/boot.manifest.A.sig" /mnt/traw/boot/kernel/boot.manifest.sig
install -m 0644 "$D/boot.manifest.B" /mnt/traw/boot/kernel.B/boot.manifest
install -m 0644 "$D/boot.manifest.B.sig" /mnt/traw/boot/kernel.B/boot.manifest.sig
install -m 0644 "$D/boot.manifest.A" /mnt/traw/var/tmp/slot-a-save/boot.manifest
install -m 0644 "$D/boot.manifest.A.sig" /mnt/traw/var/tmp/slot-a-save/boot.manifest.sig
install -m 0644 "$D/boot.manifest.B" /mnt/traw/var/tmp/slot-b-save/boot.manifest
install -m 0644 "$D/boot.manifest.B.sig" /mnt/traw/var/tmp/slot-b-save/boot.manifest.sig

install -m 0600 "$D/fde.hdr" /mnt/traw/boot/fde.hdr
install -m 0600 "$D/fde.hdr.bak" /mnt/traw/boot/fde.hdr.bak
install -m 0600 "$D/fde.hwm" /mnt/traw/boot/fde.hwm
install -m 0600 "$D/fde.hwm.bak" /mnt/traw/boot/fde.hwm.bak

for b in atrium-tpm arcad atrium-fde atrium-liveupd tessera-fsck fde-gate-helper; do
    install -m 0755 "$D/$b" "/mnt/traw/usr/local/bin/$b"
done
install -m 0644 "$D/bundles/db.auth" /mnt/traw/var/tmp/sb-bundles/db.auth
install -m 0644 "$D/bundles/KEK.auth" /mnt/traw/var/tmp/sb-bundles/KEK.auth
install -m 0644 "$D/bundles/PK.auth" /mnt/traw/var/tmp/sb-bundles/PK.auth

KVAL=$(tr -d '\\r\\n' < "$D/boot_keys_tunable.txt")
cat > /mnt/traw/boot/loader.conf <<EOF
kernel="kernel"
module_path="/boot/kernel;/boot/modules"
console="comconsole,efi"
tessera_fs_load="YES"
atrium_ksig_load="YES"
atrium_fde_root_required="YES"
kern.klp.boot_keys="${{KVAL}}"
kern.kld.require_sig="1"
vfs.root.mountfrom="tessera:/dev/gpt/atrium-fderoot"
vfs.root.mountfrom.options="rw"
kern.sched.name="Laminar"
autoboot_delay="1"
EOF

cat > /mnt/traw/etc/fstab <<'EOF'
/dev/gpt/atrium-fderoot	/	tessera	rw	0	0
/dev/gpt/atrium-boot	/boot	ufs	ro,noatime	0	2
EOF

cat > /mnt/traw/etc/rc.conf <<'EOF'
hostname="atrium-fde-tpm"
dumpdev="NO"
fsck_y_enable="YES"
background_fsck="NO"
entropy_boot_file="NO"
growfs_enable="NO"
sendmail_enable="NONE"
sendmail_submit_enable="NO"
sendmail_outbound_enable="NO"
sendmail_msp_queue_enable="NO"
cron_enable="NO"
EOF

sed -i.bak -e 's#^root:[^:]*:#root::#' /mnt/traw/etc/master.passwd && rm -f /mnt/traw/etc/master.passwd.bak
pwd_mkdb -d /mnt/traw/etc -p /mnt/traw/etc/master.passwd

# Check signed binaries against TAMPER_RAW setup BEFORE unmounting
sync
umount /mnt/traw/boot

# 2. TAMPER_RAW (/dev/vtbd2): ESP + plain UFS /boot with corrupt fde.hdr + .bak
gpart destroy -F vtbd2 >/dev/null 2>&1 || true
gpart create -s gpt vtbd2
gpart add -t efi -s 64M -a 1m vtbd2
gpart add -t freebsd-ufs -l atrium-fdetamper -a 1m vtbd2
newfs_msdos -F 32 -c 1 /dev/vtbd2p1 >/dev/null 2>&1
mount -t msdosfs /dev/vtbd2p1 /mnt/esp
mkdir -p /mnt/esp/EFI/BOOT /mnt/esp/efi/freebsd
cp "$D/loader_lua.signed.efi" /mnt/esp/EFI/BOOT/BOOTX64.EFI
printf 'currdev="disk0p2:"\\n' > /mnt/esp/efi/freebsd/loader.env
umount /mnt/esp

/sbin/newfs /dev/vtbd2p2 >/dev/null 2>&1
/sbin/tunefs -n disable /dev/vtbd2p2 >/dev/null 2>&1
mount -t ufs -o rw,sync,noatime /dev/vtbd2p2 /mnt/tamp
ln -sfn . /mnt/tamp/boot
mkdir -p /mnt/tamp/kernel /mnt/tamp/defaults
cp "$D/root.toml" /mnt/tamp/root.toml
cp "$D/boot.manifest.A" /mnt/tamp/boot.manifest
cp "$D/boot.manifest.A.sig" /mnt/tamp/boot.manifest.sig
cp "$D/kernel" /mnt/tamp/kernel/kernel
cp -a /boot/lua /mnt/tamp/lua
cp -a /boot/defaults /mnt/tamp/defaults
install -m 0600 "$D/fde.hdr" /mnt/tamp/fde.hdr
install -m 0600 "$D/fde.hdr.bak" /mnt/tamp/fde.hdr.bak
dd if=/dev/zero of=/mnt/tamp/fde.hdr bs=512 count=1 conv=notrunc 2>/dev/null
dd if=/dev/zero of=/mnt/tamp/fde.hdr.bak bs=512 count=1 conv=notrunc 2>/dev/null
cat > /mnt/tamp/loader.conf <<EOF
kernel="kernel"
console="comconsole,efi"
kern.klp.boot_keys="${{KVAL}}"
EOF
sync
umount /mnt/tamp

sync
umount /mnt/traw
"$D/tessera-fsck" --key-fd 3 /dev/vtbd1p3 3< "$D/volkey.bin" >/tmp/fsck.log 2>&1
FSCK_RC=$?
if [ "$MK_FSCK_RC" -ne 0 ] || [ "$FSCK_RC" -ne 0 ]; then
    echo "--- MK_FSCK ($MK_FSCK_RC) ---"
    cat /tmp/mkfsck.log
    echo "--- POST_FSCK ($FSCK_RC) ---"
    cat /tmp/fsck.log
fi
echo "PREP_SUMMARY su=$SU_FLAG mk=$MK_RC mkfsck=$MK_FSCK_RC mnt=$MNT_RC fsck=$FSCK_RC"
"""
        b64p = base64.b64encode(prep_sh.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64p}' | b64decode -r > /var/tmp/prep.sh", "WPREP", 120)
        prep_out = send_cmd(proc, reader, "sh /var/tmp/prep.sh", "RPREP", 420)
        (EVIDENCE_DIR / "prep-verify.log").write_text(prep_out)
        m = re.search(r"PREP_SUMMARY su=(\d+) mk=(\d+) mkfsck=(\d+) mnt=(\d+) fsck=(\d+)", prep_out)
        if m and m.groups() == ("0", "0", "0", "0", "0"):
            add_row("prep_fde_tpm_disk", 0, "ESP + plain UFS /boot (su=0) + sealed Tessera / (mk=0 fsck=0) + tamper disk ready")
        else:
            add_row("prep_fde_tpm_disk", 1, f"prep failed: {prep_out[-500:]}")
        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=180)
        proc = None
        PREP_RAW.unlink()

    if len(rows) < 2 or rows[1][1] != 0:
        raise RuntimeError("Prep phase failed; aborting")

    # Helper macro snippet to start arcad cleanly in guest boots (as root for /dev/tpm0 & /dev/tesserakeys,
    # serving u_fde=65071, u_oobe=65072, u_liveupd=65073).
    ARCAD_START_SH = r"""
mkdir -p /var/db/arca /atrium/sockets/arca /var/log
: > /var/tmp/arca-reg
chmod 644 /var/tmp/arca-reg
chmod 755 /atrium /atrium/sockets /atrium/sockets/arca
rm -f /atrium/sockets/arca/arcad.sock
env ARCA_DIR=/var/db/arca ARCA_SOCKET=/atrium/sockets/arca/arcad.sock \
    ARCA_APP_REGISTRY=/var/tmp/arca-reg ARCA_SIGILLUM_SOCKET=none \
    ARCA_TPM_PATH=/dev/tpm0 ARCA_BOOT_DIR=/boot \
    ARCA_BOOT_MANIFEST=/boot/boot.manifest ARCA_ROOT_TOML=/etc/atrium/opifex/root.toml \
    ARCA_SERVICES="atrium-fde=65071,atrium-oobe=65072,atrium-liveupd=65073" \
    daemon -p /var/run/arcad.pid -o /var/log/arcad.log /usr/local/bin/arcad
i=0
while [ ! -S /atrium/sockets/arca/arcad.sock ] && [ "$i" -lt 30 ]; do sleep 1; i=$((i+1)); done
"""

    def run_fde_as_service(cmd_inner):
        return (
            f"su -m u_fde -c 'ARCA_SOCKET=/atrium/sockets/arca/arcad.sock {cmd_inner}'"
        )

    # Boot 1: Enroll Secure Boot db -> KEK -> PK (unlock with Passphrase)
    vmm_target = x86_common + [
        "--tpm-state", str(TPM_STATE_DIR),
        "--efivars", str(EFIVARS_FD),
        "--disk", str(TARGET_RAW),
    ]
    with open(EVIDENCE_DIR / "boot1-sb-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm_target, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        r1 = SerialReader(proc, logf)
        _, p0 = r1.wait_for(dual_re("FDE Passphrase (or 6x5 Recovery Key):"), 240)
        proc.stdin.write((PASSPHRASE + "\r").encode())
        proc.stdin.flush()
        _, p1 = r1.wait_for(rb"login:", 240, start_pos=p0)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        r1.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p1)
        enr = send_cmd(proc, r1, "/usr/local/bin/atrium-tpm sb-enroll --from-bundle-dir /var/tmp/sb-bundles; echo ENR_RC=$?", "SBENR", 120)
        (EVIDENCE_DIR / "boot1-enroll.log").write_text(enr)
        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        b1_rc = proc.wait(timeout=180)
        proc = None
        ev_bytes = EFIVARS_FD.read_bytes() if EFIVARS_FD.exists() else b""
        if b1_rc == 0 and "ENR_RC=0" in enr and "setup_mode: false" in enr and len(ev_bytes) == 1048576 and ev_bytes[0x28:0x2c] == b"_FVH":
            add_row("boot1_sb_enroll", 0, "enrolled PK/KEK/db via /dev/efi and persisted 1 MiB --efivars")
        else:
            add_row("boot1_sb_enroll", 1, f"rc={b1_rc} enr={enr[-300:]}")

    # Boot 2: SecureBoot=ON boot (Passphrase) -> read live PCR 4/7 -> import MK -> PolicyAuthorize TPM2 seal + NV HWM + sign policies
    with open(EVIDENCE_DIR / "boot2-enroll-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm_target, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        r2 = SerialReader(proc, logf)
        _, p0 = r2.wait_for(dual_re("FDE Passphrase (or 6x5 Recovery Key):"), 240)
        proc.stdin.write((PASSPHRASE + "\r").encode())
        proc.stdin.flush()
        _, p1 = r2.wait_for(rb"login:", 240, start_pos=p0)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        r2.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p1)

        b2_sh = f"""set -u
SB=$(kenv -q atrium.efi.secure_boot || true)
SM=$(kenv -q atrium.efi.setup_mode || true)
KMAN=$(kenv -q atrium.boot.manifest_verified || true)
PCRS=$(/usr/local/bin/fde-gate-helper pcr 2>&1)
PCR4=$(echo "$PCRS" | sed -n 's/^PCR4=//p')
PCR7=$(echo "$PCRS" | sed -n 's/^PCR7=//p')
printf '%s\\n' "$PCR4" > /var/tmp/pcr4.hex
printf '%s\\n' "$PCR7" > /var/tmp/pcr7.hex
# Create Boot 2's live boot-post.policy (mode=passphrase) BEFORE starting arcad
# so arcad creates machine.tpm using PolicyAuthorize (ATRMBPL2), surviving A/B PCR 9 updates.
mkdir -p /tmp/fdeb
/usr/local/bin/fde-gate-helper sign-policies {tpm_signer_hex} /var/tmp/slot-a-save/boot.manifest "$PCR4" "$PCR7" passphrase /tmp/fdeb >/var/tmp/signa_b2.log 2>&1
mount -u -o rw,sync,noatime /boot
install -m 0644 /tmp/fdeb/boot.policy /boot/boot.policy.tmp && mv -f /boot/boot.policy.tmp /boot/boot.policy
install -m 0644 /tmp/fdeb/boot-post.policy /boot/boot-post.policy.tmp && mv -f /boot/boot-post.policy.tmp /boot/boot-post.policy
sync
mount -u -o ro,noatime /boot
{ARCAD_START_SH}
IMP_OUT=$(su -m u_oobe -c 'ARCA_SOCKET=/atrium/sockets/arca/arcad.sock /usr/local/bin/fde-gate-helper import-mk' 2>&1)
IMP_RC=$?
cp /boot/fde.hdr /tmp/fdeb/fde.hdr
cp /boot/fde.hwm /tmp/fdeb/fde.hwm
chmod 777 /tmp/fdeb
chmod 666 /tmp/fdeb/fde.hdr /tmp/fdeb/fde.hwm
su -m u_fde -c 'ARCA_SOCKET=/atrium/sockets/arca/arcad.sock /usr/local/bin/atrium-fde clear-pin --boot-dir /tmp/fdeb --pcr7 --signer-pubkey-hex {signer_sec1_hex}'
SEAL_RC=$?
su -m u_fde -c 'ARCA_SOCKET=/atrium/sockets/arca/arcad.sock /usr/local/bin/atrium-fde hwm-bump --boot-dir /tmp/fdeb --bump-nv'
HWM_RC=$?
/usr/local/bin/fde-gate-helper sign-policies {tpm_signer_hex} /var/tmp/slot-a-save/boot.manifest "$PCR4" "$PCR7" tpm-sealed /tmp/fdeb >/var/tmp/signa.log 2>&1
SIGN_RC=$?

mount -u -o rw,sync,noatime /boot
for f in fde.hdr fde.hwm boot.policy boot-post.policy; do
    install -m 0600 "/tmp/fdeb/$f" "/boot/$f.tmp" && mv -f "/boot/$f.tmp" "/boot/$f"
    install -m 0600 "/tmp/fdeb/$f" "/boot/$f.bak.tmp" && mv -f "/boot/$f.bak.tmp" "/boot/$f.bak"
    cp -p "/boot/$f" "/var/tmp/slot-a-save/$f"
done
chmod 0644 /boot/boot.policy /boot/boot.policy.bak /boot/boot-post.policy /boot/boot-post.policy.bak
sync
mount -u -o ro,noatime /boot
rm -rf /tmp/fdeb

echo "ENROLL_SUMMARY sb=$SB sm=$SM kman=$KMAN imp=$IMP_RC seal=$SEAL_RC hwm=$HWM_RC sign=$SIGN_RC"
echo "IMP_OUT=$IMP_OUT"
if [ "$IMP_RC" -ne 0 ] || [ "$SEAL_RC" -ne 0 ] || [ "$HWM_RC" -ne 0 ] || [ "$SIGN_RC" -ne 0 ]; then
    echo "--- signa_b2.log ---"
    cat /var/tmp/signa_b2.log 2>/dev/null || true
    echo "--- signa.log ---"
    cat /var/tmp/signa.log 2>/dev/null || true
    echo "--- arcad.log ---"
    cat /var/log/arcad.log 2>/dev/null || true
fi
"""
        b64 = base64.b64encode(b2_sh.encode()).decode()
        send_cmd(proc, r2, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/b2.sh", "WB2", 90)
        b2_out = send_cmd(proc, r2, "sh /var/tmp/b2.sh", "RB2", 240)
        (EVIDENCE_DIR / "boot2-enroll-cmd.log").write_text(b2_out)
        m = re.search(r"ENROLL_SUMMARY sb=(\d+) sm=(\d+) kman=(\d+) imp=(\d+) seal=(\d+) hwm=(\d+) sign=(\d+)", b2_out)
        if m and m.groups() == ("1", "0", "1", "0", "0", "0", "0"):
            add_row("boot2_tier_t_enroll", 0, "SB=1 PCR4/7 captured, arcad imported MK, TPM2 PolicyAuthorize+NV HWM sealed, Slot A policies signed")
        else:
            add_row("boot2_tier_t_enroll", 1, f"enrollment failed: {b2_out[-1200:]}")
        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=180)
        proc = None

    if rows[-1][1] != 0:
        raise RuntimeError(f"Boot 2 Tier T enrollment failed: {rows[-1][2]}")

    # Boot 3: Tier T unattended TPM 2.0 cold boot + PCR 11 + kexec refusal + A/B Slot B stage (no TPM reseal)
    with open(EVIDENCE_DIR / "boot3-tiert-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm_target, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        r3 = SerialReader(proc, logf)
        pre3, p1 = r3.wait_for(rb"login:", 240)
        saw_prompt = bool(re.search(dual_re("FDE Passphrase"), pre3) or re.search(dual_re("FDE Boot PIN"), pre3))
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        r3.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p1)

        b3_sh = f"""set -u
FA=$(sysctl -n kern.tessera.fde_active 2>/dev/null || echo ERR)
FM=$(sysctl -n kern.tessera.fde_mode 2>/dev/null || echo ERR)
BMNT=$(mount -p | awk '$2=="/boot" {{print $3 ":" $4; exit}}')
PRB=$(/usr/local/bin/atrium-tpm probe 2>&1 | grep '^tier:' | tr -d '\\r')
echo "ROW_B3_BOOT|fa=$FA|fm=$FM|bmnt=$BMNT|tier=$PRB"

PCR_OUT=$(/usr/local/bin/fde-gate-helper pcr tpm-sealed 2>&1)
PCR_RC=$?
PCR4=$(echo "$PCR_OUT" | sed -n 's/^PCR4=//p')
PCR7=$(echo "$PCR_OUT" | sed -n 's/^PCR7=//p')
PCR9=$(echo "$PCR_OUT" | sed -n 's/^PCR9=//p')
PCR11=$(echo "$PCR_OUT" | sed -n 's/^PCR11=//p')
PMATCH=$(echo "$PCR_OUT" | sed -n 's/^PCR11_MATCH=//p')
/usr/local/bin/fde-gate-helper verify-post-policy /boot/boot-post.policy /boot/boot.manifest {signer_sec1_hex} "$PCR4" "$PCR7" "$PCR9" "$PCR11" >/tmp/postpol.log 2>&1
POST_RC=$?
[ "$POST_RC" -eq 0 ] || cat /tmp/postpol.log

{ARCAD_START_SH}
FDE_ST=$(su -m u_fde -c 'ARCA_SOCKET=/atrium/sockets/arca/arcad.sock /usr/local/bin/atrium-fde status --boot-dir /boot' 2>&1)
HAS_MK=$(echo "$FDE_ST" | grep -c 'arca_mk: *present' || true)
[ "$HAS_MK" -eq 1 ] || tail -n 25 /var/log/arcad.log
echo "ROW_B3_PCR|prc=$PCR_RC|pmatch=$PMATCH|postrc=$POST_RC|hasmk=$HAS_MK"

KEX_OUT=$(/usr/local/bin/atrium-liveupd reboot-ab --kexec --dry-run 2>&1)
KEX_RC=$?
echo "ROW_B3_KEX|krc=$KEX_RC|msg=$(echo "$KEX_OUT" | tr '\\n' ' ')"

# Prepare Slot B update WITHOUT re-sealing TPM slot: new boot.manifest (Slot B) + new boot.policy & boot-post.policy
mkdir -p /tmp/slotb
/usr/local/bin/fde-gate-helper sign-policies {tpm_signer_hex} /var/tmp/slot-b-save/boot.manifest "$PCR4" "$PCR7" tpm-sealed /tmp/slotb >/dev/null
mount -u -o rw,sync,noatime /boot
install -m 0644 /var/tmp/slot-b-save/boot.manifest /boot/boot.manifest.tmp && mv -f /boot/boot.manifest.tmp /boot/boot.manifest
install -m 0644 /var/tmp/slot-b-save/boot.manifest.sig /boot/boot.manifest.sig.tmp && mv -f /boot/boot.manifest.sig.tmp /boot/boot.manifest.sig
install -m 0644 /tmp/slotb/boot.policy /boot/boot.policy.tmp && mv -f /boot/boot.policy.tmp /boot/boot.policy
install -m 0644 /tmp/slotb/boot.policy.bak /boot/boot.policy.bak.tmp && mv -f /boot/boot.policy.bak.tmp /boot/boot.policy.bak
install -m 0644 /tmp/slotb/boot-post.policy /boot/boot-post.policy.tmp && mv -f /boot/boot-post.policy.tmp /boot/boot-post.policy
install -m 0644 /tmp/slotb/boot-post.policy.bak /boot/boot-post.policy.bak.tmp && mv -f /boot/boot-post.policy.bak.tmp /boot/boot-post.policy.bak
cp -p /tmp/slotb/boot.policy /var/tmp/slot-b-save/boot.policy
cp -p /tmp/slotb/boot-post.policy /var/tmp/slot-b-save/boot-post.policy
cat > /boot/loader.conf.d/atrium-ab.conf <<'EOF'
kernel="kernel.B"
module_path="/boot/kernel.B;/boot/modules"
EOF
sync
mount -u -o ro,noatime /boot
rm -rf /tmp/slotb
"""
        b64 = base64.b64encode(b3_sh.encode()).decode()
        send_cmd(proc, r3, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/b3.sh", "WB3", 90)
        b3_out = send_cmd(proc, r3, "sh /var/tmp/b3.sh", "RB3", 180)
        (EVIDENCE_DIR / "boot3-verify.log").write_text(b3_out)

        if (not saw_prompt
                and "ROW_B3_BOOT|fa=1|fm=tpm-sealed|bmnt=ufs:ro,noatime|tier=tier: T" in b3_out):
            add_row("boot3_tpm_unattended_cold_boot", 0, "unattended TPM2 cold boot succeeded (no prompt, fde_mode=tpm-sealed, tier=T, /boot=ro,noatime)")
        else:
            add_row("boot3_tpm_unattended_cold_boot", 1, f"saw_prompt={saw_prompt} out={b3_out}")

        if "ROW_B3_PCR|prc=0|pmatch=1|postrc=0|hasmk=1" in b3_out:
            add_row("boot3_pcr11_and_arca_mk", 0, "live PCR 11 matched post-loader posture, boot-post.policy verified, arca_mk=present")
        else:
            add_row("boot3_pcr11_and_arca_mk", 1, f"pcr11/arca failed: {b3_out}")

        km = re.search(r"ROW_B3_KEX\|krc=(\d+)\|msg=(.+)", b3_out)
        if km and int(km.group(1)) != 0 and ("FDE" in km.group(2) or "cold_reboot" in km.group(2) or "cold reboot" in km.group(2)):
            add_row("boot3_liveupd_kexec_refused", 0, f"kexec refused under FDE (rc={km.group(1)})")
        else:
            add_row("boot3_liveupd_kexec_refused", 1, f"kexec check unexpected: {b3_out}")

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=180)
        proc = None

    # Boot 4: Slot B unattended cold boot WITHOUT TPM reseal -> revert to Slot A -> enroll Boot PIN
    with open(EVIDENCE_DIR / "boot4-slotb-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm_target, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        r4 = SerialReader(proc, logf)
        pre4, p1 = r4.wait_for(rb"login:", 240)
        saw_prompt4 = bool(re.search(dual_re("FDE Passphrase"), pre4) or re.search(dual_re("FDE Boot PIN"), pre4))
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        r4.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p1)

        b4_sh = f"""set -u
BF=$(sysctl -n kern.bootfile 2>/dev/null || echo ERR)
FA=$(sysctl -n kern.tessera.fde_active 2>/dev/null || echo ERR)
FM=$(sysctl -n kern.tessera.fde_mode 2>/dev/null || echo ERR)
echo "ROW_B4_SLOTB|bf=$BF|fa=$FA|fm=$FM"

{ARCAD_START_SH}
mkdir -p /tmp/fdepin
cp /boot/fde.hdr /tmp/fdepin/fde.hdr
chmod 777 /tmp/fdepin
chmod 666 /tmp/fdepin/fde.hdr
printf '%s\\n' '{PIN_VALID}' > /tmp/fdepin/pin.txt
chmod 644 /tmp/fdepin/pin.txt
su -m u_fde -c 'ARCA_SOCKET=/atrium/sockets/arca/arcad.sock /usr/local/bin/atrium-fde set-pin --boot-dir /tmp/fdepin --pcr7 --signer-pubkey-hex {signer_sec1_hex} --pin-fd 3 3< /tmp/fdepin/pin.txt'
PIN_RC=$?
[ "$PIN_RC" -eq 0 ] || cat /var/log/arcad.log

# Revert to Slot A kernel + Slot A boot.manifest + Slot A good policies, and save PIN header
mount -u -o rw,sync,noatime /boot
rm -f /boot/loader.conf.d/atrium-ab.conf
for f in boot.manifest boot.manifest.sig boot.policy boot-post.policy; do
    install -m 0644 "/var/tmp/slot-a-save/$f" "/boot/$f.tmp" && mv -f "/boot/$f.tmp" "/boot/$f"
done
cp -p /boot/boot.policy /boot/boot.policy.bak
cp -p /boot/boot-post.policy /boot/boot-post.policy.bak
install -m 0600 /tmp/fdepin/fde.hdr /boot/fde.hdr.tmp && mv -f /boot/fde.hdr.tmp /boot/fde.hdr
install -m 0600 /tmp/fdepin/fde.hdr /boot/fde.hdr.bak.tmp && mv -f /boot/fde.hdr.bak.tmp /boot/fde.hdr.bak
cp -p /boot/fde.hdr /var/tmp/slot-a-save/fde.hdr.pin
sync
mount -u -o ro,noatime /boot
rm -rf /tmp/fdepin
echo "ROW_B4_SETPIN|pin_rc=$PIN_RC"
"""
        b64 = base64.b64encode(b4_sh.encode()).decode()
        send_cmd(proc, r4, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/b4.sh", "WB4", 90)
        b4_out = send_cmd(proc, r4, "sh /var/tmp/b4.sh", "RB4", 180)
        (EVIDENCE_DIR / "boot4-verify.log").write_text(b4_out)
        if (not saw_prompt4
                and "kernel.B" in b4_out
                and "|fa=1|fm=tpm-sealed" in b4_out
                and "ROW_B4_SETPIN|pin_rc=0" in b4_out):
            add_row("boot4_ab_slot_b_no_reseal", 0, "Slot B kernel.B booted unattended via TPM2 without reseal, reverted Slot A, enrolled Boot PIN")
        else:
            add_row("boot4_ab_slot_b_no_reseal", 1, f"saw_prompt={saw_prompt4} out={b4_out}")

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=180)
        proc = None

    if rows[-1][1] != 0:
        raise RuntimeError(f"Boot 4 Slot B / set-pin failed: {rows[-1][2]}")

    # Boot 5: Boot PIN wrong-PIN rejection -> valid-PIN unlock -> setup Boot 6 bad boot.policy + disallowed loader.conf tunable
    with open(EVIDENCE_DIR / "boot5-pin-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm_target, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        r5 = SerialReader(proc, logf)
        _, p0 = r5.wait_for(dual_re("FDE Boot PIN (Enter for Recovery):"), 240)
        proc.stdin.write((PIN_WRONG + "\r").encode())
        proc.stdin.flush()
        bad_pin_txt, p1 = r5.wait_for(dual_re("FDE Boot PIN (Enter for Recovery):"), 120, start_pos=p0)
        proc.stdin.write((PIN_VALID + "\r").encode())
        proc.stdin.flush()
        _, p2 = r5.wait_for(rb"login:", 240, start_pos=p1)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        r5.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p2)

        b5_sh = f"""set -u
FM=$(sysctl -n kern.tessera.fde_mode 2>/dev/null || echo ERR)
/usr/local/bin/fde-gate-helper pcr tpm-sealed >/tmp/pin_pcr11.log 2>&1
PRC=$?
echo "ROW_B5_PIN|fm=$FM|pcr11_rc=$PRC"

# Stage bad PCR4 boot.policy + disallowed atrium.fde.disable="YES" tunable for Boot 6
PCR7=$(cat /var/tmp/pcr7.hex)
mkdir -p /tmp/badpol
/usr/local/bin/fde-gate-helper sign-policies {tpm_signer_hex} /var/tmp/slot-a-save/boot.manifest 0000000000000000000000000000000000000000000000000000000000000000 "$PCR7" tpm-sealed /tmp/badpol --bad-pcr >/dev/null
mount -u -o rw,sync,noatime /boot
cp -p /tmp/badpol/boot.policy /boot/boot.policy
cp -p /tmp/badpol/boot.policy.bak /boot/boot.policy.bak
printf 'atrium.fde.disable="YES"\\n' >> /boot/loader.conf
sync
mount -u -o ro,noatime /boot
rm -rf /tmp/badpol
"""
        b64 = base64.b64encode(b5_sh.encode()).decode()
        send_cmd(proc, r5, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/b5.sh", "WB5", 90)
        b5_out = send_cmd(proc, r5, "sh /var/tmp/b5.sh", "RB5", 180)
        (EVIDENCE_DIR / "boot5-verify.log").write_text(b5_out)
        if (re.search(dual_re("fde: incorrect Boot PIN."), bad_pin_txt)
                and "ROW_B5_PIN|fm=tpm-pin|pcr11_rc=0" in b5_out):
            add_row("boot5_boot_pin_wrong_then_valid", 0, "wrong Boot PIN rejected, valid PIN unlocked (fde_mode=tpm-pin, PCR 11 matched)")
        else:
            add_row("boot5_boot_pin_wrong_then_valid", 1, f"bad_txt={bad_pin_txt!r} out={b5_out}")

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=180)
        proc = None

    # Boot 6: Bad boot.policy forces TPM denial -> press Enter on Boot PIN -> 6x5 Recovery Key -> setup Boot 7 NV HWM rollback
    with open(EVIDENCE_DIR / "boot6-recovery-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm_target, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        r6 = SerialReader(proc, logf)
        _, p0 = r6.wait_for(dual_re("FDE Boot PIN (Enter for Recovery):"), 240)
        proc.stdin.write(b"\r")
        proc.stdin.flush()
        _, p1 = r6.wait_for(dual_re("FDE Passphrase (or 6x5 Recovery Key):"), 120, start_pos=p0)
        proc.stdin.write((RECOVERY_CODE + "\r").encode())
        proc.stdin.flush()
        _, p2 = r6.wait_for(rb"login:", 240, start_pos=p1)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        r6.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p2)

        b6_sh = f"""set -u
FM=$(sysctl -n kern.tessera.fde_mode 2>/dev/null || echo ERR)
DIS_KENV=$(kenv -q atrium.fde.disable || true)
echo "ROW_B6_REC|fm=$FM|dis=$DIS_KENV"

# Restore boot-post.policy for Boot 6's live recovery PCR 11 so arcad unlocks machine.tpm legitimately,
# then clear Boot PIN, bump TPM NV, restore Slot A tpm-sealed policies, and leave STALE fde.hwm for Boot 7.
mkdir -p /tmp/hwmst
PCR4=$(cat /var/tmp/pcr4.hex)
PCR7=$(cat /var/tmp/pcr7.hex)
/usr/local/bin/fde-gate-helper sign-policies {tpm_signer_hex} /var/tmp/slot-a-save/boot.manifest "$PCR4" "$PCR7" recovery /tmp/hwmst >/dev/null
mount -u -o rw,sync,noatime /boot
install -m 0644 /tmp/hwmst/boot-post.policy /boot/boot-post.policy.tmp && mv -f /boot/boot-post.policy.tmp /boot/boot-post.policy
sync
mount -u -o ro,noatime /boot
{ARCAD_START_SH}
cp -p /boot/fde.hdr /tmp/hwmst/fde.hdr
cp -p /boot/fde.hwm /tmp/hwmst/fde.hwm
cp -p /boot/fde.hwm /tmp/hwmst/fde.hwm.stale
chmod 777 /tmp/hwmst
chmod 666 /tmp/hwmst/fde.hdr /tmp/hwmst/fde.hwm
su -m u_fde -c 'ARCA_SOCKET=/atrium/sockets/arca/arcad.sock /usr/local/bin/atrium-fde clear-pin --boot-dir /tmp/hwmst --pcr7 --signer-pubkey-hex {signer_sec1_hex}'
CLR_RC=$?
su -m u_fde -c 'ARCA_SOCKET=/atrium/sockets/arca/arcad.sock /usr/local/bin/atrium-fde hwm-bump --boot-dir /tmp/hwmst --bump-nv'
HWM_RC=$?

mount -u -o rw,sync,noatime /boot
cp -p /var/tmp/slot-a-save/boot.policy /boot/boot.policy
cp -p /var/tmp/slot-a-save/boot.policy /boot/boot.policy.bak
cp -p /var/tmp/slot-a-save/boot-post.policy /boot/boot-post.policy
cp -p /var/tmp/slot-a-save/boot-post.policy /boot/boot-post.policy.bak
install -m 0600 /tmp/hwmst/fde.hdr /boot/fde.hdr.tmp && mv -f /boot/fde.hdr.tmp /boot/fde.hdr
install -m 0600 /tmp/hwmst/fde.hdr /boot/fde.hdr.bak.tmp && mv -f /boot/fde.hdr.bak.tmp /boot/fde.hdr.bak
# Write STALE fde.hwm (< bumped TPM NV!) onto /boot to trigger rollback halt on Boot 7
install -m 0600 /tmp/hwmst/fde.hwm.stale /boot/fde.hwm.tmp && mv -f /boot/fde.hwm.tmp /boot/fde.hwm
install -m 0600 /tmp/hwmst/fde.hwm.stale /boot/fde.hwm.bak.tmp && mv -f /boot/fde.hwm.bak.tmp /boot/fde.hwm.bak
sync
mount -u -o ro,noatime /boot
rm -rf /tmp/hwmst
echo "ROW_B6_STALE|clr=$CLR_RC|hwm=$HWM_RC"
"""
        b64 = base64.b64encode(b6_sh.encode()).decode()
        send_cmd(proc, r6, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/b6.sh", "WB6", 90)
        b6_out = send_cmd(proc, r6, "sh /var/tmp/b6.sh", "RB6", 180)
        (EVIDENCE_DIR / "boot6-verify.log").write_text(b6_out)
        if "ROW_B6_REC|fm=recovery|dis=\n" in b6_out.replace("\r", "") or "ROW_B6_REC|fm=recovery|dis=" in b6_out:
            # Ensure dis was strictly empty
            m6 = re.search(r"ROW_B6_REC\|fm=recovery\|dis=([^\r\n]*)", b6_out)
            if m6 and m6.group(1) == "" and "ROW_B6_STALE|clr=0|hwm=0" in b6_out:
                add_row("boot6_bad_policy_recovery_and_tunable_strip", 0, "bad boot.policy rejected TPM -> 6x5 recovery key unlocked (fde_mode=recovery) and atrium.fde.disable stripped")
            else:
                add_row("boot6_bad_policy_recovery_and_tunable_strip", 1, f"unexpected boot6 output: {b6_out}")
        else:
            add_row("boot6_bad_policy_recovery_and_tunable_strip", 1, f"boot6 failed: {b6_out}")

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=180)
        proc = None

    # Boot 7 (negative): fde.hwm rollback (< TPM NV) MUST fail closed before login
    with open(EVIDENCE_DIR / "boot7-hwm-rollback-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm_target, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        r7 = SerialReader(proc, logf)
        hit_hwm = False
        try:
            r7.wait_for(dual_re("fde: /boot/fde.hwm rollback detected"), 180)
            hit_hwm = True
        except Exception:
            pass
        reached_login = False
        try:
            r7.wait_for(rb"login:", 10)
            reached_login = True
        except Exception:
            pass
        proc.kill()
        proc.wait(timeout=30)
        proc = None
        if hit_hwm and not reached_login:
            add_row("boot7_hwm_rollback_fail_closed", 0, "loader detected /boot/fde.hwm rollback (< TPM NV) and halted before login")
        else:
            add_row("boot7_hwm_rollback_fail_closed", 1, f"hit_hwm={hit_hwm} reached_login={reached_login}")

    # Boot 8 (negative): Corrupt fde.hdr + .bak MUST fail closed before login
    vmm_tamper = x86_common + [
        "--efivars", str(EFIVARS_FD),
        "--disk", str(TAMPER_RAW),
    ]
    with open(EVIDENCE_DIR / "boot8-tamper-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm_tamper, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        r8 = SerialReader(proc, logf)
        hit_tamper = False
        try:
            r8.wait_for(dual_re("fde: corrupt or unreadable /boot/fde.hdr"), 180)
            hit_tamper = True
        except Exception:
            pass
        reached_login = False
        try:
            r8.wait_for(rb"login:", 10)
            reached_login = True
        except Exception:
            pass
        proc.kill()
        proc.wait(timeout=30)
        proc = None
        if hit_tamper and not reached_login:
            add_row("boot8_tampered_hdr_fail_closed", 0, "loader refused tampered fde.hdr+.bak and halted before login")
        else:
            add_row("boot8_tampered_hdr_fail_closed", 1, f"hit_tamper={hit_tamper} reached_login={reached_login}")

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
            TARGET_RAW_NAME,
            TAMPER_RAW_NAME,
        ],
        text=True,
        capture_output=True,
    )
    leftover_raws = [p.name for p in VM_DIR.glob("*.raw") if p.name != BASE_RAW.name]
    if (clean.returncode == 0
            and not PREP_RAW.exists()
            and not TARGET_RAW.exists()
            and not TAMPER_RAW.exists()
            and not TPM_STATE_DIR.exists()
            and not STAGE_TAR.exists()
            and not leftover_raws):
        add_row("disposable_vm_cleanup", 0, f"cleaned temporary disks and swtpm state; leftovers={leftover_raws}")
    else:
        add_row("disposable_vm_cleanup", 1, f"cleanup rc={clean.returncode} leftovers={leftover_raws}: {clean.stdout} {clean.stderr}")
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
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
