#!/bin/sh
# installer-full-gui-e2e-vm-check.sh: Conditor Wave 10 Track 10A — Full
# Graphical End-to-End GUI Installer Gate on FreeBSD 16 arm64 HVF Vaahana
# (docs/spec/conditor.md §§5, 7, 8; AGENTS.md).
#
# Drives a real headless `frescod` (1280x720, FRESCOD_SPLIT=0) + real
# `atrium-install` (NO --demo, NO --step, real CONDITORD_SOCKET) + real
# `conditord` (BsdDiskProbe + RealFreeBsdOps) from Step 1 (Welcome) all the way
# through Step 7 (Complete) via synthetic pointer/keyboard HID injection on
# `FRESCOD_INPUT_SOCK`, then verifies the installed GPT/ESP, Tessera fsck,
# staged configs/isolation, untouched live root, clean PSCI SYSTEM_OFF, and
# zero disposable disk leftovers.
#
# Holds `/private/tmp/vaahana-mac-heavy.lock`, clones `base.raw` with `cp -c`,
# creates a disposable sparse 6 GiB `conditor-e2e-target-<pid>.raw`, uses
# shared `$CARGO_HOME/atrium-build` (`.cargo/config.toml`), and cleans up all
# disposable `.raw` disks and stage tar via `scripts/disposable-vm-cleanup.py`
# in both Python `finally` and shell `EXIT INT TERM` traps.
#
# Usage:
#   sh scripts/installer-full-gui-e2e-vm-check.sh [--skip-build]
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
#   EVIDENCE_DIR      default: <repo>/scratch/conditor-full-gui-e2e-gate
#   LLVM_STRIP        default: /opt/homebrew/opt/llvm/bin/llvm-strip
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,34p' "$0"
            exit 0
            ;;
        *)
            printf 'installer-full-gui-e2e-vm-check: unknown argument: %s\n' "$1" >&2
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/conditor-full-gui-e2e-gate}"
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

# Exact 12 checks:
#   1.  prerequisites
#   2.  host_stage_tar_and_target_disk
#   3.  guest_e2e_step1_to_step3_select_disk
#   4.  guest_e2e_step4_account_gui
#   5.  guest_e2e_step5_review_and_arm_gui
#   6.  guest_e2e_step6_and_step7_complete_gui
#   7.  guest_verify_gui_installed_gpt_and_esp
#   8.  guest_verify_gui_installed_tessera_fsck
#   9.  guest_verify_gui_installed_config_and_isolation
#   10. guest_verify_live_root_untouched
#   11. guest_poweroff
#   12. __cleanup__
gate_begin installer-full-gui-e2e-vm-check 12

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -n "$LLVM_STRIP" ] && [ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing"
[ -f "$ROOT/fonts/phosphor/Phosphor.ttf" ] || gate_abort "fonts/phosphor/Phosphor.ttf missing"
ls "$ROOT/fonts/ibm-plex/"*.ttf >/dev/null 2>&1 || gate_abort "fonts/ibm-plex/*.ttf missing"
command -v truncate >/dev/null 2>&1 || gate_abort "truncate missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] \
    || gate_abort "scripts/disposable-vm-cleanup.py missing"
command -v python3 >/dev/null 2>&1 || gate_abort "python3 missing"
if [ "$SKIP_BUILD" -eq 0 ]; then
    [ -f "$TESSERA_CORE_LIB/libtessera_core.a" ] \
        || gate_abort "TESSERA_CORE_LIB/libtessera_core.a missing: $TESSERA_CORE_LIB"
fi
ok "prerequisites ($ARCH, vaahana, uefi, base.raw, sysroot, llvm-strip, fonts, truncate, disposable-vm-cleanup.py)"

mkdir -p "$EVIDENCE_DIR"

# Cross-builds reuse shared $CARGO_HOME/atrium-build via .cargo/config.toml.
if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/conditor" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin conditord --bin atrium-install --bin atrium-install-tui) \
        || gate_abort "cross-build conditor workspace ($RUST_TARGET)"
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
FRESCOD_BIN="$ROOT/frescod/target/$RUST_TARGET/release/frescod"
MKFS_TESSERA_BIN="$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera"
TESSERA_FSCK_BIN="$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck"

for req_bin in \
    "$CONDITORD_BIN" \
    "$INSTALL_GUI_BIN" \
    "$INSTALL_TUI_BIN" \
    "$FRESCOD_BIN" \
    "$MKFS_TESSERA_BIN" \
    "$TESSERA_FSCK_BIN"
do
    [ -f "$req_bin" ] || gate_abort "missing cross-built binary: $req_bin (run without --skip-build)"
done

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="conditor-e2e-root-${RUN_ID}.raw"
TARGET_RAW_NAME="conditor-e2e-target-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/conditor-e2e-stage-${RUN_ID}.tar"
RESULTS_FILE="$EVIDENCE_DIR/installer-full-gui-e2e-results.tsv"
rm -f "$RESULTS_FILE"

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
    "$FRESCOD_BIN" \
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
    FRESCOD_BIN,
    MKFS_TESSERA_BIN,
    TESSERA_FSCK_BIN,
    RESULTS_FILE,
    TESSERA_KMOD,
    ATRIUM_KERNEL_TAR,
) = sys.argv[1:21]

RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
TARGET_RAW = os.path.join(VM_DIR, TARGET_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "full-gui-e2e-serial.log")

GIB = 1024 * 1024 * 1024
MIB = 1024 * 1024
DISK_SIZE_BYTES = 6 * GIB
ROOT_PROMPT_RX = rb"(?:root@[^\r\n]*#|\r?\n# )"

# Exact 1280x720 fullscreen hit-test coordinates for `atrium-install`
# (verified against conditor/atrium-install/src/views/{mod.rs,steps.rs},
#  atrium-chrome/src/{header.rs,status_bar.rs,wizard.rs}, and rendered PNGs):
#   card_rect(1280, 720, try_live=false):
#     margin=10, cw=1220, ch=700 -> cx=30, cy=10
#     inner (stroke=1): ix=31, iy=11, iw=1218, ih=698 (right=1249, bottom=709)
#   body: HEADER_BAR_H=38 -> body_y=49; STATUS_BAR_H=28, FOOTER_H=52 -> footer_y=629
#   Stage ScrollView: stage_x = 31 + WIZARD_RAIL_W(188) = 219, stage_w = 1030
#   Content column: content_w = 760, cx = (1030 - 760)/2 = 135 -> screen x = 219 + 135 = 354
#     title (y=16, h=15) + XXS(4) + subtitle (y=35, h=13) + MD(16) -> step y = 49 + 64 = 113
#   Step 3 DiskCard[idx]: card_h=58, gap=space::XS(8) -> pitch=66
#     Card 0 (vtbd0): y=[113, 171], center=(734, 142)
#     Card 1 (vtbd1 stage tar, auto-selected): y=[179, 237], center=(734, 208)
#     Card 2 (vtbd2 6 GiB target): y=[245, 303], center=(734, 274)
#   Footer CTAs (btn_y = 629 + (52 - 32)/2 = 639 -> y in [639, 671], center y = 655; rx = 1233):
#     Steps 1..4 Continue / Review Plan (cta_w=124): x=[1109, 1233], center=(1171, 655)
#     Step 5 Erase & Install Atrium (cta_w=192):   x=[1041, 1233], center=(1137, 655)
#   Step 5 confirm_input TextField (views/steps.rs:1763):
#     2x2 summary cards: 2 * (84 + 12) = 192 -> y = 113 + 192 = 305
#     PartitionBar::new(label, show_legend=true): height=72 + SM(12) -> gate card y = 389
#     pad=SM(12), tf_y = 389 + 12 + 88 = 489, tf_h=32 -> y=[489, 521], x=[366, 646], center=(506, 505)
CONTINUE_BTN_X, CONTINUE_BTN_Y = 1171, 655
DISK_CARD_CENTER_X = 734
DISK_CARD_Y0 = 142
DISK_CARD_PITCH = 66
CONFIRM_INPUT_X, CONFIRM_INPUT_Y = 506, 505
ERASE_INSTALL_BTN_X, ERASE_INSTALL_BTN_Y = 1137, 655

EXPECTED_CHECKS = (
    "host_stage_tar_and_target_disk",
    "guest_e2e_step1_to_step3_select_disk",
    "guest_e2e_step4_account_gui",
    "guest_e2e_step5_review_and_arm_gui",
    "guest_e2e_step6_and_step7_complete_gui",
    "guest_verify_gui_installed_gpt_and_esp",
    "guest_verify_gui_installed_tessera_fsck",
    "guest_verify_gui_installed_config_and_isolation",
    "guest_verify_live_root_untouched",
    "guest_poweroff",
)


def write_evidence(filename, text):
    with open(os.path.join(EVIDENCE_DIR, filename), "w") as lf:
        lf.write(text)


def _paeth(a, b, c):
    p = a + b - c
    pa = abs(p - a)
    pb = abs(p - b)
    pc = abs(p - c)
    if pa <= pb and pa <= pc:
        return a
    if pb <= pc:
        return b
    return c


def _decode_png_rgb_stdlib(png_bytes):
    if len(png_bytes) < 33 or png_bytes[:8] != b"\x89PNG\r\n\x1a\n" or png_bytes[12:16] != b"IHDR":
        raise ValueError(f"invalid PNG header ({len(png_bytes)} B)")
    pw, ph = struct.unpack(">II", png_bytes[16:24])
    bit_depth, color_type, comp, filt, interlace = png_bytes[24:29]
    if pw != 1280 or ph != 720 or bit_depth != 8 or comp != 0 or filt != 0 or interlace != 0:
        raise ValueError(
            f"expected 1280x720 8-bit non-interlaced PNG, got {pw}x{ph} bpp={bit_depth} interlace={interlace}"
        )
    bpp = {0: 1, 2: 3, 4: 2, 6: 4}.get(color_type)
    if bpp is None:
        raise ValueError(f"unsupported PNG color_type={color_type}")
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
    row_bytes = pw * bpp
    stride = 1 + row_bytes
    if len(raw) < stride * ph:
        raise ValueError(f"truncated IDAT ({len(raw)} < {stride * ph})")

    prev = bytearray(row_bytes)
    distinct = set()
    step_y = max(1, ph // 64)
    step_x = max(1, pw // 64)
    for y in range(ph):
        off = y * stride
        ftype = raw[off]
        src = raw[off + 1 : off + 1 + row_bytes]
        cur = bytearray(row_bytes)
        if ftype == 0:
            cur[:] = src
        elif ftype == 1:
            for i in range(row_bytes):
                a = cur[i - bpp] if i >= bpp else 0
                cur[i] = (src[i] + a) & 0xFF
        elif ftype == 2:
            for i in range(row_bytes):
                cur[i] = (src[i] + prev[i]) & 0xFF
        elif ftype == 3:
            for i in range(row_bytes):
                a = cur[i - bpp] if i >= bpp else 0
                cur[i] = (src[i] + ((a + prev[i]) >> 1)) & 0xFF
        elif ftype == 4:
            for i in range(row_bytes):
                a = cur[i - bpp] if i >= bpp else 0
                b = prev[i]
                c = prev[i - bpp] if i >= bpp else 0
                cur[i] = (src[i] + _paeth(a, b, c)) & 0xFF
        else:
            raise ValueError(f"unknown PNG filter type {ftype} at row {y}")

        if y % step_y == 0:
            for x in range(0, pw, step_x):
                p = x * bpp
                if bpp >= 3:
                    distinct.add((cur[p], cur[p + 1], cur[p + 2]))
                else:
                    distinct.add((cur[p], cur[p], cur[p]))
        prev = cur
    return pw, ph, len(distinct)


def check_png_1280x720_non_blank(png_bytes, out_path=None):
    if len(png_bytes) < 33 or png_bytes[:8] != b"\x89PNG\r\n\x1a\n" or png_bytes[12:16] != b"IHDR":
        return False, f"invalid PNG header ({len(png_bytes)} B)"
    pw, ph = struct.unpack(">II", png_bytes[16:24])
    bit_depth = png_bytes[24]
    if pw != 1280 or ph != 720 or bit_depth != 8:
        return False, f"expected 1280x720 8-bit PNG, got {pw}x{ph} bpp={bit_depth}"

    try:
        from PIL import Image  # type: ignore

        with Image.open(io.BytesIO(png_bytes)) as img:
            if img.size != (1280, 720):
                return False, f"PIL size mismatch: {img.size}"
            rgb = img.convert("RGB")
            px = rgb.tobytes()
            step_y = max(1, ph // 64)
            step_x = max(1, pw // 64)
            distinct = set()
            for y in range(0, ph, step_y):
                row_off = y * pw * 3
                for x in range(0, pw, step_x):
                    o = row_off + x * 3
                    distinct.add((px[o], px[o + 1], px[o + 2]))
            n_colors = len(distinct)
    except Exception:
        try:
            pw, ph, n_colors = _decode_png_rgb_stdlib(png_bytes)
        except Exception as exc:
            return False, f"PNG decode error: {exc}"

    dst_s = f" -> {out_path}" if out_path else ""
    if n_colors < 16:
        return False, f"blank/uniform PNG {pw}x{ph} (only {n_colors} colors; need >= 16)"
    return True, f"{pw}x{ph} non-blank ({n_colors} colors, {len(png_bytes)} B){dst_s}"


def hid_type_lines(text):
    """Encode ASCII text into `FRESCOD_INPUT_SOCK` KEY press/release lines per pergola/src/input.rs:140."""
    digits = {
        "1": 0x1E, "2": 0x1F, "3": 0x20, "4": 0x21, "5": 0x22,
        "6": 0x23, "7": 0x24, "8": 0x25, "9": 0x26, "0": 0x27,
    }
    lines = []
    for ch in text:
        if "a" <= ch <= "z":
            usage = 0x04 + (ord(ch) - ord("a"))
            mods = 0x00
        elif "A" <= ch <= "Z":
            usage = 0x04 + (ord(ch) - ord("A"))
            mods = 0x02  # Left Shift per pergola/src/input.rs:128
        elif ch in digits:
            usage = digits[ch]
            mods = 0x00
        elif ch == " ":
            usage = 0x2C
            mods = 0x00
        elif ch == "-":
            usage = 0x2D
            mods = 0x00
        elif ch == "_":
            usage = 0x2D
            mods = 0x02
        else:
            raise ValueError(f"unsupported HID character {ch!r} in {text!r}")
        if mods:
            lines.append(f"KEY 0x{usage:02X} 1 0x{mods:02X}")
            lines.append(f"KEY 0x{usage:02X} 0 0x{mods:02X}")
        else:
            lines.append(f"KEY 0x{usage:02X} 1")
            lines.append(f"KEY 0x{usage:02X} 0")
    return "\\n".join(lines) + "\\n"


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


def extract_b64_png(text, begin_tok="__PNG_BEGIN__", end_tok="__PNG_END__"):
    m = re.search(re.escape(begin_tok) + r"\r?\n(.*?)\r?\n" + re.escape(end_tok), text, re.S)
    if not m:
        return None
    raw_b64 = re.sub(r"\s+", "", m.group(1))
    if not raw_b64:
        return None
    return base64.b64decode(raw_b64)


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


def add_dir_to_tar(tf, arcname, mode):
    ti = tarfile.TarInfo(name=arcname)
    ti.type = tarfile.DIRTYPE
    ti.mode = mode
    ti.uid = 0
    ti.gid = 0
    ti.mtime = 1700000000
    tf.addfile(ti)


def add_bytes_to_tar(tf, arcname, data, mode):
    ti = tarfile.TarInfo(name=arcname)
    ti.type = tarfile.REGTYPE
    ti.size = len(data)
    ti.mode = mode
    ti.uid = 0
    ti.gid = 0
    ti.mtime = 1700000000
    tf.addfile(ti, io.BytesIO(data))


results = {}
active_proc = None
lock_fd = None

try:
    # ── Check 2: host_stage_tar_and_target_disk ──
    with tempfile.TemporaryDirectory(prefix="conditor-e2e-stage-") as td:
        bin_map = [
            ("conditord", CONDITORD_BIN),
            ("atrium-install", INSTALL_GUI_BIN),
            ("atrium-install-tui", INSTALL_TUI_BIN),
            ("frescod", FRESCOD_BIN),
            ("mkfs-tessera", MKFS_TESSERA_BIN),
            ("tessera-fsck", TESSERA_FSCK_BIN),
        ]

        # Build minimal valid base OS payload tar + MANIFEST.sha256 (explicitly
        # omitting conditord and etc/atrium/live-media*).
        payload_tar_path = os.path.join(td, "base-e2e.tar")
        with tarfile.open(payload_tar_path, "w") as ptf:
            for dname, dmode in [
                ("boot", 0o755),
                ("boot/kernel", 0o755),
                ("etc", 0o755),
                ("etc/atrium", 0o755),
                ("etc/rc.d", 0o755),
                ("usr", 0o755),
                ("usr/local", 0o755),
                ("usr/local/bin", 0o755),
                ("var", 0o755),
                ("var/db", 0o755),
                ("var/db/atrium", 0o755),
                ("tmp", 0o1777),
                ("root", 0o700),
            ]:
                add_dir_to_tar(ptf, dname, dmode)
            add_bytes_to_tar(
                ptf,
                "etc/atrium/release-marker",
                b"conditor-full-gui-e2e-v1\n",
                0o644,
            )
            if TESSERA_KMOD and os.path.isfile(TESSERA_KMOD):
                ptf.add(TESSERA_KMOD, arcname="boot/kernel/tessera_fs.ko")

        with open(payload_tar_path, "rb") as pf:
            payload_sha = hashlib.sha256(pf.read()).hexdigest()
        manifest_path = os.path.join(td, "MANIFEST.sha256")
        with open(manifest_path, "w") as mf:
            mf.write(f"{payload_sha}  base-e2e.tar\n")

        with tarfile.open(STAGE_TAR, "w") as tf:
            for arcname, hostpath in bin_map:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
                os.chmod(dst, 0o755)
                tf.add(dst, arcname=arcname)

            tf.add(payload_tar_path, arcname="payload/base-e2e.tar")
            tf.add(manifest_path, arcname="payload/MANIFEST.sha256")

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

    subprocess.run(["truncate", "-s", str(DISK_SIZE_BYTES), TARGET_RAW], check=True)
    results["host_stage_tar_and_target_disk"] = (
        0,
        f"6 stripped bins + payload/base-e2e.tar (sha256={payload_sha[:12]}) + MANIFEST.sha256 + fonts -> stage_tar={os.path.getsize(STAGE_TAR)}B; target=6GiB sparse",
    )

    lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
    fcntl.flock(lock_fd, fcntl.LOCK_EX)

    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    vm_cmd = [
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

    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        active_proc = proc
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(ROOT_PROMPT_RX, 60, start_pos=p)

        GATE_DIR = "/root/conditor-e2e-gate"
        RUN_DIR = f"{GATE_DIR}/run"
        PAYLOAD_DIR = "/atrium/install-payload"
        SOCK = "/atrium/sockets/installer/conditord.sock"
        MARKER = "/etc/atrium/live-media.marker"
        LIVE_SENTINEL = "/etc/atrium/e2e-live-root-marker"

        # Stage tools, fonts, _installer account, live markers, /atrium/install-payload,
        # and tessera_fs.ko on guest local disk.
        prep_cmd = (
            f"rm -rf {GATE_DIR} {PAYLOAD_DIR}; "
            f"mkdir -m 0700 -p {GATE_DIR} {RUN_DIR} {GATE_DIR}/mnt-target {GATE_DIR}/mnt-esp && "
            f"mkdir -m 0755 -p {PAYLOAD_DIR} /usr/local/bin /etc/atrium /atrium/sockets/installer "
            f"/usr/share/fonts/atrium/phosphor /usr/share/fonts/atrium/ibm-plex /usr/local/share/fonts/ibm-plex && "
            f"tar xf /dev/vtbd1 -C {GATE_DIR} && "
            f"cp {GATE_DIR}/mkfs-tessera {GATE_DIR}/tessera-fsck /usr/local/bin/ && "
            f"chmod 0755 /usr/local/bin/mkfs-tessera /usr/local/bin/tessera-fsck && "
            f"cp {GATE_DIR}/fonts/phosphor/Phosphor.ttf /usr/share/fonts/atrium/phosphor/Phosphor.ttf && "
            f"cp {GATE_DIR}/fonts/phosphor/Phosphor.ttf /usr/local/share/fonts/ibm-plex/Phosphor.ttf && "
            f"(cp {GATE_DIR}/fonts/ibm-plex/*.ttf /usr/share/fonts/atrium/ibm-plex/ 2>/dev/null || true) && "
            f"(cp {GATE_DIR}/fonts/ibm-plex/*.ttf /usr/local/share/fonts/ibm-plex/ 2>/dev/null || true) && "
            f"(pw groupshow _installer >/dev/null 2>&1 || pw groupadd _installer) && "
            f"(pw usershow _installer >/dev/null 2>&1 || pw useradd _installer -g _installer -d /nonexistent -s /usr/sbin/nologin) && "
            f"printf 'mode=live-installer\\narch=arm64\\n' > {MARKER} && cp {MARKER} /etc/atrium/live-media && "
            f"printf 'e2e-live-root-untouched-sentinel-v1\\n' > {LIVE_SENTINEL} && "
            f"cp {GATE_DIR}/payload/base-e2e.tar {GATE_DIR}/payload/MANIFEST.sha256 {PAYLOAD_DIR}/ && "
            f"actual_psha=$(sha256 -q {PAYLOAD_DIR}/base-e2e.tar) && "
            f"expect_psha=$(awk '{{print $1; exit}}' {PAYLOAD_DIR}/MANIFEST.sha256) && "
            f"test \"$actual_psha\" = \"$expect_psha\" && "
            f"(kldstat -q -n tessera_fs || kldload tessera_fs || "
            f"(test -f {GATE_DIR}/tessera_fs.ko && kldload {GATE_DIR}/tessera_fs.ko) || true) && "
            f"tess_ok=0; kldstat -q -n tessera_fs && tess_ok=1; "
            f"if [ ! -f /boot/loader.efi ]; then "
            f"  for cand in /boot/loader_lua.efi /boot/boot1.efi; do "
            f"    if [ -f \"$cand\" ]; then cp \"$cand\" /boot/loader.efi; break; fi; "
            f"  done; "
            f"fi; "
            f"lsha=$(sha256 -q /boot/loader.efi 2>/dev/null || echo MISSING); "
            f"lssha=$(sha256 -q {LIVE_SENTINEL} 2>/dev/null || echo MISSING); "
            f"rmnt0=$(mount | awk '$3 == \"/\" {{print}}'); "
            f"printf '\\nLIVE_ROOT_MNT=%s\\nPREP_OK=1 LOADER_SHA=%s LIVE_SENTINEL_SHA=%s TESSERA_LOADED=%s\\n' "
            f"\"$rmnt0\" \"$lsha\" \"$lssha\" \"$tess_ok\""
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 180)
        write_evidence("guest_prep.log", prep_out)
        m_prep = re.search(
            r"^PREP_OK=1 LOADER_SHA=([0-9a-fA-F]+) LIVE_SENTINEL_SHA=([0-9a-fA-F]+) TESSERA_LOADED=(\d+)\r?$",
            prep_out,
            re.M,
        )
        m_lmnt = re.search(r"^LIVE_ROOT_MNT=(.+)\r?$", prep_out, re.M)
        if not m_prep or not m_lmnt:
            raise RuntimeError(f"guest preparation failed: {prep_out[-400:]}")
        guest_loader_sha = m_prep.group(1).lower()
        live_sentinel_sha = m_prep.group(2).lower()
        live_root_mount_line = m_lmnt.group(1).strip()
        tessera_loaded = m_prep.group(3) == "1"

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
            write_evidence("guest_kernel_prep.log", kboot_prep)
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
            write_evidence("guest_kernel_load2.log", k2)
            if not re.search(r"^TESSERA_AFTER_REBOOT=1\r?$", k2, re.M):
                raise RuntimeError(f"tessera_fs.ko still failed after rebooting kernel.atrium: {k2[-400:]}")

        # ── Start real conditord + inspect disks + start headless frescod + real atrium-install ──
        e2e_dir = f"{RUN_DIR}/e2e"
        init_cmd = (
            f"rm -rf {e2e_dir}; mkdir -m 0700 -p {e2e_dir} && cd {e2e_dir} && "
            f"pkill -x atrium-install 2>/dev/null || true; "
            f"pkill -x frescod 2>/dev/null || true; "
            f"pkill -x conditord 2>/dev/null || true; "
            f"rm -f {SOCK}; "
            f"daemon -f -o {e2e_dir}/conditord.log {GATE_DIR}/conditord "
            f"--socket {SOCK} --live-marker {MARKER} </dev/null; "
            f"i=0; while [ $i -lt 30 ] && [ ! -S {SOCK} ]; do sleep 1; i=$((i+1)); done; "
            f"if [ ! -S {SOCK} ]; then printf '\\nE2E_INIT=NO_CONDITORD\\n'; cat {e2e_dir}/conditord.log 2>/dev/null || true; else "
            f"  cd_mode=$(stat -f %Lp {SOCK}); cd_grp=$(stat -f %Sg {SOCK}); "
            f"  printf '\\n__DISKS_JSON_BEGIN__\\n'; "
            f"  {GATE_DIR}/atrium-install-tui --socket {SOCK} --list-disks --json; "
            f"  printf '\\n__DISKS_JSON_END__\\n'; "
            f"  env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_OUTPUTS=1280x720 "
            f"  FRESCOD_HEADLESS_PNG={e2e_dir}/screen "
            f"  FRESCOD_SOCK={e2e_dir}/fresco.sock FRESCOD_WM_SOCK={e2e_dir}/wm.sock "
            f"  FRESCOD_INPUT_SOCK={e2e_dir}/inject.sock "
            f"  daemon -f -o {e2e_dir}/frescod.log {GATE_DIR}/frescod </dev/null; "
            f"  i=0; while [ $i -lt 45 ] && {{ [ ! -S {e2e_dir}/fresco.sock ] || [ ! -S {e2e_dir}/inject.sock ]; }}; do "
            f"    sleep 1; i=$((i+1)); "
            f"  done; "
            f"  if [ ! -S {e2e_dir}/fresco.sock ] || [ ! -S {e2e_dir}/inject.sock ]; then "
            f"    printf '\\nE2E_INIT=NO_FRESCOD\\n'; cat {e2e_dir}/frescod.log 2>/dev/null || true; "
            f"  else "
            f"    rm -f {e2e_dir}/screen*.png; "
            f"    env HOME={e2e_dir} FRESCO_SOCKET={e2e_dir}/fresco.sock "
            f"    daemon -f -o {e2e_dir}/app.log {GATE_DIR}/atrium-install --socket {SOCK} </dev/null; "
            f"    i=0; shot=''; "
            f"    while [ $i -lt 30 ]; do "
            f"      shot=$(ls -t {e2e_dir}/screen*.png 2>/dev/null | head -1); "
            f"      if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then sleep 2; break; fi; "
            f"      sleep 1; i=$((i+1)); "
            f"    done; "
            f"    alive=0; pgrep -x atrium-install >/dev/null 2>&1 && alive=1; "
            f"    panicked=0; grep -qi 'panicked' {e2e_dir}/app.log 2>/dev/null && panicked=1; "
            f"    conn_err=0; grep -qi 'failed to connect' {e2e_dir}/app.log 2>/dev/null && conn_err=1; "
            f"    shot=$(ls -t {e2e_dir}/screen*.png 2>/dev/null | head -1); "
            f"    printf '\\nE2E_INIT=DONE CD_MODE=%s CD_GRP=%s ALIVE=%s PANICKED=%s CONN_ERR=%s SHOT=%s\\n' "
            f"      \"$cd_mode\" \"$cd_grp\" \"$alive\" \"$panicked\" \"$conn_err\" \"$shot\"; "
            f"    if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then "
            f"      cp \"$shot\" {e2e_dir}/step1-welcome.png && "
            f"      printf '__PNG_BEGIN__\\n'; b64encode {e2e_dir}/step1-welcome.png dummy | sed '1d;$d'; printf '__PNG_END__\\n'; "
            f"    fi; "
            f"  fi; "
            f"fi"
        )
        init_out = send_cmd(proc, reader, init_cmd, "E2EINIT", 180)
        write_evidence("guest_e2e_init.log", init_out)

        m_init = re.search(
            r"^E2E_INIT=DONE CD_MODE=(\d+) CD_GRP=(\S+) ALIVE=(\d+) PANICKED=(\d+) CONN_ERR=(\d+) SHOT=(\S*)\r?$",
            init_out,
            re.M,
        )
        dlist = extract_json_block(init_out, "__DISKS_JSON_BEGIN__", "__DISKS_JSON_END__")
        live_dev = None
        target_dev = None
        target_idx = None
        if isinstance(dlist, dict):
            for idx, d in enumerate(dlist.get("disks", [])):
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
                        target_idx = idx

        s1_png = extract_b64_png(init_out)
        sha_s1 = hashlib.sha256(s1_png).hexdigest() if s1_png else None
        init_ok = bool(
            m_init
            and m_init.group(1) == "660"
            and m_init.group(2) == "_installer"
            and m_init.group(3) == "1"
            and m_init.group(4) == "0"
            and m_init.group(5) == "0"
            and s1_png
            and check_png_1280x720_non_blank(s1_png)[0]
            and live_dev
            and target_dev
            and target_idx is not None
        )

        def inject_and_capture(tag, inject_lines, out_name, wait_after_s=2):
            cmd = (
                f"rm -f {e2e_dir}/screen*.png; "
                f"printf '{inject_lines}' | nc -w 3 -N -U {e2e_dir}/inject.sock; "
                f"inj_rc=$?; "
                f"i=0; shot=''; "
                f"while [ $i -lt 30 ]; do "
                f"  shot=$(ls -t {e2e_dir}/screen*.png 2>/dev/null | head -1); "
                f"  if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then sleep {wait_after_s}; break; fi; "
                f"  sleep 1; i=$((i+1)); "
                f"done; "
                f"alive=0; pgrep -x atrium-install >/dev/null 2>&1 && alive=1; "
                f"panicked=0; grep -qi 'panicked' {e2e_dir}/app.log 2>/dev/null && panicked=1; "
                f"conn_err=0; grep -qi 'failed to connect' {e2e_dir}/app.log 2>/dev/null && conn_err=1; "
                f"shot=$(ls -t {e2e_dir}/screen*.png 2>/dev/null | head -1); "
                f"printf '\\nINJECT_DONE TAG=%s INJ_RC=%s ALIVE=%s PANICKED=%s CONN_ERR=%s SHOT=%s\\n' "
                f"  '{tag}' \"$inj_rc\" \"$alive\" \"$panicked\" \"$conn_err\" \"$shot\"; "
                f"if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then "
                f"  cp \"$shot\" {e2e_dir}/{out_name} && "
                f"  printf '__PNG_BEGIN__\\n'; b64encode {e2e_dir}/{out_name} dummy | sed '1d;$d'; printf '__PNG_END__\\n'; "
                f"fi"
            )
            return send_cmd(proc, reader, cmd, f"INJ_{tag}", 120)

        def parse_inject_result(out, tag):
            m = re.search(
                rf"^INJECT_DONE TAG={re.escape(tag)} INJ_RC=(\d+) ALIVE=(\d+) PANICKED=(\d+) CONN_ERR=(\d+) SHOT=(\S*)\r?$",
                out,
                re.M,
            )
            ok_flag = bool(
                m
                and m.group(1) == "0"
                and m.group(2) == "1"
                and m.group(3) == "0"
                and m.group(4) == "0"
            )
            return ok_flag, m, extract_b64_png(out)

        # ── Check 3: guest_e2e_step1_to_step3_select_disk ──
        s3_ok = False
        sha_s3 = None
        if init_ok:
            # Click Continue Step 1 -> Step 2 (Hardware)
            c12_out = inject_and_capture(
                "STEP1_2",
                f"MOVE {CONTINUE_BTN_X} {CONTINUE_BTN_Y}\\nBTN 1 1\\nBTN 1 0\\n",
                "step2-hardware.png",
            )
            write_evidence("step1_to_step2.log", c12_out)
            ok12, m12, png12 = parse_inject_result(c12_out, "STEP1_2")
            sha_s2 = hashlib.sha256(png12).hexdigest() if png12 else None

            if ok12 and png12 and sha_s2 != sha_s1:
                # Click Continue Step 2 -> Step 3 (Disks)
                c23_out = inject_and_capture(
                    "STEP2_3",
                    f"MOVE {CONTINUE_BTN_X - 2} {CONTINUE_BTN_Y}\\nMOVE {CONTINUE_BTN_X} {CONTINUE_BTN_Y}\\nBTN 1 1\\nBTN 1 0\\n",
                    "step3-before-select.png",
                )
                write_evidence("step2_to_step3.log", c23_out)
                ok23, m23, png23 = parse_inject_result(c23_out, "STEP2_3")
                sha_s3_pre = hashlib.sha256(png23).hexdigest() if png23 else None

                if ok23 and png23 and sha_s3_pre != sha_s2:
                    # Click target_dev DiskCard (card #3 / vtbd2 at y=142 + idx*66 = 274)
                    card_y = DISK_CARD_Y0 + target_idx * DISK_CARD_PITCH
                    sel_out = inject_and_capture(
                        "SELECT_DISK",
                        f"MOVE {DISK_CARD_CENTER_X} {card_y}\\nBTN 1 1\\nBTN 1 0\\n",
                        "e2e-step3-disk-selected.png",
                    )
                    write_evidence("step3_select_disk.log", sel_out)
                    ok_sel, m_sel, png_s3 = parse_inject_result(sel_out, "SELECT_DISK")
                    if ok_sel and png_s3:
                        s3_host = os.path.join(EVIDENCE_DIR, "e2e-step3-disk-selected.png")
                        with open(s3_host, "wb") as pf:
                            pf.write(png_s3)
                        valid_p3, note_p3 = check_png_1280x720_non_blank(png_s3, s3_host)
                        sha_s3 = hashlib.sha256(png_s3).hexdigest()
                        if valid_p3 and sha_s3 not in (sha_s1, sha_s2, sha_s3_pre):
                            s3_ok = True
                            s3_note = (
                                f"Step 1->2->3; clicked {target_dev} card#{target_idx + 1} "
                                f"at ({DISK_CARD_CENTER_X},{card_y}), sha={sha_s3[:12]}; {note_p3}"
                            )
                        else:
                            s3_note = f"Step 3 selected PNG invalid or unchanged: {note_p3}"
                    else:
                        s3_note = f"Step 3 disk click failed: {m_sel.group(0) if m_sel else sel_out[-200:]}"
                else:
                    s3_note = f"Step 2->3 failed: {m23.group(0) if m23 else c23_out[-200:]}"
            else:
                s3_note = f"Step 1->2 failed: {m12.group(0) if m12 else c12_out[-200:]}"
        else:
            s3_note = f"E2E init failed (live={live_dev}, target={target_dev}, idx={target_idx}, init={m_init.group(0) if m_init else init_out[-200:]})"
        results["guest_e2e_step1_to_step3_select_disk"] = (0 if s3_ok else 1, s3_note)

        # ── Check 4: guest_e2e_step4_account_gui ──
        s4_ok = False
        sha_s4 = None
        if s3_ok:
            c34_out = inject_and_capture(
                "STEP3_4",
                f"MOVE {CONTINUE_BTN_X} {CONTINUE_BTN_Y}\\nBTN 1 1\\nBTN 1 0\\n",
                "e2e-step4-account.png",
            )
            write_evidence("step3_to_step4.log", c34_out)
            ok34, m34, png_s4 = parse_inject_result(c34_out, "STEP3_4")
            if ok34 and png_s4:
                s4_host = os.path.join(EVIDENCE_DIR, "e2e-step4-account.png")
                with open(s4_host, "wb") as pf:
                    pf.write(png_s4)
                valid_p4, note_p4 = check_png_1280x720_non_blank(png_s4, s4_host)
                sha_s4 = hashlib.sha256(png_s4).hexdigest()
                if valid_p4 and sha_s4 not in (sha_s1, sha_s2, sha_s3):
                    s4_ok = True
                    s4_note = (
                        f"Continue Step 3->4 enabled (PartitionMode::Erase on {target_dev}); "
                        f"defaults valid (atrium/atrium-pc/UTC/us); sha={sha_s4[:12]}; {note_p4}"
                    )
                else:
                    s4_note = f"Step 4 PNG invalid or unchanged from Step 3: {note_p4}"
            else:
                s4_note = f"Step 3->4 click failed: {m34.group(0) if m34 else c34_out[-200:]}"
        else:
            s4_note = "skipped because Step 1->3 disk selection failed"
        results["guest_e2e_step4_account_gui"] = (0 if s4_ok else 1, s4_note)

        # ── Check 5: guest_e2e_step5_review_and_arm_gui ──
        s5_ok = False
        sha_s5 = None
        phrase = f"ERASE {target_dev}" if target_dev else "ERASE vtbd2"
        if s4_ok:
            # Click Review Plan (Continue CTA slot) Step 4 -> Step 5 and wait for ValidatePlan
            c45_out = inject_and_capture(
                "STEP4_5",
                f"MOVE {CONTINUE_BTN_X - 2} {CONTINUE_BTN_Y}\\nMOVE {CONTINUE_BTN_X} {CONTINUE_BTN_Y}\\nBTN 1 1\\nBTN 1 0\\n",
                "step5-unarmed.png",
                wait_after_s=3,
            )
            write_evidence("step4_to_step5.log", c45_out)
            ok45, m45, png_s5_pre = parse_inject_result(c45_out, "STEP4_5")
            sha_s5_pre = hashlib.sha256(png_s5_pre).hexdigest() if png_s5_pre else None

            if ok45 and png_s5_pre and sha_s5_pre != sha_s4:
                # Click confirm_input TextField at (506, 505), pause briefly, then type "ERASE <target_dev>"
                key_seq = hid_type_lines(phrase)
                arm_cmd = (
                    f"rm -f {e2e_dir}/screen*.png; "
                    f"printf 'MOVE {CONFIRM_INPUT_X} {CONFIRM_INPUT_Y}\\nBTN 1 1\\nBTN 1 0\\n' | nc -w 3 -N -U {e2e_dir}/inject.sock; "
                    f"rc_clk=$?; sleep 1; "
                    f"printf '{key_seq}' | nc -w 3 -N -U {e2e_dir}/inject.sock; "
                    f"rc_key=$?; "
                    f"i=0; shot=''; "
                    f"while [ $i -lt 30 ]; do "
                    f"  shot=$(ls -t {e2e_dir}/screen*.png 2>/dev/null | head -1); "
                    f"  if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then sleep 2; break; fi; "
                    f"  sleep 1; i=$((i+1)); "
                    f"done; "
                    f"alive=0; pgrep -x atrium-install >/dev/null 2>&1 && alive=1; "
                    f"panicked=0; grep -qi 'panicked' {e2e_dir}/app.log 2>/dev/null && panicked=1; "
                    f"conn_err=0; grep -qi 'failed to connect' {e2e_dir}/app.log 2>/dev/null && conn_err=1; "
                    f"shot=$(ls -t {e2e_dir}/screen*.png 2>/dev/null | head -1); "
                    f"printf '\\nINJECT_DONE TAG=ARM INJ_RC=%s ALIVE=%s PANICKED=%s CONN_ERR=%s SHOT=%s\\n' "
                    f"  \"$((rc_clk + rc_key))\" \"$alive\" \"$panicked\" \"$conn_err\" \"$shot\"; "
                    f"if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then "
                    f"  cp \"$shot\" {e2e_dir}/e2e-step5-review-armed.png && "
                    f"  printf '__PNG_BEGIN__\\n'; b64encode {e2e_dir}/e2e-step5-review-armed.png dummy | sed '1d;$d'; printf '__PNG_END__\\n'; "
                    f"fi"
                )
                arm_out = send_cmd(proc, reader, arm_cmd, "STEP5_ARM", 120)
                write_evidence("step5_arm.log", arm_out)
                ok_arm, m_arm, png_s5 = parse_inject_result(arm_out, "ARM")
                if ok_arm and png_s5:
                    s5_host = os.path.join(EVIDENCE_DIR, "e2e-step5-review-armed.png")
                    with open(s5_host, "wb") as pf:
                        pf.write(png_s5)
                    valid_p5, note_p5 = check_png_1280x720_non_blank(png_s5, s5_host)
                    sha_s5 = hashlib.sha256(png_s5).hexdigest()
                    if valid_p5 and sha_s5 not in (sha_s4, sha_s5_pre):
                        s5_ok = True
                        s5_note = (
                            f"clicked confirm_input ({CONFIRM_INPUT_X},{CONFIRM_INPUT_Y}), "
                            f"typed {phrase!r} via HID, sha={sha_s5[:12]}; {note_p5}"
                        )
                    else:
                        s5_note = f"Step 5 armed PNG invalid or unchanged: {note_p5}"
                else:
                    s5_note = f"Step 5 confirm_input click/type failed: {m_arm.group(0) if m_arm else arm_out[-200:]}"
            else:
                s5_note = f"Step 4->5 Review navigation failed: {m45.group(0) if m45 else c45_out[-200:]}"
        else:
            s5_note = "skipped because Step 4 account step failed"
        results["guest_e2e_step5_review_and_arm_gui"] = (0 if s5_ok else 1, s5_note)

        # ── Check 6: guest_e2e_step6_and_step7_complete_gui ──
        s7_ok = False
        if s5_ok:
            exec_cmd = (
                f"rm -f {e2e_dir}/screen*.png; "
                f"printf 'MOVE {ERASE_INSTALL_BTN_X} {ERASE_INSTALL_BTN_Y}\\nBTN 1 1\\nBTN 1 0\\n' | nc -w 3 -N -U {e2e_dir}/inject.sock; "
                f"inj_rc=$?; "
                f"i=0; final_st='Timeout'; "
                f"while [ $i -lt 300 ]; do "
                f"  st=$({GATE_DIR}/atrium-install-tui --socket {SOCK} --status 2>/dev/null || echo 'ERROR'); "
                f"  case \"$st\" in "
                f"    *'State: Completed'*) final_st='Completed'; break ;; "
                f"    *'State: Failed'*) final_st=\"$st\"; break ;; "
                f"    *'State: Cancelled'*) final_st=\"$st\"; break ;; "
                f"  esac; "
                f"  sleep 1; i=$((i+1)); "
                f"done; "
                f"sleep 3; "
                f"alive=0; pgrep -x atrium-install >/dev/null 2>&1 && alive=1; "
                f"panicked=0; grep -qi 'panicked' {e2e_dir}/app.log 2>/dev/null && panicked=1; "
                f"conn_err=0; grep -qi 'failed to connect' {e2e_dir}/app.log 2>/dev/null && conn_err=1; "
                f"printf '\\n__FINAL_STATUS_JSON_BEGIN__\\n'; "
                f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --status --json 2>/dev/null || true; "
                f"printf '\\n__FINAL_STATUS_JSON_END__\\n'; "
                f"shot=$(ls -t {e2e_dir}/screen*.png 2>/dev/null | head -1); "
                f"printf '\\nE2E_EXEC INJ_RC=%s FINAL=%s ALIVE=%s PANICKED=%s CONN_ERR=%s SHOT=%s\\n' "
                f"  \"$inj_rc\" \"$final_st\" \"$alive\" \"$panicked\" \"$conn_err\" \"$shot\"; "
                f"if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then "
                f"  cp \"$shot\" {e2e_dir}/e2e-step7-complete.png && "
                f"  printf '__PNG_BEGIN__\\n'; b64encode {e2e_dir}/e2e-step7-complete.png dummy | sed '1d;$d'; printf '__PNG_END__\\n'; "
                f"fi"
            )
            exec_out = send_cmd(proc, reader, exec_cmd, "STEP6_7", 360)
            write_evidence("step6_and_step7_complete.log", exec_out)
            m_ex = re.search(
                r"^E2E_EXEC INJ_RC=(\d+) FINAL=(\S+) ALIVE=(\d+) PANICKED=(\d+) CONN_ERR=(\d+) SHOT=(\S*)\r?$",
                exec_out,
                re.M,
            )
            st_json = extract_json_block(exec_out, "__FINAL_STATUS_JSON_BEGIN__", "__FINAL_STATUS_JSON_END__")
            png_s7 = extract_b64_png(exec_out)
            if (
                m_ex
                and m_ex.group(1) == "0"
                and m_ex.group(2) == "Completed"
                and m_ex.group(3) == "1"
                and m_ex.group(4) == "0"
                and m_ex.group(5) == "0"
                and isinstance(st_json, dict)
                and st_json.get("state") == "Completed"
                and int(st_json.get("percent", 0)) == 100
                and png_s7
            ):
                s7_host = os.path.join(EVIDENCE_DIR, "e2e-step7-complete.png")
                with open(s7_host, "wb") as pf:
                    pf.write(png_s7)
                valid_p7, note_p7 = check_png_1280x720_non_blank(png_s7, s7_host)
                sha_s7 = hashlib.sha256(png_s7).hexdigest()
                if valid_p7 and sha_s7 != sha_s5:
                    s7_ok = True
                    s7_note = (
                        f"clicked Erase & Install ({ERASE_INSTALL_BTN_X},{ERASE_INSTALL_BTN_Y}); "
                        f"conditord Completed 100%; sha={sha_s7[:12]} != Step5; {note_p7}"
                    )
                else:
                    s7_note = f"Step 7 PNG invalid or matched Step 5: {note_p7}"
            else:
                s7_note = f"GUI install execution failed: {m_ex.group(0) if m_ex else exec_out[-250:]}"
        else:
            s7_note = "skipped because Step 5 arming failed"
        results["guest_e2e_step6_and_step7_complete_gui"] = (0 if s7_ok else 1, s7_note)

        # Stop GUI/compositor/daemon cleanly and archive their logs before partition checks.
        daemon_logs = send_cmd(
            proc,
            reader,
            f"pkill -x atrium-install 2>/dev/null || true; sleep 1; "
            f"pkill -x frescod 2>/dev/null || true; sleep 1; "
            f"pkill -x conditord 2>/dev/null || true; "
            f"printf '\\n__CONDITORD_LOG__\\n'; cat {e2e_dir}/conditord.log 2>/dev/null || true; "
            f"printf '\\n__FRESCOD_LOG__\\n'; cat {e2e_dir}/frescod.log 2>/dev/null || true; "
            f"printf '\\n__APP_LOG__\\n'; cat {e2e_dir}/app.log 2>/dev/null || true",
            "DAEMONLOGS",
            60,
        )
        write_evidence("gui_e2e_daemons.log", daemon_logs)

        # ── Check 7: guest_verify_gui_installed_gpt_and_esp ──
        if s7_ok and target_dev:
            gpt_esp_cmd = (
                f"gpart show -l {target_dev}; "
                f"p1_info=$(gpart show {target_dev} | awk '$3 == \"1\" {{print $1, $4}}'); "
                f"p2_info=$(gpart show {target_dev} | awk '$3 == \"2\" {{print $1, $4}}'); "
                f"esp_bytes=$(diskinfo /dev/{target_dev}p1 | awk '{{print $3}}'); "
                f"lbl=$(gpart list {target_dev} | awk '/label:/ {{print $2}}' | grep -E '^atrium-[0-9a-f]{{8}}$' | head -1); "
                f"fsck_msdosfs -n /dev/{target_dev}p1 > {RUN_DIR}/fsck-esp.log 2>&1; "
                f"msdos_rc=$?; cat {RUN_DIR}/fsck-esp.log; "
                f"asha=MISSING; fsha=MISSING; tmps=99; mnt_rc=1; "
                f"if mount -t msdosfs -o ro /dev/{target_dev}p1 {GATE_DIR}/mnt-esp; then "
                f"  mnt_rc=0; "
                f"  asha=$(sha256 -q {GATE_DIR}/mnt-esp/EFI/atrium/loader.efi 2>/dev/null || echo MISSING); "
                f"  fsha=$(sha256 -q {GATE_DIR}/mnt-esp/EFI/BOOT/BOOTAA64.EFI 2>/dev/null || echo MISSING); "
                f"  tmps=$(find {GATE_DIR}/mnt-esp -name '*.tmp' | wc -l | tr -d ' '); "
                f"  umount {GATE_DIR}/mnt-esp || mnt_rc=1; "
                f"fi; "
                f"printf '\\nGPT_ESP P1=[%s] P2=[%s] ESP_BYTES=%s LBL=%s MSDOS_RC=%s MNT_RC=%s ATRIUM=%s BOOTAA64=%s TMPS=%s\\n' "
                f"\"$p1_info\" \"$p2_info\" \"$esp_bytes\" \"$lbl\" \"$msdos_rc\" \"$mnt_rc\" \"$asha\" \"$fsha\" \"$tmps\""
            )
            gpt_esp_out = send_cmd(proc, reader, gpt_esp_cmd, "GPTESP", 120)
            write_evidence("guest_verify_gpt_and_esp.log", gpt_esp_out)
            m_ge = re.search(
                r"^GPT_ESP P1=\[(\d+) ([^\]]+)\] P2=\[(\d+) ([^\]]+)\] ESP_BYTES=(\d+) LBL=(\S+) MSDOS_RC=(\d+) MNT_RC=(\d+) ATRIUM=([0-9a-fA-F]+) BOOTAA64=([0-9a-fA-F]+) TMPS=(\d+)\r?$",
                gpt_esp_out,
                re.M,
            )
            ge_ok = bool(
                m_ge
                and int(m_ge.group(1)) % 2048 == 0
                and m_ge.group(2) == "efi"
                and int(m_ge.group(3)) % 2048 == 0
                and int(m_ge.group(5)) >= 512 * MIB
                and re.fullmatch(r"atrium-[0-9a-f]{8}", m_ge.group(6))
                and m_ge.group(7) == "0"
                and m_ge.group(8) == "0"
                and m_ge.group(9).lower() == guest_loader_sha
                and m_ge.group(10).lower() == guest_loader_sha
                and m_ge.group(11) == "0"
            )
            results["guest_verify_gui_installed_gpt_and_esp"] = (
                0 if ge_ok else 1,
                m_ge.group(0) if m_ge else f"GPT/ESP verification failed: {gpt_esp_out[-250:]}",
            )
        else:
            results["guest_verify_gui_installed_gpt_and_esp"] = (
                1,
                "skipped because GUI installation did not complete",
            )

        # ── Check 8: guest_verify_gui_installed_tessera_fsck ──
        if s7_ok and target_dev:
            fsck_cmd = (
                f"/usr/local/bin/tessera-fsck /dev/{target_dev}p2 > {RUN_DIR}/fsck-target.log 2>&1; "
                f"frc=$?; cat {RUN_DIR}/fsck-target.log; "
                f"printf '\\nTESSERA_FSCK_RC=%s\\n' \"$frc\""
            )
            fsck_out = send_cmd(proc, reader, fsck_cmd, "TESSFSCK", 120)
            write_evidence("guest_verify_tessera_fsck.log", fsck_out)
            m_fk = re.search(r"^TESSERA_FSCK_RC=(\d+)\r?$", fsck_out, re.M)
            fk_ok = bool(m_fk and m_fk.group(1) == "0")
            results["guest_verify_gui_installed_tessera_fsck"] = (
                0 if fk_ok else 1,
                f"tessera-fsck /dev/{target_dev}p2 rc={m_fk.group(1) if m_fk else '?'}",
            )
        else:
            results["guest_verify_gui_installed_tessera_fsck"] = (
                1,
                "skipped because GUI installation did not complete",
            )

        # ── Check 9: guest_verify_gui_installed_config_and_isolation ──
        if s7_ok and target_dev:
            cfg_cmd = (
                f"mnt_rc=1; rmode=0; hw_ok=0; oobe_m=0; oobe_u=0; oobe_h=0; "
                f"gs_m=0; gs_ok=0; rc_gpu=0; rc_dump=0; rc_zram=0; rc_cond=99; "
                f"cond_abs=0; live_abs=0; rel_ok=0; umnt_rc=1; "
                f"if mount -t tessera -o ro /dev/{target_dev}p2 {GATE_DIR}/mnt-target; then "
                f"  mnt_rc=0; "
                f"  rmode=$(stat -f %Lp {GATE_DIR}/mnt-target 2>/dev/null || echo 0); "
                f"  hw_ok=$(grep -c 'safe_driver = \"atrium_bootfb\"' {GATE_DIR}/mnt-target/etc/atrium/hardware.toml || true); "
                f"  oobe_m=$(stat -f %Lp {GATE_DIR}/mnt-target/var/db/atrium/oobe-pending.toml 2>/dev/null || echo 0); "
                f"  oobe_u=$(grep -c '^username = \"atrium\"$' {GATE_DIR}/mnt-target/var/db/atrium/oobe-pending.toml || true); "
                f"  oobe_h=$(grep -c '^hostname = \"atrium-pc\"$' {GATE_DIR}/mnt-target/var/db/atrium/oobe-pending.toml || true); "
                f"  gs_m=$(stat -f %Lp {GATE_DIR}/mnt-target/var/db/atrium/gpu-trial.state 2>/dev/null || echo 0); "
                f"  gs_ok=$(grep -c '^schema = 1$' {GATE_DIR}/mnt-target/var/db/atrium/gpu-trial.state || true); "
                f"  rc_gpu=$(grep -c '^atrium_gpu_trial_enable=\"YES\"$' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                f"  rc_dump=$(grep -c '^dumpdev=\"NO\"$' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                f"  rc_zram=$(grep -c '^atrium_zram_enable=\"YES\"$' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                f"  rc_cond=$(grep -c 'conditord' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                f"  test ! -e {GATE_DIR}/mnt-target/usr/local/bin/conditord && cond_abs=1; "
                f"  test ! -e {GATE_DIR}/mnt-target/etc/atrium/live-media && "
                f"    test ! -e {GATE_DIR}/mnt-target/etc/atrium/live-media.marker && live_abs=1; "
                f"  rel_ok=$(grep -c '^conditor-full-gui-e2e-v1$' {GATE_DIR}/mnt-target/etc/atrium/release-marker || true); "
                f"  umount {GATE_DIR}/mnt-target && umnt_rc=0; "
                f"fi; "
                f"printf '\\nCFG_CHK MNT=%s UMNT=%s RMODE=%s HW=%s OOBE_M=%s OOBE_U=%s OOBE_H=%s GS_M=%s GS=%s RC_GPU=%s RC_DUMP=%s RC_ZRAM=%s RC_COND=%s COND_ABS=%s LIVE_ABS=%s REL=%s\\n' "
                f"\"$mnt_rc\" \"$umnt_rc\" \"$rmode\" \"$hw_ok\" \"$oobe_m\" \"$oobe_u\" \"$oobe_h\" \"$gs_m\" \"$gs_ok\" \"$rc_gpu\" \"$rc_dump\" \"$rc_zram\" \"$rc_cond\" \"$cond_abs\" \"$live_abs\" \"$rel_ok\""
            )
            cfg_out = send_cmd(proc, reader, cfg_cmd, "CFGCHK", 120)
            write_evidence("guest_verify_config_isolation.log", cfg_out)
            m_cf = re.search(
                r"^CFG_CHK MNT=(\d+) UMNT=(\d+) RMODE=(\d+) HW=(\d+) OOBE_M=(\d+) OOBE_U=(\d+) OOBE_H=(\d+) GS_M=(\d+) GS=(\d+) RC_GPU=(\d+) RC_DUMP=(\d+) RC_ZRAM=(\d+) RC_COND=(\d+) COND_ABS=(\d+) LIVE_ABS=(\d+) REL=(\d+)\r?$",
                cfg_out,
                re.M,
            )
            cf_ok = bool(
                m_cf
                and m_cf.group(1) == "0"
                and m_cf.group(2) == "0"
                and m_cf.group(3) == "755"
                and m_cf.group(4) == "1"
                and m_cf.group(5) == "600"
                and m_cf.group(6) == "1"
                and m_cf.group(7) == "1"
                and m_cf.group(8) == "600"
                and m_cf.group(9) == "1"
                and m_cf.group(10) == "1"
                and m_cf.group(11) == "1"
                and m_cf.group(12) == "1"
                and m_cf.group(13) == "0"
                and m_cf.group(14) == "1"
                and m_cf.group(15) == "1"
                and m_cf.group(16) == "1"
            )
            results["guest_verify_gui_installed_config_and_isolation"] = (
                0 if cf_ok else 1,
                m_cf.group(0) if m_cf else f"installed config/isolation check failed: {cfg_out[-250:]}",
            )
        else:
            results["guest_verify_gui_installed_config_and_isolation"] = (
                1,
                "skipped because GUI installation did not complete",
            )

        # ── Check 10: guest_verify_live_root_untouched ──
        live_cmd = (
            f"lssha=$(sha256 -q {LIVE_SENTINEL} 2>/dev/null || echo MISSING); "
            f"m_ok=0; test -f {MARKER} && m_ok=1; "
            f"rmnt_now=$(mount | awk '$3 == \"/\" {{print}}'); "
            f"printf '\\nLIVE_NOW_MNT=%s\\nLIVE_CHK SENTINEL=%s MARKER=%s\\n' \"$rmnt_now\" \"$lssha\" \"$m_ok\""
        )
        live_out = send_cmd(proc, reader, live_cmd, "LIVECHK", 60)
        write_evidence("guest_verify_live_root_untouched.log", live_out)
        m_lv = re.search(r"^LIVE_CHK SENTINEL=([0-9a-fA-F]+) MARKER=(\d+)\r?$", live_out, re.M)
        m_lm = re.search(r"^LIVE_NOW_MNT=(.+)\r?$", live_out, re.M)
        lv_ok = bool(
            m_lv
            and m_lv.group(1).lower() == live_sentinel_sha
            and m_lv.group(2) == "1"
            and m_lm
            and m_lm.group(1).strip() == live_root_mount_line
        )
        results["guest_verify_live_root_untouched"] = (
            0 if lv_ok else 1,
            f"live root {live_dev or 'vtbd0'} marker sha={live_sentinel_sha[:12]} intact ({live_root_mount_line})"
            if lv_ok
            else f"live root verification failed: {live_out[-200:]}",
        )

        # ── Check 11: guest_poweroff ──
        po_rc, po_note = poweroff_vm(proc, timeout_s=180)
        active_proc = None
        results["guest_poweroff"] = (0 if po_rc == 0 else 1, po_note)
except Exception as exc:
    err_note = f"runner exception: {exc}"
    for key in EXPECTED_CHECKS:
        if key not in results:
            results[key] = (1, err_note)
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
    if lock_fd is not None:
        fcntl.flock(lock_fd, fcntl.LOCK_UN)
        os.close(lock_fd)

cleanup_ok = 0 if (
    not os.path.exists(RUN_RAW)
    and not os.path.exists(TARGET_RAW)
    and not os.path.exists(STAGE_TAR)
) else 1

with open(RESULTS_FILE, "w") as rf:
    for name in EXPECTED_CHECKS:
        rc, summary = results.get(name, (1, "missing check result"))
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
