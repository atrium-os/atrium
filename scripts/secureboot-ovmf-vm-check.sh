#!/bin/sh
# secureboot-ovmf-vm-check.sh: End-to-end Tier T UEFI Secure Boot + P5B
# loader_lua.efi + live /dev/efi enrolment + Tessera root VM gate under
# Vaahana x86-sys (`vaahana-uefi-x86-tpm2-sb.fd`, persistent `--efivars`, `swtpm`).
#
# Usage:
#   sh scripts/secureboot-ovmf-vm-check.sh [--skip-build]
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
            printf 'secureboot-ovmf-vm-check: unknown argument: %s\n' "$1" >&2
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
MKFS_TESSERA="${MKFS_TESSERA:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera}"
TESSERA_FSCK="${TESSERA_FSCK:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck}"
ATRIUM_TPM_BIN="${ATRIUM_TPM_BIN:-$ROOT/arca/atrium-tpm/target/$RUST_TARGET/release/atrium-tpm}"
CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLD="${LLD:-/opt/homebrew/opt/lld/bin/ld.lld}"
LLVM_NM="${LLVM_NM:-/opt/homebrew/opt/llvm/bin/llvm-nm}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/secureboot-ovmf-gate}"

gate_begin secureboot-ovmf-vm-check 16

[ -x "$VAAHANA_BIN" ] || gate_abort "vaahana missing: $VAAHANA_BIN"
"$VAAHANA_BIN" x86-sys --help 2>&1 | grep -q -- '--efivars' \
    || gate_abort "vaahana x86-sys missing --efivars support: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI_SB" ] || gate_abort "OVMF-SB firmware missing: $VAAHANA_UEFI_SB"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] || gate_abort "KERNEL_BIN missing: $KERNEL_BIN"
[ -f "$TESSERA_KO" ] || gate_abort "TESSERA_KO missing: $TESSERA_KO"
[ -f "$ATRIUM_KSIG_KO" ] || gate_abort "ATRIUM_KSIG_KO missing: $ATRIUM_KSIG_KO"
[ -f "$LOADER_LUA_EFI" ] || gate_abort "LOADER_LUA_EFI missing: $LOADER_LUA_EFI"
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
    (cd "$ROOT/arca/atrium-tpm" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-tpm) \
        || gate_abort "cross-build atrium-tpm ($RUST_TARGET) failed"
    if [ ! -x "$MKFS_TESSERA" ] || [ ! -x "$TESSERA_FSCK" ]; then
        TESSERA_CORE_LIB="${TESSERA_CORE_LIB:-$ROOT/atrium-tessera/core/build-cross-rs-amd64}"
        (cd "$ROOT/atrium-tessera/rs" && TESSERA_CORE_LIB="$TESSERA_CORE_LIB" cargo build --offline --release --target "$RUST_TARGET" -p tessera-tools --bin mkfs-tessera --bin tessera-fsck) \
            || gate_abort "cross-build tessera-tools ($RUST_TARGET) failed"
    fi
fi

[ -x "$ATRIUM_TPM_BIN" ] || gate_abort "ATRIUM_TPM_BIN missing: $ATRIUM_TPM_BIN"
[ -x "$MKFS_TESSERA" ] || gate_abort "MKFS_TESSERA missing: $MKFS_TESSERA"
[ -x "$TESSERA_FSCK" ] || gate_abort "TESSERA_FSCK missing: $TESSERA_FSCK"
ok "prerequisites (vaahana --efivars, OVMF-SB+TPM2 firmware, ATRIUM-NODEBUG kernel, loader_lua.efi, atrium-tpm, swtpm)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR/work"
RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
PREP_RAW_NAME="sb-ovmf-prep-${RUN_ID}.raw"
TARGET_RAW_NAME="sb-ovmf-target-${RUN_ID}.raw"
UNSIGNED_RAW_NAME="sb-ovmf-unsigned-${RUN_ID}.raw"
NOMAN_RAW_NAME="sb-ovmf-noman-${RUN_ID}.raw"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" \
        "$VM_DIR" "$PREP_RAW_NAME" "$TARGET_RAW_NAME" "$UNSIGNED_RAW_NAME" "$NOMAN_RAW_NAME" >/dev/null 2>&1 || true
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$FBSD_SRC" "$VAAHANA_BIN" "$VAAHANA_UEFI_SB" "$BASE_RAW" \
    "$KLP_KERNEL_OBJ" "$KLP_SYSROOT" "$KERNEL_BIN" "$TESSERA_KO" "$ATRIUM_KSIG_KO" \
    "$LOADER_LUA_EFI" "$MKFS_TESSERA" "$TESSERA_FSCK" "$ATRIUM_TPM_BIN" \
    "$CLANG" "$LLD" "$LLVM_STRIP" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$RESULTS_FILE" \
    "$PREP_RAW_NAME" "$TARGET_RAW_NAME" "$UNSIGNED_RAW_NAME" "$NOMAN_RAW_NAME" <<'PY' || py_rc=$?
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
    KOBJ_S, KSYSROOT, KERNEL_BIN_S, TESSERA_KO_S, ATRIUM_KSIG_KO_S,
    LOADER_LUA_EFI_S, MKFS_TESSERA, TESSERA_FSCK, ATRIUM_TPM_BIN,
    CLANG, LLD, LLVM_STRIP, LOCK_PATH, EVIDENCE_DIR_S, RESULTS_FILE_S,
    PREP_RAW_NAME, TARGET_RAW_NAME, UNSIGNED_RAW_NAME, NOMAN_RAW_NAME,
) = sys.argv[1:25]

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
TARGET_RAW = VM_DIR / TARGET_RAW_NAME
UNSIGNED_RAW = VM_DIR / UNSIGNED_RAW_NAME
NOMAN_RAW = VM_DIR / NOMAN_RAW_NAME
STAGE_TAR = Path(tempfile.gettempdir()) / f"sb-ovmf-stage-{os.getpid()}.tar"
EFIVARS_FD = EVIDENCE_DIR / "efivars-ovmf-sb.fd"
EFIVARS_NEG1 = WORK / "efivars-neg-unsigned.fd"
EFIVARS_NEG2 = WORK / "efivars-neg-noman.fd"
TPM_STATE_DIR = WORK / "swtpm-state"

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

# ---------------------------------------------------------------------------
# Host fixtures: RSA-2048 PK/KEK/db + EFI_VARIABLE_AUTHENTICATION_2 bundles,
# uefisign signed loader_lua.efi, P-256 boot.manifest, rogue_unsigned.ko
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
    now = datetime.datetime(2026, 12, 6, 8, 0, 0)
    efi_time = struct.pack(
        "<HBBBBBBIBBBB",
        now.year, now.month, now.day, now.hour, now.minute, now.second,
        0, 0, 0, 0, 0, 0,
    )
    assert len(efi_time) == 16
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

pk_key, pk_pem, pk_der = gen_rsa_cert("PK", "Atrium Gate PK")
kek_key, kek_pem, kek_der = gen_rsa_cert("KEK", "Atrium Gate KEK")
db_key, db_pem, db_der = gen_rsa_cert("db", "Atrium Gate db")

bundles_dir = WORK / "bundles"
bundles_dir.mkdir(parents=True)
pk_esl = build_x509_esl(pk_der.read_bytes())
kek_esl = build_x509_esl(kek_der.read_bytes())
db_esl = build_x509_esl(db_der.read_bytes())
(bundles_dir / "db.auth").write_bytes(build_auth_var_v2("db", EFI_IMAGE_SECURITY_DATABASE_GUID, db_esl, kek_pem, kek_key))
(bundles_dir / "KEK.auth").write_bytes(build_auth_var_v2("KEK", EFI_GLOBAL_VARIABLE_GUID, kek_esl, pk_pem, pk_key))
(bundles_dir / "PK.auth").write_bytes(build_auth_var_v2("PK", EFI_GLOBAL_VARIABLE_GUID, pk_esl, pk_pem, pk_key))

# Host efisign/uefisign & signed amd64 loader_lua.efi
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

# P-256 boot keypair & signed boot.manifest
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

boot_files = [
    ("/boot/kernel/kernel", hashlib.sha256(KERNEL_BIN.read_bytes()).hexdigest()),
    ("/boot/kernel/tessera_fs.ko", hashlib.sha256(TESSERA_KO.read_bytes()).hexdigest()),
    ("/boot/kernel/atrium_ksig.ko", hashlib.sha256(ATRIUM_KSIG_KO.read_bytes()).hexdigest()),
]
boot_files.sort(key=lambda x: x[0])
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
m_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-sb-tier-t"]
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
name = "sb-pcr-tool"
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
pcr_tool_bin = pcr_tool_dir / "target/x86_64-unknown-freebsd/release/sb-pcr-tool"
run_host([LLVM_STRIP, "--strip-debug", str(pcr_tool_bin)])

tpm_bin_stripped = WORK / "atrium-tpm"
shutil.copy2(ATRIUM_TPM_BIN, tpm_bin_stripped)
run_host([LLVM_STRIP, "--strip-debug", str(tpm_bin_stripped)])

add_row("host_fixtures", 0, f"RSA-2048 PK/KEK/db .auth bundles, uefisign-signed loader_lua.efi, boot.manifest (expected_pcr9={expected_pcr9[:16]}...)")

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

def send_cmd(proc, reader, cmd, marker, timeout_s=240):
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
    tf.add(loader_unsigned_efi, arcname="loader_lua.unsigned.efi")
    tf.add(MKFS_TESSERA, arcname="mkfs-tessera")
    tf.add(TESSERA_FSCK, arcname="tessera-fsck")
    tf.add(tpm_bin_stripped, arcname="atrium-tpm")
    tf.add(pcr_tool_bin, arcname="sb-pcr-tool")
    tf.add(manifest_path, arcname="boot.manifest")
    tf.add(sig_path, arcname="boot.manifest.sig")
    tf.add(root_toml_path := WORK / "root.toml", arcname="root.toml")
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
    subprocess.run(["truncate", "-s", "4G", str(TARGET_RAW)], check=True)
    subprocess.run(["truncate", "-s", "80M", str(UNSIGNED_RAW)], check=True)
    subprocess.run(["truncate", "-s", "256M", str(NOMAN_RAW)], check=True)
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

    # Phase 1: Prep disk builder (creates TARGET_RAW, UNSIGNED_RAW, NOMAN_RAW)
    vmm_prep = x86_common + [
        "--disk", str(PREP_RAW),
        "--disk", str(TARGET_RAW),
        "--disk", str(UNSIGNED_RAW),
        "--disk", str(NOMAN_RAW),
        "--disk", f"{STAGE_TAR},ro",
    ]
    with open(EVIDENCE_DIR / "prep-serial.log", "wb") as logf1:
        proc = subprocess.Popen(vmm_prep, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1)
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p0)

        stage_k_sh = r"""set -u
D=/var/tmp/sbstage
mkdir -p "$D" /boot/kernel.atrium
tar xf /dev/vtbd4 -C "$D"
chmod 755 "$D/mkfs-tessera" "$D/tessera-fsck"
cp "$D/kernel" /boot/kernel.atrium/kernel
cp "$D/tessera_fs.ko" /boot/kernel.atrium/tessera_fs.ko
chmod 555 /boot/kernel.atrium/kernel /boot/kernel.atrium/tessera_fs.ko
nextboot -k kernel.atrium
sync
"""
        b64k = base64.b64encode(stage_k_sh.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64k}' | b64decode -r > /var/tmp/stagek.sh && sh /var/tmp/stagek.sh", "WSTGK", 120)
        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=120)
        proc = None

    with open(EVIDENCE_DIR / "prep-boot2-serial.log", "wb") as logf1b:
        proc = subprocess.Popen(vmm_prep, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1b)
        _, p1 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p1)

        prep_sh = r"""set -u
D=/var/tmp/sbstage
mkdir -p /mnt/esp /mnt/traw /mnt/noman
kldstat -q -n tessera_fs || kldload "$D/tessera_fs.ko"

# 1. TARGET_RAW (/dev/vtbd1): ESP + Tessera root /
gpart destroy -F vtbd1 >/dev/null 2>&1 || true
gpart create -s gpt vtbd1
gpart add -t efi -s 64M -a 1m vtbd1
gpart add -t freebsd-ufs -l atrium-sbroot -a 1m vtbd1
newfs_msdos -F 32 -c 1 /dev/vtbd1p1 >/dev/null 2>&1
mount -t msdosfs /dev/vtbd1p1 /mnt/esp
mkdir -p /mnt/esp/EFI/BOOT /mnt/esp/efi/freebsd
cp "$D/loader_lua.signed.efi" /mnt/esp/EFI/BOOT/BOOTX64.EFI
printf 'currdev="disk0p2:"\n' > /mnt/esp/efi/freebsd/loader.env
ESP_HAS_KERN=$(find /mnt/esp -name 'kernel' -o -name '*.ko' -o -name 'boot.manifest*' | wc -l | tr -d ' ')
umount /mnt/esp

P2MIB=$(( $(diskinfo /dev/vtbd1p2 | awk '{print $3}') / 1048576 ))
"$D/mkfs-tessera" --create -s "$P2MIB" /dev/vtbd1p2 >/dev/null
mount -t tessera /dev/vtbd1p2 /mnt/traw
for dir in bin sbin lib libexec rescue etc; do
    tar -C / -cpf - "$dir" | tar -xpf - -C /mnt/traw
done
mkdir -p /mnt/traw/root /mnt/traw/usr /mnt/traw/dev /mnt/traw/proc /mnt/traw/tmp /mnt/traw/mnt /mnt/traw/var /mnt/traw/var/tmp/sb-bundles /mnt/traw/usr/local/bin /mnt/traw/boot/kernel /mnt/traw/boot/modules
chmod 700 /mnt/traw/root
chmod 1777 /mnt/traw/tmp /mnt/traw/var/tmp
tar -C /usr -cpf - --exclude 'obj' --exclude 'src' --exclude 'tests' --exclude 'lib/debug' --exclude 'local/lib/debug' bin sbin lib libexec libdata share/misc | tar -xpf - -C /mnt/traw/usr
mtree -deU -f /etc/mtree/BSD.var.dist -p /mnt/traw/var >/dev/null 2>&1 || true

cp "$D/kernel" /mnt/traw/boot/kernel/kernel
cp "$D/tessera_fs.ko" /mnt/traw/boot/kernel/tessera_fs.ko
cp "$D/atrium_ksig.ko" /mnt/traw/boot/kernel/atrium_ksig.ko
chmod 555 /mnt/traw/boot/kernel/kernel /mnt/traw/boot/kernel/tessera_fs.ko /mnt/traw/boot/kernel/atrium_ksig.ko
install -m 0644 "$D/boot.manifest" /mnt/traw/boot/kernel/boot.manifest
install -m 0644 "$D/boot.manifest.sig" /mnt/traw/boot/kernel/boot.manifest.sig
mkdir -p /mnt/traw/etc/atrium/opifex
install -m 0644 "$D/root.toml" /mnt/traw/etc/atrium/opifex/root.toml
install -m 0644 "$D/expected_pcr9.txt" /mnt/traw/var/tmp/expected_pcr9.txt
install -m 0755 "$D/atrium-tpm" /mnt/traw/usr/local/bin/atrium-tpm
install -m 0755 "$D/sb-pcr-tool" /mnt/traw/usr/local/bin/sb-pcr-tool
install -m 0555 "$D/rogue_unsigned.ko" /mnt/traw/var/tmp/rogue_unsigned.ko
install -m 0644 "$D/bundles/db.auth" /mnt/traw/var/tmp/sb-bundles/db.auth
install -m 0644 "$D/bundles/KEK.auth" /mnt/traw/var/tmp/sb-bundles/KEK.auth
install -m 0644 "$D/bundles/PK.auth" /mnt/traw/var/tmp/sb-bundles/PK.auth
cp -a /boot/lua /mnt/traw/boot/lua
cp -a /boot/defaults /mnt/traw/boot/defaults
[ -f /boot/device.hints ] && cp -a /boot/device.hints /mnt/traw/boot/device.hints || true
/usr/sbin/kldxref /mnt/traw/boot/kernel

KVAL=$(tr -d '\r\n' < "$D/boot_keys_tunable.txt")
cat > /mnt/traw/boot/loader.conf <<EOF
kernel="kernel"
module_path="/boot/kernel;/boot/modules"
console="comconsole,efi"
tessera_fs_load="YES"
atrium_ksig_load="YES"
kern.klp.boot_keys="${KVAL}"
kern.kld.require_sig="1"
vfs.root.mountfrom="tessera:/dev/gpt/atrium-sbroot"
vfs.root.mountfrom.options="rw"
kern.sched.name="Laminar"
autoboot_delay="1"
EOF
cat > /mnt/traw/etc/fstab <<'EOF'
/dev/gpt/atrium-sbroot	/	tessera	rw	0	0
EOF
cat > /mnt/traw/etc/rc.conf <<'EOF'
hostname="atrium-sb-amd64"
dumpdev="NO"
fsck_y_enable="NO"
background_fsck="NO"
growfs_enable="NO"
sendmail_enable="NONE"
sendmail_submit_enable="NO"
sendmail_outbound_enable="NO"
sendmail_msp_queue_enable="NO"
cron_enable="NO"
EOF
sed -i.bak -e 's#^root:[^:]*:#root::#' /mnt/traw/etc/master.passwd && rm -f /mnt/traw/etc/master.passwd.bak
pwd_mkdb -d /mnt/traw/etc -p /mnt/traw/etc/master.passwd
sync
umount /mnt/traw
"$D/tessera-fsck" /dev/vtbd1p2 >/tmp/fsck.log 2>&1
FSCK_RC=$?

# 2. UNSIGNED_RAW (/dev/vtbd2): ESP containing UNSIGNED BOOTX64.EFI
gpart destroy -F vtbd2 >/dev/null 2>&1 || true
gpart create -s gpt vtbd2
gpart add -t efi -s 64M -a 1m vtbd2
newfs_msdos -F 32 -c 1 /dev/vtbd2p1 >/dev/null 2>&1
mount -t msdosfs /dev/vtbd2p1 /mnt/esp
mkdir -p /mnt/esp/EFI/BOOT
cp "$D/loader_lua.unsigned.efi" /mnt/esp/EFI/BOOT/BOOTX64.EFI
umount /mnt/esp

# 3. NOMAN_RAW (/dev/vtbd3): Signed BOOTX64.EFI + kernel + loader.conf WITHOUT boot.manifest
gpart destroy -F vtbd3 >/dev/null 2>&1 || true
gpart create -s gpt vtbd3
gpart add -t efi -s 64M -a 1m vtbd3
gpart add -t freebsd-ufs -l atrium-sbnoman -a 1m vtbd3
newfs_msdos -F 32 -c 1 /dev/vtbd3p1 >/dev/null 2>&1
mount -t msdosfs /dev/vtbd3p1 /mnt/esp
mkdir -p /mnt/esp/EFI/BOOT /mnt/esp/efi/freebsd
cp "$D/loader_lua.signed.efi" /mnt/esp/EFI/BOOT/BOOTX64.EFI
printf 'currdev="disk0p2:"\n' > /mnt/esp/efi/freebsd/loader.env
umount /mnt/esp

newfs -U /dev/vtbd3p2 >/dev/null 2>&1
mount /dev/vtbd3p2 /mnt/noman
mkdir -p /mnt/noman/boot/kernel /mnt/noman/boot/modules
cp "$D/kernel" /mnt/noman/boot/kernel/kernel
cp "$D/tessera_fs.ko" /mnt/noman/boot/kernel/tessera_fs.ko
chmod 555 /mnt/noman/boot/kernel/kernel /mnt/noman/boot/kernel/tessera_fs.ko
cp -a /boot/lua /mnt/noman/boot/lua
cp -a /boot/defaults /mnt/noman/boot/defaults
cat > /mnt/noman/boot/loader.conf <<'EOF'
kernel="kernel"
module_path="/boot/kernel;/boot/modules"
console="comconsole,efi"
autoboot_delay="1"
EOF
umount /mnt/noman
sync
echo "PREP_DONE esp_has_kern=$ESP_HAS_KERN fsck_rc=$FSCK_RC"
"""
        b64 = base64.b64encode(prep_sh.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/prep.sh && chmod 755 /var/tmp/prep.sh", "WPREP", 60)
        prep_out = send_cmd(proc, reader, "sh /var/tmp/prep.sh", "RPREP", 360)
        (EVIDENCE_DIR / "prep-run.log").write_text(prep_out)
        m_prep = re.search(r"PREP_DONE esp_has_kern=(\d+) fsck_rc=(\d+)", prep_out)
        if m_prep and m_prep.group(1) == "0" and m_prep.group(2) == "0":
            add_row("prep_disks", 0, "built TARGET_RAW (Tessera / + signed BOOTX64.EFI + bundles), UNSIGNED_RAW, NOMAN_RAW")
        else:
            add_row("prep_disks", 1, f"prep failed: {prep_out[-400:]}")
        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=120)
        proc = None

    if PREP_RAW.exists():
        PREP_RAW.unlink()

    if len(rows) < 2 or rows[1][1] != 0:
        raise RuntimeError("Prep phase failed; aborting remaining boots")

    # Boot 1: Setup Mode + live /dev/efi enrolment (db -> KEK -> PK) + persistent --efivars
    vmm_boot1 = x86_common + [
        "--tpm-state", str(TPM_STATE_DIR),
        "--efivars", str(EFIVARS_FD),
        "--disk", str(TARGET_RAW),
    ]
    with open(EVIDENCE_DIR / "boot1-serial.log", "wb") as logf2:
        proc = subprocess.Popen(vmm_boot1, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader1 = SerialReader(proc, logf2)
        _, p0 = reader1.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader1.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p0)

        st_out = send_cmd(proc, reader1, "/usr/local/bin/atrium-tpm sb-status; printf 'KENV_SB=%s\\nKENV_SM=%s\\n' \"$(kenv atrium.efi.secure_boot)\" \"$(kenv atrium.efi.setup_mode)\"", "SBSTAT1", 60)
        if ("secure_boot: off" in st_out and "setup_mode: true" in st_out
                and "KENV_SB=0" in st_out and "KENV_SM=1" in st_out):
            add_row("boot1_setup_mode", 0, "Setup Mode active (secure_boot=off, setup_mode=true, kenv 0/1)")
        else:
            add_row("boot1_setup_mode", 1, f"unexpected Setup Mode status: {st_out}")

        enr_out = send_cmd(proc, reader1, "/usr/local/bin/atrium-tpm sb-enroll --from-bundle-dir /var/tmp/sb-bundles; echo ENROLL_RC=$?", "SBENR1", 60)
        if "ENROLL_RC=0" in enr_out and "setup_mode: false" in enr_out and "pk_present: true" in enr_out and "kek_present: true" in enr_out and "db_present: true" in enr_out:
            add_row("boot1_live_enroll", 0, "live /dev/efi sb-enroll db->KEK->PK transitioned SetupMode to false")
        else:
            add_row("boot1_live_enroll", 1, f"sb-enroll failed: {enr_out}")

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        b1_rc = proc.wait(timeout=120)
        proc = None

        ev_bytes = EFIVARS_FD.read_bytes() if EFIVARS_FD.exists() else b""
        if b1_rc == 0 and len(ev_bytes) == 1048576 and ev_bytes[0x28:0x2c] == b"_FVH":
            add_row("boot1_efivars_persisted", 0, "Boot 1 clean shutdown persisted 1 MiB --efivars (_FVH valid)")
        else:
            add_row("boot1_efivars_persisted", 1, f"efivars persistence invalid: rc={b1_rc} len={len(ev_bytes)} hdr={ev_bytes[0x28:0x2c]!r}")

    # Boot 2 (negative): unsigned BOOTX64.EFI rejected by OVMF-SB
    shutil.copy2(EFIVARS_FD, EFIVARS_NEG1)
    vmm_boot2 = x86_common + [
        "--efivars", str(EFIVARS_NEG1),
        "--disk", str(UNSIGNED_RAW),
    ]
    with open(EVIDENCE_DIR / "boot2-unsigned-serial.log", "wb") as logf3:
        proc = subprocess.Popen(vmm_boot2, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader2 = SerialReader(proc, logf3)
        try:
            reader2.wait_for(rb"BdsDxe: No bootable option|Access Denied|Security Violation|failed to load Boot|Press any key to enter the Boot Manager Menu", 60)
        except Exception:
            pass
        time.sleep(2)
        snap2 = reader2.snapshot()
        proc.terminate()
        proc.wait(timeout=15)
        proc = None
        reached_bsd = ("FreeBSD/amd64" in snap2 or "BTX loader" in snap2 or "login:" in snap2 or "atrium-boot:" in snap2)
        if not reached_bsd and ("BdsDxe:" in snap2 or "Access Denied" in snap2 or "Security Violation" in snap2 or "No bootable option" in snap2):
            add_row("boot2_unsigned_efi_rejected", 0, "OVMF-SB refused unsigned BOOTX64.EFI before loader execution")
        else:
            add_row("boot2_unsigned_efi_rejected", 1, f"unsigned EFI not rejected cleanly; tail: {snap2[-400:]}")

    # Boot 3 (negative): signed BOOTX64.EFI + unmanifested disk rejected by loader_lua.efi under SB
    shutil.copy2(EFIVARS_FD, EFIVARS_NEG2)
    vmm_boot3 = x86_common + [
        "--efivars", str(EFIVARS_NEG2),
        "--disk", str(NOMAN_RAW),
    ]
    with open(EVIDENCE_DIR / "boot3-noman-serial.log", "wb") as logf4:
        proc = subprocess.Popen(vmm_boot3, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader3 = SerialReader(proc, logf4)
        try:
            reader3.wait_for(rb"(?:FAIL-CLOSED|FFAAIILL--CCLLOOSSEEDD).*(?:can't load 'kernel'|ccaann''tt  llooaadd  ''kkeerrnneell'')", 60)
        except Exception:
            pass
        time.sleep(2)
        snap3 = reader3.snapshot()
        snap3_norm = re.sub(r"(.)\1", r"\1", snap3)
        proc.terminate()
        proc.wait(timeout=15)
        proc = None
        if (("FAIL-CLOSED: require_manifest=1 and no boot.manifest present" in snap3
                or "FAIL-CLOSED: require_manifest=1 and no boot.manifest present" in snap3_norm)
                and ("can't load 'kernel'" in snap3_norm or "Failed to load kernel" in snap3_norm)
                and "login:" not in snap3 and "Trying to mount root" not in snap3):
            add_row("boot3_unmanifested_refused", 0, "signed loader_lua.efi enforced require_manifest=1 under SecureBoot==1 and halted fail-closed")
        else:
            add_row("boot3_unmanifested_refused", 1, f"unmanifested boot refusal unexpected: {snap3[-400:]}")

    # Boot 4: Tier T cold boot off Tessera / with persisted --efivars + swtpm
    vmm_boot4 = x86_common + [
        "--tpm-state", str(TPM_STATE_DIR),
        "--efivars", str(EFIVARS_FD),
        "--disk", str(TARGET_RAW),
    ]
    with open(EVIDENCE_DIR / "boot4-tiert-serial.log", "wb") as logf5:
        proc = subprocess.Popen(vmm_boot4, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader4 = SerialReader(proc, logf5)
        _, p0 = reader4.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader4.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p0)

        verify_sh = r"""set -u
RES=/tmp/sb_verify.tsv
rm -f "$RES"
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; }

ROOT_MNT=$(mount -p | awk '$2 == "/" {print $1 ":" $3 ":" $4; exit}')
DF_FS=$(df -T / | awk 'NR==2 {print $2}')
if [ "$DF_FS" = "tessera" ] && echo "$ROOT_MNT" | grep -q '/dev/gpt/atrium-sbroot:tessera:rw'; then
    rec "boot4_cold_tessera_root" 0 "$ROOT_MNT"
else
    rec "boot4_cold_tessera_root" 1 "df=$DF_FS mnt=$ROOT_MNT"
fi

KSB=$(kenv -q atrium.efi.secure_boot || true)
KSM=$(kenv -q atrium.efi.setup_mode || true)
KMAN=$(kenv -q atrium.boot.manifest_verified || true)
KPCR9=$(kenv -q atrium.tpm.pcr9_measured || true)
if [ "$KSB" = "1" ] && [ "$KSM" = "0" ] && [ "$KMAN" = "1" ] && [ "$KPCR9" = "1" ]; then
    rec "boot4_loader_kenv" 0 "sb=$KSB setup=$KSM manifest=$KMAN pcr9=$KPCR9"
else
    rec "boot4_loader_kenv" 1 "sb=$KSB setup=$KSM manifest=$KMAN pcr9=$KPCR9"
fi

SBST=$(/usr/local/bin/atrium-tpm sb-status 2>&1)
if echo "$SBST" | grep -q '^secure_boot: on$' \
    && echo "$SBST" | grep -q '^setup_mode: false$' \
    && echo "$SBST" | grep -q '^pk_present: true$' \
    && echo "$SBST" | grep -q '^kek_present: true$' \
    && echo "$SBST" | grep -q '^db_present: true$'; then
    rec "boot4_sb_status" 0 "$(echo "$SBST" | tr '\n' ' ')"
else
    rec "boot4_sb_status" 1 "$SBST"
fi

PRB=$(/usr/local/bin/atrium-tpm probe 2>&1)
if echo "$PRB" | grep -q '^secure_boot: on$' \
    && echo "$PRB" | grep -q '^loader_measured: true$' \
    && echo "$PRB" | grep -q '^tier: T$'; then
    TIER_SUM=$(echo "$PRB" | grep -E '^(interface|secure_boot|loader_measured|tier):' | tr '\n' ' ')
    rec "boot4_tier_t_probe" 0 "$TIER_SUM"
else
    rec "boot4_tier_t_probe" 1 "$PRB"
fi

PCR_OUT=$(/usr/local/bin/sb-pcr-tool 2>&1)
PCR4=$(echo "$PCR_OUT" | sed -n 's/^PCR4=//p')
PCR7=$(echo "$PCR_OUT" | sed -n 's/^PCR7=//p')
LP9=$(echo "$PCR_OUT" | sed -n 's/^LIVE_PCR9=//p')
PM9=$(echo "$PCR_OUT" | sed -n 's/^PCR9_MATCH=//p')
ZERO64="0000000000000000000000000000000000000000000000000000000000000000"
FF64="ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff"
if [ "$PM9" = "1" ] && [ -n "$PCR4" ] && [ "$PCR4" != "$ZERO64" ] && [ "$PCR4" != "$FF64" ] \
    && [ -n "$PCR7" ] && [ "$PCR7" != "$ZERO64" ] && [ "$PCR7" != "$FF64" ] \
    && [ -n "$LP9" ] && [ "$LP9" != "$ZERO64" ]; then
    rec "boot4_pcr4_pcr7_pcr9" 0 "pcr4=$(echo "$PCR4" | cut -c1-16).. pcr7=$(echo "$PCR7" | cut -c1-16).. pcr9=$(echo "$LP9" | cut -c1-16).. match=$PM9"
else
    rec "boot4_pcr4_pcr7_pcr9" 1 "$PCR_OUT"
fi

REQ_SIG=$(sysctl -n kern.kld.require_sig 2>/dev/null || echo "")
if [ "$REQ_SIG" = "1" ] && ! kldload /var/tmp/rogue_unsigned.ko >/tmp/rogue.err 2>&1; then
    rec "boot4_kld_require_sig" 0 "kern.kld.require_sig=1 and rogue_unsigned.ko refused"
else
    rec "boot4_kld_require_sig" 1 "req_sig=$REQ_SIG err=$(cat /tmp/rogue.err 2>/dev/null)"
fi

DMESG_ERR=$(dmesg | grep -E 'panic:|fatal trap|instruction pointer|witness_' | wc -l | tr -d ' ')
echo "DMESG_ERR_COUNT=$DMESG_ERR"
cat "$RES"
"""
        b64v = base64.b64encode(verify_sh.encode()).decode()
        send_cmd(proc, reader4, f"printf '%s' '{b64v}' | b64decode -r > /var/tmp/verify.sh && chmod 755 /var/tmp/verify.sh", "WVER4", 60)
        ver_out = send_cmd(proc, reader4, "sh /var/tmp/verify.sh", "RVER4", 180)
        (EVIDENCE_DIR / "boot4-verify.log").write_text(ver_out)

        parsed_rows = {}
        for line in ver_out.splitlines():
            parts = line.split("|", 2)
            if len(parts) == 3 and parts[0].startswith("boot4_"):
                parsed_rows[parts[0]] = (int(parts[1]), parts[2])
        for key in (
            "boot4_cold_tessera_root",
            "boot4_loader_kenv",
            "boot4_sb_status",
            "boot4_tier_t_probe",
            "boot4_pcr4_pcr7_pcr9",
            "boot4_kld_require_sig",
        ):
            rc, msg = parsed_rows.get(key, (1, "missing check output"))
            add_row(key, rc, msg)

        dmesg_m = re.search(r"DMESG_ERR_COUNT=(\d+)", ver_out)
        dmesg_errs = int(dmesg_m.group(1)) if dmesg_m else 999

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        b4_rc = proc.wait(timeout=120)
        proc = None
        if b4_rc == 0 and dmesg_errs == 0:
            add_row("boot4_clean_poweroff", 0, "clean ACPI shutdown rc=0, 0 dmesg panics/traps")
        else:
            add_row("boot4_clean_poweroff", 1, f"shutdown rc={b4_rc} dmesg_errs={dmesg_errs}")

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
            UNSIGNED_RAW_NAME,
            NOMAN_RAW_NAME,
        ],
        text=True,
        capture_output=True,
    )
    leftover_raws = [p.name for p in VM_DIR.glob("*.raw") if p.name != BASE_RAW.name]
    if (clean.returncode == 0
            and not PREP_RAW.exists()
            and not TARGET_RAW.exists()
            and not UNSIGNED_RAW.exists()
            and not NOMAN_RAW.exists()
            and not TPM_STATE_DIR.exists()
            and not STAGE_TAR.exists()
            and not leftover_raws):
        add_row("disposable_vm_cleanup", 0, f"disposable-vm-cleanup.py removed temp disks and swtpm state; leftovers={leftover_raws}")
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
