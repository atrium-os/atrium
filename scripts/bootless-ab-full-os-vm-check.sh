#!/bin/sh
# End-to-end lockstep A/B kernel + FreeBSD base userland (Tessera rootfs) VM gate
# on arm64 HVF.
#
# Verifies on a real 5-partition GPT Tessera disk (atrium-efi, atrium-boot UFS,
# atrium-root-a Tessera, atrium-root-b Tessera, atrium-data Tessera /var):
#   - Slot-canonical /boot/kernel.{A,B}/ manifest verification in P5B loader_lua.efi
#     setting `atrium.boot.manifest_verified=1` for BOTH Slot A and Slot B.
#   - `atrium-liveupd stage-ab --rootfs-image ... --slot-a-root ... --slot-b-root ...`:
#     signed `atrium-rootfs-manifest/1` validation, fail-closed tamper refusal,
#     streaming write + read-back SHA-256 verification + `tessera-fsck`, lockstep
#     `nextboot.conf`, and persistent `/var` untouched across OS swaps.
#   - Auto-fallback (`commit-ab --health-cmd /usr/bin/false` -> reboot restores BOTH
#     v1 kernel AND v1 FreeBSD userland), healthy `commit-ab` with `opifex refresh-base`,
#     reboot persistence, and explicit `rollback-ab` restoring BOTH kernel & userland.

set -u

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
ROOT="$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)"

. "$SCRIPT_DIR/lib/gate.sh"

SKIP_BUILD=0
KEEP_EVIDENCE=0
while [ $# -gt 0 ]; do
    case "$1" in
        --skip-build)
            SKIP_BUILD=1
            ;;
        --keep-evidence)
            KEEP_EVIDENCE=1
            ;;
        *)
            printf 'bootless-ab-full-os-vm-check: unknown argument: %s\n' "$1" >&2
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

V1_OBJ_ROOT="${V1_OBJ_ROOT:-$HOME/atrium-vm/klp-obj}"
V1_KOBJ="${V1_KOBJ:-$V1_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG}"
V2_OBJ_ROOT="${V2_OBJ_ROOT:-$HOME/atrium-vm/klp-obj-rebased}"
V2_KOBJ="${V2_KOBJ:-$V2_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG}"

USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot}"
LOADER_LUA_EFI="${LOADER_LUA_EFI:-/tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/stand/efi/loader_lua/loader_lua.efi}"
LIVEUPD_BIN="${LIVEUPD_BIN:-$ROOT/atrium-liveupd/target/$RUST_TARGET/release/atrium-liveupd}"
KLPCTL_BIN="${KLPCTL_BIN:-$ROOT/atrium-klp/target/$RUST_TARGET/release/klpctl}"
OPIFEX_BIN="${OPIFEX_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/opifex}"
OPIFEXD_BIN="${OPIFEXD_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/opifexd}"
MKFS_TESSERA="${MKFS_TESSERA:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera}"
TESSERA_FSCK="${TESSERA_FSCK:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck}"

CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLD="${LLD:-/opt/homebrew/opt/lld/bin/ld.lld}"
LLVM_NM="${LLVM_NM:-/opt/homebrew/opt/llvm/bin/llvm-nm}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/bootless-ab-full-os-gate/arm64}"

V1_KERNEL="$V1_KOBJ/kernel"
V1_KSIG_KO="${V1_KSIG_KO:-$V1_KOBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko}"
V1_TESSERA_KO="${V1_TESSERA_KO:-$V1_KOBJ/modules/Users/girivs/src/bsd/atrium-tessera/kmod/tessera_fs.ko}"

V2_KERNEL="$V2_KOBJ/kernel"
V2_KSIG_KO="${V2_KSIG_KO:-$V2_KOBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko}"
V2_TESSERA_KO="${V2_TESSERA_KO:-$V2_KOBJ/modules/Users/girivs/src/bsd/atrium-tessera/kmod/tessera_fs.ko}"

gate_begin bootless-ab-full-os-vm-check 15

[ "$(uname -s)" = "Darwin" ] && [ "$(uname -m)" = "arm64" ] \
    || gate_abort "requires Apple Silicon macOS arm64 HVF"
[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] || gate_abort "vaahana missing: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$V1_KERNEL" ] && [ -f "$V1_KSIG_KO" ] && [ -f "$V1_TESSERA_KO" ] || gate_abort "v1 kernel/kmods missing under $V1_KOBJ"
[ -f "$V2_KERNEL" ] && [ -f "$V2_KSIG_KO" ] && [ -f "$V2_TESSERA_KO" ] || gate_abort "v2 kernel/kmods missing under $V2_KOBJ"
[ -f "$LOADER_LUA_EFI" ] || gate_abort "loader_lua.efi missing: $LOADER_LUA_EFI"
file "$LOADER_LUA_EFI" | grep -q 'PE32+.*Aarch64' || gate_abort "loader_lua.efi is not PE32+ AArch64"
if [ -x "$LLVM_NM" ] && [ -f "${LOADER_LUA_EFI%.efi}.sym.full" ]; then
    "$LLVM_NM" "${LOADER_LUA_EFI%.efi}.sym.full" 2>/dev/null | grep -q 'tessera_fsops' \
        || gate_abort "loader_lua.efi missing tessera_fsops"
fi
[ -f "$USER_SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$USER_SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "USER_SYSROOT incomplete: $USER_SYSROOT"
[ -x "$MKFS_TESSERA" ] && [ -x "$TESSERA_FSCK" ] || gate_abort "mkfs-tessera/tessera-fsck missing"
[ -x "$CLANG" ] && [ -x "$LLD" ] && [ -x "$LLVM_STRIP" ] || gate_abort "llvm tools missing"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/atrium-liveupd" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-liveupd) \
        || gate_abort "cross-build atrium-liveupd failed"
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --target "$RUST_TARGET" --bin klpctl) \
        || gate_abort "cross-build klpctl failed"
    (cd "$ROOT/portcullis/opifex" && cargo build --offline --release --target "$RUST_TARGET" --bin opifex --bin opifexd) \
        || gate_abort "cross-build opifex/opifexd failed"
fi

[ -x "$LIVEUPD_BIN" ] && [ -x "$KLPCTL_BIN" ] && [ -x "$OPIFEX_BIN" ] && [ -x "$OPIFEXD_BIN" ] \
    || gate_abort "guest Rust binaries missing"
ok "prerequisites (arm64 HVF, v1/v2 kernels+kmods, P5B+Tessera loader_lua.efi, liveupd, opifex, tessera tools)"

WORK_DIR="$EVIDENCE_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$EVIDENCE_DIR" "$WORK_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"
VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"

export ROOT WORK_DIR EVIDENCE_DIR RESULTS_FILE VM_DIR BASE_RAW VAAHANA_BIN VAAHANA_UEFI VAAHANA_LOCK
export V1_KERNEL V1_KSIG_KO V1_TESSERA_KO V2_KERNEL V2_KSIG_KO V2_TESSERA_KO USER_SYSROOT
export LOADER_LUA_EFI LIVEUPD_BIN KLPCTL_BIN OPIFEX_BIN OPIFEXD_BIN MKFS_TESSERA TESSERA_FSCK
export CLANG LLD LLVM_STRIP

python3 - <<'PY'
import base64
import fcntl
import hashlib
import os
import re
import shutil
import subprocess
import tarfile
import threading
import time
from pathlib import Path

ROOT = Path(os.environ["ROOT"])
WORK = Path(os.environ["WORK_DIR"])
EVIDENCE_DIR = Path(os.environ["EVIDENCE_DIR"])
RESULTS_FILE = Path(os.environ["RESULTS_FILE"])
VM_DIR = Path(os.environ["VM_DIR"])
BASE_RAW = os.environ["BASE_RAW"]
VAAHANA = os.environ["VAAHANA_BIN"]
UEFI = os.environ["VAAHANA_UEFI"]
LOCK_PATH = os.environ["VAAHANA_LOCK"]

V1_KERNEL = Path(os.environ["V1_KERNEL"])
V1_KSIG_KO = Path(os.environ["V1_KSIG_KO"])
V1_TESSERA_KO = Path(os.environ["V1_TESSERA_KO"])
V2_KERNEL = Path(os.environ["V2_KERNEL"])
V2_KSIG_KO = Path(os.environ["V2_KSIG_KO"])
V2_TESSERA_KO = Path(os.environ["V2_TESSERA_KO"])

USER_SYSROOT = os.environ["USER_SYSROOT"]
LOADER_LUA_EFI = Path(os.environ["LOADER_LUA_EFI"])
LIVEUPD_BIN = Path(os.environ["LIVEUPD_BIN"])
KLPCTL_BIN = Path(os.environ["KLPCTL_BIN"])
OPIFEX_BIN = Path(os.environ["OPIFEX_BIN"])
OPIFEXD_BIN = Path(os.environ["OPIFEXD_BIN"])
MKFS_TESSERA = Path(os.environ["MKFS_TESSERA"])
TESSERA_FSCK = Path(os.environ["TESSERA_FSCK"])
CLANG = os.environ["CLANG"]
LLD = os.environ["LLD"]
LLVM_STRIP = os.environ["LLVM_STRIP"]

RUN_TAG = f"{os.getpid()}-{int(time.time())}"
PREP_RAW = VM_DIR / f"abos-prep-{RUN_TAG}.raw"
TARGET_RAW = VM_DIR / f"abos-target-{RUN_TAG}.raw"
STAGE_STORE_RAW = VM_DIR / f"abos-stage-store-{RUN_TAG}.raw"
STAGE_TAR = WORK / f"abos-stage-{RUN_TAG}.tar"
META_TAR = WORK / f"abos-meta-{RUN_TAG}.tar"

rows = []


def add_row(name: str, rc: int, summary: str):
    rows.append((name, rc, summary.replace("\t", " ").replace("\n", " | ")))


def run_host(cmd, check=True):
    res = subprocess.run(cmd, text=True, capture_output=True)
    if check and res.returncode != 0:
        raise RuntimeError(
            f"command failed ({res.returncode}): {' '.join(map(str, cmd))}\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    return res


def sign_boot_manifest(priv_pem: Path, key_id: str, release: str, file_entries, out_manifest: Path, out_sig: Path):
    lines = ["atrium-boot-manifest/1", f"release {release}"]
    for p, h in sorted(file_entries, key=lambda x: x[0]):
        lines.append(f"file {p} {h}")
    for tun in ("kern.kld.require_sig", "kern.klp.boot_keys", "kern.sched.name"):
        lines.append(f"allow-tunable {tun}")
    out_manifest.write_text("\n".join(lines) + "\n")
    der = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(priv_pem), str(out_manifest)])
    out_sig.write_text(f"{key_id} {base64.b64encode(der).decode('ascii')}\n")


def sha256_path(p: Path) -> str:
    return hashlib.sha256(p.read_bytes()).hexdigest()


def cross_compile_c(src_text: str, name: str) -> Path:
    c_path = WORK / f"{name}.c"
    out_bin = WORK / name
    c_path.write_text(src_text)
    run_host([
        CLANG, "-target", "aarch64-unknown-freebsd16.0",
        f"--sysroot={USER_SYSROOT}", f"-B{USER_SYSROOT}/usr/bin",
        f"-fuse-ld={LLD}", "-O2", "-Wall", "-Werror",
        str(c_path), "-o", str(out_bin),
    ])
    desc = run_host(["file", str(out_bin)]).stdout.strip()
    assert "ARM aarch64" in desc, f"{name} unexpected arch: {desc}"
    return out_bin


# 1. Host crypto keys, C userland version markers, UDP MSG_OOB probe, Slot A manifest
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

(WORK / "root.toml").write_text(
    'schema = "atrium-catalog-root/1"\n'
    'name = "Atrium"\n'
    'version = 1\n'
    'expires = 2000000000\n'
    'threshold = 1\n\n'
    f'[[key]]\npem = """\n{root_pub.read_text()}"""\nroles = ["root"]\n\n'
    f'[[key]]\npem = """\n{cat_pub.read_text()}"""\nroles = ["catalog"]\n\n'
    f'[[key]]\npem = """\n{boot_pub.read_text()}"""\nroles = ["boot"]\n'
)

udp_probe = cross_compile_c(r"""#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

int main(void) {
    int rx = socket(AF_INET, SOCK_DGRAM, 0);
    int tx = socket(AF_INET, SOCK_DGRAM, 0);
    if (rx < 0 || tx < 0) return 2;
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_len = sizeof(addr);
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    if (bind(rx, (struct sockaddr *)&addr, sizeof(addr)) != 0) return 2;
    socklen_t alen = sizeof(addr);
    if (getsockname(rx, (struct sockaddr *)&addr, &alen) != 0) return 2;
    errno = 0;
    ssize_t rc = sendto(tx, "x", 1, MSG_OOB, (struct sockaddr *)&addr, sizeof(addr));
    int saved = errno;
    printf("rc=%zd errno=%d (%s)\n", rc, saved, strerror(saved));
    close(rx);
    close(tx);
    return 0;
}
""", "udp_oob_probe")

world_v1 = cross_compile_c('#include <stdio.h>\nint main(void){puts("v1");return 0;}\n', "atrium-world-ver-v1")
world_v2 = cross_compile_c('#include <stdio.h>\nint main(void){puts("v2");return 0;}\n', "atrium-world-ver-v2")

v1_ksha = sha256_path(V1_KERNEL)
v2_ksha = sha256_path(V2_KERNEL)

boot_a_manifest = WORK / "boot-a.manifest"
boot_a_sig = WORK / "boot-a.manifest.sig"
sign_boot_manifest(
    boot_priv,
    boot_key_id,
    "16.0-atrium-v1",
    [
        ("/boot/kernel/atrium_ksig.ko", sha256_path(V1_KSIG_KO)),
        ("/boot/kernel/kernel", v1_ksha),
        ("/boot/kernel/tessera_fs.ko", sha256_path(V1_TESSERA_KO)),
    ],
    boot_a_manifest,
    boot_a_sig,
)
add_row("host_cross_probes", 0, "cross-compiled aarch64 udp_oob_probe, world v1/v2 markers, signed Slot A boot.manifest")

# Pack STAGE_TAR for Prep VM
tmp_stage = WORK / "tar_stage"
tmp_stage.mkdir(parents=True)
stage_items = [
    ("v1_kernel", V1_KERNEL, False),
    ("v1_atrium_ksig.ko", V1_KSIG_KO, False),
    ("v1_tessera_fs.ko", V1_TESSERA_KO, False),
    ("v2_kernel", V2_KERNEL, False),
    ("v2_atrium_ksig.ko", V2_KSIG_KO, False),
    ("v2_tessera_fs.ko", V2_TESSERA_KO, False),
    ("loader_lua.efi", LOADER_LUA_EFI, False),
    ("mkfs-tessera", MKFS_TESSERA, False),
    ("tessera-fsck", TESSERA_FSCK, False),
    ("atrium-liveupd", LIVEUPD_BIN, True),
    ("klpctl", KLPCTL_BIN, True),
    ("opifex", OPIFEX_BIN, True),
    ("opifexd", OPIFEXD_BIN, True),
    ("udp_oob_probe", udp_probe, False),
    ("atrium-world-ver-v1", world_v1, False),
    ("atrium-world-ver-v2", world_v2, False),
    ("root.toml", WORK / "root.toml", False),
    ("boot_pub.pem", boot_pub, False),
    ("boot_keys_tunable.txt", WORK / "boot_keys_tunable.txt", False),
    ("boot-a.manifest", boot_a_manifest, False),
    ("boot-a.manifest.sig", boot_a_sig, False),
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


def send_cmd(proc, reader, cmd, marker, timeout_s=300):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i + 16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")


def write_and_run_guest_script(proc, reader, path: str, body: str, marker: str, timeout_s=300) -> str:
    b64 = base64.b64encode(body.encode()).decode()
    send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > {path} && chmod 755 {path}", f"WR{marker}", 60)
    return send_cmd(proc, reader, f"sh {path}; echo {marker}_DONE=$?", marker, timeout_s)


lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
poweroff_rc = -1
try:
    subprocess.run(["cp", "-c", BASE_RAW, str(PREP_RAW)], check=True)
    subprocess.run(["truncate", "-s", "4G", str(TARGET_RAW)], check=True)
    subprocess.run(["truncate", "-s", "1600M", str(STAGE_STORE_RAW)], check=True)

    # -----------------------------------------------------------------------
    # Prep VM: boot base.raw -> v1 kernel (matching tessera_fs.ko ABI) ->
    # partition & populate 5-part GPT target.raw + build v2-rootfs.tessera
    # -----------------------------------------------------------------------
    vmm_prep = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
        "--disk", str(PREP_RAW), "--disk", str(TARGET_RAW),
        "--disk", str(STAGE_TAR), "--disk", str(STAGE_STORE_RAW),
    ]
    v2_rfs_sha = None
    v2_rfs_size = None
    with open(EVIDENCE_DIR / "prep-serial.log", "wb") as logp:
        proc = subprocess.Popen(vmm_prep, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logp)
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p0)

        stage_prep_k = r"""#!/bin/sh
set -eu
D=/var/tmp/abprep
mkdir -p "$D" /boot/kernel.atrium
tar xf /dev/vtbd2 -C "$D"
chmod 755 "$D/mkfs-tessera" "$D/tessera-fsck"
cp "$D/v1_kernel" /boot/kernel.atrium/kernel
cp "$D/v1_tessera_fs.ko" /boot/kernel.atrium/tessera_fs.ko
chmod 555 /boot/kernel.atrium/kernel /boot/kernel.atrium/tessera_fs.ko
nextboot -k kernel.atrium
"""
        write_and_run_guest_script(proc, reader, "/var/tmp/stagek.sh", stage_prep_k, "STGK", 180)
        p_reb = reader.pos()
        proc.stdin.write(b"reboot\r")
        proc.stdin.flush()
        _, p1 = reader.wait_for(rb"login:", 240, start_pos=p_reb)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p1)

        build_disk_sh = r"""#!/bin/sh
set -eu
D=/var/tmp/abprep
mkdir -p /mnt/esp /mnt/bootp /mnt/roota /mnt/rootb /mnt/dat /mnt/stage
kldstat -q -n tessera_fs || kldload "$D/v1_tessera_fs.ko"

gpart destroy -F vtbd1 >/dev/null 2>&1 || true
gpart create -s gpt vtbd1
gpart add -t efi -s 64M -a 1m vtbd1
gpart add -t freebsd-ufs -s 256M -l atrium-boot -a 1m vtbd1
gpart add -t freebsd-ufs -s 1024M -l atrium-root-a -a 1m vtbd1
gpart add -t freebsd-ufs -s 1024M -l atrium-root-b -a 1m vtbd1
gpart add -t freebsd-ufs -s 1536M -l atrium-data -a 1m vtbd1

# p1: ESP with P5B+Tessera loader_lua.efi only
newfs_msdos -F 32 -c 1 /dev/vtbd1p1 >/dev/null 2>&1
mount -t msdosfs /dev/vtbd1p1 /mnt/esp
mkdir -p /mnt/esp/EFI/BOOT /mnt/esp/efi/freebsd
cp "$D/loader_lua.efi" /mnt/esp/EFI/BOOT/BOOTAA64.EFI
printf 'currdev="disk0p2:"\n' > /mnt/esp/efi/freebsd/loader.env
umount /mnt/esp

# p2: /boot UFS partition (`boot -> .` symlink makes loader `currdev=disk0p2:/boot/...` and OS `/boot/...` identical)
newfs -U /dev/vtbd1p2 >/dev/null 2>&1
mount /dev/vtbd1p2 /mnt/bootp
ln -s . /mnt/bootp/boot
mkdir -p /mnt/bootp/kernel.A /mnt/bootp/loader.conf.d /mnt/bootp/modules
cp -a /boot/lua /mnt/bootp/lua
cp -a /boot/defaults /mnt/bootp/defaults
[ -f /boot/device.hints ] && cp -a /boot/device.hints /mnt/bootp/device.hints || true

cp "$D/v1_kernel" /mnt/bootp/kernel.A/kernel
cp "$D/v1_atrium_ksig.ko" /mnt/bootp/kernel.A/atrium_ksig.ko
cp "$D/v1_tessera_fs.ko" /mnt/bootp/kernel.A/tessera_fs.ko
chmod 555 /mnt/bootp/kernel.A/kernel /mnt/bootp/kernel.A/atrium_ksig.ko /mnt/bootp/kernel.A/tessera_fs.ko
install -m 0644 "$D/root.toml" /mnt/bootp/root.toml
install -m 0644 "$D/boot-a.manifest" /mnt/bootp/kernel.A/boot.manifest
install -m 0644 "$D/boot-a.manifest.sig" /mnt/bootp/kernel.A/boot.manifest.sig

printf 'kernel="kernel.A"\nvfs.root.mountfrom="tessera:/dev/gpt/atrium-root-a"\nvfs.root.mountfrom.options="rw"\n' > /mnt/bootp/loader.conf.d/atrium-ab.conf
KVAL=$(tr -d '\r\n' < "$D/boot_keys_tunable.txt")
cat > /mnt/bootp/loader.conf <<EOF
module_path="/boot/kernel;/boot/modules"
tessera_fs_load="YES"
atrium_ksig_load="YES"
kern.klp.boot_keys="${KVAL}"
kern.kld.require_sig="1"
kern.sched.name="Laminar"
autoboot_delay="1"
EOF
umount /mnt/bootp

# p5: /var Tessera persistent partition (shared across A & B)
"$D/mkfs-tessera" --create -s 1536 /dev/vtbd1p5 >/dev/null
mount -t tessera /dev/vtbd1p5 /mnt/dat
mtree -deU -f /etc/mtree/BSD.var.dist -p /mnt/dat >/dev/null 2>&1 || true
mkdir -p /mnt/dat/db/atrium/liveupd/private /mnt/dat/tmp/abos/slot_b_bundle/boot/kernel /mnt/dat/db/opifex /mnt/dat/run/atrium
chmod 1777 /mnt/dat/tmp
chmod 0700 /mnt/dat/db/atrium/liveupd/private
printf 'atrium-persist-ok\n' > /mnt/dat/db/persist-sentinel.txt

populate_rootfs() {
    MNT="$1"
    REL="$2"
    WBIN="$3"
    ROOT_DEV="$4"
    for dir in bin sbin lib libexec rescue etc; do
        tar -C / -cpf - "$dir" | tar -xpf - -C "$MNT"
    done
    mkdir -p "$MNT/root" "$MNT/usr" "$MNT/dev" "$MNT/proc" "$MNT/tmp" "$MNT/mnt" "$MNT/mnt/stage" "$MNT/var" "$MNT/boot" \
             "$MNT/atrium/sockets/opifex" "$MNT/atrium/opifex" "$MNT/atrium/apps" \
             "$MNT/etc/atrium/opifex" "$MNT/usr/local/bin"
    chmod 700 "$MNT/root"
    chmod 1777 "$MNT/tmp"
    tar -C /usr -cpf - --exclude 'obj' --exclude 'src' --exclude 'tests' --exclude 'lib/debug' --exclude 'local/lib/debug' \
        --exclude '*.a' bin sbin lib libexec libdata share/misc | tar -xpf - -C "$MNT/usr"
    install -m 0755 "$D/atrium-liveupd" "$MNT/usr/local/bin/atrium-liveupd"
    install -m 0755 "$D/klpctl" "$MNT/usr/local/bin/klpctl"
    install -m 0755 "$D/tessera-fsck" "$MNT/usr/local/bin/tessera-fsck"
    install -m 0755 "$D/opifex" "$MNT/usr/local/bin/opifex"
    install -m 0755 "$D/opifexd" "$MNT/usr/local/bin/opifexd"
    install -m 0755 "$D/udp_oob_probe" "$MNT/usr/local/bin/udp_oob_probe"
    install -m 0755 "$WBIN" "$MNT/usr/local/bin/atrium-world-ver"
    install -m 0644 "$D/boot_pub.pem" "$MNT/etc/atrium/boot-keys.pem"
    install -m 0644 "$D/root.toml" "$MNT/etc/atrium/opifex/root.toml"
    printf '%s\n' "$REL" > "$MNT/etc/atrium-release"
    cat > "$MNT/etc/fstab" <<EOF
${ROOT_DEV}	/	tessera	rw		0	0
/dev/gpt/atrium-boot	/boot	ufs	rw,noatime	0	2
/dev/gpt/atrium-data	/var	tessera	rw		0	0
EOF
    cat > "$MNT/etc/rc.conf" <<'EOF'
hostname="atrium-ab"
dumpdev="NO"
fsck_y_enable="NO"
background_fsck="NO"
growfs_enable="NO"
entropy_file="NO"
sendmail_enable="NONE"
sendmail_submit_enable="NO"
sendmail_outbound_enable="NO"
sendmail_msp_queue_enable="NO"
cron_enable="NO"
EOF
    sed -i.bak -e 's#^root:[^:]*:#root::#' "$MNT/etc/master.passwd" && rm -f "$MNT/etc/master.passwd.bak"
    pwd_mkdb -d "$MNT/etc" -p "$MNT/etc/master.passwd"
}

# p3: atrium-root-a (v1 userland)
"$D/mkfs-tessera" --create -s 1024 /dev/vtbd1p3 >/dev/null
mount -t tessera /dev/vtbd1p3 /mnt/roota
populate_rootfs /mnt/roota "16.0-atrium-v1" "$D/atrium-world-ver-v1" "/dev/gpt/atrium-root-a"
sync
umount /mnt/roota
"$D/tessera-fsck" /dev/vtbd1p3 >/dev/null 2>&1

# Build v2 Tessera rootfs image on UFS staging disk vtbd3 (avoids Tessera single-file extent cap)
newfs -U -L atrium-stage /dev/vtbd3 >/dev/null 2>&1
mount /dev/vtbd3 /mnt/stage
V2_IMG=/mnt/stage/v2-rootfs.tessera
truncate -s 640m "$V2_IMG"
MD=$(mdconfig -a -t vnode -f "$V2_IMG")
"$D/mkfs-tessera" --create -s 640 "/dev/$MD" >/dev/null
mount -t tessera "/dev/$MD" /mnt/rootb
populate_rootfs /mnt/rootb "16.0-atrium-v2" "$D/atrium-world-ver-v2" "/dev/gpt/atrium-root-b"
sync
umount /mnt/rootb
mdconfig -d -u "${MD#md}"
"$D/tessera-fsck" "$V2_IMG" >/dev/null 2>&1

cp "$D/v2_kernel" /mnt/dat/tmp/abos/slot_b_bundle/boot/kernel/kernel
cp "$D/v2_atrium_ksig.ko" /mnt/dat/tmp/abos/slot_b_bundle/boot/kernel/atrium_ksig.ko
cp "$D/v2_tessera_fs.ko" /mnt/dat/tmp/abos/slot_b_bundle/boot/kernel/tessera_fs.ko
chmod 555 /mnt/dat/tmp/abos/slot_b_bundle/boot/kernel/*

V2_SHA=$(sha256 -q "$V2_IMG")
V2_SZ=$(stat -f %z "$V2_IMG")
sync
umount /mnt/stage
umount /mnt/dat
"$D/tessera-fsck" /dev/vtbd1p5 >/dev/null 2>&1
printf 'V2_ROOTFS_INFO sha256=%s size=%s\n' "$V2_SHA" "$V2_SZ"
"""
        prep_out = write_and_run_guest_script(proc, reader, "/var/tmp/mkdisk.sh", build_disk_sh, "MKDK", 420)
        (EVIDENCE_DIR / "prep-mkdisk.log").write_text(prep_out)
        m_info = re.search(r"V2_ROOTFS_INFO sha256=([0-9a-f]{64}) size=(\d+)", prep_out)
        if not m_info:
            raise RuntimeError(f"failed to obtain V2_ROOTFS_INFO:\n{prep_out}")
        v2_rfs_sha = m_info.group(1)
        v2_rfs_size = int(m_info.group(2))

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        prep_rc = proc.wait(timeout=180)
        if prep_rc != 0:
            raise RuntimeError(f"prep VM poweroff exited with {prep_rc}")
        proc = None

    add_row(
        "prep_tessera_ab_disk",
        0,
        f"built 5-partition GPT target.raw + v2-rootfs.tessera ({v2_rfs_size} bytes sha256={v2_rfs_sha[:12]})",
    )

    # Remove PREP_RAW early; host now signs Slot B rootfs.manifest + boot-b.manifest
    subprocess.run(
        ["python3", str(ROOT / "scripts/disposable-vm-cleanup.py"), str(VM_DIR), PREP_RAW.name],
        check=False,
    )
    if STAGE_TAR.exists():
        STAGE_TAR.unlink()

    rootfs_manifest = WORK / "rootfs.manifest"
    rootfs_manifest.write_text(
        f"atrium-rootfs-manifest/1\nrelease 16.0-atrium-v2\nfstype tessera\nsha256 {v2_rfs_sha}\nsize {v2_rfs_size}\nmount_options rw\n"
    )
    boot_b_manifest = WORK / "boot-b.manifest"
    boot_b_sig = WORK / "boot-b.manifest.sig"
    sign_boot_manifest(
        boot_priv,
        boot_key_id,
        "16.0-atrium-v2",
        [
            ("/boot/kernel/atrium_ksig.ko", sha256_path(V2_KSIG_KO)),
            ("/boot/kernel/kernel", v2_ksha),
            ("/boot/kernel/rootfs.manifest", sha256_path(rootfs_manifest)),
            ("/boot/kernel/tessera_fs.ko", sha256_path(V2_TESSERA_KO)),
        ],
        boot_b_manifest,
        boot_b_sig,
    )
    with tarfile.open(META_TAR, "w") as tf:
        tf.add(rootfs_manifest, arcname="rootfs.manifest")
        tf.add(boot_b_manifest, arcname="boot-b.manifest")
        tf.add(boot_b_sig, arcname="boot-b.manifest.sig")
    msz = META_TAR.stat().st_size
    mpad = (4096 - (msz % 4096)) % 4096
    if mpad:
        with open(META_TAR, "ab") as f:
            f.write(b"\0" * mpad)

    # -----------------------------------------------------------------------
    # Boot TARGET_RAW directly across 5 real boots
    # -----------------------------------------------------------------------
    vmm_target = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
        "--disk", str(TARGET_RAW), "--disk", str(META_TAR), "--disk", str(STAGE_STORE_RAW),
    ]
    with open(EVIDENCE_DIR / "target-serial.log", "wb") as logt:
        proc = subprocess.Popen(vmm_target, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logt)

        def login_after_boot(start_pos=0):
            _, pl = reader.wait_for(rb"login:", 240, start_pos=start_pos)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(rb"(?:root@.*#|\n# )", 60, start_pos=pl)

        # Boot 1: Slot A (v1 kernel + v1 Tessera userland)
        login_after_boot(0)
        b1_sh = """#!/bin/sh
set -u
D=/var/tmp/abos
RES=/var/tmp/abos_results.tsv
rm -f "$RES"
rec() { printf '%s|%s|%s\\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\\n' "$1" "$2" "$3"; }

mkdir -p /var/tmp/abmeta /mnt/stage
tar xf /dev/vtbd1 -C /var/tmp/abmeta
mount /dev/vtbd2 /mnt/stage
install -m 0644 /var/tmp/abmeta/rootfs.manifest "$D/slot_b_bundle/boot/kernel/rootfs.manifest"
install -m 0644 /var/tmp/abmeta/boot-b.manifest "$D/boot-b.manifest"
install -m 0644 /var/tmp/abmeta/boot-b.manifest.sig "$D/boot-b.manifest.sig"

KFILE=$(sysctl -n kern.bootfile)
MF=$(kenv -q vfs.root.mountfrom 2>/dev/null || echo ERR)
DF_FS=$(df -T / | awk 'NR==2{print $2}')
MVER=$(kenv atrium.boot.manifest_verified 2>/dev/null || echo ERR)
RS=$(sysctl -n kern.kld.require_sig 2>/dev/null || echo ERR)
SCHED=$(sysctl -n kern.sched.name 2>/dev/null || echo ERR)
REL=$(cat /etc/atrium-release 2>/dev/null || echo ERR)
WVER=$(/usr/local/bin/atrium-world-ver 2>/dev/null || echo ERR)
PSENT=$(cat /var/db/persist-sentinel.txt 2>/dev/null || echo ERR)
ifconfig lo0 127.0.0.1 up >/dev/null 2>&1 || true
OOB=$(/usr/local/bin/udp_oob_probe 2>&1)

if [ "$KFILE" = "/boot/kernel.A/kernel" ] && [ "$MF" = "tessera:/dev/gpt/atrium-root-a" ] && \
   [ "$DF_FS" = "tessera" ] && [ "$MVER" = "1" ] && [ "$RS" = "1" ] && [ "$SCHED" = "Laminar" ] && \
   [ "$REL" = "16.0-atrium-v1" ] && [ "$WVER" = "v1" ] && [ "$PSENT" = "atrium-persist-ok" ] && \
   echo "$OOB" | grep -q 'rc=1 '; then
    rec "boot1_slot_a_v1_verified" 0 "bf=$KFILE mf=$MF mver=$MVER sched=$SCHED rel=$REL wver=$WVER oob='$OOB' var_sentinel=$PSENT"
else
    rec "boot1_slot_a_v1_verified" 1 "bf=$KFILE mf=$MF df=$DF_FS mver=$MVER rs=$RS sched=$SCHED rel=$REL wver=$WVER ps=$PSENT oob='$OOB'"
fi

# Negative control: tampered v2 rootfs image refused before touching kernel.B/nextboot.conf
STG=/mnt/stage
cp "$STG/v2-rootfs.tessera" "$STG/v2-tamper.tessera"
printf 'Z' | dd of="$STG/v2-tamper.tessera" bs=1 count=1 seek=4096 conv=notrunc >/dev/null 2>&1
TAMP_RC=0
TAMP_OUT=$(/usr/local/bin/atrium-liveupd stage-ab \
    --bundle-dir "$D/slot_b_bundle" \
    --manifest "$D/boot-b.manifest" \
    --sig "$D/boot-b.manifest.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --rootfs-image "$STG/v2-tamper.tessera" \
    --slot-a-root /dev/gpt/atrium-root-a \
    --slot-b-root /dev/gpt/atrium-root-b \
    --fsck-bin /usr/local/bin/tessera-fsck \
    --tpm-tier N 2>&1) || TAMP_RC=$?
rm -f "$STG/v2-tamper.tessera"
if [ $TAMP_RC -ne 0 ] && [ ! -e /boot/kernel.B ] && [ ! -e /boot/nextboot.conf ]; then
    rec "boot1_tampered_rootfs_refused" 0 "tampered rootfs refused (rc=$TAMP_RC); kernel.B and nextboot untouched"
else
    rec "boot1_tampered_rootfs_refused" 1 "rc=$TAMP_RC out='$TAMP_OUT'"
fi

# Positive lockstep stage-ab -> Slot B
STG_OUT=$(/usr/local/bin/atrium-liveupd stage-ab \
    --bundle-dir "$D/slot_b_bundle" \
    --manifest "$D/boot-b.manifest" \
    --sig "$D/boot-b.manifest.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --rootfs-image "$STG/v2-rootfs.tessera" \
    --slot-a-root /dev/gpt/atrium-root-a \
    --slot-b-root /dev/gpt/atrium-root-b \
    --fsck-bin /usr/local/bin/tessera-fsck \
    --tpm-tier N \
    --reason "lockstep v2 kernel + world" 2>&1)
STG_RC=$?
umount "$STG" || true
NB_TXT=$(cat /boot/nextboot.conf 2>/dev/null | tr '\n' ' ')
if [ $STG_RC -eq 0 ] && [ -f /boot/kernel.B/boot.manifest ] && [ -f /boot/kernel.B/boot.manifest.sig ] && \
   echo "$NB_TXT" | grep -q 'kernel="kernel.B"' && echo "$NB_TXT" | grep -q 'vfs.root.mountfrom="tessera:/dev/gpt/atrium-root-b"'; then
    rec "boot1_stage_ab_lockstep_v2" 0 "staged lockstep v2 kernel+rootfs; nextboot='$NB_TXT'"
else
    rec "boot1_stage_ab_lockstep_v2" 1 "rc=$STG_RC nb='$NB_TXT' out='$STG_OUT'"
fi
"""
        b1_out = write_and_run_guest_script(proc, reader, "/var/tmp/b1.sh", b1_sh, "BOOT1", 360)
        (EVIDENCE_DIR / "boot1.log").write_text(b1_out)

        p_r1 = reader.pos()
        proc.stdin.write(b"/usr/local/bin/atrium-liveupd reboot-ab --tier-aware\r")
        proc.stdin.flush()
        login_after_boot(p_r1)

        # Boot 2: Slot B Trial (v2 kernel + v2 userland) + unhealthy commit -> keep Slot A default
        b2_sh = """#!/bin/sh
set -u
RES=/var/tmp/abos_results.tsv
rec() { printf '%s|%s|%s\\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\\n' "$1" "$2" "$3"; }

KFILE=$(sysctl -n kern.bootfile)
MF=$(kenv -q vfs.root.mountfrom 2>/dev/null || echo ERR)
DF_FS=$(df -T / | awk 'NR==2{print $2}')
MVER=$(kenv atrium.boot.manifest_verified 2>/dev/null || echo ERR)
RS=$(sysctl -n kern.kld.require_sig 2>/dev/null || echo ERR)
SCHED=$(sysctl -n kern.sched.name 2>/dev/null || echo ERR)
REL=$(cat /etc/atrium-release 2>/dev/null || echo ERR)
WVER=$(/usr/local/bin/atrium-world-ver 2>/dev/null || echo ERR)
PSENT=$(cat /var/db/persist-sentinel.txt 2>/dev/null || echo ERR)
ifconfig lo0 127.0.0.1 up >/dev/null 2>&1 || true
OOB=$(/usr/local/bin/udp_oob_probe 2>&1)

if [ "$KFILE" = "/boot/kernel.B/kernel" ] && [ "$MF" = "tessera:/dev/gpt/atrium-root-b" ] && \
   [ "$DF_FS" = "tessera" ] && [ "$MVER" = "1" ] && [ "$RS" = "1" ] && [ "$SCHED" = "Laminar" ] && \
   [ "$REL" = "16.0-atrium-v2" ] && [ "$WVER" = "v2" ] && [ "$PSENT" = "atrium-persist-ok" ] && \
   echo "$OOB" | grep -q 'rc=-1 errno=45'; then
    rec "boot2_slot_b_v2_trial_verified" 0 "bf=$KFILE mf=$MF mver=$MVER sched=$SCHED rel=$REL wver=$WVER oob='$OOB'"
else
    rec "boot2_slot_b_v2_trial_verified" 1 "bf=$KFILE mf=$MF df=$DF_FS mver=$MVER rs=$RS sched=$SCHED rel=$REL wver=$WVER ps=$PSENT oob='$OOB'"
fi

FAIL_RC=0
FAIL_OUT=$(/usr/local/bin/atrium-liveupd commit-ab --health-cmd /usr/bin/false 2>&1) || FAIL_RC=$?
ABCONF=$(cat /boot/loader.conf.d/atrium-ab.conf 2>/dev/null | tr '\n' ' ')
if [ $FAIL_RC -ne 0 ] && [ ! -e /boot/nextboot.conf ] && \
   echo "$ABCONF" | grep -q 'kernel="kernel.A"' && echo "$ABCONF" | grep -q 'atrium-root-a'; then
    rec "boot2_unhealthy_commit_keeps_slot_a" 0 "unhealthy commit refused (rc=$FAIL_RC); atrium-ab.conf kept '$ABCONF'"
else
    rec "boot2_unhealthy_commit_keeps_slot_a" 1 "rc=$FAIL_RC abconf='$ABCONF' out='$FAIL_OUT'"
fi
"""
        b2_out = write_and_run_guest_script(proc, reader, "/var/tmp/b2.sh", b2_sh, "BOOT2", 180)
        (EVIDENCE_DIR / "boot2.log").write_text(b2_out)

        p_r2 = reader.pos()
        proc.stdin.write(b"shutdown -r now\r")
        proc.stdin.flush()
        login_after_boot(p_r2)

        # Boot 3: Auto-Fallback restored BOTH v1 kernel AND v1 userland -> re-stage Slot B
        b3_sh = """#!/bin/sh
set -u
D=/var/tmp/abos
RES=/var/tmp/abos_results.tsv
rec() { printf '%s|%s|%s\\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\\n' "$1" "$2" "$3"; }

KFILE=$(sysctl -n kern.bootfile)
MF=$(kenv -q vfs.root.mountfrom 2>/dev/null || echo ERR)
MVER=$(kenv atrium.boot.manifest_verified 2>/dev/null || echo ERR)
REL=$(cat /etc/atrium-release 2>/dev/null || echo ERR)
WVER=$(/usr/local/bin/atrium-world-ver 2>/dev/null || echo ERR)
if [ "$KFILE" = "/boot/kernel.A/kernel" ] && [ "$MF" = "tessera:/dev/gpt/atrium-root-a" ] && \
   [ "$MVER" = "1" ] && [ "$REL" = "16.0-atrium-v1" ] && [ "$WVER" = "v1" ]; then
    rec "boot3_auto_fallback_slot_a_lockstep" 0 "auto-fallback restored Slot A lockstep (bf=$KFILE mf=$MF rel=$REL wver=$WVER mver=$MVER)"
else
    rec "boot3_auto_fallback_slot_a_lockstep" 1 "bf=$KFILE mf=$MF mver=$MVER rel=$REL wver=$WVER"
fi

mkdir -p /mnt/stage
mount -o ro /dev/vtbd2 /mnt/stage
/usr/local/bin/atrium-liveupd stage-ab \
    --bundle-dir "$D/slot_b_bundle" \
    --manifest "$D/boot-b.manifest" \
    --sig "$D/boot-b.manifest.sig" \
    --boot-key /etc/atrium/boot-keys.pem \
    --rootfs-image /mnt/stage/v2-rootfs.tessera \
    --slot-a-root /dev/gpt/atrium-root-a \
    --slot-b-root /dev/gpt/atrium-root-b \
    --fsck-bin /usr/local/bin/tessera-fsck \
    --tpm-tier N \
    --reason "lockstep v2 healthy trial" >/tmp/b3_stage.log 2>&1 || { umount /mnt/stage || true; cat /tmp/b3_stage.log; exit 1; }
umount /mnt/stage || true
"""
        b3_out = write_and_run_guest_script(proc, reader, "/var/tmp/b3.sh", b3_sh, "BOOT3", 300)
        (EVIDENCE_DIR / "boot3.log").write_text(b3_out)

        p_r3 = reader.pos()
        proc.stdin.write(b"/usr/local/bin/atrium-liveupd reboot-ab --tier-aware\r")
        proc.stdin.flush()
        login_after_boot(p_r3)

        # Boot 4a: Healthy commit-ab + live opifexd `opifex refresh-base`
        b4a_sh = """#!/bin/sh
set -u
RES=/var/tmp/abos_results.tsv
rec() { printf '%s|%s|%s\\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\\n' "$1" "$2" "$3"; }

mkdir -p /atrium/sockets/opifex /atrium/opifex /atrium/apps
OPIFEX_DAILY=0 PRAECO_SOCKET=none OPIFEX_SHEET_UID=none \
    daemon -f -P /var/run/opifexd.pid -o /var/tmp/opifexd.log /usr/local/bin/opifexd
i=0; while [ $i -lt 50 ] && [ ! -S /atrium/sockets/opifex/opifex.sock ]; do sleep 0.1; i=$((i + 1)); done

COMM_OUT=$(/usr/local/bin/atrium-liveupd commit-ab --opifex-bin /usr/local/bin/opifex 2>&1)
COMM_RC=$?
ABCONF=$(cat /boot/loader.conf.d/atrium-ab.conf 2>/dev/null | tr '\n' ' ')
ABSTAT=$(/usr/local/bin/atrium-liveupd ab-status --json 2>&1)
OLOG=$(cat /var/tmp/opifexd.log 2>/dev/null | tr '\n' ' ')
if [ $COMM_RC -eq 0 ] && echo "$COMM_OUT" | grep -q 'base_refreshed=true' && \
   echo "$ABCONF" | grep -q 'kernel="kernel.B"' && echo "$ABCONF" | grep -q 'vfs.root.mountfrom="tessera:/dev/gpt/atrium-root-b"' && \
   echo "$ABSTAT" | grep -q '"active_slot":"B"'; then
    rec "boot4_slot_b_healthy_commit_and_refresh_base" 0 "$COMM_OUT | abconf='$ABCONF'"
else
    rec "boot4_slot_b_healthy_commit_and_refresh_base" 1 "rc=$COMM_RC out='$COMM_OUT' abconf='$ABCONF' stat='$ABSTAT' log='$OLOG'"
fi
OPPID=$(cat /var/run/opifexd.pid 2>/dev/null || true)
[ -n "$OPPID" ] && kill "$OPPID" 2>/dev/null || true
"""
        b4a_out = write_and_run_guest_script(proc, reader, "/var/tmp/b4a.sh", b4a_sh, "BOOT4A", 180)
        (EVIDENCE_DIR / "boot4a.log").write_text(b4a_out)

        p_r4 = reader.pos()
        proc.stdin.write(b"shutdown -r now\r")
        proc.stdin.flush()
        login_after_boot(p_r4)

        # Boot 4b: Verify Slot B (v2 kernel + v2 userland) persists without nextboot.conf, then rollback-ab
        b4b_sh = """#!/bin/sh
set -u
RES=/var/tmp/abos_results.tsv
rec() { printf '%s|%s|%s\\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\\n' "$1" "$2" "$3"; }

KFILE=$(sysctl -n kern.bootfile)
MF=$(kenv -q vfs.root.mountfrom 2>/dev/null || echo ERR)
MVER=$(kenv atrium.boot.manifest_verified 2>/dev/null || echo ERR)
REL=$(cat /etc/atrium-release 2>/dev/null || echo ERR)
WVER=$(/usr/local/bin/atrium-world-ver 2>/dev/null || echo ERR)
if [ "$KFILE" = "/boot/kernel.B/kernel" ] && [ "$MF" = "tessera:/dev/gpt/atrium-root-b" ] && \
   [ "$MVER" = "1" ] && [ "$REL" = "16.0-atrium-v2" ] && [ "$WVER" = "v2" ] && [ ! -e /boot/nextboot.conf ]; then
    rec "boot4_slot_b_persists_after_reboot" 0 "persisted Slot B lockstep (bf=$KFILE mf=$MF rel=$REL wver=$WVER mver=$MVER)"
else
    rec "boot4_slot_b_persists_after_reboot" 1 "bf=$KFILE mf=$MF mver=$MVER rel=$REL wver=$WVER nb=$(ls -l /boot/nextboot.conf 2>&1)"
fi

RB_OUT=$(/usr/local/bin/atrium-liveupd rollback-ab 2>&1)
RB_RC=$?
[ $RB_RC -eq 0 ] || echo "RB_FAIL=$RB_OUT"
"""
        b4b_out = write_and_run_guest_script(proc, reader, "/var/tmp/b4b.sh", b4b_sh, "BOOT4B", 180)
        (EVIDENCE_DIR / "boot4b.log").write_text(b4b_out)

        p_r5 = reader.pos()
        proc.stdin.write(b"shutdown -r now\r")
        proc.stdin.flush()
        login_after_boot(p_r5)

        # Boot 5: Verify rollback restored BOTH v1 kernel AND v1 userland
        b5_sh = """#!/bin/sh
set -u
RES=/var/tmp/abos_results.tsv
rec() { printf '%s|%s|%s\\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\\n' "$1" "$2" "$3"; }

KFILE=$(sysctl -n kern.bootfile)
MF=$(kenv -q vfs.root.mountfrom 2>/dev/null || echo ERR)
MVER=$(kenv atrium.boot.manifest_verified 2>/dev/null || echo ERR)
REL=$(cat /etc/atrium-release 2>/dev/null || echo ERR)
WVER=$(/usr/local/bin/atrium-world-ver 2>/dev/null || echo ERR)
PSENT=$(cat /var/db/persist-sentinel.txt 2>/dev/null || echo ERR)
ifconfig lo0 127.0.0.1 up >/dev/null 2>&1 || true
OOB=$(/usr/local/bin/udp_oob_probe 2>&1)
if [ "$KFILE" = "/boot/kernel.A/kernel" ] && [ "$MF" = "tessera:/dev/gpt/atrium-root-a" ] && \
   [ "$MVER" = "1" ] && [ "$REL" = "16.0-atrium-v1" ] && [ "$WVER" = "v1" ] && \
   [ "$PSENT" = "atrium-persist-ok" ] && echo "$OOB" | grep -q 'rc=1 '; then
    rec "boot5_explicit_rollback_ab_lockstep" 0 "rollback restored BOTH v1 kernel & v1 userland (bf=$KFILE mf=$MF rel=$REL wver=$WVER mver=$MVER var=$PSENT)"
else
    rec "boot5_explicit_rollback_ab_lockstep" 1 "bf=$KFILE mf=$MF mver=$MVER rel=$REL wver=$WVER ps=$PSENT oob='$OOB'"
fi

PANICS=$(dmesg | grep -ciE 'panic:|fatal trap|KDB: enter' || true)
if [ "$PANICS" = "0" ]; then
    rec "guest_dmesg_no_panic" 0 "dmesg panics/traps=0 across all 5 Tessera A/B boots"
else
    rec "guest_dmesg_no_panic" 1 "panic_hits=$PANICS"
fi
"""
        b5_out = write_and_run_guest_script(proc, reader, "/var/tmp/b5.sh", b5_sh, "BOOT5", 180)
        (EVIDENCE_DIR / "boot5.log").write_text(b5_out)

        dump_out = send_cmd(
            proc, reader,
            "echo '---RESULTS_BEGIN---'; cat /var/tmp/abos_results.tsv 2>/dev/null || true; echo '---RESULTS_END---'; "
            "echo '---AB_STATUS---'; /usr/local/bin/atrium-liveupd ab-status --json 2>/dev/null || true",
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
        ["python3", str(ROOT / "scripts/disposable-vm-cleanup.py"), str(VM_DIR), PREP_RAW.name, TARGET_RAW.name, STAGE_STORE_RAW.name],
        check=False,
    )
    for f in (STAGE_TAR, META_TAR):
        if f.exists():
            f.unlink()
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

leftover_raws = [p.name for p in VM_DIR.glob("*.raw") if p.name != Path(BASE_RAW).name]
cleanup_ok = 0 if (not PREP_RAW.exists() and not TARGET_RAW.exists() and not STAGE_STORE_RAW.exists() and not STAGE_TAR.exists() and not META_TAR.exists() and not leftover_raws) else 1
add_row("psci_poweroff", poweroff_rc, "PSCI SYSTEM_OFF clean poweroff")
add_row("disposable_cleanup", cleanup_ok, f"disposable-vm-cleanup.py removed prep+target disks; leftovers={leftover_raws}")

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
PY
py_rc=$?
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "bootless-ab-full-os gate runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

if [ "$KEEP_EVIDENCE" -eq 0 ]; then
    rm -rf "$WORK_DIR"
fi

gate_end
