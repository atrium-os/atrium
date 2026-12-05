#!/bin/sh
# Desktop Shell Theme Unification & Relative Dock Sizing VM Gate
# (docs/design/atrium-visual-language.md §4, §14.4, §15, §16, §17).
#
# Runs under disposable Vaahana arm64 HVF (no QEMU) on Apple Silicon macOS:
#   - Cross-builds (unless --skip-build) and stages stripped aarch64-unknown-freebsd
#     binaries onto guest local disk via VirtIO stage tar:
#       frescod, fresco-renderer, forum-ctl, forum-wm, forum-bar, forum-dock,
#       forum-overview, forum-shelf, curia
#   - Captures 5 x 1280x720 headless screenshots into
#     scratch/forum-desktop-theme-gate/:
#       1. desktop-light.png   (neutral-950 strip, #0A808C Deep Teal focus ring,
#                               18x18 forum-bar mark, 10% bordered dock on
#                               64px cool-stone grid, Curia Display "Dock size")
#       2. desktop-dark.png    (forum-ctl appearance dark, mean luma drops)
#       3. desktop-dock-xl.png (forum-ctl dock-size 15 -> 15% dock + ReserveBottom)
#       4. overview-light.png  (forum-overview live in Light mode)
#       5. overview-dark.png   (forum-overview live in Dark mode)
#
# Usage:
#   sh scripts/forum-desktop-theme-vm-check.sh [--skip-build]
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,25p' "$0"
            exit 0
            ;;
        *)
            printf 'forum-desktop-theme-vm-check: unknown argument: %s\n' "$1" >&2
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/forum-desktop-theme-gate}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
if [ ! -x "$LLVM_STRIP" ]; then
    LLVM_STRIP="$(command -v llvm-strip 2>/dev/null || true)"
fi

gate_begin forum-desktop-theme-vm-check 10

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

mkdir -p "$EVIDENCE_DIR"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/frescod" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin frescod --bin fresco-renderer) || gate_abort "cross-build frescod ($RUST_TARGET)"
    for crate in forum-ctl forum-wm forum-bar forum-dock forum-overview forum-shelf curia; do
        (cd "$ROOT/$crate" && cargo build --offline --release --target "$RUST_TARGET" \
            --bin "$crate") || gate_abort "cross-build $crate ($RUST_TARGET)"
    done
fi

FRESCOD_BIN="$ROOT/frescod/target/$RUST_TARGET/release/frescod"
RENDERER_BIN="$ROOT/frescod/target/$RUST_TARGET/release/fresco-renderer"
FORUM_CTL_BIN="$ROOT/forum-ctl/target/$RUST_TARGET/release/forum-ctl"
FORUM_WM_BIN="$ROOT/forum-wm/target/$RUST_TARGET/release/forum-wm"
FORUM_BAR_BIN="$ROOT/forum-bar/target/$RUST_TARGET/release/forum-bar"
FORUM_DOCK_BIN="$ROOT/forum-dock/target/$RUST_TARGET/release/forum-dock"
FORUM_OVERVIEW_BIN="$ROOT/forum-overview/target/$RUST_TARGET/release/forum-overview"
FORUM_SHELF_BIN="$ROOT/forum-shelf/target/$RUST_TARGET/release/forum-shelf"
CURIA_BIN="$ROOT/curia/target/$RUST_TARGET/release/curia"

for req_bin in \
    "$FRESCOD_BIN" "$RENDERER_BIN" "$FORUM_CTL_BIN" "$FORUM_WM_BIN" \
    "$FORUM_BAR_BIN" "$FORUM_DOCK_BIN" "$FORUM_OVERVIEW_BIN" "$FORUM_SHELF_BIN" "$CURIA_BIN"
do
    [ -f "$req_bin" ] || gate_abort "missing cross-built binary: $req_bin (run without --skip-build)"
done

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="forum-desktop-theme-root-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/forum-desktop-theme-stage-${RUN_ID}.tar"
RESULTS_FILE="$EVIDENCE_DIR/results.tsv"
rm -f "$RESULTS_FILE"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" "$RUN_RAW_NAME" >/dev/null 2>&1 || true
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
    "$RESULTS_FILE" \
    "$FRESCOD_BIN" \
    "$RENDERER_BIN" \
    "$FORUM_CTL_BIN" \
    "$FORUM_WM_BIN" \
    "$FORUM_BAR_BIN" \
    "$FORUM_DOCK_BIN" \
    "$FORUM_OVERVIEW_BIN" \
    "$FORUM_SHELF_BIN" \
    "$CURIA_BIN" <<'PY' || py_rc=$?
import base64
import fcntl
import hashlib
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
    RESULTS_FILE,
    FRESCOD_BIN,
    RENDERER_BIN,
    FORUM_CTL_BIN,
    FORUM_WM_BIN,
    FORUM_BAR_BIN,
    FORUM_DOCK_BIN,
    FORUM_OVERVIEW_BIN,
    FORUM_SHELF_BIN,
    CURIA_BIN,
) = sys.argv[1:21]

RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "serial.log")
ROOT_PROMPT_RX = rb"(?:root@[^\r\n]*#|\r?\n# )"

EXPECTED_CHECKS = (
    "host_stage_binaries",
    "guest_desktop_light_shot",
    "guest_desktop_dock_reveal_shot",
    "guest_desktop_dark_shot",
    "guest_desktop_dock_xl_shot",
    "guest_desktop_app_menu_shot",
    "guest_overview_light_shot",
    "guest_overview_dark_shot",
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


def decode_png_rgba(png_bytes, expected_w, expected_h):
    if len(png_bytes) < 33 or png_bytes[:8] != b"\x89PNG\r\n\x1a\n" or png_bytes[12:16] != b"IHDR":
        raise ValueError(f"invalid PNG header ({len(png_bytes)} B)")
    pw, ph = struct.unpack(">II", png_bytes[16:24])
    bit_depth, color_type, comp, filt, interlace = png_bytes[24:29]
    if pw != expected_w or ph != expected_h or bit_depth != 8 or comp != 0 or filt != 0 or interlace != 0:
        raise ValueError(
            f"expected {expected_w}x{expected_h} 8-bit non-interlaced PNG, got {pw}x{ph} bpp={bit_depth}"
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

    rgba = bytearray(pw * ph * 4)
    prev = bytearray(row_bytes)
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
            raise ValueError(f"bad PNG filter {ftype}")
        prev = cur
        out_row = y * pw * 4
        if color_type == 6:
            rgba[out_row : out_row + pw * 4] = cur
        elif color_type == 2:
            for x in range(pw):
                s = x * 3
                d = out_row + x * 4
                rgba[d] = cur[s]
                rgba[d + 1] = cur[s + 1]
                rgba[d + 2] = cur[s + 2]
                rgba[d + 3] = 255
        elif color_type == 4:
            for x in range(pw):
                s = x * 2
                d = out_row + x * 4
                v = cur[s]
                rgba[d] = v
                rgba[d + 1] = v
                rgba[d + 2] = v
                rgba[d + 3] = cur[s + 1]
        else:
            for x in range(pw):
                d = out_row + x * 4
                v = cur[x]
                rgba[d] = v
                rgba[d + 1] = v
                rgba[d + 2] = v
                rgba[d + 3] = 255
    return pw, ph, rgba


def analyze_rgba(pw, ph, rgba):
    distinct = set()
    luma_sum = 0.0
    luma_n = 0
    capsule_luma_sum = 0.0
    capsule_n = 0
    bar_side_luma_sum = 0.0
    bar_side_n = 0
    teal_ring_px = 0
    for y in range(0, ph, 2):
        row = y * pw * 4
        for x in range(0, pw, 2):
            o = row + x * 4
            r, g, b = rgba[o], rgba[o + 1], rgba[o + 2]
            if len(distinct) < 64:
                distinct.add((r, g, b))
            y_val = 0.2126 * r + 0.7152 * g + 0.0722 * b
            luma_sum += y_val
            luma_n += 1
            # Centered frescod #0E1114 trusted capsule (x=520..760, y=7..31 -> inner 530..750, 10..28)
            if 10 <= y <= 28 and 530 <= x <= 750:
                capsule_luma_sum += y_val
                capsule_n += 1
            # Left/right forum-bar surface outside capsule (proves no 24px full-width black strip)
            if 6 <= y <= 32 and 120 <= x <= 420:
                bar_side_luma_sum += y_val
                bar_side_n += 1
            # Deep Teal (#0A808C = 10, 128, 140) focus ring / capsule seal detection
            if r <= 45 and 80 <= g <= 185 and 95 <= b <= 200 and g > r + 40 and b > r + 45:
                teal_ring_px += 1
    # Also scan 1px step around full frame for thin 3px focus ring edge + capsule seal
    teal_1px = 0
    for y in range(0, ph):
        row = y * pw * 4
        for x in range(pw):
            o = row + x * 4
            r, g, b = rgba[o], rgba[o + 1], rgba[o + 2]
            if r <= 40 and 95 <= g <= 170 and 110 <= b <= 185 and b >= g and (g - r) >= 55:
                teal_1px += 1
    return {
        "n_colors_64": len(distinct),
        "mean_luma": luma_sum / max(1, luma_n),
        "capsule_luma": capsule_luma_sum / max(1, capsule_n),
        "bar_side_luma": bar_side_luma_sum / max(1, bar_side_n),
        "teal_2x": teal_ring_px,
        "teal_1px": teal_1px,
    }


def rect_diff_pixels(rgba_a, rgba_b, pw, x_start, x_end, y_start, y_end):
    diff = 0
    for y in range(y_start, y_end):
        row = y * pw * 4
        for x in range(x_start, x_end):
            o = row + x * 4
            if (
                abs(rgba_a[o] - rgba_b[o]) > 8
                or abs(rgba_a[o + 1] - rgba_b[o + 1]) > 8
                or abs(rgba_a[o + 2] - rgba_b[o + 2]) > 8
            ):
                diff += 1
    return diff


def region_diff_pixels(rgba_a, rgba_b, pw, y_start, y_end):
    return rect_diff_pixels(rgba_a, rgba_b, pw, 0, pw, y_start, y_end)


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
    raw_b64 = re.sub(r"\s+", "", m.group(1).replace("\r", "").strip())
    if not raw_b64:
        return None
    try:
        return base64.b64decode(raw_b64)
    except Exception:
        return None


def poweroff_vm(proc, timeout_s=180):
    try:
        proc.stdin.write(b"\rshutdown -p now\r")
        proc.stdin.flush()
    except Exception:
        pass
    try:
        rc = proc.wait(timeout=timeout_s)
        return rc, f"clean ACPI/shutdown exit rc={rc}"
    except subprocess.TimeoutExpired:
        proc.kill()
        proc.wait()
        return 1, f"shutdown -p now timed out after {timeout_s}s"


results = {}
host_work_dir = tempfile.mkdtemp(prefix="forum-desktop-theme-gate-")
active_proc = None

try:
    # ── Check 1: host_stage_binaries ──
    try:
        strip_dir = os.path.join(host_work_dir, "stripped")
        os.makedirs(strip_dir, exist_ok=True)
        bin_map = [
            ("frescod", FRESCOD_BIN),
            ("fresco-renderer", RENDERER_BIN),
            ("forum-ctl", FORUM_CTL_BIN),
            ("forum-wm", FORUM_WM_BIN),
            ("forum-bar", FORUM_BAR_BIN),
            ("forum-dock", FORUM_DOCK_BIN),
            ("forum-overview", FORUM_OVERVIEW_BIN),
            ("forum-shelf", FORUM_SHELF_BIN),
            ("curia", CURIA_BIN),
        ]
        with tarfile.open(STAGE_TAR, "w") as tf:
            for arcname, hostpath in bin_map:
                dst = os.path.join(strip_dir, arcname)
                shutil.copy2(hostpath, dst)
                subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
                os.chmod(dst, 0o755)
                tf.add(dst, arcname=arcname)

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

        results["host_stage_binaries"] = (
            0,
            f"9 stripped arm64 binaries + fonts staged; stage_tar={os.path.getsize(STAGE_TAR)}B",
        )
    except Exception as exc:
        results["host_stage_binaries"] = (1, str(exc))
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

            GATE = "/root/desktop-theme-gate"
            RUN = f"{GATE}/run"
            ENV = (
                f"FRESCO_SOCKET={RUN}/fresco.sock "
                f"FRESCO_WM_SOCKET={RUN}/wm.sock "
                f"FORUM_CTL_SOCKET={RUN}/ctl.sock "
                f"FORUM_STATUS_SOCKET={RUN}/status.sock"
            )

            # Prep guest filesystem, install binaries/fonts, create sample catalog & launch stack.
            prep_cmd = (
                f"rm -rf {GATE}; mkdir -m 0755 -p {GATE} {RUN}/apps && "
                f"tar xf /dev/vtbd1 -C {GATE} && "
                f"mkdir -p /usr/local/bin /usr/local/share/fonts/phosphor /usr/local/share/fonts/ibm-plex "
                f"/usr/share/fonts/atrium/phosphor /usr/share/fonts/atrium/ibm-plex && "
                f"for b in frescod fresco-renderer forum-ctl forum-wm forum-bar forum-dock forum-overview forum-shelf curia; do "
                f"  cp {GATE}/$b /usr/local/bin/$b && chmod 0755 /usr/local/bin/$b; "
                f"done && "
                f"cp {GATE}/fonts/phosphor/Phosphor.ttf /usr/local/share/fonts/phosphor/Phosphor.ttf && "
                f"cp {GATE}/fonts/phosphor/Phosphor.ttf /usr/share/fonts/atrium/phosphor/Phosphor.ttf && "
                f"cp {GATE}/fonts/phosphor/Phosphor.ttf /usr/local/share/fonts/ibm-plex/Phosphor.ttf && "
                f"(cp {GATE}/fonts/ibm-plex/*.ttf /usr/local/share/fonts/ibm-plex/ 2>/dev/null || true) && "
                f"(cp {GATE}/fonts/ibm-plex/*.ttf /usr/share/fonts/atrium/ibm-plex/ 2>/dev/null || true) && "
                f"for pair in "
                f"  'org.atrium.navigator|Navigator|compass' "
                f"  'org.atrium.scrinium|Scrinium|files' "
                f"  'org.atrium.write|Write|note-pencil' "
                f"  'org.atrium.curia|Settings|gear' "
                f"  'org.atrium.stoa|Terminal|terminal'; do "
                f"  id=${{pair%%|*}}; rest=${{pair#*|}}; name=${{rest%%|*}}; icon=${{rest#*|}}; "
                f"  mkdir -p {RUN}/apps/$id; "
                f"  printf '[app]\\nid = \"%s\"\\nname = \"%s\"\\nversion = \"1.0.0\"\\nentry = \"bin/app\"\\nicon = \"%s\"\\n[capabilities]\\ngraphics = \"fresco\"\\n' "
                f"    \"$id\" \"$name\" \"$icon\" > {RUN}/apps/$id/atrium.toml; "
                f"done && "
                f"printf 'org.atrium.navigator\\norg.atrium.scrinium\\norg.atrium.write\\norg.atrium.curia\\norg.atrium.stoa\\n' > {RUN}/pins && "
                f"printf '0 root org.atrium.curia\\n' > {RUN}/registry && "
                f"printf '\\nPREP_OK=1\\n'"
            )
            prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 180)
            write_evidence("guest_prep.log", prep_out)
            if not re.search(r"^PREP_OK=1\r?$", prep_out, re.M):
                raise RuntimeError(f"guest prep failed: {prep_out[-300:]}")

            # ── Check 2: guest_desktop_light_shot ──
            start_and_light = (
                f"pkill -x curia forum-overview forum-shelf forum-dock forum-bar forum-wm fresco-renderer frescod 2>/dev/null || true; "
                f"pkill -f 'demo-app-menu' 2>/dev/null || true; "
                f"sleep 0.5; "
                f"cd {RUN} && "
                f"env RUST_LOG=warn FRESCOD_SPLIT=1 FRESCOD_RENDERER=compute "
                f"FRESCOD_RENDERER_LAUNCHER=unconfined FRESCOD_RENDERER_BIN=/usr/local/bin/fresco-renderer "
                f"FRESCOD_APP_REGISTRY={RUN}/registry FRESCOD_CHROME_UIDS=0 "
                f"FRESCOD_HEADLESS_OUTPUTS=1280x720 FRESCOD_HEADLESS_PNG={RUN}/screen "
                f"FRESCOD_SOCK={RUN}/fresco.sock FRESCOD_WM_SOCK={RUN}/wm.sock "
                f"FRESCOD_INPUT_SOCK={RUN}/inject.sock "
                f"daemon -f -o {RUN}/frescod.log /usr/local/bin/frescod </dev/null; "
                f"i=0; while [ $i -lt 40 ] && [ ! -S {RUN}/fresco.sock ]; do sleep 0.5; i=$((i+1)); done; "
                f"env {ENV} FORUM_STATUS_APP_REGISTRY={RUN}/registry daemon -f -o {RUN}/wm.log /usr/local/bin/forum-wm </dev/null; "
                f"i=0; while [ $i -lt 30 ] && [ ! -S {RUN}/ctl.sock ]; do sleep 0.5; i=$((i+1)); done; "
                f"env {ENV} daemon -f -o {RUN}/bar.log /usr/local/bin/forum-bar </dev/null; sleep 2; "
                f"env {ENV} FORUM_APPS_DIR={RUN}/apps FORUM_DOCK_PINS={RUN}/pins "
                f"daemon -f -o {RUN}/dock.log /usr/local/bin/forum-dock </dev/null; sleep 2; "
                f"env {ENV} CURIA_ATRIUM_TPM_BIN=/nonexistent-atrium-tpm "
                f"daemon -f -o {RUN}/curia.log /usr/local/bin/curia </dev/null; "
                f"i=0; while [ $i -lt 40 ]; do "
                f"  if env {ENV} /usr/local/bin/forum-ctl surfaces 2>/dev/null | grep -q ' Document '; then break; fi; "
                f"  sleep 0.5; i=$((i+1)); "
                f"done; sleep 3; "
                f"SURF=$(env {ENV} /usr/local/bin/forum-ctl surfaces 2>/dev/null); "
                f"printf '__SURFACES__\\n%s\\n__SURFACES_END__\\n' \"$SURF\"; "
                f"APP_LINE=$(printf '%s\\n' \"$SURF\" | grep ' Document ' | head -1 || true); "
                f"POS=$(printf '%s' \"$APP_LINE\" | sed -n 's/.* [0-9]*x[0-9]*+\\([-0-9]*\\)+\\([-0-9]*\\) .*/\\1 \\2/p'); "
                f"CX=${{POS%% *}}; CY=${{POS#* }}; "
                f"if [ -n \"$CX\" ] && [ -n \"$CY\" ] && [ -S {RUN}/inject.sock ]; then "
                f"  DISP_X=$((CX + 100)); DISP_Y=$((CY + 139)); "
                f"  rm -f {RUN}/screen*.png; "
                f"  printf 'MOVE %s %s\\nBTN 1 1\\nBTN 1 0\\n' \"$DISP_X\" \"$DISP_Y\" | nc -w 3 -N -U {RUN}/inject.sock; "
                f"  printf 'CLICKED=%s,%s\\n' \"$DISP_X\" \"$DISP_Y\"; "
                f"fi; "
                f"sleep 4; "
                f"i=0; s=''; "
                f"while [ $i -lt 30 ]; do "
                f"  s=$(ls -t {RUN}/screen*.png 2>/dev/null | head -1); "
                f"  if [ -n \"$s\" ] && [ -s \"$s\" ]; then sleep 0.5; break; fi; "
                f"  sleep 0.5; i=$((i+1)); "
                f"done; "
                f"APP_STATE=$(env {ENV} /usr/local/bin/forum-ctl appearance 2>&1 || true); "
                f"DOCK_STATE=$(env {ENV} /usr/local/bin/forum-ctl dock-size 2>&1 || true); "
                f"DOCK_MODE=$(env {ENV} /usr/local/bin/forum-ctl dock-mode 2>&1 || true); "
                f"SURF_LIGHT=$(env {ENV} /usr/local/bin/forum-ctl surfaces 2>/dev/null || true); "
                f"printf 'LIGHT_APP=%s\\nLIGHT_DOCK=%s\\nLIGHT_MODE=%s\\n__SURF_LIGHT__\\n%s\\n__SURF_LIGHT_END__\\n' \"$APP_STATE\" \"$DOCK_STATE\" \"$DOCK_MODE\" \"$SURF_LIGHT\"; "
                f"if [ -n \"$s\" ] && [ -s \"$s\" ]; then "
                f"  cp \"$s\" {RUN}/desktop-light.png; "
                f"  printf '__PNG_BEGIN__\\n'; b64encode {RUN}/desktop-light.png dummy | sed '1d;$d'; printf '\\n__PNG_END__\\n'; "
                f"fi"
            )
            c2_out = send_cmd(proc, reader, start_and_light, "C2LIGHT", 180)
            write_evidence("guest_desktop_light_shot.log", c2_out)
            light_png = extract_b64_png(c2_out)
            light_rgba = None
            light_stats = None
            light_sha = None
            c2_ok = False
            c2_note = "desktop light shot failed"
            m_app = re.search(r"^LIGHT_APP=(.+)\r?$", c2_out, re.M)
            m_dock = re.search(r"^LIGHT_DOCK=(.+)\r?$", c2_out, re.M)
            m_mode = re.search(r"^LIGHT_MODE=(.+)\r?$", c2_out, re.M)
            if light_png:
                light_path = os.path.join(EVIDENCE_DIR, "desktop-light.png")
                with open(light_path, "wb") as pf:
                    pf.write(light_png)
                light_sha = hashlib.sha256(light_png).hexdigest()
                pw, ph, light_rgba = decode_png_rgba(light_png, 1280, 720)
                light_stats = analyze_rgba(pw, ph, light_rgba)
                app_ok = bool(m_app and "light" in m_app.group(1))
                dock_ok = bool(m_dock and "dock 10%" in m_dock.group(1))
                mode_ok = bool(m_mode and "dock auto" in m_mode.group(1))
                clicked_ok = bool(re.search(r"^CLICKED=\d+,\d+\r?$", c2_out, re.M))
                unified_y_ok = bool(re.search(r"Document\s+\S+\s+1280x682\+-?\d+\+38\b", c2_out))
                px_ok = (
                    light_stats["n_colors_64"] >= 16
                    and light_stats["capsule_luma"] < 45.0
                    and light_stats["bar_side_luma"] > 180.0
                    and light_stats["mean_luma"] > 140.0
                    and light_stats["teal_1px"] >= 50
                )
                if app_ok and dock_ok and mode_ok and clicked_ok and unified_y_ok and px_ok:
                    c2_ok = True
                    c2_note = (
                        f"1280x720 unified y=38 h=682 (auto-hide +73px) light luma={light_stats['mean_luma']:.1f} "
                        f"capsule_luma={light_stats['capsule_luma']:.1f} bar_side={light_stats['bar_side_luma']:.1f} "
                        f"teal_px={light_stats['teal_1px']} -> {light_path}"
                    )
                else:
                    c2_note = (
                        f"checks app_ok={app_ok}({m_app.group(1) if m_app else '?'}) "
                        f"dock_ok={dock_ok}({m_dock.group(1) if m_dock else '?'}) "
                        f"mode_ok={mode_ok}({m_mode.group(1) if m_mode else '?'}) "
                        f"clicked={clicked_ok} unified_y_h682={unified_y_ok} stats={light_stats}"
                    )
            else:
                c2_note = f"no desktop-light PNG captured: {c2_out[-260:]}"
            results["guest_desktop_light_shot"] = (0 if c2_ok else 1, c2_note)

            # ── Check 2b: guest_desktop_dock_reveal_shot ──
            reveal_cmd = (
                f"rm -f {RUN}/screen*.png; "
                f"printf 'MOVE 640 719\\n' | nc -w 3 -N -U {RUN}/inject.sock; "
                f"sleep 3; "
                f"i=0; s=''; "
                f"while [ $i -lt 30 ]; do "
                f"  s=$(ls -t {RUN}/screen*.png 2>/dev/null | head -1); "
                f"  if [ -n \"$s\" ] && [ -s \"$s\" ]; then sleep 0.5; break; fi; "
                f"  sleep 0.5; i=$((i+1)); "
                f"done; "
                f"if [ -n \"$s\" ] && [ -s \"$s\" ]; then "
                f"  cp \"$s\" {RUN}/desktop-dock-reveal.png; "
                f"  printf '__PNG_BEGIN__\\n'; b64encode {RUN}/desktop-dock-reveal.png dummy | sed '1d;$d'; printf '\\n__PNG_END__\\n'; "
                f"fi; "
                f"rm -f {RUN}/screen*.png; "
                f"printf 'MOVE 640 300\\n' | nc -w 3 -N -U {RUN}/inject.sock; "
                f"sleep 3; "
                f"i=0; shide=''; "
                f"while [ $i -lt 30 ]; do "
                f"  shide=$(ls -t {RUN}/screen*.png 2>/dev/null | head -1); "
                f"  if [ -n \"$shide\" ] && [ -s \"$shide\" ]; then sleep 0.5; break; fi; "
                f"  sleep 0.5; i=$((i+1)); "
                f"done; "
                f"if [ -n \"$shide\" ] && [ -s \"$shide\" ]; then "
                f"  cp \"$shide\" {RUN}/desktop-dock-hidden.png; "
                f"  printf '__PNG2_BEGIN__\\n'; b64encode {RUN}/desktop-dock-hidden.png dummy | sed '1d;$d'; printf '\\n__PNG2_END__\\n'; "
                f"fi"
            )
            c2b_out = send_cmd(proc, reader, reveal_cmd, "C2REVEAL", 120)
            write_evidence("guest_desktop_dock_reveal_shot.log", c2b_out)
            rev_png = extract_b64_png(c2b_out)
            m_hid = re.search(r"__PNG2_BEGIN__\r?\n(.*?)\r?\n__PNG2_END__", c2b_out, re.S)
            hid_png = base64.b64decode(re.sub(r"\s+", "", m_hid.group(1))) if m_hid else None
            c2b_ok = False
            c2b_note = "desktop dock reveal shot failed"
            if rev_png and hid_png and light_rgba is not None:
                rev_path = os.path.join(EVIDENCE_DIR, "desktop-dock-reveal.png")
                with open(rev_path, "wb") as pf:
                    pf.write(rev_png)
                pw, ph, rev_rgba = decode_png_rgba(rev_png, 1280, 720)
                _, _, hid_rgba = decode_png_rgba(hid_png, 1280, 720)
                center_diff = rect_diff_pixels(light_rgba, rev_rgba, pw, 440, 840, 640, 715)
                left_wing_diff = rect_diff_pixels(light_rgba, rev_rgba, pw, 20, 300, 650, 715)
                right_wing_diff = rect_diff_pixels(light_rgba, rev_rgba, pw, 980, 1260, 650, 715)
                hide_diff = rect_diff_pixels(light_rgba, hid_rgba, pw, 440, 840, 640, 715)
                if center_diff > 4000 and left_wing_diff < 300 and right_wing_diff < 300 and hide_diff < 300:
                    c2b_ok = True
                    c2b_note = (
                        f"center_pill_diff={center_diff}px wings=({left_wing_diff},{right_wing_diff}) "
                        f"after_hide_diff={hide_diff}px -> {rev_path}"
                    )
                else:
                    c2b_note = (
                        f"reveal mismatch center={center_diff} wings=({left_wing_diff},{right_wing_diff}) "
                        f"hide_diff={hide_diff}"
                    )
            results["guest_desktop_dock_reveal_shot"] = (0 if c2b_ok else 1, c2b_note)

            # ── Check 3: guest_desktop_dark_shot ──
            dark_cmd = (
                f"rm -f {RUN}/screen*.png; "
                f"env {ENV} /usr/local/bin/forum-ctl appearance dark; "
                f"sleep 4; "
                f"i=0; s=''; "
                f"while [ $i -lt 30 ]; do "
                f"  s=$(ls -t {RUN}/screen*.png 2>/dev/null | head -1); "
                f"  if [ -n \"$s\" ] && [ -s \"$s\" ]; then sleep 0.5; break; fi; "
                f"  sleep 0.5; i=$((i+1)); "
                f"done; "
                f"DARK_APP=$(env {ENV} /usr/local/bin/forum-ctl appearance 2>&1 || true); "
                f"printf 'DARK_APP=%s\\n' \"$DARK_APP\"; "
                f"if [ -n \"$s\" ] && [ -s \"$s\" ]; then "
                f"  cp \"$s\" {RUN}/desktop-dark.png; "
                f"  printf '__PNG_BEGIN__\\n'; b64encode {RUN}/desktop-dark.png dummy | sed '1d;$d'; printf '\\n__PNG_END__\\n'; "
                f"fi"
            )
            c3_out = send_cmd(proc, reader, dark_cmd, "C3DARK", 120)
            write_evidence("guest_desktop_dark_shot.log", c3_out)
            dark_png = extract_b64_png(c3_out)
            c3_ok = False
            c3_note = "desktop dark shot failed"
            m_dapp = re.search(r"^DARK_APP=(.+)\r?$", c3_out, re.M)
            if dark_png and light_stats is not None:
                dark_path = os.path.join(EVIDENCE_DIR, "desktop-dark.png")
                with open(dark_path, "wb") as pf:
                    pf.write(dark_png)
                dark_sha = hashlib.sha256(dark_png).hexdigest()
                pw, ph, dark_rgba = decode_png_rgba(dark_png, 1280, 720)
                dark_stats = analyze_rgba(pw, ph, dark_rgba)
                if (
                    m_dapp
                    and "dark" in m_dapp.group(1)
                    and dark_stats["n_colors_64"] >= 16
                    and dark_sha != light_sha
                    and dark_stats["mean_luma"] < light_stats["mean_luma"] - 40.0
                ):
                    c3_ok = True
                    c3_note = (
                        f"1280x720 dark luma={dark_stats['mean_luma']:.1f} < light {light_stats['mean_luma']:.1f} "
                        f"teal_px={dark_stats['teal_1px']} -> {dark_path}"
                    )
                else:
                    c3_note = f"dark mismatch app={m_dapp.group(1) if m_dapp else '?'} stats={dark_stats}"
            results["guest_desktop_dark_shot"] = (0 if c3_ok else 1, c3_note)

            # ── Check 4: guest_desktop_dock_xl_shot ──
            dock_xl_cmd = (
                f"rm -f {RUN}/screen*.png; "
                f"env {ENV} /usr/local/bin/forum-ctl appearance light; "
                f"env {ENV} /usr/local/bin/forum-ctl dock-mode always; "
                f"env {ENV} /usr/local/bin/forum-ctl dock-size 15; "
                f"sleep 4; "
                f"i=0; s=''; "
                f"while [ $i -lt 30 ]; do "
                f"  s=$(ls -t {RUN}/screen*.png 2>/dev/null | head -1); "
                f"  if [ -n \"$s\" ] && [ -s \"$s\" ]; then sleep 0.5; break; fi; "
                f"  sleep 0.5; i=$((i+1)); "
                f"done; "
                f"DOCK15=$(env {ENV} /usr/local/bin/forum-ctl dock-size 2>&1 || true); "
                f"DOCKM15=$(env {ENV} /usr/local/bin/forum-ctl dock-mode 2>&1 || true); "
                f"printf 'DOCK15=%s\\nDOCKM15=%s\\n' \"$DOCK15\" \"$DOCKM15\"; "
                f"env {ENV} /usr/local/bin/forum-ctl dock-size 10 >/dev/null 2>&1 || true; "
                f"env {ENV} /usr/local/bin/forum-ctl dock-mode auto >/dev/null 2>&1 || true; "
                f"DOCK10_RESET=$(env {ENV} /usr/local/bin/forum-ctl dock-size 2>&1 || true); "
                f"DOCKM_RESET=$(env {ENV} /usr/local/bin/forum-ctl dock-mode 2>&1 || true); "
                f"printf 'DOCK10_RESET=%s\\nDOCKM_RESET=%s\\n' \"$DOCK10_RESET\" \"$DOCKM_RESET\"; "
                f"if [ -n \"$s\" ] && [ -s \"$s\" ]; then "
                f"  cp \"$s\" {RUN}/desktop-dock-xl.png; "
                f"  printf '__PNG_BEGIN__\\n'; b64encode {RUN}/desktop-dock-xl.png dummy | sed '1d;$d'; printf '\\n__PNG_END__\\n'; "
                f"fi"
            )
            c4_out = send_cmd(proc, reader, dock_xl_cmd, "C4DOCKXL", 120)
            write_evidence("guest_desktop_dock_xl_shot.log", c4_out)
            xl_png = extract_b64_png(c4_out)
            c4_ok = False
            c4_note = "desktop dock XL shot failed"
            m_d15 = re.search(r"^DOCK15=(.+)\r?$", c4_out, re.M)
            m_dm15 = re.search(r"^DOCKM15=(.+)\r?$", c4_out, re.M)
            m_d10 = re.search(r"^DOCK10_RESET=(.+)\r?$", c4_out, re.M)
            m_dm10 = re.search(r"^DOCKM_RESET=(.+)\r?$", c4_out, re.M)
            if xl_png and light_rgba is not None:
                xl_path = os.path.join(EVIDENCE_DIR, "desktop-dock-xl.png")
                with open(xl_path, "wb") as pf:
                    pf.write(xl_png)
                xl_sha = hashlib.sha256(xl_png).hexdigest()
                pw, ph, xl_rgba = decode_png_rgba(xl_png, 1280, 720)
                xl_stats = analyze_rgba(pw, ph, xl_rgba)
                bottom_diff = region_diff_pixels(light_rgba, xl_rgba, pw, 600, 720)
                if (
                    m_d15
                    and "dock 15%" in m_d15.group(1)
                    and m_dm15
                    and "dock always" in m_dm15.group(1)
                    and m_d10
                    and "dock 10%" in m_d10.group(1)
                    and m_dm10
                    and "dock auto" in m_dm10.group(1)
                    and xl_stats["n_colors_64"] >= 16
                    and xl_sha != light_sha
                    and bottom_diff > 500
                ):
                    c4_ok = True
                    c4_note = (
                        f"dock always+15% bottom_diff={bottom_diff}px (y=600..720), reset auto+10% -> {xl_path}"
                    )
                else:
                    c4_note = (
                        f"dock XL mismatch d15={m_d15.group(1) if m_d15 else '?'} "
                        f"dm15={m_dm15.group(1) if m_dm15 else '?'} "
                        f"d10={m_d10.group(1) if m_d10 else '?'} "
                        f"dm10={m_dm10.group(1) if m_dm10 else '?'} bottom_diff={bottom_diff}"
                    )
            results["guest_desktop_dock_xl_shot"] = (0 if c4_ok else 1, c4_note)

            # ── Check 5: guest_desktop_app_menu_shot ──
            app_menu_cmd = (
                f"pkill -f 'demo-app-menu' 2>/dev/null || true; "
                f"env {ENV} /usr/local/bin/forum-ctl appearance light >/dev/null 2>&1 || true; "
                f"env {ENV} /usr/local/bin/forum-ctl dock-mode auto >/dev/null 2>&1 || true; "
                f"sleep 1; rm -f {RUN}/screen*.png; "
                f"daemon -f -o {RUN}/demo-menu.log env {ENV} /usr/local/bin/forum-ctl demo-app-menu Settings </dev/null; "
                f"i=0; menu_out=''; "
                f"while [ $i -lt 20 ]; do "
                f"  menu_out=$(env {ENV} /usr/local/bin/forum-ctl app-menu 2>&1 || true); "
                f"  case \"$menu_out\" in *File*Edit*) break ;; esac; "
                f"  sleep 0.5; i=$((i+1)); "
                f"done; "
                f"sleep 4; "
                f"i=0; s=''; "
                f"while [ $i -lt 30 ]; do "
                f"  s=$(ls -t {RUN}/screen*.png 2>/dev/null | head -1); "
                f"  if [ -n \"$s\" ] && [ -s \"$s\" ]; then sleep 0.5; break; fi; "
                f"  sleep 0.5; i=$((i+1)); "
                f"done; "
                f"printf 'APP_MENU_STATE=%s\\n' \"$menu_out\"; "
                f"if [ -n \"$s\" ] && [ -s \"$s\" ]; then "
                f"  cp \"$s\" {RUN}/desktop-app-menu-light.png; "
                f"  printf '__PNG_BEGIN__\\n'; b64encode {RUN}/desktop-app-menu-light.png dummy | sed '1d;$d'; printf '\\n__PNG_END__\\n'; "
                f"fi; "
                f"pkill -f 'demo-app-menu' 2>/dev/null || true; sleep 0.5"
            )
            c_am_out = send_cmd(proc, reader, app_menu_cmd, "C4APPMENU", 120)
            write_evidence("guest_desktop_app_menu_shot.log", c_am_out)
            am_png = extract_b64_png(c_am_out)
            c_am_ok = False
            c_am_note = "desktop app menu shot failed"
            m_am = re.search(r"^APP_MENU_STATE=(.+)\r?$", c_am_out, re.M)
            if am_png and light_rgba is not None:
                am_path = os.path.join(EVIDENCE_DIR, "desktop-app-menu-light.png")
                with open(am_path, "wb") as pf:
                    pf.write(am_png)
                pw, ph, am_rgba = decode_png_rgba(am_png, 1280, 720)
                am_stats = analyze_rgba(pw, ph, am_rgba)
                bar_diff = region_diff_pixels(light_rgba, am_rgba, pw, 0, 38)
                am_text_ok = bool(m_am and "Settings (org.atrium.curia): File Edit Format View Window Help" in m_am.group(1))
                if am_text_ok and am_stats["n_colors_64"] >= 16 and am_stats["capsule_luma"] < 45.0 and bar_diff > 300:
                    c_am_ok = True
                    c_am_note = (
                        f"app menu bar_diff={bar_diff}px (y=0..38) capsule_luma={am_stats['capsule_luma']:.1f} -> {am_path}"
                    )
                else:
                    c_am_note = (
                        f"app menu mismatch text_ok={am_text_ok}({m_am.group(1) if m_am else '?'}) "
                        f"bar_diff={bar_diff} stats={am_stats}"
                    )
            results["guest_desktop_app_menu_shot"] = (0 if c_am_ok else 1, c_am_note)

            # ── Check 5: guest_overview_light_shot ──
            ov_light_cmd = (
                f"pkill -x forum-overview 2>/dev/null || true; sleep 0.5; "
                f"env {ENV} /usr/local/bin/forum-ctl appearance light >/dev/null 2>&1 || true; "
                f"sleep 1; rm -f {RUN}/screen*.png; "
                f"env {ENV} daemon -f -o {RUN}/overview-light.log /usr/local/bin/forum-overview </dev/null; "
                f"sleep 3; "
                f"i=0; s=''; "
                f"while [ $i -lt 30 ]; do "
                f"  s=$(ls -t {RUN}/screen*.png 2>/dev/null | head -1); "
                f"  if [ -n \"$s\" ] && [ -s \"$s\" ]; then sleep 0.5; break; fi; "
                f"  sleep 0.5; i=$((i+1)); "
                f"done; "
                f"if [ -n \"$s\" ] && [ -s \"$s\" ]; then "
                f"  cp \"$s\" {RUN}/overview-light.png; "
                f"  printf '__PNG_BEGIN__\\n'; b64encode {RUN}/overview-light.png dummy | sed '1d;$d'; printf '\\n__PNG_END__\\n'; "
                f"fi; "
                f"pkill -x forum-overview 2>/dev/null || true; sleep 0.5"
            )
            c5_out = send_cmd(proc, reader, ov_light_cmd, "C5OVL", 120)
            write_evidence("guest_overview_light_shot.log", c5_out)
            ovl_png = extract_b64_png(c5_out)
            ovl_stats = None
            c5_ok = False
            c5_note = "overview light shot failed"
            if ovl_png:
                ovl_path = os.path.join(EVIDENCE_DIR, "overview-light.png")
                with open(ovl_path, "wb") as pf:
                    pf.write(ovl_png)
                ovl_sha = hashlib.sha256(ovl_png).hexdigest()
                pw, ph, ovl_rgba = decode_png_rgba(ovl_png, 1280, 720)
                ovl_stats = analyze_rgba(pw, ph, ovl_rgba)
                if ovl_stats["n_colors_64"] >= 16 and ovl_sha != light_sha and ovl_stats["mean_luma"] > 140.0:
                    c5_ok = True
                    c5_note = f"1280x720 overview light luma={ovl_stats['mean_luma']:.1f} -> {ovl_path}"
                else:
                    c5_note = f"overview light stats={ovl_stats}"
            results["guest_overview_light_shot"] = (0 if c5_ok else 1, c5_note)

            # ── Check 6: guest_overview_dark_shot ──
            ov_dark_cmd = (
                f"env {ENV} /usr/local/bin/forum-ctl appearance dark >/dev/null 2>&1 || true; "
                f"sleep 1; rm -f {RUN}/screen*.png; "
                f"env {ENV} daemon -f -o {RUN}/overview-dark.log /usr/local/bin/forum-overview </dev/null; "
                f"sleep 3; "
                f"i=0; s=''; "
                f"while [ $i -lt 30 ]; do "
                f"  s=$(ls -t {RUN}/screen*.png 2>/dev/null | head -1); "
                f"  if [ -n \"$s\" ] && [ -s \"$s\" ]; then sleep 0.5; break; fi; "
                f"  sleep 0.5; i=$((i+1)); "
                f"done; "
                f"if [ -n \"$s\" ] && [ -s \"$s\" ]; then "
                f"  cp \"$s\" {RUN}/overview-dark.png; "
                f"  printf '__PNG_BEGIN__\\n'; b64encode {RUN}/overview-dark.png dummy | sed '1d;$d'; printf '\\n__PNG_END__\\n'; "
                f"fi; "
                f"pkill -x forum-overview curia forum-dock forum-bar forum-wm fresco-renderer frescod 2>/dev/null || true; "
                f"printf '__LOGS__\\n'; "
                f"for lf in frescod wm bar dock curia overview-light overview-dark; do "
                f"  printf '=== %s ===\\n' \"$lf\"; tail -n 20 {RUN}/$lf.log 2>/dev/null || true; "
                f"done"
            )
            c6_out = send_cmd(proc, reader, ov_dark_cmd, "C6OVD", 120)
            write_evidence("guest_overview_dark_shot.log", c6_out)
            ovd_png = extract_b64_png(c6_out)
            c6_ok = False
            c6_note = "overview dark shot failed"
            if ovd_png and ovl_stats is not None:
                ovd_path = os.path.join(EVIDENCE_DIR, "overview-dark.png")
                with open(ovd_path, "wb") as pf:
                    pf.write(ovd_png)
                pw, ph, ovd_rgba = decode_png_rgba(ovd_png, 1280, 720)
                ovd_stats = analyze_rgba(pw, ph, ovd_rgba)
                if ovd_stats["n_colors_64"] >= 16 and ovd_stats["mean_luma"] < ovl_stats["mean_luma"] - 40.0:
                    c6_ok = True
                    c6_note = (
                        f"1280x720 overview dark luma={ovd_stats['mean_luma']:.1f} < light {ovl_stats['mean_luma']:.1f} -> {ovd_path}"
                    )
                else:
                    c6_note = f"overview dark mismatch stats={ovd_stats}"
            results["guest_overview_dark_shot"] = (0 if c6_ok else 1, c6_note)

            # ── Check 7: guest_poweroff ──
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

cleanup_ok = 0 if (not os.path.exists(RUN_RAW) and not os.path.exists(STAGE_TAR)) else 1

with open(RESULTS_FILE, "w") as rf:
    for name in EXPECTED_CHECKS:
        rc, summary = results.get(name, (1, "missing check result"))
        safe_summary = re.sub(r"[\t\r\n]+", " ", str(summary)).strip()
        rf.write(f"{name}\t{rc}\t{safe_summary}\n")
    rf.write(f"__cleanup__\t{cleanup_ok}\tall disposable .raw disks & stage tar removed\n")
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
