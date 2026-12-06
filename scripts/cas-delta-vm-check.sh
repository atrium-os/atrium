#!/bin/sh
# End-to-end Content-Addressed Storage (CAS) delta update VM gate on arm64 HVF.
#
# Verifies on a real 5-partition GPT Tessera disk (atrium-efi, atrium-boot UFS,
# atrium-root-a Tessera v1, atrium-root-b Tessera v2 target, atrium-data Tessera /var):
#   1. Opifex application CAS delta (`org.atrium.deltaprobe` 1.0.0 -> 2.0.0):
#      - Sharing a 2 MiB unchanging payload asset between 1.0.0 and 2.0.0
#      - Negative control: tampered unique CAS chunk fails closed when full URL
#        is absent, leaving 1.0.0 intact
#      - Positive upgrade via live `opifexd` + logged `opifex-fetch --dir`:
#        2.0.0.insula absent from mirror (CAS-only), installed app executes
#        cleanly, and fetched wire bytes < 25% of full 2.0.0.insula size.
#   2. Lockstep OS A/B rootfs CAS delta (`v1` -> `v2` Tessera rootfs):
#      - Negative control: tampered non-seed CAS chunk on mirror is rejected
#        by `opifex stage-os` preflight before `/boot/kernel.B` or `nextboot.conf`
#        is created
#      - Positive `opifex stage-os --rootfs-cas-url https://updates.atrium.test/os`
#        seeding live from active raw GEOM `/dev/gpt/atrium-root-a`: fetches
#        < 50% wire bytes of full 640 MiB rootfs, verifies full readback SHA-256
#        + `tessera-fsck /dev/gpt/atrium-root-b`
#      - Reboots into verified Slot B (`v2` kernel + `v2` FreeBSD userland),
#        commits Slot B via `atrium-ab-commit`, refreshes base libraries on
#        `org.atrium.deltaprobe` 2.0.0 via `opifex refresh-base`, executes app.
#   3. Clean `dmesg` (0 panics/traps), PSCI poweroff, and disposable disk cleanup.
#
# Usage:
#   sh scripts/cas-delta-vm-check.sh [--skip-build]

set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,28p' "$0"
            exit 0
            ;;
        *) gate_abort "unknown argument: $1" ;;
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
V2_WORLD_DIR="${V2_WORLD_DIR:-$HOME/atrium-vm/v2-world-arm64}"
RC_ROOT_RW="${RC_ROOT_RW:-$ROOT/etc/rc.d/atrium-root-rw}"
RC_AB_COMMIT="${RC_AB_COMMIT:-$ROOT/etc/rc.d/atrium-ab-commit}"
LOADER_LUA_EFI="${LOADER_LUA_EFI:-/tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/stand/efi/loader_lua/loader_lua.efi}"
LIVEUPD_BIN="${LIVEUPD_BIN:-$ROOT/atrium-liveupd/target/$RUST_TARGET/release/atrium-liveupd}"
OPIFEX_BIN="${OPIFEX_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/opifex}"
OPIFEXD_BIN="${OPIFEXD_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/opifexd}"
OPIFEX_FETCH_BIN="${OPIFEX_FETCH_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/opifex-fetch}"
OPIFEX_CHECK_BIN="${OPIFEX_CHECK_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/opifex-check}"
MKFS_TESSERA="${MKFS_TESSERA:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera}"
TESSERA_FSCK="${TESSERA_FSCK:-$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck}"

CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLD="${LLD:-/opt/homebrew/opt/lld/bin/ld.lld}"
LLVM_NM="${LLVM_NM:-/opt/homebrew/opt/llvm/bin/llvm-nm}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/cas-delta-gate/arm64}"

V1_KERNEL="$V1_KOBJ/kernel"
V1_KSIG_KO="${V1_KSIG_KO:-$V1_KOBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko}"
V1_TESSERA_KO="${V1_TESSERA_KO:-$V1_KOBJ/modules/Users/girivs/src/bsd/atrium-tessera/kmod/tessera_fs.ko}"

V2_KERNEL="$V2_KOBJ/kernel"
V2_KSIG_KO="${V2_KSIG_KO:-$V2_KOBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko}"
V2_TESSERA_KO="${V2_TESSERA_KO:-$V2_KOBJ/modules/Users/girivs/src/bsd/atrium-tessera/kmod/tessera_fs.ko}"

gate_begin cas-delta-vm-check 13

[ "$(uname -s)" = "Darwin" ] && [ "$(uname -m)" = "arm64" ] \
    || gate_abort "requires Apple Silicon macOS arm64 HVF"
[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] || gate_abort "vaahana missing: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$V1_KERNEL" ] && [ -f "$V1_KSIG_KO" ] && [ -f "$V1_TESSERA_KO" ] || gate_abort "v1 kernel/kmods missing under $V1_KOBJ"
[ -f "$V2_KERNEL" ] && [ -f "$V2_KSIG_KO" ] && [ -f "$V2_TESSERA_KO" ] || gate_abort "v2 kernel/kmods missing under $V2_KOBJ"
[ -f "$LOADER_LUA_EFI" ] || gate_abort "loader_lua.efi missing: $LOADER_LUA_EFI"
file "$LOADER_LUA_EFI" | grep -q 'PE32+.*Aarch64' || gate_abort "loader_lua.efi is not PE32+ AArch64"
[ -f "$USER_SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$USER_SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "USER_SYSROOT incomplete: $USER_SYSROOT"
[ -f "$V2_WORLD_DIR/libc.so.7" ] && [ -f "$V2_WORLD_DIR/libsys.so.7" ] && \
[ -f "$V2_WORLD_DIR/ld-elf.so.1" ] && [ -f "$V2_WORLD_DIR/freebsd-version" ] \
    || gate_abort "V2_WORLD_DIR incomplete: $V2_WORLD_DIR"
[ -x "$RC_ROOT_RW" ] && [ -x "$RC_AB_COMMIT" ] || gate_abort "missing etc/rc.d/{atrium-root-rw,atrium-ab-commit}"
[ -x "$MKFS_TESSERA" ] && [ -x "$TESSERA_FSCK" ] || gate_abort "mkfs-tessera/tessera-fsck missing"
[ -x "$CLANG" ] && [ -x "$LLD" ] && [ -x "$LLVM_STRIP" ] || gate_abort "llvm tools missing"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/atrium-liveupd" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-liveupd) \
        || gate_abort "cross-build atrium-liveupd failed"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$RUST_TARGET" -p opifex --bins) \
        || gate_abort "cross-build opifex bins failed"
fi

[ -x "$LIVEUPD_BIN" ] && [ -x "$OPIFEX_BIN" ] && [ -x "$OPIFEXD_BIN" ] && \
[ -x "$OPIFEX_FETCH_BIN" ] && [ -x "$OPIFEX_CHECK_BIN" ] \
    || gate_abort "guest Rust binaries missing"
ok "prerequisites (arm64 HVF, v1/v2 kernels+kmods, P5B loader_lua.efi, liveupd, opifex CAS suite, tessera tools)"

WORK_DIR="$EVIDENCE_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$EVIDENCE_DIR" "$WORK_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"
VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"

export ROOT WORK_DIR EVIDENCE_DIR RESULTS_FILE VM_DIR BASE_RAW VAAHANA_BIN VAAHANA_UEFI VAAHANA_LOCK
export V1_KERNEL V1_KSIG_KO V1_TESSERA_KO V2_KERNEL V2_KSIG_KO V2_TESSERA_KO USER_SYSROOT V2_WORLD_DIR RC_ROOT_RW RC_AB_COMMIT
export LOADER_LUA_EFI LIVEUPD_BIN OPIFEX_BIN OPIFEXD_BIN OPIFEX_FETCH_BIN OPIFEX_CHECK_BIN MKFS_TESSERA TESSERA_FSCK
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
V2_WORLD_DIR = Path(os.environ["V2_WORLD_DIR"])
RC_ROOT_RW = Path(os.environ["RC_ROOT_RW"])
RC_AB_COMMIT = Path(os.environ["RC_AB_COMMIT"])
LOADER_LUA_EFI = Path(os.environ["LOADER_LUA_EFI"])
LIVEUPD_BIN = Path(os.environ["LIVEUPD_BIN"])
OPIFEX_BIN = Path(os.environ["OPIFEX_BIN"])
OPIFEXD_BIN = Path(os.environ["OPIFEXD_BIN"])
OPIFEX_FETCH_BIN = Path(os.environ["OPIFEX_FETCH_BIN"])
OPIFEX_CHECK_BIN = Path(os.environ["OPIFEX_CHECK_BIN"])
MKFS_TESSERA = Path(os.environ["MKFS_TESSERA"])
TESSERA_FSCK = Path(os.environ["TESSERA_FSCK"])
CLANG = os.environ["CLANG"]
LLD = os.environ["LLD"]
LLVM_STRIP = os.environ["LLVM_STRIP"]

RUN_TAG = f"{os.getpid()}-{int(time.time())}"
PREP_RAW = VM_DIR / f"cas-prep-{RUN_TAG}.raw"
TARGET_RAW = VM_DIR / f"cas-target-{RUN_TAG}.raw"
STAGE_STORE_RAW = VM_DIR / f"cas-stage-store-{RUN_TAG}.raw"
STAGE_TAR = WORK / f"cas-stage-{RUN_TAG}.tar"
META_TAR = WORK / f"cas-meta-{RUN_TAG}.tar"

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


# 1. Host keys, cross binaries, shared 2 MiB payload, Slot A manifest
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

(WORK / "root.toml").write_text(
    'schema = "atrium-catalog-root/1"\n'
    'name = "Atrium"\n'
    'version = 1\n'
    'expires = 2000000000\n'
    'threshold = 1\n\n'
    f'[[key]]\npem = """\n{root_pub.read_text()}"""\nroles = ["root"]\n\n'
    f'[[key]]\npem = """\n{cat_pub.read_text()}"""\nroles = ["catalog"]\n\n'
    f'[[key]]\npem = """\n{plat_pub.read_text()}"""\nroles = ["platform"]\n'
    'prefixes = ["org.atrium."]\n'
    'kinds = ["app", "font", "layer", "driver", "firmware", "runtime"]\n\n'
    f'[[key]]\npem = """\n{boot_pub.read_text()}"""\nroles = ["boot"]\n'
)

world_v1 = cross_compile_c('#include <stdio.h>\nint main(void){puts("v1");return 0;}\n', "atrium-world-ver-v1")
world_v2 = cross_compile_c('#include <stdio.h>\nint main(void){puts("v2");return 0;}\n', "atrium-world-ver-v2")
probe_v1 = cross_compile_c('#include <stdio.h>\nint main(void){puts("deltaprobe-v1");return 0;}\n', "deltaprobe-v1")
probe_v2 = cross_compile_c('#include <stdio.h>\nint main(void){puts("deltaprobe-v2");return 0;}\n', "deltaprobe-v2")

# Deterministic pseudo-random 2 MiB payload shared across deltaprobe 1.0.0 and 2.0.0
payload_path = WORK / "deltaprobe_payload.bin"
s = 0x9988776655443322
buf = bytearray(2 * 1024 * 1024)
mask = (1 << 64) - 1
for i in range(0, len(buf), 8):
    s = (s ^ ((s << 13) & mask)) & mask
    s = (s ^ (s >> 7)) & mask
    s = (s ^ ((s << 17) & mask)) & mask
    buf[i:i + 8] = s.to_bytes(8, "little")
payload_path.write_bytes(buf)

(WORK / "deltaprobe_v1.toml").write_text(
    '[app]\nid = "org.atrium.deltaprobe"\nname = "Delta Probe"\nversion = "1.0.0"\n'
    'entry = "bin/deltaprobe"\ndescription = "CAS delta verification probe"\n'
)
(WORK / "deltaprobe_v2.toml").write_text(
    '[app]\nid = "org.atrium.deltaprobe"\nname = "Delta Probe"\nversion = "2.0.0"\n'
    'entry = "bin/deltaprobe"\ndescription = "CAS delta verification probe"\n'
)

v2_libc_sha = sha256_path(V2_WORLD_DIR / "libc.so.7")
v2_libsys_sha = sha256_path(V2_WORLD_DIR / "libsys.so.7")
v2_rtld_sha = sha256_path(V2_WORLD_DIR / "ld-elf.so.1")
v2_fbsdver_sha = sha256_path(V2_WORLD_DIR / "freebsd-version")
(WORK / "v2_world_shas.txt").write_text(
    f"libc={v2_libc_sha}\nlibsys={v2_libsys_sha}\nrtld={v2_rtld_sha}\nfbsdver={v2_fbsdver_sha}\n"
)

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
add_row("host_cross_probes", 0, "cross-compiled v1/v2 probes + shared 2 MiB app asset, signed Slot A boot.manifest")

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
    ("opifex", OPIFEX_BIN, True),
    ("opifexd", OPIFEXD_BIN, True),
    ("opifex-fetch", OPIFEX_FETCH_BIN, True),
    ("opifex-check", OPIFEX_CHECK_BIN, True),
    ("atrium-world-ver-v1", world_v1, False),
    ("atrium-world-ver-v2", world_v2, False),
    ("deltaprobe-v1", probe_v1, False),
    ("deltaprobe-v2", probe_v2, False),
    ("deltaprobe_v1.toml", WORK / "deltaprobe_v1.toml", False),
    ("deltaprobe_v2.toml", WORK / "deltaprobe_v2.toml", False),
    ("deltaprobe_payload.bin", payload_path, False),
    ("rc.atrium-root-rw", RC_ROOT_RW, False),
    ("rc.atrium-ab-commit", RC_AB_COMMIT, False),
    ("v2_libc.so.7", V2_WORLD_DIR / "libc.so.7", False),
    ("v2_libsys.so.7", V2_WORLD_DIR / "libsys.so.7", False),
    ("v2_ld-elf.so.1", V2_WORLD_DIR / "ld-elf.so.1", False),
    ("v2_freebsd-version", V2_WORLD_DIR / "freebsd-version", False),
    ("v2_world_shas.txt", WORK / "v2_world_shas.txt", False),
    ("root.toml", WORK / "root.toml", False),
    ("root_priv.pem", root_priv, False),
    ("root_pub.pem", root_pub, False),
    ("cat_priv.pem", cat_priv, False),
    ("plat_priv.pem", plat_priv, False),
    ("plat_pub.pem", plat_pub, False),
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
    subprocess.run(["truncate", "-s", "5G", str(TARGET_RAW)], check=True)
    subprocess.run(["truncate", "-s", "1536M", str(STAGE_STORE_RAW)], check=True)

    # -----------------------------------------------------------------------
    # Prep VM: boot base.raw -> v1 kernel -> build GPT disk + v1 rootfs ->
    # mutate cloned v2 Tessera rootfs -> pack CAS OS & CAS app mirror.
    # -----------------------------------------------------------------------
    vmm_prep = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
        "--disk", str(PREP_RAW), "--disk", str(TARGET_RAW),
        "--disk", str(STAGE_TAR), "--disk", str(STAGE_STORE_RAW),
    ]
    v2_rfs_sha = None
    v2_rfs_size = None
    v2_casidx_sha = None
    v2_casidx_size = None
    app2_sz = None
    os_delta_hash = None
    app_delta_hash = None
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
gpart add -t freebsd-ufs -s 640M -l atrium-root-a -a 1m vtbd1
gpart add -t freebsd-ufs -s 640M -l atrium-root-b -a 1m vtbd1
gpart add -t freebsd-ufs -s 2048M -l atrium-data -a 1m vtbd1

# p1: ESP with P5B+Tessera loader_lua.efi only
newfs_msdos -F 32 -c 1 /dev/vtbd1p1 >/dev/null 2>&1
mount -t msdosfs /dev/vtbd1p1 /mnt/esp
mkdir -p /mnt/esp/EFI/BOOT /mnt/esp/efi/freebsd
cp "$D/loader_lua.efi" /mnt/esp/EFI/BOOT/BOOTAA64.EFI
printf 'currdev="disk0p2:"\n' > /mnt/esp/efi/freebsd/loader.env
umount /mnt/esp

# p2: /boot UFS partition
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

# p5: /var Tessera persistent partition
"$D/mkfs-tessera" --create -s 2048 /dev/vtbd1p5 >/dev/null
mount -t tessera /dev/vtbd1p5 /mnt/dat
mtree -deU -f /etc/mtree/BSD.var.dist -p /mnt/dat >/dev/null 2>&1 || true
mkdir -p /mnt/dat/db/atrium/liveupd/private /mnt/dat/db/atrium \
         /mnt/dat/tmp/abos/slot_b_bundle/boot/kernel \
         /mnt/dat/tmp/abos/deltaprobe_v1/bin /mnt/dat/tmp/abos/deltaprobe_v1/share/assets \
         /mnt/dat/tmp/abos/deltaprobe_v2/bin /mnt/dat/tmp/abos/deltaprobe_v2/share/assets \
         /mnt/dat/tmp/cas_mirror/updates.atrium.test/cat \
         /mnt/dat/tmp/cas_mirror/updates.atrium.test/apps/indexes \
         /mnt/dat/tmp/cas_mirror/updates.atrium.test/os/indexes \
         /mnt/dat/db/opifex /mnt/dat/lib/atrium/apps /mnt/dat/lib/atrium/opifex /mnt/dat/run/atrium
chmod 1777 /mnt/dat/tmp
chmod 0700 /mnt/dat/db/atrium/liveupd/private
printf 'atrium-persist-ok\n' > /mnt/dat/db/persist-sentinel.txt
cat > /mnt/dat/db/atrium/ab-health.sh <<'EOF'
#!/bin/sh
exit 0
EOF
chmod 0755 /mnt/dat/db/atrium/ab-health.sh

chmod 0755 "$D/opifex" "$D/opifexd" "$D/opifex-fetch" "$D/opifex-check" "$D/atrium-liveupd"

# p3: atrium-root-a (v1 userland)
"$D/mkfs-tessera" --create -s 640 /dev/vtbd1p3 >/dev/null
mount -t tessera /dev/vtbd1p3 /mnt/roota
MNT=/mnt/roota
for dir in bin sbin lib libexec rescue etc; do
    tar -C / -cpf - "$dir" | tar -xpf - -C "$MNT"
done
mkdir -p "$MNT/root" "$MNT/usr" "$MNT/dev" "$MNT/proc" "$MNT/tmp" "$MNT/mnt" "$MNT/var" "$MNT/boot" \
         "$MNT/atrium/sockets/opifex" "$MNT/etc/atrium/opifex" "$MNT/etc/atrium/publishers" \
         "$MNT/usr/local/bin" "$MNT/usr/local/libexec"
chmod 0755 "$MNT"
chmod 700 "$MNT/root"
chmod 1777 "$MNT/tmp"
tar -C /usr -cpf - --exclude 'obj' --exclude 'src' --exclude 'tests' --exclude 'lib/debug' --exclude 'local/lib/debug' \
    --exclude '*.a' bin sbin lib libexec libdata share/misc | tar -xpf - -C "$MNT/usr"

install -m 0755 "$D/atrium-liveupd" "$MNT/usr/local/bin/atrium-liveupd"
install -m 0755 "$D/tessera-fsck" "$MNT/usr/local/bin/tessera-fsck"
install -m 0755 "$D/opifex" "$MNT/usr/local/bin/opifex"
install -m 0755 "$D/opifexd" "$MNT/usr/local/bin/opifexd"
install -m 0755 "$D/opifex-check" "$MNT/usr/local/libexec/opifex-check"
install -m 0755 "$D/opifex-fetch" "$MNT/usr/local/libexec/opifex-fetch"
cat > "$MNT/usr/local/libexec/opifex-fetch-log" <<'EOF'
#!/bin/sh
tee -a /var/tmp/cas_fetch_reqs.log | exec /usr/local/libexec/opifex-fetch --dir /var/tmp/cas_mirror
EOF
chmod 0755 "$MNT/usr/local/libexec/opifex-fetch-log"
install -m 0755 "$D/atrium-world-ver-v1" "$MNT/usr/local/bin/atrium-world-ver"
install -m 0755 "$D/rc.atrium-root-rw" "$MNT/etc/rc.d/atrium-root-rw"
install -m 0755 "$D/rc.atrium-ab-commit" "$MNT/etc/rc.d/atrium-ab-commit"
install -m 0644 "$D/boot_pub.pem" "$MNT/etc/atrium/boot-keys.pem"
install -m 0644 "$D/root.toml" "$MNT/etc/atrium/opifex/root.toml"
install -m 0644 "$D/plat_pub.pem" "$MNT/etc/atrium/publishers/plat.pem"
printf 'require_signatures = true\nrequire_content = true\n' > "$MNT/etc/atrium/trust.toml"
printf '16.0-atrium-v1\n' > "$MNT/etc/atrium-release"
cat > "$MNT/etc/fstab" <<'EOF'
/dev/gpt/atrium-boot	/boot	ufs	rw,noatime	0	2
/dev/gpt/atrium-data	/var	tessera	rw		0	0
EOF
cat > "$MNT/etc/rc.conf" <<'EOF'
hostname="atrium-cas"
root_rw_mount="NO"
atrium_root_rw_enable="YES"
atrium_ab_commit_enable="YES"
atrium_ab_commit_health_cmd="/var/db/atrium/ab-health.sh"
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
pw -V "$MNT/etc" groupadd _opifex -g 65041
pw -V "$MNT/etc" useradd _opifex -u 65041 -g 65041 -d /nonexistent -s /usr/sbin/nologin -c "Opifex worker"

cp "$D/v2_world_shas.txt" /mnt/dat/tmp/abos/v2_world_shas.txt
sync
umount /mnt/roota
"$D/tessera-fsck" /dev/vtbd1p3 >/dev/null 2>&1

# Copy v1 rootfs -> staging UFS disk vtbd3, mount rw as Tessera, mutate ONLY v2 files!
newfs -U -L cas-stage /dev/vtbd3 >/dev/null 2>&1
mount /dev/vtbd3 /mnt/stage
V2_IMG=/mnt/stage/v2-rootfs.tessera
dd if=/dev/vtbd1p3 of="$V2_IMG" bs=1m status=none
MD=$(mdconfig -a -t vnode -f "$V2_IMG")
mount -t tessera "/dev/$MD" /mnt/rootb
chflags -R noschg /mnt/rootb/lib /mnt/rootb/libexec /mnt/rootb/bin 2>/dev/null || true
rm -f /mnt/rootb/lib/libsys.so.7 /mnt/rootb/lib/libc.so.7 /mnt/rootb/libexec/ld-elf.so.1 /mnt/rootb/bin/freebsd-version
install -m 0444 "$D/v2_libsys.so.7" /mnt/rootb/lib/libsys.so.7
install -m 0444 "$D/v2_libc.so.7" /mnt/rootb/lib/libc.so.7
install -m 0555 "$D/v2_ld-elf.so.1" /mnt/rootb/libexec/ld-elf.so.1
install -m 0555 "$D/v2_freebsd-version" /mnt/rootb/bin/freebsd-version
install -m 0755 "$D/atrium-world-ver-v2" /mnt/rootb/usr/local/bin/atrium-world-ver
printf '16.0-atrium-v2\n' > /mnt/rootb/etc/atrium-release
sync
umount /mnt/rootb
mdconfig -d -u "${MD#md}"
"$D/tessera-fsck" "$V2_IMG" >/dev/null 2>&1

# Pack v1 hash list (to pick a guaranteed changed non-seed OS chunk) and v2 OS CAS store
"$D/atrium-liveupd" cas-pack /dev/vtbd1p3 \
    --index-out /mnt/stage/v1-rootfs.casidx \
    --store-dir /mnt/stage/v1_os_store \
    --encoding deflate >/dev/null
"$D/atrium-liveupd" cas-pack "$V2_IMG" \
    --index-out /mnt/stage/v2-rootfs.casidx \
    --store-dir /mnt/dat/tmp/cas_mirror/updates.atrium.test/os \
    --encoding deflate >/dev/null

V2_SHA=$(sha256 -q "$V2_IMG")
V2_SZ=$(stat -f %z "$V2_IMG")
V2_IDX_SHA=$(sha256 -q /mnt/stage/v2-rootfs.casidx)
V2_IDX_SZ=$(stat -f %z /mnt/stage/v2-rootfs.casidx)
install -m 0644 /mnt/stage/v2-rootfs.casidx \
    "/mnt/dat/tmp/cas_mirror/updates.atrium.test/os/indexes/${V2_IDX_SHA}.casidx"

awk 'NR > 8 && $2 ~ /^[0-9a-f]{64}$/{print $2}' /mnt/stage/v1-rootfs.casidx | sort -u > /mnt/stage/v1.hashes
OS_DELTA_HASH=$(awk 'NR==FNR{seen[$1]=1; next} FNR>8 && $2 ~ /^[0-9a-f]{64}$/ && !($2 in seen){print $2; exit}' \
    /mnt/stage/v1.hashes /mnt/stage/v2-rootfs.casidx)
[ -n "$OS_DELTA_HASH" ] || { echo "ERR: no OS delta chunk found"; exit 1; }

cp "$D/v2_kernel" /mnt/dat/tmp/abos/slot_b_bundle/boot/kernel/kernel
cp "$D/v2_atrium_ksig.ko" /mnt/dat/tmp/abos/slot_b_bundle/boot/kernel/atrium_ksig.ko
cp "$D/v2_tessera_fs.ko" /mnt/dat/tmp/abos/slot_b_bundle/boot/kernel/tessera_fs.ko
chmod 555 /mnt/dat/tmp/abos/slot_b_bundle/boot/kernel/*

# Build signed org.atrium.deltaprobe 1.0.0 and 2.0.0 + Opifex CAS mirror & cat_v1 / cat_v2
install -m 0755 "$D/deltaprobe-v1" /mnt/dat/tmp/abos/deltaprobe_v1/bin/deltaprobe
install -m 0644 "$D/deltaprobe_payload.bin" /mnt/dat/tmp/abos/deltaprobe_v1/share/assets/payload.bin
install -m 0644 "$D/deltaprobe_v1.toml" /mnt/dat/tmp/abos/deltaprobe_v1/atrium.toml
"$D/opifex" pack /mnt/dat/tmp/abos/deltaprobe_v1 --sign "$D/plat_priv.pem" >/dev/null
"$D/opifex" archive /mnt/dat/tmp/abos/deltaprobe_v1 /mnt/dat/tmp/cas_mirror/updates.atrium.test/apps/deltaprobe-1.0.0.insula >/dev/null
"$D/opifex" cas-pack /mnt/dat/tmp/cas_mirror/updates.atrium.test/apps/deltaprobe-1.0.0.insula \
    --index-out /mnt/stage/app1.casidx \
    --store-dir /mnt/stage/app1_store \
    --encoding deflate >/dev/null

install -m 0755 "$D/deltaprobe-v2" /mnt/dat/tmp/abos/deltaprobe_v2/bin/deltaprobe
install -m 0644 "$D/deltaprobe_payload.bin" /mnt/dat/tmp/abos/deltaprobe_v2/share/assets/payload.bin
install -m 0644 "$D/deltaprobe_v2.toml" /mnt/dat/tmp/abos/deltaprobe_v2/atrium.toml
"$D/opifex" pack /mnt/dat/tmp/abos/deltaprobe_v2 --sign "$D/plat_priv.pem" >/dev/null
"$D/opifex" archive /mnt/dat/tmp/abos/deltaprobe_v2 /mnt/stage/deltaprobe-2.0.0.insula >/dev/null
APP2_SZ=$(stat -f %z /mnt/stage/deltaprobe-2.0.0.insula)
"$D/opifex" cas-pack /mnt/stage/deltaprobe-2.0.0.insula \
    --index-out /mnt/stage/app2.casidx \
    --store-dir /mnt/dat/tmp/cas_mirror/updates.atrium.test/apps \
    --encoding deflate >/dev/null
APP2_IDX_SHA=$(sha256 -q /mnt/stage/app2.casidx)
install -m 0644 /mnt/stage/app2.casidx \
    "/mnt/dat/tmp/cas_mirror/updates.atrium.test/apps/indexes/${APP2_IDX_SHA}.casidx"

awk 'NR > 8 && $2 ~ /^[0-9a-f]{64}$/{print $2}' /mnt/stage/app1.casidx | sort -u > /mnt/stage/app1.hashes
APP_DELTA_HASH=$(awk 'NR==FNR{seen[$1]=1; next} FNR>8 && $2 ~ /^[0-9a-f]{64}$/ && !($2 in seen){print $2; exit}' \
    /mnt/stage/app1.hashes /mnt/stage/app2.casidx)
[ -n "$APP_DELTA_HASH" ] || { echo "ERR: no app delta chunk found"; exit 1; }

CAT=/mnt/dat/tmp/cas_mirror/updates.atrium.test/cat
install -m 0644 "$D/root.toml" "$CAT/root.toml"
"$D/opifex" catalog root-sign "$CAT" --key "$D/root_priv.pem" --pub "$D/root_pub.pem" >/dev/null
"$D/opifex" catalog add "$CAT" /mnt/dat/tmp/abos/deltaprobe_v1 --arch aarch64 \
    --archive /mnt/dat/tmp/cas_mirror/updates.atrium.test/apps/deltaprobe-1.0.0.insula \
    --url https://updates.atrium.test/apps/deltaprobe-1.0.0.insula >/dev/null
"$D/opifex" catalog publish "$CAT" --key "$D/cat_priv.pem" --days 14 >/dev/null
cp -a "$CAT" /mnt/dat/tmp/abos/cat_v1

# Add 2.0.0 (CAS-only: deltaprobe-2.0.0.insula is NOT kept on mirror!)
"$D/opifex" catalog add "$CAT" /mnt/dat/tmp/abos/deltaprobe_v2 --arch aarch64 \
    --archive /mnt/stage/deltaprobe-2.0.0.insula \
    --url https://updates.atrium.test/apps/deltaprobe-2.0.0.insula \
    --cas-index /mnt/stage/app2.casidx \
    --cas-url https://updates.atrium.test/apps >/dev/null
"$D/opifex" catalog publish "$CAT" --key "$D/cat_priv.pem" --days 14 >/dev/null
mv "$CAT" /mnt/dat/tmp/abos/cat_v2
cp -a /mnt/dat/tmp/abos/cat_v1 "$CAT"
install -m 0600 "$D/cat_priv.pem" /mnt/dat/tmp/abos/cat_priv.pem
install -m 0644 /mnt/stage/v2-rootfs.casidx /mnt/dat/tmp/abos/v2-rootfs.casidx

sync
umount /mnt/stage
umount /mnt/dat
"$D/tessera-fsck" /dev/vtbd1p5 >/dev/null 2>&1
printf 'V2_CAS_INFO sha256=%s size=%s cas_idx_sha=%s cas_idx_size=%s app2_size=%s os_delta=%s app_delta=%s\n' \
    "$V2_SHA" "$V2_SZ" "$V2_IDX_SHA" "$V2_IDX_SZ" "$APP2_SZ" "$OS_DELTA_HASH" "$APP_DELTA_HASH"
"""
        prep_out = write_and_run_guest_script(proc, reader, "/var/tmp/mkdisk.sh", build_disk_sh, "MKDK", 600)
        (EVIDENCE_DIR / "prep-mkdisk.log").write_text(prep_out)
        m_info = re.search(
            r"V2_CAS_INFO sha256=([0-9a-f]{64}) size=(\d+) cas_idx_sha=([0-9a-f]{64}) cas_idx_size=(\d+) app2_size=(\d+) os_delta=([0-9a-f]{64}) app_delta=([0-9a-f]{64})",
            prep_out,
        )
        if not m_info:
            raise RuntimeError(f"failed to obtain V2_CAS_INFO:\n{prep_out}")
        v2_rfs_sha = m_info.group(1)
        v2_rfs_size = int(m_info.group(2))
        v2_casidx_sha = m_info.group(3)
        v2_casidx_size = int(m_info.group(4))
        app2_sz = int(m_info.group(5))
        os_delta_hash = m_info.group(6)
        app_delta_hash = m_info.group(7)

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        prep_rc = proc.wait(timeout=180)
        if prep_rc != 0:
            raise RuntimeError(f"prep VM poweroff exited with {prep_rc}")
        proc = None

    add_row(
        "prep_cas_ab_and_app_mirror",
        0,
        f"packed OS v2 CAS ({v2_rfs_size} B, casidx={v2_casidx_size} B) & app 2.0.0 CAS ({app2_sz} B)",
    )

    subprocess.run(
        ["python3", str(ROOT / "scripts/disposable-vm-cleanup.py"), str(VM_DIR), PREP_RAW.name, STAGE_STORE_RAW.name],
        check=False,
    )
    if STAGE_TAR.exists():
        STAGE_TAR.unlink()

    rootfs_manifest = WORK / "rootfs.manifest"
    rootfs_manifest.write_text(
        f"atrium-rootfs-manifest/1\n"
        f"release 16.0-atrium-v2\n"
        f"fstype tessera\n"
        f"sha256 {v2_rfs_sha}\n"
        f"size {v2_rfs_size}\n"
        f"mount_options rw\n"
        f"cas_index_sha256 {v2_casidx_sha}\n"
        f"cas_index_size {v2_casidx_size}\n"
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
    (WORK / "delta_hashes.txt").write_text(
        f"OS_DELTA_HASH={os_delta_hash}\nAPP_DELTA_HASH={app_delta_hash}\nAPP2_SZ={app2_sz}\nV2_RFS_SZ={v2_rfs_size}\n"
    )
    with tarfile.open(META_TAR, "w") as tf:
        tf.add(rootfs_manifest, arcname="rootfs.manifest")
        tf.add(boot_b_manifest, arcname="boot-b.manifest")
        tf.add(boot_b_sig, arcname="boot-b.manifest.sig")
        tf.add(WORK / "delta_hashes.txt", arcname="delta_hashes.txt")
    msz = META_TAR.stat().st_size
    mpad = (4096 - (msz % 4096)) % 4096
    if mpad:
        with open(META_TAR, "ab") as f:
            f.write(b"\0" * mpad)

    # -----------------------------------------------------------------------
    # Boot TARGET_RAW across 2 real boots:
    #   Boot 1 (Slot A v1): app 1.0.0 -> app 2.0.0 CAS delta + negative tamper ->
    #                       OS v2 CAS tamper refused -> OS v2 CAS stage-os
    #   Boot 2 (Slot B v2): v2 world verified, atruim-ab-commit, refresh-base + app exec
    # -----------------------------------------------------------------------
    vmm_target = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
        "--disk", str(TARGET_RAW), "--disk", str(META_TAR),
    ]
    with open(EVIDENCE_DIR / "target-serial.log", "wb") as logt:
        proc = subprocess.Popen(vmm_target, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logt)

        def login_after_boot(start_pos=0):
            _, pl = reader.wait_for(rb"login:", 240, start_pos=start_pos)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(rb"(?:root@.*#|\n# )", 60, start_pos=pl)

        login_after_boot(0)
        b1_sh = r"""#!/bin/sh
set -u
D=/var/tmp/abos
MIR=/var/tmp/cas_mirror/updates.atrium.test
RES=/var/tmp/cas_results.tsv
rm -f "$RES" /var/tmp/cas_fetch_reqs.log
rec() { MSG=$(printf '%s' "$3" | tr '\r\n' '  '); printf '%s|%s|%s\n' "$1" "$2" "$MSG" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$MSG"; }

sum_wire_bytes() {
    LOGF="$1"
    URLS=$(grep -o '"url":"https://[^"]*"' "$LOGF" 2>/dev/null | sed 's/^"url":"https:\/\///;s/"$//' || true)
    BATCHES=$(grep -c '"get_batch"' "$LOGF" 2>/dev/null || echo 0)
    TOTAL=0
    CNT=0
    for rel in $URLS; do
        p="/var/tmp/cas_mirror/$rel"
        if [ -f "$p" ]; then
            sz=$(stat -f %z "$p")
            TOTAL=$((TOTAL + sz))
            CNT=$((CNT + 1))
        fi
    done
    printf '%s %s %s\n' "$CNT" "$TOTAL" "$BATCHES"
}

mkdir -p /var/tmp/abmeta /atrium/sockets/opifex /var/lib/atrium/apps /var/lib/atrium/opifex /var/db/atrium/opifex
tar xf /dev/vtbd1 -C /var/tmp/abmeta
install -m 0644 /var/tmp/abmeta/rootfs.manifest "$D/slot_b_bundle/boot/kernel/rootfs.manifest"
install -m 0644 /var/tmp/abmeta/boot-b.manifest "$D/boot-b.manifest"
install -m 0644 /var/tmp/abmeta/boot-b.manifest.sig "$D/boot-b.manifest.sig"
. /var/tmp/abmeta/delta_hashes.txt

rm -f /atrium/sockets/opifex/opifex.sock /var/run/opifexd.pid
: > /var/tmp/cas_fetch_reqs.log
OPIFEX_DAILY=0 PRAECO_SOCKET=none OPIFEX_SHEET_UID=none \
    OPIFEX_FETCH="/usr/local/libexec/opifex-fetch-log" \
    OPIFEX_CATALOG_URL="https://updates.atrium.test/cat/" \
    daemon -f -P /var/run/opifexd.pid -o /var/tmp/opifexd-b1.log /usr/local/bin/opifexd
i=0; while [ $i -lt 50 ] && [ ! -S /atrium/sockets/opifex/opifex.sock ]; do sleep 0.1; i=$((i + 1)); done

# 1. Install deltaprobe 1.0.0 from cat_v1
SY1_OUT=$(/usr/local/bin/opifex sync 2>&1); SY1_RC=$?
IN1_OUT=$(/usr/local/bin/opifex get org.atrium.deltaprobe 2>&1); IN1_RC=$?
RUN1=$(chroot /var/lib/atrium/apps/org.atrium.deltaprobe /bin/deltaprobe 2>&1 || echo ERR)
if [ $SY1_RC -eq 0 ] && [ $IN1_RC -eq 0 ] && [ "$RUN1" = "deltaprobe-v1" ]; then
    rec "boot1_app_v1_install_and_exec" 0 "installed org.atrium.deltaprobe 1.0.0 & executed '$RUN1'"
else
    rec "boot1_app_v1_install_and_exec" 1 "sy1=$SY1_RC/$SY1_OUT in1=$IN1_RC/$IN1_OUT run1='$RUN1'"
fi

# Switch catalog mirror to v2 (CAS-only: full deltaprobe-2.0.0.insula does not exist on mirror)
rm -rf "$MIR/cat" && cp -a "$D/cat_v2" "$MIR/cat"
SY2_OUT=$(/usr/local/bin/opifex sync 2>&1)

# 2. Negative control: corrupt one unique 2.0.0 CAS chunk -> opifex get must fail closed, preserving 1.0.0
AP1=${APP_DELTA_HASH%${APP_DELTA_HASH#??}}
AP2=${APP_DELTA_HASH#??}; AP2=${AP2%${AP2#??}}
APP_CHUNK="$MIR/apps/chunks/$AP1/$AP2/${APP_DELTA_HASH}.zlib"
[ -f "$APP_CHUNK" ] || { rec "boot1_app_cas_tamper_refused" 1 "missing app chunk $APP_CHUNK"; exit 1; }
cp "$APP_CHUNK" /var/tmp/app_chunk.orig
printf 'BAD' | dd of="$APP_CHUNK" bs=1 count=3 conv=notrunc status=none
APP_TAMP_RC=0
APP_TAMP_OUT=$(/usr/local/bin/opifex get org.atrium.deltaprobe 2>&1) || APP_TAMP_RC=$?
cp /var/tmp/app_chunk.orig "$APP_CHUNK"
rm -f /var/tmp/app_chunk.orig
RUN1_AFTER=$(chroot /var/lib/atrium/apps/org.atrium.deltaprobe /bin/deltaprobe 2>&1 || echo ERR)
if [ $APP_TAMP_RC -ne 0 ] && [ "$RUN1_AFTER" = "deltaprobe-v1" ]; then
    rec "boot1_app_cas_tamper_refused" 0 "tampered CAS chunk rejected (rc=$APP_TAMP_RC) with no full URL; 1.0.0 intact"
else
    rec "boot1_app_cas_tamper_refused" 1 "rc=$APP_TAMP_RC run1='$RUN1_AFTER' out='$APP_TAMP_OUT'"
fi

# 3. Positive control: CAS-only upgrade 1.0.0 -> 2.0.0; measure actual fetched wire bytes
: > /var/tmp/cas_fetch_reqs.log
UP2_OUT=$(/usr/local/bin/opifex get org.atrium.deltaprobe 2>&1); UP2_RC=$?
RUN2=$(chroot /var/lib/atrium/apps/org.atrium.deltaprobe /bin/deltaprobe 2>&1 || echo ERR)
set -- $(sum_wire_bytes /var/tmp/cas_fetch_reqs.log)
APP_FETCH_N=$1
APP_WIRE_B=$2
APP_BATCH_N=$3
APP_MAX_B=$((APP2_SZ / 4))
if [ $UP2_RC -eq 0 ] && [ "$RUN2" = "deltaprobe-v2" ] && [ "$APP_BATCH_N" -ge 1 ] && [ "$APP_WIRE_B" -gt 0 ] && [ "$APP_WIRE_B" -lt "$APP_MAX_B" ]; then
    rec "boot1_app_cas_delta_v2_upgrade" 0 "upgraded 1.0.0->2.0.0 (CAS-only, ran '$RUN2'); fetched $APP_FETCH_N reqs ($APP_BATCH_N get_batch) = $APP_WIRE_B B vs full $APP2_SZ B (<25%)"
else
    rec "boot1_app_cas_delta_v2_upgrade" 1 "rc=$UP2_RC run2='$RUN2' batches=$APP_BATCH_N wire=$APP_WIRE_B/$APP2_SZ (max=$APP_MAX_B) out='$UP2_OUT'"
fi

# 3b. Publish boot-key-signed kind="os" catalog release (16.0-atrium-v2) and verify opifex os-list discovery
mkdir -p "$MIR/os"
/usr/local/bin/opifex catalog os-add "$D/cat_v2" \
    --id atrium-os \
    --arch aarch64 \
    --bundle-dir "$D/slot_b_bundle" \
    --manifest "$D/boot-b.manifest" \
    --sig "$D/boot-b.manifest.sig" \
    --bundle-archive "$MIR/os/os-16.0-atrium-v2.insula" \
    --bundle-url https://updates.atrium.test/os/os-16.0-atrium-v2.insula \
    --rootfs-cas-index "$D/v2-rootfs.casidx" \
    --rootfs-cas-url https://updates.atrium.test/os >/dev/null
/usr/local/bin/opifex catalog publish "$D/cat_v2" --key "$D/cat_priv.pem" --days 14 >/dev/null
rm -rf "$MIR/cat" && cp -a "$D/cat_v2" "$MIR/cat"
SY_OS_OUT=$(/usr/local/bin/opifex sync 2>&1); SY_OS_RC=$?
OS_LIST_OUT=$(/usr/local/bin/opifex os-list 2>&1); OS_LIST_RC=$?
if [ $SY_OS_RC -eq 0 ] && [ $OS_LIST_RC -eq 0 ] && \
   echo "$OS_LIST_OUT" | grep -q '16.0-atrium-v2' && \
   echo "$OS_LIST_OUT" | grep -q 'available' && \
   echo "$OS_LIST_OUT" | grep -q 'cas-delta'; then
    rec "boot1_os_catalog_list_and_os_add" 0 "published kind=os 16.0-atrium-v2 (boot key); opifex os-list shows available + cas_delta"
else
    rec "boot1_os_catalog_list_and_os_add" 1 "sy=$SY_OS_RC/$SY_OS_OUT os_list=$OS_LIST_RC/$OS_LIST_OUT"
fi

# 4. Negative control: corrupt one non-seed OS v2 chunk -> stage-os must fail closed pre-write
OP1=${OS_DELTA_HASH%${OS_DELTA_HASH#??}}
OP2=${OS_DELTA_HASH#??}; OP2=${OP2%${OP2#??}}
OS_CHUNK="$MIR/os/chunks/$OP1/$OP2/${OS_DELTA_HASH}.zlib"
[ -f "$OS_CHUNK" ] || { rec "boot1_os_cas_tamper_refused" 1 "missing os chunk $OS_CHUNK"; exit 1; }
cp "$OS_CHUNK" /var/tmp/os_chunk.orig
printf 'BAD' | dd of="$OS_CHUNK" bs=1 count=3 conv=notrunc status=none
OS_TAMP_RC=0
OS_TAMP_OUT=$(/usr/local/bin/opifex stage-os \
    --bundle-dir "$D/slot_b_bundle" \
    --manifest "$D/boot-b.manifest" \
    --sig "$D/boot-b.manifest.sig" \
    --rootfs-cas-url https://updates.atrium.test/os \
    --slot-a-root /dev/gpt/atrium-root-a \
    --slot-b-root /dev/gpt/atrium-root-b 2>&1) || OS_TAMP_RC=$?
cp /var/tmp/os_chunk.orig "$OS_CHUNK"
rm -f /var/tmp/os_chunk.orig
if [ $OS_TAMP_RC -ne 0 ] && [ ! -e /boot/kernel.B ] && [ ! -e /boot/nextboot.conf ]; then
    rec "boot1_os_cas_tamper_refused" 0 "tampered OS CAS chunk rejected pre-write (rc=$OS_TAMP_RC); kernel.B & nextboot untouched"
else
    rec "boot1_os_cas_tamper_refused" 1 "rc=$OS_TAMP_RC out='$OS_TAMP_OUT'"
fi

# 5. Positive control: OS A/B opifex os-apply via catalog (seeding live /dev/gpt/atrium-root-a via CAS URL + GetBatch)
: > /var/tmp/cas_fetch_reqs.log
STG_OUT=$(/usr/local/bin/opifex os-apply 16.0-atrium-v2 \
    --slot-a-root /dev/gpt/atrium-root-a \
    --slot-b-root /dev/gpt/atrium-root-b 2>&1); STG_RC=$?
NB_TXT=$(cat /boot/nextboot.conf 2>/dev/null | tr '\n' ' ')
ST_JSON=$(cat /var/db/atrium/liveupd/status.json 2>/dev/null | tr '\n' ' ')
set -- $(sum_wire_bytes /var/tmp/cas_fetch_reqs.log)
OS_FETCH_N=$1
OS_WIRE_B=$2
OS_BATCH_N=$3
OS_MAX_B=$((V2_RFS_SZ / 2))
OPPID=$(cat /var/run/opifexd.pid 2>/dev/null || true)
[ -n "$OPPID" ] && kill "$OPPID" 2>/dev/null || true
rm -f /var/run/opifexd.pid

if [ $STG_RC -eq 0 ] && [ -f /boot/kernel.B/boot.manifest ] && [ -f /boot/kernel.B/boot.manifest.sig ] && \
   echo "$NB_TXT" | grep -q 'kernel="kernel.B"' && echo "$NB_TXT" | grep -q 'vfs.root.mountfrom="tessera:/dev/gpt/atrium-root-b"' && \
   echo "$ST_JSON" | grep -q '"ab_staged_release":"16.0-atrium-v2"' && \
   echo "$ST_JSON" | grep -q '"cas_delta_target_bytes":' && \
   echo "$ST_JSON" | grep -q '"cas_delta_reused_bytes":' && \
   echo "$ST_JSON" | grep -q '"cas_delta_wire_bytes":' && \
   [ "$OS_BATCH_N" -ge 1 ] && [ "$OS_WIRE_B" -gt 0 ] && [ "$OS_WIRE_B" -lt "$OS_MAX_B" ]; then
    rec "boot1_os_cas_delta_stage_ab" 0 "opifex os-apply staged v2 rootfs seeding live Slot A: fetched $OS_FETCH_N reqs ($OS_BATCH_N get_batch) = $OS_WIRE_B B vs full $V2_RFS_SZ B (<50%), status.json CAS metrics OK"
else
    rec "boot1_os_cas_delta_stage_ab" 1 "rc=$STG_RC batches=$OS_BATCH_N wire=$OS_WIRE_B/$V2_RFS_SZ (max=$OS_MAX_B) nb='$NB_TXT' st='$ST_JSON' out='$STG_OUT'"
fi
"""
        b1_out = write_and_run_guest_script(proc, reader, "/var/tmp/b1.sh", b1_sh, "BOOT1", 600)
        (EVIDENCE_DIR / "boot1.log").write_text(b1_out)

        p_r1 = reader.pos()
        proc.stdin.write(b"/usr/local/bin/atrium-liveupd reboot-ab --tier-aware\r")
        proc.stdin.flush()
        login_after_boot(p_r1)

        # Boot 2: Slot B (v2 kernel + v2 FreeBSD userland) -> commit + opifex refresh-base on deltaprobe 2.0.0
        b2_sh = r"""#!/bin/sh
set -u
D=/var/tmp/abos
RES=/var/tmp/cas_results.tsv
rec() { MSG=$(printf '%s' "$3" | tr '\r\n' '  '); printf '%s|%s|%s\n' "$1" "$2" "$MSG" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$MSG"; }

rm -f /atrium/sockets/opifex/opifex.sock /var/run/opifexd.pid
OPIFEX_DAILY=0 PRAECO_SOCKET=none OPIFEX_SHEET_UID=none \
    daemon -f -P /var/run/opifexd.pid -o /var/tmp/opifexd-b2.log /usr/local/bin/opifexd
i=0; while [ $i -lt 50 ] && [ ! -S /atrium/sockets/opifex/opifex.sock ]; do sleep 0.1; i=$((i + 1)); done

REF_OUT=$(/usr/local/bin/opifex refresh-base 2>&1); REF_RC=$?
KFILE=$(sysctl -n kern.bootfile)
MF=$(kenv -q vfs.root.mountfrom 2>/dev/null || echo ERR)
ROOT_MNT=$(mount -p | awk '$2=="/"{print $1":"$3":"$4}')
MVER=$(kenv atrium.boot.manifest_verified 2>/dev/null || echo ERR)
REL=$(cat /etc/atrium-release 2>/dev/null || echo ERR)
WVER=$(/usr/local/bin/atrium-world-ver 2>/dev/null || echo ERR)
EXP_LIBC=$(awk -F= '$1=="libc"{print $2}' "$D/v2_world_shas.txt")
EXP_RTLD=$(awk -F= '$1=="rtld"{print $2}' "$D/v2_world_shas.txt")
GOT_LIBC=$(sha256 -q /lib/libc.so.7 2>/dev/null || echo ERR)
GOT_RTLD=$(sha256 -q /libexec/ld-elf.so.1 2>/dev/null || echo ERR)
APP_LIBC=$(sha256 -q /var/lib/atrium/apps/org.atrium.deltaprobe/lib/libc.so.7 2>/dev/null || echo ERR)
APP_RTLD=$(sha256 -q /var/lib/atrium/apps/org.atrium.deltaprobe/libexec/ld-elf.so.1 2>/dev/null || echo ERR)
RUN2_B=$(chroot /var/lib/atrium/apps/org.atrium.deltaprobe /bin/deltaprobe 2>&1 || echo ERR)
ABCONF=$(cat /boot/loader.conf.d/atrium-ab.conf 2>/dev/null | tr '\n' ' ')
OPPID=$(cat /var/run/opifexd.pid 2>/dev/null || true)
[ -n "$OPPID" ] && kill "$OPPID" 2>/dev/null || true
rm -f /var/run/opifexd.pid

if [ "$KFILE" = "/boot/kernel.B/kernel" ] && [ "$MF" = "tessera:/dev/gpt/atrium-root-b" ] && \
   [ "$ROOT_MNT" = "/dev/gpt/atrium-root-b:tessera:rw" ] && [ "$MVER" = "1" ] && \
   [ "$REL" = "16.0-atrium-v2" ] && [ "$WVER" = "v2" ] && \
   [ "$GOT_LIBC" = "$EXP_LIBC" ] && [ "$GOT_RTLD" = "$EXP_RTLD" ] && \
   [ $REF_RC -eq 0 ] && [ "$APP_LIBC" = "$EXP_LIBC" ] && [ "$APP_RTLD" = "$EXP_RTLD" ] && \
   [ "$RUN2_B" = "deltaprobe-v2" ] && echo "$ABCONF" | grep -q 'kernel="kernel.B"'; then
    rec "boot2_slot_b_v2_commit_and_deltaprobe_v2" 0 "Slot B committed (mver=$MVER, wver=$WVER), refresh-base updated deltaprobe 2.0.0 to v2 libc & executed '$RUN2_B'"
else
    rec "boot2_slot_b_v2_commit_and_deltaprobe_v2" 1 "bf=$KFILE mf=$MF root=$ROOT_MNT mver=$MVER rel=$REL wver=$WVER ref_rc=$REF_RC/$REF_OUT libc=$GOT_LIBC/$EXP_LIBC app_libc=$APP_LIBC run='$RUN2_B' abconf='$ABCONF'"
fi

PANICS=$(dmesg | grep -ciE 'panic:|fatal trap|KDB: enter' || true)
if [ "$PANICS" = "0" ]; then
    rec "guest_dmesg_no_panic" 0 "dmesg panics/traps=0 across Slot A + Slot B CAS delta boots"
else
    rec "guest_dmesg_no_panic" 1 "panic_hits=$PANICS"
fi
"""
        b2_out = write_and_run_guest_script(proc, reader, "/var/tmp/b2.sh", b2_sh, "BOOT2", 240)
        (EVIDENCE_DIR / "boot2.log").write_text(b2_out)

        dump_out = send_cmd(
            proc, reader,
            "echo '---RESULTS_BEGIN---'; cat /var/tmp/cas_results.tsv 2>/dev/null || true; echo '---RESULTS_END---'; "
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
add_row("disposable_cleanup", cleanup_ok, f"disposable-vm-cleanup.py removed prep+target+stage disks; leftovers={leftover_raws}")

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
PY
py_rc=$?
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "cas-delta gate runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name ($summary)"
    fi
done < "$RESULTS_FILE"

gate_end
