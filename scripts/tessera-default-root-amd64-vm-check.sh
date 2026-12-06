#!/bin/sh
# tessera-default-root-amd64-vm-check.sh: amd64 Vaahana (`vaahana x86-sys` +
# `vaahana-uefi-x86-tpm2.fd` + `swtpm`) VM gate proving that the default amd64
# Atrium kernel (`ATRIUM-NODEBUG` + auto-built `tessera_fs.ko` +
# `atrium_ksig.ko`) and default amd64 EFI loader (`LOADER_TESSERA_SUPPORT=yes` +
# P5B `loader_lua.efi`) cold-boot directly from a Tessera root partition with NO
# kernel/kmods/manifests on ESP, verify P5B `boot.manifest` + `EFI_TCG2_PROTOCOL`
# `PCR 4` & `PCR 9`, and enforce boot-time `kern.kld.require_sig="1"`.
#
# Usage:
#   sh scripts/tessera-default-root-amd64-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,12p' "$0"
            exit 0
            ;;
        *)
            printf 'tessera-default-root-amd64-vm-check: unknown argument: %s\n' "$1" >&2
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
VAAHANA_UEFI_X86="${VAAHANA_UEFI_X86:-$HOME/src/vaahana/guest/uefi/vaahana-uefi-x86-tpm2.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-amd64/base.raw}"
FBSD_SRC="${FBSD_SRC:-$ROOT/freebsd-src/usr/src}"
KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/atrium-vm/klp-obj-amd64}"
KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/sys/ATRIUM-NODEBUG}"
KLP_SYSROOT="${KLP_SYSROOT:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/tmp}"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot-amd64}"
KERNEL_BIN="${KERNEL_BIN:-$KLP_KERNEL_OBJ/kernel}"
TESSERA_KO="${TESSERA_KO:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-tessera/kmod/tessera_fs.ko}"
ATRIUM_KSIG_KO="${ATRIUM_KSIG_KO:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko}"
LOADER_LUA_EFI="${LOADER_LUA_EFI:-/tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/stand/efi/loader_lua/loader_lua.efi}"
MKFS_TESSERA="${MKFS_TESSERA:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera}"
TESSERA_FSCK="${TESSERA_FSCK:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck}"
ATRIUM_TPM_BIN="${ATRIUM_TPM_BIN:-$ROOT/arca/atrium-tpm/target/$RUST_TARGET/release/atrium-tpm}"
CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLD="${LLD:-/opt/homebrew/opt/lld/bin/ld.lld}"
LLVM_NM="${LLVM_NM:-/opt/homebrew/opt/llvm/bin/llvm-nm}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/tessera-default-root-amd64-gate}"

gate_begin tessera-default-root-amd64-vm-check 14

[ -x "$VAAHANA_BIN" ] || gate_abort "vaahana missing: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI_X86" ] || gate_abort "VAAHANA_UEFI_X86 missing: $VAAHANA_UEFI_X86"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] || gate_abort "KERNEL_BIN missing: $KERNEL_BIN"
[ -f "$TESSERA_KO" ] || gate_abort "auto-built TESSERA_KO missing: $TESSERA_KO"
[ -f "$ATRIUM_KSIG_KO" ] || gate_abort "ATRIUM_KSIG_KO missing: $ATRIUM_KSIG_KO"
[ -f "$LOADER_LUA_EFI" ] || gate_abort "LOADER_LUA_EFI missing: $LOADER_LUA_EFI"
[ -f "$USER_SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$USER_SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot-amd64 incomplete: $USER_SYSROOT"
[ -x "$CLANG" ] && [ -x "$LLD" ] && [ -x "$LLVM_STRIP" ] || gate_abort "llvm tools missing"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"
command -v swtpm >/dev/null 2>&1 || gate_abort "swtpm missing"

file "$LOADER_LUA_EFI" | grep -q 'PE32+.*x86-64' \
    || gate_abort "LOADER_LUA_EFI is not PE32+ x86-64: $LOADER_LUA_EFI"
if [ -x "$LLVM_NM" ] && [ -f "${LOADER_LUA_EFI%.efi}.sym.full" ]; then
    "$LLVM_NM" "${LOADER_LUA_EFI%.efi}.sym.full" 2>/dev/null | grep -q 'tessera_fsops' \
        || gate_abort "amd64 loader_lua is missing tessera_fsops"
fi

if [ "$SKIP_BUILD" -eq 0 ]; then
    if [ ! -x "$MKFS_TESSERA" ] || [ ! -x "$TESSERA_FSCK" ]; then
        TESSERA_CORE_LIB="${TESSERA_CORE_LIB:-$ROOT/atrium-tessera/core/build-cross-rs-amd64}"
        (cd "$ROOT/atrium-tessera/rs" && TESSERA_CORE_LIB="$TESSERA_CORE_LIB" cargo build --offline --release --target "$RUST_TARGET" -p tessera-tools --bin mkfs-tessera --bin tessera-fsck) \
            || gate_abort "cross-build tessera-tools ($RUST_TARGET) failed"
    fi
    if [ ! -x "$ATRIUM_TPM_BIN" ]; then
        (cd "$ROOT/arca/atrium-tpm" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-tpm) \
            || gate_abort "cross-build atrium-tpm ($RUST_TARGET) failed"
    fi
fi

[ -x "$MKFS_TESSERA" ] || gate_abort "MKFS_TESSERA missing: $MKFS_TESSERA"
[ -x "$TESSERA_FSCK" ] || gate_abort "TESSERA_FSCK missing: $TESSERA_FSCK"
[ -x "$ATRIUM_TPM_BIN" ] || gate_abort "ATRIUM_TPM_BIN missing: $ATRIUM_TPM_BIN"

ok "prerequisites (amd64 vaahana x86-sys + swtpm + tpm2 firmware, ATRIUM-NODEBUG, auto tessera_fs.ko, atrium_ksig.ko, LOADER_TESSERA_SUPPORT+P5B loader_lua.efi)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR/work"
RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

python3 - "$ROOT" "$FBSD_SRC" "$VAAHANA_BIN" "$VAAHANA_UEFI_X86" "$BASE_RAW" "$KLP_KERNEL_OBJ" "$KLP_SYSROOT" "$KERNEL_BIN" "$TESSERA_KO" "$ATRIUM_KSIG_KO" "$LOADER_LUA_EFI" "$MKFS_TESSERA" "$TESSERA_FSCK" "$ATRIUM_TPM_BIN" "$CLANG" "$LLD" "$LLVM_STRIP" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$RESULTS_FILE" <<'PY'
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
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(sys.argv[1])
SRC = Path(sys.argv[2])
VAAHANA = sys.argv[3]
UEFI_X86 = sys.argv[4]
BASE_RAW = Path(sys.argv[5])
KOBJ = Path(sys.argv[6])
KSYSROOT = Path(sys.argv[7])
KERNEL_BIN = Path(sys.argv[8])
TESSERA_KO = Path(sys.argv[9])
ATRIUM_KSIG_KO = Path(sys.argv[10])
LOADER_LUA_EFI = Path(sys.argv[11])
MKFS_TESSERA = Path(sys.argv[12])
TESSERA_FSCK = Path(sys.argv[13])
ATRIUM_TPM_BIN = Path(sys.argv[14])
CLANG = sys.argv[15]
LLD = sys.argv[16]
LLVM_STRIP = sys.argv[17]
LOCK_PATH = sys.argv[18]
EVIDENCE_DIR = Path(sys.argv[19])
RESULTS_FILE = Path(sys.argv[20])

WORK = EVIDENCE_DIR / "work"
VM_DIR = BASE_RAW.parent
PREP_RAW = VM_DIR / f"tessroot-amd64-prep-{os.getpid()}.raw"
TARGET_RAW = VM_DIR / f"tessroot-amd64-target-{os.getpid()}.raw"
TPM_STATE_DIR = VM_DIR / f"tessroot-amd64-tpm-{os.getpid()}"
STAGE_TAR = Path(tempfile.gettempdir()) / f"tessroot-amd64-stage-{os.getpid()}.tar"

rows = []

def add_row(name, rc, summary):
    rows.append((name, rc, summary))

def run_host(cmd, cwd=None):
    subprocess.run(cmd, cwd=cwd, check=True)

# 1. Host fixtures: P-256 boot keypair, signed boot.manifest, rogue_unsigned.ko, pcr9-tool
keys_dir = WORK / "keys"
keys_dir.mkdir(parents=True)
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
root_toml_path = WORK / "root.toml"
root_toml_path.write_text(root_toml)

boot_files = sorted([
    ("/boot/kernel/atrium_ksig.ko", hashlib.sha256(ATRIUM_KSIG_KO.read_bytes()).hexdigest()),
    ("/boot/kernel/kernel", hashlib.sha256(KERNEL_BIN.read_bytes()).hexdigest()),
    ("/boot/kernel/tessera_fs.ko", hashlib.sha256(TESSERA_KO.read_bytes()).hexdigest()),
], key=lambda x: x[0])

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
    "kern.kld.require_sig",
    "kern.klp.boot_keys",
    "kern.sched.name",
])

m_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-tessera-amd64"]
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

manifest_sha = hashlib.sha256(manifest_bytes).digest()
expected_pcr9 = hashlib.sha256(b"\x00" * 32 + manifest_sha).hexdigest()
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

# Build tiny pcr9 reader binary reusing arca/atrium-tpm
pcr_tool_dir = WORK / "pcr_tool"
(pcr_tool_dir / "src").mkdir(parents=True)
shutil.copy2(ROOT / "arca/atrium-tpm/Cargo.lock", pcr_tool_dir / "Cargo.lock")
(pcr_tool_dir / "Cargo.toml").write_text(f"""[package]
name = "tess-pcr9-tool"
version = "0.1.0"
edition = "2021"

[dependencies]
atrium-tpm = {{ path = "{ROOT}/arca/atrium-tpm" }}
""")
(pcr_tool_dir / "src/main.rs").write_text(r"""use std::fs;
use std::process::ExitCode;

use atrium_tpm::boot::{hex_encode, pcr_selection, BootManifest};
use atrium_tpm::client::TpmClient;
use atrium_tpm::crypto::ct_eq;
use atrium_tpm::transport::DevTpm;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 3 {
        eprintln!("usage: tess-pcr9-tool <tpm_dev> <manifest_path>");
        return ExitCode::from(2);
    }
    let text = match fs::read_to_string(&args[2]) {
        Ok(t) => t,
        Err(e) => { eprintln!("read manifest: {e}"); return ExitCode::FAILURE; }
    };
    let manifest = match BootManifest::parse(&text) {
        Ok(m) => m,
        Err(e) => { eprintln!("parse manifest: {e}"); return ExitCode::FAILURE; }
    };
    let dev = match DevTpm::open(&args[1]) {
        Ok(d) => d,
        Err(e) => { eprintln!("open {}: {e}", args[1]); return ExitCode::FAILURE; }
    };
    let mut client = TpmClient::new(dev);
    let sel = match pcr_selection(false) {
        Ok(s) => s,
        Err(e) => { eprintln!("pcr_selection: {e}"); return ExitCode::FAILURE; }
    };
    let res = match client.pcr_read(&sel) {
        Ok(r) => r,
        Err(e) => { eprintln!("pcr_read: {e}"); return ExitCode::FAILURE; }
    };
    if res.digests.len() != 2 {
        eprintln!("unexpected digest count {}", res.digests.len());
        return ExitCode::FAILURE;
    }
    let exp_pcr9 = manifest.expected_pcr9();
    let matched = ct_eq(&res.digests[1], &exp_pcr9);
    println!("PCR4={}", hex_encode(&res.digests[0]));
    println!("LIVE_PCR9={}", hex_encode(&res.digests[1]));
    println!("EXPECTED_PCR9={}", hex_encode(&exp_pcr9));
    println!("PCR9_MATCH={}", if matched { 1 } else { 0 });
    if matched { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
""")
run_host(["cargo", "build", "--offline", "--release", "--target", "x86_64-unknown-freebsd"], cwd=pcr_tool_dir)
pcr_tool_bin = pcr_tool_dir / "target/x86_64-unknown-freebsd/release/tess-pcr9-tool"
run_host([LLVM_STRIP, "--strip-debug", str(pcr_tool_bin)])

tpm_bin_stripped = WORK / "atrium-tpm"
shutil.copy2(ATRIUM_TPM_BIN, tpm_bin_stripped)
run_host([LLVM_STRIP, "--strip-debug", str(tpm_bin_stripped)])

add_row("host_fixtures", 0, f"P-256 keypair, boot.manifest+sig (expected_pcr9={expected_pcr9[:16]}...), rogue_unsigned.ko, tess-pcr9-tool")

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

with tarfile.open(STAGE_TAR, "w") as tf:
    tf.add(KERNEL_BIN, arcname="kernel")
    tf.add(TESSERA_KO, arcname="tessera_fs.ko")
    tf.add(ATRIUM_KSIG_KO, arcname="atrium_ksig.ko")
    tf.add(LOADER_LUA_EFI, arcname="loader_lua.efi")
    tf.add(MKFS_TESSERA, arcname="mkfs-tessera")
    tf.add(TESSERA_FSCK, arcname="tessera-fsck")
    tf.add(tpm_bin_stripped, arcname="atrium-tpm")
    tf.add(pcr_tool_bin, arcname="tess-pcr9-tool")
    tf.add(manifest_path, arcname="boot.manifest")
    tf.add(sig_path, arcname="boot.manifest.sig")
    tf.add(root_toml_path, arcname="root.toml")
    tf.add(WORK / "boot_keys_tunable.txt", arcname="boot_keys_tunable.txt")
    tf.add(WORK / "expected_pcr9.txt", arcname="expected_pcr9.txt")
    tf.add(rogue_ko, arcname="rogue_unsigned.ko")

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
cold_poweroff_rc = -1
try:
    subprocess.run(["cp", "-c", str(BASE_RAW), str(PREP_RAW)], check=True)
    subprocess.run(["truncate", "-s", "4G", str(TARGET_RAW)], check=True)
    TPM_STATE_DIR.mkdir(parents=True, exist_ok=True)
    os.chmod(TPM_STATE_DIR, 0o700)

    x86_base = [VAAHANA, "x86-sys"]
    if platform.system() == "Linux" and platform.machine() == "x86_64":
        x86_base += ["--accel", os.environ.get("VAAHANA_ACCEL", "auto")]
    x86_common = x86_base + [
        "--firmware", UEFI_X86,
        "--pci",
        "--smp", "4",
        "--mem", "4G",
        "--serial", "stdio",
        "--net", "--net-restrict",
    ]

    # Phase 1: boot PREP_RAW -> nextboot ATRIUM-NODEBUG -> load tessera_fs.ko -> build TARGET_RAW
    vmm_prep = x86_common + [
        "--disk", str(PREP_RAW), "--disk", str(TARGET_RAW), "--disk", f"{STAGE_TAR},ro",
    ]
    with open(EVIDENCE_DIR / "prep-serial.log", "wb") as logf1:
        proc = subprocess.Popen(vmm_prep, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1)
        _, p0 = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 90, start_pos=p0)

        stage_k_sh = r"""set -u
D=/var/tmp/tessroot
mkdir -p "$D" /boot/kernel.atrium
tar xf /dev/vtbd2 -C "$D"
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
        proc.wait(timeout=180)
        proc = None

    with open(EVIDENCE_DIR / "prep-boot2-serial.log", "wb") as logf1b:
        proc = subprocess.Popen(vmm_prep, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1b)
        _, p1 = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 90, start_pos=p1)

        prep_sh = r"""set -u
D=/var/tmp/tessroot
mkdir -p /mnt/esp /mnt/traw
kldstat -q -n tessera_fs || kldload "$D/tessera_fs.ko"

gpart destroy -F vtbd1 >/dev/null 2>&1 || true
gpart create -s gpt vtbd1
gpart add -t efi -s 64M -a 1m vtbd1
gpart add -t freebsd-ufs -l atrium-defroot -a 1m vtbd1

newfs_msdos -F 32 -c 1 /dev/vtbd1p1 >/dev/null 2>&1
mount -t msdosfs /dev/vtbd1p1 /mnt/esp
mkdir -p /mnt/esp/EFI/BOOT /mnt/esp/efi/freebsd
cp "$D/loader_lua.efi" /mnt/esp/EFI/BOOT/BOOTX64.EFI
printf 'currdev="disk0p2:"\n' > /mnt/esp/efi/freebsd/loader.env
ESP_HAS_KERN=$(find /mnt/esp -name 'kernel' -o -name '*.ko' -o -name 'boot.manifest*' | wc -l | tr -d ' ')
umount /mnt/esp

P2MIB=$(( $(diskinfo /dev/vtbd1p2 | awk '{print $3}') / 1048576 ))
"$D/mkfs-tessera" --create -s "$P2MIB" /dev/vtbd1p2 >/dev/null
mount -t tessera /dev/vtbd1p2 /mnt/traw

for dir in bin sbin lib libexec rescue etc; do
    tar -C / -cpf - "$dir" | tar -xpf - -C /mnt/traw
done
mkdir -p /mnt/traw/root /mnt/traw/usr /mnt/traw/dev /mnt/traw/proc /mnt/traw/tmp /mnt/traw/mnt /mnt/traw/var /mnt/traw/var/tmp /mnt/traw/usr/local/bin /mnt/traw/boot/kernel /mnt/traw/boot/modules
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
install -m 0755 "$D/tess-pcr9-tool" /mnt/traw/usr/local/bin/tess-pcr9-tool
install -m 0555 "$D/rogue_unsigned.ko" /mnt/traw/var/tmp/rogue_unsigned.ko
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
vfs.root.mountfrom="tessera:/dev/gpt/atrium-defroot"
vfs.root.mountfrom.options="rw"
kern.sched.name="Laminar"
autoboot_delay="1"
EOF

cat > /mnt/traw/etc/fstab <<'EOF'
/dev/gpt/atrium-defroot	/	tessera	rw	0	0
EOF

cat > /mnt/traw/etc/rc.conf <<'EOF'
hostname="atrium-defroot-amd64"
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
echo "PREP_DONE esp_has_kern=$ESP_HAS_KERN fsck_rc=$FSCK_RC p2_mib=$P2MIB"
"""
        b64 = base64.b64encode(prep_sh.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/prep.sh && chmod 755 /var/tmp/prep.sh", "WPREP", 60)
        prep_out = send_cmd(proc, reader, "sh /var/tmp/prep.sh", "RPREP", 360)
        (EVIDENCE_DIR / "prep-run.log").write_text(prep_out)
        m_prep = re.search(r"PREP_DONE esp_has_kern=(\d+) fsck_rc=(\d+) p2_mib=(\d+)", prep_out)
        if m_prep and m_prep.group(1) == "0" and m_prep.group(2) == "0":
            add_row("prep_tessera_root_disk", 0, f"target.raw ESP (no kernel/kmods/manifests) + Tessera root {m_prep.group(3)} MiB fsck=0")
        else:
            add_row("prep_tessera_root_disk", 1, f"prep failed: {prep_out[-400:]}")

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=180)
        proc = None

    if PREP_RAW.exists():
        PREP_RAW.unlink()

    # Phase 2: cold boot TARGET_RAW alone with fresh swtpm state and tpm2 firmware
    if len(rows) >= 2 and rows[1][1] == 0:
        vmm_cold = x86_common + [
            "--tpm-state", str(TPM_STATE_DIR),
            "--disk", str(TARGET_RAW),
        ]
        with open(EVIDENCE_DIR / "coldboot-serial.log", "wb") as logf2:
            proc = subprocess.Popen(vmm_cold, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            reader2 = SerialReader(proc, logf2)
            try:
                _, p0 = reader2.wait_for(rb"login:", 360)
                proc.stdin.write(b"root\r")
                proc.stdin.flush()
                reader2.wait_for(rb"(?:root@.*#|# )", 90, start_pos=p0)
                add_row("cold_boot_tessera_root_amd64", 0, "cold booted sole-disk amd64 target.raw with swtpm via loader_lua.efi straight from Tessera root")

                verify_sh = r"""set -u
RES=/tmp/tess_verify.tsv
rm -f "$RES"
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; }

ROOT_MNT=$(mount -p | awk '$2 == "/" {print $1 ":" $3 ":" $4; exit}')
DF_FS=$(df -T / | awk 'NR==2 {print $2}')
if [ "$DF_FS" = "tessera" ] && echo "$ROOT_MNT" | grep -q '/dev/gpt/atrium-defroot:tessera:rw'; then
    rec "root_mounted_tessera" 0 "$ROOT_MNT"
else
    rec "root_mounted_tessera" 1 "df_fs=$DF_FS root_mnt=$ROOT_MNT"
fi

MVER=$(kenv -q atrium.boot.manifest_verified 2>/dev/null || echo ERR)
MREL=$(kenv -q atrium.boot.release 2>/dev/null || echo ERR)
PCR9M=$(kenv -q atrium.tpm.pcr9_measured 2>/dev/null || echo ERR)
if [ "$MVER" = "1" ] && [ "$MREL" = "16.0-atrium-tessera-amd64" ] && [ "$PCR9M" = "1" ]; then
    rec "p5b_manifest_verified_on_tessera" 0 "manifest_verified=1 pcr9_measured=1 release=$MREL"
else
    rec "p5b_manifest_verified_on_tessera" 1 "mver=$MVER pcr9m=$PCR9M mrel=$MREL"
fi

TPM0_OK=0; [ -c /dev/tpm0 ] && TPM0_OK=1
PROBE_OUT=$(/usr/local/bin/atrium-tpm probe 2>&1)
PROBE_RC=$?
PCR9_OUT=$(/usr/local/bin/tess-pcr9-tool /dev/tpm0 /boot/kernel/boot.manifest 2>&1)
PCR9_RC=$?
LIVE_PCR4=$(printf '%s\n' "$PCR9_OUT" | sed -n 's/^PCR4=//p')
LIVE_PCR9=$(printf '%s\n' "$PCR9_OUT" | sed -n 's/^LIVE_PCR9=//p')
EXP_HOST=$(cat /var/tmp/expected_pcr9.txt | tr -d '\r\n')
PCR9_MATCH=$(printf '%s\n' "$PCR9_OUT" | sed -n 's/^PCR9_MATCH=//p')
if [ "$TPM0_OK" = "1" ] && [ $PROBE_RC -eq 0 ] && [ $PCR9_RC -eq 0 ] && \
   [ "$PCR9_MATCH" = "1" ] && [ -n "$LIVE_PCR9" ] && [ "$LIVE_PCR9" = "$EXP_HOST" ] && \
   [ -n "$LIVE_PCR4" ] && [ "$LIVE_PCR4" != "0000000000000000000000000000000000000000000000000000000000000000" ] && \
   echo "$PROBE_OUT" | grep -q "present: true" && echo "$PROBE_OUT" | grep -q "loader_measured: true"; then
    rec "swtpm_pcr4_and_pcr9_match_on_tessera" 0 "PCR4=$LIVE_PCR4 PCR9=$LIVE_PCR9 == SHA256(0^32||SHA256(boot.manifest))"
else
    rec "swtpm_pcr4_and_pcr9_match_on_tessera" 1 "tpm0=$TPM0_OK probe_rc=$PROBE_RC pcr9_rc=$PCR9_RC match=$PCR9_MATCH pcr4=$LIVE_PCR4 live=$LIVE_PCR9 host=$EXP_HOST"
fi

SCHED=$(sysctl -n kern.sched.name 2>/dev/null || echo ERR)
KLP=$(sysctl -n kern.klp.enabled 2>/dev/null || echo ERR)
REQ_SIG=$(sysctl -n kern.kld.require_sig 2>/dev/null || echo ERR)
KSIG_REG=$(sysctl -n kern.atrium_ksig.kld_registered 2>/dev/null || echo ERR)
KCNT=$(sysctl -n kern.atrium_ksig.key_count 2>/dev/null || echo ERR)
if [ "$SCHED" = "Laminar" ] && [ "$KLP" = "1" ] && [ "$REQ_SIG" = "1" ] && [ "$KSIG_REG" = "1" ] && [ "$KCNT" = "1" ]; then
    rec "boot_time_require_sig_on_tessera" 0 "sched=$SCHED klp=$KLP require_sig=$REQ_SIG ksig_registered=$KSIG_REG key_count=$KCNT"
else
    rec "boot_time_require_sig_on_tessera" 1 "sched=$SCHED klp=$KLP req_sig=$REQ_SIG ksig=$KSIG_REG kcnt=$KCNT"
fi

HAS_TESS=$(kldstat -q -n tessera_fs && echo 1 || echo 0)
HAS_KSIG=$(kldstat -q -n atrium_ksig && echo 1 || echo 0)
if [ "$HAS_TESS" = "1" ] && [ "$HAS_KSIG" = "1" ]; then
    rec "kmods_preloaded_from_tessera" 0 "tessera_fs.ko and atrium_ksig.ko preloaded by loader_lua.efi"
else
    rec "kmods_preloaded_from_tessera" 1 "tessera_fs=$HAS_TESS atrium_ksig=$HAS_KSIG"
fi

FAIL_BEFORE=$(sysctl -n kern.kld.verifies_fail 2>/dev/null || echo 0)
kldload /var/tmp/rogue_unsigned.ko >/tmp/rogue_load.out 2>&1
ROGUE_RC=$?
FAIL_AFTER=$(sysctl -n kern.kld.verifies_fail 2>/dev/null || echo 0)
if [ "$ROGUE_RC" -ne 0 ] && ! kldstat -q -n rogue_unsigned && [ "$FAIL_AFTER" -gt "$FAIL_BEFORE" ]; then
    rec "unsigned_kldload_refused_on_tessera" 0 "rogue_unsigned.ko refused (rc=$ROGUE_RC verifies_fail $FAIL_BEFORE->$FAIL_AFTER)"
else
    rec "unsigned_kldload_refused_on_tessera" 1 "rc=$ROGUE_RC fail=$FAIL_BEFORE->$FAIL_AFTER out=$(cat /tmp/rogue_load.out)"
fi

TEST_FILE=/var/tmp/tessera_rw_smoke.bin
dd if=/dev/urandom of="$TEST_FILE" bs=4096 count=16 2>/dev/null
sync
WSHA=$(sha256 -q "$TEST_FILE")
RSHA=$(cat "$TEST_FILE" | sha256 -q)
if [ -n "$WSHA" ] && [ "$WSHA" = "$RSHA" ]; then
    rec "tessera_rw_roundtrip" 0 "64KiB rw roundtrip on / matched sha256=$WSHA"
else
    rec "tessera_rw_roundtrip" 1 "w=$WSHA r=$RSHA"
fi
rm -f "$TEST_FILE"

PANICS=$(dmesg | grep -ciE 'panic:|fatal trap' || true)
MF=$(kenv -q vfs.root.mountfrom 2>/dev/null || echo ERR)
if [ "$PANICS" = "0" ] && [ "$MF" = "tessera:/dev/gpt/atrium-defroot" ]; then
    rec "non_interference" 0 "dmesg panics=0 vfs.root.mountfrom=$MF"
else
    rec "non_interference" 1 "panics=$PANICS mountfrom=$MF"
fi

echo '---RESULTS_BEGIN---'
cat "$RES"
echo '---RESULTS_END---'
mount -p > /tmp/mount.txt
kldstat > /tmp/kldstat.txt
echo '---MOUNT---'; cat /tmp/mount.txt
echo '---KLDSTAT---'; cat /tmp/kldstat.txt
"""
                b64v = base64.b64encode(verify_sh.encode()).decode()
                send_cmd(proc, reader2, f"printf '%s' '{b64v}' | b64decode -r > /tmp/verify.sh && chmod 755 /tmp/verify.sh", "WVER", 60)
                vout = send_cmd(proc, reader2, "sh /tmp/verify.sh", "RVER", 180)
                (EVIDENCE_DIR / "coldboot-verify.txt").write_text(vout)
                in_res = False
                for ln in vout.splitlines():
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
                cold_poweroff_rc = proc.wait(timeout=180)
                proc = None
            except Exception as exc:
                add_row("cold_boot_tessera_root_amd64", 1, f"cold boot failed: {exc}")
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    subprocess.run(
        ["python3", str(ROOT / "scripts/disposable-vm-cleanup.py"), str(VM_DIR), PREP_RAW.name, TARGET_RAW.name],
        check=False,
    )
    shutil.rmtree(TPM_STATE_DIR, ignore_errors=True)
    if STAGE_TAR.exists():
        STAGE_TAR.unlink()
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

leftover_raws = [p.name for p in VM_DIR.glob("*.raw") if p.name != BASE_RAW.name]
cleanup_ok = 0 if (not PREP_RAW.exists() and not TARGET_RAW.exists() and not TPM_STATE_DIR.exists() and not STAGE_TAR.exists() and not leftover_raws) else 1
add_row("acpi_poweroff", 0 if cold_poweroff_rc == 0 else 1, f"ACPI S5 clean poweroff (rc={cold_poweroff_rc})")
add_row("disposable_cleanup", cleanup_ok, f"disposable-vm-cleanup.py removed temp disks and swtpm state; leftovers={leftover_raws}")

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
PY

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
