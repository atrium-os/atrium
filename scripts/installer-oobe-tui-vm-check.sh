#!/bin/sh
# installer-oobe-tui-vm-check.sh: Conditor Wave 8 Track 8B — Live FreeBSD 16
# arm64 HVF Vaahana VM Gate for `atrium-install-tui`, `atrium-oobe` GPU Trial
# Sheet + `--gpu-trial-arm` CLI, and Interactive First-Boot Step 2 Sealing.
# (docs/spec/conditor.md §3, §4.3, §6.2; docs/spec/tpm-boot.md §4; AGENTS.md).
#
# Holds `/private/tmp/vaahana-mac-heavy.lock`, clones `base.raw` with `cp -c`,
# strips & stages cross-built `aarch64-unknown-freebsd` binaries (`conditord`,
# `atrium-install-tui`, `atrium-oobe`, `frescod`, `arcad`, `arca-probe`) and
# Phosphor/IBM Plex fonts via a read-only VirtIO stage tar onto guest local
# disk (never execve off a host share), writes evidence logs and PNGs into
# `scratch/conditor-oobe-tui-gate/`, and verifies in one arm64 HVF VM boot:
#
#   1. prerequisites: `vaahana`, UEFI firmware, `base.raw`, sysroot,
#      `llvm-strip`, fonts, and `sh scripts/build-live-installer.sh --arch arm64 --dry-run`.
#   2. host_stage_tar: strip & stage 6 cross-built binaries + fonts into tar.
#   3. guest_tui_live_probe_and_disks: live `conditord` + `atrium-install-tui`
#      `--probe`, `--probe --json`, `--list-disks`, `--list-disks --json`,
#      `--status --json` validating JSON, `aarch64` UEFI, and live root disk.
#   4. guest_tui_unattended_rejects_live_disk: unattended JSON targeting live
#      root disk (`vtbd0`) fails closed (non-zero) with live root untouched.
#   5. guest_oobe_gpu_trial_keep_interactive: headless `frescod` (560x260) +
#      live `atrium-oobe --gpu-trial --state ...`, captures `gpu-trial-sheet.png`
#      (560x260 non-blank), clicks Keep Accelerated Graphics at (420, 220),
#      asserts exit 0 and `state = "confirmed"`.
#   6. guest_oobe_gpu_trial_revert_interactive: headless `frescod` (560x260) +
#      live `atrium-oobe --gpu-trial --state ...`, clicks Revert to Safe Graphics
#      at (187, 220), asserts exit 2 and `state = "reverted"`.
#   7. guest_oobe_gpu_trial_rearm_cli: `atrium-oobe --gpu-trial-arm --driver
#      atrium_gpu_amd --state ...` -> exit 0, `state = "armed"`; invalid
#      `--driver '../evil;rm'` -> non-zero, latch unchanged.
#   8. guest_oobe_first_boot_step2_interactive: live Tier N `arcad` + headless
#      `frescod` (1280x720) + live `atrium-oobe --first-boot` (NO `--demo`),
#      types matching passcodes via `KEY <hid> <0|1>`, clicks Continue, captures
#      `oobe-step2-recovery-card.png` (1280x720 non-blank, distinct SHA from
#      Step 1), clicks RecoveryKeyCard checkbox + Finish & Seal Vault, asserts
#      exit 0, `oobe-pending.toml` removed, and `arca-probe` unlock succeeds.
#   9. guest_poweroff: clean `shutdown -p now` PSCI SYSTEM_OFF exit.
#  10. __cleanup__: `scripts/disposable-vm-cleanup.py` zero leftover .raw/.tar.
#
# Usage:
#   sh scripts/installer-oobe-tui-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN       default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI      default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW          default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   SYSROOT           default: <repo>/sysroot
#   VAAHANA_LOCK      default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR      default: <repo>/scratch/conditor-oobe-tui-gate
#   LLVM_STRIP        default: /opt/homebrew/opt/llvm/bin/llvm-strip
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,51p' "$0"
            exit 0
            ;;
        *)
            printf 'installer-oobe-tui-vm-check: unknown argument: %s\n' "$1" >&2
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
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/conditor-oobe-tui-gate}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
if [ ! -x "$LLVM_STRIP" ]; then
    LLVM_STRIP="$(command -v llvm-strip 2>/dev/null || true)"
fi

# 10 checks total (exact 1:1 with gate_begin):
#   1. prerequisites (+ build-live-installer.sh --arch arm64 --dry-run)
#   2. host_stage_tar
#   3. guest_tui_live_probe_and_disks
#   4. guest_tui_unattended_rejects_live_disk
#   5. guest_oobe_gpu_trial_keep_interactive
#   6. guest_oobe_gpu_trial_revert_interactive
#   7. guest_oobe_gpu_trial_rearm_cli
#   8. guest_oobe_first_boot_step2_interactive
#   9. guest_poweroff
#  10. __cleanup__
gate_begin installer-oobe-tui-vm-check 10

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -n "$LLVM_STRIP" ] && [ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] \
    || gate_abort "scripts/disposable-vm-cleanup.py missing"
[ -f "$ROOT/scripts/build-live-installer.sh" ] \
    || gate_abort "scripts/build-live-installer.sh missing"
[ -f "$ROOT/fonts/phosphor/Phosphor.ttf" ] \
    || gate_abort "fonts/phosphor/Phosphor.ttf missing"
command -v python3 >/dev/null 2>&1 || gate_abort "python3 missing"

mkdir -p "$EVIDENCE_DIR"
sh "$ROOT/scripts/build-live-installer.sh" --arch arm64 --dry-run \
    > "$EVIDENCE_DIR/build-live-installer-dry-run.log" 2>&1 \
    || gate_abort "scripts/build-live-installer.sh --arch arm64 --dry-run failed"

ok "prerequisites ($ARCH, vaahana, uefi, base.raw, sysroot, llvm-strip, fonts, build-live-installer --dry-run)"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/conditor" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin conditord --bin atrium-install-tui) \
        || gate_abort "cross-build conditord & atrium-install-tui ($RUST_TARGET)"
    (cd "$ROOT/atrium-oobe" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin atrium-oobe) \
        || gate_abort "cross-build atrium-oobe ($RUST_TARGET)"
    (cd "$ROOT/frescod" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin frescod) \
        || gate_abort "cross-build frescod ($RUST_TARGET)"
    (cd "$ROOT/arca/arcad" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin arcad --bin arca-probe) \
        || gate_abort "cross-build arcad & arca-probe ($RUST_TARGET)"
fi

CONDITORD_BIN="$ROOT/conditor/target/$RUST_TARGET/release/conditord"
INSTALL_TUI_BIN="$ROOT/conditor/target/$RUST_TARGET/release/atrium-install-tui"
OOBE_BIN="$ROOT/atrium-oobe/target/$RUST_TARGET/release/atrium-oobe"
FRESCOD_BIN="$ROOT/frescod/target/$RUST_TARGET/release/frescod"
ARCAD_BIN="$ROOT/arca/arcad/target/$RUST_TARGET/release/arcad"
ARCA_PROBE_BIN="$ROOT/arca/arcad/target/$RUST_TARGET/release/arca-probe"

for req_bin in \
    "$CONDITORD_BIN" \
    "$INSTALL_TUI_BIN" \
    "$OOBE_BIN" \
    "$FRESCOD_BIN" \
    "$ARCAD_BIN" \
    "$ARCA_PROBE_BIN"
do
    [ -f "$req_bin" ] || gate_abort "missing cross-built binary: $req_bin (run without --skip-build)"
done

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="conditor-oobe-tui-root-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/conditor-oobe-tui-stage-${RUN_ID}.tar"
RESULTS_FILE="$EVIDENCE_DIR/installer-oobe-tui-results.tsv"
rm -f "$RESULTS_FILE"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" \
        "$RUN_RAW_NAME" >/dev/null 2>&1 || true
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
    "$STAGE_TAR" \
    "$CONDITORD_BIN" \
    "$INSTALL_TUI_BIN" \
    "$OOBE_BIN" \
    "$FRESCOD_BIN" \
    "$ARCAD_BIN" \
    "$ARCA_PROBE_BIN" \
    "$RESULTS_FILE" <<'PY' || py_rc=$?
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
    STAGE_TAR,
    CONDITORD_BIN,
    INSTALL_TUI_BIN,
    OOBE_BIN,
    FRESCOD_BIN,
    ARCAD_BIN,
    ARCA_PROBE_BIN,
    RESULTS_FILE,
) = sys.argv[1:18]

RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "oobe-tui-serial.log")
ROOT_PROMPT_RX = rb"(?:root@[^\r\n]*#|\r?\n# )"

# Exact 560x260 GPU trial sheet coordinates (atrium-oobe/src/gpu_trial_sheet.rs::sheet_layout):
#   card=(0,0,560,260), pad=24, inner_right=536, btn_h=32, btn_y=260-24-32=204 (center y=220)
#   keep=[304..536, 204..236]   -> center (420, 220)
#   revert=[82..292, 204..236]  -> center (187, 220)
GPU_KEEP_X, GPU_KEEP_Y = 420, 220
GPU_REVERT_X, GPU_REVERT_Y = 187, 220

# Exact 1280x720 First-Boot OOBE coordinates
# (atrium-oobe/src/first_boot.rs::first_boot_layout & render_step_passcode;
#  atrium-chrome/src/wizard.rs::RecoveryKeyCard::render;
#  pergola/src/widgets/choice.rs::Checkbox):
#   first_boot_layout(1280, 720):
#     card=(320, 136, 640, 476), pad=24 -> inner_x=344, inner_w=592, btn_y=556, btn_h=32
#     step_a_continue=(720, 556, 216, 32) -> center (828, 572)
#     step_b_finish=(748, 556, 188, 32)   -> center (842, 572)
#     recovery_card=(344, 224, 592, 0)
#   render_step_passcode (line_height::UI_SINGLE_LINE=1.0, text_scale=1.0):
#     y=160 -> +15(hm)+8=183 -> +13(pm)+16=212 -> +44(banner)+24=280 -> +13(l1)+4=297
#     Passcode TextField:         (344, 297, 592, 32) -> center (640, 313)
#     y=297+32+16=345 -> +13(l2)+4=362
#     Confirm Passcode TextField: (344, 362, 592, 32) -> center (640, 378)
#   RecoveryKeyCard(344, 224, 592):
#     pad=space::MD=16 -> inner_x=360, y=240 -> +28(hdr)+12=280 -> +46(1x6 grid)=326
#     -> +12+28(actions)=366 -> +12+1+12(gate)=391
#     Checkbox square: (360, 391, 16, 16) -> center (368, 399)
FB_PASS_X, FB_PASS_Y = 640, 313
FB_CONFIRM_X, FB_CONFIRM_Y = 640, 378
FB_CONTINUE_X, FB_CONTINUE_Y = 828, 572
FB_CHECKBOX_X, FB_CHECKBOX_Y = 368, 399
FB_FINISH_X, FB_FINISH_Y = 842, 572
FB_PASSCODE = "atriumtiern2026a"  # purely lowercase + digits (no Shift modifier needed)

EXPECTED_CHECKS = (
    "host_stage_tar",
    "guest_tui_live_probe_and_disks",
    "guest_tui_unattended_rejects_live_disk",
    "guest_oobe_gpu_trial_keep_interactive",
    "guest_oobe_gpu_trial_revert_interactive",
    "guest_oobe_gpu_trial_rearm_cli",
    "guest_oobe_first_boot_step2_interactive",
    "guest_poweroff",
)


def write_evidence(filename, text):
    with open(os.path.join(EVIDENCE_DIR, filename), "w") as lf:
        lf.write(text)


def hid_for_char(ch):
    """Map lowercase ASCII a-z and digits 0-9 to USB HID usage page 0x07."""
    if "a" <= ch <= "z":
        return 0x04 + (ord(ch) - ord("a"))
    if "1" <= ch <= "9":
        return 0x1E + (ord(ch) - ord("1"))
    if ch == "0":
        return 0x27
    raise ValueError(f"unsupported unshifted char for HID injection: {ch!r}")


def key_lines_for_text(text):
    lines = []
    for ch in text:
        u = hid_for_char(ch)
        lines.append(f"KEY 0x{u:02x} 1")
        lines.append(f"KEY 0x{u:02x} 0")
    return "\n".join(lines)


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


def _decode_png_rgb_stdlib(png_bytes, expected_w, expected_h):
    if len(png_bytes) < 33 or png_bytes[:8] != b"\x89PNG\r\n\x1a\n" or png_bytes[12:16] != b"IHDR":
        raise ValueError(f"invalid PNG header ({len(png_bytes)} B)")
    pw, ph = struct.unpack(">II", png_bytes[16:24])
    bit_depth, color_type, comp, filt, interlace = png_bytes[24:29]
    if pw != expected_w or ph != expected_h or bit_depth != 8 or comp != 0 or filt != 0 or interlace != 0:
        raise ValueError(
            f"expected {expected_w}x{expected_h} 8-bit non-interlaced PNG, got {pw}x{ph} bpp={bit_depth} interlace={interlace}"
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


def check_png_non_blank(png_bytes, expected_w, expected_h, out_path=None):
    """Validate exact WxH 8-bit PNG and >= 16 distinct sampled colors."""
    if len(png_bytes) < 33 or png_bytes[:8] != b"\x89PNG\r\n\x1a\n" or png_bytes[12:16] != b"IHDR":
        return False, f"invalid PNG header ({len(png_bytes)} B)"
    pw, ph = struct.unpack(">II", png_bytes[16:24])
    bit_depth = png_bytes[24]
    if pw != expected_w or ph != expected_h or bit_depth != 8:
        return False, f"expected {expected_w}x{expected_h} 8-bit PNG, got {pw}x{ph} bpp={bit_depth}"

    try:
        from PIL import Image  # type: ignore

        with Image.open(io.BytesIO(png_bytes)) as img:
            if img.size != (expected_w, expected_h):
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
            pw, ph, n_colors = _decode_png_rgb_stdlib(png_bytes, expected_w, expected_h)
        except Exception as exc:
            return False, f"PNG decode error: {exc}"

    dst_s = f" -> {out_path}" if out_path else ""
    if n_colors < 16:
        return False, f"blank/uniform PNG {pw}x{ph} (only {n_colors} colors; need >= 16)"
    return True, f"{pw}x{ph} non-blank ({n_colors} colors, {len(png_bytes)} B){dst_s}"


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


def extract_block(text, begin_tok, end_tok):
    m = re.search(re.escape(begin_tok) + r"\r?\n(.*?)\r?\n" + re.escape(end_tok), text, re.S)
    if not m:
        return None
    return m.group(1).replace("\r", "").strip()


def extract_json_block(text, begin_tok, end_tok):
    raw = extract_block(text, begin_tok, end_tok)
    if raw is None:
        raise ValueError(f"missing block {begin_tok}..{end_tok}")
    return json.loads(raw)


def extract_b64_png(text, begin_tok="__PNG_BEGIN__", end_tok="__PNG_END__"):
    raw = extract_block(text, begin_tok, end_tok)
    if not raw:
        return None
    raw_b64 = re.sub(r"\s+", "", raw)
    return base64.b64decode(raw_b64) if raw_b64 else None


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


results = {}
active_proc = None

# ── Check 2: host_stage_tar ──
try:
    with tempfile.TemporaryDirectory(prefix="conditor-oobe-tui-stage-") as td:
        bin_map = [
            ("conditord", CONDITORD_BIN),
            ("atrium-install-tui", INSTALL_TUI_BIN),
            ("atrium-oobe", OOBE_BIN),
            ("frescod", FRESCOD_BIN),
            ("arcad", ARCAD_BIN),
            ("arca-probe", ARCA_PROBE_BIN),
        ]
        with tarfile.open(STAGE_TAR, "w") as tf:
            for arcname, hostpath in bin_map:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
                os.chmod(dst, 0o755)
                tf.add(dst, arcname=arcname)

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

    results["host_stage_tar"] = (
        0,
        f"stage_tar={os.path.getsize(STAGE_TAR)}B (6 stripped bins + fonts)",
    )
except Exception as exc:
    results["host_stage_tar"] = (1, str(exc))
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    raise

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
try:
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
    ]

    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        active_proc = proc
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(ROOT_PROMPT_RX, 60, start_pos=p)

        GATE_DIR = "/root/conditor-oobe-tui-gate"
        RUN_DIR = f"{GATE_DIR}/run"
        SOCK = "/atrium/sockets/installer/conditord.sock"
        MARKER = "/etc/atrium/live-media.marker"

        # Stage binaries onto guest local disk (never execve off a host share), install fonts & accounts.
        prep_cmd = (
            f"rm -rf {GATE_DIR}; mkdir -m 0755 -p {GATE_DIR} {RUN_DIR} && "
            f"tar xf /dev/vtbd1 -C {GATE_DIR} && "
            f"mkdir -p /usr/local/bin /etc/atrium /atrium/sockets/installer "
            f"/usr/share/fonts/atrium/phosphor /usr/share/fonts/atrium/ibm-plex /usr/local/share/fonts/ibm-plex && "
            f"cp {GATE_DIR}/conditord {GATE_DIR}/atrium-install-tui {GATE_DIR}/atrium-oobe "
            f"{GATE_DIR}/frescod {GATE_DIR}/arcad {GATE_DIR}/arca-probe /usr/local/bin/ && "
            f"chmod 0755 /usr/local/bin/conditord /usr/local/bin/atrium-install-tui "
            f"/usr/local/bin/atrium-oobe /usr/local/bin/frescod /usr/local/bin/arcad /usr/local/bin/arca-probe && "
            f"cp {GATE_DIR}/fonts/phosphor/Phosphor.ttf /usr/share/fonts/atrium/phosphor/Phosphor.ttf && "
            f"cp {GATE_DIR}/fonts/phosphor/Phosphor.ttf /usr/local/share/fonts/ibm-plex/Phosphor.ttf && "
            f"(cp {GATE_DIR}/fonts/ibm-plex/*.ttf /usr/share/fonts/atrium/ibm-plex/ 2>/dev/null || true) && "
            f"(cp {GATE_DIR}/fonts/ibm-plex/*.ttf /usr/local/share/fonts/ibm-plex/ 2>/dev/null || true) && "
            f"(pw groupshow _installer >/dev/null 2>&1 || pw groupadd _installer) && "
            f"(pw usershow _installer >/dev/null 2>&1 || pw useradd _installer -g _installer -d /nonexistent -s /usr/sbin/nologin) && "
            f"(pw usershow _arca >/dev/null 2>&1 || pw useradd _arca -u 65020 -d /nonexistent -s /usr/sbin/nologin) && "
            f"(pw usershow _ostiarius >/dev/null 2>&1 || pw useradd _ostiarius -u 50093 -d /nonexistent -s /usr/sbin/nologin) && "
            f"printf 'mode=live-installer\\narch=arm64\\n' > {MARKER} && cp {MARKER} /etc/atrium/live-media && "
            f"printf '\\nPREP_OK=1\\n'"
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 180)
        write_evidence("guest_prep.log", prep_out)
        if not re.search(r"^PREP_OK=1\r?$", prep_out, re.M):
            raise RuntimeError(f"guest preparation failed: {prep_out[-400:]}")

        # ── Check 3: guest_tui_live_probe_and_disks ──
        tui_dir = f"{RUN_DIR}/tui"
        tui_cmd = (
            f"rm -rf {tui_dir}; mkdir -m 0700 -p {tui_dir} && "
            f"pkill -x conditord 2>/dev/null || true; rm -f {SOCK}; "
            f"daemon -f -o {tui_dir}/conditord.log /usr/local/bin/conditord "
            f"--socket {SOCK} --live-marker {MARKER} </dev/null; "
            f"i=0; while [ $i -lt 30 ] && [ ! -S {SOCK} ]; do sleep 1; i=$((i+1)); done; "
            f"if [ ! -S {SOCK} ]; then printf '\\nCONDITORD_OK=0\\n'; cat {tui_dir}/conditord.log 2>/dev/null || true; else "
            f"  smode=$(stat -f %Lp {SOCK}); sgrp=$(stat -f %Sg {SOCK}); "
            f"  printf '\\nCONDITORD_OK=1 MODE=%s GRP=%s\\n' \"$smode\" \"$sgrp\"; "
            f"  /usr/local/bin/atrium-install-tui --socket {SOCK} --probe > {tui_dir}/probe.txt 2>&1; echo PROBE_TXT_RC=$?; "
            f"  cat {tui_dir}/probe.txt; "
            f"  echo __PROBE_JSON_BEGIN__; "
            f"  /usr/local/bin/atrium-install-tui --socket {SOCK} --probe --json; prc=$?; "
            f"  echo __PROBE_JSON_END__; echo PROBE_JSON_RC=$prc; "
            f"  /usr/local/bin/atrium-install-tui --socket {SOCK} --list-disks > {tui_dir}/disks.txt 2>&1; echo DISKS_TXT_RC=$?; "
            f"  cat {tui_dir}/disks.txt; "
            f"  echo __DISKS_JSON_BEGIN__; "
            f"  /usr/local/bin/atrium-install-tui --socket {SOCK} --list-disks --json; drc=$?; "
            f"  echo __DISKS_JSON_END__; echo DISKS_JSON_RC=$drc; "
            f"  echo __STATUS_JSON_BEGIN__; "
            f"  /usr/local/bin/atrium-install-tui --socket {SOCK} --status --json; src=$?; "
            f"  echo __STATUS_JSON_END__; echo STATUS_JSON_RC=$src; "
            f"fi"
        )
        tui_out = send_cmd(proc, reader, tui_cmd, "TUIPROBE", 120)
        write_evidence("guest_tui_live_probe_and_disks.log", tui_out)

        live_dev = None
        tui_ok = False
        tui_note = "conditord / atrium-install-tui probe failed"
        m_cd = re.search(r"^CONDITORD_OK=1 MODE=(\d+) GRP=(\S+)\r?$", tui_out, re.M)
        if m_cd and m_cd.group(1) == "660" and m_cd.group(2) == "_installer":
            try:
                probe_txt_ok = bool(
                    re.search(r"^PROBE_TXT_RC=0\r?$", tui_out, re.M)
                    and "Atrium Hardware Probe" in tui_out
                )
                probe_json_rc_ok = bool(re.search(r"^PROBE_JSON_RC=0\r?$", tui_out, re.M))
                disks_txt_ok = bool(
                    re.search(r"^DISKS_TXT_RC=0\r?$", tui_out, re.M)
                    and "Detected Disks" in tui_out
                )
                disks_json_rc_ok = bool(re.search(r"^DISKS_JSON_RC=0\r?$", tui_out, re.M))
                status_json_rc_ok = bool(re.search(r"^STATUS_JSON_RC=0\r?$", tui_out, re.M))
                hw = extract_json_block(tui_out, "__PROBE_JSON_BEGIN__", "__PROBE_JSON_END__")
                dlist = extract_json_block(tui_out, "__DISKS_JSON_BEGIN__", "__DISKS_JSON_END__")
                st = extract_json_block(tui_out, "__STATUS_JSON_BEGIN__", "__STATUS_JSON_END__")

                hw_ok = (
                    probe_json_rc_ok
                    and isinstance(hw, dict)
                    and hw.get("arch") == "aarch64"
                    and hw.get("firmware", {}).get("boot_method") == "Uefi"
                    and int(hw.get("cpu_cores", 0)) >= 1
                    and int(hw.get("ram_bytes", 0)) > 0
                    and isinstance(hw.get("display"), dict)
                    and isinstance(hw.get("hid_devices"), list)
                )

                live_reason = None
                is_live_media = False
                for d in dlist.get("disks", []):
                    ident = d.get("identity", {})
                    dev = ident.get("dev_node", "")
                    reason = d.get("blocked_reason")
                    disk_is_live = (
                        d.get("is_live_media") is True
                        or reason == "LiveMedia"
                        or (isinstance(reason, dict) and reason.get("ActiveMount") == "/")
                    )
                    if disk_is_live and (live_dev is None or dev == "vtbd0"):
                        live_dev = dev
                        live_reason = reason
                        is_live_media = True

                st_ok = (
                    status_json_rc_ok
                    and isinstance(st, dict)
                    and st.get("state") == "Idle"
                    and st.get("percent") == 0
                    and st.get("dry_run") is False
                )

                if probe_txt_ok and disks_txt_ok and hw_ok and disks_json_rc_ok and is_live_media and st_ok:
                    tui_ok = True
                    tui_note = (
                        f"arch={hw.get('arch')} firmware={hw.get('firmware', {}).get('boot_method')} "
                        f"cpu={hw.get('cpu_cores')} live={live_dev} is_live_media=true "
                        f"(blocked_reason={live_reason}) status={st.get('state')}"
                    )
                else:
                    tui_note = (
                        f"validation mismatch: probe_txt={probe_txt_ok} disks_txt={disks_txt_ok} "
                        f"hw_ok={hw_ok} disks_rc={disks_json_rc_ok} is_live_media={is_live_media} st_ok={st_ok}"
                    )
            except Exception as exc:
                tui_note = f"JSON parse/validation error: {exc}"
        elif m_cd:
            tui_note = f"unexpected conditord socket perms: {m_cd.group(0)}"
        else:
            tui_note = f"conditord start failed: {tui_out[-240:]}"
        results["guest_tui_live_probe_and_disks"] = (0 if tui_ok else 1, tui_note)

        # ── Check 4: guest_tui_unattended_rejects_live_disk ──
        block_dev = live_dev or "vtbd0"
        live_plan = json.dumps({
            "target_disk": block_dev,
            "strategy": {"mode": "guided-uefi"},
            "username": "atrium",
            "full_name": "Atrium Gate",
            "hostname": "atrium-gate",
            "timezone": "UTC",
            "keymap": "us",
            "payload_source": "/atrium/install-payload",
            "confirmation_phrase": f"ERASE {block_dev}",
        })
        live_b64 = base64.b64encode(live_plan.encode()).decode()
        unatt_cmd = (
            f"printf '%s' '{live_b64}' | b64decode -r > {tui_dir}/plan-live.json && "
            f"/usr/local/bin/atrium-install-tui --socket {SOCK} --unattended {tui_dir}/plan-live.json "
            f"> {tui_dir}/block-live.log 2>&1; blk_rc=$?; cat {tui_dir}/block-live.log; "
            f"marker_ok=0; test -f {MARKER} && marker_ok=1; "
            f"echo __POST_STATUS_BEGIN__; "
            f"/usr/local/bin/atrium-install-tui --socket {SOCK} --status --json; "
            f"echo __POST_STATUS_END__; "
            f"pkill -x conditord 2>/dev/null || true; sleep 1; "
            f"printf '\\nLIVE_REJECT RC=%s MARKER=%s\\n' \"$blk_rc\" \"$marker_ok\""
        )
        unatt_out = send_cmd(proc, reader, unatt_cmd, "LIVEUNATT", 90)
        write_evidence("guest_tui_unattended_rejects_live_disk.log", unatt_out)
        m_rej = re.search(r"^LIVE_REJECT RC=(\d+) MARKER=(\d+)\r?$", unatt_out, re.M)
        post_st_ok = False
        try:
            post_st = extract_json_block(unatt_out, "__POST_STATUS_BEGIN__", "__POST_STATUS_END__")
            post_st_ok = post_st.get("state") == "Idle" and post_st.get("percent") == 0
        except Exception:
            post_st_ok = False
        rej_ok = bool(
            m_rej
            and m_rej.group(1) != "0"
            and m_rej.group(2) == "1"
            and post_st_ok
            and re.search(r"blocked|LiveMedia|ActiveMount", unatt_out, re.I)
        )
        results["guest_tui_unattended_rejects_live_disk"] = (
            0 if rej_ok else 1,
            (
                f"target={block_dev} refused fail-closed (rc={m_rej.group(1)}, live_marker=intact, status=Idle)"
                if rej_ok
                else f"live-disk refusal check failed: {unatt_out[-240:]}"
            ),
        )

        # ── Check 5: guest_oobe_gpu_trial_keep_interactive ──
        STATE_DIR = "/var/db/conditor-wave8"
        STATE_PATH = f"{STATE_DIR}/gpu-trial.state"
        PENDING_TOML_B64 = base64.b64encode(
            b'schema = 1\nstate = "pending"\ndriver = "atrium_gpu_amd"\n'
        ).decode()

        keep_dir = f"{RUN_DIR}/gpu-keep"
        keep_run_sh = base64.b64encode(
            (
                "#!/bin/sh\n"
                f"HOME='{keep_dir}' FRESCO_SOCK='{keep_dir}/fresco.sock' "
                f"FRESCO_SOCKET='{keep_dir}/fresco.sock' "
                f"/usr/local/bin/atrium-oobe --gpu-trial --state '{STATE_PATH}' "
                f"> '{keep_dir}/app.log' 2>&1\n"
                f"printf '%s\\n' \"$?\" > '{keep_dir}/app.rc'\n"
            ).encode()
        ).decode()
        keep_cmd = (
            f"rm -rf {keep_dir}; mkdir -m 0700 -p {keep_dir} {STATE_DIR} && "
            f"chmod 0700 {STATE_DIR} && "
            f"(umask 077 && printf '%s' '{PENDING_TOML_B64}' | b64decode -r > {STATE_PATH} && chmod 0600 {STATE_PATH}) && "
            f"printf '%s' '{keep_run_sh}' | b64decode -r > {keep_dir}/run-trial.sh && chmod 0700 {keep_dir}/run-trial.sh && "
            f"pkill -x frescod 2>/dev/null || true; pkill -x atrium-oobe 2>/dev/null || true; "
            f"env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_OUTPUTS=560x260 "
            f"FRESCOD_HEADLESS_PNG={keep_dir}/screen "
            f"FRESCOD_SOCK={keep_dir}/fresco.sock FRESCOD_WM_SOCK={keep_dir}/wm.sock "
            f"FRESCOD_INPUT_SOCK={keep_dir}/inject.sock "
            f"daemon -f -o {keep_dir}/frescod.log /usr/local/bin/frescod </dev/null; "
            f"i=0; while [ $i -lt 150 ] && {{ [ ! -S {keep_dir}/fresco.sock ] || [ ! -S {keep_dir}/inject.sock ]; }}; do "
            f"  sleep 0.2; i=$((i+1)); "
            f"done; "
            f"if [ ! -S {keep_dir}/fresco.sock ] || [ ! -S {keep_dir}/inject.sock ]; then "
            f"  printf '\\nGPU_KEEP=NO_FRESCOD\\n'; cat {keep_dir}/frescod.log 2>/dev/null || true; "
            f"else "
            f"  rm -f {keep_dir}/screen*.png {keep_dir}/app.rc; "
            f"  daemon -f {keep_dir}/run-trial.sh </dev/null; "
            f"  i=0; shot=''; "
            f"  while [ $i -lt 60 ]; do "
            f"    shot=$(ls -t {keep_dir}/screen*.png 2>/dev/null | head -1); "
            f"    if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then sleep 0.5; break; fi; "
            f"    sleep 0.25; i=$((i+1)); "
            f"  done; "
            f"  inj_rc=1; "
            f"  if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then "
            f"    cp \"$shot\" {keep_dir}/gpu-trial-sheet.png; "
            f"    printf 'MOVE {GPU_KEEP_X} {GPU_KEEP_Y}\\nBTN 1 1\\nBTN 1 0\\n' | nc -w 3 -N -U {keep_dir}/inject.sock; "
            f"    inj_rc=$?; "
            f"  fi; "
            f"  i=0; while [ $i -lt 60 ] && [ ! -s {keep_dir}/app.rc ]; do sleep 0.25; i=$((i+1)); done; "
            f"  app_rc=$(tr -d '\\r\\n' < {keep_dir}/app.rc 2>/dev/null || echo MISSING); "
            f"  st_mode=$(stat -f '%Lp' {STATE_PATH} 2>/dev/null || echo 0); "
            f"  pkill -x atrium-oobe 2>/dev/null || true; "
            f"  pkill -x frescod 2>/dev/null || true; sleep 0.5; "
            f"  printf '\\nGPU_KEEP=DONE INJ_RC=%s APP_RC=%s ST_MODE=%s\\n' \"$inj_rc\" \"$app_rc\" \"$st_mode\"; "
            f"  printf '__STATE_BEGIN__\\n'; cat {STATE_PATH} 2>/dev/null || true; printf '\\n__STATE_END__\\n'; "
            f"  if [ -s {keep_dir}/gpu-trial-sheet.png ]; then "
            f"    printf '__PNG_BEGIN__\\n'; b64encode {keep_dir}/gpu-trial-sheet.png dummy | sed '1d;$d'; printf '\\n__PNG_END__\\n'; "
            f"  fi; "
            f"  printf '__APP_LOG__\\n'; cat {keep_dir}/app.log 2>/dev/null || true; "
            f"fi"
        )
        keep_out = send_cmd(proc, reader, keep_cmd, "GPUKEEP", 120)
        write_evidence("guest_oobe_gpu_trial_keep_interactive.log", keep_out)
        m_gk = re.search(r"^GPU_KEEP=DONE INJ_RC=(\d+) APP_RC=(\S+) ST_MODE=(\d+)\r?$", keep_out, re.M)
        gk_state = extract_block(keep_out, "__STATE_BEGIN__", "__STATE_END__") or ""
        gk_png_bytes = extract_b64_png(keep_out)
        gk_png_host = os.path.join(EVIDENCE_DIR, "gpu-trial-sheet.png")
        gk_ok = False
        gk_note = "gpu-trial keep interactive failed"
        if m_gk and m_gk.group(1) == "0" and m_gk.group(2) == "0" and m_gk.group(3) == "600" and gk_png_bytes:
            with open(gk_png_host, "wb") as pf:
                pf.write(gk_png_bytes)
            png_ok, png_note = check_png_non_blank(gk_png_bytes, 560, 260, gk_png_host)
            state_ok = bool(
                re.search(r'^schema = 1$', gk_state, re.M)
                and re.search(r'^state = "confirmed"$', gk_state, re.M)
                and re.search(r'^driver = "atrium_gpu_amd"$', gk_state, re.M)
            )
            if png_ok and state_ok:
                gk_ok = True
                gk_note = f"click ({GPU_KEEP_X},{GPU_KEEP_Y}) Keep -> exit=0 state=confirmed mode=0600; {png_note}"
            else:
                gk_note = f"keep check failed: png_ok={png_ok} ({png_note}) state_ok={state_ok} state={gk_state!r}"
        elif m_gk:
            gk_note = f"keep status: {m_gk.group(0)} state={gk_state!r}"
        else:
            gk_note = f"keep failed: {keep_out[-240:]}"
        results["guest_oobe_gpu_trial_keep_interactive"] = (0 if gk_ok else 1, gk_note)

        # ── Check 6: guest_oobe_gpu_trial_revert_interactive ──
        rev_dir = f"{RUN_DIR}/gpu-revert"
        rev_run_sh = base64.b64encode(
            (
                "#!/bin/sh\n"
                f"HOME='{rev_dir}' FRESCO_SOCK='{rev_dir}/fresco.sock' "
                f"FRESCO_SOCKET='{rev_dir}/fresco.sock' "
                f"/usr/local/bin/atrium-oobe --gpu-trial --state '{STATE_PATH}' "
                f"> '{rev_dir}/app.log' 2>&1\n"
                f"printf '%s\\n' \"$?\" > '{rev_dir}/app.rc'\n"
            ).encode()
        ).decode()
        rev_cmd = (
            f"rm -rf {rev_dir}; mkdir -m 0700 -p {rev_dir} && "
            f"(umask 077 && printf '%s' '{PENDING_TOML_B64}' | b64decode -r > {STATE_PATH} && chmod 0600 {STATE_PATH}) && "
            f"printf '%s' '{rev_run_sh}' | b64decode -r > {rev_dir}/run-trial.sh && chmod 0700 {rev_dir}/run-trial.sh && "
            f"pkill -x frescod 2>/dev/null || true; pkill -x atrium-oobe 2>/dev/null || true; "
            f"env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_OUTPUTS=560x260 "
            f"FRESCOD_HEADLESS_PNG={rev_dir}/screen "
            f"FRESCOD_SOCK={rev_dir}/fresco.sock FRESCOD_WM_SOCK={rev_dir}/wm.sock "
            f"FRESCOD_INPUT_SOCK={rev_dir}/inject.sock "
            f"daemon -f -o {rev_dir}/frescod.log /usr/local/bin/frescod </dev/null; "
            f"i=0; while [ $i -lt 150 ] && {{ [ ! -S {rev_dir}/fresco.sock ] || [ ! -S {rev_dir}/inject.sock ]; }}; do "
            f"  sleep 0.2; i=$((i+1)); "
            f"done; "
            f"if [ ! -S {rev_dir}/fresco.sock ] || [ ! -S {rev_dir}/inject.sock ]; then "
            f"  printf '\\nGPU_REV=NO_FRESCOD\\n'; cat {rev_dir}/frescod.log 2>/dev/null || true; "
            f"else "
            f"  rm -f {rev_dir}/screen*.png {rev_dir}/app.rc; "
            f"  daemon -f {rev_dir}/run-trial.sh </dev/null; "
            f"  i=0; shot=''; "
            f"  while [ $i -lt 60 ]; do "
            f"    shot=$(ls -t {rev_dir}/screen*.png 2>/dev/null | head -1); "
            f"    if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then sleep 0.5; break; fi; "
            f"    sleep 0.25; i=$((i+1)); "
            f"  done; "
            f"  inj_rc=1; "
            f"  if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then "
            f"    printf 'MOVE {GPU_REVERT_X} {GPU_REVERT_Y}\\nBTN 1 1\\nBTN 1 0\\n' | nc -w 3 -N -U {rev_dir}/inject.sock; "
            f"    inj_rc=$?; "
            f"  fi; "
            f"  i=0; while [ $i -lt 60 ] && [ ! -s {rev_dir}/app.rc ]; do sleep 0.25; i=$((i+1)); done; "
            f"  app_rc=$(tr -d '\\r\\n' < {rev_dir}/app.rc 2>/dev/null || echo MISSING); "
            f"  st_mode=$(stat -f '%Lp' {STATE_PATH} 2>/dev/null || echo 0); "
            f"  pkill -x atrium-oobe 2>/dev/null || true; "
            f"  pkill -x frescod 2>/dev/null || true; sleep 0.5; "
            f"  printf '\\nGPU_REV=DONE INJ_RC=%s APP_RC=%s ST_MODE=%s\\n' \"$inj_rc\" \"$app_rc\" \"$st_mode\"; "
            f"  printf '__STATE_BEGIN__\\n'; cat {STATE_PATH} 2>/dev/null || true; printf '\\n__STATE_END__\\n'; "
            f"  printf '__APP_LOG__\\n'; cat {rev_dir}/app.log 2>/dev/null || true; "
            f"fi"
        )
        rev_out = send_cmd(proc, reader, rev_cmd, "GPUREV", 120)
        write_evidence("guest_oobe_gpu_trial_revert_interactive.log", rev_out)
        m_gr = re.search(r"^GPU_REV=DONE INJ_RC=(\d+) APP_RC=(\S+) ST_MODE=(\d+)\r?$", rev_out, re.M)
        gr_state = extract_block(rev_out, "__STATE_BEGIN__", "__STATE_END__") or ""
        gr_ok = False
        gr_note = "gpu-trial revert interactive failed"
        if m_gr and m_gr.group(1) == "0" and m_gr.group(2) == "2" and m_gr.group(3) == "600":
            state_ok = bool(
                re.search(r'^schema = 1$', gr_state, re.M)
                and re.search(r'^state = "reverted"$', gr_state, re.M)
                and re.search(r'^driver = "atrium_gpu_amd"$', gr_state, re.M)
                and re.search(r'^reason = ".+"$', gr_state, re.M)
            )
            if state_ok:
                gr_ok = True
                gr_note = f"click ({GPU_REVERT_X},{GPU_REVERT_Y}) Revert -> exit=2 state=reverted mode=0600"
            else:
                gr_note = f"revert state mismatch: {gr_state!r}"
        elif m_gr:
            gr_note = f"revert status: {m_gr.group(0)} state={gr_state!r}"
        else:
            gr_note = f"revert failed: {rev_out[-240:]}"
        results["guest_oobe_gpu_trial_revert_interactive"] = (0 if gr_ok else 1, gr_note)

        # ── Check 7: guest_oobe_gpu_trial_rearm_cli ──
        rearm_cmd = (
            f"if [ ! -f {STATE_PATH} ]; then "
            f"  (umask 077 && printf 'schema = 1\\nstate = \"reverted\"\\ndriver = \"atrium_gpu_amd\"\\nreason = \"user reverted\"\\n' > {STATE_PATH} && chmod 0600 {STATE_PATH}); "
            f"fi; "
            f"/usr/local/bin/atrium-oobe --gpu-trial-arm --driver atrium_gpu_amd --state {STATE_PATH} "
            f"> {RUN_DIR}/rearm-ok.log 2>&1; ok_rc=$?; cat {RUN_DIR}/rearm-ok.log; "
            f"arm_mode=$(stat -f '%Lp' {STATE_PATH} 2>/dev/null || echo 0); "
            f"before_sha=$(sha256 -q {STATE_PATH} 2>/dev/null || echo MISSING); "
            f"printf '__ARMED_STATE_BEGIN__\\n'; cat {STATE_PATH} 2>/dev/null || true; printf '\\n__ARMED_STATE_END__\\n'; "
            f"/usr/local/bin/atrium-oobe --gpu-trial-arm --driver '../evil;rm' --state {STATE_PATH} "
            f"> {RUN_DIR}/rearm-bad.log 2>&1; bad_rc=$?; cat {RUN_DIR}/rearm-bad.log; "
            f"after_sha=$(sha256 -q {STATE_PATH} 2>/dev/null || echo MISSING2); "
            f"printf '\\nREARM OK_RC=%s BAD_RC=%s MODE=%s SHA_EQ=%s\\n' "
            f"\"$ok_rc\" \"$bad_rc\" \"$arm_mode\" \"$([ \"$before_sha\" = \"$after_sha\" ] && echo 1 || echo 0)\""
        )
        rearm_out = send_cmd(proc, reader, rearm_cmd, "REARM", 60)
        write_evidence("guest_oobe_gpu_trial_rearm_cli.log", rearm_out)
        m_ra = re.search(r"^REARM OK_RC=(\d+) BAD_RC=(\d+) MODE=(\d+) SHA_EQ=(\d+)\r?$", rearm_out, re.M)
        armed_state = extract_block(rearm_out, "__ARMED_STATE_BEGIN__", "__ARMED_STATE_END__") or ""
        attempts_ok = (
            not re.search(r"^attempts\s*=", armed_state, re.M)
            or bool(re.search(r"^attempts\s*=\s*0\r?$", armed_state, re.M))
        )
        ra_ok = bool(
            m_ra
            and m_ra.group(1) == "0"
            and m_ra.group(2) != "0"
            and m_ra.group(3) == "600"
            and m_ra.group(4) == "1"
            and re.search(r'^schema = 1$', armed_state, re.M)
            and re.search(r'^state = "armed"$', armed_state, re.M)
            and re.search(r'^driver = "atrium_gpu_amd"$', armed_state, re.M)
            and not re.search(r'^reason\s*=', armed_state, re.M)
            and attempts_ok
        )
        results["guest_oobe_gpu_trial_rearm_cli"] = (
            0 if ra_ok else 1,
            (
                f"arm rc=0 state=armed mode=0600; evil driver rc={m_ra.group(2)} latch unchanged"
                if ra_ok
                else f"rearm check failed: {m_ra.group(0) if m_ra else ''} state={armed_state!r}"
            ),
        )

        # ── Check 8: guest_oobe_first_boot_step2_interactive ──
        ARCA_BASE = "/var/run/conditor-wave8-arca"
        ARCA_STATE = "/var/db/conditor-wave8-arca"
        ARCA_SOCK_DIR = f"{ARCA_BASE}/sock"
        ARCA_SOCK = f"{ARCA_SOCK_DIR}/arcad.sock"
        ARCA_LOG = f"{ARCA_BASE}/logs/arcad.log"
        ARCA_PID = f"{ARCA_BASE}/run/arcad.pid"
        ARCA_REG = f"{ARCA_BASE}/registry"
        OOBE_WORK = f"{ARCA_BASE}/oobe"
        OOBE_FB_DIR = "/var/run/conditor-wave8-oobe"

        TIER_N_OOBE_B64 = base64.b64encode(
            (
                "schema = 1\n"
                'username = "atrium"\n'
                'full_name = "Atrium Tier N"\n'
                'hostname = "atrium-wave8"\n'
                'timezone = "UTC"\n'
                'keymap = "us"\n'
                "use_24h_clock = true\n"
                "enable_scratch_workspace = false\n"
                "gpu_trial_armed = false\n"
                'tpm_tier_detected = "N"\n'
            ).encode()
        ).decode()

        fb_run_sh = base64.b64encode(
            (
                "#!/bin/sh\n"
                f"HOME='{OOBE_WORK}' FRESCO_SOCK='{OOBE_FB_DIR}/fresco.sock' "
                f"FRESCO_SOCKET='{OOBE_FB_DIR}/fresco.sock' ARCA_SOCKET='{ARCA_SOCK}' "
                f"/usr/local/bin/atrium-oobe --first-boot --oobe-file '{OOBE_WORK}/oobe-pending.toml' "
                f"> '{OOBE_WORK}/app.log' 2>&1\n"
                f"printf '%s\\n' \"$?\" > '{OOBE_WORK}/app.rc'\n"
            ).encode()
        ).decode()

        pass_keys_payload = key_lines_for_text(FB_PASSCODE)
        step1_keys_b64 = base64.b64encode(
            f"MOVE {FB_PASS_X} {FB_PASS_Y}\nBTN 1 1\nBTN 1 0\n".encode()
        ).decode()
        type_pass_b64 = base64.b64encode(f"{pass_keys_payload}\n".encode()).decode()
        confirm_click_b64 = base64.b64encode(
            f"MOVE {FB_CONFIRM_X} {FB_CONFIRM_Y}\nBTN 1 1\nBTN 1 0\n".encode()
        ).decode()
        continue_click_b64 = base64.b64encode(
            f"MOVE {FB_CONTINUE_X} {FB_CONTINUE_Y}\nBTN 1 1\nBTN 1 0\n".encode()
        ).decode()
        checkbox_click_b64 = base64.b64encode(
            f"MOVE {FB_CHECKBOX_X} {FB_CHECKBOX_Y}\nBTN 1 1\nBTN 1 0\n".encode()
        ).decode()
        finish_click_b64 = base64.b64encode(
            f"MOVE {FB_FINISH_X} {FB_FINISH_Y}\nBTN 1 1\nBTN 1 0\n".encode()
        ).decode()

        fb_cmd = (
            f"rm -rf {ARCA_BASE} {ARCA_STATE} {OOBE_FB_DIR} && "
            f"mkdir -p {ARCA_SOCK_DIR} {ARCA_BASE}/logs {ARCA_BASE}/run {OOBE_WORK} {ARCA_STATE} {OOBE_FB_DIR} && "
            f"chmod 0711 {ARCA_BASE} && chmod 0755 {ARCA_SOCK_DIR} {OOBE_FB_DIR} && "
            f"chown _arca:_arca {ARCA_STATE} {ARCA_SOCK_DIR} {ARCA_BASE}/logs {ARCA_BASE}/run && "
            f"chmod 0700 {ARCA_STATE} {ARCA_BASE}/logs {ARCA_BASE}/run && "
            f"chown _ostiarius:_ostiarius {OOBE_WORK} && chmod 0700 {OOBE_WORK} && "
            f": > {ARCA_REG} && chmod 0644 {ARCA_REG} && "
            f"(umask 077 && printf '%s' '{TIER_N_OOBE_B64}' | b64decode -r > {OOBE_WORK}/oobe-pending.toml && "
            f"chown _ostiarius:_ostiarius {OOBE_WORK}/oobe-pending.toml && chmod 0600 {OOBE_WORK}/oobe-pending.toml) && "
            f"printf '%s' '{fb_run_sh}' | b64decode -r > {OOBE_WORK}/run-oobe.sh && "
            f"chown _ostiarius:_ostiarius {OOBE_WORK}/run-oobe.sh && chmod 0700 {OOBE_WORK}/run-oobe.sh && "
            f"tpm_absent=0; test ! -e /dev/tpm0 && tpm_absent=1; "
            f"SHELL=/bin/sh su -m _arca -c \"ARCA_DIR='{ARCA_STATE}' ARCA_SOCKET='{ARCA_SOCK}' "
            f"ARCA_APP_REGISTRY='{ARCA_REG}' ARCA_SIGILLUM_SOCKET=none ARCA_VESTIBULUM_UID=50093 "
            f"ARCA_TPM_PATH=none /usr/local/bin/arcad >'{ARCA_LOG}' 2>&1 & echo \\$! > '{ARCA_PID}'\"; "
            f"i=0; while [ $i -lt 40 ] && [ ! -S {ARCA_SOCK} ]; do sleep 0.25; i=$((i+1)); done; "
            f"pkill -x frescod 2>/dev/null || true; pkill -x atrium-oobe 2>/dev/null || true; "
            f"env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_OUTPUTS=1280x720 "
            f"FRESCOD_HEADLESS_PNG={OOBE_FB_DIR}/screen "
            f"FRESCOD_SOCK={OOBE_FB_DIR}/fresco.sock FRESCOD_WM_SOCK={OOBE_FB_DIR}/wm.sock "
            f"FRESCOD_INPUT_SOCK={OOBE_FB_DIR}/inject.sock "
            f"daemon -f -o {OOBE_FB_DIR}/frescod.log /usr/local/bin/frescod </dev/null; "
            f"i=0; while [ $i -lt 150 ] && {{ [ ! -S {OOBE_FB_DIR}/fresco.sock ] || [ ! -S {OOBE_FB_DIR}/inject.sock ]; }}; do "
            f"  sleep 0.2; i=$((i+1)); "
            f"done; "
            f"if [ ! -S {ARCA_SOCK} ] || [ ! -S {OOBE_FB_DIR}/fresco.sock ] || [ ! -S {OOBE_FB_DIR}/inject.sock ]; then "
            f"  printf '\\nFB_STEP2=NO_DAEMON TPM_ABSENT=%s\\n' \"$tpm_absent\"; "
            f"  cat {ARCA_LOG} 2>/dev/null || true; cat {OOBE_FB_DIR}/frescod.log 2>/dev/null || true; "
            f"else "
            f"  rm -f {OOBE_FB_DIR}/screen*.png {OOBE_WORK}/app.rc; "
            f"  daemon -f /usr/bin/su -m _ostiarius -c '{OOBE_WORK}/run-oobe.sh' </dev/null; "
            f"  i=0; s1=''; "
            f"  while [ $i -lt 60 ]; do "
            f"    s1=$(ls -t {OOBE_FB_DIR}/screen*.png 2>/dev/null | head -1); "
            f"    if [ -n \"$s1\" ] && [ -s \"$s1\" ]; then sleep 1; break; fi; "
            f"    sleep 0.5; i=$((i+1)); "
            f"  done; "
            f"  cp \"$s1\" {OOBE_FB_DIR}/step1.png 2>/dev/null || true; "
            f"  printf '%s' '{step1_keys_b64}' | b64decode -r | nc -w 3 -N -U {OOBE_FB_DIR}/inject.sock; sleep 0.3; "
            f"  printf '%s' '{type_pass_b64}' | b64decode -r | nc -w 3 -N -U {OOBE_FB_DIR}/inject.sock; sleep 0.3; "
            f"  printf '%s' '{confirm_click_b64}' | b64decode -r | nc -w 3 -N -U {OOBE_FB_DIR}/inject.sock; sleep 0.3; "
            f"  printf '%s' '{type_pass_b64}' | b64decode -r | nc -w 3 -N -U {OOBE_FB_DIR}/inject.sock; sleep 0.5; "
            f"  rm -f {OOBE_FB_DIR}/screen*.png; "
            f"  printf '%s' '{continue_click_b64}' | b64decode -r | nc -w 3 -N -U {OOBE_FB_DIR}/inject.sock; "
            f"  i=0; s2=''; "
            f"  while [ $i -lt 60 ]; do "
            f"    s2=$(ls -t {OOBE_FB_DIR}/screen*.png 2>/dev/null | head -1); "
            f"    if [ -n \"$s2\" ] && [ -s \"$s2\" ]; then sleep 1.5; break; fi; "
            f"    sleep 0.5; i=$((i+1)); "
            f"  done; "
            f"  cp \"$s2\" {OOBE_FB_DIR}/step2.png 2>/dev/null || true; "
            f"  printf '%s' '{checkbox_click_b64}' | b64decode -r | nc -w 3 -N -U {OOBE_FB_DIR}/inject.sock; sleep 0.5; "
            f"  printf '%s' '{finish_click_b64}' | b64decode -r | nc -w 3 -N -U {OOBE_FB_DIR}/inject.sock; "
            f"  i=0; while [ $i -lt 90 ] && [ ! -s {OOBE_WORK}/app.rc ]; do sleep 0.5; i=$((i+1)); done; "
            f"  app_rc=$(tr -d '\\r\\n' < {OOBE_WORK}/app.rc 2>/dev/null || echo MISSING); "
            f"  oobe_left=0; test -e {OOBE_WORK}/oobe-pending.toml && oobe_left=1; "
            f"  lck=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' lock atrium\"); "
            f"  unl=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' unlock atrium '{FB_PASSCODE}'\"); "
            f"  pkill -x atrium-oobe 2>/dev/null || true; "
            f"  pkill -x frescod 2>/dev/null || true; "
            f"  pkill -x arcad 2>/dev/null || true; sleep 0.5; "
            f"  printf '\\nFB_STEP2=DONE TPM_ABSENT=%s APP_RC=%s OOBE_LEFT=%s LCK=[%s] UNLOCK=[%s]\\n' "
            f"    \"$tpm_absent\" \"$app_rc\" \"$oobe_left\" \"$lck\" \"$unl\"; "
            f"  if [ -s {OOBE_FB_DIR}/step1.png ]; then "
            f"    printf '__STEP1_PNG_BEGIN__\\n'; b64encode {OOBE_FB_DIR}/step1.png dummy | sed '1d;$d'; printf '\\n__STEP1_PNG_END__\\n'; "
            f"  fi; "
            f"  if [ -s {OOBE_FB_DIR}/step2.png ]; then "
            f"    printf '__STEP2_PNG_BEGIN__\\n'; b64encode {OOBE_FB_DIR}/step2.png dummy | sed '1d;$d'; printf '\\n__STEP2_PNG_END__\\n'; "
            f"  fi; "
            f"  printf '__APP_LOG__\\n'; cat {OOBE_WORK}/app.log 2>/dev/null || true; "
            f"  printf '__ARCAD_LOG__\\n'; cat {ARCA_LOG} 2>/dev/null || true; "
            f"fi"
        )
        fb_out = send_cmd(proc, reader, fb_cmd, "FBSTEP2", 240)
        write_evidence("guest_oobe_first_boot_step2_interactive.log", fb_out)
        m_fb = re.search(
            r"^FB_STEP2=DONE TPM_ABSENT=(\d+) APP_RC=(\S+) OOBE_LEFT=(\d+) LCK=\[([^\]]*)\] UNLOCK=\[([^\]]*)\]\r?$",
            fb_out,
            re.M,
        )
        s1_bytes = extract_b64_png(fb_out, "__STEP1_PNG_BEGIN__", "__STEP1_PNG_END__")
        s2_bytes = extract_b64_png(fb_out, "__STEP2_PNG_BEGIN__", "__STEP2_PNG_END__")
        s2_host = os.path.join(EVIDENCE_DIR, "oobe-step2-recovery-card.png")
        fb_ok = False
        fb_note = "first-boot interactive Step 2 failed"
        if (
            m_fb
            and m_fb.group(1) == "1"
            and m_fb.group(2) == "0"
            and m_fb.group(3) == "0"
            and m_fb.group(4) == "status=0 body="
            and m_fb.group(5) == "unlocked Existing"
            and s1_bytes
            and s2_bytes
        ):
            with open(s2_host, "wb") as pf:
                pf.write(s2_bytes)
            ok_s1, note_s1 = check_png_non_blank(s1_bytes, 1280, 720)
            ok_s2, note_s2 = check_png_non_blank(s2_bytes, 1280, 720, s2_host)
            sha1 = hashlib.sha256(s1_bytes).hexdigest()
            sha2 = hashlib.sha256(s2_bytes).hexdigest()
            if ok_s1 and ok_s2 and sha1 != sha2:
                fb_ok = True
                fb_note = (
                    f"Tier N Step 1->Step 2->Seal exit=0 oobe_removed=1 unlock=Existing "
                    f"sha2={sha2[:12]}!={sha1[:12]}; {note_s2}"
                )
            else:
                fb_note = f"PNG check failed: s1={ok_s1}({note_s1}) s2={ok_s2}({note_s2}) sha_diff={sha1 != sha2}"
        elif m_fb:
            fb_note = f"first-boot status: {m_fb.group(0)}"
        else:
            fb_note = f"first-boot failed: {fb_out[-240:]}"
        results["guest_oobe_first_boot_step2_interactive"] = (0 if fb_ok else 1, fb_note)

        # ── Check 9: guest_poweroff ──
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
        ],
        check=False,
    )
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = 0 if (not os.path.exists(RUN_RAW) and not os.path.exists(STAGE_TAR)) else 1

with open(RESULTS_FILE, "w") as rf:
    for name in EXPECTED_CHECKS:
        rc, summary = results.get(name, (1, "missing check result"))
        safe_summary = re.sub(r"[\t\r\n]+", " ", str(summary)).strip()
        rf.write(f"{name}\t{rc}\t{safe_summary}\n")
    rf.write(
        f"__cleanup__\t{cleanup_ok}\tall disposable .raw disks & stage tar removed\n"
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
