#!/bin/sh
# bootless-w6-final-vm-check.sh: Swarm 6 Wave-2 Final Arm64 HVF Vaahana VM gate
# covering:
#   - Group A: Boot-time `kern.kld.require_sig="1"` in `/boot/loader.conf`
#     (`allow-tunable kern.kld.require_sig` in signed `boot.manifest` via
#     P5B `loader_lua.efi` + `ATRIUM-NODEBUG` arm64 + `atrium_ksig.ko`),
#     verifying `kern.kld.require_sig == 1` & `kern.atrium_ksig.kld_registered == 1`
#     immediately at multiuser boot, unsigned/tampered `kldload` refusal, and
#     signed `fresco.ko` load.
#   - Group B: Live FreeBSD `kexec_load(2)` (syscall 599) against real
#     `/boot/kernel.A/kernel` (`p_paddr = 0xffff000000000800`): `--dry-run`,
#     `--stage-only` (`"staged":true`), and synthetic `--tpm-dev /tmp/fake_tpm0`
#     refusal BEFORE syscall 599.
#   - Group C: Host `uefisign(8)` PKCS#11 (`-P/-K`) PE32+ signing of `arm64`
#     `loader_lua.efi` -> guest `/usr/local/bin/atrium-tpm sb-pe-verify`
#     positive + 1-byte tampered refusal, AND `atrium-liveupd swap-kmod
#     atrium_gpu_amd_display` (Protocol B `HoldScanoutCrtc`) fail-closed
#     refusal before `kldunload` on virtio VM lacking
#     `hw.atrium_display.preserve_crtc_on_detach`.
#
# Usage:
#   sh scripts/bootless-w6-final-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN     default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI    default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW        default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   KLP_OBJ_ROOT    default: $HOME/atrium-vm/klp-obj (read-only)
#   LOADER_LUA_EFI  default: /tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/stand/efi/loader_lua/loader_lua.efi
#   USER_SYSROOT    default: <repo>/sysroot
#   VAAHANA_LOCK    default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR    default: <repo>/scratch/bootless-w6-gate/arm64-final
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,32p' "$0"
            exit 0
            ;;
        *)
            printf 'bootless-w6-final-vm-check: unknown argument: %s\n' "$1" >&2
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
ATRIUM_TPM_BIN="${ATRIUM_TPM_BIN:-$ROOT/arca/atrium-tpm/target/$RUST_TARGET/release/atrium-tpm}"

CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLD="${LLD:-/opt/homebrew/opt/lld/bin/ld.lld}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/bootless-w6-gate/arm64-final}"

KERNEL_BIN="$KLP_KERNEL_OBJ/kernel"
ATRIUM_KSIG_KO="${ATRIUM_KSIG_KO:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko}"

# 13 checks total:
#   1 prerequisites + cross-builds
#   + 1 host fixtures (uefisign -P/-K signed/tampered loader_lua.efi, signed kmods, Slot A/B manifests)
#   + 3 Group A (boot-time kern.kld.require_sig=1, unsigned/tampered kldload refused, signed fresco.ko loaded)
#   + 3 Group B (kexec --dry-run on real arm64 kernel, kexec --stage-only syscall 599, synthetic TPM refusal)
#   + 2 Group C (guest atrium-tpm sb-pe-verify ok+tamper, Protocol B HoldScanoutCrtc fail-closed)
#   + 1 non-interference (dmesg panics/traps=0, kenv intact)
#   + 1 PSCI SYSTEM_OFF clean poweroff
#   + 1 disposable cleanup (zero leftover .raw)
gate_begin bootless-w6-final-vm-check 13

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
command -v cc >/dev/null 2>&1 || gate_abort "host cc missing"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --bin atrium-klp) \
        || gate_abort "host build atrium-klp failed"
    (cd "$ROOT/atrium-liveupd" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-liveupd) \
        || gate_abort "cross-build atrium-liveupd ($RUST_TARGET) failed"
    (cd "$ROOT/arca/atrium-tpm" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-tpm) \
        || gate_abort "cross-build atrium-tpm ($RUST_TARGET) failed"
fi

[ -x "$ATRIUM_KLP_BIN" ] || gate_abort "atrium-klp missing: $ATRIUM_KLP_BIN"
[ -x "$LIVEUPD_BIN" ] || gate_abort "atrium-liveupd missing: $LIVEUPD_BIN"
[ -x "$ATRIUM_TPM_BIN" ] || gate_abort "atrium-tpm missing: $ATRIUM_TPM_BIN"
ok "prerequisites (arm64 HVF, klp-obj, P5B loader_lua.efi, atrium-klp, atrium-liveupd, atrium-tpm)"

WORK_DIR="$EVIDENCE_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$EVIDENCE_DIR" "$WORK_DIR"

RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="w6-final-arm64-run-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/w6-final-arm64-stage-${RUN_ID}.tar"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" "$RUN_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$KLP_KERNEL_OBJ" "$ATRIUM_KSIG_KO" "$LOADER_LUA_EFI" "$KLP_SYSROOT" "$USER_SYSROOT" \
    "$ATRIUM_KLP_BIN" "$LIVEUPD_BIN" "$ATRIUM_TPM_BIN" \
    "$CLANG" "$LLD" "$LLVM_STRIP" "$EVIDENCE_DIR" "$WORK_DIR" "$RESULTS_FILE" \
    "$VM_DIR" "$RUN_RAW_NAME" "$STAGE_TAR" <<'PY' || py_rc=$?
import base64
import fcntl
import hashlib
import os
import re
import shlex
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
    ATRIUM_KLP, LIVEUPD, ATRIUM_TPM,
    CLANG, LLD, LLVM_STRIP, EVIDENCE_DIR_S, WORK_DIR_S, RESULTS_FILE_S,
    VM_DIR_S, RUN_RAW_NAME, STAGE_TAR_S,
) = sys.argv[1:23]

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
SERIAL_BOOT1 = EVIDENCE_DIR / "vaahana-w6-final-boot1-serial.log"
SERIAL_LOG = EVIDENCE_DIR / "vaahana-w6-final-serial.log"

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


def flip_pe_text_byte(src_pe: Path, dst_pe: Path):
    """Flip 1 byte in the PE32+ .text section (preserving WIN_CERTIFICATE table)."""
    data = bytearray(src_pe.read_bytes())
    pe_off = struct.unpack_from("<I", data, 0x3C)[0]
    assert data[pe_off:pe_off + 4] == b"PE\x00\x00"
    num_sec = struct.unpack_from("<H", data, pe_off + 6)[0]
    opt_sz = struct.unpack_from("<H", data, pe_off + 20)[0]
    sec_off = pe_off + 24 + opt_sz
    flipped = False
    for idx in range(num_sec):
        off = sec_off + idx * 40
        sec_name = data[off:off + 8].split(b"\x00", 1)[0].decode("ascii", "ignore")
        raw_sz, raw_ptr = struct.unpack_from("<II", data, off + 16)
        if sec_name == ".text" and raw_sz > 0:
            data[raw_ptr + min(16, raw_sz - 1)] ^= 0x01
            flipped = True
            break
    assert flipped, f"no .text section found in PE {src_pe}"
    dst_pe.write_bytes(bytes(data))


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
# 1. Host fixtures: P-256 keys, uefisign -P/-K, kmods, Slot A/B manifests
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

# Build X.509 boot cert and compile host uefisign + mock_pkcs11.dylib
boot_uefi_pem = keys_dir / "boot_uefi.pem"
boot_uefi_der = keys_dir / "boot_uefi.der"
run_host([
    "openssl", "req", "-new", "-x509",
    "-key", str(boot_priv),
    "-out", str(boot_uefi_pem),
    "-days", "3650",
    "-subj", "/CN=Atrium W6 Uefisign Gate",
])
run_host(["openssl", "x509", "-in", str(boot_uefi_pem), "-outform", "DER", "-out", str(boot_uefi_der)])

uefisign_dir = SRC / "usr.sbin/uefisign"
cflags, libs = find_libcrypto_flags()
uefisign_bin = WORK / "uefisign"
mock_pkcs11_dylib = WORK / "mock_pkcs11.dylib"
run_host(
    [
        "cc", "-O2", "-Wall", f"-I{uefisign_dir}", *cflags,
        "-o", str(uefisign_bin),
        str(uefisign_dir / "uefisign.c"),
        str(uefisign_dir / "child.c"),
        str(uefisign_dir / "pe.c"),
        str(uefisign_dir / "pkcs11.c"),
        *libs,
    ]
)
run_host(
    [
        "cc", "-O2", "-Wall", "-DMOCK_PKCS11_MODULE", "-shared", "-fPIC",
        f"-I{uefisign_dir}", *cflags,
        "-o", str(mock_pkcs11_dylib),
        str(uefisign_dir / "tests/pkcs11_test.c"),
        *libs,
    ]
)

loader_signed_efi = WORK / "loader_lua.signed.efi"
loader_tampered_efi = WORK / "loader_lua.tampered.efi"
p11_env = os.environ.copy()
p11_env["MOCK_P256_KEY"] = str(boot_priv)
p11_env["UEFISIGN_PKCS11_PIN"] = "123456"
run_host(
    [
        str(uefisign_bin),
        "-c", str(boot_uefi_pem),
        "-P", str(mock_pkcs11_dylib),
        "-K", "01",
        "-o", str(loader_signed_efi),
        "-v", str(LOADER_LUA_EFI),
    ],
    env=p11_env,
)
run_host([str(uefisign_bin), "-V", str(loader_signed_efi)])
flip_pe_text_byte(loader_signed_efi, loader_tampered_efi)

# Build arm64 kmod fixtures: fresco.ko (v1), tampered fresco.ko, rogue_unsigned.ko,
# and atrium_gpu_amd_display.ko (v1 + v2) for Protocol B fail-closed test.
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
    "tampered": WORK / "kmods/tampered",
    "rogue": WORK / "kmods/rogue",
    "disp_v1": WORK / "kmods/disp_v1",
    "disp_v2": WORK / "kmods/disp_v2",
}
for d in kmod_dirs.values():
    d.mkdir(parents=True)


def link_arm64_kmod(obj_path: Path, kld_path: Path, ko_path: Path):
    run_host([LLD, "-m", "aarch64elf", "--build-id=sha1", "--no-relax", "-warn-common", "-r",
              "-o", str(kld_path), str(obj_path)])
    run_host([LLD, "-m", "aarch64elf", "-Bshareable", "-znotext", "-znorelro", "--build-id=sha1", "--no-relax", "-warn-common",
              "-o", str(ko_path), str(kld_path)])


def build_fresco_kmod(ver: int, out_ko: Path, modname_override: str = ""):
    bd = WORK / f"fresco_build_{ver}_{modname_override or 'fresco'}"
    bd.mkdir(parents=True)
    src = fresco_orig + (
        f'\n#include <sys/sysctl.h>\n'
        f'static int fresco_gate_ver = {ver};\n'
        f'SYSCTL_NODE(_kern, OID_AUTO, fresco_gate, CTLFLAG_RD | CTLFLAG_MPSAFE, 0, "fresco_gate");\n'
        f'SYSCTL_INT(_kern_fresco_gate, OID_AUTO, version, CTLFLAG_RD, &fresco_gate_ver, 0, "version");\n'
    )
    if modname_override:
        src = src.replace('static driver_t fresco_driver = {\n        "fresco",',
                          f'static driver_t fresco_driver = {{\n        "{modname_override}",')
        src = src.replace("DRIVER_MODULE(fresco,", f"DRIVER_MODULE({modname_override},")
        src = src.replace("MODULE_DEPEND(fresco,", f"MODULE_DEPEND({modname_override},")
        src = src.replace("MODULE_VERSION(fresco,", f"MODULE_VERSION({modname_override},")
    (bd / "fresco.c").write_text(src)
    run_host(kmod_cflags + [f"-I{ROOT}/fresco-kmod", str(bd / "fresco.c"), "-o", str(bd / "fresco.o")], cwd=KOBJ)
    link_arm64_kmod(bd / "fresco.o", bd / "fresco.kld", out_ko)


def build_dummy_display_kmod(ver: int, out_ko: Path):
    bd = WORK / f"disp_build_{ver}"
    bd.mkdir(parents=True)
    src = f"""#include <sys/param.h>
#include <sys/kernel.h>
#include <sys/module.h>
#include <sys/sysctl.h>

static int gpu_disp_gate_ver = {ver};
SYSCTL_NODE(_kern, OID_AUTO, gpu_disp_gate, CTLFLAG_RD | CTLFLAG_MPSAFE, 0, "gpu_disp_gate");
SYSCTL_INT(_kern_gpu_disp_gate, OID_AUTO, version, CTLFLAG_RD, &gpu_disp_gate_ver, 0, "version");

static int
disp_modevent(module_t mod __unused, int type, void *data __unused)
{{
    switch (type) {{
    case MOD_LOAD:
    case MOD_UNLOAD:
        return (0);
    default:
        return (EOPNOTSUPP);
    }}
}}

static moduledata_t atrium_gpu_amd_display_mod = {{
    "atrium_gpu_amd_display",
    disp_modevent,
    NULL
}};

DECLARE_MODULE(atrium_gpu_amd_display, atrium_gpu_amd_display_mod, SI_SUB_DRIVERS, SI_ORDER_MIDDLE);
MODULE_VERSION(atrium_gpu_amd_display, {ver});
"""
    c_path = bd / "atrium_gpu_amd_display.c"
    c_path.write_text(src)
    run_host(kmod_cflags + [str(c_path), "-o", str(bd / "disp.o")], cwd=KOBJ)
    link_arm64_kmod(bd / "disp.o", bd / "disp.kld", out_ko)


fresco_v1 = kmod_dirs["v1"] / "fresco.ko"
build_fresco_kmod(1, fresco_v1)
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(fresco_v1), "--target-elf", str(fresco_v1), "--target-name", "fresco.ko",
    "--key", str(boot_priv), "--epoch", "1", "--kind", "kmod",
    "--output", str(kmod_dirs["v1"] / "fresco.ko.sig"),
])
build_fresco_kmod(99, kmod_dirs["rogue"] / "rogue_unsigned.ko", "rogue_unsigned")
flip_elf_text_byte(fresco_v1, kmod_dirs["tampered"] / "fresco.ko")
shutil.copy2(kmod_dirs["v1"] / "fresco.ko.sig", kmod_dirs["tampered"] / "fresco.ko.sig")

for ver, key_name in ((1, "disp_v1"), (2, "disp_v2")):
    ko_p = kmod_dirs[key_name] / "atrium_gpu_amd_display.ko"
    build_dummy_display_kmod(ver, ko_p)
    run_host([
        ATRIUM_KLP, "sign",
        "--patch", str(ko_p), "--target-elf", str(ko_p), "--target-name", "atrium_gpu_amd_display.ko",
        "--key", str(boot_priv), "--epoch", str(ver), "--kind", "kmod",
        "--output", str(kmod_dirs[key_name] / "atrium_gpu_amd_display.ko.sig"),
    ])

# Sign Slot A boot.manifest (sorted files, then strictly sorted allow-tunable)
a_files = [
    ("/boot/kernel.A/atrium_ksig.ko", hashlib.sha256(ATRIUM_KSIG_KO.read_bytes()).hexdigest()),
    ("/boot/kernel.A/kernel", hashlib.sha256(KERNEL_BIN.read_bytes()).hexdigest()),
]
a_files.sort(key=lambda x: x[0])
a_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-w6-slotA"]
for p, h in a_files:
    a_lines.append(f"file {p} {h}")
a_lines.append("allow-tunable kern.kld.require_sig")
a_lines.append("allow-tunable kern.klp.boot_keys")
boot_a_manifest = WORK / "boot-a.manifest"
boot_a_manifest.write_text("\n".join(a_lines) + "\n")
der_a = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(boot_a_manifest)])
(WORK / "boot-a.manifest.sig").write_text(f"{boot_key_id} {base64.b64encode(der_a).decode('ascii')}\n")

# Build Slot B bundle with REAL rebuilt ATRIUM-NODEBUG arm64 kernel (p_paddr=0xffff000000000800)
slot_b_bundle = WORK / "slot_b_bundle"
slot_b_kdir = slot_b_bundle / "boot/kernel"
slot_b_kdir.mkdir(parents=True)
shutil.copy2(KERNEL_BIN, slot_b_kdir / "kernel")
shutil.copy2(ATRIUM_KSIG_KO, slot_b_kdir / "atrium_ksig.ko")

b_files = [
    ("/boot/kernel/atrium_ksig.ko", hashlib.sha256((slot_b_kdir / "atrium_ksig.ko").read_bytes()).hexdigest()),
    ("/boot/kernel/kernel", hashlib.sha256((slot_b_kdir / "kernel").read_bytes()).hexdigest()),
]
b_files.sort(key=lambda x: x[0])
b_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-w6-slotB"]
for p, h in b_files:
    b_lines.append(f"file {p} {h}")
b_lines.append("allow-tunable kern.kld.require_sig")
b_lines.append("allow-tunable kern.klp.boot_keys")
boot_b_manifest = WORK / "boot-b.manifest"
boot_b_manifest.write_text("\n".join(b_lines) + "\n")
der_b = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(boot_b_manifest)])
(WORK / "boot-b.manifest.sig").write_text(f"{boot_key_id} {base64.b64encode(der_b).decode('ascii')}\n")

add_row(
    "host_fixtures",
    0,
    "uefisign -P/-K signed+tampered loader_lua.efi, signed fresco+display kmods, Slot A/B real-kernel manifests",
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
    ("loader_lua.signed.efi", loader_signed_efi, False),
    ("loader_lua.tampered.efi", loader_tampered_efi, False),
    ("boot_uefi.der", boot_uefi_der, False),
    ("atrium-liveupd", Path(LIVEUPD), True),
    ("atrium-tpm", Path(ATRIUM_TPM), True),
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
# 3. Boot Vaahana arm64 HVF VM & run final Swarm 6 verification gate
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
            "mkdir -p /var/tmp/w6gate /mnt/esp /boot/kernel.A /boot/loader.conf.d /boot/modules /usr/local/bin "
            "/etc/atrium/opifex /var/db/atrium/liveupd/private /var/run/atrium && "
            "chmod 0755 /var/run/atrium && "
            "tar xf /dev/vtbd1 -C /var/tmp/w6gate && "
            "ESP_MNT=$(mount -p | awk '$3 == \"msdosfs\" {print $2; exit}') && "
            "if [ -n \"$ESP_MNT\" ]; then "
            "  mkdir -p \"$ESP_MNT/efi/boot\" && "
            "  cp /var/tmp/w6gate/loader_lua.efi \"$ESP_MNT/efi/boot/bootaa64.efi\" && "
            "  if [ -d \"$ESP_MNT/efi/freebsd\" ]; then cp /var/tmp/w6gate/loader_lua.efi \"$ESP_MNT/efi/freebsd/loader.efi\"; fi && "
            "  echo ESP_STAGED=mounted:$ESP_MNT; "
            "elif gpart show vtbd0 | grep -q 'efi'; then "
            "  mount -t msdosfs /dev/vtbd0p1 /mnt/esp && "
            "  mkdir -p /mnt/esp/efi/boot && "
            "  cp /var/tmp/w6gate/loader_lua.efi /mnt/esp/efi/boot/bootaa64.efi && "
            "  if [ -d /mnt/esp/efi/freebsd ]; then cp /var/tmp/w6gate/loader_lua.efi /mnt/esp/efi/freebsd/loader.efi; fi && "
            "  umount /mnt/esp && echo ESP_STAGED=vtbd0p1; "
            "else echo ESP_STAGED=0; fi && "
            "cp /var/tmp/w6gate/kernel /var/tmp/w6gate/atrium_ksig.ko /boot/kernel.A/ && "
            "chmod 555 /boot/kernel.A/kernel /boot/kernel.A/atrium_ksig.ko && "
            "install -m 0644 /var/tmp/w6gate/boot-a.manifest /boot/kernel.A/boot.manifest && "
            "install -m 0644 /var/tmp/w6gate/boot-a.manifest.sig /boot/kernel.A/boot.manifest.sig && "
            "install -m 0755 /var/tmp/w6gate/atrium-liveupd /usr/local/bin/atrium-liveupd && "
            "install -m 0755 /var/tmp/w6gate/atrium-tpm /usr/local/bin/atrium-tpm && "
            "install -m 0644 /var/tmp/w6gate/boot_pub.pem /etc/atrium/boot-keys.pem && "
            "install -m 0644 /var/tmp/w6gate/root.toml /etc/atrium/opifex/root.toml && "
            "install -m 0555 /var/tmp/w6gate/kmods/v1/fresco.ko /boot/modules/fresco.ko && "
            "install -m 0444 /var/tmp/w6gate/kmods/v1/fresco.ko.sig /boot/modules/fresco.ko.sig && "
            "install -m 0555 /var/tmp/w6gate/kmods/disp_v1/atrium_gpu_amd_display.ko /boot/modules/atrium_gpu_amd_display.ko && "
            "install -m 0444 /var/tmp/w6gate/kmods/disp_v1/atrium_gpu_amd_display.ko.sig /boot/modules/atrium_gpu_amd_display.ko.sig && "
            "rm -f /boot/nextboot.conf && "
            "printf 'kernel=\"kernel.A\"\\n' > /boot/loader.conf.d/atrium-ab.conf && "
            "KVAL=$(cat /var/tmp/w6gate/boot_keys_tunable.txt) && "
            "printf 'module_path=\"/boot/kernel;/boot/modules\"\\natrium_ksig_load=\"YES\"\\nkern.klp.boot_keys=\"%s\"\\nkern.kld.require_sig=\"1\"\\n' \"$KVAL\" > /boot/loader.conf && "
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
D=/var/tmp/w6gate
RES=$D/guest_results.tsv
rm -f "$RES"
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$3"; }

# =========================================================================
# Group A: Boot-time kern.kld.require_sig="1" in /boot/loader.conf
# =========================================================================
UMACH=$(uname -m)
KIDENT=$(uname -i)
KFILE=$(sysctl -n kern.bootfile)
MVER=$(kenv atrium.boot.manifest_verified 2>/dev/null || echo ERR)
KENV_RS=$(kenv kern.kld.require_sig 2>/dev/null || echo ERR)
RS=$(sysctl -n kern.kld.require_sig 2>/dev/null || echo ERR)
KSD=$(sysctl -n kern.atrium_ksig.kld_registered 2>/dev/null || echo ERR)
KCNT=$(sysctl -n kern.atrium_ksig.key_count 2>/dev/null || echo ERR)

if [ "$UMACH" = "arm64" ] && [ "$KIDENT" = "ATRIUM-NODEBUG" ] && [ "$KFILE" = "/boot/kernel.A/kernel" ] && \
   [ "$MVER" = "1" ] && [ "$KENV_RS" = "1" ] && [ "$RS" = "1" ] && [ "$KSD" = "1" ] && [ "$KCNT" = "1" ]; then
    rec "group_a_boot_time_require_sig_1" 0 "arm64 ATRIUM-NODEBUG booted with loader.conf require_sig=1 (kenv=$KENV_RS sysctl=$RS kld_registered=$KSD key_count=$KCNT manifest_verified=$MVER)"
else
    rec "group_a_boot_time_require_sig_1" 1 "m=$UMACH i=$KIDENT bf=$KFILE mver=$MVER kenv_rs=$KENV_RS rs=$RS ksd=$KSD kcnt=$KCNT"
fi

# Unsigned & tampered kldload MUST be refused at boot-time require_sig=1
kldstat -q -n fresco && kldunload fresco >/dev/null 2>&1 || true
kldstat -q -n rogue_unsigned && kldunload rogue_unsigned >/dev/null 2>&1 || true
FAIL_BEFORE=$(sysctl -n kern.kld.verifies_fail 2>/dev/null || echo 0)
UNS_OUT=$(kldload "$D/kmods/rogue/rogue_unsigned.ko" 2>&1)
UNS_RC=$?
TAMP_OUT=$(kldload "$D/kmods/tampered/fresco.ko" 2>&1)
TAMP_RC=$?
FAIL_AFTER=$(sysctl -n kern.kld.verifies_fail 2>/dev/null || echo 0)
FAIL_EXP=$((FAIL_BEFORE + 2))
if [ $UNS_RC -ne 0 ] && ! kldstat -q -n rogue_unsigned && \
   [ $TAMP_RC -ne 0 ] && ! kldstat -q -n fresco && [ "$FAIL_AFTER" -ge "$FAIL_EXP" ]; then
    rec "group_a_kldload_unsigned_tampered_refused" 0 "refused unsigned (rc=$UNS_RC) & tampered (rc=$TAMP_RC) at boot-time require_sig=1 (verifies_fail $FAIL_BEFORE->$FAIL_AFTER)"
else
    rec "group_a_kldload_unsigned_tampered_refused" 1 "uns_rc=$UNS_RC tamp_rc=$TAMP_RC fail=$FAIL_BEFORE->$FAIL_AFTER out='$UNS_OUT' / '$TAMP_OUT'"
fi

# Signed fresco.ko MUST load cleanly
OK_BEFORE=$(sysctl -n kern.kld.verifies_ok 2>/dev/null || echo 0)
LD_OUT=$(kldload /boot/modules/fresco.ko 2>&1)
LD_RC=$?
FV=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
OK_AFTER=$(sysctl -n kern.kld.verifies_ok 2>/dev/null || echo 0)
if [ $LD_RC -eq 0 ] && kldstat -q -n fresco && [ "$FV" = "1" ] && [ "$OK_AFTER" -gt "$OK_BEFORE" ]; then
    rec "group_a_kldload_signed_fresco_ok" 0 "signed fresco.ko loaded at boot-time require_sig=1 (ver=$FV verifies_ok $OK_BEFORE->$OK_AFTER)"
else
    rec "group_a_kldload_signed_fresco_ok" 1 "rc=$LD_RC fv=$FV ok=$OK_BEFORE->$OK_AFTER out='$LD_OUT'"
fi
kldstat -q -n fresco && kldunload fresco >/dev/null 2>&1 || true

# =========================================================================
# Group B: Live FreeBSD kexec_load(2) (syscall 599) on real /boot/kernel.A/kernel
# =========================================================================
sysctl -n vm.phys_segs > "$D/vm_phys_segs.txt"
STAGE_B_OUT=$(/usr/local/bin/atrium-liveupd stage-ab \
    --bundle-dir "$D/slot_b_bundle" \
    --manifest "$D/boot-b.manifest" \
    --sig "$D/boot-b.manifest.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --tpm-tier N \
    --reason "w6 real arm64 kexec stage-only gate" 2>&1)
STAGE_B_RC=$?
CMP_AB_RC=1
cmp -s /boot/kernel.A/kernel /boot/kernel.B/kernel && CMP_AB_RC=0

DRY_OUT=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --kexec --dry-run --json 2>&1)
DRY_RC=$?
if [ $STAGE_B_RC -eq 0 ] && [ $CMP_AB_RC -eq 0 ] && [ $DRY_RC -eq 0 ] && \
   echo "$DRY_OUT" | grep -q '"tpm_present":false' && \
   echo "$DRY_OUT" | grep -q '"effective_tier":"N"' && \
   echo "$DRY_OUT" | grep -q '"reboot_mode":"kexec"' && \
   echo "$DRY_OUT" | grep -q '"action":"kexec_dry_run"' && \
   echo "$DRY_OUT" | grep -q '"dry_run":true' && \
   echo "$DRY_OUT" | grep -q '"staged":false'; then
    rec "group_b_kexec_dry_run_real_arm64_kernel" 0 "dry-run planned relocated 2MiB-aligned real arm64 kernel against live vm.phys_segs: $DRY_OUT"
else
    rec "group_b_kexec_dry_run_real_arm64_kernel" 1 "stage_rc=$STAGE_B_RC cmp_rc=$CMP_AB_RC dry_rc=$DRY_RC ($STAGE_B_OUT | $DRY_OUT)"
fi

STG_OUT=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --kexec --stage-only --json 2>&1)
STG_RC=$?
if [ $STG_RC -eq 0 ] && \
   echo "$STG_OUT" | grep -q '"staged":true' && \
   echo "$STG_OUT" | grep -q '"action":"kexec_stage_only"' && \
   echo "$STG_OUT" | grep -q '"executed":false'; then
    rec "group_b_kexec_stage_only_syscall_599" 0 "real SYS_kexec_load(599)+kexec_load_md accepted and unloaded relocated arm64 kernel: $STG_OUT"
else
    rec "group_b_kexec_stage_only_syscall_599" 1 "stg_rc=$STG_RC out='$STG_OUT'"
fi

touch /tmp/fake_tpm0
TPM_REF_OUT=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --kexec --stage-only --tpm-dev /tmp/fake_tpm0 --json 2>&1)
TPM_REF_RC=$?
rm -f /tmp/fake_tpm0
if [ $TPM_REF_RC -ne 0 ] && \
   echo "$TPM_REF_OUT" | grep -q '"action":"refused_tpm_requires_cold_reboot"' && \
   echo "$TPM_REF_OUT" | grep -q '"tpm_present":true' && \
   echo "$TPM_REF_OUT" | grep -q '"staged":false'; then
    rec "group_b_kexec_synthetic_tpm_refused" 0 "synthetic --tpm-dev /tmp/fake_tpm0 refused --kexec --stage-only before syscall 599"
else
    rec "group_b_kexec_synthetic_tpm_refused" 1 "rc=$TPM_REF_RC out='$TPM_REF_OUT'"
fi

# =========================================================================
# Group C: uefisign -P/-K -> guest atrium-tpm sb-pe-verify + Protocol B
# =========================================================================
PE_OK_OUT=$(/usr/local/bin/atrium-tpm sb-pe-verify "$D/loader_lua.signed.efi" "$D/boot_uefi.der" 2>&1)
PE_OK_RC=$?
PE_BAD_OUT=$(/usr/local/bin/atrium-tpm sb-pe-verify "$D/loader_lua.tampered.efi" "$D/boot_uefi.der" 2>&1)
PE_BAD_RC=$?
if [ $PE_OK_RC -eq 0 ] && echo "$PE_OK_OUT" | grep -q "verified authenticode_sha256=" && \
   [ $PE_BAD_RC -ne 0 ]; then
    rec "group_c_uefisign_p11_sb_pe_verify" 0 "atrium-tpm sb-pe-verify verified uefisign -P/-K loader_lua.efi ($PE_OK_OUT) and rejected 1-byte tamper (rc=$PE_BAD_RC)"
else
    rec "group_c_uefisign_p11_sb_pe_verify" 1 "ok_rc=$PE_OK_RC ($PE_OK_OUT) bad_rc=$PE_BAD_RC ($PE_BAD_OUT)"
fi

# Protocol B HoldScanoutCrtc fail-closed check on virtio VM lacking hw.atrium_display.preserve_crtc_on_detach
kldstat -q -n atrium_gpu_amd_display && kldunload atrium_gpu_amd_display >/dev/null 2>&1 || true
DLD_OUT=$(kldload /boot/modules/atrium_gpu_amd_display.ko 2>&1)
DLD_RC=$?
SYS_CRTC_RC=0
sysctl -n hw.atrium_display.preserve_crtc_on_detach >/dev/null 2>&1 || SYS_CRTC_RC=$?
PROTB_OUT=$(/usr/local/bin/atrium-liveupd swap-kmod atrium_gpu_amd_display \
    "$D/kmods/disp_v2/atrium_gpu_amd_display.ko" \
    "$D/kmods/disp_v2/atrium_gpu_amd_display.ko.sig" \
    --boot-key /etc/atrium/boot-keys.pem 2>&1)
PROTB_RC=$?
DV_AFTER=$(sysctl -n kern.gpu_disp_gate.version 2>/dev/null || echo ERR)
if [ $DLD_RC -eq 0 ] && [ $SYS_CRTC_RC -ne 0 ] && [ $PROTB_RC -ne 0 ] && \
   kldstat -q -n atrium_gpu_amd_display && [ "$DV_AFTER" = "1" ] && \
   echo "$PROTB_OUT" | grep -q "hw.atrium_display.preserve_crtc_on_detach"; then
    rec "group_c_protocol_b_hold_scanout_crtc_fail_closed" 0 "Protocol B HoldScanoutCrtc failed closed before kldunload when preserve_crtc_on_detach absent (incumbent ver=$DV_AFTER untouched)"
else
    rec "group_c_protocol_b_hold_scanout_crtc_fail_closed" 1 "dld_rc=$DLD_RC ($DLD_OUT) crtc_rc=$SYS_CRTC_RC protb_rc=$PROTB_RC dv=$DV_AFTER out='$PROTB_OUT'"
fi
kldstat -q -n atrium_gpu_amd_display && kldunload atrium_gpu_amd_display >/dev/null 2>&1 || true

# =========================================================================
# Non-interference
# =========================================================================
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
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/w6gate/run_gate.sh && chmod 755 /var/tmp/w6gate/run_gate.sh", "WRSCR", 60)
        guest_out = send_cmd(proc, reader, "sh /var/tmp/w6gate/run_gate.sh; echo GUEST_DONE=$?", "GRUN", 240)
        (EVIDENCE_DIR / "guest-run.log").write_text(guest_out)

        dump_out = send_cmd(
            proc,
            reader,
            "echo '---RESULTS_BEGIN---'; cat /var/tmp/w6gate/guest_results.tsv 2>/dev/null || true; echo '---RESULTS_END---'; "
            "echo '---PHYS_SEGS---'; cat /var/tmp/w6gate/vm_phys_segs.txt 2>/dev/null || true; "
            "echo '---SYSCTLS---'; cat /var/tmp/w6gate/final_sysctls.txt 2>/dev/null || true",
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
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "bootless-w6-final gate runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
