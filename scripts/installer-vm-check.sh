#!/bin/sh
# installer-vm-check.sh: end-to-end FreeBSD 16 arm64 HVF Vaahana VM gate for
# Conditor (Atrium OS Installer & First-Boot OOBE — docs/spec/conditor.md §8,
# AGENTS.md).
#
# Holds `/private/tmp/vaahana-mac-heavy.lock`, clones `base.raw` with `cp -c`,
# creates disposable `target.raw` (6 GiB blank) and `dualboot.raw` (6 GiB GPT
# with mock Windows `\EFI\Microsoft\Boot\bootmgfw.efi` + NTFS partition + free
# space), stages stripped cross-built `aarch64-unknown-freebsd` binaries and
# fonts via a VirtIO stage tar onto guest local disk (never execve off a host
# share), and verifies:
#   1. `conditord` starts on guest (`0660 root:_installer`) and
#      `atrium-install-tui --probe` succeeds (`UEFI`, CPU/RAM/HID/BootFb);
#   2. `atrium-install-tui --list-disks` detects attached blank target disk and
#      dual-boot disk AND hard-blocks the guest's live root disk
#      (`BlockReason::LiveMedia` / `ActiveMount`);
#   3. End-to-end Guided Erase install (`ValidatePlan` -> `ArmInstall` rejects
#      wrong phrase -> accepts `"ERASE <dev>"` -> `ExecuteInstall`) onto blank
#      `target.raw` (GPT >= 512 MiB ESP + Tessera root, `mkfs-tessera`,
#      `MANIFEST.sha256` payload unpack, `0755` `/`, `/etc/fstab` with zero
#      plain disk swap, `/etc/rc.conf` with `dumpdev="NO"` +
#      `atrium_zram_enable="YES"` + `atrium_gpu_trial_enable="YES"`,
#      `/etc/atrium/hardware.toml`, `/var/db/atrium/gpu-trial.state`, offline
#      `tessera-fsck` PASS, atomic `\EFI\atrium\loader.efi` + fallback
#      `\EFI\BOOT\BOOTAA64.EFI`);
#   4. Dual-Boot Preservation install onto `dualboot.raw` free space asserting
#      mock Windows `bootmgfw.efi` SHA-256 and NTFS partition SHA-256 are
#      byte-for-byte identical afterward;
#   5. Safe-Mode `gpu-trial.state` crash-rollback via
#      `atrium-oobe --gpu-boot-decide` (`Armed` -> `ACTION=load_trial` +
#      `Pending` -> simulated crash -> `ACTION=fallback_safe` + `Reverted` ->
#      `ACTION=safe_graphics`);
#   6. Six live 1280x720 graphical screenshots captured via headless `frescod`
#      (`FRESCOD_HEADLESS_PNG`) into `scratch/conditor-vm-gate/`:
#        - installer-welcome.png   (`atrium-install --demo --step 1`)
#        - installer-hardware.png  (`atrium-install --demo --step 2`)
#        - installer-disk.png      (`atrium-install --demo --step 3`)
#        - installer-review.png    (`atrium-install --demo --step 5`)
#        - oobe-gpu-trial.png      (`atrium-oobe --gpu-trial --demo`)
#        - oobe-recovery.png       (`atrium-oobe --first-boot --demo`)
#   7. Clean PSCI SYSTEM_OFF poweroff (`shutdown -p now`) and removal of ALL
#      disposable `.raw` disks via `scripts/disposable-vm-cleanup.py` on EXIT.
#
# Usage:
#   sh scripts/installer-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN   default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI  default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW      default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   SYSROOT       default: <repo>/sysroot
#   VAAHANA_LOCK  default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR  default: <repo>/scratch/conditor-vm-gate
#   LLVM_STRIP    default: /opt/homebrew/opt/llvm/bin/llvm-strip
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
. "$ROOT/scripts/lib/vaahana-env.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,55p' "$0"
            exit 0
            ;;
        *)
            printf 'installer-vm-check: unknown argument: %s\n' "$1" >&2
            exit 2
            ;;
    esac
    shift
done

ARCH="aarch64"
RUST_TARGET="aarch64-unknown-freebsd"
SYSROOT="${SYSROOT:-$ROOT/sysroot}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}"
VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi.fd)}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/conditor-vm-gate}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
if [ ! -x "$LLVM_STRIP" ]; then
    LLVM_STRIP="$(command -v llvm-strip || true)"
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

# 24 checks total:
#   1 prereqs + 1 host dualboot/target fixtures & stage tar
#   + 2 conditord start & --probe
#   + 2 --list-disks & live-root hard-block
#   + 5 Guided Erase install (wrong phrase rejected, execute, GPT+fsck, root contents, atomic ESP)
#   + 3 Dual-Boot Preservation (pre-snapshot, dual-boot install, bit-for-bit Windows ESP+NTFS preserved)
#   + 2 Safe-Mode gpu-trial.state crash-rollback (Armed->Pending, Pending->Reverted+fallback_safe)
#   + 6 Live 1280x720 frescod PNG screenshots (welcome, hardware, disk, review, oobe-gpu-trial, oobe-recovery)
#   + 1 PSCI SYSTEM_OFF poweroff + 1 disposable-vm-cleanup.py verification
gate_begin installer-vm-check 24

[ -x "$VAAHANA_BIN" ] || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -n "$LLVM_STRIP" ] && [ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] || gate_abort "scripts/disposable-vm-cleanup.py missing"
[ -f "$ROOT/fonts/phosphor/Phosphor.ttf" ] || gate_abort "fonts/phosphor/Phosphor.ttf missing"
[ -f "$ROOT/atrium-oobe/etc/rc.d/atrium-gpu-trial" ] \
    || gate_abort "atrium-oobe/etc/rc.d/atrium-gpu-trial missing"
command -v mformat >/dev/null 2>&1 && command -v mmd >/dev/null 2>&1 && command -v mcopy >/dev/null 2>&1 \
    || gate_abort "mtools (mformat/mmd/mcopy) required on host to synthesize FAT32 dual-boot ESP fixture"
ok "prerequisites ($ARCH, vaahana, uefi, base.raw, sysroot, llvm-strip, mtools, fonts, rc.d)"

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
    (cd "$ROOT/tactus" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin tactusd) \
        || gate_abort "cross-build tactusd ($RUST_TARGET)"
    (cd "$ROOT/atrium-tessera/rs" && cargo build --offline --release --target "$RUST_TARGET" \
        -p tessera-tools --bin mkfs-tessera --bin tessera-fsck) \
        || gate_abort "cross-build mkfs-tessera & tessera-fsck ($RUST_TARGET)"
fi

CONDITORD_BIN="$ROOT/conditor/target/$RUST_TARGET/release/conditord"
INSTALL_GUI_BIN="$ROOT/conditor/target/$RUST_TARGET/release/atrium-install"
INSTALL_TUI_BIN="$ROOT/conditor/target/$RUST_TARGET/release/atrium-install-tui"
OOBE_BIN="$ROOT/atrium-oobe/target/$RUST_TARGET/release/atrium-oobe"
FRESCOD_BIN="$ROOT/frescod/target/$RUST_TARGET/release/frescod"
TACTUSD_BIN="$ROOT/tactus/target/$RUST_TARGET/release/tactusd"
MKFS_TESSERA_BIN="$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera"
TESSERA_FSCK_BIN="$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck"

for req_bin in \
    "$CONDITORD_BIN" \
    "$INSTALL_GUI_BIN" \
    "$INSTALL_TUI_BIN" \
    "$OOBE_BIN" \
    "$FRESCOD_BIN" \
    "$TACTUSD_BIN" \
    "$MKFS_TESSERA_BIN" \
    "$TESSERA_FSCK_BIN"
do
    [ -f "$req_bin" ] || gate_abort "missing cross-built binary: $req_bin (run without --skip-build)"
done

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="conditor-gate-root-arm64-${RUN_ID}.raw"
TARGET_RAW_NAME="conditor-gate-target-arm64-${RUN_ID}.raw"
DUALBOOT_RAW_NAME="conditor-gate-dualboot-arm64-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/conditor-gate-stage-arm64-${RUN_ID}.tar"
RESULTS_FILE="$EVIDENCE_DIR/installer-gate-results.tsv"
rm -f "$RESULTS_FILE"

# Belt-and-suspenders shell EXIT trap guaranteeing disposable disk cleanup via
# scripts/disposable-vm-cleanup.py even on signal / abnormal termination.
cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" \
        "$RUN_RAW_NAME" "$TARGET_RAW_NAME" "$DUALBOOT_RAW_NAME" >/dev/null 2>&1 || true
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
    "$DUALBOOT_RAW_NAME" \
    "$STAGE_TAR" \
    "$CONDITORD_BIN" \
    "$INSTALL_GUI_BIN" \
    "$INSTALL_TUI_BIN" \
    "$OOBE_BIN" \
    "$FRESCOD_BIN" \
    "$TACTUSD_BIN" \
    "$MKFS_TESSERA_BIN" \
    "$TESSERA_FSCK_BIN" \
    "$RESULTS_FILE" \
    "$TESSERA_KMOD" \
    "$ATRIUM_KERNEL_TAR" <<'PY' || py_rc=$?
import base64
import fcntl
import hashlib
import io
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
import uuid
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
    DUALBOOT_RAW_NAME,
    STAGE_TAR,
    CONDITORD_BIN,
    INSTALL_GUI_BIN,
    INSTALL_TUI_BIN,
    OOBE_BIN,
    FRESCOD_BIN,
    TACTUSD_BIN,
    MKFS_TESSERA_BIN,
    TESSERA_FSCK_BIN,
    RESULTS_FILE,
    TESSERA_KMOD,
    ATRIUM_KERNEL_TAR,
) = sys.argv[1:24]

RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
TARGET_RAW = os.path.join(VM_DIR, TARGET_RAW_NAME)
DUALBOOT_RAW = os.path.join(VM_DIR, DUALBOOT_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "conditor-vm-serial.log")

GIB = 1024 * 1024 * 1024
MIB = 1024 * 1024
SECTOR = 512
DISK_SIZE_BYTES = 6 * GIB  # >= 512 MiB ESP + >= 4 GiB MIN_ROOT_BYTES + headroom


def build_dualboot_fixture(out_path):
    """Build a 6 GiB sparse GPT raw image with:
      p1: 128 MiB FAT32 ESP containing \\EFI\\Microsoft\\Boot\\bootmgfw.efi
      p2: 128 MiB ms-basic-data NTFS partition (NTFS boot sector + deterministic data)
      free space: ~5.74 GiB 1 MiB aligned unallocated tail for Atrium dual-boot
    Returns (bootmgfw_sha256, ntfs_part_sha256).
    """
    esp_mib = 128
    ntfs_mib = 128
    align_lba = MIB // SECTOR  # 2048
    esp_sectors = (esp_mib * MIB) // SECTOR
    ntfs_sectors = (ntfs_mib * MIB) // SECTOR
    total_sectors = DISK_SIZE_BYTES // SECTOR

    esp_first = align_lba
    esp_last = esp_first + esp_sectors - 1
    ntfs_first = esp_last + 1
    ntfs_last = ntfs_first + ntfs_sectors - 1

    # Deterministic mock Windows EFI boot manager payload (64 KiB).
    bootmgfw_bytes = b"MZ\x90\x00ATRIUM_MOCK_WINDOWS_BOOTMGFW_EFI_V1\0" + bytes(
        ((i * 131 + 17) & 0xFF) for i in range(65536 - 40)
    )
    bootmgfw_sha = hashlib.sha256(bootmgfw_bytes).hexdigest()

    # Build real FAT32 ESP image via mformat/mmd/mcopy (no root required).
    with tempfile.TemporaryDirectory(prefix="conditor-dualboot-") as td:
        esp_img = os.path.join(td, "win-esp.img")
        mgfw_src = os.path.join(td, "bootmgfw.efi")
        with open(mgfw_src, "wb") as f:
            f.write(bootmgfw_bytes)
        with open(esp_img, "wb") as f:
            f.truncate(esp_mib * MIB)
        subprocess.run(["mformat", "-i", esp_img, "-F", "-v", "WIN_ESP", "::"], check=True)
        subprocess.run(["mmd", "-i", esp_img, "::/EFI", "::/EFI/Microsoft", "::/EFI/Microsoft/Boot"], check=True)
        subprocess.run(["mcopy", "-i", esp_img, mgfw_src, "::/EFI/Microsoft/Boot/bootmgfw.efi"], check=True)

        # Deterministic 128 MiB NTFS partition: real NTFS boot sector header
        # (\xeb\x52\x90NTFS    ) + boot sig 0x55AA + deterministic marker blocks.
        ntfs_hdr = bytearray(MIB)
        ntfs_hdr[0:11] = b"\xeb\x52\x90NTFS    "
        struct.pack_into("<HB", ntfs_hdr, 11, 512, 8)  # 512B sector, 8 sec/cluster
        struct.pack_into("<Q", ntfs_hdr, 40, ntfs_sectors - 1)
        ntfs_hdr[510:512] = b"\x55\xAA"
        ntfs_hdr[4096:4160] = b"ATRIUM_DUALBOOT_NTFS_SENTINEL_DO_NOT_MODIFY_0123456789ABCDEF____"
        zero_mib = bytes(MIB)

        ntfs_hasher = hashlib.sha256()
        ntfs_hasher.update(ntfs_hdr)
        for _ in range(ntfs_mib - 1):
            ntfs_hasher.update(zero_mib)
        ntfs_sha = ntfs_hasher.hexdigest()

        def guid_le(s):
            return uuid.UUID(s).bytes_le

        def gpt_entry(type_guid, uniq_guid, first_lba, last_lba, name):
            name_u16 = name.encode("utf-16le")[:72].ljust(72, b"\x00")
            return (
                struct.pack("<16s16sQQQ", guid_le(type_guid), guid_le(uniq_guid), first_lba, last_lba, 0)
                + name_u16
            )

        EFI_TYPE = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B"
        MS_BASIC = "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7"
        disk_guid = str(uuid.uuid5(uuid.NAMESPACE_DNS, "conditor-dualboot-fixture-disk"))
        p1_guid = str(uuid.uuid5(uuid.NAMESPACE_DNS, "conditor-dualboot-fixture-esp"))
        p2_guid = str(uuid.uuid5(uuid.NAMESPACE_DNS, "conditor-dualboot-fixture-ntfs"))

        entries = bytearray(128 * 128)
        entries[0:128] = gpt_entry(EFI_TYPE, p1_guid, esp_first, esp_last, "win-esp")
        entries[128:256] = gpt_entry(MS_BASIC, p2_guid, ntfs_first, ntfs_last, "Windows-NTFS")
        entries_crc = zlib.crc32(entries) & 0xFFFFFFFF

        def gpt_header(cur_lba, bak_lba, part_lba):
            hdr0 = struct.pack(
                "<8sIIIIQQQQ16sQIII",
                b"EFI PART",
                0x00010000,
                92,
                0,
                0,
                cur_lba,
                bak_lba,
                34,
                total_sectors - 34,
                guid_le(disk_guid),
                part_lba,
                128,
                128,
                entries_crc,
            )
            crc = zlib.crc32(hdr0) & 0xFFFFFFFF
            return (hdr0[:16] + struct.pack("<I", crc) + hdr0[20:]).ljust(SECTOR, b"\x00")

        pmbr = bytearray(SECTOR)
        pmbr[446:462] = struct.pack(
            "<BBBBBBBBII",
            0x00, 0x00, 0x02, 0x00,
            0xEE, 0xFF, 0xFF, 0xFF,
            1, min(0xFFFFFFFF, total_sectors - 1),
        )
        pmbr[510:512] = b"\x55\xAA"

        primary_hdr = gpt_header(1, total_sectors - 1, 2)
        backup_entries_lba = total_sectors - 33
        backup_hdr = gpt_header(total_sectors - 1, 1, backup_entries_lba)

        with open(out_path, "wb") as out:
            out.truncate(DISK_SIZE_BYTES)
            out.seek(0)
            out.write(pmbr)
            out.write(primary_hdr)
            out.write(entries)

            out.seek(esp_first * SECTOR)
            with open(esp_img, "rb") as src:
                while True:
                    chunk = src.read(MIB)
                    if not chunk:
                        break
                    out.write(chunk)

            out.seek(ntfs_first * SECTOR)
            out.write(ntfs_hdr)
            # Remainder of NTFS partition is already zero-filled by truncate (sparse!).

            out.seek(backup_entries_lba * SECTOR)
            out.write(entries)
            out.seek((total_sectors - 1) * SECTOR)
            out.write(backup_hdr)

    return bootmgfw_sha, ntfs_sha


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
    # Strip any ANSI/CR noise around JSON lines.
    raw = m.group(1).replace("\r", "").strip()
    return json.loads(raw)


rows = []
proc = None
poweroff_rc = -1

# Stage binaries, rc.d script, and fonts into VirtIO stage tar on host.
try:
    with tempfile.TemporaryDirectory(prefix="conditor-stage-") as td:
        bin_map = [
            ("conditord", CONDITORD_BIN),
            ("atrium-install", INSTALL_GUI_BIN),
            ("atrium-install-tui", INSTALL_TUI_BIN),
            ("atrium-oobe", OOBE_BIN),
            ("frescod", FRESCOD_BIN),
            ("tactusd", TACTUSD_BIN),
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

    # Create disposable 6 GiB blank target.raw + pre-populated 6 GiB dualboot.raw.
    with open(TARGET_RAW, "wb") as f:
        f.truncate(DISK_SIZE_BYTES)
    win_bootmgfw_sha, win_ntfs_sha = build_dualboot_fixture(DUALBOOT_RAW)
    rows.append((
        "host_fixtures_and_stage_tar",
        0,
        f"target=6GiB blank, dualboot=6GiB GPT (bootmgfw={win_bootmgfw_sha[:12]}, ntfs={win_ntfs_sha[:12]}), stage_tar={os.path.getsize(STAGE_TAR)}B",
    ))
except Exception as exc:
    rows.append(("host_fixtures_and_stage_tar", 1, str(exc)))
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    for dname in (TARGET_RAW_NAME, DUALBOOT_RAW_NAME):
        if os.path.exists(os.path.join(VM_DIR, dname)):
            subprocess.run(["python3", os.path.join(ROOT, "scripts/disposable-vm-cleanup.py"), VM_DIR, dname], check=False)
    raise

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    vmm_cmd = [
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
        "--disk",
        DUALBOOT_RAW,
    ]

    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        GATE_DIR = "/root/conditor-gate"
        RUN_DIR = f"{GATE_DIR}/run"
        PAYLOAD_DIR = f"{GATE_DIR}/payload"
        SOCK = "/atrium/sockets/installer/conditord.sock"
        MARKER = "/etc/atrium/live-media.marker"

        # Stage binaries, fonts, tessera tools, live marker, _installer group, and verifiable payload on guest local disk.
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
            f"cp {GATE_DIR}/fonts/ibm-plex/*.ttf /usr/share/fonts/atrium/ibm-plex/ 2>/dev/null || true; "
            f"cp {GATE_DIR}/fonts/ibm-plex/*.ttf /usr/local/share/fonts/ibm-plex/ 2>/dev/null || true; "
            f"pw groupshow _installer >/dev/null 2>&1 || pw groupadd _installer; "
            f"pw usershow _installer >/dev/null 2>&1 || pw useradd _installer -g _installer -d /nonexistent -s /usr/sbin/nologin; "
            f"printf 'mode=live-installer\\narch=arm64\\n' > {MARKER} && cp {MARKER} /etc/atrium/live-media && "
            f"kldstat -q -n tessera_fs || kldload tessera_fs || "
            f"(test -f {GATE_DIR}/tessera_fs.ko && kldload {GATE_DIR}/tessera_fs.ko) || true; "
            f"tess_ok=0; kldstat -q -n tessera_fs && tess_ok=1; "
            f"if [ ! -f /boot/loader.efi ]; then "
            f"  for cand in /boot/loader_lua.efi /boot/boot1.efi; do "
            f"    if [ -f \"$cand\" ]; then cp \"$cand\" /boot/loader.efi; break; fi; "
            f"  done; "
            f"fi; "
            # Build verifiable base payload tarball including a real .ko under boot/kernel/ for kldxref.
            f"mkdir -m 0755 -p {RUN_DIR}/ptree/boot/kernel {RUN_DIR}/ptree/etc/atrium "
            f"{RUN_DIR}/ptree/etc/rc.d {RUN_DIR}/ptree/usr/local/bin {RUN_DIR}/ptree/var/db/atrium && "
            f"ko=$(ls /boot/kernel/*.ko 2>/dev/null | head -1); "
            f"if [ -n \"$ko\" ]; then cp \"$ko\" {RUN_DIR}/ptree/boot/kernel/; fi; "
            f"printf 'conditor-vm-gate-payload-v1\\n' > {RUN_DIR}/ptree/etc/atrium/release-marker && "
            f"cp {GATE_DIR}/etc/rc.d/atrium-gpu-trial {RUN_DIR}/ptree/etc/rc.d/atrium-gpu-trial && "
            f"cp {GATE_DIR}/atrium-oobe {RUN_DIR}/ptree/usr/local/bin/atrium-oobe && "
            f"tar -cf {PAYLOAD_DIR}/base-test.tar -C {RUN_DIR}/ptree . && "
            f"psha=$(sha256 -q {PAYLOAD_DIR}/base-test.tar) && "
            f"printf '%s  base-test.tar\\n' \"$psha\" > {PAYLOAD_DIR}/MANIFEST.sha256 && "
            f"lsha=$(sha256 -q /boot/loader.efi 2>/dev/null || echo MISSING) && "
            f"printf '\\nPREP_OK=1 LOADER_SHA=%s TESSERA_LOADED=%s\\n' \"$lsha\" \"$tess_ok\""
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 180)
        with open(os.path.join(EVIDENCE_DIR, "guest_prep.log"), "w") as lf:
            lf.write(prep_out)
        m_prep = re.search(r"^PREP_OK=1 LOADER_SHA=([0-9a-fA-F]+) TESSERA_LOADED=(\d+)\r?$", prep_out, re.M)
        if not m_prep:
            raise RuntimeError(f"guest preparation failed: {prep_out[-400:]}")
        guest_loader_sha = m_prep.group(1).lower()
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
                f"else echo NB_NO_TAR=1; fi",
                "KPREP",
                240,
            )
            with open(os.path.join(EVIDENCE_DIR, "guest_kernel_prep.log"), "w") as lf:
                lf.write(kboot_prep)
            if not re.search(r"^NB_OK=1\r?$", kboot_prep, re.M):
                raise RuntimeError(f"tessera_fs.ko did not load on base kernel and kernel.atrium prep failed: {kboot_prep[-400:]}")
            p_reb = reader.pos()
            proc.stdin.write(b"shutdown -r now\r")
            proc.stdin.flush()
            _, p2 = reader.wait_for(rb"login:", 300, start_pos=p_reb)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(rb"root@.*#", 60, start_pos=p2)
            k2 = send_cmd(
                proc,
                reader,
                "kldstat -q -n tessera_fs || kldload /boot/kernel.atrium/tessera_fs.ko || kldload tessera_fs; "
                "kldstat -q -n tessera_fs && printf '\\nTESSERA_AFTER_REBOOT=1\\n'",
                "KLOAD2",
                120,
            )
            with open(os.path.join(EVIDENCE_DIR, "guest_kernel_load2.log"), "w") as lf:
                lf.write(k2)
            if not re.search(r"^TESSERA_AFTER_REBOOT=1\r?$", k2, re.M):
                raise RuntimeError(f"tessera_fs.ko still failed after rebooting kernel.atrium: {k2[-400:]}")

        # ── Check 1: conditord startup + socket permissions + --status ──
        start_cmd = (
            f"daemon -f -o {RUN_DIR}/conditord.log {GATE_DIR}/conditord "
            f"--socket {SOCK} --live-marker {MARKER} </dev/null; "
            f"i=0; while [ $i -lt 30 ] && [ ! -S {SOCK} ]; do sleep 1; i=$((i+1)); done; "
            f"if [ ! -S {SOCK} ]; then echo CONDITORD_OK=0; cat {RUN_DIR}/conditord.log; else "
            f"  smode=$(stat -f %Lp {SOCK}); sgrp=$(stat -f %Sg {SOCK}); "
            f"  {GATE_DIR}/atrium-install-tui --socket {SOCK} --status > {RUN_DIR}/status.txt 2>&1; "
            f"  src=$?; echo CONDITORD_OK=1 MODE=$smode GRP=$sgrp STATUS_RC=$src; "
            f"  cat {RUN_DIR}/status.txt; "
            f"fi"
        )
        start_out = send_cmd(proc, reader, start_cmd, "CONDITORD", 60)
        with open(os.path.join(EVIDENCE_DIR, "guest_conditord_start.log"), "w") as lf:
            lf.write(start_out)
        m_cd = re.search(r"^CONDITORD_OK=1 MODE=(\d+) GRP=(\S+) STATUS_RC=0\r?$", start_out, re.M)
        cd_ok = bool(m_cd and m_cd.group(1) == "660" and m_cd.group(2) == "_installer")
        rows.append((
            "guest_conditord_start",
            0 if cd_ok else 1,
            m_cd.group(0) if m_cd else f"conditord start/socket check failed: {start_out[-200:]}",
        ))

        # ── Check 2: atrium-install-tui --probe ──
        probe_cmd = (
            f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --probe > {RUN_DIR}/probe.txt 2>&1; "
            f"echo PROBE_TXT_RC=$?; cat {RUN_DIR}/probe.txt; "
            f"echo __PROBE_JSON_BEGIN__; "
            f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --probe --json; "
            f"prc=$?; echo __PROBE_JSON_END__; echo PROBE_JSON_RC=$prc"
        )
        probe_out = send_cmd(proc, reader, probe_cmd, "PROBE", 60)
        with open(os.path.join(EVIDENCE_DIR, "guest_tui_probe.log"), "w") as lf:
            lf.write(probe_out)
        probe_ok = False
        probe_note = "probe JSON parse failed"
        try:
            hw = extract_json_block(probe_out, "__PROBE_JSON_BEGIN__", "__PROBE_JSON_END__")
            if (
                isinstance(hw, dict)
                and hw.get("firmware", {}).get("boot_method") == "Uefi"
                and int(hw.get("cpu_cores", 0)) >= 1
                and int(hw.get("ram_bytes", 0)) > 0
                and isinstance(hw.get("display"), dict)
                and isinstance(hw.get("hid_devices"), list)
            ):
                probe_ok = True
                probe_note = (
                    f"UEFI cpu={hw.get('cpu_cores')}c "
                    f"ram={int(hw.get('ram_bytes', 0)) // MIB}MiB "
                    f"hid={len(hw.get('hid_devices', []))} "
                    f"bootfb={hw.get('display', {}).get('bootfb_available')}"
                )
            else:
                probe_note = f"unexpected probe payload: {hw}"
        except Exception as exc:
            probe_note = f"probe JSON error: {exc}"
        rows.append(("guest_tui_probe", 0 if probe_ok else 1, probe_note))

        # ── Check 3 & 4: --list-disks detection + live-root hard-block ──
        disks_cmd = (
            f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --list-disks > {RUN_DIR}/disks.txt 2>&1; "
            f"cat {RUN_DIR}/disks.txt; "
            f"echo __DISKS_JSON_BEGIN__; "
            f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --list-disks --json; "
            f"drc=$?; echo __DISKS_JSON_END__; echo DISKS_JSON_RC=$drc"
        )
        disks_out = send_cmd(proc, reader, disks_cmd, "DISKS", 60)
        with open(os.path.join(EVIDENCE_DIR, "guest_list_disks.log"), "w") as lf:
            lf.write(disks_out)

        live_dev = None
        live_reason = None
        target_dev = None
        dualboot_dev = None
        dualboot_esp_dev = None
        dualboot_free = None
        disks_ok = False
        disks_note = "failed to parse --list-disks --json"
        try:
            dlist = extract_json_block(disks_out, "__DISKS_JSON_BEGIN__", "__DISKS_JSON_END__")
            for d in dlist.get("disks", []):
                ident = d.get("identity", {})
                dev = ident.get("dev_node", "")
                size_b = int(ident.get("size_bytes", 0))
                reason = d.get("blocked_reason")
                tkind = d.get("table_kind")
                if reason is not None:
                    # Prefer LiveMedia or ActiveMount on `/` as the live root disk.
                    if reason == "LiveMedia" or (isinstance(reason, dict) and "ActiveMount" in reason):
                        if live_dev is None or dev == "vtbd0":
                            live_dev = dev
                            live_reason = reason
                elif tkind == "Empty" and size_b == DISK_SIZE_BYTES and target_dev is None:
                    target_dev = dev
                elif tkind == "Gpt" and size_b == DISK_SIZE_BYTES and dualboot_dev is None:
                    parts = d.get("partitions", [])
                    has_esp = False
                    has_win = False
                    esp_node = None
                    for pt in parts:
                        dos = pt.get("detected_os")
                        if isinstance(dos, dict) and "EfiSystemPartition" in dos:
                            has_esp = True
                            esp_node = pt.get("dev_node")
                        if isinstance(dos, dict) and "Windows" in dos:
                            has_win = True
                    free_regs = d.get("free_regions", [])
                    big_free = [r for r in free_regs if int(r.get("size_bytes", 0)) >= 4 * GIB]
                    if has_esp and has_win and big_free and esp_node:
                        dualboot_dev = dev
                        dualboot_esp_dev = esp_node
                        dualboot_free = big_free[0]

            if live_dev and target_dev and dualboot_dev:
                disks_ok = True
                disks_note = f"live={live_dev} (blocked={live_reason}), target={target_dev} (Empty), dualboot={dualboot_dev} (ESP={dualboot_esp_dev}, free={dualboot_free['size_bytes'] // MIB}MiB)"
            else:
                disks_note = f"missing expected disks: live={live_dev} target={target_dev} dualboot={dualboot_dev}"
        except Exception as exc:
            disks_note = f"list-disks parse error: {exc}"
        rows.append(("guest_list_disks_detect", 0 if disks_ok else 1, disks_note))

        # Verify live root disk is hard-blocked on unattended install attempt.
        block_dev = live_dev or "vtbd0"
        live_plan = json.dumps({
            "target_disk": block_dev,
            "strategy": {"mode": "guided-uefi"},
            "username": "atrium",
            "full_name": "Atrium Gate",
            "hostname": "atrium-gate",
            "timezone": "UTC",
            "keymap": "us",
            "payload_source": PAYLOAD_DIR,
            "confirmation_phrase": f"ERASE {block_dev}",
        })
        live_b64 = base64.b64encode(live_plan.encode()).decode()
        block_cmd = (
            f"printf '%s' '{live_b64}' | b64decode -r > {RUN_DIR}/plan-live.json && "
            f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --unattended {RUN_DIR}/plan-live.json "
            f"> {RUN_DIR}/block-live.log 2>&1; echo BLOCK_RC=$?; cat {RUN_DIR}/block-live.log"
        )
        block_out = send_cmd(proc, reader, block_cmd, "BLOCKLIVE", 60)
        with open(os.path.join(EVIDENCE_DIR, "guest_live_disk_hard_block.log"), "w") as lf:
            lf.write(block_out)
        m_blk = re.search(r"^BLOCK_RC=(\d+)\r?$", block_out, re.M)
        blk_ok = bool(
            m_blk
            and m_blk.group(1) != "0"
            and re.search(r"blocked|LiveMedia|ActiveMount", block_out, re.I)
        )
        rows.append((
            "guest_live_disk_hard_block",
            0 if blk_ok else 1,
            f"target={block_dev} refused (rc={m_blk.group(1) if m_blk else '?'})",
        ))

        # ── Check 5–9: End-to-End Guided Erase install on target.raw ──
        if target_dev:
            wrong_plan = json.dumps({
                "target_disk": target_dev,
                "strategy": {"mode": "guided-uefi"},
                "username": "atrium",
                "full_name": "Atrium Gate",
                "hostname": "atrium-gate",
                "timezone": "UTC",
                "keymap": "us",
                "enable_gpu_trial": True,
                "payload_source": PAYLOAD_DIR,
                "confirmation_phrase": "WRONG PHRASE",
            })
            wrong_b64 = base64.b64encode(wrong_plan.encode()).decode()
            wrong_cmd = (
                f"printf '%s' '{wrong_b64}' | b64decode -r > {RUN_DIR}/plan-wrong.json && "
                f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --unattended {RUN_DIR}/plan-wrong.json "
                f"> {RUN_DIR}/wrong-phrase.log 2>&1; echo WRONG_RC=$?; cat {RUN_DIR}/wrong-phrase.log"
            )
            wrong_out = send_cmd(proc, reader, wrong_cmd, "WRONGPHRASE", 60)
            with open(os.path.join(EVIDENCE_DIR, "guest_guided_wrong_phrase.log"), "w") as lf:
                lf.write(wrong_out)
            m_wr = re.search(r"^WRONG_RC=(\d+)\r?$", wrong_out, re.M)
            wr_ok = bool(
                m_wr
                and m_wr.group(1) != "0"
                and re.search(r"ConfirmationMismatch|mismatch", wrong_out, re.I)
            )
            rows.append((
                "guest_guided_wrong_phrase_rejected",
                0 if wr_ok else 1,
                f"rc={m_wr.group(1) if m_wr else '?'} ConfirmationMismatch enforced",
            ))

            guided_plan = json.dumps({
                "target_disk": target_dev,
                "strategy": {"mode": "guided-uefi"},
                "username": "atrium",
                "full_name": "Atrium Gate",
                "hostname": "atrium-gate",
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
                f"> {RUN_DIR}/guided-install.log 2>&1; echo GUIDED_RC=$?; cat {RUN_DIR}/guided-install.log"
            )
            guided_out = send_cmd(proc, reader, guided_cmd, "GUIDED", 300)
            with open(os.path.join(EVIDENCE_DIR, "guest_guided_erase.log"), "w") as lf:
                lf.write(guided_out)
            m_gd = re.search(r"^GUIDED_RC=(\d+)\r?$", guided_out, re.M)
            gd_ok = bool(m_gd and m_gd.group(1) == "0" and "100%" in guided_out)
            rows.append((
                "guest_guided_erase_execute",
                0 if gd_ok else 1,
                f"target={target_dev} rc={m_gd.group(1) if m_gd else '?'}",
            ))

            # Verify GPT (>= 512 MiB ESP + atrium-<8hex> Tessera root) + offline tessera-fsck PASS.
            fsck_cmd = (
                f"gpart show -l {target_dev}; "
                f"esp_bytes=$(diskinfo /dev/{target_dev}p1 | awk '{{print $3}}'); "
                f"lbl=$(gpart list {target_dev} | awk '/label:/ {{print $2}}' | grep -E '^atrium-[0-9a-f]{{8}}$' | head -1); "
                f"/usr/local/bin/tessera-fsck /dev/{target_dev}p2 > {RUN_DIR}/fsck-target.log 2>&1; "
                f"frc=$?; cat {RUN_DIR}/fsck-target.log; "
                f"echo GPT_ESP_BYTES=$esp_bytes ROOT_LBL=$lbl FSCK_RC=$frc"
            )
            fsck_out = send_cmd(proc, reader, fsck_cmd, "GUIDEDFSCK", 120)
            with open(os.path.join(EVIDENCE_DIR, "guest_guided_fsck.log"), "w") as lf:
                lf.write(fsck_out)
            m_fs = re.search(r"^GPT_ESP_BYTES=(\d+) ROOT_LBL=(\S+) FSCK_RC=(\d+)\r?$", fsck_out, re.M)
            fs_ok = bool(
                m_fs
                and int(m_fs.group(1)) >= 512 * MIB
                and m_fs.group(2).startswith("atrium-")
                and m_fs.group(3) == "0"
            )
            rows.append((
                "guest_guided_gpt_and_fsck",
                0 if fs_ok else 1,
                m_fs.group(0) if m_fs else "GPT/fsck check failed",
            ))

            # Verify mounted target root contents & permissions.
            root_chk_cmd = (
                f"mount -t tessera -o ro /dev/{target_dev}p2 {GATE_DIR}/mnt-target && ("
                f"  rmode=$(stat -f %Lp {GATE_DIR}/mnt-target); "
                f"  fstab_tess=$(grep -c 'tessera' {GATE_DIR}/mnt-target/etc/fstab || true); "
                f"  fstab_swap=$(grep -Ev '^#' {GATE_DIR}/mnt-target/etc/fstab | grep -cw 'swap' || true); "
                f"  rc_dump=$(grep -c '^dumpdev=\"NO\"$' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                f"  rc_zram=$(grep -c '^atrium_zram_enable=\"YES\"$' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                f"  rc_gpu=$(grep -c '^atrium_gpu_trial_enable=\"YES\"$' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                f"  rc_cond=$(grep -c 'conditord' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                f"  hw_ok=$(grep -c 'safe_driver = \"atrium_bootfb\"' {GATE_DIR}/mnt-target/etc/atrium/hardware.toml || true); "
                f"  gs_mode=$(stat -f %Lp {GATE_DIR}/mnt-target/var/db/atrium/gpu-trial.state 2>/dev/null || echo 0); "
                f"  gs_ok=$(grep -c '^schema = 1$' {GATE_DIR}/mnt-target/var/db/atrium/gpu-trial.state || true); "
                f"  oobe_ok=$(test -f {GATE_DIR}/mnt-target/var/db/atrium/oobe-pending.toml && echo 1 || echo 0); "
                f"  pay_ok=$(grep -c 'conditor-vm-gate-payload-v1' {GATE_DIR}/mnt-target/etc/atrium/release-marker || true); "
                f"  echo ROOT_CHK mode=$rmode ft=$fstab_tess fs=$fstab_swap rd=$rc_dump rz=$rc_zram rg=$rc_gpu rc=$rc_cond hw=$hw_ok gsm=$gs_mode gs=$gs_ok oo=$oobe_ok pay=$pay_ok"
                f"); umount {GATE_DIR}/mnt-target || true"
            )
            rchk_out = send_cmd(proc, reader, root_chk_cmd, "ROOTCHK", 90)
            with open(os.path.join(EVIDENCE_DIR, "guest_guided_root_contents.log"), "w") as lf:
                lf.write(rchk_out)
            m_rc = re.search(
                r"^ROOT_CHK mode=(\d+) ft=(\d+) fs=(\d+) rd=(\d+) rz=(\d+) rg=(\d+) rc=(\d+) hw=(\d+) gsm=(\d+) gs=(\d+) oo=(\d+) pay=(\d+)\r?$",
                rchk_out,
                re.M,
            )
            rchk_ok = bool(
                m_rc
                and m_rc.group(1) == "755"
                and int(m_rc.group(2)) >= 1
                and m_rc.group(3) == "0"
                and m_rc.group(4) == "1"
                and m_rc.group(5) == "1"
                and m_rc.group(6) == "1"
                and m_rc.group(7) == "0"
                and m_rc.group(8) == "1"
                and m_rc.group(9) == "600"
                and m_rc.group(10) == "1"
                and m_rc.group(11) == "1"
                and m_rc.group(12) == "1"
            )
            rows.append((
                "guest_guided_root_contents",
                0 if rchk_ok else 1,
                m_rc.group(0) if m_rc else "root content verification failed",
            ))

            # Verify atomic ESP staging (\EFI\atrium\loader.efi + fallback \EFI\BOOT\BOOTAA64.EFI, zero .tmp).
            esp_chk_cmd = (
                f"mount -t msdosfs -o ro /dev/{target_dev}p1 {GATE_DIR}/mnt-esp && ("
                f"  asha=$(sha256 -q {GATE_DIR}/mnt-esp/EFI/atrium/loader.efi 2>/dev/null || echo MISSING); "
                f"  fsha=$(sha256 -q {GATE_DIR}/mnt-esp/EFI/BOOT/BOOTAA64.EFI 2>/dev/null || echo MISSING); "
                f"  tmps=$(find {GATE_DIR}/mnt-esp -name '*.tmp' | wc -l | tr -d ' '); "
                f"  echo ESP_CHK ATRIUM=$asha FALLBACK=$fsha TMPS=$tmps"
                f"); umount {GATE_DIR}/mnt-esp || true"
            )
            esp_out = send_cmd(proc, reader, esp_chk_cmd, "ESPCHK", 60)
            with open(os.path.join(EVIDENCE_DIR, "guest_guided_esp.log"), "w") as lf:
                lf.write(esp_out)
            m_esp = re.search(r"^ESP_CHK ATRIUM=([0-9a-fA-F]+) FALLBACK=([0-9a-fA-F]+) TMPS=(\d+)\r?$", esp_out, re.M)
            esp_ok = bool(
                m_esp
                and m_esp.group(1).lower() == guest_loader_sha
                and m_esp.group(2).lower() == guest_loader_sha
                and m_esp.group(3) == "0"
            )
            rows.append((
                "guest_guided_esp_atomic",
                0 if esp_ok else 1,
                m_esp.group(0) if m_esp else "ESP atomic staging check failed",
            ))
        else:
            for lbl in (
                "guest_guided_wrong_phrase_rejected",
                "guest_guided_erase_execute",
                "guest_guided_gpt_and_fsck",
                "guest_guided_root_contents",
                "guest_guided_esp_atomic",
            ):
                rows.append((lbl, 1, "skipped because blank target disk was not detected"))

        # ── Check 10–12: Dual-Boot Preservation against dualboot.raw ──
        if dualboot_dev and dualboot_esp_dev and dualboot_free:
            pre_cmd = (
                f"mount -t msdosfs -o ro /dev/{dualboot_dev}p1 {GATE_DIR}/mnt-esp && "
                f"wsha=$(sha256 -q {GATE_DIR}/mnt-esp/EFI/Microsoft/Boot/bootmgfw.efi 2>/dev/null || echo MISSING) && "
                f"umount {GATE_DIR}/mnt-esp && "
                f"nsha=$(sha256 -q /dev/{dualboot_dev}p2 2>/dev/null || echo MISSING) && "
                f"echo DUAL_PRE WIN=$wsha NTFS=$nsha"
            )
            pre_out = send_cmd(proc, reader, pre_cmd, "DUALPRE", 120)
            with open(os.path.join(EVIDENCE_DIR, "guest_dualboot_pre.log"), "w") as lf:
                lf.write(pre_out)
            m_pre = re.search(r"^DUAL_PRE WIN=([0-9a-fA-F]+) NTFS=([0-9a-fA-F]+)\r?$", pre_out, re.M)
            pre_ok = bool(
                m_pre
                and m_pre.group(1).lower() == win_bootmgfw_sha
                and m_pre.group(2).lower() == win_ntfs_sha
            )
            rows.append((
                "guest_dualboot_pre_snapshot",
                0 if pre_ok else 1,
                m_pre.group(0) if m_pre else "dual-boot pre-snapshot mismatch",
            ))

            dual_plan = json.dumps({
                "target_disk": dualboot_dev,
                "strategy": {
                    "mode": "dual-boot",
                    "existing_esp_dev": dualboot_esp_dev,
                    "offset_bytes": int(dualboot_free["offset_bytes"]),
                    "size_bytes": int(dualboot_free["size_bytes"]),
                    "preserve_boot_order": True,
                    "boot_next_once": False,
                },
                "username": "atrium",
                "full_name": "Atrium Dual",
                "hostname": "atrium-dual",
                "timezone": "UTC",
                "keymap": "us",
                "enable_gpu_trial": True,
                "payload_source": PAYLOAD_DIR,
                "confirmation_phrase": f"INSTALL {dualboot_dev}",
            })
            dual_b64 = base64.b64encode(dual_plan.encode()).decode()
            dual_cmd = (
                f"printf '%s' '{dual_b64}' | b64decode -r > {RUN_DIR}/plan-dual.json && "
                f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --unattended {RUN_DIR}/plan-dual.json "
                f"> {RUN_DIR}/dual-install.log 2>&1; echo DUAL_RC=$?; cat {RUN_DIR}/dual-install.log"
            )
            dual_out = send_cmd(proc, reader, dual_cmd, "DUALINST", 300)
            with open(os.path.join(EVIDENCE_DIR, "guest_dualboot_install.log"), "w") as lf:
                lf.write(dual_out)
            m_di = re.search(r"^DUAL_RC=(\d+)\r?$", dual_out, re.M)
            di_ok = bool(m_di and m_di.group(1) == "0" and "100%" in dual_out)
            rows.append((
                "guest_dualboot_install",
                0 if di_ok else 1,
                f"target={dualboot_dev} rc={m_di.group(1) if m_di else '?'}",
            ))

            post_cmd = (
                f"mount -t msdosfs -o ro /dev/{dualboot_dev}p1 {GATE_DIR}/mnt-esp && "
                f"wsha=$(sha256 -q {GATE_DIR}/mnt-esp/EFI/Microsoft/Boot/bootmgfw.efi 2>/dev/null || echo MISSING) && "
                f"asha=$(sha256 -q {GATE_DIR}/mnt-esp/EFI/atrium/loader.efi 2>/dev/null || echo MISSING) && "
                f"umount {GATE_DIR}/mnt-esp && "
                f"nsha=$(sha256 -q /dev/{dualboot_dev}p2 2>/dev/null || echo MISSING) && "
                f"/usr/local/bin/tessera-fsck /dev/{dualboot_dev}p3 > {RUN_DIR}/fsck-dual.log 2>&1; "
                f"frc=$?; echo DUAL_POST WIN=$wsha ATRIUM=$asha NTFS=$nsha FSCK_RC=$frc"
            )
            post_out = send_cmd(proc, reader, post_cmd, "DUALPOST", 120)
            with open(os.path.join(EVIDENCE_DIR, "guest_dualboot_post.log"), "w") as lf:
                lf.write(post_out)
            m_po = re.search(
                r"^DUAL_POST WIN=([0-9a-fA-F]+) ATRIUM=([0-9a-fA-F]+) NTFS=([0-9a-fA-F]+) FSCK_RC=(\d+)\r?$",
                post_out,
                re.M,
            )
            po_ok = bool(
                m_po
                and m_po.group(1).lower() == win_bootmgfw_sha
                and m_po.group(2).lower() == guest_loader_sha
                and m_po.group(3).lower() == win_ntfs_sha
                and m_po.group(4) == "0"
            )
            rows.append((
                "guest_dualboot_preserved_bit_for_bit",
                0 if po_ok else 1,
                f"Windows bootmgfw.efi & NTFS SHA-256 bit-for-bit identical; atrium loader staged; fsck=0"
                if po_ok
                else f"preservation mismatch: {m_po.group(0) if m_po else post_out[-200:]}",
            ))
        else:
            for lbl in (
                "guest_dualboot_pre_snapshot",
                "guest_dualboot_install",
                "guest_dualboot_preserved_bit_for_bit",
            ):
                rows.append((lbl, 1, "skipped because dual-boot fixture disk was not detected"))

        # Stop conditord cleanly once disk installation checks finish.
        send_cmd(proc, reader, "pkill -x conditord 2>/dev/null || true", "STOPCD", 15)

        # ── Check 13 & 14: Safe-Mode gpu-trial.state Crash-Rollback ──
        gpu_state = f"{RUN_DIR}/gpu-trial.state"
        gpu_cmd = (
            f"umask 077 && printf 'schema = 1\\nstate = \"armed\"\\ndriver = \"atrium_gpu_amd\"\\n' > {gpu_state} && "
            f"chmod 0600 {gpu_state} && "
            f"d1=$({GATE_DIR}/atrium-oobe --gpu-boot-decide --state {gpu_state}); "
            f"s1=$(grep '^state =' {gpu_state} || true); "
            # Simulate crash/reboot without calling confirm_trial:
            f"d2=$({GATE_DIR}/atrium-oobe --gpu-boot-decide --state {gpu_state}); "
            f"s2=$(grep '^state =' {gpu_state} || true); "
            # Third boot must stay on safe graphics:
            f"d3=$({GATE_DIR}/atrium-oobe --gpu-boot-decide --state {gpu_state}); "
            f"printf 'DECIDE1=[%s] STATE1=[%s]\\nDECIDE2=[%s] STATE2=[%s]\\nDECIDE3=[%s]\\n' \"$d1\" \"$s1\" \"$d2\" \"$s2\" \"$d3\""
        )
        gpu_out = send_cmd(proc, reader, gpu_cmd, "GPUTRIAL", 60)
        with open(os.path.join(EVIDENCE_DIR, "guest_gpu_trial_rollback.log"), "w") as lf:
            lf.write(gpu_out)

        m_g1 = re.search(r"^DECIDE1=\[(ACTION=[^\]]+)\] STATE1=\[([^\]]+)\]\r?$", gpu_out, re.M)
        m_g2 = re.search(r"^DECIDE2=\[(ACTION=[^\]]+)\] STATE2=\[([^\]]+)\]\r?$", gpu_out, re.M)
        m_g3 = re.search(r"^DECIDE3=\[(ACTION=[^\]]+)\]\r?$", gpu_out, re.M)

        g1_ok = bool(
            m_g1
            and m_g1.group(1).strip() == "ACTION=load_trial DRIVER=atrium_gpu_amd"
            and 'state = "pending"' in m_g1.group(2)
        )
        g2_ok = bool(
            m_g2
            and m_g2.group(1).strip() == "ACTION=fallback_safe REVERTED=atrium_gpu_amd"
            and 'state = "reverted"' in m_g2.group(2)
            and m_g3
            and m_g3.group(1).strip() == "ACTION=safe_graphics"
        )
        rows.append((
            "guest_gpu_trial_armed_to_pending",
            0 if g1_ok else 1,
            m_g1.group(0) if m_g1 else "Armed->Pending transition failed",
        ))
        rows.append((
            "guest_gpu_trial_crash_rollback",
            0 if g2_ok else 1,
            f"{m_g2.group(0)} / {m_g3.group(0)}" if (m_g2 and m_g3) else "Pending->Reverted crash-rollback failed",
        ))

        # ── Check 15–20: Six Live 1280x720 Graphical Screenshots via headless frescod ──
        screenshots = [
            ("shot_installer_welcome",  "installer-welcome.png",  "atrium-install", f"{GATE_DIR}/atrium-install --demo --step 1"),
            ("shot_installer_hardware", "installer-hardware.png", "atrium-install", f"{GATE_DIR}/atrium-install --demo --step 2"),
            ("shot_installer_disk",     "installer-disk.png",     "atrium-install", f"{GATE_DIR}/atrium-install --demo --step 3"),
            ("shot_installer_review",   "installer-review.png",   "atrium-install", f"{GATE_DIR}/atrium-install --demo --step 5"),
            ("shot_oobe_gpu_trial",     "oobe-gpu-trial.png",     "atrium-oobe",    f"{GATE_DIR}/atrium-oobe --gpu-trial --demo"),
            ("shot_oobe_recovery",      "oobe-recovery.png",      "atrium-oobe",    f"{GATE_DIR}/atrium-oobe --first-boot --demo"),
        ]
        for sidx, (check_name, png_name, proc_name, app_cmd) in enumerate(screenshots):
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
                f"if [ ! -S {shot_dir}/fresco.sock ]; then echo SHOT_STATUS=NO_FRESCOD; cat {shot_dir}/frescod.log; else "
                f"  rm -f {shot_dir}/screen*.png; "
                f"  env HOME={shot_dir} FRESCO_SOCKET={shot_dir}/fresco.sock "
                f"  daemon -f -o {shot_dir}/app.log {app_cmd} </dev/null; "
                f"  i=0; shot=''; "
                f"  while [ $i -lt 30 ]; do "
                f"    shot=$(ls -t {shot_dir}/screen*.png 2>/dev/null | head -1); "
                f"    if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then sleep 2; break; fi; "
                f"    sleep 1; i=$((i+1)); "
                f"  done; "
                f"  alive=0; pgrep -x {proc_name} >/dev/null 2>&1 && alive=1; "
                f"  panicked=0; grep -qi 'panicked' {shot_dir}/app.log 2>/dev/null && panicked=1; "
                f"  shot=$(ls -t {shot_dir}/screen*.png 2>/dev/null | head -1); "
                f"  echo SHOT_STATUS=DONE ALIVE=$alive PANICKED=$panicked SHOT=$shot; "
                f"  if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then "
                f"    echo __PNG_BEGIN__; b64encode \"$shot\" dummy | sed '1d;$d'; echo __PNG_END__; "
                f"  fi; "
                f"  pkill -x {proc_name} 2>/dev/null || true; sleep 1; "
                f"  pkill -x frescod 2>/dev/null || true; sleep 1; "
                f"  echo __APP_LOG__; cat {shot_dir}/app.log 2>/dev/null || true; "
                f"fi"
            )
            cap_out = send_cmd(proc, reader, cap_cmd, f"SHOT{sidx}", 150)
            with open(os.path.join(EVIDENCE_DIR, f"{check_name}.log"), "w") as lf:
                lf.write(cap_out)

            m_st = re.search(r"^SHOT_STATUS=DONE ALIVE=(\d+) PANICKED=(\d+) SHOT=(\S*)\r?$", cap_out, re.M)
            m_png = re.search(r"__PNG_BEGIN__\r?\n(.*?)\r?\n__PNG_END__", cap_out, re.S)
            shot_ok = False
            shot_note = "no PNG captured"
            if m_st and m_st.group(1) == "1" and m_st.group(2) == "0" and m_png:
                try:
                    raw_b64 = re.sub(r"\s+", "", m_png.group(1))
                    png_bytes = base64.b64decode(raw_b64)
                    with open(shot_out_host, "wb") as pf:
                        pf.write(png_bytes)
                    shot_ok, shot_note = check_png_1280x720_non_blank(png_bytes, shot_out_host)
                except Exception as exc:
                    shot_note = f"PNG decode/verify error: {exc}"
            elif m_st:
                shot_note = f"app status: {m_st.group(0)}"
            rows.append((check_name, 0 if shot_ok else 1, shot_note))

        # ── Clean PSCI SYSTEM_OFF poweroff ──
        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    subprocess.run(
        [
            "python3",
            os.path.join(ROOT, "scripts", "disposable-vm-cleanup.py"),
            VM_DIR,
            RUN_RAW_NAME,
            TARGET_RAW_NAME,
            DUALBOOT_RAW_NAME,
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
    and not os.path.exists(DUALBOOT_RAW)
    and not os.path.exists(STAGE_TAR)
) else 1

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        safe_summary = re.sub(r"[\t\r\n]+", " ", str(summary)).strip()
        rf.write(f"{name}\t{rc}\t{safe_summary}\n")
    rf.write(f"__poweroff__\t{poweroff_rc}\tPSCI SYSTEM_OFF clean poweroff\n")
    rf.write(f"__cleanup__\t{cleanup_ok}\tall disposable .raw disks (root, target, dualboot) & stage tar removed\n")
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
