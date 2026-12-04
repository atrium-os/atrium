#!/bin/sh
# installer-tier-n-ui-vm-check.sh: Conditor Wave 7 Track 7B — Live Tier N
# (No-TPM) OOBE/arcad Gate + Interactive FRESCOD_INPUT_SOCK GUI Click-Through
# & Dark Mode Visual Gate on FreeBSD 16 arm64 HVF Vaahana
# (docs/spec/conditor.md §6.2, §7, §8; docs/spec/tpm-boot.md §4; AGENTS.md).
#
# Holds `/private/tmp/vaahana-mac-heavy.lock`, clones `base.raw` with `cp -c`,
# creates a disposable 6 GiB sparse blank `target.raw` (so real `conditord`
# Step 3 Disks discovers an eligible target disk), stages stripped cross-built
# `aarch64-unknown-freebsd` binaries (`conditord`, `atrium-install`,
# `atrium-oobe`, `frescod`, `arcad`, `arca-probe`) and Phosphor/IBM Plex fonts
# via a read-only VirtIO stage tar onto guest local disk (never execve off a
# host share), and verifies in a single arm64 HVF Vaahana VM boot:
#
#   Suite 1 — Live Tier N (No-TPM) arcad + atrium-oobe Sealing, Unlock,
#             6x5 Crockford Recovery & Anti-Downgrade Fail-Closed Guard:
#     1. guest_tier_n_arcad_start: verifies `/dev/tpm0` absent, starts `arcad`
#        as `_arca` (uid 65020, `ARCA_TPM_PATH=none`), asserts socket exists,
#        `machine.key` (0600) created, `machine.tpm` absent.
#     2. guest_tier_n_oobe_seal: runs `atrium-oobe --first-boot-cli` as
#        `_ostiarius` (uid 50093) on 0600 Tier N `oobe-pending.toml`, asserts
#        `rc=0`, 0600 valid 6x5 Crockford code, `oobe-pending.toml` removed,
#        `ARCAHDR3` header, and `user.tpm` absent.
#     3. guest_tier_n_unlock_and_reject: `arca-probe` locks `atrium`, wrong
#        passcode returns `Refused(9)`, `pass1` unlocks (`unlocked Existing`),
#        locks again.
#     4. guest_tier_n_crockford_recover: `atrium-oobe --recover-cli` rotates
#        passcode to `pass2`, emits `RECOVER_OK user=atrium`, old `pass1`
#        returns `Refused(9)`, new `pass2` unlocks (`unlocked Existing`).
#     5. guest_tier_n_anti_downgrade_fail_closed: launches `arcad` without
#        `/dev/tpm0` on a fresh `_arca`-owned data dir containing a synthetic
#        0600 `machine.tpm` (64 non-empty bytes), asserts fail-closed refusal
#        (no `machine.key`, no `machine/header`, fail-closed log, and any
#        user-store creation attempt refused with `Refused(7)` / `users/atrium`
#        absent, or immediate non-zero exit without socket).
#
#   Suite 2 — Live Tier N OOBE Step 1 Screenshot + Interactive
#             FRESCOD_INPUT_SOCK GUI Click-Through & Dark Mode (4 1280x720
#             PNGs in `scratch/conditor-tier-n-ui-gate/`):
#     6. shot_oobe_tier_n_step1 (`oobe-tier-n-step1.png`): live `atrium-oobe
#        --first-boot --oobe-file <tier-n-copy.toml>` (NO `--demo`).
#     7. interactive_theme_toggle_dark (`installer-dark-welcome.png`): live
#        `atrium-install --socket /atrium/sockets/installer/conditord.sock`
#        (NO `--demo`) clicked on `[Theme]` at (1173, 30) via `nc -N -U`,
#        verifying SHA-256 change AND mean RGB luminance drop >= 40.
#     8. interactive_click_step1_to_step2 (`installer-dark-hardware.png`):
#        clicks `Continue` CTA at (1171, 655), verifying SHA-256 change from
#        `installer-dark-welcome.png`.
#     9. interactive_click_step2_to_step3 (`installer-dark-disk.png`):
#        clicks `Continue` CTA at (1171, 655) again, verifying SHA-256 change
#        from `installer-dark-hardware.png`.
#
#   Suite 3 — Clean PSCI SYSTEM_OFF Poweroff & Zero-Leftover Cleanup:
#    10. guest_poweroff: `shutdown -p now` clean PSCI SYSTEM_OFF exit.
#    11. __cleanup__: `scripts/disposable-vm-cleanup.py` zero leftovers.
#
# Usage:
#   sh scripts/installer-tier-n-ui-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN       default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI      default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW          default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   SYSROOT           default: <repo>/sysroot
#   VAAHANA_LOCK      default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR      default: <repo>/scratch/conditor-tier-n-ui-gate
#   LLVM_STRIP        default: /opt/homebrew/opt/llvm/bin/llvm-strip
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,67p' "$0"
            exit 0
            ;;
        *)
            printf 'installer-tier-n-ui-vm-check: unknown argument: %s\n' "$1" >&2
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/conditor-tier-n-ui-gate}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
if [ ! -x "$LLVM_STRIP" ]; then
    LLVM_STRIP="$(command -v llvm-strip 2>/dev/null || true)"
fi

# 13 checks total (exact 1:1 across every conditional branch):
#   1 prereqs + 1 host fixtures & stage tar
#   + 5 Suite 1: Tier N arcad start, OOBE seal, unlock/reject, Crockford recover, anti-downgrade fail-closed
#   + 4 Suite 2: OOBE Tier N Step 1 PNG + interactive Dark Mode toggle + Step 1->2 + Step 2->3 click-through PNGs
#   + 1 Suite 3: clean PSCI SYSTEM_OFF poweroff
#   + 1 Suite 3: disposable-vm-cleanup.py zero-leftover verification
gate_begin installer-tier-n-ui-vm-check 13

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
command -v python3 >/dev/null 2>&1 || gate_abort "python3 missing"
ok "prerequisites ($ARCH, vaahana, uefi, base.raw, sysroot, llvm-strip, fonts)"

mkdir -p "$EVIDENCE_DIR"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/conditor" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin conditord --bin atrium-install) \
        || gate_abort "cross-build conditord & atrium-install ($RUST_TARGET)"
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
INSTALL_GUI_BIN="$ROOT/conditor/target/$RUST_TARGET/release/atrium-install"
OOBE_BIN="$ROOT/atrium-oobe/target/$RUST_TARGET/release/atrium-oobe"
FRESCOD_BIN="$ROOT/frescod/target/$RUST_TARGET/release/frescod"
ARCAD_BIN="$ROOT/arca/arcad/target/$RUST_TARGET/release/arcad"
ARCA_PROBE_BIN="$ROOT/arca/arcad/target/$RUST_TARGET/release/arca-probe"

for req_bin in \
    "$CONDITORD_BIN" \
    "$INSTALL_GUI_BIN" \
    "$OOBE_BIN" \
    "$FRESCOD_BIN" \
    "$ARCAD_BIN" \
    "$ARCA_PROBE_BIN"
do
    [ -f "$req_bin" ] || gate_abort "missing cross-built binary: $req_bin (run without --skip-build)"
done

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="conditor-tiern-root-${RUN_ID}.raw"
TARGET_RAW_NAME="conditor-tiern-target-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/conditor-tiern-stage-${RUN_ID}.tar"
RESULTS_FILE="$EVIDENCE_DIR/installer-tier-n-ui-results.tsv"
rm -f "$RESULTS_FILE"

# Belt-and-suspenders shell EXIT trap guaranteeing disposable disk & stage tar
# cleanup via scripts/disposable-vm-cleanup.py even on signal / abnormal exit.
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
    "$OOBE_BIN" \
    "$FRESCOD_BIN" \
    "$ARCAD_BIN" \
    "$ARCA_PROBE_BIN" \
    "$RESULTS_FILE" <<'PY' || py_rc=$?
import base64
import fcntl
import hashlib
import io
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
    OOBE_BIN,
    FRESCOD_BIN,
    ARCAD_BIN,
    ARCA_PROBE_BIN,
    RESULTS_FILE,
) = sys.argv[1:19]

RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
TARGET_RAW = os.path.join(VM_DIR, TARGET_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "tier-n-ui-serial.log")

GIB = 1024 * 1024 * 1024
DISK_SIZE_BYTES = 6 * GIB
ROOT_PROMPT_RX = rb"(?:root@[^\r\n]*#|\r?\n# )"
CROCKFORD_6X5_RE = re.compile(r"^[0-9A-HJKMNP-TV-Z]{5}(-[0-9A-HJKMNP-TV-Z]{5}){5}$")

# Exact 1280x720 fullscreen hit-test coordinates for `atrium-install`
# (derived from conditor/atrium-install/src/views/mod.rs & atrium-chrome/src/header.rs):
#   card_rect(1280, 720, try_live=false):
#     margin=10, cw=clamp(1260,320,1220)=1220, ch=700 -> cx=30, cy=10
#     inner (stroke=1): ix=31, iy=11, iw=1218, ih=698 (right=1249, bottom=709)
#   HeaderBar (h=38, y0=11, HEADER_BTN_SIZE=24, HEADER_BTN_GAP=4, space::XS=8):
#     btn_y = 11 + (38-24)/2 = 18 -> y in [18, 42], center y = 30
#     right_actions = [Theme, Log, Power], laid out right-to-left from rx = 1249-8 = 1241:
#       Power: [1217, 1241], Log: [1189, 1213], Theme: [1161, 1185] -> center x = 1173
#   Action Footer (STATUS_BAR_H=28, FOOTER_H=52, space::MD=16, btn_h=32, cta_w=124):
#     status_y = 709-28 = 681, footer_y = 681-52 = 629
#     btn_y = 629 + (52-32)/2 = 639 -> y in [639, 671], center y = 655
#     rx = 1249-16 = 1233 -> Continue: [1109, 1233] -> center x = 1171
THEME_BTN_X, THEME_BTN_Y = 1173, 30
CONTINUE_BTN_X, CONTINUE_BTN_Y = 1171, 655
MIN_DARK_LUMA_DROP = 40.0

EXPECTED_CHECKS = (
    "host_fixtures_and_stage_tar",
    "guest_tier_n_arcad_start",
    "guest_tier_n_oobe_seal",
    "guest_tier_n_unlock_and_reject",
    "guest_tier_n_crockford_recover",
    "guest_tier_n_anti_downgrade_fail_closed",
    "shot_oobe_tier_n_step1",
    "interactive_theme_toggle_dark",
    "interactive_click_step1_to_step2",
    "interactive_click_step2_to_step3",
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
    luma_sum = 0.0
    luma_cnt = 0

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
                    r, g, b_ch = cur[p], cur[p + 1], cur[p + 2]
                else:
                    r = g = b_ch = cur[p]
                distinct.add((r, g, b_ch))
                luma_sum += 0.2126 * r + 0.7152 * g + 0.0722 * b_ch
                luma_cnt += 1
        prev = cur

    mean_luma = (luma_sum / luma_cnt) if luma_cnt else 0.0
    return pw, ph, len(distinct), mean_luma


def check_png_1280x720_non_blank(png_bytes, out_path=None):
    """Validate 1280x720 8-bit PNG, check >= 16 distinct colors, return (ok, note, mean_luma)."""
    if len(png_bytes) < 33 or png_bytes[:8] != b"\x89PNG\r\n\x1a\n" or png_bytes[12:16] != b"IHDR":
        return False, f"invalid PNG header ({len(png_bytes)} B)", 0.0
    pw, ph = struct.unpack(">II", png_bytes[16:24])
    bit_depth = png_bytes[24]
    if pw != 1280 or ph != 720 or bit_depth != 8:
        return False, f"expected 1280x720 8-bit PNG, got {pw}x{ph} bpp={bit_depth}", 0.0

    try:
        from PIL import Image  # type: ignore

        with Image.open(io.BytesIO(png_bytes)) as img:
            if img.size != (1280, 720):
                return False, f"PIL size mismatch: {img.size}", 0.0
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
            # Compute mean Rec.709 luminance via Pillow's C-speed L conversion.
            gray_hist = rgb.convert("L").histogram()
            total_px = pw * ph
            mean_luma = sum(i * c for i, c in enumerate(gray_hist)) / float(total_px)
            n_colors = len(distinct)
    except Exception:
        try:
            pw, ph, n_colors, mean_luma = _decode_png_rgb_stdlib(png_bytes)
        except Exception as exc:
            return False, f"PNG decode error: {exc}", 0.0

    dst_s = f" -> {out_path}" if out_path else ""
    if n_colors < 16:
        return (
            False,
            f"blank/uniform PNG {pw}x{ph} (only {n_colors} colors, luma={mean_luma:.1f}; need >= 16)",
            mean_luma,
        )
    return (
        True,
        f"{pw}x{ph} non-blank ({n_colors} colors, luma={mean_luma:.1f}, {len(png_bytes)} B){dst_s}",
        mean_luma,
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


results = {}
active_proc = None

# Stage stripped binaries and Phosphor/IBM Plex fonts into STAGE_TAR + 6 GiB sparse target.raw.
try:
    with tempfile.TemporaryDirectory(prefix="conditor-tiern-stage-") as td:
        bin_map = [
            ("conditord", CONDITORD_BIN),
            ("atrium-install", INSTALL_GUI_BIN),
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

    with open(TARGET_RAW, "wb") as f:
        f.truncate(DISK_SIZE_BYTES)
    results["host_fixtures_and_stage_tar"] = (
        0,
        f"target=6GiB sparse blank, stage_tar={os.path.getsize(STAGE_TAR)}B (6 stripped bins + fonts)",
    )
except Exception as exc:
    results["host_fixtures_and_stage_tar"] = (1, str(exc))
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

        GATE_DIR = "/root/conditor-tier-n-ui-gate"
        RUN_DIR = f"{GATE_DIR}/run"
        SOCK = "/atrium/sockets/installer/conditord.sock"
        MARKER = "/etc/atrium/live-media.marker"

        # Stage binaries onto guest local disk (never execve off a host share), install fonts & accounts.
        prep_cmd = (
            f"rm -rf {GATE_DIR}; mkdir -m 0700 -p {GATE_DIR} {RUN_DIR} && "
            f"tar xf /dev/vtbd1 -C {GATE_DIR} && "
            f"mkdir -p /usr/local/bin /etc/atrium /atrium/sockets/installer "
            f"/usr/share/fonts/atrium/phosphor /usr/share/fonts/atrium/ibm-plex /usr/local/share/fonts/ibm-plex && "
            f"cp {GATE_DIR}/arcad {GATE_DIR}/arca-probe {GATE_DIR}/atrium-oobe /usr/local/bin/ && "
            f"chmod 0755 /usr/local/bin/arcad /usr/local/bin/arca-probe /usr/local/bin/atrium-oobe && "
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

        # =====================================================================
        # Suite 1 — Live Tier N (No-TPM) arcad + atrium-oobe + Anti-Downgrade
        # =====================================================================
        ARCA_BASE = "/var/run/conditor-tier-n-arca"
        ARCA_STATE = "/var/db/conditor-tier-n-arca"
        ARCA_SOCK_DIR = f"{ARCA_BASE}/sock"
        ARCA_SOCK = f"{ARCA_SOCK_DIR}/arcad.sock"
        ARCA_LOG = f"{ARCA_BASE}/logs/arcad.log"
        ARCA_PID = f"{ARCA_BASE}/run/arcad.pid"
        ARCA_REG = f"{ARCA_BASE}/registry"
        OOBE_WORK = f"{ARCA_BASE}/oobe"

        PASS1 = "Atrium-TierN-Pass1-2026"
        PASS2 = "Atrium-TierN-Recovered2-2026"
        WRONG_PASS = "Wrong-TierN-Pass-9999"

        TIER_N_OOBE_TOML = (
            "schema = 1\n"
            'username = "atrium"\n'
            'full_name = "Atrium Tier N"\n'
            'hostname = "atrium-tiern"\n'
            'timezone = "UTC"\n'
            'keymap = "us"\n'
            "use_24h_clock = true\n"
            "enable_scratch_workspace = false\n"
            "gpu_trial_armed = false\n"
            'tpm_tier_detected = "N"\n'
        )
        TIER_N_OOBE_B64 = base64.b64encode(TIER_N_OOBE_TOML.encode()).decode()

        # 1a. guest_tier_n_arcad_start
        arcad_start_cmd = (
            f"rm -rf {ARCA_BASE} {ARCA_STATE} && "
            f"mkdir -p {ARCA_SOCK_DIR} {ARCA_BASE}/logs {ARCA_BASE}/run {OOBE_WORK} {ARCA_STATE} && "
            f"chmod 0711 {ARCA_BASE} && chmod 0755 {ARCA_SOCK_DIR} && "
            f"chown _arca:_arca {ARCA_STATE} {ARCA_SOCK_DIR} {ARCA_BASE}/logs {ARCA_BASE}/run && "
            f"chmod 0700 {ARCA_STATE} {ARCA_BASE}/logs {ARCA_BASE}/run && "
            f"chown _ostiarius:_ostiarius {OOBE_WORK} && chmod 0700 {OOBE_WORK} && "
            f": > {ARCA_REG} && chmod 0644 {ARCA_REG} && "
            f"tpm_absent=0; test ! -e /dev/tpm0 && tpm_absent=1; "
            f"SHELL=/bin/sh su -m _arca -c \"ARCA_DIR='{ARCA_STATE}' ARCA_SOCKET='{ARCA_SOCK}' "
            f"ARCA_APP_REGISTRY='{ARCA_REG}' ARCA_SIGILLUM_SOCKET=none ARCA_VESTIBULUM_UID=50093 "
            f"ARCA_TPM_PATH=none /usr/local/bin/arcad >'{ARCA_LOG}' 2>&1 & echo \\$! > '{ARCA_PID}'\"; "
            f"i=0; while [ $i -lt 40 ] && [ ! -S {ARCA_SOCK} ]; do sleep 0.25; i=$((i+1)); done; "
            f"sock_ok=0; test -S {ARCA_SOCK} && sock_ok=1; "
            f"mkey=$(stat -f '%Lp' {ARCA_STATE}/machine.key 2>/dev/null || echo 0); "
            f"mtpm=0; test -e {ARCA_STATE}/machine.tpm && mtpm=1; "
            f"cat {ARCA_LOG} 2>/dev/null || true; "
            f"printf '\\nTIERN_ARCAD TPM_ABSENT=%s SOCK=%s MKEY=%s MTPM=%s\\n' "
            f"\"$tpm_absent\" \"$sock_ok\" \"$mkey\" \"$mtpm\""
        )
        arcad_start_out = send_cmd(proc, reader, arcad_start_cmd, "TIERNARCAD", 90)
        write_evidence("guest_tier_n_arcad_start.log", arcad_start_out)
        m_as = re.search(
            r"^TIERN_ARCAD TPM_ABSENT=(\d+) SOCK=(\d+) MKEY=(\d+) MTPM=(\d+)\r?$",
            arcad_start_out,
            re.M,
        )
        arcad_ok = bool(
            m_as
            and m_as.group(1) == "1"
            and m_as.group(2) == "1"
            and m_as.group(3) == "600"
            and m_as.group(4) == "0"
        )
        results["guest_tier_n_arcad_start"] = (
            0 if arcad_ok else 1,
            m_as.group(0) if m_as else f"Tier N arcad startup failed: {arcad_start_out[-240:]}",
        )

        # 1b. guest_tier_n_oobe_seal
        seal_ok = False
        if arcad_ok:
            seal_cmd = (
                f"(umask 077 && "
                f"printf '%s' '{TIER_N_OOBE_B64}' | b64decode -r > {OOBE_WORK}/oobe-pending.toml && "
                f"printf '%s\\n' '{PASS1}' > {OOBE_WORK}/pass1.txt && "
                f"printf '%s\\n' '{PASS2}' > {OOBE_WORK}/pass2.txt && "
                f"chown _ostiarius:_ostiarius {OOBE_WORK}/oobe-pending.toml {OOBE_WORK}/pass1.txt {OOBE_WORK}/pass2.txt && "
                f"chmod 0600 {OOBE_WORK}/oobe-pending.toml {OOBE_WORK}/pass1.txt {OOBE_WORK}/pass2.txt) && "
                f"rm -f {OOBE_WORK}/recovery.txt && "
                f"SHELL=/bin/sh su -m _ostiarius -c \"ARCA_SOCKET='{ARCA_SOCK}' /usr/local/bin/atrium-oobe --first-boot-cli "
                f"--oobe-file '{OOBE_WORK}/oobe-pending.toml' --passcode-file '{OOBE_WORK}/pass1.txt' "
                f"--recovery-out '{OOBE_WORK}/recovery.txt'\" > {RUN_DIR}/oobe-first-boot.log 2>&1; "
                f"fb_rc=$?; cat {RUN_DIR}/oobe-first-boot.log; "
                f"rec_mode=$(stat -f '%Lp' {OOBE_WORK}/recovery.txt 2>/dev/null || echo 0); "
                f"rec_val=$(tr -d '\\r\\n' < {OOBE_WORK}/recovery.txt 2>/dev/null || echo MISSING); "
                f"oobe_left=0; test -e {OOBE_WORK}/oobe-pending.toml && oobe_left=1; "
                f"utpm=0; test -e {ARCA_STATE}/users/atrium/user.tpm && utpm=1; "
                f"uhdr=$(dd if={ARCA_STATE}/users/atrium/header bs=8 count=1 2>/dev/null | tr -cd 'A-Z0-9' || echo MISSING); "
                f"printf '\\nTIERN_SEAL RC=%s REC_MODE=%s REC_CODE=%s OOBE_LEFT=%s UTPM=%s UHDR=%s\\n' "
                f"\"$fb_rc\" \"$rec_mode\" \"$rec_val\" \"$oobe_left\" \"$utpm\" \"$uhdr\""
            )
            seal_out = send_cmd(proc, reader, seal_cmd, "TIERNSEAL", 120)
            write_evidence("guest_tier_n_oobe_seal.log", seal_out)
            m_seal = re.search(
                r"^TIERN_SEAL RC=(\d+) REC_MODE=(\d+) REC_CODE=(\S+) OOBE_LEFT=(\d+) UTPM=(\d+) UHDR=(\S+)\r?$",
                seal_out,
                re.M,
            )
            seal_ok = bool(
                m_seal
                and m_seal.group(1) == "0"
                and m_seal.group(2) == "600"
                and CROCKFORD_6X5_RE.match(m_seal.group(3)) is not None
                and m_seal.group(4) == "0"
                and m_seal.group(5) == "0"
                and m_seal.group(6) == "ARCAHDR3"
            )
            seal_summary = (
                "rc=0 rec_mode=600 crockford_6x5=valid oobe_removed=1 user.tpm=absent hdr=ARCAHDR3"
                if seal_ok
                else f"Tier N first-boot-cli seal failed: {m_seal.group(0) if m_seal else seal_out[-200:]}"
            )
            results["guest_tier_n_oobe_seal"] = (0 if seal_ok else 1, seal_summary)
        else:
            results["guest_tier_n_oobe_seal"] = (1, "skipped because guest_tier_n_arcad_start failed")

        # 1c. guest_tier_n_unlock_and_reject + 1d. guest_tier_n_crockford_recover
        if arcad_ok and seal_ok:
            probe_cmd = (
                f"lck=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' lock atrium\"); "
                f"bad=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' unlock atrium '{WRONG_PASS}'\"); "
                f"ok1=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' unlock atrium '{PASS1}'\"); "
                f"lck2=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' lock atrium\"); "
                f"printf '\\nTIERN_PROBE LCK=[%s] BAD=[%s] OK1=[%s] LCK2=[%s]\\n' \"$lck\" \"$bad\" \"$ok1\" \"$lck2\""
            )
            probe_out = send_cmd(proc, reader, probe_cmd, "TIERNPROBE", 90)
            write_evidence("guest_tier_n_unlock_and_reject.log", probe_out)
            m_ap = re.search(
                r"^TIERN_PROBE LCK=\[([^\]]*)\] BAD=\[([^\]]*)\] OK1=\[([^\]]*)\] LCK2=\[([^\]]*)\]\r?$",
                probe_out,
                re.M,
            )
            ap_ok = bool(
                m_ap
                and m_ap.group(1) == "status=0 body="
                and m_ap.group(2) == "error Refused(9)"
                and m_ap.group(3) == "unlocked Existing"
                and m_ap.group(4) == "status=0 body="
            )
            results["guest_tier_n_unlock_and_reject"] = (
                0 if ap_ok else 1,
                m_ap.group(0) if m_ap else f"arca-probe unlock/reject failed: {probe_out[-200:]}",
            )

            rec_cmd = (
                f"SHELL=/bin/sh su -m _ostiarius -c \"ARCA_SOCKET='{ARCA_SOCK}' /usr/local/bin/atrium-oobe --recover-cli "
                f"--user atrium --recovery-file '{OOBE_WORK}/recovery.txt' "
                f"--new-passcode-file '{OOBE_WORK}/pass2.txt'\" > {RUN_DIR}/oobe-recover.log 2>&1; "
                f"rec_rc=$?; cat {RUN_DIR}/oobe-recover.log; "
                f"rec_ok_line=$(grep -c '^RECOVER_OK user=atrium$' {RUN_DIR}/oobe-recover.log || true); "
                f"lck=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' lock atrium\"); "
                f"old=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' unlock atrium '{PASS1}'\"); "
                f"new=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' unlock atrium '{PASS2}'\"); "
                f"printf '\\nTIERN_RECOVER RC=%s LINE=%s LCK=[%s] OLD=[%s] NEW=[%s]\\n' "
                f"\"$rec_rc\" \"$rec_ok_line\" \"$lck\" \"$old\" \"$new\""
            )
            rec_out = send_cmd(proc, reader, rec_cmd, "TIERNRECOVER", 120)
            write_evidence("guest_tier_n_crockford_recover.log", rec_out)
            m_rec = re.search(
                r"^TIERN_RECOVER RC=(\d+) LINE=(\d+) LCK=\[([^\]]*)\] OLD=\[([^\]]*)\] NEW=\[([^\]]*)\]\r?$",
                rec_out,
                re.M,
            )
            rec_ok = bool(
                m_rec
                and m_rec.group(1) == "0"
                and m_rec.group(2) == "1"
                and m_rec.group(3) == "status=0 body="
                and m_rec.group(4) == "error Refused(9)"
                and m_rec.group(5) == "unlocked Existing"
            )
            results["guest_tier_n_crockford_recover"] = (
                0 if rec_ok else 1,
                m_rec.group(0) if m_rec else f"Tier N recover-cli failed: {rec_out[-200:]}",
            )
        else:
            why = "skipped because Tier N arcad start or OOBE seal failed"
            results["guest_tier_n_unlock_and_reject"] = (1, why)
            results["guest_tier_n_crockford_recover"] = (1, why)

        # Stop Suite 1a-1d arcad cleanly before anti-downgrade test.
        send_cmd(
            proc,
            reader,
            f"if [ -f {ARCA_PID} ]; then kill \"$(cat {ARCA_PID})\" 2>/dev/null || true; sleep 1; fi; "
            f"pkill -x arcad 2>/dev/null || true",
            "STOPARCA1",
            30,
        )

        # 1e. guest_tier_n_anti_downgrade_fail_closed
        # Synthetic 0600 machine.tpm (64 bytes) on a machine with no /dev/tpm0 (ARCA_TPM_PATH unset).
        # Per arca/arcad/src/server.rs::ensure_tpm & arcad.rs:
        # arcad detects `has_enrolled_state` via `machine.tpm`, refuses Tier N downgrade
        # ("TPM-enrolled state exists in ..., but no TPM is available; failing closed"),
        # latches `tpm_failed = true`, never creates `machine.key` or `machine/header`,
        # and refuses `V_CREATE` (via `arca-probe unlock`) with `status::INTERNAL` (Refused(7)).
        # Note: `op::V_KDF` writes only the benign Argon2id salt/params record (`users/atrium/kdf`)
        # before `V_CREATE` refuses; neither `users/atrium/header` nor `users/atrium/user.tpm` is created.
        AD_BASE = "/var/run/conditor-tier-n-ad"
        AD_STATE = "/var/db/conditor-tier-n-ad"
        AD_SOCK_DIR = f"{AD_BASE}/sock"
        AD_SOCK = f"{AD_SOCK_DIR}/arcad.sock"
        AD_LOG = f"{AD_BASE}/logs/arcad.log"
        AD_PID = f"{AD_BASE}/run/arcad.pid"
        AD_RC = f"{AD_BASE}/run/arcad.rc"
        AD_REG = f"{AD_BASE}/registry"

        ad_cmd = (
            f"rm -rf {AD_BASE} {AD_STATE} && "
            f"mkdir -p {AD_SOCK_DIR} {AD_BASE}/logs {AD_BASE}/run {AD_STATE} && "
            f"chmod 0711 {AD_BASE} && chmod 0755 {AD_SOCK_DIR} && "
            f"chown _arca:_arca {AD_STATE} {AD_SOCK_DIR} {AD_BASE}/logs {AD_BASE}/run && "
            f"chmod 0700 {AD_STATE} {AD_BASE}/logs {AD_BASE}/run && "
            f": > {AD_REG} && chmod 0644 {AD_REG} && "
            f"(umask 077 && dd if=/dev/urandom of={AD_STATE}/machine.tpm bs=64 count=1 2>/dev/null && "
            f"chown _arca:_arca {AD_STATE}/machine.tpm && chmod 0600 {AD_STATE}/machine.tpm) && "
            f"tpm_absent=0; test ! -e /dev/tpm0 && tpm_absent=1; "
            f"SHELL=/bin/sh su -m _arca -c \"unset ARCA_TPM_PATH ARCA_TPM_SWTPM; "
            f"(ARCA_DIR='{AD_STATE}' ARCA_SOCKET='{AD_SOCK}' ARCA_APP_REGISTRY='{AD_REG}' "
            f"ARCA_SIGILLUM_SOCKET=none ARCA_VESTIBULUM_UID=50093 "
            f"/usr/local/bin/arcad >'{AD_LOG}' 2>&1; echo \\$? > '{AD_RC}') & echo \\$! > '{AD_PID}'\"; "
            f"i=0; while [ $i -lt 30 ] && [ ! -f {AD_RC} ] && [ ! -S {AD_SOCK} ]; do sleep 0.25; i=$((i+1)); done; "
            f"sleep 0.5; "
            f"exited=0; rc=running; if [ -f {AD_RC} ]; then exited=1; rc=$(cat {AD_RC}); fi; "
            f"sock_ok=0; test -S {AD_SOCK} && sock_ok=1; "
            f"mkey=0; test -e {AD_STATE}/machine.key && mkey=1; "
            f"mhdr=0; test -e {AD_STATE}/machine/header && mhdr=1; "
            f"probe_out='NOT_BOUND'; "
            f"if [ \"$sock_ok\" = 1 ]; then "
            f"  probe_out=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{AD_SOCK}' unlock atrium '{PASS1}'\"); "
            f"fi; "
            f"uhdr=0; test -e {AD_STATE}/users/atrium/header && uhdr=1; "
            f"utpm=0; test -e {AD_STATE}/users/atrium/user.tpm && utpm=1; "
            f"log_fc=0; grep -q 'TPM-enrolled state exists' {AD_LOG} 2>/dev/null && "
            f"grep -q 'failing closed' {AD_LOG} 2>/dev/null && log_fc=1; "
            f"log_unsealed=0; grep -q 'machine store: Unsealed' {AD_LOG} 2>/dev/null && log_unsealed=1; "
            f"cat {AD_LOG} 2>/dev/null || true; "
            f"pkill -x arcad 2>/dev/null || true; "
            f"printf '\\nAD_CHECK TPM_ABSENT=%s EXITED=%s RC=%s SOCK=%s MKEY=%s MHDR=%s UHDR=%s UTPM=%s LOG_FC=%s LOG_UNSEALED=%s PROBE=[%s]\\n' "
            f"\"$tpm_absent\" \"$exited\" \"$rc\" \"$sock_ok\" \"$mkey\" \"$mhdr\" \"$uhdr\" \"$utpm\" \"$log_fc\" \"$log_unsealed\" \"$probe_out\""
        )
        ad_out = send_cmd(proc, reader, ad_cmd, "TIERNAD", 90)
        write_evidence("guest_tier_n_anti_downgrade_fail_closed.log", ad_out)
        m_ad = re.search(
            r"^AD_CHECK TPM_ABSENT=(\d+) EXITED=(\d+) RC=(\S+) SOCK=(\d+) MKEY=(\d+) MHDR=(\d+) UHDR=(\d+) UTPM=(\d+) LOG_FC=(\d+) LOG_UNSEALED=(\d+) PROBE=\[([^\]]*)\]\r?$",
            ad_out,
            re.M,
        )
        ad_ok = False
        if m_ad:
            ad_tpm_abs = m_ad.group(1) == "1"
            ad_exited = m_ad.group(2) == "1"
            ad_rc_str = m_ad.group(3)
            ad_sock = m_ad.group(4) == "1"
            ad_no_mkey = m_ad.group(5) == "0"
            ad_no_mhdr = m_ad.group(6) == "0"
            ad_no_uhdr = m_ad.group(7) == "0"
            ad_no_utpm = m_ad.group(8) == "0"
            ad_log_fc = m_ad.group(9) == "1"
            ad_log_unsealed = m_ad.group(10) == "1"
            ad_probe = m_ad.group(11)
            # Fail-closed holds in either mode:
            #  (a) arcad exited non-zero without binding socket, OR
            #  (b) arcad latched tpm_failed=true (machine store: Unsealed) and refused user creation with Refused(7).
            exited_fail_closed = ad_exited and ad_rc_str != "0" and not ad_sock
            latched_fail_closed = ad_sock and ad_log_unsealed and ad_probe == "error Refused(7)"
            ad_ok = bool(
                ad_tpm_abs
                and ad_no_mkey
                and ad_no_mhdr
                and ad_no_uhdr
                and ad_no_utpm
                and ad_log_fc
                and (exited_fail_closed or latched_fail_closed)
            )
        results["guest_tier_n_anti_downgrade_fail_closed"] = (
            0 if ad_ok else 1,
            m_ad.group(0) if m_ad else f"anti-downgrade fail-closed check failed: {ad_out[-240:]}",
        )

        # =====================================================================
        # Suite 2 — Live Tier N OOBE Step 1 + Interactive FRESCOD_INPUT_SOCK GUI
        # =====================================================================

        # 2a. shot_oobe_tier_n_step1 (`oobe-tier-n-step1.png`) — live `atrium-oobe --first-boot` (NO --demo)
        oobe_shot_dir = f"{RUN_DIR}/shot-oobe"
        oobe_png_host = os.path.join(EVIDENCE_DIR, "oobe-tier-n-step1.png")
        oobe_shot_cmd = (
            f"rm -rf {oobe_shot_dir}; mkdir -m 0700 -p {oobe_shot_dir} && cd {oobe_shot_dir} && "
            f"(umask 077 && printf '%s' '{TIER_N_OOBE_B64}' | b64decode -r > {oobe_shot_dir}/oobe-pending.toml && "
            f"chmod 0600 {oobe_shot_dir}/oobe-pending.toml) && "
            f"env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_OUTPUTS=1280x720 "
            f"FRESCOD_HEADLESS_PNG={oobe_shot_dir}/screen "
            f"FRESCOD_SOCK={oobe_shot_dir}/fresco.sock FRESCOD_WM_SOCK={oobe_shot_dir}/wm.sock "
            f"FRESCOD_INPUT_SOCK={oobe_shot_dir}/inject.sock "
            f"daemon -f -o {oobe_shot_dir}/frescod.log {GATE_DIR}/frescod </dev/null; "
            f"i=0; while [ $i -lt 45 ] && [ ! -S {oobe_shot_dir}/fresco.sock ]; do sleep 1; i=$((i+1)); done; "
            f"if [ ! -S {oobe_shot_dir}/fresco.sock ]; then printf '\\nOOBE_SHOT=NO_FRESCOD\\n'; cat {oobe_shot_dir}/frescod.log; else "
            f"  rm -f {oobe_shot_dir}/screen*.png; "
            f"  env HOME={oobe_shot_dir} FRESCO_SOCKET={oobe_shot_dir}/fresco.sock "
            f"  daemon -f -o {oobe_shot_dir}/app.log /usr/local/bin/atrium-oobe --first-boot "
            f"  --oobe-file {oobe_shot_dir}/oobe-pending.toml </dev/null; "
            f"  i=0; shot=''; "
            f"  while [ $i -lt 30 ]; do "
            f"    shot=$(ls -t {oobe_shot_dir}/screen*.png 2>/dev/null | head -1); "
            f"    if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then sleep 2; break; fi; "
            f"    sleep 1; i=$((i+1)); "
            f"  done; "
            f"  alive=0; pgrep -x atrium-oobe >/dev/null 2>&1 && alive=1; "
            f"  panicked=0; grep -qi 'panicked' {oobe_shot_dir}/app.log 2>/dev/null && panicked=1; "
            f"  shot=$(ls -t {oobe_shot_dir}/screen*.png 2>/dev/null | head -1); "
            f"  printf '\\nOOBE_SHOT=DONE ALIVE=%s PANICKED=%s SHOT=%s\\n' \"$alive\" \"$panicked\" \"$shot\"; "
            f"  if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then "
            f"    printf '__PNG_BEGIN__\\n'; b64encode \"$shot\" dummy | sed '1d;$d'; printf '__PNG_END__\\n'; "
            f"  fi; "
            f"  pkill -x atrium-oobe 2>/dev/null || true; sleep 1; "
            f"  pkill -x frescod 2>/dev/null || true; sleep 1; "
            f"  printf '__APP_LOG__\\n'; cat {oobe_shot_dir}/app.log 2>/dev/null || true; "
            f"fi"
        )
        oobe_shot_out = send_cmd(proc, reader, oobe_shot_cmd, "OOBESHOT", 150)
        write_evidence("shot_oobe_tier_n_step1.log", oobe_shot_out)
        m_os = re.search(r"^OOBE_SHOT=DONE ALIVE=(\d+) PANICKED=(\d+) SHOT=(\S*)\r?$", oobe_shot_out, re.M)
        oobe_png_bytes = extract_b64_png(oobe_shot_out)
        oobe_shot_ok = False
        oobe_shot_note = "no PNG captured"
        if m_os and m_os.group(1) == "1" and m_os.group(2) == "0" and oobe_png_bytes:
            with open(oobe_png_host, "wb") as pf:
                pf.write(oobe_png_bytes)
            oobe_shot_ok, oobe_shot_note, _ = check_png_1280x720_non_blank(oobe_png_bytes, oobe_png_host)
        elif m_os:
            oobe_shot_note = f"oobe status: {m_os.group(0)}"
        results["shot_oobe_tier_n_step1"] = (0 if oobe_shot_ok else 1, oobe_shot_note)

        # 2b-2d. Start real conditord + interactive headless frescod + atrium-install (NO --demo)
        inter_dir = f"{RUN_DIR}/interactive"
        inter_setup_cmd = (
            f"rm -rf {inter_dir}; mkdir -m 0700 -p {inter_dir} && cd {inter_dir} && "
            f"pkill -x conditord 2>/dev/null || true; rm -f {SOCK}; "
            f"daemon -f -o {inter_dir}/conditord.log {GATE_DIR}/conditord "
            f"--socket {SOCK} --live-marker {MARKER} </dev/null; "
            f"i=0; while [ $i -lt 30 ] && [ ! -S {SOCK} ]; do sleep 1; i=$((i+1)); done; "
            f"cd_ok=0; cd_mode=0; cd_grp=MISSING; "
            f"if [ -S {SOCK} ]; then cd_ok=1; cd_mode=$(stat -f %Lp {SOCK}); cd_grp=$(stat -f %Sg {SOCK}); fi; "
            f"if [ \"$cd_ok\" != 1 ]; then "
            f"  printf '\\nINTER_INIT=NO_CONDITORD\\n'; cat {inter_dir}/conditord.log 2>/dev/null || true; "
            f"else "
            f"  env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_OUTPUTS=1280x720 "
            f"  FRESCOD_HEADLESS_PNG={inter_dir}/screen "
            f"  FRESCOD_SOCK={inter_dir}/fresco.sock FRESCOD_WM_SOCK={inter_dir}/wm.sock "
            f"  FRESCOD_INPUT_SOCK={inter_dir}/inject.sock "
            f"  daemon -f -o {inter_dir}/frescod.log {GATE_DIR}/frescod </dev/null; "
            f"  i=0; while [ $i -lt 45 ] && {{ [ ! -S {inter_dir}/fresco.sock ] || [ ! -S {inter_dir}/inject.sock ]; }}; do "
            f"    sleep 1; i=$((i+1)); "
            f"  done; "
            f"  if [ ! -S {inter_dir}/fresco.sock ] || [ ! -S {inter_dir}/inject.sock ]; then "
            f"    printf '\\nINTER_INIT=NO_FRESCOD\\n'; cat {inter_dir}/frescod.log 2>/dev/null || true; "
            f"  else "
            f"    rm -f {inter_dir}/screen*.png; "
            f"    env HOME={inter_dir} FRESCO_SOCKET={inter_dir}/fresco.sock "
            f"    daemon -f -o {inter_dir}/app.log {GATE_DIR}/atrium-install --socket {SOCK} </dev/null; "
            f"    i=0; shot=''; "
            f"    while [ $i -lt 30 ]; do "
            f"      shot=$(ls -t {inter_dir}/screen*.png 2>/dev/null | head -1); "
            f"      if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then sleep 2; break; fi; "
            f"      sleep 1; i=$((i+1)); "
            f"    done; "
            f"    alive=0; pgrep -x atrium-install >/dev/null 2>&1 && alive=1; "
            f"    panicked=0; grep -qi 'panicked' {inter_dir}/app.log 2>/dev/null && panicked=1; "
            f"    conn_err=0; grep -qi 'failed to connect' {inter_dir}/app.log 2>/dev/null && conn_err=1; "
            f"    shot=$(ls -t {inter_dir}/screen*.png 2>/dev/null | head -1); "
            f"    printf '\\nINTER_INIT=DONE CD_MODE=%s CD_GRP=%s ALIVE=%s PANICKED=%s CONN_ERR=%s SHOT=%s\\n' "
            f"      \"$cd_mode\" \"$cd_grp\" \"$alive\" \"$panicked\" \"$conn_err\" \"$shot\"; "
            f"    if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then "
            f"      cp \"$shot\" {inter_dir}/baseline-light.png && "
            f"      printf '__PNG_BEGIN__\\n'; b64encode {inter_dir}/baseline-light.png dummy | sed '1d;$d'; printf '__PNG_END__\\n'; "
            f"    fi; "
            f"  fi; "
            f"fi"
        )
        inter_init_out = send_cmd(proc, reader, inter_setup_cmd, "INTERINIT", 150)
        write_evidence("interactive_init_light_welcome.log", inter_init_out)
        m_ii = re.search(
            r"^INTER_INIT=DONE CD_MODE=(\d+) CD_GRP=(\S+) ALIVE=(\d+) PANICKED=(\d+) CONN_ERR=(\d+) SHOT=(\S*)\r?$",
            inter_init_out,
            re.M,
        )
        light_png_bytes = extract_b64_png(inter_init_out)
        init_ok = False
        sha_light_s1 = None
        luma_light = 0.0
        init_err = "interactive session initialization failed"
        if (
            m_ii
            and m_ii.group(1) == "660"
            and m_ii.group(2) == "_installer"
            and m_ii.group(3) == "1"
            and m_ii.group(4) == "0"
            and m_ii.group(5) == "0"
            and light_png_bytes
        ):
            ok_l, note_l, luma_light = check_png_1280x720_non_blank(light_png_bytes)
            if ok_l:
                init_ok = True
                sha_light_s1 = hashlib.sha256(light_png_bytes).hexdigest()
            else:
                init_err = f"initial Light Welcome PNG invalid: {note_l}"
        elif m_ii:
            init_err = f"interactive init bad state: {m_ii.group(0)}"

        def inject_click_and_capture(tag, x, y, prep_move=None, out_name="out.png"):
            move_prefix = f"MOVE {prep_move[0]} {prep_move[1]}\\n" if prep_move else ""
            cmd = (
                f"rm -f {inter_dir}/screen*.png; "
                f"printf '{move_prefix}MOVE {x} {y}\\nBTN 1 1\\nBTN 1 0\\n' | nc -w 3 -N -U {inter_dir}/inject.sock; "
                f"inj_rc=$?; "
                f"i=0; shot=''; "
                f"while [ $i -lt 25 ]; do "
                f"  shot=$(ls -t {inter_dir}/screen*.png 2>/dev/null | head -1); "
                f"  if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then sleep 3; break; fi; "
                f"  sleep 1; i=$((i+1)); "
                f"done; "
                f"alive=0; pgrep -x atrium-install >/dev/null 2>&1 && alive=1; "
                f"panicked=0; grep -qi 'panicked' {inter_dir}/app.log 2>/dev/null && panicked=1; "
                f"conn_err=0; grep -qi 'failed to connect' {inter_dir}/app.log 2>/dev/null && conn_err=1; "
                f"shot=$(ls -t {inter_dir}/screen*.png 2>/dev/null | head -1); "
                f"printf '\\nCLICK_DONE TAG=%s INJ_RC=%s ALIVE=%s PANICKED=%s CONN_ERR=%s SHOT=%s\\n' "
                f"  '{tag}' \"$inj_rc\" \"$alive\" \"$panicked\" \"$conn_err\" \"$shot\"; "
                f"if [ -n \"$shot\" ] && [ -s \"$shot\" ]; then "
                f"  cp \"$shot\" {inter_dir}/{out_name} && "
                f"  printf '__PNG_BEGIN__\\n'; b64encode {inter_dir}/{out_name} dummy | sed '1d;$d'; printf '__PNG_END__\\n'; "
                f"fi"
            )
            return send_cmd(proc, reader, cmd, f"CLK_{tag}", 120)

        sha_dark_s1 = None
        sha_dark_s2 = None

        # 2b. interactive_theme_toggle_dark (`installer-dark-welcome.png`)
        dark_s1_ok = False
        if init_ok:
            clk1_out = inject_click_and_capture(
                "THEME", THEME_BTN_X, THEME_BTN_Y, out_name="installer-dark-welcome.png"
            )
            write_evidence("interactive_theme_toggle_dark.log", clk1_out)
            m_c1 = re.search(
                r"^CLICK_DONE TAG=THEME INJ_RC=(\d+) ALIVE=(\d+) PANICKED=(\d+) CONN_ERR=(\d+) SHOT=(\S*)\r?$",
                clk1_out,
                re.M,
            )
            dark_s1_bytes = extract_b64_png(clk1_out)
            dark_s1_host = os.path.join(EVIDENCE_DIR, "installer-dark-welcome.png")
            note_c1 = "no post-click PNG captured"
            if (
                m_c1
                and m_c1.group(1) == "0"
                and m_c1.group(2) == "1"
                and m_c1.group(3) == "0"
                and m_c1.group(4) == "0"
                and dark_s1_bytes
            ):
                with open(dark_s1_host, "wb") as pf:
                    pf.write(dark_s1_bytes)
                png_ok1, png_note1, luma_dark_s1 = check_png_1280x720_non_blank(dark_s1_bytes, dark_s1_host)
                sha_dark_s1 = hashlib.sha256(dark_s1_bytes).hexdigest()
                luma_drop = luma_light - luma_dark_s1
                if png_ok1 and sha_dark_s1 != sha_light_s1 and luma_drop >= MIN_DARK_LUMA_DROP:
                    dark_s1_ok = True
                    note_c1 = (
                        f"click ({THEME_BTN_X},{THEME_BTN_Y}) Light->Dark "
                        f"luma {luma_light:.1f}->{luma_dark_s1:.1f} (drop={luma_drop:.1f} >= 40), "
                        f"sha={sha_dark_s1[:12]}; {png_note1}"
                    )
                else:
                    note_c1 = (
                        f"Dark mode check failed: png_ok={png_ok1} sha_diff={sha_dark_s1 != sha_light_s1} "
                        f"luma {luma_light:.1f}->{luma_dark_s1:.1f} (drop={luma_drop:.1f}, need >= 40)"
                    )
            elif m_c1:
                note_c1 = f"theme click status: {m_c1.group(0)}"
            results["interactive_theme_toggle_dark"] = (0 if dark_s1_ok else 1, note_c1)
        else:
            results["interactive_theme_toggle_dark"] = (1, init_err)

        # 2c. interactive_click_step1_to_step2 (`installer-dark-hardware.png`)
        dark_s2_ok = False
        if init_ok and dark_s1_ok:
            clk2_out = inject_click_and_capture(
                "STEP2", CONTINUE_BTN_X, CONTINUE_BTN_Y, out_name="installer-dark-hardware.png"
            )
            write_evidence("interactive_click_step1_to_step2.log", clk2_out)
            m_c2 = re.search(
                r"^CLICK_DONE TAG=STEP2 INJ_RC=(\d+) ALIVE=(\d+) PANICKED=(\d+) CONN_ERR=(\d+) SHOT=(\S*)\r?$",
                clk2_out,
                re.M,
            )
            dark_s2_bytes = extract_b64_png(clk2_out)
            dark_s2_host = os.path.join(EVIDENCE_DIR, "installer-dark-hardware.png")
            note_c2 = "no Step 2 PNG captured"
            if (
                m_c2
                and m_c2.group(1) == "0"
                and m_c2.group(2) == "1"
                and m_c2.group(3) == "0"
                and m_c2.group(4) == "0"
                and dark_s2_bytes
            ):
                with open(dark_s2_host, "wb") as pf:
                    pf.write(dark_s2_bytes)
                png_ok2, png_note2, luma_s2 = check_png_1280x720_non_blank(dark_s2_bytes, dark_s2_host)
                sha_dark_s2 = hashlib.sha256(dark_s2_bytes).hexdigest()
                if png_ok2 and sha_dark_s2 != sha_dark_s1:
                    dark_s2_ok = True
                    note_c2 = (
                        f"click ({CONTINUE_BTN_X},{CONTINUE_BTN_Y}) Step 1->2 Hardware (Dark, luma={luma_s2:.1f}), "
                        f"sha={sha_dark_s2[:12]} != {sha_dark_s1[:12]}; {png_note2}"
                    )
                else:
                    note_c2 = (
                        f"Step 1->2 check failed: png_ok={png_ok2} sha_diff={sha_dark_s2 != sha_dark_s1} "
                        f"({png_note2})"
                    )
            elif m_c2:
                note_c2 = f"step 1->2 click status: {m_c2.group(0)}"
            results["interactive_click_step1_to_step2"] = (0 if dark_s2_ok else 1, note_c2)
        else:
            results["interactive_click_step1_to_step2"] = (
                1,
                "skipped because interactive init or Dark Mode toggle failed",
            )

        # 2d. interactive_click_step2_to_step3 (`installer-dark-disk.png`)
        if init_ok and dark_s1_ok and dark_s2_ok:
            clk3_out = inject_click_and_capture(
                "STEP3",
                CONTINUE_BTN_X,
                CONTINUE_BTN_Y,
                prep_move=(CONTINUE_BTN_X - 2, CONTINUE_BTN_Y),
                out_name="installer-dark-disk.png",
            )
            write_evidence("interactive_click_step2_to_step3.log", clk3_out)
            m_c3 = re.search(
                r"^CLICK_DONE TAG=STEP3 INJ_RC=(\d+) ALIVE=(\d+) PANICKED=(\d+) CONN_ERR=(\d+) SHOT=(\S*)\r?$",
                clk3_out,
                re.M,
            )
            dark_s3_bytes = extract_b64_png(clk3_out)
            dark_s3_host = os.path.join(EVIDENCE_DIR, "installer-dark-disk.png")
            dark_s3_ok = False
            note_c3 = "no Step 3 PNG captured"
            if (
                m_c3
                and m_c3.group(1) == "0"
                and m_c3.group(2) == "1"
                and m_c3.group(3) == "0"
                and m_c3.group(4) == "0"
                and dark_s3_bytes
            ):
                with open(dark_s3_host, "wb") as pf:
                    pf.write(dark_s3_bytes)
                png_ok3, png_note3, luma_s3 = check_png_1280x720_non_blank(dark_s3_bytes, dark_s3_host)
                sha_dark_s3 = hashlib.sha256(dark_s3_bytes).hexdigest()
                if png_ok3 and sha_dark_s3 != sha_dark_s2 and sha_dark_s3 != sha_dark_s1:
                    dark_s3_ok = True
                    note_c3 = (
                        f"click ({CONTINUE_BTN_X},{CONTINUE_BTN_Y}) Step 2->3 Disks (Dark, luma={luma_s3:.1f}), "
                        f"sha={sha_dark_s3[:12]} != {sha_dark_s2[:12]}; {png_note3}"
                    )
                else:
                    note_c3 = (
                        f"Step 2->3 check failed: png_ok={png_ok3} "
                        f"sha_diff_s2={sha_dark_s3 != sha_dark_s2} sha_diff_s1={sha_dark_s3 != sha_dark_s1} "
                        f"({png_note3})"
                    )
            elif m_c3:
                note_c3 = f"step 2->3 click status: {m_c3.group(0)}"
            results["interactive_click_step2_to_step3"] = (0 if dark_s3_ok else 1, note_c3)
        else:
            results["interactive_click_step2_to_step3"] = (
                1,
                "skipped because Step 1->2 navigation failed",
            )

        # Capture interactive daemon/app logs and stop cleanly before poweroff.
        logs_out = send_cmd(
            proc,
            reader,
            f"pkill -x atrium-install 2>/dev/null || true; sleep 1; "
            f"pkill -x frescod 2>/dev/null || true; sleep 1; "
            f"pkill -x conditord 2>/dev/null || true; "
            f"printf '\\n__CONDITORD_LOG__\\n'; cat {inter_dir}/conditord.log 2>/dev/null || true; "
            f"printf '\\n__FRESCOD_LOG__\\n'; cat {inter_dir}/frescod.log 2>/dev/null || true; "
            f"printf '\\n__INSTALL_APP_LOG__\\n'; cat {inter_dir}/app.log 2>/dev/null || true",
            "INTERLOGS",
            60,
        )
        write_evidence("interactive_daemons.log", logs_out)

        # =====================================================================
        # Suite 3 — Clean PSCI SYSTEM_OFF Poweroff
        # =====================================================================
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
