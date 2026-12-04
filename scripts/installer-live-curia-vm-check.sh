#!/bin/sh
# installer-live-curia-vm-check.sh: Conditor Wave 9 Track 9B — Live FreeBSD 16
# arm64 HVF Vaahana VM Gate for Real Live GPT Image Assembly (`makefs` +
# `mkimg` via `--from-stage`) and Curia Settings GPU Trial Re-Arm UI
# (docs/spec/conditor.md §2, §4.2, §4.3; docs/spec/curia.md §3a).
#
# Holds `/private/tmp/vaahana-mac-heavy.lock`, clones `base.raw` with `cp -c`,
# attaches a sparse 1.5 GiB VirtIO scratch disk (`conditor-live-work-<pid>.raw`)
# registered with `scripts/disposable-vm-cleanup.py`, stages the validated live
# installer tree + stripped `curia`, `atrium-oobe`, `frescod` + fonts into a
# read-only VirtIO stage tar onto guest local disk (never execve off a host
# share), writes evidence logs and PNGs into `scratch/conditor-live-curia-gate/`,
# and verifies in one arm64 HVF VM boot:
#
#   1. prerequisites: `aarch64`, `vaahana`, UEFI firmware, `base.raw`, sysroot,
#      `llvm-strip`, fonts, `truncate`, `disposable-vm-cleanup.py`, and
#      `scripts/build-live-installer.sh`.
#   2. host_stage_live_media_and_curia: stage validated live installer tree via
#      `sh scripts/build-live-installer.sh --arch arm64 --stage-dir <work_dir>/live-stage --stage-only --root-mib 256`,
#      strip `curia`, `atrium-oobe`, `frescod` (`aarch64-unknown-freebsd`
#      release), and pack `live-stage/` + `build-live-installer.sh` + stripped
#      binaries + Phosphor/IBM Plex fonts into the read-only stage tar.
#   3. guest_build_live_gpt_image: dynamically resolve the 1.5 GiB VirtIO
#      scratch disk via `sysctl -n kern.disks` matching serial
#      `conditor-live-work-*`, GPT-partition/format UFS2 at `/mnt/livework`,
#      copy `/usr/local/share/conditor/live-stage` + `build-live-installer.sh`
#      there, and run `build-live-installer.sh --arch arm64 --from-stage
#      /mnt/livework/live-stage --esp-mib 512 --root-mib 256 -o
#      /mnt/livework/atrium-live-arm64.raw` (real `makefs` + `mkimg`, exit 0,
#      size >= 768 MiB).
#   4. guest_verify_live_gpt_and_esp: `mdconfig -a -t vnode -o readonly`, verify
#      `gpart show` (`GPT`, p1 `efi >= 512M`, p2 `freebsd-ufs` labeled
#      `atrium-live`), `fsck_msdosfs -n` on p1, mount p1 ro and verify
#      `EFI/BOOT/BOOTAA64.EFI`, `EFI/atrium/loader.efi`, `EFI/atrium/loader.conf`.
#   5. guest_verify_live_ufs_and_manifest: `fsck_ffs -n` on p2, mount p2 ro and
#      verify `/etc/atrium/live-media`, `/etc/atrium/live-session.env`
#      (`FRESCOD_SCANOUT=bootfb`), `/boot/loader.conf` (`atrium_bootfb_load="YES"`,
#      NO `atrium_gpu_*_load`), `/usr/share/fonts/atrium/phosphor/Phosphor.ttf`,
#      and SHA-256 verify every line in `/atrium/install-payload/MANIFEST.sha256`
#      with FreeBSD `sha256 -q`; cleanly unmount & `mdconfig -d`, unmount scratch.
#   6. guest_curia_devices_reverted_shot: seed `/var/db/conditor-wave9/`
#      `hardware.toml` & reverted `gpu-trial.state`, launch headless `frescod`
#      (1280x720) + live `curia` (`CURIA_ATRIUM_TPM_BIN=/nonexistent-atrium-tpm`),
#      click Devices (`Which::ALL[4]`), capture `curia-devices-reverted.png`
#      (1280x720 non-blank, distinct SHA from Network initial page).
#   7. guest_curia_click_retry_confirm_shot: click `Retry Accelerated Graphics…`,
#      capture `curia-devices-confirm.png` (1280x720 non-blank, distinct SHA).
#   8. guest_curia_click_arm_and_verify_latch: click `Arm GPU trial`, poll up to
#      10 s for `gpu-trial.state` (`state = "armed"`, `driver = "atrium_gpu_amd"`,
#      `attempts = 0` or omitted, `mode=0600`), let `curia` refresh & repaint,
#      capture `curia-devices-armed.png` (1280x720 non-blank, distinct SHA).
#   9. guest_poweroff: clean `shutdown -p now` PSCI SYSTEM_OFF exit.
#  10. __cleanup__: verify all disposable `.raw` disks (root + scratch) & stage
#      tar removed.
#
# Usage:
#   sh scripts/installer-live-curia-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN       default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI      default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW          default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   SYSROOT           default: <repo>/sysroot
#   VAAHANA_LOCK      default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR      default: <repo>/scratch/conditor-live-curia-gate
#   LLVM_STRIP        default: /opt/homebrew/opt/llvm/bin/llvm-strip
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,66p' "$0"
            exit 0
            ;;
        *)
            printf 'installer-live-curia-vm-check: unknown argument: %s\n' "$1" >&2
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/conditor-live-curia-gate}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
if [ ! -x "$LLVM_STRIP" ]; then
    LLVM_STRIP="$(command -v llvm-strip 2>/dev/null || true)"
fi

# 10 checks total (exact 1:1 with gate_begin):
#   1. prerequisites
#   2. host_stage_live_media_and_curia
#   3. guest_build_live_gpt_image
#   4. guest_verify_live_gpt_and_esp
#   5. guest_verify_live_ufs_and_manifest
#   6. guest_curia_devices_reverted_shot
#   7. guest_curia_click_retry_confirm_shot
#   8. guest_curia_click_arm_and_verify_latch
#   9. guest_poweroff
#  10. __cleanup__
gate_begin installer-live-curia-vm-check 10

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
command -v truncate >/dev/null 2>&1 || gate_abort "truncate missing"

mkdir -p "$EVIDENCE_DIR"

ok "prerequisites ($ARCH, vaahana, uefi, base.raw, sysroot, llvm-strip, fonts, build-live-installer.sh)"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/curia" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin curia) \
        || gate_abort "cross-build curia ($RUST_TARGET)"
    (cd "$ROOT/atrium-oobe" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin atrium-oobe) \
        || gate_abort "cross-build atrium-oobe ($RUST_TARGET)"
    (cd "$ROOT/frescod" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin frescod) \
        || gate_abort "cross-build frescod ($RUST_TARGET)"
fi

CURIA_BIN="$ROOT/curia/target/$RUST_TARGET/release/curia"
OOBE_BIN="$ROOT/atrium-oobe/target/$RUST_TARGET/release/atrium-oobe"
FRESCOD_BIN="$ROOT/frescod/target/$RUST_TARGET/release/frescod"

for req_bin in "$CURIA_BIN" "$OOBE_BIN" "$FRESCOD_BIN"; do
    [ -f "$req_bin" ] || gate_abort "missing cross-built binary: $req_bin (run without --skip-build)"
done

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="conditor-live-curia-root-${RUN_ID}.raw"
WORK_RAW_NAME="conditor-live-work-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/conditor-live-curia-stage-${RUN_ID}.tar"
RESULTS_FILE="$EVIDENCE_DIR/installer-live-curia-results.tsv"
rm -f "$RESULTS_FILE"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" \
        "$RUN_RAW_NAME" "$WORK_RAW_NAME" >/dev/null 2>&1 || true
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
    "$WORK_RAW_NAME" \
    "$STAGE_TAR" \
    "$CURIA_BIN" \
    "$OOBE_BIN" \
    "$FRESCOD_BIN" \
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
    WORK_RAW_NAME,
    STAGE_TAR,
    CURIA_BIN,
    OOBE_BIN,
    FRESCOD_BIN,
    RESULTS_FILE,
) = sys.argv[1:16]

RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
WORK_RAW = os.path.join(VM_DIR, WORK_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "live-curia-serial.log")
ROOT_PROMPT_RX = rb"(?:root@[^\r\n]*#|\r?\n# )"

# Exact 1280x720 Curia coordinates (verified from curia/src/view.rs,
# curia/src/secure_boot.rs, curia/src/gpu_trial.rs, atrium-chrome):
#   Window: 1280x720, text_scale = 1.0 (em(pt) == pt)
#   HEADER_BAR_H = 38.0, STATUS_BAR_H = 28.0 -> body_y = 38.0, y_end = 692.0
#   Sidebar: side_w() = 200.0, row_x = 10.0, row_w = 180.0, row_h = 34.0, row_step = 36.0
#   Which::ALL[4] == Which::Devices:
#     y = 38.0 + space::SM(12.0) + 4 * 36.0 = 194.0
#     rect = [10..190, 194..228] -> center (100, 211)
#   Devices page (x0 = 200 + 28 = 228.0, pw = 1280 - 200 - 56 = 1024.0, right_inner = 228 + 1024 - 16 = 1236.0):
#     y = 38 + 18 + 32 + 26 = 114.0
#     secure_boot_section with CURIA_ATRIUM_TPM_BIN=/nonexistent-atrium-tpm:
#       status is None or Some(Err(_)) -> guidance=None, phase=Idle -> card_h = 84.0, +12 gap = 96.0
#     gpu_trial_section starts at y = 114.0 + 96.0 = 210.0:
#     1) "Retry Accelerated Graphics…" button (curia/src/gpu_trial.rs):
#        y = 210 + 16 = 226.0, h = 30.0 ([226..256], center y = 241)
#        bw = width("Retry Accelerated Graphics…", 13.0, Medium) + 24.0 (~194..199 px with IBMPlexSans)
#        rect = [1236 - bw .. 1236] (~[1037..1236]) -> center (1140, 241)
#     2) "Arm GPU trial" button (Confirming phase, beside "Cancel", curia/src/gpu_trial.rs):
#        btn_y = 210 + 134 = 344.0, h = 30.0 ([344..374], center y = 359)
#        cancel_w = width("Cancel", 13.0, Medium) + 24.0 (~64..67 px) -> cx = 1236 - cancel_w (~1169..1172)
#        arm_w = width("Arm GPU trial", 13.0, Medium) + 24.0 (~103..108 px)
#        ax = cx - 8.0 - arm_w (~1054..1061) .. cx - 8.0 (~1161..1164) -> center (1110, 359)
CURIA_DEVICES_X, CURIA_DEVICES_Y = 100, 211
CURIA_RETRY_X, CURIA_RETRY_Y = 1140, 241
CURIA_ARM_X, CURIA_ARM_Y = 1110, 359

EXPECTED_CHECKS = (
    "host_stage_live_media_and_curia",
    "guest_build_live_gpt_image",
    "guest_verify_live_gpt_and_esp",
    "guest_verify_live_ufs_and_manifest",
    "guest_curia_devices_reverted_shot",
    "guest_curia_click_retry_confirm_shot",
    "guest_curia_click_arm_and_verify_latch",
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
host_work_dir = tempfile.mkdtemp(prefix="conditor-live-curia-work-")

try:
    # ── Check 2: host_stage_live_media_and_curia ──
    try:
        stage_dir = os.path.join(host_work_dir, "live-stage")
        builder_path = os.path.join(ROOT, "scripts", "build-live-installer.sh")
        st_proc = subprocess.run(
            [
                "sh",
                builder_path,
                "--arch",
                "arm64",
                "--stage-dir",
                stage_dir,
                "--stage-only",
                "--root-mib",
                "256",
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        write_evidence(
            "host_stage_live_installer.log",
            (st_proc.stdout or "") + (st_proc.stderr or ""),
        )
        if st_proc.returncode != 0:
            raise RuntimeError(
                f"build-live-installer.sh --stage-only failed (rc={st_proc.returncode}): "
                f"{(st_proc.stderr or st_proc.stdout)[-300:]}"
            )
        if not os.path.isdir(os.path.join(stage_dir, "esp")) or not os.path.isdir(os.path.join(stage_dir, "root")):
            raise RuntimeError("live-stage missing esp/ or root/ subdirectory")
        if not os.path.isfile(os.path.join(stage_dir, "STAGING_SUMMARY.txt")):
            raise RuntimeError("live-stage missing STAGING_SUMMARY.txt")

        strip_dir = os.path.join(host_work_dir, "stripped")
        os.makedirs(strip_dir, exist_ok=True)
        bin_map = [
            ("curia", CURIA_BIN),
            ("atrium-oobe", OOBE_BIN),
            ("frescod", FRESCOD_BIN),
        ]
        with tarfile.open(STAGE_TAR, "w") as tf:
            for arcname, hostpath in bin_map:
                dst = os.path.join(strip_dir, arcname)
                shutil.copy2(hostpath, dst)
                subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
                os.chmod(dst, 0o755)
                tf.add(dst, arcname=arcname)

            builder_dst = os.path.join(strip_dir, "build-live-installer.sh")
            shutil.copy2(builder_path, builder_dst)
            os.chmod(builder_dst, 0o755)
            tf.add(builder_dst, arcname="build-live-installer.sh")

            tf.add(stage_dir, arcname="live-stage")

            phosphor = os.path.join(ROOT, "fonts", "phosphor", "Phosphor.ttf")
            tf.add(phosphor, arcname="fonts/phosphor/Phosphor.ttf")
            ibm_dir = os.path.join(ROOT, "fonts", "ibm-plex")
            if os.path.isdir(ibm_dir):
                for fn in sorted(os.listdir(ibm_dir)):
                    if fn.endswith(".ttf"):
                        tf.add(os.path.join(ibm_dir, fn), arcname=f"fonts/ibm-plex/{fn}")

        sz = os.path.getsize(STAGE_TAR)
        pad = (4096 - (sz % 4096)) % 4096
        if pad:
            with open(STAGE_TAR, "ab") as f:
                f.write(b"\0" * pad)

        results["host_stage_live_media_and_curia"] = (
            0,
            f"live-stage validated (--stage-only --root-mib 256); stage_tar={os.path.getsize(STAGE_TAR)}B (3 stripped bins + fonts)",
        )
    except Exception as exc:
        results["host_stage_live_media_and_curia"] = (1, str(exc))
        raise

    lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
    fcntl.flock(lock_fd, fcntl.LOCK_EX)
    try:
        subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
        subprocess.run(["truncate", "-s", "1536m", WORK_RAW], check=True)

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
            WORK_RAW,
        ]

        with open(SERIAL_LOG, "wb") as logf:
            proc = subprocess.Popen(
                vm_cmd,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
            )
            active_proc = proc
            reader = SerialReader(proc, logf)
            _, p = reader.wait_for(rb"login:", 300)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(ROOT_PROMPT_RX, 60, start_pos=p)

            GATE_DIR = "/root/conditor-live-curia-gate"
            RUN_DIR = f"{GATE_DIR}/run"
            CONDITOR_SHARE = "/usr/local/share/conditor"
            LIVEWORK_MNT = "/mnt/livework"
            LIVE_ESP_MNT = "/mnt/live-esp"
            LIVE_ROOT_MNT = "/mnt/live-root"
            LIVE_IMG = f"{LIVEWORK_MNT}/atrium-live-arm64.raw"

            # Stage binaries, live-stage tree, builder script, and fonts onto guest local disk.
            prep_cmd = (
                f"rm -rf {GATE_DIR} {CONDITOR_SHARE}; "
                f"mkdir -m 0755 -p {GATE_DIR} {RUN_DIR} {CONDITOR_SHARE} && "
                f"tar xf /dev/vtbd1 -C {GATE_DIR} && "
                f"mkdir -p /usr/local/bin /usr/local/share/atrium/bundles "
                f"/usr/share/fonts/atrium/phosphor /usr/share/fonts/atrium/ibm-plex "
                f"/usr/local/share/fonts/phosphor /usr/local/share/fonts/ibm-plex && "
                f"cp {GATE_DIR}/curia {GATE_DIR}/atrium-oobe {GATE_DIR}/frescod /usr/local/bin/ && "
                f"chmod 0755 /usr/local/bin/curia /usr/local/bin/atrium-oobe /usr/local/bin/frescod && "
                f"cp -R {GATE_DIR}/live-stage {CONDITOR_SHARE}/live-stage && "
                f"cp {GATE_DIR}/build-live-installer.sh {CONDITOR_SHARE}/build-live-installer.sh && "
                f"chmod 0755 {CONDITOR_SHARE}/build-live-installer.sh && "
                f"cp {GATE_DIR}/fonts/phosphor/Phosphor.ttf /usr/share/fonts/atrium/phosphor/Phosphor.ttf && "
                f"cp {GATE_DIR}/fonts/phosphor/Phosphor.ttf /usr/local/share/fonts/phosphor/Phosphor.ttf && "
                f"cp {GATE_DIR}/fonts/phosphor/Phosphor.ttf /usr/local/share/fonts/ibm-plex/Phosphor.ttf && "
                f"(cp {GATE_DIR}/fonts/ibm-plex/*.ttf /usr/share/fonts/atrium/ibm-plex/ 2>/dev/null || true) && "
                f"(cp {GATE_DIR}/fonts/ibm-plex/*.ttf /usr/local/share/fonts/ibm-plex/ 2>/dev/null || true) && "
                f"if [ ! -d /usr/local/share/atrium/bundles/atrium-core ] && [ -d {CONDITOR_SHARE}/live-stage/root/usr/local/share/atrium/bundles/atrium-core ]; then "
                f"  cp -R {CONDITOR_SHARE}/live-stage/root/usr/local/share/atrium/bundles/* /usr/local/share/atrium/bundles/; "
                f"fi && "
                f"printf '\\nPREP_OK=1\\n'"
            )
            prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 180)
            write_evidence("guest_prep.log", prep_out)
            if not re.search(r"^PREP_OK=1\r?$", prep_out, re.M):
                raise RuntimeError(f"guest preparation failed: {prep_out[-400:]}")

            # ── Check 3: guest_build_live_gpt_image ──
            build_cmd = (
                f"WORK_DISK=''; "
                f"for d in $(sysctl -n kern.disks); do "
                f"  ident=$(diskinfo -s \"$d\" 2>/dev/null || true); "
                f"  if [ -z \"$ident\" ]; then "
                f"    ident=$(geom disk list \"$d\" 2>/dev/null | awk '/ident:/{{print $2; exit}}' || true); "
                f"  fi; "
                f"  case \"$ident\" in conditor-live-work-*) WORK_DISK=\"$d\"; break ;; esac; "
                f"done; "
                f"printf 'RESOLVED_WORK_DISK=%s\\n' \"$WORK_DISK\"; "
                f"if [ -z \"$WORK_DISK\" ] || [ \"$WORK_DISK\" = \"vtbd0\" ] || [ \"$WORK_DISK\" = \"vtbd1\" ] || [ ! -e \"/dev/$WORK_DISK\" ]; then "
                f"  sysctl -n kern.disks; "
                f"  for d in $(sysctl -n kern.disks); do printf 'DISK %s ident=%s\\n' \"$d\" \"$(diskinfo -s \"$d\" 2>/dev/null || true)\"; done; "
                f"  printf '\\nBUILD_LIVE_IMG=NO_SCRATCH_DISK\\n'; "
                f"else "
                f"  umount {LIVEWORK_MNT} 2>/dev/null || true; "
                f"  gpart destroy -F \"$WORK_DISK\" 2>/dev/null || true; "
                f"  gpart create -s gpt \"$WORK_DISK\" && "
                f"  gpart add -t freebsd-ufs -l livework \"$WORK_DISK\" && "
                f"  newfs -O 2 -U \"/dev/${{WORK_DISK}}p1\" >/dev/null && "
                f"  mkdir -p {LIVEWORK_MNT} && "
                f"  mount \"/dev/${{WORK_DISK}}p1\" {LIVEWORK_MNT} && "
                f"  rm -rf {LIVEWORK_MNT}/live-stage {LIVEWORK_MNT}/build-live-installer.sh {LIVE_IMG} && "
                f"  cp -R {CONDITOR_SHARE}/live-stage {LIVEWORK_MNT}/live-stage && "
                f"  cp {CONDITOR_SHARE}/build-live-installer.sh {LIVEWORK_MNT}/build-live-installer.sh && "
                f"  chmod 0755 {LIVEWORK_MNT}/build-live-installer.sh && "
                f"  sh {LIVEWORK_MNT}/build-live-installer.sh --arch arm64 "
                f"    --from-stage {LIVEWORK_MNT}/live-stage "
                f"    --esp-mib 512 --root-mib 256 -o {LIVE_IMG} > {RUN_DIR}/from-stage.log 2>&1; "
                f"  build_rc=$?; cat {RUN_DIR}/from-stage.log; "
                f"  img_bytes=$(stat -f %z {LIVE_IMG} 2>/dev/null || echo 0); "
                f"  printf '\\nBUILD_LIVE_IMG=DONE DISK=%s RC=%s BYTES=%s\\n' \"$WORK_DISK\" \"$build_rc\" \"$img_bytes\"; "
                f"fi"
            )
            build_out = send_cmd(proc, reader, build_cmd, "BUILDIMG", 300)
            write_evidence("guest_build_live_gpt_image.log", build_out)
            m_bi = re.search(
                r"^BUILD_LIVE_IMG=DONE DISK=(\S+) RC=(\d+) BYTES=(\d+)\r?$",
                build_out,
                re.M,
            )
            min_img_bytes = 768 * 1024 * 1024
            if m_bi and m_bi.group(2) == "0" and int(m_bi.group(3)) >= min_img_bytes:
                img_mib = int(m_bi.group(3)) / (1024 * 1024)
                results["guest_build_live_gpt_image"] = (
                    0,
                    f"disk={m_bi.group(1)} rc=0 size={img_mib:.1f}MiB ({m_bi.group(3)}B >= 768MiB)",
                )
            elif m_bi:
                results["guest_build_live_gpt_image"] = (
                    1,
                    f"build failed: {m_bi.group(0)}",
                )
            else:
                results["guest_build_live_gpt_image"] = (
                    1,
                    f"live GPT image build failed: {build_out[-300:]}",
                )

            # ── Check 4: guest_verify_live_gpt_and_esp ──
            esp_cmd = (
                f"rm -f {RUN_DIR}/live_md; "
                f"if [ ! -s {LIVE_IMG} ]; then "
                f"  printf '\\nVERIFY_ESP=MISSING_IMG\\n'; "
                f"else "
                f"  MD=$(mdconfig -a -t vnode -o readonly -f {LIVE_IMG} 2>/dev/null || true); "
                f"  MD=${{MD#/dev/}}; "
                f"  if [ -z \"$MD\" ] || [ ! -e \"/dev/${{MD}}p1\" ] || [ ! -e \"/dev/${{MD}}p2\" ]; then "
                f"    printf '\\nVERIFY_ESP=MD_FAILED MD=%s\\n' \"$MD\"; "
                f"    if [ -n \"$MD\" ]; then mdconfig -d -u \"$MD\" 2>/dev/null || true; fi; "
                f"  else "
                f"    printf '%s\\n' \"$MD\" > {RUN_DIR}/live_md; "
                f"    printf '__GPART_BEGIN__\\n'; gpart show \"$MD\"; printf '\\n__GPART_END__\\n'; "
                f"    printf '__GPART_LBL_BEGIN__\\n'; gpart show -l \"$MD\"; printf '\\n__GPART_LBL_END__\\n'; "
                f"    p1_bytes=$(diskinfo \"/dev/${{MD}}p1\" 2>/dev/null | awk '{{print $3}}' || echo 0); "
                f"    fsck_msdosfs -n \"/dev/${{MD}}p1\" > {RUN_DIR}/fsck_msdos.log 2>&1; fsck_rc=$?; "
                f"    cat {RUN_DIR}/fsck_msdos.log; "
                f"    umount {LIVE_ESP_MNT} 2>/dev/null || true; mkdir -p {LIVE_ESP_MNT}; "
                f"    mount -t msdosfs -o ro \"/dev/${{MD}}p1\" {LIVE_ESP_MNT}; mnt_rc=$?; "
                f"    bootaa=0; ldr=0; lconf=0; "
                f"    if [ \"$mnt_rc\" -eq 0 ]; then "
                f"      test -s {LIVE_ESP_MNT}/EFI/BOOT/BOOTAA64.EFI && bootaa=1; "
                f"      test -s {LIVE_ESP_MNT}/EFI/atrium/loader.efi && ldr=1; "
                f"      test -s {LIVE_ESP_MNT}/EFI/atrium/loader.conf && lconf=1; "
                f"      umount {LIVE_ESP_MNT} 2>/dev/null || true; "
                f"    fi; "
                f"    printf '\\nVERIFY_ESP=DONE MD=%s P1_BYTES=%s FSCK_RC=%s MNT_RC=%s BOOTAA64=%s LOADER=%s LCONF=%s\\n' "
                f"      \"$MD\" \"$p1_bytes\" \"$fsck_rc\" \"$mnt_rc\" \"$bootaa\" \"$ldr\" \"$lconf\"; "
                f"  fi; "
                f"fi"
            )
            esp_out = send_cmd(proc, reader, esp_cmd, "VERIFYESP", 120)
            write_evidence("guest_verify_live_gpt_and_esp.log", esp_out)
            m_esp = re.search(
                r"^VERIFY_ESP=DONE MD=(\S+) P1_BYTES=(\d+) FSCK_RC=(\d+) MNT_RC=(\d+) "
                r"BOOTAA64=(\d+) LOADER=(\d+) LCONF=(\d+)\r?$",
                esp_out,
                re.M,
            )
            gpart_txt = extract_block(esp_out, "__GPART_BEGIN__", "__GPART_END__") or ""
            gpart_lbl_txt = extract_block(esp_out, "__GPART_LBL_BEGIN__", "__GPART_LBL_END__") or ""
            gpt_ok = bool(
                "GPT" in gpart_txt
                and re.search(r"^\s*\d+\s+\d+\s+1\s+efi\b", gpart_txt, re.M)
                and re.search(r"^\s*\d+\s+\d+\s+2\s+freebsd-ufs\b", gpart_txt, re.M)
                and re.search(r"^\s*\d+\s+\d+\s+2\s+atrium-live\b", gpart_lbl_txt, re.M)
            )
            min_esp_bytes = 512 * 1024 * 1024
            if (
                m_esp
                and gpt_ok
                and int(m_esp.group(2)) >= min_esp_bytes
                and m_esp.group(3) == "0"
                and m_esp.group(4) == "0"
                and m_esp.group(5) == "1"
                and m_esp.group(6) == "1"
                and m_esp.group(7) == "1"
            ):
                results["guest_verify_live_gpt_and_esp"] = (
                    0,
                    f"GPT p1=efi({int(m_esp.group(2)) // (1024 * 1024)}MiB) p2=freebsd-ufs(atrium-live) fsck_msdosfs=0 ESP files=3/3",
                )
            else:
                results["guest_verify_live_gpt_and_esp"] = (
                    1,
                    f"ESP/GPT verify failed: gpt_ok={gpt_ok} esp={m_esp.group(0) if m_esp else 'missing'}",
                )

            # ── Check 5: guest_verify_live_ufs_and_manifest ──
            ufs_cmd = (
                f"MD=$(cat {RUN_DIR}/live_md 2>/dev/null || true); "
                f"if [ -z \"$MD\" ] || [ ! -e \"/dev/${{MD}}p2\" ]; then "
                f"  umount {LIVEWORK_MNT} 2>/dev/null || true; "
                f"  printf '\\nVERIFY_UFS=NO_MD\\n'; "
                f"else "
                f"  fsck_ffs -n \"/dev/${{MD}}p2\" > {RUN_DIR}/fsck_ffs.log 2>&1; fsck_rc=$?; "
                f"  cat {RUN_DIR}/fsck_ffs.log; "
                f"  umount {LIVE_ROOT_MNT} 2>/dev/null || true; mkdir -p {LIVE_ROOT_MNT}; "
                f"  mount -t ufs -o ro \"/dev/${{MD}}p2\" {LIVE_ROOT_MNT}; mnt_rc=$?; "
                f"  lm=0; env_ok=0; bootfb_ok=0; no_gpu_ok=0; font_ok=0; man_ok=0; man_cnt=0; "
                f"  if [ \"$mnt_rc\" -eq 0 ]; then "
                f"    test -f {LIVE_ROOT_MNT}/etc/atrium/live-media && lm=1; "
                f"    grep -q '^FRESCOD_SCANOUT=bootfb$' {LIVE_ROOT_MNT}/etc/atrium/live-session.env 2>/dev/null && env_ok=1; "
                f"    grep -q '^atrium_bootfb_load=\"YES\"$' {LIVE_ROOT_MNT}/boot/loader.conf 2>/dev/null && bootfb_ok=1; "
                f"    if ! grep -Eq '^atrium_gpu_[a-z0-9_]*_load=' {LIVE_ROOT_MNT}/boot/loader.conf 2>/dev/null; then no_gpu_ok=1; fi; "
                f"    test -s {LIVE_ROOT_MNT}/usr/share/fonts/atrium/phosphor/Phosphor.ttf && font_ok=1; "
                f"    if [ -s {LIVE_ROOT_MNT}/atrium/install-payload/MANIFEST.sha256 ]; then "
                f"      man_ok=1; "
                f"      while IFS= read -r line; do "
                f"        case \"$line\" in ''|'#'*) continue ;; esac; "
                f"        exp=$(printf '%s\\n' \"$line\" | awk '{{print $1}}'); "
                f"        rel=$(printf '%s\\n' \"$line\" | awk '{{print $2}}'); "
                f"        if [ -z \"$exp\" ] || [ -z \"$rel\" ] || [ ! -f \"{LIVE_ROOT_MNT}/atrium/install-payload/$rel\" ]; then "
                f"          man_ok=0; echo \"MANIFEST_MISSING $rel\"; break; "
                f"        fi; "
                f"        got=$(sha256 -q \"{LIVE_ROOT_MNT}/atrium/install-payload/$rel\"); "
                f"        if [ \"$exp\" != \"$got\" ]; then "
                f"          man_ok=0; echo \"MANIFEST_MISMATCH $rel exp=$exp got=$got\"; break; "
                f"        fi; "
                f"        man_cnt=$((man_cnt + 1)); "
                f"      done < {LIVE_ROOT_MNT}/atrium/install-payload/MANIFEST.sha256; "
                f"      if [ \"$man_cnt\" -lt 1 ]; then man_ok=0; fi; "
                f"    fi; "
                f"    umount {LIVE_ROOT_MNT} 2>/dev/null || true; "
                f"  fi; "
                f"  mdconfig -d -u \"$MD\" 2>/dev/null || true; "
                f"  md_gone=0; if ! mdconfig -l | grep -qw \"$MD\"; then md_gone=1; fi; "
                f"  umount {LIVEWORK_MNT} 2>/dev/null || true; "
                f"  work_unmnt=0; if ! mount | grep -q \" {LIVEWORK_MNT} \"; then work_unmnt=1; fi; "
                f"  printf '\\nVERIFY_UFS=DONE FSCK_RC=%s MNT_RC=%s LM=%s ENV=%s BOOTFB=%s NO_GPU=%s FONT=%s MAN_OK=%s MAN_CNT=%s MD_GONE=%s WORK_UNMNT=%s\\n' "
                f"    \"$fsck_rc\" \"$mnt_rc\" \"$lm\" \"$env_ok\" \"$bootfb_ok\" \"$no_gpu_ok\" \"$font_ok\" \"$man_ok\" \"$man_cnt\" \"$md_gone\" \"$work_unmnt\"; "
                f"fi"
            )
            ufs_out = send_cmd(proc, reader, ufs_cmd, "VERIFYUFS", 120)
            write_evidence("guest_verify_live_ufs_and_manifest.log", ufs_out)
            m_ufs = re.search(
                r"^VERIFY_UFS=DONE FSCK_RC=(\d+) MNT_RC=(\d+) LM=(\d+) ENV=(\d+) "
                r"BOOTFB=(\d+) NO_GPU=(\d+) FONT=(\d+) MAN_OK=(\d+) MAN_CNT=(\d+) "
                r"MD_GONE=(\d+) WORK_UNMNT=(\d+)\r?$",
                ufs_out,
                re.M,
            )
            if (
                m_ufs
                and m_ufs.group(1) == "0"
                and m_ufs.group(2) == "0"
                and m_ufs.group(3) == "1"
                and m_ufs.group(4) == "1"
                and m_ufs.group(5) == "1"
                and m_ufs.group(6) == "1"
                and m_ufs.group(7) == "1"
                and m_ufs.group(8) == "1"
                and int(m_ufs.group(9)) >= 1
                and m_ufs.group(10) == "1"
                and m_ufs.group(11) == "1"
            ):
                results["guest_verify_live_ufs_and_manifest"] = (
                    0,
                    f"fsck_ffs=0 live-media=1 FRESCOD_SCANOUT=bootfb atrium_bootfb=YES no_gpu=1 Phosphor=1 MANIFEST.sha256={m_ufs.group(9)}/{m_ufs.group(9)} clean_unmount=1",
                )
            else:
                results["guest_verify_live_ufs_and_manifest"] = (
                    1,
                    f"UFS/manifest verify failed: {m_ufs.group(0) if m_ufs else ufs_out[-240:]}",
                )

            # ── Check 6: guest_curia_devices_reverted_shot ──
            CURIA_DB_DIR = "/var/db/conditor-wave9"
            HW_TOML_PATH = f"{CURIA_DB_DIR}/hardware.toml"
            STATE_PATH = f"{CURIA_DB_DIR}/gpu-trial.state"
            CURIA_RUN_DIR = f"{RUN_DIR}/curia"

            HW_TOML_B64 = base64.b64encode(
                (
                    "schema = 1\n\n"
                    "[display]\n"
                    'safe_driver = "atrium_bootfb"\n'
                    'native_driver = "atrium_gpu_amd"\n'
                    'gpu_pci_loc = "pci0:3:0:0"\n'
                    "trial_eligible = true\n"
                ).encode()
            ).decode()
            REVERTED_STATE_B64 = base64.b64encode(
                (
                    "schema = 1\n"
                    'state = "reverted"\n'
                    'driver = "atrium_gpu_amd"\n'
                    "attempts = 1\n"
                    'reason = "user reverted / timed out"\n'
                ).encode()
            ).decode()
            curia_run_sh = base64.b64encode(
                (
                    "#!/bin/sh\n"
                    f"HOME='{CURIA_RUN_DIR}' "
                    f"FRESCO_SOCK='{CURIA_RUN_DIR}/fresco.sock' "
                    f"FRESCO_SOCKET='{CURIA_RUN_DIR}/fresco.sock' "
                    "CURIA_SIZE=1280x720 "
                    f"CURIA_HARDWARE_TOML_PATH='{HW_TOML_PATH}' "
                    f"CURIA_GPU_TRIAL_STATE_PATH='{STATE_PATH}' "
                    "CURIA_GPU_TRIAL_ARM_BIN=/usr/local/bin/atrium-oobe "
                    "CURIA_ATRIUM_TPM_BIN=/nonexistent-atrium-tpm "
                    "/usr/local/bin/curia "
                    f"> '{CURIA_RUN_DIR}/curia.log' 2>&1\n"
                    f"printf '%s\\n' \"$?\" > '{CURIA_RUN_DIR}/curia.rc'\n"
                ).encode()
            ).decode()

            c6_cmd = (
                f"rm -rf {CURIA_RUN_DIR} {CURIA_DB_DIR}; "
                f"mkdir -m 0700 -p {CURIA_RUN_DIR} {CURIA_DB_DIR} && "
                f"printf '%s' '{HW_TOML_B64}' | b64decode -r > {HW_TOML_PATH} && chmod 0644 {HW_TOML_PATH} && "
                f"(umask 077 && printf '%s' '{REVERTED_STATE_B64}' | b64decode -r > {STATE_PATH} && chmod 0600 {STATE_PATH}) && "
                f"printf '%s' '{curia_run_sh}' | b64decode -r > {CURIA_RUN_DIR}/run-curia.sh && chmod 0700 {CURIA_RUN_DIR}/run-curia.sh && "
                f"pkill -x curia 2>/dev/null || true; pkill -x frescod 2>/dev/null || true; "
                f"env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_OUTPUTS=1280x720 "
                f"FRESCOD_HEADLESS_PNG={CURIA_RUN_DIR}/screen "
                f"FRESCOD_SOCK={CURIA_RUN_DIR}/fresco.sock FRESCOD_WM_SOCK={CURIA_RUN_DIR}/wm.sock "
                f"FRESCOD_INPUT_SOCK={CURIA_RUN_DIR}/inject.sock "
                f"daemon -f -o {CURIA_RUN_DIR}/frescod.log /usr/local/bin/frescod </dev/null; "
                f"i=0; while [ $i -lt 150 ] && {{ [ ! -S {CURIA_RUN_DIR}/fresco.sock ] || [ ! -S {CURIA_RUN_DIR}/inject.sock ]; }}; do "
                f"  sleep 0.2; i=$((i+1)); "
                f"done; "
                f"if [ ! -S {CURIA_RUN_DIR}/fresco.sock ] || [ ! -S {CURIA_RUN_DIR}/inject.sock ]; then "
                f"  printf '\\nCURIA_DEV=NO_FRESCOD\\n'; cat {CURIA_RUN_DIR}/frescod.log 2>/dev/null || true; "
                f"else "
                f"  rm -f {CURIA_RUN_DIR}/screen*.png {CURIA_RUN_DIR}/curia.rc; "
                f"  daemon -f {CURIA_RUN_DIR}/run-curia.sh </dev/null; "
                f"  i=0; s0=''; "
                f"  while [ $i -lt 60 ]; do "
                f"    s0=$(ls -t {CURIA_RUN_DIR}/screen*.png 2>/dev/null | head -1); "
                f"    if [ -n \"$s0\" ] && [ -s \"$s0\" ]; then sleep 1.0; break; fi; "
                f"    sleep 0.25; i=$((i+1)); "
                f"  done; "
                f"  if [ -n \"$s0\" ] && [ -s \"$s0\" ]; then cp \"$s0\" {CURIA_RUN_DIR}/network.png; fi; "
                f"  rm -f {CURIA_RUN_DIR}/screen*.png; "
                f"  printf 'MOVE {CURIA_DEVICES_X} {CURIA_DEVICES_Y}\\nBTN 1 1\\nBTN 1 0\\n' | nc -w 3 -N -U {CURIA_RUN_DIR}/inject.sock; "
                f"  inj_rc=$?; "
                f"  i=0; s1=''; "
                f"  while [ $i -lt 60 ]; do "
                f"    s1=$(ls -t {CURIA_RUN_DIR}/screen*.png 2>/dev/null | head -1); "
                f"    if [ -n \"$s1\" ] && [ -s \"$s1\" ]; then sleep 1.5; break; fi; "
                f"    sleep 0.25; i=$((i+1)); "
                f"  done; "
                f"  if [ -n \"$s1\" ] && [ -s \"$s1\" ]; then cp \"$s1\" {CURIA_RUN_DIR}/curia-devices-reverted.png; fi; "
                f"  printf '\\nCURIA_DEV=DONE INJ_RC=%s\\n' \"$inj_rc\"; "
                f"  if [ -s {CURIA_RUN_DIR}/network.png ]; then "
                f"    printf '__NET_PNG_BEGIN__\\n'; b64encode {CURIA_RUN_DIR}/network.png dummy | sed '1d;$d'; printf '\\n__NET_PNG_END__\\n'; "
                f"  fi; "
                f"  if [ -s {CURIA_RUN_DIR}/curia-devices-reverted.png ]; then "
                f"    printf '__REV_PNG_BEGIN__\\n'; b64encode {CURIA_RUN_DIR}/curia-devices-reverted.png dummy | sed '1d;$d'; printf '\\n__REV_PNG_END__\\n'; "
                f"  fi; "
                f"fi"
            )
            c6_out = send_cmd(proc, reader, c6_cmd, "CURIADEV", 150)
            write_evidence("guest_curia_devices_reverted_shot.log", c6_out)
            m_c6 = re.search(r"^CURIA_DEV=DONE INJ_RC=(\d+)\r?$", c6_out, re.M)
            net_png = extract_b64_png(c6_out, "__NET_PNG_BEGIN__", "__NET_PNG_END__")
            rev_png = extract_b64_png(c6_out, "__REV_PNG_BEGIN__", "__REV_PNG_END__")
            rev_host = os.path.join(EVIDENCE_DIR, "curia-devices-reverted.png")
            c6_ok = False
            c6_note = "curia devices reverted shot failed"
            rev_sha = None
            if m_c6 and m_c6.group(1) == "0" and net_png and rev_png:
                with open(rev_host, "wb") as pf:
                    pf.write(rev_png)
                ok_net, note_net = check_png_non_blank(net_png, 1280, 720)
                ok_rev, note_rev = check_png_non_blank(rev_png, 1280, 720, rev_host)
                net_sha = hashlib.sha256(net_png).hexdigest()
                rev_sha = hashlib.sha256(rev_png).hexdigest()
                if ok_net and ok_rev and net_sha != rev_sha:
                    c6_ok = True
                    c6_note = (
                        f"click ({CURIA_DEVICES_X},{CURIA_DEVICES_Y}) Devices "
                        f"sha={rev_sha[:12]}!={net_sha[:12]}; {note_rev}"
                    )
                else:
                    c6_note = f"PNG mismatch: net={ok_net}({note_net}) rev={ok_rev}({note_rev}) sha_diff={net_sha != rev_sha}"
            elif m_c6:
                c6_note = f"curia devices status: {m_c6.group(0)} net={bool(net_png)} rev={bool(rev_png)}"
            else:
                c6_note = f"curia devices failed: {c6_out[-240:]}"
            results["guest_curia_devices_reverted_shot"] = (0 if c6_ok else 1, c6_note)

            # ── Check 7: guest_curia_click_retry_confirm_shot ──
            c7_cmd = (
                f"if [ ! -S {CURIA_RUN_DIR}/inject.sock ] || [ -s {CURIA_RUN_DIR}/curia.rc ]; then "
                f"  printf '\\nCURIA_RETRY=NOT_RUNNING\\n'; "
                f"  cat {CURIA_RUN_DIR}/curia.log 2>/dev/null || true; "
                f"else "
                f"  rm -f {CURIA_RUN_DIR}/screen*.png; "
                f"  printf 'MOVE {CURIA_RETRY_X} {CURIA_RETRY_Y}\\nBTN 1 1\\nBTN 1 0\\n' | nc -w 3 -N -U {CURIA_RUN_DIR}/inject.sock; "
                f"  inj_rc=$?; "
                f"  i=0; s2=''; "
                f"  while [ $i -lt 60 ]; do "
                f"    s2=$(ls -t {CURIA_RUN_DIR}/screen*.png 2>/dev/null | head -1); "
                f"    if [ -n \"$s2\" ] && [ -s \"$s2\" ]; then sleep 1.0; break; fi; "
                f"    sleep 0.25; i=$((i+1)); "
                f"  done; "
                f"  if [ -n \"$s2\" ] && [ -s \"$s2\" ]; then cp \"$s2\" {CURIA_RUN_DIR}/curia-devices-confirm.png; fi; "
                f"  printf '\\nCURIA_RETRY=DONE INJ_RC=%s\\n' \"$inj_rc\"; "
                f"  if [ -s {CURIA_RUN_DIR}/curia-devices-confirm.png ]; then "
                f"    printf '__CONF_PNG_BEGIN__\\n'; b64encode {CURIA_RUN_DIR}/curia-devices-confirm.png dummy | sed '1d;$d'; printf '\\n__CONF_PNG_END__\\n'; "
                f"  fi; "
                f"fi"
            )
            c7_out = send_cmd(proc, reader, c7_cmd, "CURIARETRY", 120)
            write_evidence("guest_curia_click_retry_confirm_shot.log", c7_out)
            m_c7 = re.search(r"^CURIA_RETRY=DONE INJ_RC=(\d+)\r?$", c7_out, re.M)
            conf_png = extract_b64_png(c7_out, "__CONF_PNG_BEGIN__", "__CONF_PNG_END__")
            conf_host = os.path.join(EVIDENCE_DIR, "curia-devices-confirm.png")
            c7_ok = False
            c7_note = "curia retry confirm shot failed"
            conf_sha = None
            if m_c7 and m_c7.group(1) == "0" and conf_png:
                with open(conf_host, "wb") as pf:
                    pf.write(conf_png)
                ok_conf, note_conf = check_png_non_blank(conf_png, 1280, 720, conf_host)
                conf_sha = hashlib.sha256(conf_png).hexdigest()
                if ok_conf and rev_sha is not None and conf_sha != rev_sha:
                    c7_ok = True
                    c7_note = (
                        f"click ({CURIA_RETRY_X},{CURIA_RETRY_Y}) Retry "
                        f"sha={conf_sha[:12]}!={rev_sha[:12]}; {note_conf}"
                    )
                else:
                    c7_note = f"confirm PNG mismatch: ok={ok_conf}({note_conf}) sha_diff={conf_sha != rev_sha}"
            elif m_c7:
                c7_note = f"curia retry status: {m_c7.group(0)} conf={bool(conf_png)}"
            else:
                c7_note = f"curia retry failed: {c7_out[-240:]}"
            results["guest_curia_click_retry_confirm_shot"] = (0 if c7_ok else 1, c7_note)

            # ── Check 8: guest_curia_click_arm_and_verify_latch ──
            c8_cmd = (
                f"if [ ! -S {CURIA_RUN_DIR}/inject.sock ] || [ -s {CURIA_RUN_DIR}/curia.rc ]; then "
                f"  printf '\\nCURIA_ARM=NOT_RUNNING\\n'; "
                f"  cat {CURIA_RUN_DIR}/curia.log 2>/dev/null || true; "
                f"else "
                f"  rm -f {CURIA_RUN_DIR}/screen*.png; "
                f"  printf 'MOVE {CURIA_ARM_X} {CURIA_ARM_Y}\\nBTN 1 1\\nBTN 1 0\\n' | nc -w 3 -N -U {CURIA_RUN_DIR}/inject.sock; "
                f"  inj_rc=$?; "
                f"  i=0; armed_seen=0; "
                f"  while [ $i -lt 40 ]; do "
                f"    if grep -q '^state = \"armed\"$' {STATE_PATH} 2>/dev/null; then armed_seen=1; break; fi; "
                f"    sleep 0.25; i=$((i+1)); "
                f"  done; "
                f"  sleep 1.5; "
                f"  i=0; s3=''; "
                f"  while [ $i -lt 40 ]; do "
                f"    s3=$(ls -t {CURIA_RUN_DIR}/screen*.png 2>/dev/null | head -1); "
                f"    if [ -n \"$s3\" ] && [ -s \"$s3\" ]; then sleep 0.5; break; fi; "
                f"    sleep 0.25; i=$((i+1)); "
                f"  done; "
                f"  if [ -n \"$s3\" ] && [ -s \"$s3\" ]; then cp \"$s3\" {CURIA_RUN_DIR}/curia-devices-armed.png; fi; "
                f"  st_mode=$(stat -f '%Lp' {STATE_PATH} 2>/dev/null || echo 0); "
                f"  pkill -x curia 2>/dev/null || true; "
                f"  pkill -x frescod 2>/dev/null || true; sleep 0.5; "
                f"  printf '\\nCURIA_ARM=DONE INJ_RC=%s ARMED_SEEN=%s ST_MODE=%s\\n' \"$inj_rc\" \"$armed_seen\" \"$st_mode\"; "
                f"  printf '__ARMED_STATE_BEGIN__\\n'; cat {STATE_PATH} 2>/dev/null || true; printf '\\n__ARMED_STATE_END__\\n'; "
                f"  if [ -s {CURIA_RUN_DIR}/curia-devices-armed.png ]; then "
                f"    printf '__ARMED_PNG_BEGIN__\\n'; b64encode {CURIA_RUN_DIR}/curia-devices-armed.png dummy | sed '1d;$d'; printf '\\n__ARMED_PNG_END__\\n'; "
                f"  fi; "
                f"  printf '__CURIA_LOG__\\n'; cat {CURIA_RUN_DIR}/curia.log 2>/dev/null || true; "
                f"  printf '__FRESCOD_LOG__\\n'; cat {CURIA_RUN_DIR}/frescod.log 2>/dev/null || true; "
                f"fi"
            )
            c8_out = send_cmd(proc, reader, c8_cmd, "CURIAARM", 120)
            write_evidence("guest_curia_click_arm_and_verify_latch.log", c8_out)
            m_c8 = re.search(
                r"^CURIA_ARM=DONE INJ_RC=(\d+) ARMED_SEEN=(\d+) ST_MODE=(\d+)\r?$",
                c8_out,
                re.M,
            )
            armed_state = extract_block(c8_out, "__ARMED_STATE_BEGIN__", "__ARMED_STATE_END__") or ""
            armed_png = extract_b64_png(c8_out, "__ARMED_PNG_BEGIN__", "__ARMED_PNG_END__")
            armed_host = os.path.join(EVIDENCE_DIR, "curia-devices-armed.png")
            attempts_ok = (
                not re.search(r"^attempts\s*=", armed_state, re.M)
                or bool(re.search(r"^attempts\s*=\s*0\r?$", armed_state, re.M))
            )
            state_ok = bool(
                re.search(r"^schema = 1$", armed_state, re.M)
                and re.search(r'^state = "armed"$', armed_state, re.M)
                and re.search(r'^driver = "atrium_gpu_amd"$', armed_state, re.M)
                and not re.search(r"^reason\s*=", armed_state, re.M)
                and attempts_ok
            )
            c8_ok = False
            c8_note = "curia arm GPU trial failed"
            if (
                m_c8
                and m_c8.group(1) == "0"
                and m_c8.group(2) == "1"
                and m_c8.group(3) == "600"
                and state_ok
                and armed_png
            ):
                with open(armed_host, "wb") as pf:
                    pf.write(armed_png)
                ok_armed, note_armed = check_png_non_blank(armed_png, 1280, 720, armed_host)
                armed_sha = hashlib.sha256(armed_png).hexdigest()
                if (
                    ok_armed
                    and conf_sha is not None
                    and rev_sha is not None
                    and armed_sha != conf_sha
                    and armed_sha != rev_sha
                ):
                    c8_ok = True
                    c8_note = (
                        f"click ({CURIA_ARM_X},{CURIA_ARM_Y}) Arm GPU trial -> "
                        f"state=armed driver=atrium_gpu_amd mode=0600 sha={armed_sha[:12]}!={conf_sha[:12]}; {note_armed}"
                    )
                else:
                    c8_note = (
                        f"armed PNG mismatch: ok={ok_armed}({note_armed}) "
                        f"diff_conf={armed_sha != conf_sha} diff_rev={armed_sha != rev_sha}"
                    )
            elif m_c8:
                c8_note = f"curia arm status: {m_c8.group(0)} state_ok={state_ok} state={armed_state!r} png={bool(armed_png)}"
            else:
                c8_note = f"curia arm failed: {c8_out[-240:]}"
            results["guest_curia_click_arm_and_verify_latch"] = (0 if c8_ok else 1, c8_note)

            # ── Check 9: guest_poweroff ──
            po_rc, po_note = poweroff_vm(proc, timeout_s=180)
            active_proc = None
            results["guest_poweroff"] = (0 if po_rc == 0 else 1, po_note)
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
                WORK_RAW_NAME,
            ],
            check=False,
        )
        fcntl.flock(lock_fd, fcntl.LOCK_UN)
        os.close(lock_fd)
except Exception as exc:
    err_note = f"runner exception: {exc}"
    for key in EXPECTED_CHECKS:
        if key not in results:
            results[key] = (1, err_note)
finally:
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    shutil.rmtree(host_work_dir, ignore_errors=True)

cleanup_ok = (
    0
    if (
        not os.path.exists(RUN_RAW)
        and not os.path.exists(WORK_RAW)
        and not os.path.exists(STAGE_TAR)
    )
    else 1
)

with open(RESULTS_FILE, "w") as rf:
    for name in EXPECTED_CHECKS:
        rc, summary = results.get(name, (1, "missing check result"))
        safe_summary = re.sub(r"[\t\r\n]+", " ", str(summary)).strip()
        rf.write(f"{name}\t{rc}\t{safe_summary}\n")
    rf.write(
        f"__cleanup__\t{cleanup_ok}\tall disposable .raw disks (root + scratch) & stage tar removed\n"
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
