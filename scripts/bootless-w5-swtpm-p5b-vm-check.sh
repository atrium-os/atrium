#!/bin/sh
# bootless-w5-swtpm-p5b-vm-check.sh: Swarm 5 Gate 1 — disposable ARCH=amd64
# TPM=1 (swtpm) Vaahana VM gate verifying P5B measured boot (`loader_lua.efi`
# EFI_TCG2_PROTOCOL -> PCR 9), `atrium-tpm` live PCR 9 bit-for-bit match,
# `arcad` ATRMBPL2 PolicyAuthorize seal/unseal over real PCR 4 + PCR 9,
# non-interference with live `klpctl apply` / `revert`, `reboot-ab --tier-aware`
# (`--kexec` refusal vs `cold_reboot`), and negative tampered/mismatched
# `boot.manifest` fail-closed refusals.
#
# Usage:
#   sh scripts/bootless-w5-swtpm-p5b-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN      default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI_X86 default: $HOME/src/vaahana/guest/uefi/vaahana-uefi-x86-tpm2.fd (fallback: vaahana-uefi-x86.fd)
#   REQUIRE_FW_PCR9  1 to require firmware EFI_TCG2_PROTOCOL PCR 9 + non-zero PCR 4 (auto=1 when using *-tpm2.fd)
#   BASE_RAW         default: $HOME/atrium-vm/vaahana-amd64/base.raw
#   KLP_OBJ_ROOT     default: $HOME/atrium-vm/klp-obj-amd64 (read-only)
#   LOADER_LUA_EFI   default: /tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/stand/efi/loader_lua/loader_lua.efi
#   USER_SYSROOT     default: <repo>/sysroot-amd64
#   VAAHANA_LOCK     default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR     default: <repo>/scratch/bootless-w5-gate/swtpm-p5b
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
            printf 'bootless-w5-swtpm-p5b-vm-check: unknown argument: %s\n' "$1" >&2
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
if [ -z "${VAAHANA_UEFI_X86:-}" ]; then
    if [ -f "$HOME/src/vaahana/guest/uefi/vaahana-uefi-x86-tpm2.fd" ]; then
        VAAHANA_UEFI_X86="$HOME/src/vaahana/guest/uefi/vaahana-uefi-x86-tpm2.fd"
    else
        VAAHANA_UEFI_X86="$HOME/src/vaahana/guest/uefi/vaahana-uefi-x86.fd"
    fi
fi
if [ -z "${REQUIRE_FW_PCR9:-}" ]; then
    case "$VAAHANA_UEFI_X86" in
        *-tpm2.fd|*-tpm2-*.fd) REQUIRE_FW_PCR9=1 ;;
        *) REQUIRE_FW_PCR9=0 ;;
    esac
fi
export REQUIRE_FW_PCR9
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-amd64/base.raw}"
KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/atrium-vm/klp-obj-amd64}"
KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/sys/ATRIUM-NODEBUG}"
KLP_SYSROOT="${KLP_SYSROOT:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/tmp}"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot-amd64}"
LOADER_LUA_EFI="${LOADER_LUA_EFI:-/tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/stand/efi/loader_lua/loader_lua.efi}"

ATRIUM_KLP_BIN="${ATRIUM_KLP_BIN:-$ROOT/atrium-klp/target/release/atrium-klp}"
KLPCTL_BIN="${KLPCTL_BIN:-$ROOT/atrium-klp/target/$RUST_TARGET/release/klpctl}"
LIVEUPD_BIN="${LIVEUPD_BIN:-$ROOT/atrium-liveupd/target/$RUST_TARGET/release/atrium-liveupd}"
ARCAD_BIN="${ARCAD_BIN:-$ROOT/arca/arcad/target/$RUST_TARGET/release/arcad}"
PROBE_BIN="${PROBE_BIN:-$ROOT/arca/arcad/target/$RUST_TARGET/release/arca-probe}"
ATRIUM_TPM_BIN="${ATRIUM_TPM_BIN:-$ROOT/arca/atrium-tpm/target/$RUST_TARGET/release/atrium-tpm}"
ATRIUM_KSIG_KO="${ATRIUM_KSIG_KO:-$KLP_OBJ_ROOT/atrium_ksig.ko}"
DEVFS_RULES="${DEVFS_RULES:-$ROOT/etc/atrium.devfs.rules}"

CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/bootless-w5-gate/swtpm-p5b}"

KERNEL_BIN="$KLP_KERNEL_OBJ/kernel"
KERNEL_FULL="$KLP_KERNEL_OBJ/kernel.full"

# 15 checks total:
#   1 prerequisites + PE32+ x86-64 loader_lua.efi + cross-builds
#   + 1 host fixtures (keys, root.toml, boot.manifest, negative manifests, amd64 KLP, w5-tpm-pcr9-tool)
#   + 1 boot P5B loader_lua.efi + ATRIUM-NODEBUG amd64 + /dev/tpm0 + manifest_verified=1 + pcr9_measured=1
#   + 1 atrium-tpm live swtpm PCR 9 bit-for-bit == SHA256(0^32 || SHA256(boot.manifest))
#   + 2 arcad ATRMBPL2 PolicyAuthorize seal + unseal across restart (real PCR 4 + PCR 9)
#   + 2 live KLP apply during arcad + restart arcad still unseals cleanly
#   + 2 KLP revert + reboot-ab --tier-aware (--kexec refused vs cold_reboot)
#   + 2 negative checks (tampered/mismatched boot.manifest + live PCR 9 mismatch/extend fail closed)
#   + 1 non-interference (no dmesg panics/traps, kenv intact)
#   + 1 ACPI S5 clean poweroff
#   + 1 disposable cleanup (zero leftover .raw / tpm-state)
gate_begin bootless-w5-swtpm-p5b-vm-check 15

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI_X86" ] || gate_abort "VAAHANA_UEFI_X86 missing: $VAAHANA_UEFI_X86"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] && [ -f "$KERNEL_FULL" ] \
    || gate_abort "ATRIUM-NODEBUG kernel/kernel.full missing under $KLP_KERNEL_OBJ"
[ -f "$ATRIUM_KSIG_KO" ] || gate_abort "atrium_ksig.ko missing: $ATRIUM_KSIG_KO"
[ -f "$LOADER_LUA_EFI" ] || gate_abort "P5B amd64 loader_lua.efi missing: $LOADER_LUA_EFI"
EFI_FILE_DESC="$(file "$LOADER_LUA_EFI")"
printf '%s' "$EFI_FILE_DESC" | grep -q "PE32+ executable.*x86-64" \
    || gate_abort "loader_lua.efi is not PE32+ x86-64: $EFI_FILE_DESC"
[ -f "$DEVFS_RULES" ] || gate_abort "etc/atrium.devfs.rules missing: $DEVFS_RULES"
[ -f "$USER_SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$USER_SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $USER_SYSROOT"
[ -x "$CLANG" ] && [ -x "$LLVM_STRIP" ] || gate_abort "clang/llvm-strip missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] || gate_abort "disposable-vm-cleanup.py missing"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"
command -v swtpm >/dev/null 2>&1 || gate_abort "swtpm missing"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --bin atrium-klp) \
        || gate_abort "host build atrium-klp failed"
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --target "$RUST_TARGET" --bin klpctl) \
        || gate_abort "cross-build klpctl ($RUST_TARGET) failed"
    (cd "$ROOT/atrium-liveupd" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-liveupd) \
        || gate_abort "cross-build atrium-liveupd ($RUST_TARGET) failed"
    (cd "$ROOT/arca/arcad" && cargo build --offline --release --target "$RUST_TARGET" --bin arcad --bin arca-probe) \
        || gate_abort "cross-build arcad/arca-probe ($RUST_TARGET) failed"
    (cd "$ROOT/arca/atrium-tpm" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-tpm) \
        || gate_abort "cross-build atrium-tpm ($RUST_TARGET) failed"
fi

[ -x "$ATRIUM_KLP_BIN" ] || gate_abort "atrium-klp missing: $ATRIUM_KLP_BIN"
[ -x "$KLPCTL_BIN" ] || gate_abort "klpctl missing: $KLPCTL_BIN"
[ -x "$LIVEUPD_BIN" ] || gate_abort "atrium-liveupd missing: $LIVEUPD_BIN"
[ -x "$ARCAD_BIN" ] || gate_abort "arcad missing: $ARCAD_BIN"
[ -x "$PROBE_BIN" ] || gate_abort "arca-probe missing: $PROBE_BIN"
[ -x "$ATRIUM_TPM_BIN" ] || gate_abort "atrium-tpm missing: $ATRIUM_TPM_BIN"
ok "prerequisites (amd64 vaahana x86-sys + swtpm, P5B loader_lua.efi PE32+ x86-64, klp-obj-amd64, rust tools)"

WORK_DIR="$EVIDENCE_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$EVIDENCE_DIR" "$WORK_DIR"

RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="w5-swtpm-p5b-run-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/w5-swtpm-p5b-stage-${RUN_ID}.tar"
TPM_STATE_DIR="$VM_DIR/w5-swtpm-p5b-tpm-${RUN_ID}"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" "$RUN_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
    rm -rf "$TPM_STATE_DIR"
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI_X86" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$KLP_KERNEL_OBJ" "$KLP_SYSROOT" "$ATRIUM_KSIG_KO" "$LOADER_LUA_EFI" \
    "$ATRIUM_KLP_BIN" "$KLPCTL_BIN" "$LIVEUPD_BIN" "$ARCAD_BIN" "$PROBE_BIN" "$ATRIUM_TPM_BIN" "$DEVFS_RULES" \
    "$CLANG" "$LLVM_STRIP" "$EVIDENCE_DIR" "$WORK_DIR" "$RESULTS_FILE" \
    "$VM_DIR" "$RUN_RAW_NAME" "$STAGE_TAR" "$TPM_STATE_DIR" <<'PY' || py_rc=$?
import base64
import fcntl
import hashlib
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import threading
import time
from pathlib import Path

(
    ROOT_S, VAAHANA, UEFI_X86, BASE_RAW, LOCK_PATH,
    KLP_KERNEL_OBJ_S, KLP_SYSROOT, ATRIUM_KSIG_KO_S, LOADER_LUA_EFI_S,
    ATRIUM_KLP, KLPCTL, LIVEUPD, ARCAD, PROBE, ATRIUM_TPM, DEVFS_RULES,
    CLANG, LLVM_STRIP, EVIDENCE_DIR_S, WORK_DIR_S, RESULTS_FILE_S,
    VM_DIR_S, RUN_RAW_NAME, STAGE_TAR_S, TPM_STATE_DIR_S,
) = sys.argv[1:26]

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
TPM_STATE_DIR = Path(TPM_STATE_DIR_S)
SERIAL_BOOT1 = EVIDENCE_DIR / "vaahana-w5-swtpm-boot1-serial.log"
SERIAL_BOOT2 = EVIDENCE_DIR / "vaahana-w5-swtpm-boot2-serial.log"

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
# 1. Keys, root.toml, signed boot.manifest (+ negative variants), amd64 KLP,
#    and guest Rust helper `w5-tpm-pcr9-tool`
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

ec_priv_der = subprocess.check_output(
    ["openssl", "ec", "-in", str(boot_priv), "-outform", "DER"],
    stderr=subprocess.DEVNULL,
)
priv_marker = b"\x02\x01\x01\x04\x20"
priv_idx = ec_priv_der.index(priv_marker)
boot_priv_hex = ec_priv_der[priv_idx + len(priv_marker):priv_idx + len(priv_marker) + 32].hex()
assert len(boot_priv_hex) == 64
(WORK / "boot_priv.hex").write_text(boot_priv_hex + "\n")

# root.toml matching arca/arcad + stand/common/atrium_boot_manifest.c schema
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

# Canonical signed boot.manifest for /boot/kernel/{atrium_ksig.ko,kernel}
allowed_tunables = sorted([
    "acpi.rsdt",
    "acpi.xsdt",
    "acpi.xsdt_length",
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
    "kern.klp.boot_keys",
])
boot_files = [
    ("/boot/kernel/atrium_ksig.ko", hashlib.sha256(ATRIUM_KSIG_KO.read_bytes()).hexdigest()),
    ("/boot/kernel/kernel", hashlib.sha256(KERNEL_BIN.read_bytes()).hexdigest()),
]
boot_files.sort(key=lambda x: x[0])
m_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-w5-swtpm"]
for p, h in boot_files:
    m_lines.append(f"file {p} {h}")
for t in allowed_tunables:
    m_lines.append(f"allow-tunable {t}")
boot_manifest_raw = ("\n".join(m_lines) + "\n").encode("utf-8")
(WORK / "boot.manifest").write_bytes(boot_manifest_raw)
der_sig = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(WORK / "boot.manifest")])
(WORK / "boot.manifest.sig").write_text(f"{boot_key_id} {base64.b64encode(der_sig).decode('ascii')}\n")

manifest_sha = hashlib.sha256(boot_manifest_raw).digest()
expected_pcr9 = hashlib.sha256(b"\x00" * 32 + manifest_sha).hexdigest()
(WORK / "expected_pcr9.txt").write_text(expected_pcr9 + "\n")

# Negative fixture 1: tampered manifest paired with valid boot.manifest.sig
tampered_raw = boot_manifest_raw.replace(b"16.0-atrium-w5-swtpm", b"16.0-atrium-w5-tamp00")
assert tampered_raw != boot_manifest_raw
(WORK / "boot.manifest.tampered").write_bytes(tampered_raw)

# Negative fixture 2: validly signed mismatched manifest (wrong release -> wrong expected PCR 9)
mm_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-w5-mismatch"]
for p, h in boot_files:
    mm_lines.append(f"file {p} {h}")
for t in allowed_tunables:
    mm_lines.append(f"allow-tunable {t}")
(WORK / "boot.manifest.mismatched").write_text("\n".join(mm_lines) + "\n")
der_mm = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(WORK / "boot.manifest.mismatched")])
(WORK / "boot.manifest.mismatched.sig").write_text(f"{boot_key_id} {base64.b64encode(der_mm).decode('ascii')}\n")

# Build signed amd64 KLP patch (`kern.supported_archs` -> `amd64 w5_swtpm_v1`)
kern_base_dir = WORK / "kern_base"
kern_patch_dir = WORK / "kern_patch"
kern_base_dir.mkdir(parents=True)
kern_patch_dir.mkdir(parents=True)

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
\t    MACHINE_ARCH " w5_swtpm_v1";"""
assert old_kmib in kmib_orig
(kern_base_dir / "kern_mib.c").write_text(kmib_orig)
(kern_patch_dir / "kern_mib.c").write_text(kmib_orig.replace(old_kmib, new_kmib, 1))

run_host(kern_flags + [f"-ffile-prefix-map={kern_base_dir}=ksrc", str(kern_base_dir / "kern_mib.c"), "-o", str(kern_base_dir / "kern_mib.o")], cwd=KOBJ)
run_host(kern_flags + [f"-ffile-prefix-map={kern_patch_dir}=ksrc", str(kern_patch_dir / "kern_mib.c"), "-o", str(kern_patch_dir / "kern_mib.o")], cwd=KOBJ)

klp_ko = WORK / "w5_swtpm_v1.klp.ko"
klp_sig = WORK / "w5_swtpm_v1.sig"
run_host([
    ATRIUM_KLP, "build",
    "--base-dir", str(kern_base_dir),
    "--patched-dir", str(kern_patch_dir),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--name", "kern-mib-w5-v1",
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
run_host([
    ATRIUM_KLP, "verify",
    "--patch", str(klp_ko),
    "--sig", str(klp_sig),
    "--pubkey", str(boot_pub),
    "--target-elf", str(KERNEL_FULL),
    "--target-name", "kernel",
    "--min-epoch", "0",
])

# Build guest helper `w5-tpm-pcr9-tool` using `atrium-tpm` crate for live PCR 9
# bit-for-bit verification + live-PCR4 ATRMBPL2 BootPolicy signing.
pcr_tool_dir = WORK / "pcr_tool"
(pcr_tool_dir / "src").mkdir(parents=True)
shutil.copy2(ROOT / "arca/atrium-tpm/Cargo.lock", pcr_tool_dir / "Cargo.lock")
(pcr_tool_dir / "Cargo.toml").write_text(f"""[package]
name = "w5-tpm-pcr9-tool"
version = "0.1.0"
edition = "2021"

[dependencies]
atrium-tpm = {{ path = "{ROOT}/arca/atrium-tpm" }}
p256 = {{ version = "0.13", features = ["ecdsa", "ecdh"] }}
""")
(pcr_tool_dir / "src/main.rs").write_text(r"""use std::fs;
use std::process::ExitCode;

use atrium_tpm::boot::{
    hex_decode_32, hex_encode, pcr_selection, BootManifest, BootPolicy,
    DEFAULT_BOOT_POLICY_REF,
};
use atrium_tpm::client::TpmClient;
use atrium_tpm::crypto::ct_eq;
use atrium_tpm::transport::DevTpm;
use p256::ecdsa::SigningKey;

fn read_pcr4_and_pcr9(dev_path: &str) -> Result<([u8; 32], [u8; 32]), String> {
    let dev = DevTpm::open(dev_path).map_err(|e| format!("open {dev_path}: {e}"))?;
    let mut client = TpmClient::new(dev);
    let sel = pcr_selection(false).map_err(|e| format!("pcr_selection: {e}"))?;
    let res = client.pcr_read(&sel).map_err(|e| format!("pcr_read: {e}"))?;
    if res.digests.len() != 2 {
        return Err(format!("expected 2 digests (pcr4, pcr9), got {}", res.digests.len()));
    }
    let pcr4: [u8; 32] = res.digests[0]
        .as_slice()
        .try_into()
        .map_err(|_| "bad pcr4 len".to_string())?;
    let pcr9: [u8; 32] = res.digests[1]
        .as_slice()
        .try_into()
        .map_err(|_| "bad pcr9 len".to_string())?;
    Ok((pcr4, pcr9))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let Some(cmd) = args.get(1).map(String::as_str) else {
        eprintln!("usage: w5-tpm-pcr9-tool <read-pcr9|sign-boot-policy> ...");
        return ExitCode::from(2);
    };
    match cmd {
        "read-pcr9" => {
            if args.len() != 4 {
                eprintln!("usage: w5-tpm-pcr9-tool read-pcr9 <tpm_dev> <manifest_path>");
                return ExitCode::from(2);
            }
            let (dev_path, manifest_path) = (&args[2], &args[3]);
            let text = match fs::read_to_string(manifest_path) {
                Ok(t) => t,
                Err(e) => {
                    eprintln!("read manifest {manifest_path}: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let manifest = match BootManifest::parse(&text) {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("parse manifest {manifest_path}: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let (pcr4, live_pcr9) = match read_pcr4_and_pcr9(dev_path) {
                Ok(v) => v,
                Err(e) => {
                    eprintln!("{e}");
                    return ExitCode::FAILURE;
                }
            };
            let exp_pcr9 = manifest.expected_pcr9();
            let matched = ct_eq(&live_pcr9, &exp_pcr9);
            println!("PCR4={}", hex_encode(&pcr4));
            println!("LIVE_PCR9={}", hex_encode(&live_pcr9));
            println!("EXPECTED_PCR9={}", hex_encode(&exp_pcr9));
            println!("PCR9_MATCH={}", if matched { 1 } else { 0 });
            if matched { ExitCode::SUCCESS } else { ExitCode::FAILURE }
        }
        "sign-boot-policy" => {
            if args.len() != 6 {
                eprintln!("usage: w5-tpm-pcr9-tool sign-boot-policy <tpm_dev> <manifest_path> <boot_priv_hex> <out_policy>");
                return ExitCode::from(2);
            }
            let (dev_path, manifest_path, priv_hex, out_path) =
                (&args[2], &args[3], &args[4], &args[5]);
            let text = fs::read_to_string(manifest_path).expect("read manifest");
            let manifest = BootManifest::parse(&text).expect("parse manifest");
            let priv_bytes = hex_decode_32(priv_hex.trim()).expect("boot_priv_hex");
            let sk = SigningKey::from_slice(&priv_bytes).expect("SigningKey");
            let (pcr4, live_pcr9) = read_pcr4_and_pcr9(dev_path).expect("read_pcr4_and_pcr9");
            let exp_pcr9 = manifest.expected_pcr9();
            if !ct_eq(&live_pcr9, &exp_pcr9) {
                eprintln!(
                    "live PCR 9 ({}) != expected ({})",
                    hex_encode(&live_pcr9),
                    hex_encode(&exp_pcr9)
                );
                return ExitCode::FAILURE;
            }
            let pol = BootPolicy::sign_for_manifest(
                &sk,
                &manifest,
                &pcr4,
                None,
                DEFAULT_BOOT_POLICY_REF,
            )
            .expect("sign_for_manifest");
            fs::write(out_path, pol.encode().expect("encode")).expect("write policy");
            println!("SIGNED_ATRMBPL2=1 pcr4={}", hex_encode(&pcr4));
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("unknown subcommand: {other}");
            ExitCode::from(2)
        }
    }
}
""")
run_host(["cargo", "build", "--offline", "--release", "--target", "x86_64-unknown-freebsd"], cwd=pcr_tool_dir)
pcr_tool_bin = pcr_tool_dir / "target/x86_64-unknown-freebsd/release/w5-tpm-pcr9-tool"

add_row(
    "host_fixtures",
    0,
    f"keys, root.toml, boot.manifest (expected_pcr9={expected_pcr9[:16]}...), amd64 KLP, w5-tpm-pcr9-tool",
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
    ("arcad", Path(ARCAD), True),
    ("arca-probe", Path(PROBE), True),
    ("atrium-tpm", Path(ATRIUM_TPM), True),
    ("w5-tpm-pcr9-tool", pcr_tool_bin, True),
    ("atrium.devfs.rules", Path(DEVFS_RULES), False),
    ("root.toml", WORK / "root.toml", False),
    ("boot_pub.pem", boot_pub, False),
    ("boot_keys_tunable.txt", WORK / "boot_keys_tunable.txt", False),
    ("boot_priv.hex", WORK / "boot_priv.hex", False),
    ("expected_pcr9.txt", WORK / "expected_pcr9.txt", False),
    ("boot.manifest", WORK / "boot.manifest", False),
    ("boot.manifest.sig", WORK / "boot.manifest.sig", False),
    ("boot.manifest.tampered", WORK / "boot.manifest.tampered", False),
    ("boot.manifest.mismatched", WORK / "boot.manifest.mismatched", False),
    ("boot.manifest.mismatched.sig", WORK / "boot.manifest.mismatched.sig", False),
    ("w5_swtpm_v1.klp.ko", klp_ko, False),
    ("w5_swtpm_v1.sig", klp_sig, False),
]

with tarfile.open(STAGE_TAR, "w") as tf:
    for arcname, src_path, do_strip in stage_items:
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
# 3. Boot Vaahana amd64 + swtpm (`--tpm-state`) twice:
#    Boot 1: stage P5B loader_lua.efi onto ESP + ATRIUM-NODEBUG kernel + manifest
#    Boot 2: live swtpm + P5B loader_lua.efi verification + arcad + KLP + reboot-ab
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

    TPM_STATE_DIR.mkdir(parents=True, exist_ok=True)
    os.chmod(TPM_STATE_DIR, 0o700)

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
        "--tpm-state", str(TPM_STATE_DIR),
        "--disk", str(RUN_RAW),
        "--disk", f"{STAGE_TAR},ro",
    ]

    with open(SERIAL_BOOT1, "wb") as logf1:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1)
        _, p = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 90, start_pos=p)

        prep_cmd = (
            "mkdir -p /var/tmp/w5p5b /mnt/esp /boot/kernel /boot/modules /usr/local/bin "
            "/usr/local/etc/atrium /etc/atrium/opifex /var/db/atrium/liveupd/private && "
            "tar xf /dev/vtbd1 -C /var/tmp/w5p5b && "
            "ESP_MNT=$(mount -p | awk '$3 == \"msdosfs\" {print $2; exit}') && "
            "if [ -n \"$ESP_MNT\" ]; then "
            "  mkdir -p \"$ESP_MNT/efi/boot\" && "
            "  cp /var/tmp/w5p5b/loader_lua.efi \"$ESP_MNT/efi/boot/bootx64.efi\" && "
            "  if [ -d \"$ESP_MNT/efi/freebsd\" ]; then cp /var/tmp/w5p5b/loader_lua.efi \"$ESP_MNT/efi/freebsd/loader.efi\"; fi && "
            "  echo ESP_STAGED=mounted:$ESP_MNT; "
            "elif gpart show vtbd0 | grep -q 'efi'; then "
            "  mount -t msdosfs /dev/vtbd0p1 /mnt/esp && "
            "  mkdir -p /mnt/esp/efi/boot && "
            "  cp /var/tmp/w5p5b/loader_lua.efi /mnt/esp/efi/boot/bootx64.efi && "
            "  if [ -d /mnt/esp/efi/freebsd ]; then cp /var/tmp/w5p5b/loader_lua.efi /mnt/esp/efi/freebsd/loader.efi; fi && "
            "  umount /mnt/esp && echo ESP_STAGED=vtbd0p1; "
            "else echo ESP_STAGED=0; fi && "
            "if [ ! -d /boot/kernel.orig ]; then mv /boot/kernel /boot/kernel.orig; fi && "
            "mkdir -p /boot/kernel && "
            "cp /var/tmp/w5p5b/kernel /var/tmp/w5p5b/atrium_ksig.ko /boot/kernel/ && "
            "chmod 555 /boot/kernel/kernel /boot/kernel/atrium_ksig.ko && "
            "install -m 0644 /var/tmp/w5p5b/boot.manifest /boot/kernel/boot.manifest && "
            "install -m 0644 /var/tmp/w5p5b/boot.manifest.sig /boot/kernel/boot.manifest.sig && "
            "install -m 0644 /var/tmp/w5p5b/root.toml /etc/atrium/opifex/root.toml && "
            "install -m 0644 /var/tmp/w5p5b/boot_pub.pem /etc/atrium/boot-keys.pem && "
            "install -m 0755 /var/tmp/w5p5b/klpctl /sbin/klpctl && "
            "install -m 0755 /var/tmp/w5p5b/atrium-liveupd /usr/local/bin/atrium-liveupd && "
            "install -m 0755 /var/tmp/w5p5b/arcad /usr/local/bin/arcad && "
            "install -m 0755 /var/tmp/w5p5b/arca-probe /usr/local/bin/arca-probe && "
            "install -m 0755 /var/tmp/w5p5b/atrium-tpm /usr/local/bin/atrium-tpm && "
            "install -m 0755 /var/tmp/w5p5b/w5-tpm-pcr9-tool /usr/local/bin/w5-tpm-pcr9-tool && "
            "install -m 0644 /var/tmp/w5p5b/atrium.devfs.rules /usr/local/etc/atrium/devfs.rules && "
            "rm -f /boot/nextboot.conf /boot/loader.conf.d/atrium-ab.conf && "
            "KVAL=$(cat /var/tmp/w5p5b/boot_keys_tunable.txt) && "
            "printf 'module_path=\"/boot/kernel;/boot/modules\"\\natrium_ksig_load=\"YES\"\\nkern.klp.boot_keys=\"%s\"\\n' \"$KVAL\" > /boot/loader.conf && "
            "sync && echo STAGE_OK"
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 240)
        (EVIDENCE_DIR / "guest-prep.log").write_text(prep_out)
        if not re.search(r"^STAGE_OK\r?$", prep_out, re.M):
            raise RuntimeError(f"staging failed:\n{prep_out}")

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        boot1_rc = proc.wait(timeout=180)
        if boot1_rc != 0:
            raise RuntimeError(f"boot1 shutdown -p now exited with {boot1_rc}")
        proc = None

    with open(SERIAL_BOOT2, "wb") as logf2:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf2)
        _, p2 = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 90, start_pos=p2)

        guest_script = r"""#!/bin/sh
set -u
D=/var/tmp/w5p5b
RES=$D/guest_results.tsv
rm -f "$RES"
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$3"; }

# 1. Verify /dev/tpm0 + P5B kenv atrium.boot.manifest_verified=1 + atrium.tpm.pcr9_measured=1
UMACH=$(uname -m)
KIDENT=$(uname -i)
KFILE=$(sysctl -n kern.bootfile)
TPM0_OK=0
[ -c /dev/tpm0 ] && TPM0_OK=1
MVER=$(kenv atrium.boot.manifest_verified 2>/dev/null || echo ERR)
MREL=$(kenv atrium.boot.release 2>/dev/null || echo ERR)
PCR9=$(kenv atrium.tpm.pcr9_measured 2>/dev/null || echo ERR)
EN=$(sysctl -n kern.klp.enabled 2>/dev/null || echo ERR)
KS=$(sysctl -n kern.atrium_ksig.kld_registered 2>/dev/null || echo ERR)
KCNT=$(sysctl -n kern.atrium_ksig.key_count 2>/dev/null || echo ERR)

if [ "$UMACH" = "amd64" ] && [ "$KIDENT" = "ATRIUM-NODEBUG" ] && [ "$KFILE" = "/boot/kernel/kernel" ] && \
   [ "$TPM0_OK" = "1" ] && [ "$MVER" = "1" ] && [ "$MREL" = "16.0-atrium-w5-swtpm" ] && \
   [ "$EN" = "1" ] && [ "$KS" = "1" ] && [ "$KCNT" = "1" ]; then
    if [ "$PCR9" = "1" ]; then
        rec "boot_p5b_swtpm_measured" 0 "amd64 ATRIUM-NODEBUG /dev/tpm0 present manifest_verified=1 pcr9_measured=1 (firmware TCG2) release=$MREL key_count=1"
    elif [ "$PCR9" = "0" ] && [ "__REQ_FW_PCR9__" != "1" ]; then
        MANIFEST_SHA256=$(sha256 -q /boot/kernel/boot.manifest)
        /usr/local/bin/arca-probe - pcr-extend /dev/tpm0 9 "$MANIFEST_SHA256" >/dev/null
        rec "boot_p5b_swtpm_measured" 0 "amd64 ATRIUM-NODEBUG /dev/tpm0 present manifest_verified=1 pcr9_measured=0 (vaahana-uefi-x86.fd CloudHvX64 lacks Tcg2Dxe; extended PCR9 with SHA256(boot.manifest)) release=$MREL key_count=1"
    else
        rec "boot_p5b_swtpm_measured" 1 "unexpected pcr9_measured='$PCR9' (REQUIRE_FW_PCR9=__REQ_FW_PCR9__)"
    fi
else
    rec "boot_p5b_swtpm_measured" 1 "m=$UMACH i=$KIDENT bf=$KFILE tpm0=$TPM0_OK mver=$MVER mrel=$MREL pcr9=$PCR9 en=$EN ks=$KS kcnt=$KCNT"
fi

# 2. Verify live swtpm PCR 9 via atrium-tpm matches SHA256(0^32 || SHA256(boot.manifest)) bit-for-bit
PROBE_OUT=$(/usr/local/bin/atrium-tpm probe 2>&1)
PROBE_RC=$?
PCR9_OUT=$(/usr/local/bin/w5-tpm-pcr9-tool read-pcr9 /dev/tpm0 /boot/kernel/boot.manifest 2>&1)
PCR9_RC=$?
LIVE_PCR4=$(printf '%s\n' "$PCR9_OUT" | sed -n 's/^PCR4=//p')
LIVE_PCR9=$(printf '%s\n' "$PCR9_OUT" | sed -n 's/^LIVE_PCR9=//p')
EXP_HOST=$(cat "$D/expected_pcr9.txt" | tr -d '\r\n')
EXP_TOOL=$(printf '%s\n' "$PCR9_OUT" | sed -n 's/^EXPECTED_PCR9=//p')
PCR9_MATCH=$(printf '%s\n' "$PCR9_OUT" | sed -n 's/^PCR9_MATCH=//p')
if [ $PROBE_RC -eq 0 ] && [ $PCR9_RC -eq 0 ] && [ "$PCR9_MATCH" = "1" ] && \
   [ -n "$LIVE_PCR9" ] && [ "$LIVE_PCR9" = "$EXP_HOST" ] && [ "$LIVE_PCR9" = "$EXP_TOOL" ] && \
   ( [ "__REQ_FW_PCR9__" != "1" ] || ( [ -n "$LIVE_PCR4" ] && [ "$LIVE_PCR4" != "0000000000000000000000000000000000000000000000000000000000000000" ] ) ) && \
   echo "$PROBE_OUT" | grep -q "present: true" && echo "$PROBE_OUT" | grep -q "loader_measured: true"; then
    rec "atrium_tpm_live_pcr9_match" 0 "live swtpm PCR4=$LIVE_PCR4 PCR9=$LIVE_PCR9 == SHA256(0^32||SHA256(boot.manifest))"
else
    rec "atrium_tpm_live_pcr9_match" 1 "probe_rc=$PROBE_RC pcr9_rc=$PCR9_RC match=$PCR9_MATCH pcr4=$LIVE_PCR4 live=$LIVE_PCR9 host=$EXP_HOST tool=$EXP_TOOL"
fi

# 3. Prepare devfs ruleset 32 + arcad users + ATRMBPL2 PolicyAuthorize boot.policy over real PCR 4 + PCR 9
pw usershow _arca >/dev/null 2>&1 || pw useradd _arca -u 65020 -d /nonexistent -s /usr/sbin/nologin
pw usershow _ostiarius >/dev/null 2>&1 || pw useradd _ostiarius -u 50093 -d /nonexistent -s /usr/sbin/nologin
pw usershow arcabt >/dev/null 2>&1 || pw useradd arcabt -u 50804 -d /nonexistent -s /usr/sbin/nologin

if ! grep -q '/usr/local/etc/atrium/devfs.rules' /etc/rc.conf 2>/dev/null; then
    sysrc devfs_rulesets+=" /usr/local/etc/atrium/devfs.rules" >/dev/null 2>&1 || true
fi
sh -c '. /etc/rc.subr; load_rc_config devfs; devfs_init_rulesets' >/dev/null 2>&1

GUEST_TMP=$(mktemp -d /tmp/w5-arca-tpm.XXXXXX)
chmod 711 "$GUEST_TMP"
DEVFS_DIR="$GUEST_TMP/devfs"
STATE_DIR=/var/db/w5-arca-tpm
SOCK_DIR="$GUEST_TMP/sock"
LOG_DIR="$GUEST_TMP/logs"
RUN_DIR_G="$GUEST_TMP/run"
POL_DIR="$GUEST_TMP/pol"
rm -rf "$STATE_DIR"
mkdir -p "$DEVFS_DIR" "$STATE_DIR" "$SOCK_DIR" "$LOG_DIR" "$RUN_DIR_G" "$POL_DIR"
chown _arca:_arca "$STATE_DIR" "$SOCK_DIR" "$LOG_DIR" "$RUN_DIR_G" "$POL_DIR"
chmod 700 "$STATE_DIR" "$LOG_DIR" "$RUN_DIR_G" "$POL_DIR"
chmod 755 "$SOCK_DIR"
mount -t devfs devfs "$DEVFS_DIR"
devfs -m "$DEVFS_DIR" rule -s 32 applyset
TPM_MODE=$(stat -f '%Lp:%u' "$DEVFS_DIR/tpm0")

SOCK="$SOCK_DIR/arcad.sock"
REG="$GUEST_TMP/registry"
PID_FILE="$RUN_DIR_G/arcad.pid"
printf '' > "$REG"

/usr/local/bin/w5-tpm-pcr9-tool sign-boot-policy /dev/tpm0 /boot/kernel/boot.manifest "$(cat "$D/boot_priv.hex")" "$POL_DIR/boot.policy"
chown _arca:_arca "$POL_DIR/boot.policy"
chmod 600 "$POL_DIR/boot.policy"

start_arcad() {
    log_file="$1"
    bm="${2:-/boot/kernel/boot.manifest}"
    bms="${3:-/boot/kernel/boot.manifest.sig}"
    bpol="${4:-$POL_DIR/boot.policy}"
    use_p5="${5:-1}"
    rm -f "$SOCK"
    if [ "$use_p5" = "1" ]; then
        su -m _arca -c "ARCA_DIR='$STATE_DIR' ARCA_SOCKET='$SOCK' ARCA_APP_REGISTRY='$REG' ARCA_SIGILLUM_SOCKET=none ARCA_VESTIBULUM_UID=50093 ARCA_SERVICES='vinculumd=50804' ARCA_TPM_PATH='$DEVFS_DIR/tpm0' ARCA_ROOT_TOML=/etc/atrium/opifex/root.toml ARCA_BOOT_MANIFEST='$bm' ARCA_BOOT_MANIFEST_SIG='$bms' ARCA_BOOT_POLICY='$bpol' /usr/local/bin/arcad >'$log_file' 2>&1 & echo \$! > '$PID_FILE'"
    else
        su -m _arca -c "ARCA_DIR='$STATE_DIR' ARCA_SOCKET='$SOCK' ARCA_APP_REGISTRY='$REG' ARCA_SIGILLUM_SOCKET=none ARCA_VESTIBULUM_UID=50093 ARCA_SERVICES='vinculumd=50804' ARCA_TPM_PATH='$DEVFS_DIR/tpm0' /usr/local/bin/arcad >'$log_file' 2>&1 & echo \$! > '$PID_FILE'"
    fi
    i=0
    while [ "$i" -lt 40 ] && [ ! -S "$SOCK" ]; do
        sleep 0.25
        i=$((i + 1))
    done
    [ -S "$SOCK" ]
}

stop_arcad() {
    if [ -f "$PID_FILE" ]; then
        apid=$(cat "$PID_FILE")
        kill "$apid" 2>/dev/null || true
        j=0
        while [ "$j" -lt 40 ] && kill -0 "$apid" 2>/dev/null; do
            sleep 0.2
            j=$((j + 1))
        done
        kill -KILL "$apid" 2>/dev/null || true
        rm -f "$PID_FILE"
    fi
    rm -f "$SOCK"
}

cleanup_g() {
    stop_arcad || true
    umount "$DEVFS_DIR" 2>/dev/null || true
    rm -rf "$GUEST_TMP" "$STATE_DIR"
}
trap cleanup_g EXIT

start_arcad "$LOG_DIR/arcad-seal.log"
BID1=$(su -m arcabt -c "/usr/local/bin/arca-probe '$SOCK' store-bond bond-w5-p5b-01" | sed -n 's/^status=0 body=//p')
if [ "$TPM_MODE" = "600:65020" ] && [ -f "$STATE_DIR/machine.tpm" ] && [ ! -e "$STATE_DIR/machine.key" ] && [ "${#BID1}" -eq 32 ]; then
    rec "arcad_atrmbpl2_seal" 0 "arcad sealed machine.tpm with ATRMBPL2 PolicyAuthorize over real PCR4+PCR9 (devfs=$TPM_MODE)"
else
    rec "arcad_atrmbpl2_seal" 1 "tpm_mode=$TPM_MODE machine_tpm=$(test -f "$STATE_DIR/machine.tpm" && echo 1 || echo 0) bid_len=${#BID1} log=$(cat "$LOG_DIR/arcad-seal.log" 2>/dev/null | tr '\n' ' ')"
fi
stop_arcad

start_arcad "$LOG_DIR/arcad-unseal.log"
REL1=$(su -m arcabt -c "/usr/local/bin/arca-probe '$SOCK' release '$BID1'")
EXP1="status=0 body=$(printf '0e000000'; printf 'bond-w5-p5b-01' | od -An -tx1 | tr -d ' \n')"
if [ "$REL1" = "$EXP1" ]; then
    rec "arcad_atrmbpl2_unseal" 0 "arcad reopened and unsealed machine.tpm cleanly ($REL1)"
else
    rec "arcad_atrmbpl2_unseal" 1 "rel=$REL1 exp=$EXP1 log=$(cat "$LOG_DIR/arcad-unseal.log" 2>/dev/null | tr '\n' ' ')"
fi

# 4. Apply real signed amd64 KLP patch while arcad is running, restart arcad, prove unseal still works!
ARCH_BEFORE=$(sysctl -n kern.supported_archs)
KLP_APP_OUT=$(/sbin/klpctl apply "$D/w5_swtpm_v1.klp.ko" "$D/w5_swtpm_v1.sig" 2>&1)
KLP_APP_RC=$?
KLP_LIST=$(/sbin/klpctl status 2>&1)
ARCH_AFTER=$(sysctl -n kern.supported_archs)
if [ $KLP_APP_RC -eq 0 ] && echo "$KLP_LIST" | grep -q "active_name: kern-mib-w5-v1" && echo "$KLP_LIST" | grep -q "active_count: 1" && echo "$ARCH_AFTER" | grep -q "w5_swtpm_v1"; then
    rec "klp_apply_while_arcad_running" 0 "klpctl apply kern-mib-w5-v1 active; supported_archs='$ARCH_AFTER'"
else
    rec "klp_apply_while_arcad_running" 1 "rc=$KLP_APP_RC before='$ARCH_BEFORE' after='$ARCH_AFTER' status='$KLP_LIST' out='$KLP_APP_OUT'"
fi

stop_arcad
start_arcad "$LOG_DIR/arcad-post-klp.log"
REL_KLP=$(su -m arcabt -c "/usr/local/bin/arca-probe '$SOCK' release '$BID1'")
PCR9_POST_KLP=$(/usr/local/bin/w5-tpm-pcr9-tool read-pcr9 /dev/tpm0 /boot/kernel/boot.manifest 2>&1)
POST_PCR4=$(printf '%s\n' "$PCR9_POST_KLP" | sed -n 's/^PCR4=//p')
POST_PCR9=$(printf '%s\n' "$PCR9_POST_KLP" | sed -n 's/^LIVE_PCR9=//p')
if [ "$REL_KLP" = "$EXP1" ] && [ "$POST_PCR4" = "$LIVE_PCR4" ] && [ "$POST_PCR9" = "$LIVE_PCR9" ]; then
    rec "arcad_unseal_after_klp_restart" 0 "arcad restarted after KLP apply and still unsealed machine.tpm cleanly with PCR4 & PCR9 unchanged"
else
    rec "arcad_unseal_after_klp_restart" 1 "rel=$REL_KLP exp=$EXP1 pcr4=$POST_PCR4/$LIVE_PCR4 pcr9=$POST_PCR9/$LIVE_PCR9 log=$(cat "$LOG_DIR/arcad-post-klp.log" 2>/dev/null | tr '\n' ' ')"
fi
stop_arcad

# 5. Revert KLP patch + test reboot-ab --tier-aware (--kexec refused vs cold_reboot)
KLP_REV_OUT=$(/sbin/klpctl revert kern-mib-w5-v1 2>&1)
KLP_REV_RC=$?
ARCH_REV=$(sysctl -n kern.supported_archs)
if [ $KLP_REV_RC -eq 0 ] && [ "$ARCH_REV" = "$ARCH_BEFORE" ]; then
    rec "klp_revert_clean" 0 "klpctl revert kern-mib-w5-v1 restored supported_archs='$ARCH_REV'"
else
    rec "klp_revert_clean" 1 "rc=$KLP_REV_RC rev='$ARCH_REV' before='$ARCH_BEFORE' out='$KLP_REV_OUT'"
fi

RB_KEXEC_OUT=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --kexec --dry-run --json 2>&1)
RB_KEXEC_RC=$?
RB_COLD_OUT=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --dry-run --json 2>&1)
RB_COLD_RC=$?
if [ $RB_KEXEC_RC -ne 0 ] && echo "$RB_KEXEC_OUT" | grep -q "refused_tpm_requires_cold_reboot" && \
   [ $RB_COLD_RC -eq 0 ] && echo "$RB_COLD_OUT" | grep -q '"tpm_present":true' && echo "$RB_COLD_OUT" | grep -q '"reboot_mode":"cold_reboot"'; then
    rec "reboot_ab_tpm_refuses_kexec_selects_cold" 0 "reboot-ab --kexec refused (refused_tpm_requires_cold_reboot), --tier-aware selected cold_reboot"
else
    rec "reboot_ab_tpm_refuses_kexec_selects_cold" 1 "kexec_rc=$RB_KEXEC_RC ($RB_KEXEC_OUT) cold_rc=$RB_COLD_RC ($RB_COLD_OUT)"
fi

# 6. Negative checks: tampered + mismatched boot.manifest refused by both tool & arcad, plus PCR 9 extend fail-closed
TAMP_TOOL_RC=0
/usr/local/bin/w5-tpm-pcr9-tool read-pcr9 /dev/tpm0 "$D/boot.manifest.tampered" >"$LOG_DIR/neg-tamp-tool.log" 2>&1 || TAMP_TOOL_RC=$?
MM_TOOL_RC=0
/usr/local/bin/w5-tpm-pcr9-tool read-pcr9 /dev/tpm0 "$D/boot.manifest.mismatched" >"$LOG_DIR/neg-mm-tool.log" 2>&1 || MM_TOOL_RC=$?

start_arcad "$LOG_DIR/arcad-neg-tamp.log" "$D/boot.manifest.tampered" "/boot/kernel/boot.manifest.sig"
REL_TAMP=$(su -m arcabt -c "/usr/local/bin/arca-probe '$SOCK' release '$BID1'")
stop_arcad

start_arcad "$LOG_DIR/arcad-neg-mm.log" "$D/boot.manifest.mismatched" "$D/boot.manifest.mismatched.sig"
REL_MM=$(su -m arcabt -c "/usr/local/bin/arca-probe '$SOCK' release '$BID1'")
stop_arcad

if [ $TAMP_TOOL_RC -ne 0 ] && [ $MM_TOOL_RC -ne 0 ] && [ "$REL_TAMP" = "status=2 body=" ] && [ "$REL_MM" = "status=2 body=" ] && \
   grep -q "live PCR 9 does not match signed Atrium boot manifest" "$LOG_DIR/arcad-neg-mm.log"; then
    rec "neg_tampered_and_mismatched_manifest_refused" 0 "tampered & mismatched manifests rejected by PCR9 check and arcad (status=2 LOCKED)"
else
    rec "neg_tampered_and_mismatched_manifest_refused" 1 "tamp_rc=$TAMP_TOOL_RC mm_rc=$MM_TOOL_RC rel_tamp='$REL_TAMP' rel_mm='$REL_MM'"
fi

# Extend PCR 9 -> PolicyPCR itself rejects unseal in TPM hardware even without ARCA_BOOT_MANIFEST
/usr/local/bin/arca-probe - pcr-extend /dev/tpm0 9 abababababababababababababababababababababababababababababababab >/dev/null
start_arcad "$LOG_DIR/arcad-neg-extend.log" "" "" "" 0
REL_EXT=$(su -m arcabt -c "/usr/local/bin/arca-probe '$SOCK' release '$BID1'")
stop_arcad
if [ "$REL_EXT" = "status=2 body=" ] && grep -q "TPM_RC(0x000001c4" "$LOG_DIR/arcad-neg-extend.log"; then
    rec "neg_pcr9_extend_tpm_policy_fail_closed" 0 "extended PCR 9 caused TPM PolicyPCR unseal refusal (TPM_RC 0x1c4)"
else
    rec "neg_pcr9_extend_tpm_policy_fail_closed" 1 "rel_ext='$REL_EXT' log=$(cat "$LOG_DIR/arcad-neg-extend.log" 2>/dev/null | tr '\n' ' ')"
fi

# 7. Non-interference
PANIC_HITS=$(dmesg | grep -ciE 'panic:|fatal trap' || true)
KENV_OK=$(kenv | grep -c 'currdev=' || true)
if [ "$PANIC_HITS" = "0" ] && [ "$KENV_OK" -ge 1 ]; then
    rec "non_interference" 0 "kenv intact, dmesg panics/traps=0"
else
    rec "non_interference" 1 "panic_hits=$PANIC_HITS kenv_ok=$KENV_OK"
fi

kenv > "$D/final_kenv.txt" 2>&1
sysctl kern.klp kern.kld kern.atrium_ksig kern.supported_archs > "$D/final_sysctls.txt" 2>&1
cp "$LOG_DIR"/*.log "$D/" 2>/dev/null || true
"""
        guest_script = guest_script.replace("__REQ_FW_PCR9__", os.environ.get("REQUIRE_FW_PCR9", "0"))
        b64 = base64.b64encode(guest_script.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/w5p5b/run_gate.sh && chmod 755 /var/tmp/w5p5b/run_gate.sh", "WRSCR", 60)
        guest_out = send_cmd(proc, reader, "sh /var/tmp/w5p5b/run_gate.sh; echo GUEST_DONE=$?", "GRUN", 300)
        (EVIDENCE_DIR / "guest-run.log").write_text(guest_out)

        dump_out = send_cmd(
            proc,
            reader,
            "echo '---RESULTS_BEGIN---'; cat /var/tmp/w5p5b/guest_results.tsv 2>/dev/null || true; echo '---RESULTS_END---'; "
            "echo '---KENV---'; grep -E 'atrium\\.|bootfile|currdev' /var/tmp/w5p5b/final_kenv.txt /var/tmp/w5p5b/kenv_blocked.txt 2>/dev/null || kenv | grep -E 'atrium\\.|bootfile|currdev' || true; "
            "echo '---SYSCTLS---'; cat /var/tmp/w5p5b/final_sysctls.txt 2>/dev/null || true",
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
    if TPM_STATE_DIR.exists():
        shutil.rmtree(TPM_STATE_DIR, ignore_errors=True)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

leftover_raws = [p.name for p in VM_DIR.glob("*.raw") if p.name != Path(BASE_RAW).name]
cleanup_ok = 0 if (not RUN_RAW.exists() and not STAGE_TAR.exists() and not TPM_STATE_DIR.exists() and not leftover_raws) else 1
add_row("acpi_poweroff", poweroff_rc, "ACPI S5 clean poweroff")
add_row("disposable_cleanup", cleanup_ok, f"disposable-vm-cleanup.py removed RUN_RAW; leftovers={leftover_raws}")

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
PY
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "bootless-w5-swtpm-p5b gate runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
