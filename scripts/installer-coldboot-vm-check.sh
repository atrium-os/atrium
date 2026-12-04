#!/bin/sh
# installer-coldboot-vm-check.sh: Conditor Wave 6 autonomous cold-boot & live
# GUI <-> real conditord Unix socket visual gate on FreeBSD 16 arm64 HVF
# Vaahana (docs/spec/conditor.md §4.3, §8, AGENTS.md).
#
# Holds `/private/tmp/vaahana-mac-heavy.lock`, clones `base.raw` with `cp -c`,
# creates a disposable 6 GiB sparse `target.raw`, stages stripped cross-built
# `aarch64-unknown-freebsd` binaries, unstripped `tessera_fs.ko`,
# `kernel-atrium.tar.xz`, `atrium-gpu-trial` rc.d script, and Phosphor/IBM Plex
# fonts via a read-only VirtIO stage tar onto guest local disk (never execve
# off a host share), and verifies across three real Vaahana VM boots:
#   Phase 1 — Live Installer VM (`RUN_RAW` + `STAGE_TAR` + `TARGET_RAW`):
#     - Loads `tessera_fs.ko` (auto-unpacks `kernel-atrium.tar.xz` into
#       `/boot/kernel.atrium` + `nextboot -k kernel.atrium` + single reboot if
#       stock GENERIC rejects `tessera_fs.ko`), starts real `conditord`
#       (`0660 root:_installer`), detects live root (blocked) and blank target.
#     - Check Group A: Captures 5 live 1280x720 PNGs via headless `frescod`
#       into `scratch/conditor-coldboot-gate/`:
#         * live-hardware.png        (`atrium-install --socket ... --step 2`, NO --demo)
#         * live-disk.png            (`atrium-install --socket ... --step 3`, NO --demo)
#         * installer-account.png    (`atrium-install --demo --step 4`)
#         * installer-installing.png (`atrium-install --demo --step 6`)
#         * installer-complete.png   (`atrium-install --demo --step 7`)
#     - Check Group B: Builds a real bootable FreeBSD 16 arm64 `base-os.tar` +
#       `MANIFEST.sha256` from the running guest root (kernel, kmods,
#       `atrium-gpu-trial`, `atrium-oobe`, `tessera-fsck`, excluding
#       `etc/atrium/live-media*`), executes real `conditord` Guided Erase
#       install onto `target.raw`, stages FAT32 ESP `/boot` +
#       `/efi/freebsd/loader.env` (`currdev="disk0p1:"`) + `/boot/loader.conf`
#       for stock `loader.efi`, arms `/var/db/atrium/gpu-trial.state` (`0600`,
#       `state = "armed"`, `driver = "nullfs"`), verifies offline
#       `tessera-fsck`, and cleanly powers off (`PSCI SYSTEM_OFF`).
#   Phase 2 — Autonomous Cold-Boot #1 (`--disk TARGET_RAW` ONLY):
#     - Boots autonomously from `target.raw` to `login:`, logs in as `root`,
#       verifies `/` is mounted as `tessera` on `/dev/gpt/<ROOT_LBL>`,
#       `/etc/atrium/hardware.toml` & `/var/db/atrium/oobe-pending.toml` (0600)
#       exist, `/etc/atrium/live-media.marker` is absent, and real
#       `/etc/rc.d/atrium-gpu-trial` transitioned `gpu-trial.state` to
#       `pending` and loaded `nullfs.ko` with no bootfb fallback marker.
#     - Powers off WITHOUT calling `confirm_trial` to simulate failed trial.
#   Phase 3 — Autonomous Cold-Boot #2 (`--disk TARGET_RAW` ONLY):
#     - Boots autonomously a second time, verifies `/` is cleanly mounted as
#       `tessera`, and proves `/etc/rc.d/atrium-gpu-trial` automatically
#       rolled back `gpu-trial.state` to `reverted`, did NOT load `nullfs.ko`,
#       and wrote `/var/run/atrium-gpu-scanout.env` (`FRESCOD_SCANOUT=bootfb`).
#     - Cleanly powers off and removes ALL disposable `.raw` disks via
#       `scripts/disposable-vm-cleanup.py` and `STAGE_TAR`.
#
# Usage:
#   sh scripts/installer-coldboot-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN       default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI      default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW          default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   SYSROOT           default: <repo>/sysroot
#   TESSERA_CORE_LIB  default: <repo>/atrium-tessera/core/build-cross-rs
#   TESSERA_KMOD      default: <repo>/scratch/tessera-storage-20261128/tessera_fs.ko
#                     fallback: <repo>/scratch/kernel-9f2eed03a/tessera_fs.ko
#   ATRIUM_KERNEL_TAR default: <repo>/scratch/kernel-9f2eed03a/kernel-atrium-debug-arm64-9f2eed03a.tar.xz
#   VAAHANA_LOCK      default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR      default: <repo>/scratch/conditor-coldboot-gate
#   LLVM_STRIP        default: /opt/homebrew/opt/llvm/bin/llvm-strip
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,63p' "$0"
            exit 0
            ;;
        *)
            printf 'installer-coldboot-vm-check: unknown argument: %s\n' "$1" >&2
            exit 2
            ;;
    esac
    shift
done

ARCH="aarch64"
RUST_TARGET="aarch64-unknown-freebsd"
SYSROOT="${SYSROOT:-$ROOT/sysroot}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
if [ ! -x "$VAAHANA_BIN" ]; then
    VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
fi
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
TESSERA_CORE_LIB="${TESSERA_CORE_LIB:-$ROOT/atrium-tessera/core/build-cross-rs}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/conditor-coldboot-gate}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
if [ ! -x "$LLVM_STRIP" ]; then
    LLVM_STRIP="$(command -v llvm-strip 2>/dev/null || true)"
fi
if [ -z "${TESSERA_KMOD:-}" ]; then
    if [ -f "$ROOT/scratch/tessera-storage-20261128/tessera_fs.ko" ]; then
        TESSERA_KMOD="$ROOT/scratch/tessera-storage-20261128/tessera_fs.ko"
    elif [ -f "$ROOT/scratch/kernel-9f2eed03a/tessera_fs.ko" ]; then
        TESSERA_KMOD="$ROOT/scratch/kernel-9f2eed03a/tessera_fs.ko"
    else
        TESSERA_KMOD=""
    fi
fi
if [ -z "${ATRIUM_KERNEL_TAR:-}" ]; then
    if [ -f "$ROOT/scratch/kernel-9f2eed03a/kernel-atrium-debug-arm64-9f2eed03a.tar.xz" ]; then
        ATRIUM_KERNEL_TAR="$ROOT/scratch/kernel-9f2eed03a/kernel-atrium-debug-arm64-9f2eed03a.tar.xz"
    else
        ATRIUM_KERNEL_TAR=""
    fi
fi

# 20 checks total:
#   1 prereqs + 1 host fixtures & stage tar
#   + 1 Phase 1 conditord start & live/target disk detection
#   + 5 Check Group A: 1280x720 PNGs (live-hardware, live-disk, account, installing, complete)
#   + 4 Check Group B: bootable base-os.tar payload, guided erase install, GPT+fsck, coldboot ESP/root prep + fsck
#   + 1 Phase 1 clean PSCI SYSTEM_OFF poweroff
#   + 3 Phase 2 Autonomous Cold-Boot #1 (Tessera root + installed artifacts, gpu-trial armed->pending + nullfs, poweroff)
#   + 3 Phase 3 Autonomous Cold-Boot #2 (Tessera root remount, gpu-trial pending->reverted + bootfb fallback, poweroff)
#   + 1 disposable-vm-cleanup.py verification
gate_begin installer-coldboot-vm-check 20

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -n "$LLVM_STRIP" ] && [ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] \
    || gate_abort "scripts/disposable-vm-cleanup.py missing"
[ -f "$ROOT/fonts/phosphor/Phosphor.ttf" ] \
    || gate_abort "fonts/phosphor/Phosphor.ttf missing"
[ -f "$ROOT/atrium-oobe/etc/rc.d/atrium-gpu-trial" ] \
    || gate_abort "atrium-oobe/etc/rc.d/atrium-gpu-trial missing"
command -v python3 >/dev/null 2>&1 || gate_abort "python3 missing"
if [ "$SKIP_BUILD" -eq 0 ]; then
    [ -f "$TESSERA_CORE_LIB/libtessera_core.a" ] \
        || gate_abort "TESSERA_CORE_LIB/libtessera_core.a missing: $TESSERA_CORE_LIB"
fi
ok "prerequisites ($ARCH, vaahana, uefi, base.raw, sysroot, llvm-strip, fonts, rc.d)"

mkdir -p "$EVIDENCE_DIR"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/conditor" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin conditord --bin atrium-install --bin atrium-install-tui) \
        || gate_abort "cross-build conditor workspace ($RUST_TARGET)"
    (cd "$ROOT/atrium-oobe" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin atrium-oobe) \
        || gate_abort "cross-build atrium-oobe ($RUST_TARGET)"
    (cd "$ROOT/frescod" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin frescod) \
        || gate_abort "cross-build frescod ($RUST_TARGET)"
    (cd "$ROOT/atrium-tessera/rs" && TESSERA_CORE_LIB="$TESSERA_CORE_LIB" \
        cargo build --offline --release --target "$RUST_TARGET" \
        -p tessera-tools --bin mkfs-tessera --bin tessera-fsck) \
        || gate_abort "cross-build mkfs-tessera & tessera-fsck ($RUST_TARGET)"
fi

CONDITORD_BIN="$ROOT/conditor/target/$RUST_TARGET/release/conditord"
INSTALL_GUI_BIN="$ROOT/conditor/target/$RUST_TARGET/release/atrium-install"
INSTALL_TUI_BIN="$ROOT/conditor/target/$RUST_TARGET/release/atrium-install-tui"
OOBE_BIN="$ROOT/atrium-oobe/target/$RUST_TARGET/release/atrium-oobe"
FRESCOD_BIN="$ROOT/frescod/target/$RUST_TARGET/release/frescod"
MKFS_TESSERA_BIN="$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera"
TESSERA_FSCK_BIN="$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck"

for req_bin in \
    "$CONDITORD_BIN" \
    "$INSTALL_GUI_BIN" \
    "$INSTALL_TUI_BIN" \
    "$OOBE_BIN" \
    "$FRESCOD_BIN" \
    "$MKFS_TESSERA_BIN" \
    "$TESSERA_FSCK_BIN"
do
    [ -f "$req_bin" ] || gate_abort "missing cross-built binary: $req_bin (run without --skip-build)"
done

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="conditor-coldboot-root-${RUN_ID}.raw"
TARGET_RAW_NAME="conditor-coldboot-target-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/conditor-coldboot-stage-${RUN_ID}.tar"
RESULTS_FILE="$EVIDENCE_DIR/installer-coldboot-results.tsv"
rm -f "$RESULTS_FILE"

# Belt-and-suspenders shell EXIT trap guaranteeing disposable disk cleanup via
# scripts/disposable-vm-cleanup.py even on signal / abnormal termination.
cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" \
        "$RUN_RAW_NAME" "$TARGET_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - \
    "$ROOT" \
    "$VAAHANA_BIN" \
    "$VAAHANA_UEFI" \
    "$BASE_RAW" \
    "$VAAHANA_LOCK" \
    "$EVIDENCE_DIR" \
    "$LLVM_STRIP" \
    "$VM_DIR" \
    "$RUN_RAW_NAME" \
    "$TARGET_RAW_NAME" \
    "$STAGE_TAR" \
    "$CONDITORD_BIN" \
    "$INSTALL_GUI_BIN" \
    "$INSTALL_TUI_BIN" \
    "$OOBE_BIN" \
    "$FRESCOD_BIN" \
    "$MKFS_TESSERA_BIN" \
    "$TESSERA_FSCK_BIN" \
    "$RESULTS_FILE" \
    "$TESSERA_KMOD" \
    "$ATRIUM_KERNEL_TAR" <<'PY' || py_rc=$?
import base64
import fcntl
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import zlib

(
    ROOT,
    VAAHANA,
    UEFI,
    BASE_RAW,
    LOCK_PATH,
    EVIDENCE_DIR,
    LLVM_STRIP,
    VM_DIR,
    RUN_RAW_NAME,
    TARGET_RAW_NAME,
    STAGE_TAR,
    CONDITORD_BIN,
    INSTALL_GUI_BIN,
    INSTALL_TUI_BIN,
    OOBE_BIN,
    FRESCOD_BIN,
    MKFS_TESSERA_BIN,
    TESSERA_FSCK_BIN,
    RESULTS_FILE,
    TESSERA_KMOD,
    ATRIUM_KERNEL_TAR,
) = sys.argv[1:22]

RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
TARGET_RAW = os.path.join(VM_DIR, TARGET_RAW_NAME)
PHASE1_SERIAL_LOG = os.path.join(EVIDENCE_DIR, "phase1-live-serial.log")
PHASE2_SERIAL_LOG = os.path.join(EVIDENCE_DIR, "phase2-coldboot1-serial.log")
PHASE3_SERIAL_LOG = os.path.join(EVIDENCE_DIR, "phase3-coldboot2-serial.log")

GIB = 1024 * 1024 * 1024
MIB = 1024 * 1024
DISK_SIZE_BYTES = 6 * GIB  # >= 512 MiB ESP + >= 4 GiB MIN_ROOT_BYTES + headroom
ROOT_PROMPT_RX = rb"(?:root@[^\r\n]*#|\r?\n# )"


def check_png_1280x720_non_blank(png_bytes, out_path):
    if len(png_bytes) < 33 or png_bytes[:8] != b"\x89PNG\r\n\x1a\n" or png_bytes[12:16] != b"IHDR":
        return False, f"invalid PNG header ({len(png_bytes)} B)"
    pw, ph = struct.unpack(">II", png_bytes[16:24])
    bit_depth, color_type = png_bytes[24], png_bytes[25]
    if pw != 1280 or ph != 720 or bit_depth != 8:
        return False, f"expected 1280x720 8-bit PNG, got {pw}x{ph} bpp={bit_depth}"
    idat = bytearray()
    pos = 8
    while pos + 12 <= len(png_bytes):
        clen = struct.unpack(">I", png_bytes[pos : pos + 4])[0]
        ctype = png_bytes[pos + 4 : pos + 8]
        cdata = png_bytes[pos + 8 : pos + 8 + clen]
        if ctype == b"IDAT":
            idat.extend(cdata)
        elif ctype == b"IEND":
            break
        pos += 12 + clen
    raw = zlib.decompress(bytes(idat))
    bpp = {2: 3, 6: 4, 0: 1, 4: 2}.get(color_type, 4)
    stride = 1 + pw * bpp
    if len(raw) < stride * ph:
        return False, f"truncated IDAT ({len(raw)} < {stride * ph})"
    distinct = set()
    step_y = max(1, ph // 64)
    step_x = max(1, pw // 64)
    for y in range(0, ph, step_y):
        row_off = y * stride + 1
        for x in range(0, pw, step_x):
            p = row_off + x * bpp
            distinct.add(raw[p : p + bpp])
            if len(distinct) >= 16:
                return True, f"{pw}x{ph} non-blank (>={len(distinct)} colors, {len(png_bytes)} B) -> {out_path}"
    return False, f"blank/uniform PNG {pw}x{ph} (only {len(distinct)} colors; need >= 16)"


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
                    return bytes(self.buf[start_pos : m.end()]), m.end()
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
        proc.stdin.write(full[i : i + 16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")


def extract_json_block(text, begin_tok, end_tok):
    m = re.search(re.escape(begin_tok) + r"\r?\n(.*?)\r?\n" + re.escape(end_tok), text, re.S)
    if not m:
        return None
    raw = m.group(1).replace("\r", "").strip()
    start = raw.find("{")
    end = raw.rfind("}")
    if start < 0 or end < start:
        return None
    return json.loads(raw[start : end + 1])


def poweroff_vm(proc, timeout_s=180):
    """Send `shutdown -p now` and wait for clean PSCI SYSTEM_OFF exit."""
    try:
        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        return proc.wait(timeout=timeout_s), "PSCI SYSTEM_OFF clean poweroff"
    except Exception as exc:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        return 1, f"poweroff failed: {exc}"


rows = []
active_proc = None

# Stage stripped binaries, unstripped tessera_fs.ko, kernel-atrium.tar.xz,
# atrium-gpu-trial rc.d script, and Phosphor/IBM Plex fonts into STAGE_TAR.
try:
    with tempfile.TemporaryDirectory(prefix="conditor-coldboot-stage-") as td:
        bin_map = [
            ("conditord", CONDITORD_BIN),
            ("atrium-install", INSTALL_GUI_BIN),
            ("atrium-install-tui", INSTALL_TUI_BIN),
            ("atrium-oobe", OOBE_BIN),
            ("frescod", FRESCOD_BIN),
            ("mkfs-tessera", MKFS_TESSERA_BIN),
            ("tessera-fsck", TESSERA_FSCK_BIN),
        ]
        with tarfile.open(STAGE_TAR, "w") as tf:
            for arcname, hostpath in bin_map:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
                os.chmod(dst, 0o755)
                tf.add(dst, arcname=arcname)

            rc_src = os.path.join(ROOT, "atrium-oobe/etc/rc.d/atrium-gpu-trial")
            tf.add(rc_src, arcname="etc/rc.d/atrium-gpu-trial")

            if TESSERA_KMOD and os.path.isfile(TESSERA_KMOD):
                # Do NOT llvm-strip kernel modules (.ko).
                tf.add(TESSERA_KMOD, arcname="tessera_fs.ko")
            if ATRIUM_KERNEL_TAR and os.path.isfile(ATRIUM_KERNEL_TAR):
                tf.add(ATRIUM_KERNEL_TAR, arcname="kernel-atrium.tar.xz")

            phosphor = os.path.join(ROOT, "fonts/phosphor/Phosphor.ttf")
            tf.add(phosphor, arcname="fonts/phosphor/Phosphor.ttf")
            ibm_dir = os.path.join(ROOT, "fonts/ibm-plex")
            if os.path.isdir(ibm_dir):
                for fn in sorted(os.listdir(ibm_dir)):
                    if fn.endswith(".ttf"):
                        tf.add(os.path.join(ibm_dir, fn), arcname=f"fonts/ibm-plex/{fn}")

    sz = os.path.getsize(STAGE_TAR)
    pad = (4096 - (sz % 4096)) % 4096
    if pad:
        with open(STAGE_TAR, "ab") as f:
            f.write(b"\0" * pad)

    # Create disposable 6 GiB sparse blank target.raw.
    with open(TARGET_RAW, "wb") as f:
        f.truncate(DISK_SIZE_BYTES)
    rows.append((
        "host_fixtures_and_stage_tar",
        0,
        f"target=6GiB sparse blank, stage_tar={os.path.getsize(STAGE_TAR)}B",
    ))
except Exception as exc:
    rows.append(("host_fixtures_and_stage_tar", 1, str(exc)))
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    if os.path.exists(TARGET_RAW):
        subprocess.run(
            ["python3", os.path.join(ROOT, "scripts/disposable-vm-cleanup.py"), VM_DIR, TARGET_RAW_NAME],
            check=False,
        )
    raise

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)

    # =========================================================================
    # Phase 1 — Live Installer VM (RUN_RAW + STAGE_TAR + TARGET_RAW)
    # =========================================================================
    phase1_cmd = [
        VAAHANA,
        "run",
        "--kernel",
        UEFI,
        "--mem",
        "4G",
        "--smp",
        "4",
        "--disk",
        RUN_RAW,
        "--disk",
        STAGE_TAR,
        "--disk",
        TARGET_RAW,
    ]

    root_lbl = None
    prep_cb_ok = False
    phase1_poweroff_rc = 1
    phase1_poweroff_note = "not reached"

    with open(PHASE1_SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(phase1_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        active_proc = proc
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(ROOT_PROMPT_RX, 60, start_pos=p)

        GATE_DIR = "/root/conditor-coldboot-gate"
        RUN_DIR = f"{GATE_DIR}/run"
        PAYLOAD_DIR = f"{GATE_DIR}/payload"
        SOCK = "/atrium/sockets/installer/conditord.sock"
        MARKER = "/etc/atrium/live-media.marker"

        # Stage binaries, fonts, tessera tools, _installer account, live marker, and tessera_fs.ko.
        prep_cmd = (
            f"rm -rf {GATE_DIR}; mkdir -m 0700 -p {GATE_DIR} {RUN_DIR} {PAYLOAD_DIR} "
            f"{GATE_DIR}/mnt-target {GATE_DIR}/mnt-esp && "
            f"tar xf /dev/vtbd1 -C {GATE_DIR} && "
            f"mkdir -p /usr/local/bin /etc/atrium /atrium/sockets/installer "
            f"/usr/share/fonts/atrium/phosphor /usr/share/fonts/atrium/ibm-plex /usr/local/share/fonts/ibm-plex && "
            f"cp {GATE_DIR}/mkfs-tessera {GATE_DIR}/tessera-fsck /usr/local/bin/ && "
            f"chmod 0755 /usr/local/bin/mkfs-tessera /usr/local/bin/tessera-fsck && "
            f"cp {GATE_DIR}/fonts/phosphor/Phosphor.ttf /usr/share/fonts/atrium/phosphor/Phosphor.ttf && "
            f"cp {GATE_DIR}/fonts/phosphor/Phosphor.ttf /usr/local/share/fonts/ibm-plex/Phosphor.ttf && "
            f"(cp {GATE_DIR}/fonts/ibm-plex/*.ttf /usr/share/fonts/atrium/ibm-plex/ 2>/dev/null || true) && "
            f"(cp {GATE_DIR}/fonts/ibm-plex/*.ttf /usr/local/share/fonts/ibm-plex/ 2>/dev/null || true) && "
            f"(pw groupshow _installer >/dev/null 2>&1 || pw groupadd _installer) && "
            f"(pw usershow _installer >/dev/null 2>&1 || pw useradd _installer -g _installer -d /nonexistent -s /usr/sbin/nologin) && "
            f"printf 'mode=live-installer\\narch=arm64\\n' > {MARKER} && cp {MARKER} /etc/atrium/live-media && "
            f"(kldstat -q -n tessera_fs || kldload tessera_fs || "
            f"(test -f {GATE_DIR}/tessera_fs.ko && kldload {GATE_DIR}/tessera_fs.ko) || true) && "
            f"tess_ok=0; kldstat -q -n tessera_fs && tess_ok=1; "
            f"if [ ! -f /boot/loader.efi ]; then "
            f"  for cand in /boot/loader_lua.efi /boot/boot1.efi; do "
            f"    if [ -f \"$cand\" ]; then cp \"$cand\" /boot/loader.efi; break; fi; "
            f"  done; "
            f"fi; "
            f"lsha=$(sha256 -q /boot/loader.efi 2>/dev/null || echo MISSING); "
            f"printf '\\nPREP_OK=1 LOADER_SHA=%s TESSERA_LOADED=%s\\n' \"$lsha\" \"$tess_ok\""
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 180)
        with open(os.path.join(EVIDENCE_DIR, "phase1_guest_prep.log"), "w") as lf:
            lf.write(prep_out)
        m_prep = re.search(r"^PREP_OK=1 LOADER_SHA=([0-9a-fA-F]+) TESSERA_LOADED=(\d+)\r?$", prep_out, re.M)
        if not m_prep:
            raise RuntimeError(f"Phase 1 guest preparation failed: {prep_out[-400:]}")
        tessera_loaded = m_prep.group(2) == "1"

        if not tessera_loaded:
            kboot_prep = send_cmd(
                proc,
                reader,
                f"if [ -f {GATE_DIR}/kernel-atrium.tar.xz ]; then "
                f"  rm -rf /boot/kernel.atrium && mkdir -p /boot/kernel.atrium && "
                f"  tar -xJf {GATE_DIR}/kernel-atrium.tar.xz --strip-components=1 -C /boot/kernel.atrium && "
                f"  if [ -f {GATE_DIR}/tessera_fs.ko ]; then cp {GATE_DIR}/tessera_fs.ko /boot/kernel.atrium/tessera_fs.ko; fi && "
                f"  nextboot -k kernel.atrium && printf '\\nNB_OK=1\\n'; "
                f"else printf '\\nNB_NO_TAR=1\\n'; fi",
                "KPREP",
                240,
            )
            with open(os.path.join(EVIDENCE_DIR, "phase1_kernel_prep.log"), "w") as lf:
                lf.write(kboot_prep)
            if not re.search(r"^NB_OK=1\r?$", kboot_prep, re.M):
                raise RuntimeError(
                    f"tessera_fs.ko did not load on base kernel and kernel.atrium prep failed: {kboot_prep[-400:]}"
                )
            p_reb = reader.pos()
            proc.stdin.write(b"shutdown -r now\r")
            proc.stdin.flush()
            _, p2 = reader.wait_for(rb"login:", 300, start_pos=p_reb)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(ROOT_PROMPT_RX, 60, start_pos=p2)
            k2 = send_cmd(
                proc,
                reader,
                "kldstat -q -n tessera_fs || kldload /boot/kernel.atrium/tessera_fs.ko || kldload tessera_fs; "
                "kldstat -q -n tessera_fs && printf '\\nTESSERA_AFTER_REBOOT=1\\n'",
                "KLOAD2",
                120,
            )
            with open(os.path.join(EVIDENCE_DIR, "phase1_kernel_load2.log"), "w") as lf:
                lf.write(k2)
            if not re.search(r"^TESSERA_AFTER_REBOOT=1\r?$", k2, re.M):
                raise RuntimeError(f"tessera_fs.ko still failed after rebooting kernel.atrium: {k2[-400:]}")

        # ── Phase 1 Check 1: Start real conditord + detect live root (blocked) and blank target.raw ──
        start_cmd = (
            f"daemon -f -o {RUN_DIR}/conditord.log {GATE_DIR}/conditord "
            f"--socket {SOCK} --live-marker {MARKER} </dev/null; "
            f"i=0; while [ $i -lt 30 ] && [ ! -S {SOCK} ]; do sleep 1; i=$((i+1)); done; "
            f"if [ ! -S {SOCK} ]; then printf '\\nCONDITORD_OK=0\\n'; cat {RUN_DIR}/conditord.log; else "
            f"  smode=$(stat -f %Lp {SOCK}); sgrp=$(stat -f %Sg {SOCK}); "
            f"  {GATE_DIR}/atrium-install-tui --socket {SOCK} --status > {RUN_DIR}/status.txt 2>&1; "
            f"  src=$?; printf '\\nCONDITORD_OK=1 MODE=%s GRP=%s STATUS_RC=%s\\n' \"$smode\" \"$sgrp\" \"$src\"; "
            f"  cat {RUN_DIR}/status.txt; "
            f"  printf '\\n__DISKS_JSON_BEGIN__\\n'; "
            f"  {GATE_DIR}/atrium-install-tui --socket {SOCK} --list-disks --json; "
            f"  drc=$?; printf '\\n__DISKS_JSON_END__\\nDISKS_JSON_RC=%s\\n' \"$drc\"; "
            f"fi"
        )
        start_out = send_cmd(proc, reader, start_cmd, "CONDITORD", 90)
        with open(os.path.join(EVIDENCE_DIR, "phase1_conditord_start.log"), "w") as lf:
            lf.write(start_out)

        m_cd = re.search(r"^CONDITORD_OK=1 MODE=(\d+) GRP=(\S+) STATUS_RC=0\r?$", start_out, re.M)
        live_dev = None
        target_dev = None
        if m_cd and m_cd.group(1) == "660" and m_cd.group(2) == "_installer":
            try:
                dlist = extract_json_block(start_out, "__DISKS_JSON_BEGIN__", "__DISKS_JSON_END__")
                if isinstance(dlist, dict):
                    for d in dlist.get("disks", []):
                        ident = d.get("identity", {})
                        dev = ident.get("dev_node", "")
                        size_b = int(ident.get("size_bytes", 0))
                        reason = d.get("blocked_reason")
                        tkind = d.get("table_kind")
                        if reason is not None:
                            if reason == "LiveMedia" or (isinstance(reason, dict) and "ActiveMount" in reason):
                                if live_dev is None or dev == "vtbd0":
                                    live_dev = dev
                        elif tkind == "Empty" and size_b == DISK_SIZE_BYTES and target_dev is None:
                            if re.fullmatch(r"[a-z]+[0-9]+", dev):
                                target_dev = dev
            except Exception:
                pass
        cd_ok = bool(m_cd and m_cd.group(1) == "660" and m_cd.group(2) == "_installer" and live_dev and target_dev)
        rows.append((
            "phase1_conditord_start",
            0 if cd_ok else 1,
            f"0660 root:_installer, live={live_dev} (blocked), target={target_dev} (6GiB Empty)"
            if cd_ok
            else f"conditord start or disk discovery failed (live={live_dev}, target={target_dev})",
        ))

        # ── Check Group A (5 checks): Live atrium-install <-> real conditord + remaining wizard steps ──
        screenshots = [
            (
                "shot_live_hardware",
                "live-hardware.png",
                True,
                f"{GATE_DIR}/atrium-install --socket {SOCK} --step 2",
            ),
            (
                "shot_live_disk",
                "live-disk.png",
                True,
                f"{GATE_DIR}/atrium-install --socket {SOCK} --step 3",
            ),
            (
                "shot_installer_account",
                "installer-account.png",
                False,
                f"{GATE_DIR}/atrium-install --demo --step 4",
            ),
            (
                "shot_installer_installing",
                "installer-installing.png",
                False,
                f"{GATE_DIR}/atrium-install --demo --step 6",
            ),
            (
                "shot_installer_complete",
                "installer-complete.png",
                False,
                f"{GATE_DIR}/atrium-install --demo --step 7",
            ),
        ]
        for sidx, (check_name, png_name, is_live, app_cmd) in enumerate(screenshots):
            shot_dir = f"{RUN_DIR}/shot-{sidx}"
            shot_out_host = os.path.join(EVIDENCE_DIR, png_name)
            cap_cmd = (
                f"rm -rf {shot_dir}; mkdir -m 0700 -p {shot_dir} && cd {shot_dir} && "
                f"env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_OUTPUTS=1280x720 "
                f"FRESCOD_HEADLESS_PNG={shot_dir}/screen "
                f"FRESCOD_SOCK={shot_dir}/fresco.sock FRESCOD_WM_SOCK={shot_dir}/wm.sock "
                f"FRESCOD_INPUT_SOCK={shot_dir}/inject.sock "
                f"daemon -f -o {shot_dir}/frescod.log {GATE_DIR}/frescod </dev/null; "
                f"i=0; while [ $i -lt 45 ] && [ ! -S {shot_dir}/fresco.sock ]; do sleep 1; i=$((i+1)); done; "
                f"if [ ! -S {shot_dir}/fresco.sock ]; then printf '\\nSHOT_STATUS=NO_FRESCOD\\n'; cat {shot_dir}/frescod.log; else "
                f"  rm -f {shot_dir}/screen*.png; "
                f"  env HOME={shot_dir} FRESCO_SOCKET={shot_dir}/fresco.sock "
                f"  daemon -f -o {shot_dir}/app.log {app_cmd} </dev/null; "
                f"  i=0; shot=''; "
                f"  while [ $i -lt 30 ]; do "
                f"    shot=$(ls -t {shot_dir}/screen*.png 2>/dev/null | head -1); "
                f"    if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then sleep 2; break; fi; "
                f"    sleep 1; i=$((i+1)); "
                f"  done; "
                f"  alive=0; pgrep -x atrium-install >/dev/null 2>&1 && alive=1; "
                f"  panicked=0; grep -qi 'panicked' {shot_dir}/app.log 2>/dev/null && panicked=1; "
                f"  conn_err=0; grep -qi 'failed to connect' {shot_dir}/app.log 2>/dev/null && conn_err=1; "
                f"  shot=$(ls -t {shot_dir}/screen*.png 2>/dev/null | head -1); "
                f"  printf '\\nSHOT_STATUS=DONE ALIVE=%s PANICKED=%s CONN_ERR=%s SHOT=%s\\n' \"$alive\" \"$panicked\" \"$conn_err\" \"$shot\"; "
                f"  if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then "
                f"    printf '__PNG_BEGIN__\\n'; b64encode \"$shot\" dummy | sed '1d;$d'; printf '__PNG_END__\\n'; "
                f"  fi; "
                f"  pkill -x atrium-install 2>/dev/null || true; sleep 1; "
                f"  pkill -x frescod 2>/dev/null || true; sleep 1; "
                f"  printf '__APP_LOG__\\n'; cat {shot_dir}/app.log 2>/dev/null || true; "
                f"fi"
            )
            cap_out = send_cmd(proc, reader, cap_cmd, f"SHOT{sidx}", 150)
            with open(os.path.join(EVIDENCE_DIR, f"{check_name}.log"), "w") as lf:
                lf.write(cap_out)

            m_st = re.search(
                r"^SHOT_STATUS=DONE ALIVE=(\d+) PANICKED=(\d+) CONN_ERR=(\d+) SHOT=(\S*)\r?$",
                cap_out,
                re.M,
            )
            m_png = re.search(r"__PNG_BEGIN__\r?\n(.*?)\r?\n__PNG_END__", cap_out, re.S)
            shot_ok = False
            shot_note = "no PNG captured"
            if (
                m_st
                and m_st.group(1) == "1"
                and m_st.group(2) == "0"
                and (not is_live or m_st.group(3) == "0")
                and m_png
            ):
                try:
                    raw_b64 = re.sub(r"\s+", "", m_png.group(1))
                    png_bytes = base64.b64decode(raw_b64)
                    with open(shot_out_host, "wb") as pf:
                        pf.write(png_bytes)
                    shot_ok, shot_note = check_png_1280x720_non_blank(png_bytes, shot_out_host)
                    if shot_ok and is_live:
                        shot_note = f"live conditord IPC; {shot_note}"
                except Exception as exc:
                    shot_note = f"PNG decode/verify error: {exc}"
            elif m_st:
                shot_note = f"app status: {m_st.group(0)}"
            rows.append((check_name, 0 if shot_ok else 1, shot_note))

        # ── Check Group B (4 checks): Full Bootable Base OS Payload + Guided Erase Install + Cold-Boot Prep ──
        payload_cmd = (
            f"umask 022 && rm -rf {RUN_DIR}/ptree {PAYLOAD_DIR}/base-os.tar {PAYLOAD_DIR}/MANIFEST.sha256 && "
            f"ksrc=$(dirname \"$(sysctl -n kern.bootfile)\") && "
            f"if [ ! -f \"$ksrc/kernel\" ]; then "
            f"  if [ -f /boot/kernel.atrium/kernel ]; then ksrc=/boot/kernel.atrium; else ksrc=/boot/kernel; fi; "
            f"fi && "
            f"mkdir -m 0755 -p {RUN_DIR}/ptree/boot/kernel {RUN_DIR}/ptree/dev {RUN_DIR}/ptree/mnt "
            f"{RUN_DIR}/ptree/media {RUN_DIR}/ptree/proc {RUN_DIR}/ptree/etc/atrium "
            f"{RUN_DIR}/ptree/etc/rc.d {RUN_DIR}/ptree/usr/local/bin {RUN_DIR}/ptree/var && "
            f"mkdir -m 0700 -p {RUN_DIR}/ptree/root && "
            f"mkdir -m 1777 -p {RUN_DIR}/ptree/tmp && "
            f"(for dot in .profile .shrc .cshrc .login; do "
            f"  if [ -f \"/root/$dot\" ]; then cp \"/root/$dot\" \"{RUN_DIR}/ptree/root/$dot\"; fi; "
            f"done) && "
            f"(if [ -f /etc/mtree/BSD.var.dist ]; then "
            f"  mtree -deU -f /etc/mtree/BSD.var.dist -p {RUN_DIR}/ptree/var >/dev/null 2>&1 || true; "
            f"fi) && "
            f"mkdir -m 0755 -p {RUN_DIR}/ptree/var/db/atrium {RUN_DIR}/ptree/var/empty "
            f"{RUN_DIR}/ptree/var/log {RUN_DIR}/ptree/var/run {RUN_DIR}/ptree/var/at "
            f"{RUN_DIR}/ptree/var/backups {RUN_DIR}/ptree/var/cache {RUN_DIR}/ptree/var/crash "
            f"{RUN_DIR}/ptree/var/cron {RUN_DIR}/ptree/var/mail {RUN_DIR}/ptree/var/preserve "
            f"{RUN_DIR}/ptree/var/rwho {RUN_DIR}/ptree/var/spool {RUN_DIR}/ptree/var/yp && "
            f"mkdir -m 1777 -p {RUN_DIR}/ptree/var/tmp && "
            f"cp \"$ksrc/kernel\" {RUN_DIR}/ptree/boot/kernel/kernel && "
            f"(cp \"$ksrc/\"*.ko {RUN_DIR}/ptree/boot/kernel/ 2>/dev/null || true) && "
            f"(if [ ! -f {RUN_DIR}/ptree/boot/kernel/tessera_fs.ko ] && [ -f {GATE_DIR}/tessera_fs.ko ]; then "
            f"  cp {GATE_DIR}/tessera_fs.ko {RUN_DIR}/ptree/boot/kernel/tessera_fs.ko; "
            f"fi) && "
            f"test -f {RUN_DIR}/ptree/boot/kernel/kernel && "
            f"test -f {RUN_DIR}/ptree/boot/kernel/tessera_fs.ko && "
            f"test -f {RUN_DIR}/ptree/boot/kernel/nullfs.ko && "
            f"test -f {RUN_DIR}/ptree/boot/kernel/msdosfs.ko && "
            f"cp -a /boot/lua {RUN_DIR}/ptree/boot/lua && "
            f"cp -a /boot/defaults {RUN_DIR}/ptree/boot/defaults && "
            f"(test ! -f /boot/device.hints || cp -a /boot/device.hints {RUN_DIR}/ptree/boot/device.hints) && "
            f"cp {GATE_DIR}/etc/rc.d/atrium-gpu-trial {RUN_DIR}/ptree/etc/rc.d/atrium-gpu-trial && "
            f"chmod 0755 {RUN_DIR}/ptree/etc/rc.d/atrium-gpu-trial && "
            f"cp {GATE_DIR}/atrium-oobe {RUN_DIR}/ptree/usr/local/bin/atrium-oobe && "
            f"chmod 0755 {RUN_DIR}/ptree/usr/local/bin/atrium-oobe && "
            f"cp {GATE_DIR}/tessera-fsck {RUN_DIR}/ptree/usr/local/bin/tessera-fsck && "
            f"chmod 0755 {RUN_DIR}/ptree/usr/local/bin/tessera-fsck && "
            f"printf 'conditor-coldboot-gate-v1\\n' > {RUN_DIR}/ptree/etc/atrium/release-marker && "
            f"tar --no-fflags --no-acls --no-xattrs -cf {PAYLOAD_DIR}/base-os.tar "
            f"--exclude 'etc/atrium/live-media*' "
            f"--exclude 'usr/lib/debug' "
            f"--exclude 'usr/tests' "
            f"--exclude 'usr/src' "
            f"--exclude 'usr/obj' "
            f"--exclude 'usr/include' "
            f"--exclude 'usr/share/doc' "
            f"--exclude 'usr/share/man' "
            f"--exclude 'usr/share/examples' "
            f"-C / bin sbin lib libexec rescue etc usr/bin usr/sbin usr/lib usr/libexec usr/share "
            f"-C {RUN_DIR}/ptree boot dev etc mnt media proc root tmp usr var && "
            f"psha=$(sha256 -q {PAYLOAD_DIR}/base-os.tar) && "
            f"psz=$(stat -f %z {PAYLOAD_DIR}/base-os.tar) && "
            f"printf '%s  base-os.tar\\n' \"$psha\" > {PAYLOAD_DIR}/MANIFEST.sha256 && "
            f"rm -rf {RUN_DIR}/ptree && "
            f"printf '\\nPAYLOAD_OK=1 KSRC=%s SIZE=%s SHA=%s\\n' \"$ksrc\" \"$psz\" \"$psha\""
        )
        payload_out = send_cmd(proc, reader, payload_cmd, "PAYLOAD", 300)
        with open(os.path.join(EVIDENCE_DIR, "phase1_base_os_payload.log"), "w") as lf:
            lf.write(payload_out)
        m_pay = re.search(
            r"^PAYLOAD_OK=1 KSRC=(\S+) SIZE=(\d+) SHA=([0-9a-fA-F]{64})\r?$",
            payload_out,
            re.M,
        )
        ksrc = None
        payload_ok = False
        if m_pay and re.fullmatch(r"/boot/[a-zA-Z0-9._-]+", m_pay.group(1)) and int(m_pay.group(2)) > 10 * MIB:
            ksrc = m_pay.group(1)
            payload_ok = True
        rows.append((
            "phase1_base_os_payload",
            0 if payload_ok else 1,
            f"ksrc={ksrc}, size={int(m_pay.group(2)) // MIB}MiB, sha256={m_pay.group(3)[:16]}"
            if payload_ok
            else f"bootable base-os.tar build failed: {payload_out[-250:]}",
        ))

        if target_dev and payload_ok and cd_ok:
            guided_plan = json.dumps({
                "target_disk": target_dev,
                "strategy": {"mode": "guided-uefi"},
                "username": "atrium",
                "full_name": "Atrium Coldboot",
                "hostname": "atrium-coldboot",
                "timezone": "UTC",
                "keymap": "us",
                "enable_gpu_trial": True,
                "payload_source": PAYLOAD_DIR,
                "confirmation_phrase": f"ERASE {target_dev}",
            })
            guided_b64 = base64.b64encode(guided_plan.encode()).decode()
            guided_cmd = (
                f"printf '%s' '{guided_b64}' | b64decode -r > {RUN_DIR}/plan-guided.json && "
                f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --unattended {RUN_DIR}/plan-guided.json "
                f"> {RUN_DIR}/guided-install.log 2>&1; "
                f"grc=$?; printf '\\nGUIDED_RC=%s\\n' \"$grc\"; cat {RUN_DIR}/guided-install.log"
            )
            guided_out = send_cmd(proc, reader, guided_cmd, "GUIDED", 660)
            with open(os.path.join(EVIDENCE_DIR, "phase1_guided_install.log"), "w") as lf:
                lf.write(guided_out)
            m_gd = re.search(r"^GUIDED_RC=(\d+)\r?$", guided_out, re.M)
            gd_ok = bool(m_gd and m_gd.group(1) == "0" and "100%" in guided_out)
            rows.append((
                "phase1_guided_erase_install",
                0 if gd_ok else 1,
                f"target={target_dev} rc={m_gd.group(1) if m_gd else '?'} (full base-os.tar)",
            ))

            fsck_cmd = (
                f"gpart show -l {target_dev}; "
                f"esp_bytes=$(diskinfo /dev/{target_dev}p1 | awk '{{print $3}}'); "
                f"lbl=$(gpart list {target_dev} | awk '/label:/ {{print $2}}' | grep -E '^atrium-[0-9a-f]{{8}}$' | head -1); "
                f"/usr/local/bin/tessera-fsck /dev/{target_dev}p2 > {RUN_DIR}/fsck-target.log 2>&1; "
                f"frc=$?; cat {RUN_DIR}/fsck-target.log; "
                f"printf '\\nGPT_ESP_BYTES=%s ROOT_LBL=%s FSCK_RC=%s\\n' \"$esp_bytes\" \"$lbl\" \"$frc\""
            )
            fsck_out = send_cmd(proc, reader, fsck_cmd, "GUIDEDFSCK", 180)
            with open(os.path.join(EVIDENCE_DIR, "phase1_gpt_fsck.log"), "w") as lf:
                lf.write(fsck_out)
            m_fs = re.search(r"^GPT_ESP_BYTES=(\d+) ROOT_LBL=(\S+) FSCK_RC=(\d+)\r?$", fsck_out, re.M)
            fs_ok = bool(
                m_fs
                and int(m_fs.group(1)) >= 512 * MIB
                and re.fullmatch(r"atrium-[0-9a-f]{8}", m_fs.group(2))
                and m_fs.group(3) == "0"
            )
            if fs_ok:
                root_lbl = m_fs.group(2)
            rows.append((
                "phase1_gpt_and_fsck",
                0 if fs_ok else 1,
                m_fs.group(0) if m_fs else "GPT/fsck verification failed",
            ))

            # Stop conditord before preparing target.raw partitions for cold-boot.
            send_cmd(proc, reader, "pkill -x conditord 2>/dev/null || true", "STOPCD", 15)

            if gd_ok and fs_ok and root_lbl:
                cb_prep_cmd = (
                    f"esp_ok=0; root_ok=0; "
                    f"if mount -t msdosfs /dev/{target_dev}p1 {GATE_DIR}/mnt-esp; then "
                    f"  if test -f {GATE_DIR}/mnt-esp/EFI/BOOT/BOOTAA64.EFI && "
                    f"     mkdir -p {GATE_DIR}/mnt-esp/efi/freebsd {GATE_DIR}/mnt-esp/boot/kernel && "
                    f"     cp -R /boot/lua {GATE_DIR}/mnt-esp/boot/lua && "
                    f"     cp -R /boot/defaults {GATE_DIR}/mnt-esp/boot/defaults && "
                    f"     (test ! -f /boot/device.hints || cp /boot/device.hints {GATE_DIR}/mnt-esp/boot/device.hints) && "
                    f"     cp {ksrc}/kernel {GATE_DIR}/mnt-esp/boot/kernel/kernel && "
                    f"     (if [ -f {ksrc}/tessera_fs.ko ]; then cp {ksrc}/tessera_fs.ko {GATE_DIR}/mnt-esp/boot/kernel/tessera_fs.ko; "
                    f"      else cp {GATE_DIR}/tessera_fs.ko {GATE_DIR}/mnt-esp/boot/kernel/tessera_fs.ko; fi) && "
                    f"     cp {ksrc}/msdosfs.ko {GATE_DIR}/mnt-esp/boot/kernel/msdosfs.ko && "
                    f"     cp {ksrc}/nullfs.ko {GATE_DIR}/mnt-esp/boot/kernel/nullfs.ko && "
                    f"     (cp {ksrc}/virtio*.ko {GATE_DIR}/mnt-esp/boot/kernel/ 2>/dev/null || true) && "
                    f"     /usr/sbin/kldxref {GATE_DIR}/mnt-esp/boot/kernel && "
                    f"     printf 'currdev=\"disk0p1:\"\\n' > {GATE_DIR}/mnt-esp/efi/freebsd/loader.env && "
                    f"     printf 'autoboot_delay=\"2\"\\ntessera_fs_load=\"YES\"\\nvfs.root.mountfrom=\"tessera:/dev/gpt/{root_lbl}\"\\nvfs.root.mountfrom.options=\"rw\"\\n' "
                    f"       > {GATE_DIR}/mnt-esp/boot/loader.conf; then "
                    f"    esp_ok=1; "
                    f"  fi; "
                    f"  umount {GATE_DIR}/mnt-esp || esp_ok=0; "
                    f"fi; "
                    f"if mount -t tessera /dev/{target_dev}p2 {GATE_DIR}/mnt-target; then "
                    f"  fstab_ok=0; grep -Eq '^/dev/gpt/{root_lbl}[[:space:]]+/[[:space:]]+tessera[[:space:]]+rw[[:space:]]+0[[:space:]]+0$' {GATE_DIR}/mnt-target/etc/fstab && fstab_ok=1; "
                    f"  fstab_swap=$(grep -Ev '^#' {GATE_DIR}/mnt-target/etc/fstab | grep -cw 'swap' || true); "
                    f"  rc_dump=$(grep -c '^dumpdev=\"NO\"$' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                    f"  rc_zram=$(grep -c '^atrium_zram_enable=\"YES\"$' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                    f"  rc_gpu=$(grep -c '^atrium_gpu_trial_enable=\"YES\"$' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                    f"  rm -f {GATE_DIR}/mnt-target/etc/rc.conf.local {GATE_DIR}/mnt-target/etc/rc.conf.d/* 2>/dev/null || true; "
                    f"  printf 'atrium_gpu_trial_bin=\"/usr/local/bin/atrium-oobe\"\\n"
                    f"fsck_y_enable=\"NO\"\\nbackground_fsck=\"NO\"\\ngrowfs_enable=\"NO\"\\n"
                    f"sendmail_enable=\"NONE\"\\nsendmail_submit_enable=\"NO\"\\n"
                    f"sendmail_outbound_enable=\"NO\"\\nsendmail_msp_queue_enable=\"NO\"\\n"
                    f"cron_enable=\"NO\"\\n' >> {GATE_DIR}/mnt-target/etc/rc.conf && "
                    f"  (umask 077 && mkdir -m 0755 -p {GATE_DIR}/mnt-target/var/db/atrium && "
                    f"   printf 'schema = 1\\nstate = \"armed\"\\ndriver = \"nullfs\"\\n' "
                    f"     > {GATE_DIR}/mnt-target/var/db/atrium/gpu-trial.state && "
                    f"   chmod 0600 {GATE_DIR}/mnt-target/var/db/atrium/gpu-trial.state) && "
                    f"  live_abs=$(test ! -e {GATE_DIR}/mnt-target/etc/atrium/live-media.marker && echo 1 || echo 0); "
                    f"  nullfs_ok=$(test -f {GATE_DIR}/mnt-target/boot/kernel/nullfs.ko && echo 1 || echo 0); "
                    f"  rcd_ok=$(test -x {GATE_DIR}/mnt-target/etc/rc.d/atrium-gpu-trial && echo 1 || echo 0); "
                    f"  oobe_ok=$(test -x {GATE_DIR}/mnt-target/usr/local/bin/atrium-oobe && echo 1 || echo 0); "
                    f"  gs_mode=$(stat -f %Lp {GATE_DIR}/mnt-target/var/db/atrium/gpu-trial.state 2>/dev/null || echo 0); "
                    f"  if [ \"$fstab_ok\" = 1 ] && [ \"$fstab_swap\" = 0 ] && [ \"$rc_dump\" = 1 ] && "
                    f"     [ \"$rc_zram\" = 1 ] && [ \"$rc_gpu\" = 1 ] && [ \"$live_abs\" = 1 ] && "
                    f"     [ \"$nullfs_ok\" = 1 ] && [ \"$rcd_ok\" = 1 ] && [ \"$oobe_ok\" = 1 ] && "
                    f"     [ \"$gs_mode\" = 600 ]; then root_ok=1; fi; "
                    f"  printf '\\nCB_PREP_DIAG fstab=%s swap=%s dump=%s zram=%s gpu=%s live_abs=%s nullfs=%s rcd=%s oobe=%s gs_mode=%s\\n' "
                    f"    \"$fstab_ok\" \"$fstab_swap\" \"$rc_dump\" \"$rc_zram\" \"$rc_gpu\" \"$live_abs\" \"$nullfs_ok\" \"$rcd_ok\" \"$oobe_ok\" \"$gs_mode\"; "
                    f"  sync; umount {GATE_DIR}/mnt-target || root_ok=0; "
                    f"fi; "
                    f"/usr/local/bin/tessera-fsck /dev/{target_dev}p2 > {RUN_DIR}/fsck-final.log 2>&1; "
                    f"ffrc=$?; cat {RUN_DIR}/fsck-final.log; "
                    f"printf '\\nCB_PREP ESP=%s ROOT=%s FINAL_FSCK_RC=%s\\n' \"$esp_ok\" \"$root_ok\" \"$ffrc\""
                )
                cb_prep_out = send_cmd(proc, reader, cb_prep_cmd, "CBPREP", 180)
                with open(os.path.join(EVIDENCE_DIR, "phase1_coldboot_prep.log"), "w") as lf:
                    lf.write(cb_prep_out)
                m_cbp = re.search(r"^CB_PREP ESP=(\d+) ROOT=(\d+) FINAL_FSCK_RC=(\d+)\r?$", cb_prep_out, re.M)
                prep_cb_ok = bool(
                    m_cbp and m_cbp.group(1) == "1" and m_cbp.group(2) == "1" and m_cbp.group(3) == "0"
                )
                rows.append((
                    "phase1_coldboot_prep_and_fsck",
                    0 if prep_cb_ok else 1,
                    m_cbp.group(0) if m_cbp else f"coldboot prep failed: {cb_prep_out[-250:]}",
                ))
            else:
                rows.append((
                    "phase1_coldboot_prep_and_fsck",
                    1,
                    "skipped because guided erase install or GPT/fsck failed",
                ))
        else:
            send_cmd(proc, reader, "pkill -x conditord 2>/dev/null || true", "STOPCD", 15)
            for lbl in (
                "phase1_guided_erase_install",
                "phase1_gpt_and_fsck",
                "phase1_coldboot_prep_and_fsck",
            ):
                rows.append((lbl, 1, "skipped because conditord, target disk, or base-os.tar payload failed"))

        # Clean PSCI SYSTEM_OFF poweroff of Phase 1 Live Installer VM.
        phase1_poweroff_rc, phase1_poweroff_note = poweroff_vm(proc, timeout_s=180)
        active_proc = None

    rows.append(("phase1_poweroff", 0 if phase1_poweroff_rc == 0 else 1, phase1_poweroff_note))

    # =========================================================================
    # Phase 2 — Autonomous Cold-Boot #1 (--disk TARGET_RAW ONLY)
    # =========================================================================
    cb1_root_row = None
    cb1_gpu_row = None
    cb1_po_row = None
    cb1_ok = False
    phase2_poweroff_rc = 1

    if prep_cb_ok and phase1_poweroff_rc == 0 and root_lbl:
        phase2_cmd = [
            VAAHANA,
            "run",
            "--kernel",
            UEFI,
            "--mem",
            "4G",
            "--smp",
            "4",
            "--disk",
            TARGET_RAW,
        ]
        try:
            with open(PHASE2_SERIAL_LOG, "wb") as logf:
                proc2 = subprocess.Popen(
                    phase2_cmd,
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                )
                active_proc = proc2
                reader2 = SerialReader(proc2, logf)
                _, p = reader2.wait_for(rb"login:", 300)
                proc2.stdin.write(b"root\r")
                proc2.stdin.flush()
                reader2.wait_for(ROOT_PROMPT_RX, 60, start_pos=p)

                cb1_root_cmd = (
                    "rmnt=$(mount | awk '$3 == \"/\" {print}'); "
                    "hw=$(test -f /etc/atrium/hardware.toml && echo 1 || echo 0); "
                    "oobe_m=$(stat -f %Lp /var/db/atrium/oobe-pending.toml 2>/dev/null || echo 0); "
                    "live_abs=$(test ! -e /etc/atrium/live-media.marker && echo 1 || echo 0); "
                    "rel_ok=0; test -f /etc/atrium/release-marker && "
                    "rel_ok=$(grep -c '^conditor-coldboot-gate-v1$' /etc/atrium/release-marker || true); "
                    "printf '\\nCB1_ROOT_MOUNT=%s\\nCB1_ROOT HW=%s OOBE_MODE=%s LIVE_ABSENT=%s REL=%s\\n' "
                    "\"$rmnt\" \"$hw\" \"$oobe_m\" \"$live_abs\" \"$rel_ok\""
                )
                cb1_root_out = send_cmd(proc2, reader2, cb1_root_cmd, "CB1ROOT", 60)
                with open(os.path.join(EVIDENCE_DIR, "phase2_coldboot1_root.log"), "w") as lf:
                    lf.write(cb1_root_out)
                m_rm1 = re.search(r"^CB1_ROOT_MOUNT=(.+)\r?$", cb1_root_out, re.M)
                m_r1 = re.search(
                    r"^CB1_ROOT HW=(\d+) OOBE_MODE=(\d+) LIVE_ABSENT=(\d+) REL=(\d+)\r?$",
                    cb1_root_out,
                    re.M,
                )
                mnt1 = m_rm1.group(1).strip() if m_rm1 else ""
                cb1_root_ok = bool(
                    f"/dev/gpt/{root_lbl}" in mnt1
                    and "on / (tessera" in mnt1
                    and m_r1
                    and m_r1.group(1) == "1"
                    and m_r1.group(2) == "600"
                    and m_r1.group(3) == "1"
                    and m_r1.group(4) == "1"
                )
                cb1_root_row = (
                    "phase2_coldboot1_tessera_root",
                    0 if cb1_root_ok else 1,
                    f"{mnt1}; {m_r1.group(0)}" if (m_rm1 and m_r1) else f"coldboot #1 root check failed: {cb1_root_out[-200:]}",
                )

                cb1_gpu_cmd = (
                    "cat /var/db/atrium/gpu-trial.state 2>/dev/null || true; "
                    "gs_mode=$(stat -f %Lp /var/db/atrium/gpu-trial.state 2>/dev/null || echo 0); "
                    "gs_pend=0; test -f /var/db/atrium/gpu-trial.state && "
                    "gs_pend=$(grep -c '^state = \"pending\"$' /var/db/atrium/gpu-trial.state || true); "
                    "gs_drv=0; test -f /var/db/atrium/gpu-trial.state && "
                    "gs_drv=$(grep -c '^driver = \"nullfs\"$' /var/db/atrium/gpu-trial.state || true); "
                    "nullfs_ld=0; kldstat -q -n nullfs && nullfs_ld=1; "
                    "env_exists=0; test -e /var/run/atrium-gpu-scanout.env && env_exists=1; "
                    "kldstat; "
                    "printf '\\nCB1_GPU MODE=%s PENDING=%s DRV=%s NULLFS=%s ENV_EXISTS=%s\\n' "
                    "\"$gs_mode\" \"$gs_pend\" \"$gs_drv\" \"$nullfs_ld\" \"$env_exists\""
                )
                cb1_gpu_out = send_cmd(proc2, reader2, cb1_gpu_cmd, "CB1GPU", 60)
                with open(os.path.join(EVIDENCE_DIR, "phase2_coldboot1_gpu_trial.log"), "w") as lf:
                    lf.write(cb1_gpu_out)
                m_g1 = re.search(
                    r"^CB1_GPU MODE=(\d+) PENDING=(\d+) DRV=(\d+) NULLFS=(\d+) ENV_EXISTS=(\d+)\r?$",
                    cb1_gpu_out,
                    re.M,
                )
                cb1_gpu_ok = bool(
                    m_g1
                    and m_g1.group(1) == "600"
                    and m_g1.group(2) == "1"
                    and m_g1.group(3) == "1"
                    and m_g1.group(4) == "1"
                    and m_g1.group(5) == "0"
                )
                cb1_gpu_row = (
                    "phase2_coldboot1_gpu_trial_armed_to_pending",
                    0 if cb1_gpu_ok else 1,
                    m_g1.group(0) if m_g1 else f"coldboot #1 gpu-trial check failed: {cb1_gpu_out[-200:]}",
                )
                cb1_ok = cb1_root_ok and cb1_gpu_ok

                # Do NOT call confirm_trial: power off cleanly to trigger automatic rollback on Cold-Boot #2.
                phase2_poweroff_rc, phase2_po_note = poweroff_vm(proc2, timeout_s=180)
                active_proc = None
                cb1_po_row = (
                    "phase2_poweroff",
                    0 if phase2_poweroff_rc == 0 else 1,
                    phase2_po_note,
                )
        except Exception as exc:
            if active_proc is not None and active_proc.poll() is None:
                active_proc.kill()
                active_proc.wait()
            active_proc = None
            err = f"coldboot #1 error: {exc}"
            cb1_root_row = cb1_root_row or ("phase2_coldboot1_tessera_root", 1, err)
            cb1_gpu_row = cb1_gpu_row or ("phase2_coldboot1_gpu_trial_armed_to_pending", 1, err)
            cb1_po_row = cb1_po_row or ("phase2_poweroff", 1, err)
    else:
        skip1 = "skipped because Phase 1 coldboot prep or poweroff failed"
        cb1_root_row = ("phase2_coldboot1_tessera_root", 1, skip1)
        cb1_gpu_row = ("phase2_coldboot1_gpu_trial_armed_to_pending", 1, skip1)
        cb1_po_row = ("phase2_poweroff", 1, skip1)

    rows.extend([cb1_root_row, cb1_gpu_row, cb1_po_row])

    # =========================================================================
    # Phase 3 — Autonomous Cold-Boot #2 (--disk TARGET_RAW ONLY — Auto-Rollback)
    # =========================================================================
    cb2_root_row = None
    cb2_gpu_row = None
    cb2_po_row = None

    if cb1_ok and phase2_poweroff_rc == 0 and root_lbl:
        phase3_cmd = [
            VAAHANA,
            "run",
            "--kernel",
            UEFI,
            "--mem",
            "4G",
            "--smp",
            "4",
            "--disk",
            TARGET_RAW,
        ]
        try:
            with open(PHASE3_SERIAL_LOG, "wb") as logf:
                proc3 = subprocess.Popen(
                    phase3_cmd,
                    stdin=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                )
                active_proc = proc3
                reader3 = SerialReader(proc3, logf)
                _, p = reader3.wait_for(rb"login:", 300)
                proc3.stdin.write(b"root\r")
                proc3.stdin.flush()
                reader3.wait_for(ROOT_PROMPT_RX, 60, start_pos=p)

                cb2_root_cmd = (
                    "rmnt=$(mount | awk '$3 == \"/\" {print}'); "
                    "printf '\\nCB2_ROOT_MOUNT=%s\\n' \"$rmnt\""
                )
                cb2_root_out = send_cmd(proc3, reader3, cb2_root_cmd, "CB2ROOT", 60)
                with open(os.path.join(EVIDENCE_DIR, "phase3_coldboot2_root.log"), "w") as lf:
                    lf.write(cb2_root_out)
                m_rm2 = re.search(r"^CB2_ROOT_MOUNT=(.+)\r?$", cb2_root_out, re.M)
                mnt2 = m_rm2.group(1).strip() if m_rm2 else ""
                cb2_root_ok = bool(f"/dev/gpt/{root_lbl}" in mnt2 and "on / (tessera" in mnt2)
                cb2_root_row = (
                    "phase3_coldboot2_tessera_root",
                    0 if cb2_root_ok else 1,
                    mnt2 if m_rm2 else f"coldboot #2 root check failed: {cb2_root_out[-200:]}",
                )

                cb2_gpu_cmd = (
                    "cat /var/db/atrium/gpu-trial.state 2>/dev/null || true; "
                    "cat /var/run/atrium-gpu-scanout.env 2>/dev/null || true; "
                    "gs_mode=$(stat -f %Lp /var/db/atrium/gpu-trial.state 2>/dev/null || echo 0); "
                    "gs_rev=0; test -f /var/db/atrium/gpu-trial.state && "
                    "gs_rev=$(grep -c '^state = \"reverted\"$' /var/db/atrium/gpu-trial.state || true); "
                    "nullfs_ld=0; kldstat -q -n nullfs && nullfs_ld=1; "
                    "env_exists=0; test -f /var/run/atrium-gpu-scanout.env && env_exists=1; "
                    "env_bootfb=0; test -f /var/run/atrium-gpu-scanout.env && "
                    "env_bootfb=$(grep -c '^FRESCOD_SCANOUT=bootfb$' /var/run/atrium-gpu-scanout.env || true); "
                    "kldstat; "
                    "printf '\\nCB2_GPU MODE=%s REVERTED=%s NULLFS=%s ENV_EXISTS=%s BOOTFB=%s\\n' "
                    "\"$gs_mode\" \"$gs_rev\" \"$nullfs_ld\" \"$env_exists\" \"$env_bootfb\""
                )
                cb2_gpu_out = send_cmd(proc3, reader3, cb2_gpu_cmd, "CB2GPU", 60)
                with open(os.path.join(EVIDENCE_DIR, "phase3_coldboot2_gpu_rollback.log"), "w") as lf:
                    lf.write(cb2_gpu_out)
                m_g2 = re.search(
                    r"^CB2_GPU MODE=(\d+) REVERTED=(\d+) NULLFS=(\d+) ENV_EXISTS=(\d+) BOOTFB=(\d+)\r?$",
                    cb2_gpu_out,
                    re.M,
                )
                cb2_gpu_ok = bool(
                    m_g2
                    and m_g2.group(1) == "600"
                    and m_g2.group(2) == "1"
                    and m_g2.group(3) == "0"
                    and m_g2.group(4) == "1"
                    and m_g2.group(5) == "1"
                )
                cb2_gpu_row = (
                    "phase3_coldboot2_gpu_trial_auto_rollback",
                    0 if cb2_gpu_ok else 1,
                    m_g2.group(0) if m_g2 else f"coldboot #2 rollback check failed: {cb2_gpu_out[-200:]}",
                )

                phase3_poweroff_rc, phase3_po_note = poweroff_vm(proc3, timeout_s=180)
                active_proc = None
                cb2_po_row = (
                    "phase3_poweroff",
                    0 if phase3_poweroff_rc == 0 else 1,
                    phase3_po_note,
                )
        except Exception as exc:
            if active_proc is not None and active_proc.poll() is None:
                active_proc.kill()
                active_proc.wait()
            active_proc = None
            err = f"coldboot #2 error: {exc}"
            cb2_root_row = cb2_root_row or ("phase3_coldboot2_tessera_root", 1, err)
            cb2_gpu_row = cb2_gpu_row or ("phase3_coldboot2_gpu_trial_auto_rollback", 1, err)
            cb2_po_row = cb2_po_row or ("phase3_poweroff", 1, err)
    else:
        skip2 = "skipped because Phase 2 coldboot #1 or poweroff failed"
        cb2_root_row = ("phase3_coldboot2_tessera_root", 1, skip2)
        cb2_gpu_row = ("phase3_coldboot2_gpu_trial_auto_rollback", 1, skip2)
        cb2_po_row = ("phase3_poweroff", 1, skip2)

    rows.extend([cb2_root_row, cb2_gpu_row, cb2_po_row])
finally:
    if active_proc is not None and active_proc.poll() is None:
        active_proc.kill()
        active_proc.wait()
    subprocess.run(
        [
            "python3",
            os.path.join(ROOT, "scripts", "disposable-vm-cleanup.py"),
            VM_DIR,
            RUN_RAW_NAME,
            TARGET_RAW_NAME,
        ],
        check=False,
    )
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = 0 if (
    not os.path.exists(RUN_RAW)
    and not os.path.exists(TARGET_RAW)
    and not os.path.exists(STAGE_TAR)
) else 1

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        safe_summary = re.sub(r"[\t\r\n]+", " ", str(summary)).strip()
        rf.write(f"{name}\t{rc}\t{safe_summary}\n")
    rf.write(
        f"__cleanup__\t{cleanup_ok}\tall disposable .raw disks (root, target) & stage tar removed\n"
    )
PY

[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
