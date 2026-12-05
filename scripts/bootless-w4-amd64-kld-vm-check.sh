#!/bin/sh
# bootless-w4-amd64-kld-vm-check.sh: Swarm 4 Vaahana amd64 KLD signature
# enforcement gate (`kern.kld.require_sig=1` + `kern.securelevel=1` +
# `atrium_ksig.ko` ring-0 ECDSA P-256 verification on ET_REL `.ko` modules).
#
# Usage:
#   sh scripts/bootless-w4-amd64-kld-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN      default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI_X86 default: $HOME/src/vaahana/guest/uefi/vaahana-uefi-x86.fd
#   BASE_RAW         default: $HOME/atrium-vm/vaahana-amd64/base.raw
#   KLP_OBJ_ROOT     default: $HOME/atrium-vm/klp-obj-amd64 (read-only)
#   USER_SYSROOT     default: <repo>/sysroot-amd64
#   VAAHANA_LOCK     default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR     default: <repo>/scratch/bootless-w4-gate/amd64-kld
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,18p' "$0"
            exit 0
            ;;
        *)
            printf 'bootless-w4-amd64-kld-vm-check: unknown argument: %s\n' "$1" >&2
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
VAAHANA_UEFI_X86="${VAAHANA_UEFI_X86:-$HOME/src/vaahana/guest/uefi/vaahana-uefi-x86.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-amd64/base.raw}"
KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/atrium-vm/klp-obj-amd64}"
KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/sys/ATRIUM-NODEBUG}"
KLP_SYSROOT="${KLP_SYSROOT:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/amd64.amd64/tmp}"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot-amd64}"

ATRIUM_KLP_BIN="${ATRIUM_KLP_BIN:-$ROOT/atrium-klp/target/release/atrium-klp}"
KLPCTL_BIN="${KLPCTL_BIN:-$ROOT/atrium-klp/target/$RUST_TARGET/release/klpctl}"
ATRIUM_KSIG_KO="${ATRIUM_KSIG_KO:-$KLP_OBJ_ROOT/atrium_ksig.ko}"

CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLD="${LLD:-/opt/homebrew/opt/lld/bin/ld.lld}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/bootless-w4-gate/amd64-kld}"

KERNEL_BIN="$KLP_KERNEL_OBJ/kernel"
LDSCRIPT_KMOD_AMD64="$ROOT/freebsd-src/usr/src/sys/conf/ldscript.kmod.amd64"

# 12 checks total:
#   1 prerequisites
#   + 1 host fixtures (fresco.ko v1/v2/rogue/tampered/wrongkey + atrium-klp sign/verify)
#   + 1 boot ATRIUM-NODEBUG amd64 + atrium_ksig.ko + boot_keys
#   + 1 lock-in (kern.kld.require_sig=1 + kern.securelevel=1)
#   + 3 negative kldload refusals (unsigned, 1-byte tampered, wrong-key)
#   + 2 positive kldload + hot-swap at securelevel=1 (v1 load + v1->v2 swap)
#   + 1 non-interference (no dmesg panic/trap, kenv intact)
#   + 1 ACPI S5 clean poweroff
#   + 1 disposable cleanup (zero .raw leftovers)
gate_begin bootless-w4-amd64-kld-vm-check 12

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI_X86" ] || gate_abort "VAAHANA_UEFI_X86 missing: $VAAHANA_UEFI_X86"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] || gate_abort "ATRIUM-NODEBUG kernel missing: $KERNEL_BIN"
[ -f "$ATRIUM_KSIG_KO" ] || gate_abort "atrium_ksig.ko missing: $ATRIUM_KSIG_KO"
[ -f "$LDSCRIPT_KMOD_AMD64" ] || gate_abort "ldscript.kmod.amd64 missing: $LDSCRIPT_KMOD_AMD64"
[ -f "$USER_SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$USER_SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $USER_SYSROOT"
[ -x "$CLANG" ] && [ -x "$LLD" ] && [ -x "$LLVM_STRIP" ] \
    || gate_abort "clang/ld.lld/llvm-strip missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] || gate_abort "disposable-vm-cleanup.py missing"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --bin atrium-klp) \
        || gate_abort "host build atrium-klp failed"
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --target "$RUST_TARGET" --bin klpctl) \
        || gate_abort "cross-build klpctl ($RUST_TARGET) failed"
fi

[ -x "$ATRIUM_KLP_BIN" ] || gate_abort "atrium-klp binary missing: $ATRIUM_KLP_BIN"
[ -x "$KLPCTL_BIN" ] || gate_abort "klpctl binary missing: $KLPCTL_BIN"
ok "prerequisites (amd64 vaahana x86-sys, uefi-x86, base.raw, klp-obj-amd64, atrium_ksig.ko, atrium-klp, klpctl)"

WORK_DIR="$EVIDENCE_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$EVIDENCE_DIR" "$WORK_DIR"

RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="w4-amd64-kld-run-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/w4-amd64-kld-stage-${RUN_ID}.tar"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" "$RUN_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI_X86" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$KLP_KERNEL_OBJ" "$KLP_SYSROOT" "$ATRIUM_KSIG_KO" "$LDSCRIPT_KMOD_AMD64" \
    "$ATRIUM_KLP_BIN" "$KLPCTL_BIN" "$CLANG" "$LLD" "$LLVM_STRIP" \
    "$EVIDENCE_DIR" "$WORK_DIR" "$RESULTS_FILE" "$VM_DIR" "$RUN_RAW_NAME" "$STAGE_TAR" <<'PY' || py_rc=$?
import fcntl
import hashlib
import os
import platform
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
    ROOT_S, VAAHANA, UEFI_X86, BASE_RAW, LOCK_PATH,
    KLP_KERNEL_OBJ_S, KLP_SYSROOT, ATRIUM_KSIG_KO, LDSCRIPT_KMOD_AMD64,
    ATRIUM_KLP, KLPCTL, CLANG, LLD, LLVM_STRIP,
    EVIDENCE_DIR_S, WORK_DIR_S, RESULTS_FILE_S, VM_DIR_S, RUN_RAW_NAME, STAGE_TAR_S,
) = sys.argv[1:21]

ROOT = Path(ROOT_S)
SRC = ROOT / "freebsd-src/usr/src"
KOBJ = Path(KLP_KERNEL_OBJ_S)
KERNEL_BIN = KOBJ / "kernel"
EVIDENCE_DIR = Path(EVIDENCE_DIR_S)
WORK = Path(WORK_DIR_S)
RESULTS_FILE = Path(RESULTS_FILE_S)
VM_DIR = Path(VM_DIR_S)
RUN_RAW = VM_DIR / RUN_RAW_NAME
STAGE_TAR = Path(STAGE_TAR_S)
SERIAL_LOG = EVIDENCE_DIR / "vaahana-w4-amd64-kld-serial.log"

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


# ---------------------------------------------------------------------------
# 1. Generate P-256 keys & build amd64 ET_REL fresco.ko fixtures
# ---------------------------------------------------------------------------
keys_dir = WORK / "keys"
keys_dir.mkdir(parents=True)
boot_priv = keys_dir / "boot_priv.pem"
boot_pub = keys_dir / "boot_pub.pem"
wrong_priv = keys_dir / "wrong_priv.pem"
wrong_pub = keys_dir / "wrong_pub.pem"

for priv, pub in ((boot_priv, boot_pub), (wrong_priv, wrong_pub)):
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

kmod_cflags = [
    CLANG, "-target", "x86_64-unknown-freebsd16.0",
    f"--sysroot={KLP_SYSROOT}", f"-B{KLP_SYSROOT}/usr/bin",
    "-c", "-O2", "-pipe", "-fno-common", "-fno-strict-aliasing", "-g", "-gdwarf-4", "-nostdinc",
    f"-I{ROOT}/fresco-kmod", f"-I{KOBJ}", f"-I{SRC}/sys", f"-I{SRC}/sys/contrib/ck/include",
    "-D_KERNEL", "-DKLD_MODULE", "-DHAVE_KERNEL_OPTION_HEADERS",
    "-include", f"{KOBJ}/opt_global.h",
    "-fno-omit-frame-pointer", "-mno-omit-leaf-frame-pointer",
    "-mcmodel=kernel", "-mno-red-zone", "-mno-mmx", "-mno-sse", "-msoft-float",
    "-fno-asynchronous-unwind-tables", "-ffreestanding", "-fwrapv", "-fstack-protector-strong",
    "-fpatchable-function-entry=5,0",
    "-mno-aes", "-mno-avx",
    "-std=gnu17", "-Werror", "-Wno-unused-parameter", "-Wno-unused-function",
]

fresco_orig = (ROOT / "fresco-kmod/fresco.c").read_text()
kmod_dirs = {
    "v1": WORK / "kmods/v1",
    "v2": WORK / "kmods/v2",
    "tampered": WORK / "kmods/tampered",
    "wrongkey": WORK / "kmods/wrongkey",
    "rogue": WORK / "kmods/rogue",
}
for d in kmod_dirs.values():
    d.mkdir(parents=True)


def build_fresco_kmod_amd64(ver: int, out_ko: Path, modname_override: str = ""):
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
    run_host(kmod_cflags + [str(bd / "fresco.c"), "-o", str(bd / "fresco.o")], cwd=KOBJ)
    run_host([
        LLD, "-m", "elf_x86_64_fbsd", "-warn-common", "--build-id=sha1",
        "-T", LDSCRIPT_KMOD_AMD64, "-r",
        "-o", str(out_ko), str(bd / "fresco.o"),
    ])


fresco_v1 = kmod_dirs["v1"] / "fresco.ko"
fresco_v2 = kmod_dirs["v2"] / "fresco.ko"
rogue_ko = kmod_dirs["rogue"] / "rogue_unsigned.ko"
build_fresco_kmod_amd64(1, fresco_v1)
build_fresco_kmod_amd64(2, fresco_v2)
build_fresco_kmod_amd64(99, rogue_ko, "rogue_unsigned")

run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(fresco_v1), "--target-elf", str(fresco_v1), "--target-name", "fresco.ko",
    "--key", str(boot_priv), "--epoch", "1", "--kind", "kmod",
    "--output", str(kmod_dirs["v1"] / "fresco.ko.sig"),
])
run_host([
    ATRIUM_KLP, "verify",
    "--patch", str(fresco_v1), "--sig", str(kmod_dirs["v1"] / "fresco.ko.sig"),
    "--pubkey", str(boot_pub), "--target-elf", str(fresco_v1), "--target-name", "fresco.ko",
    "--min-epoch", "0",
])
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(fresco_v2), "--target-elf", str(fresco_v2), "--target-name", "fresco.ko",
    "--key", str(boot_priv), "--epoch", "2", "--kind", "kmod",
    "--output", str(kmod_dirs["v2"] / "fresco.ko.sig"),
])

flip_elf_text_byte(fresco_v1, kmod_dirs["tampered"] / "fresco.ko")
shutil.copy2(kmod_dirs["v1"] / "fresco.ko.sig", kmod_dirs["tampered"] / "fresco.ko.sig")

shutil.copy2(fresco_v1, kmod_dirs["wrongkey"] / "fresco.ko")
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(kmod_dirs["wrongkey"] / "fresco.ko"),
    "--target-elf", str(kmod_dirs["wrongkey"] / "fresco.ko"),
    "--target-name", "fresco.ko",
    "--key", str(wrong_priv), "--epoch", "1", "--kind", "kmod",
    "--output", str(kmod_dirs["wrongkey"] / "fresco.ko.sig"),
])

add_row("host_fixtures", 0, "amd64 ET_REL fresco.ko v1/v2 signed + rogue_unsigned + tampered + wrongkey")

# ---------------------------------------------------------------------------
# 2. Pack STAGE_TAR
# ---------------------------------------------------------------------------
tmp_stage = WORK / "tar_stage"
tmp_stage.mkdir(parents=True)
stage_items = [
    ("kernel", KERNEL_BIN, False),
    ("atrium_ksig.ko", Path(ATRIUM_KSIG_KO), False),
    ("klpctl", Path(KLPCTL), True),
    ("boot_keys_tunable.txt", WORK / "boot_keys_tunable.txt", False),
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

sz = STAGE_TAR.stat().st_size
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)


# ---------------------------------------------------------------------------
# 3. Boot disposable Vaahana amd64 VM & verify ring-0 KLD sig enforcement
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
        "--disk", str(RUN_RAW),
        "--disk", f"{STAGE_TAR},ro",
    ]

    with open(EVIDENCE_DIR / "vaahana-w4-amd64-boot1-serial.log", "wb") as logf1:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1)
        _, p = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 90, start_pos=p)

        prep_cmd = (
            "mkdir -p /var/tmp/w4kld /boot/kernel.klp && "
            "tar xf /dev/vtbd1 -C /var/tmp/w4kld && "
            "cp /var/tmp/w4kld/kernel /var/tmp/w4kld/atrium_ksig.ko /boot/kernel.klp/ && "
            "chmod 555 /boot/kernel.klp/kernel /boot/kernel.klp/atrium_ksig.ko && "
            "install -m 0755 /var/tmp/w4kld/klpctl /sbin/klpctl && "
            "KVAL=$(cat /var/tmp/w4kld/boot_keys_tunable.txt) && "
            "printf 'module_path=\"/boot/kernel.klp;/boot/kernel;/boot/modules\"\\natrium_ksig_load=\"YES\"\\nkern.klp.boot_keys=\"%s\"\\n' \"$KVAL\" > /boot/loader.conf && "
            "nextboot -k kernel.klp && echo STAGE_OK"
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 240)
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
        _, p2 = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 90, start_pos=p2)

        guest_script = r"""#!/bin/sh
set -u
D=/var/tmp/w4kld
RES=$D/guest_results.tsv
rm -f "$RES"
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$3"; }

# 1. Boot ATRIUM-NODEBUG amd64 + atrium_ksig.ko + boot_keys
UMACH=$(uname -m)
KIDENT=$(uname -i)
KFILE=$(sysctl -n kern.bootfile)
EN=$(sysctl -n kern.klp.enabled 2>/dev/null || echo ERR)
VR=$(sysctl -n kern.klp.verifier_registered 2>/dev/null || echo ERR)
KS=$(sysctl -n kern.atrium_ksig.registered 2>/dev/null || echo ERR)
KSD=$(sysctl -n kern.atrium_ksig.kld_registered 2>/dev/null || echo ERR)
KCNT=$(sysctl -n kern.atrium_ksig.key_count 2>/dev/null || echo ERR)
if [ "$UMACH" = "amd64" ] && [ "$KIDENT" = "ATRIUM-NODEBUG" ] && echo "$KFILE" | grep -q "kernel.klp" && \
   [ "$EN" = "1" ] && [ "$VR" = "1" ] && [ "$KS" = "1" ] && [ "$KSD" = "1" ] && [ "$KCNT" = "1" ]; then
    rec "boot_atrium_amd64_ksig" 0 "uname -m=$UMACH uname -i=$KIDENT bootfile=$KFILE ksig_kld=1 key_count=1"
else
    rec "boot_atrium_amd64_ksig" 1 "m=$UMACH i=$KIDENT bf=$KFILE en=$EN vr=$VR ks=$KS ksd=$KSD kcnt=$KCNT"
fi

# 2. Lock in kern.kld.require_sig=1 & kern.securelevel=1
sysctl kern.kld.require_sig=1 >/dev/null
sysctl kern.securelevel=1 >/dev/null
KLD_RS=$(sysctl -n kern.kld.require_sig)
SL=$(sysctl -n kern.securelevel)
LOWER_OUT=$(sysctl kern.kld.require_sig=0 2>&1)
LOWER_RC=$?
UNLOAD_KSIG_OUT=$(kldunload atrium_ksig 2>&1)
UNLOAD_KSIG_RC=$?
if [ "$KLD_RS" = "1" ] && [ "$SL" = "1" ] && [ $LOWER_RC -ne 0 ] && [ $UNLOAD_KSIG_RC -ne 0 ]; then
    rec "kld_require_sig_securelevel_lockin" 0 "require_sig=1 securelevel=1 locked in; lower_rc=$LOWER_RC ksig_unload_rc=$UNLOAD_KSIG_RC"
else
    rec "kld_require_sig_securelevel_lockin" 1 "rs=$KLD_RS sl=$SL lower_rc=$LOWER_RC unload_rc=$UNLOAD_KSIG_RC ($LOWER_OUT / $UNLOAD_KSIG_OUT)"
fi

kldstat -q -n fresco && kldunload fresco >/dev/null 2>&1 || true
kldstat -q -n rogue_unsigned && kldunload rogue_unsigned >/dev/null 2>&1 || true

# 3. Negative kldload checks at securelevel=1
OUT_UNS=$(kldload "$D/kmods/rogue/rogue_unsigned.ko" 2>&1)
RC_UNS=$?
if [ $RC_UNS -ne 0 ] && ! kldstat -q -n rogue_unsigned; then
    rec "kld_neg_unsigned_refused" 0 "refused unsigned kmod (rc=$RC_UNS): $OUT_UNS"
else
    rec "kld_neg_unsigned_refused" 1 "rc=$RC_UNS out=$OUT_UNS"
fi

OUT_TAMP=$(kldload "$D/kmods/tampered/fresco.ko" 2>&1)
RC_TAMP=$?
if [ $RC_TAMP -ne 0 ] && ! kldstat -q -n fresco; then
    rec "kld_neg_tampered_refused" 0 "refused 1-byte tampered kmod (rc=$RC_TAMP): $OUT_TAMP"
else
    rec "kld_neg_tampered_refused" 1 "rc=$RC_TAMP out=$OUT_TAMP"
fi

OUT_WK=$(kldload "$D/kmods/wrongkey/fresco.ko" 2>&1)
RC_WK=$?
if [ $RC_WK -ne 0 ] && ! kldstat -q -n fresco; then
    rec "kld_neg_wrongkey_refused" 0 "refused wrong-key signed kmod (rc=$RC_WK): $OUT_WK"
else
    rec "kld_neg_wrongkey_refused" 1 "rc=$RC_WK out=$OUT_WK"
fi

# 4. Positive kldload v1 & hot-swap v1 -> v2 at securelevel=1
OUT_V1=$(kldload "$D/kmods/v1/fresco.ko" 2>&1)
RC_V1=$?
FV1=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
OK_V1=$(sysctl -n kern.kld.verifies_ok 2>/dev/null || echo 0)
if [ $RC_V1 -eq 0 ] && kldstat -q -n fresco && [ "$FV1" = "1" ] && [ "$OK_V1" -ge 1 ]; then
    rec "kld_pos_signed_v1_load" 0 "signed fresco.ko v1 loaded at securelevel=1 (version=$FV1 verifies_ok=$OK_V1)"
else
    rec "kld_pos_signed_v1_load" 1 "rc=$RC_V1 fv1=$FV1 ok=$OK_V1 out=$OUT_V1"
fi

OUT_UNL=$(kldunload fresco 2>&1)
RC_UNL=$?
OUT_V2=$(kldload "$D/kmods/v2/fresco.ko" 2>&1)
RC_V2=$?
FV2=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
OK_V2=$(sysctl -n kern.kld.verifies_ok 2>/dev/null || echo 0)
FAIL_CNT=$(sysctl -n kern.kld.verifies_fail 2>/dev/null || echo 0)
if [ $RC_UNL -eq 0 ] && [ $RC_V2 -eq 0 ] && kldstat -q -n fresco && [ "$FV2" = "2" ] && [ "$OK_V2" -ge 2 ] && [ "$FAIL_CNT" -ge 3 ]; then
    rec "kld_pos_signed_v2_hotswap" 0 "unloaded v1 & loaded signed v2 at securelevel=1 (version=$FV2 verifies_ok=$OK_V2 verifies_fail=$FAIL_CNT)"
else
    rec "kld_pos_signed_v2_hotswap" 1 "unl_rc=$RC_UNL v2_rc=$RC_V2 fv2=$FV2 ok=$OK_V2 fail=$FAIL_CNT ($OUT_UNL / $OUT_V2)"
fi
kldstat -q -n fresco && kldunload fresco >/dev/null 2>&1 || true

# 5. Non-interference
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
        b64 = __import__("base64").b64encode(guest_script.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/w4kld/run_gate.sh && chmod 755 /var/tmp/w4kld/run_gate.sh", "WRSCR", 60)
        guest_out = send_cmd(proc, reader, "sh /var/tmp/w4kld/run_gate.sh; echo GUEST_DONE=$?", "GRUN", 240)
        (EVIDENCE_DIR / "guest-run.log").write_text(guest_out)

        dump_out = send_cmd(
            proc, reader,
            "echo '---RESULTS_BEGIN---'; cat /var/tmp/w4kld/guest_results.tsv; echo '---RESULTS_END---'; "
            "echo '---SYSCTLS---'; cat /var/tmp/w4kld/final_sysctls.txt",
            "GDUMP", 60,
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
add_row("acpi_poweroff", poweroff_rc, "ACPI S5 clean poweroff")
add_row("disposable_cleanup", cleanup_ok, f"disposable-vm-cleanup.py removed RUN_RAW; leftovers={leftover_raws}")

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
PY
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "bootless-w4-amd64-kld gate runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
