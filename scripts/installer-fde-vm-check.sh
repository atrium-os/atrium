#!/bin/sh
# installer-fde-vm-check.sh: End-to-end live Conditor A/B Tessera FDE install ->
# detach live media -> autonomous FDE cold boot (plain hardened UFS /boot +
# sealed Tessera /root-a + sealed Tessera /var) -> OOBE + arcad FDE_IMPORT ->
# live TKEY_FORMAT_FDE_SLOT formatting & mounting of inactive Slot B under
# Vaahana x86-sys.
#
# Usage:
#   sh scripts/installer-fde-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,9p' "$0"
            exit 0
            ;;
        *)
            printf 'installer-fde-vm-check: unknown argument: %s\n' "$1" >&2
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
ATRIUM_FDE_BIN="${ATRIUM_FDE_BIN:-$ROOT/atrium-fde/target/$RUST_TARGET/release/atrium-fde}"
ATRIUM_LIVEUPD_BIN="${ATRIUM_LIVEUPD_BIN:-$ROOT/atrium-liveupd/target/$RUST_TARGET/release/atrium-liveupd}"
MKFS_TESSERA="${MKFS_TESSERA:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera}"
TESSERA_FSCK="${TESSERA_FSCK:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck}"
DEVFS_RULES="${DEVFS_RULES:-$ROOT/etc/atrium.devfs.rules}"
BUILD_LIVE_SH="${BUILD_LIVE_SH:-$ROOT/scripts/build-live-installer.sh}"

LLVM_NM="${LLVM_NM:-/opt/homebrew/opt/llvm/bin/llvm-nm}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/installer-fde-gate}"
FDE_SUITE="${FDE_SUITE:-xchacha}"

gate_begin installer-fde-vm-check 12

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
ok "prerequisites (vaahana --efivars/--nvme, ATRIUM-NODEBUG, FDE loader_lua.efi, conditor/oobe/arca/fde/liveupd/tessera tools)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR/work"
RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
PREP_RAW_NAME="inst-fde-prep-${RUN_ID}.raw"
LIVE_WORK_RAW_NAME="inst-fde-livework-${RUN_ID}.raw"
LIVE_MEDIA_RAW_NAME="inst-fde-livemedia-${RUN_ID}.raw"
TARGET_NVME_RAW_NAME="inst-fde-nvme-${RUN_ID}.raw"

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
import fcntl
import hashlib
import json
import os
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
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
STAGE_TAR = Path(tempfile.gettempdir()) / f"inst-fde-stage-{os.getpid()}.tar"
EFIVARS_FD = EVIDENCE_DIR / "efivars-live-fde.fd"
TPM_STATE_DIR = WORK / "swtpm-state"
LIVE_STAGE_DIR = WORK / "live-stage"

CROCKFORD_6X5_RE = re.compile(r"^[0-9A-HJKMNP-TV-Z]{5}(?:-[0-9A-HJKMNP-TV-Z]{5}){5}$")
GIB = 1024 * 1024 * 1024
MIB = 1024 * 1024
FDE_PASSPHRASE = "Conditor-FDE-Pass-2026"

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

keys_dir = WORK / "keys"
keys_dir.mkdir(parents=True)

# P-256 boot keypair + root.toml + signed boot.manifest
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
m_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-installer-fde"]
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
    "--loader", str(LOADER_LUA_EFI),
])
assert (LIVE_STAGE_DIR / "root/usr/local/bin/conditord").exists(), "live-stage missing conditord"
assert (LIVE_STAGE_DIR / "esp/EFI/BOOT/BOOTX64.EFI").exists(), "live-stage missing BOOTX64.EFI"

add_row(
    "host_fixtures_and_live_stage",
    0,
    f"P-256 root.toml + boot.manifest + live-stage built (suite={FDE_SUITE})",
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

def dual_re(text: str) -> bytes:
    """Match literal `text` on either single console or OVMF dual comconsole+efi (doubled chars)."""
    return b"".join(re.escape(bytes([b])) + b"{1,2}" for b in text.encode("ascii"))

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
    tf.add(LOADER_LUA_EFI, arcname="loader_lua.efi")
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
    tf.add(manifest_path, arcname="boot.manifest")
    tf.add(sig_path, arcname="boot.manifest.sig")
    tf.add(WORK / "root.toml", arcname="root.toml")
    tf.add(WORK / "boot_keys_tunable.txt", arcname="boot_keys_tunable.txt")

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
try:
    subprocess.run(["cp", "-c", str(BASE_RAW), str(PREP_RAW)], check=True)
    subprocess.run(["truncate", "-s", "8G", str(LIVE_WORK_RAW)], check=True)
    subprocess.run(["truncate", "-s", "2304M", str(LIVE_MEDIA_RAW)], check=True)
    # 16 GiB NVMe triggers Conditor's default 5-partition A/B layout (ESP + UFS /boot + root-a + root-b + data).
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

    # ── Phase 1: Assemble standalone bootable live installer GPT disk ─────────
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
         "$BASE_TREE/etc/rc.d" "$BASE_TREE/var/db/atrium"
chmod 700 "$BASE_TREE/root"
chmod 1777 "$BASE_TREE/tmp" "$BASE_TREE/var/tmp"
tar --no-fflags -C /usr -cpf - --exclude 'obj' --exclude 'src' --exclude 'tests' --exclude 'lib/debug' --exclude 'local/lib/debug' bin sbin lib libexec libdata share/misc | tar --no-fflags -xpf - -C "$BASE_TREE/usr"
mtree -deU -f /etc/mtree/BSD.var.dist -p "$BASE_TREE/var" >/dev/null 2>&1 || true

for kdir in "$BASE_TREE/boot/kernel" "$BASE_TREE/boot/kernel.A"; do
    cp /mnt/livework/kernel "$kdir/kernel"
    cp /mnt/livework/tessera_fs.ko "$kdir/tessera_fs.ko"
    cp /mnt/livework/atrium_ksig.ko "$kdir/atrium_ksig.ko"
    chmod 555 "$kdir/kernel" "$kdir/tessera_fs.ko" "$kdir/atrium_ksig.ko"
    cp /mnt/livework/boot.manifest "$kdir/boot.manifest"
    cp /mnt/livework/boot.manifest.sig "$kdir/boot.manifest.sig"
    chmod 644 "$kdir/boot.manifest" "$kdir/boot.manifest.sig"
    /usr/sbin/kldxref "$kdir"
done
cp /mnt/livework/boot.manifest "$BASE_TREE/boot/boot.manifest"
cp /mnt/livework/boot.manifest.sig "$BASE_TREE/boot/boot.manifest.sig"
cp /mnt/livework/root.toml "$BASE_TREE/etc/atrium/opifex/root.toml"
cp /mnt/livework/atrium.devfs.rules "$BASE_TREE/usr/local/etc/atrium/devfs.rules"
chmod 644 "$BASE_TREE/usr/local/etc/atrium/devfs.rules" "$BASE_TREE/etc/atrium/opifex/root.toml" \
          "$BASE_TREE/boot/boot.manifest" "$BASE_TREE/boot/boot.manifest.sig"

for b in atrium-oobe atrium-tpm arcad arca-probe atrium-fde atrium-liveupd tessera-fsck; do
    install -m 0755 "/mnt/livework/bin/$b" "$BASE_TREE/usr/local/bin/$b"
done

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

# Accounts needed by OOBE / Arca / FDE / liveupd tests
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

for b in conditord atrium-install-tui atrium-oobe atrium-tpm arcad arca-probe atrium-fde atrium-liveupd mkfs-tessera tessera-fsck; do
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

    # ── Phase 2: Live installer boots & runs Conditor A/B FDE install onto 16G NVMe ──
    vmm_live = x86_common + [
        "--tpm-state", str(TPM_STATE_DIR),
        "--efivars", str(EFIVARS_FD),
        "--disk", f"{LIVE_MEDIA_RAW},ro",
        "--nvme", str(TARGET_NVME_RAW),
    ]
    with vm_session(vmm_live, EVIDENCE_DIR / "phase2-live-fde-install.log") as (proc, reader2):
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
            add_row("phase2_boot_standalone_live_media", 0, "booted standalone ro atrium-live with conditord socket 0660")
        else:
            add_row("phase2_boot_standalone_live_media", 1, f"live boot invariant failed: {live_chk_out[-300:]}")

        plan = {
            "target_disk": "nda0",
            "strategy": {"mode": "guided-uefi"},
            "username": "alice",
            "full_name": "Alice Fde",
            "hostname": "atrium-fde-nvme",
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
            f"printf '%s' '{FDE_PASSPHRASE}' > /tmp/fde_pass.txt && "
            f"chmod 0600 /tmp/fde_pass.txt && "
            f"/usr/local/bin/atrium-install-tui --socket /atrium/sockets/installer/conditord.sock "
            f"--unattended /tmp/plan.json --fde passphrase --fde-suite {FDE_SUITE} "
            f"--fde-passphrase-fd 3 3< /tmp/fde_pass.txt > /tmp/install.log 2>&1; "
            f"echo INST_RC=$?; cat /tmp/install.log"
        )
        inst_out = send_cmd(proc, reader2, inst_cmd, "NVMEFDE", 480)
        (EVIDENCE_DIR / "phase2-install.log").write_text(inst_out)
        m_rec = re.search(r"^\s*([0-9A-HJKMNP-TV-Z]{5}(?:-[0-9A-HJKMNP-TV-Z]{5}){5})\r?$", inst_out, re.M)
        if "INST_RC=0" in inst_out and "100%" in inst_out and m_rec and CROCKFORD_6X5_RE.match(m_rec.group(1)):
            add_row("phase2_conditor_fde_ab_install", 0, f"Conditor A/B FDE install (suite={FDE_SUITE}) completed 100%, valid 6x5 recovery key")
        else:
            add_row("phase2_conditor_fde_ab_install", 1, f"Conditor FDE install failed: {inst_out[-500:]}")

        # Verify hardened plain UFS /boot + staged FDE headers/HWM/A-B config
        p2_verify_sh = r"""set -u
gpart show -l nda0
if /sbin/tunefs -p /dev/nda0p2 2>&1 | grep -qiE 'soft updates:.*enabled|soft updates journaling:.*enabled|gjournal.*enabled'; then SU_BAD=1; else SU_BAD=0; fi
mkdir -p /tmp/chkboot
mount -t ufs -o ro /dev/nda0p2 /tmp/chkboot
MNT_RC=$?
HAS_FILES=1
for f in fde.hdr fde.hdr.bak fde.hwm fde.hwm.bak root.toml loader.conf loader.conf.d/atrium-ab.conf; do
    test -f "/tmp/chkboot/$f" || HAS_FILES=0
done
STAT_JSON=$(/usr/local/bin/atrium-fde status --boot-dir /tmp/chkboot --json 2>&1 || true)
umount /tmp/chkboot || true
rmdir /tmp/chkboot 2>/dev/null || true
printf 'P2_BOOT su_bad=%s mnt=%s files=%s\n%s\n' "$SU_BAD" "$MNT_RC" "$HAS_FILES" "$STAT_JSON"
"""
        b64_p2v = base64.b64encode(p2_verify_sh.encode()).decode()
        p2v_out = send_cmd(proc, reader2, f"printf '%s' '{b64_p2v}' | b64decode -r > /tmp/p2v.sh && sh /tmp/p2v.sh", "P2BOOT", 60)
        (EVIDENCE_DIR / "phase2-boot-check.log").write_text(p2v_out)
        if (
            "P2_BOOT su_bad=0 mnt=0 files=1" in p2v_out
            and '"hdr_present": true' in p2v_out
            and '"hdr_nvols": 2' in p2v_out
            and '"passphrase"' in p2v_out
            and '"recovery"' in p2v_out
        ):
            add_row("phase2_verify_plain_ufs_and_fde_metadata", 0, "/boot plain UFS (no -U/-j), fde.{hdr,hwm}+.bak, atrium-ab.conf, hdr_nvols=2")
        else:
            add_row("phase2_verify_plain_ufs_and_fde_metadata", 1, f"Phase 2 /boot metadata check failed: {p2v_out[-400:]}")

        poweroff_vm(proc, pre_cmd="service conditord-live stop >/dev/null 2>&1 || true")

    # Delete live media so Phase 3 proves autonomous cold boot from TARGET_NVME_RAW alone
    if LIVE_MEDIA_RAW.exists():
        LIVE_MEDIA_RAW.unlink()

    # ── Phase 3: Autonomous FDE cold boot + OOBE + arcad FDE_IMPORT + live TKEY_FORMAT_FDE_SLOT ──
    vmm_nvme = x86_common + [
        "--tpm-state", str(TPM_STATE_DIR),
        "--efivars", str(EFIVARS_FD),
        "--nvme", str(TARGET_NVME_RAW),
    ]
    with vm_session(vmm_nvme, EVIDENCE_DIR / "phase3-fde-coldboot.log") as (proc, reader3):
        _, p_pw = reader3.wait_for(dual_re("FDE Passphrase (or 6x5 Recovery Key):"), 240)
        proc.stdin.write((FDE_PASSPHRASE + "\r").encode())
        proc.stdin.flush()
        _, p_log = reader3.wait_for(rb"login:", 240, start_pos=p_pw)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader3.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p_log)

        p3_boot_sh = r"""set -u
FA=$(sysctl -n kern.tessera.fde_active 2>/dev/null || echo ERR)
FM=$(sysctl -n kern.tessera.fde_mode 2>/dev/null || echo ERR)
ROOT_MNT=$(mount -p | awk '$2 == "/" {print $1 ":" $3 ":" $4; exit}')
VAR_MNT=$(mount -p | awk '$2 == "/var" {print $1 ":" $3 ":" $4; exit}')
BOOT_MNT=$(mount -p | awk '$2 == "/boot" {print $1 ":" $3 ":" $4; exit}')
ROOT_MODE=$(stat -f '%Lp' /)
LIVE_MARK=0; test -e /etc/atrium/live-media.marker && LIVE_MARK=1
COND_BIN=0; test -e /usr/local/bin/conditord && COND_BIN=1
KMAN=$(kenv -q atrium.boot.manifest_verified || echo ERR)
KPCR9=$(kenv -q atrium.tpm.pcr9_measured || echo ERR)
ID_ALICE=$(id alice 2>/dev/null || echo NOUSER)
FGRP=0; pw groupshow files-alice >/dev/null 2>&1 && FGRP=1
POL=0; test -f /var/db/atrium/alice/policy.toml && POL=1
HHOME=0; test -d /home/alice/Documents && HHOME=1
OOBE_HANDOFF=0; test -f /var/db/atrium/oobe/oobe-pending.toml && OOBE_HANDOFF=1
echo "P3_BOOT fa=$FA fm=$FM root=[$ROOT_MNT] var=[$VAR_MNT] boot=[$BOOT_MNT] mode=$ROOT_MODE livemark=$LIVE_MARK cond=$COND_BIN man=$KMAN pcr9=$KPCR9"
echo "P3_ALICE id=[$ID_ALICE] fgrp=$FGRP pol=$POL home=$HHOME handoff=$OOBE_HANDOFF"
"""
        b64_p3b = base64.b64encode(p3_boot_sh.encode()).decode()
        p3b_out = send_cmd(proc, reader3, f"printf '%s' '{b64_p3b}' | b64decode -r > /tmp/p3b.sh && sh /tmp/p3b.sh", "P3BOOT", 120)
        (EVIDENCE_DIR / "phase3-boot-verify.log").write_text(p3b_out)

        m_b = re.search(
            r"P3_BOOT fa=(\S+) fm=(\S+) root=\[([^\]]+)\] var=\[([^\]]+)\] boot=\[([^\]]+)\] mode=(\S+) livemark=(\d+) cond=(\d+) man=(\S+) pcr9=(\S+)",
            p3b_out,
        )
        if (
            m_b
            and m_b.group(1) == "1"
            and m_b.group(2) == "passphrase"
            and re.match(r"^/dev/gpt/atrium-root-a-[0-9a-f]{8}:tessera:rw$", m_b.group(3))
            and re.match(r"^/dev/gpt/atrium-data-[0-9a-f]{8}:tessera:rw$", m_b.group(4))
            and re.match(r"^/dev/gpt/atrium-boot-[0-9a-f]{8}:ufs:ro,noatime$", m_b.group(5))
            and m_b.group(6) == "755"
            and m_b.group(7) == "0"
            and m_b.group(8) == "0"
            and m_b.group(9) == "1"
            and m_b.group(10) == "1"
        ):
            add_row("phase3_autonomous_fde_coldboot_nvme", 0, f"fde_active=1 mode=passphrase, sealed / & /var, /boot ufs ro,noatime, man=1 pcr9=1")
        else:
            add_row("phase3_autonomous_fde_coldboot_nvme", 1, f"Phase 3 FDE cold boot mismatch: {p3b_out[-450:]}")

        # Run real arcad + atrium-oobe --first-boot-cli (which imports FDE_MK as _ostiarius/Vestibulum)
        oobe_arcad_sh = r"""set -u
AT=/tmp/oobe-arca
AS=/var/db/arca-fde-gate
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
printf '%s\n' 'Atrium-OOBE-FDE-Pass-2026' > "$AT/oobe/pass1.txt"
chown _ostiarius:_ostiarius "$AT/oobe/oobe-pending.toml" "$AT/oobe/pass1.txt"
chmod 0600 "$AT/oobe/oobe-pending.toml" "$AT/oobe/pass1.txt"
rm -f "$AT/oobe/recovery.txt"
su -m _ostiarius -c "ARCA_SOCKET='$AK' /usr/local/bin/atrium-oobe --first-boot-cli --oobe-file '$AT/oobe/oobe-pending.toml' --passcode-file '$AT/oobe/pass1.txt' --recovery-out '$AT/oobe/recovery.txt'" > "$AT/oobe.log" 2>&1
FB_RC=$?
REC_VAL=$(tr -d '\r\n' < "$AT/oobe/recovery.txt" 2>/dev/null || echo MISSING)
UHDR=$(dd if="$AS/users/alice/header" bs=8 count=1 2>/dev/null | tr -cd 'A-Z0-9' || echo MISSING)
FDE_STAT=$(su -m u_fde -c "ARCA_SOCKET='$AK' /usr/local/bin/atrium-fde status" 2>&1 || true)
echo "=== OOBE_ARCAD fb_rc=$FB_RC rec=$REC_VAL hdr=$UHDR ==="
echo "$FDE_STAT"
if [ "$FB_RC" -ne 0 ]; then
    cat "$AT/logs/arcad.log" 2>/dev/null || true
    cat "$AT/oobe.log" 2>/dev/null || true
fi
"""
        b64_oa = base64.b64encode(oobe_arcad_sh.encode()).decode()
        oa_out = send_cmd(proc, reader3, f"printf '%s' '{b64_oa}' | b64decode -r > /tmp/oa.sh && sh /tmp/oa.sh", "OOBEFDE", 120)
        (EVIDENCE_DIR / "phase3-oobe-arcad.log").write_text(oa_out)
        if (
            "P3_ALICE" in p3b_out and "uid=" in p3b_out and "fgrp=1 pol=1 home=1 handoff=1" in p3b_out
            and "OOBE_ARCAD fb_rc=0" in oa_out
            and "hdr=ARCAHDR3" in oa_out
            and "arca_mk:    present" in oa_out
            and "exported:   true" in oa_out
        ):
            add_row("phase3_oobe_boot_and_arcad_fde_import", 0, "atrium-oobe --first-boot-cli sealed alice vault & imported FDE_MK into arcad")
        else:
            add_row("phase3_oobe_boot_and_arcad_fde_import", 1, f"OOBE/arcad FDE_IMPORT failed: {oa_out[-450:]}")

        # Live TKEY_FORMAT_FDE_SLOT formatting & mounting of inactive Slot B (/dev/nda0p4)
        slotb_fmt_sh = r"""set -u
SLOTB_LBL=$(gpart show -l nda0 | awk '$3 == "4" {print $4; exit}')
SLOTB_UUID="bbbbbbbbbbbbbbbbbbbbbbbbbbbb1234"
SLOTB_KID="cccccccccccccccccccccccccccc1234"
/usr/local/bin/atrium-liveupd format-fde-slot --format-only \
    --role root-b --dev /dev/nda0p4 \
    --uuid-hex "$SLOTB_UUID" --key-id-hex "$SLOTB_KID" > /tmp/fmt_slotb.log 2>&1
FMT_RC=$?

mkdir -p /tmp/slotb
mount -t tessera /dev/nda0p4 /tmp/slotb > /tmp/mnt_slotb.log 2>&1
MNT_RC=$?
SENTINEL_GOT=""
if [ "$MNT_RC" -eq 0 ]; then
    printf 'SLOTB_TKEY_FORMAT_OK\n' > /tmp/slotb/slotb.sentinel
    sync
    SENTINEL_GOT=$(cat /tmp/slotb/slotb.sentinel 2>/dev/null || echo READ_ERR)
    umount /tmp/slotb
fi
rmdir /tmp/slotb 2>/dev/null || true

printf 'FMT_SLOTB rc=%s mnt=%s lbl=%s sent=[%s]\n' "$FMT_RC" "$MNT_RC" "$SLOTB_LBL" "$SENTINEL_GOT"
if [ "$FMT_RC" -ne 0 ] || [ "$MNT_RC" -ne 0 ]; then
    cat /tmp/fmt_slotb.log 2>/dev/null || true
    cat /tmp/mnt_slotb.log 2>/dev/null || true
fi
printf '%s\n%s\n%s\n' "$SLOTB_LBL" "$SLOTB_UUID" "$SLOTB_KID" > /tmp/slotb_ids.txt
"""
        b64_sb = base64.b64encode(slotb_fmt_sh.encode()).decode()
        sb_out = send_cmd(proc, reader3, f"printf '%s' '{b64_sb}' | b64decode -r > /tmp/sb_fmt.sh && sh /tmp/sb_fmt.sh", "FMTB", 120)
        (EVIDENCE_DIR / "phase3-tkey-format-slotb.log").write_text(sb_out)
        if "FMT_SLOTB rc=0 mnt=0" in sb_out and "sent=[SLOTB_TKEY_FORMAT_OK]" in sb_out:
            add_row("phase3_live_tkey_format_fde_slot", 0, "live TKEY_FORMAT_FDE_SLOT formatted /dev/nda0p4, mounted sealed Tessera, read/wrote sentinel")
        else:
            add_row("phase3_live_tkey_format_fde_slot", 1, f"live TKEY_FORMAT_FDE_SLOT failed: {sb_out[-450:]}")

        # Privilege-separated atrium-liveupd update-fde-slot-hdr via arcad + atomic /boot update -> ro,noatime
        hdr_upd_sh = r"""set -u
AT=/tmp/oobe-arca
AK="$AT/sock/arcad.sock"
APID="$AT/logs/arcad.pid"
SLOTB_LBL=$(sed -n '1p' /tmp/slotb_ids.txt)
SLOTB_UUID=$(sed -n '2p' /tmp/slotb_ids.txt)
SLOTB_KID=$(sed -n '3p' /tmp/slotb_ids.txt)

rm -rf /tmp/fdeb_live
mkdir -p /tmp/fdeb_live
cp -p /boot/fde.hdr /boot/fde.hdr.bak /boot/fde.hwm /boot/fde.hwm.bak /tmp/fdeb_live/
chown -R u_liveupd:u_liveupd /tmp/fdeb_live
su -m u_liveupd -c "ARCA_SOCKET='$AK' /usr/local/bin/atrium-liveupd update-fde-slot-hdr --boot-dir /tmp/fdeb_live --role root-b --label '$SLOTB_LBL' --uuid-hex '$SLOTB_UUID' --key-id-hex '$SLOTB_KID'" > /tmp/upd_hdr.log 2>&1
UPD_RC=$?

if [ "$UPD_RC" -eq 0 ]; then
    mount -u -o rw,sync,noatime /boot
    for f in fde.hdr fde.hwm; do
        install -m 0600 "/tmp/fdeb_live/$f" "/boot/$f.tmp" && mv -f "/boot/$f.tmp" "/boot/$f"
        install -m 0600 "/tmp/fdeb_live/$f.bak" "/boot/$f.bak.tmp" && mv -f "/boot/$f.bak.tmp" "/boot/$f.bak"
    done
    sync
    mount -u -o ro,noatime /boot
fi
BOOT_AFTER=$(mount -p | awk '$2 == "/boot" {print $3 ":" $4; exit}')
ROOT_STAT_JSON=$(/usr/local/bin/atrium-fde status --boot-dir /boot --json 2>&1 || true)
UFDE_STAT_JSON=$(su -m u_fde -c "ARCA_SOCKET='$AK' /usr/local/bin/atrium-fde status --json" 2>&1 || true)
kill "$(cat "$APID" 2>/dev/null)" 2>/dev/null || true
DMESG_ERR=$(dmesg | grep -E 'panic:|fatal trap|instruction pointer|witness_' | wc -l | tr -d ' ')
printf 'HDR_UPD rc=%s boot=[%s] dmesg_err=%s\nROOT_STAT:\n%s\nUFDE_STAT:\n%s\n' "$UPD_RC" "$BOOT_AFTER" "$DMESG_ERR" "$ROOT_STAT_JSON" "$UFDE_STAT_JSON"
if [ "$UPD_RC" -ne 0 ]; then
    cat /tmp/upd_hdr.log 2>/dev/null || true
fi
"""
        b64_hu = base64.b64encode(hdr_upd_sh.encode()).decode()
        hu_out = send_cmd(proc, reader3, f"printf '%s' '{b64_hu}' | b64decode -r > /tmp/hu.sh && sh /tmp/hu.sh", "HDRUPD", 90)
        (EVIDENCE_DIR / "phase3-hdr-upsert.log").write_text(hu_out)
        if (
            "HDR_UPD rc=0 boot=[ufs:ro,noatime]" in hu_out
            and '"hdr_present": true' in hu_out
            and '"hdr_nvols": 3' in hu_out
            and '"has_stored_mk": true' in hu_out
            and '"nvols": 3' in hu_out
        ):
            add_row("phase3_liveupd_hdr_upsert_and_boot_guard", 0, "atrium-liveupd updated fde.hdr via arcad (hdr_nvols=3), /boot restored ro,noatime")
        else:
            add_row("phase3_liveupd_hdr_upsert_and_boot_guard", 1, f"liveupd hdr upsert failed: {hu_out[-450:]}")

        m_de = re.search(r"dmesg_err=(\d+)", hu_out)
        dmesg_errs = int(m_de.group(1)) if m_de else 999
        p3_rc = poweroff_vm(proc)
        if p3_rc == 0 and dmesg_errs == 0:
            add_row("phase3_clean_poweroff", 0, "clean ACPI shutdown rc=0, 0 dmesg panics/traps")
        else:
            add_row("phase3_clean_poweroff", 1, f"Phase 3 poweroff rc={p3_rc} dmesg_errs={dmesg_errs}")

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
    leftover_raws = [p.name for p in VM_DIR.glob("inst-fde-*.raw")]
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
