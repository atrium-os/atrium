#!/bin/sh
# installer-bootfb-hw-vm-check.sh: Conditor Wave 12 Track 12B — Real BootFb +
# Hardware Probe + Tactus USB HID + Fresco BootFb Scanout Gate on FreeBSD 16
# arm64 HVF Vaahana (docs/spec/conditor.md §4, §7; docs/spec/atrium-input.md;
# AGENTS.md).
#
# Holds `/private/tmp/vaahana-mac-heavy.lock`, clones `base.raw` with `cp -c`,
# creates a disposable 6 GiB sparse PCIe NVMe `conditor-bootfb-nvme-<pid>.raw`,
# stages stripped cross-built `aarch64-unknown-freebsd` binaries (`conditord`,
# `atrium-install`, `atrium-install-tui`, `frescod`, `tactusd`), unstripped
# `atrium_bootfb.ko`, Phosphor/IBM Plex fonts, and `bundles/atrium-{core,text}`
# via a stage tar onto guest local disk (never execve off a host share), and
# verifies in a single arm64 HVF Vaahana VM boot with `--pci --gpu 1280x720
# --gpu-dump ... --xhci --usb hid:kbd --usb hid:tablet --hda none --nvme`:
#
#   1.  prerequisites
#   2.  host_stage_tar_and_nvme
#   3.  guest_kldload_atrium_bootfb
#   4.  guest_probe_real_hw_bootfb_gpu_nvme_hda_hid
#   5.  guest_tactusd_enumerates_usb_hid
#   6.  guest_frescod_real_bootfb_scanout
#   7.  guest_verify_bootfb_gpu_dump_and_hw_png
#   8.  guest_kldunload_atrium_bootfb
#   9.  guest_poweroff
#   10. __cleanup__
#
# Usage:
#   sh scripts/installer-bootfb-hw-vm-check.sh [--skip-build]
#   (Tests Boot #1 fail-closed ENXIO on PixelBltOnly UEFI GOP, then Boot #2
#    autonomous FDT simple-framebuffer attach + live BootFb scanout readback.)
#
# Environment overrides:
#   VAAHANA_BIN       default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI      default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW          default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   BOOTFB_KMOD       default: <repo>/scratch/conditor-bootfb-hw-gate/atrium_bootfb.ko
#   SYSROOT           default: <repo>/sysroot
#   VAAHANA_LOCK      default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR      default: <repo>/scratch/conditor-bootfb-hw-gate
#   LLVM_STRIP        default: /opt/homebrew/opt/llvm/bin/llvm-strip
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,38p' "$0"
            exit 0
            ;;
        *)
            printf 'installer-bootfb-hw-vm-check: unknown argument: %s\n' "$1" >&2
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/conditor-bootfb-hw-gate}"
BOOTFB_KMOD="${BOOTFB_KMOD:-$EVIDENCE_DIR/atrium_bootfb.ko}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
if [ ! -x "$LLVM_STRIP" ]; then
    LLVM_STRIP="$(command -v llvm-strip 2>/dev/null || true)"
fi

# Exact 10 checks matching gate_begin:
#   1.  prerequisites
#   2.  host_stage_tar_and_nvme
#   3.  guest_kldload_atrium_bootfb
#   4.  guest_probe_real_hw_bootfb_gpu_nvme_hda_hid
#   5.  guest_tactusd_enumerates_usb_hid
#   6.  guest_frescod_real_bootfb_scanout
#   7.  guest_verify_bootfb_gpu_dump_and_hw_png
#   8.  guest_kldunload_atrium_bootfb
#   9.  guest_poweroff
#   10. __cleanup__
gate_begin installer-bootfb-hw-vm-check 10

HOST_UNAME_M="$(uname -m)"
[ "$ARCH" = "aarch64" ] && [ "$HOST_UNAME_M" = "arm64" ] \
    || gate_abort "expected Apple Silicon arm64 host for $ARCH gate (got $HOST_UNAME_M)"
[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$BOOTFB_KMOD" ] || gate_abort "BOOTFB_KMOD missing: $BOOTFB_KMOD"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -n "$LLVM_STRIP" ] && [ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing"
[ -f "$ROOT/fonts/phosphor/Phosphor.ttf" ] \
    || gate_abort "fonts/phosphor/Phosphor.ttf missing"
[ -f "$ROOT/fonts/ibm-plex/IBMPlexSans.ttf" ] \
    || gate_abort "fonts/ibm-plex/IBMPlexSans.ttf missing"
[ -f "$ROOT/bundles/atrium-core/compute/op_rectangle.comp.spv" ] \
    || gate_abort "bundles/atrium-core missing compiled .spv shaders"
[ -f "$ROOT/bundles/atrium-text/compute/op_glyph_run.comp.spv" ] \
    || gate_abort "bundles/atrium-text missing compiled .spv shaders"
command -v truncate >/dev/null 2>&1 || gate_abort "truncate missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] \
    || gate_abort "scripts/disposable-vm-cleanup.py missing"
command -v python3 >/dev/null 2>&1 || gate_abort "python3 missing"
ok "prerequisites ($ARCH, vaahana, uefi, base.raw, bootfb.ko, sysroot, llvm-strip, fonts, bundles, truncate, disposable-vm-cleanup.py)"

mkdir -p "$EVIDENCE_DIR"

# Cross-builds reuse shared $CARGO_HOME/atrium-build via .cargo/config.toml.
if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/conditor" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin conditord --bin atrium-install --bin atrium-install-tui) \
        || gate_abort "cross-build conditord, atrium-install & atrium-install-tui ($RUST_TARGET)"
    (cd "$ROOT/frescod" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin frescod) \
        || gate_abort "cross-build frescod ($RUST_TARGET)"
    (cd "$ROOT/tactus" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin tactusd) \
        || gate_abort "cross-build tactusd ($RUST_TARGET)"
fi

CONDITORD_BIN="$ROOT/conditor/target/$RUST_TARGET/release/conditord"
INSTALL_GUI_BIN="$ROOT/conditor/target/$RUST_TARGET/release/atrium-install"
INSTALL_TUI_BIN="$ROOT/conditor/target/$RUST_TARGET/release/atrium-install-tui"
FRESCOD_BIN="$ROOT/frescod/target/$RUST_TARGET/release/frescod"
TACTUSD_BIN="$ROOT/tactus/target/$RUST_TARGET/release/tactusd"

for req_bin in \
    "$CONDITORD_BIN" \
    "$INSTALL_GUI_BIN" \
    "$INSTALL_TUI_BIN" \
    "$FRESCOD_BIN" \
    "$TACTUSD_BIN"
do
    [ -f "$req_bin" ] || gate_abort "missing cross-built binary: $req_bin (run without --skip-build)"
done

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="conditor-bootfb-root-${RUN_ID}.raw"
NVME_RAW_NAME="conditor-bootfb-nvme-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/conditor-bootfb-stage-${RUN_ID}.tar"
RESULTS_FILE="$EVIDENCE_DIR/installer-bootfb-hw-results.tsv"
rm -f "$RESULTS_FILE"

# Belt-and-suspenders shell EXIT trap guaranteeing disposable disk & stage tar
# cleanup via scripts/disposable-vm-cleanup.py even on signal / abnormal exit.
cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" \
        "$RUN_RAW_NAME" "$NVME_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR" "$EVIDENCE_DIR"/vaahana-ctrl-*.sock
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - \
    "$ROOT" \
    "$VAAHANA_BIN" \
    "$VAAHANA_UEFI" \
    "$BASE_RAW" \
    "$BOOTFB_KMOD" \
    "$VAAHANA_LOCK" \
    "$EVIDENCE_DIR" \
    "$LLVM_STRIP" \
    "$VM_DIR" \
    "$RUN_RAW_NAME" \
    "$NVME_RAW_NAME" \
    "$STAGE_TAR" \
    "$CONDITORD_BIN" \
    "$INSTALL_GUI_BIN" \
    "$INSTALL_TUI_BIN" \
    "$FRESCOD_BIN" \
    "$TACTUSD_BIN" \
    "$RESULTS_FILE" <<'PY' || py_rc=$?
import fcntl
import hashlib
import json
import os
import re
import shutil
import socket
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
    BOOTFB_KMOD,
    LOCK_PATH,
    EVIDENCE_DIR,
    LLVM_STRIP,
    VM_DIR,
    RUN_RAW_NAME,
    NVME_RAW_NAME,
    STAGE_TAR,
    CONDITORD_BIN,
    INSTALL_GUI_BIN,
    INSTALL_TUI_BIN,
    FRESCOD_BIN,
    TACTUSD_BIN,
    RESULTS_FILE,
) = sys.argv[1:19]

RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
NVME_RAW = os.path.join(VM_DIR, NVME_RAW_NAME)
SERIAL_BOOT1_LOG = os.path.join(EVIDENCE_DIR, "bootfb-hw-boot1-serial.log")
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "bootfb-hw-serial.log")
PPM_DUMP = os.path.join(EVIDENCE_DIR, "vaahana-bootfb-scanout.ppm")
PNG_OUT = os.path.join(EVIDENCE_DIR, "vaahana-bootfb-scanout.png")
BOOTFB_PNG_OUT = os.path.join(EVIDENCE_DIR, "bootfb-real-scanout.png")
CTRL_SOCK = os.path.join(EVIDENCE_DIR, f"vaahana-ctrl-{os.getpid()}.sock")

BOOTFB_PHYS_ADDR = 0x80000000
BOOTFB_RESERVE_BYTES = 0x00400000
BOOTFB_WIDTH = 1280
BOOTFB_HEIGHT = 720
BOOTFB_STRIDE = BOOTFB_WIDTH * 4
BOOTFB_FB_BYTES = BOOTFB_HEIGHT * BOOTFB_STRIDE

GIB = 1024 * 1024 * 1024
NVME_SIZE_BYTES = 6 * GIB
ROOT_PROMPT_RX = rb"(?:root@[^\r\n]*#|\r?\n# )"

EXPECTED_CHECKS = (
    "host_stage_tar_and_nvme",
    "guest_kldload_atrium_bootfb",
    "guest_probe_real_hw_bootfb_gpu_nvme_hda_hid",
    "guest_tactusd_enumerates_usb_hid",
    "guest_frescod_real_bootfb_scanout",
    "guest_verify_bootfb_gpu_dump_and_hw_png",
    "guest_kldunload_atrium_bootfb",
    "guest_poweroff",
)


def write_evidence(filename, text):
    with open(os.path.join(EVIDENCE_DIR, filename), "w") as lf:
        lf.write(text)


def extract_json_block(text, begin_tok, end_tok):
    m = re.search(
        re.escape(begin_tok) + r"\r?\n(.*?)\r?\n" + re.escape(end_tok),
        text,
        re.S,
    )
    if not m:
        raise ValueError(f"missing {begin_tok}..{end_tok} block")
    raw = m.group(1).strip()
    start = raw.find("{")
    end = raw.rfind("}")
    if start < 0 or end < start:
        raise ValueError(f"no JSON object found in {begin_tok} block: {raw[:160]}")
    return json.loads(raw[start : end + 1])


def parse_ppm_p6(ppm_bytes):
    """Parse binary P6 PPM image into (width, height, maxval, rgb_bytes)."""
    pos = 0
    n = len(ppm_bytes)
    tokens = []
    while len(tokens) < 4:
        while pos < n and ppm_bytes[pos] in b" \t\r\n":
            pos += 1
        if pos < n and ppm_bytes[pos] == ord("#"):
            while pos < n and ppm_bytes[pos] not in b"\r\n":
                pos += 1
            continue
        if pos >= n:
            raise ValueError("truncated PPM header")
        start = pos
        while pos < n and ppm_bytes[pos] not in b" \t\r\n#":
            pos += 1
        tokens.append(ppm_bytes[start:pos].decode("ascii", errors="strict"))
    # Exactly one whitespace byte separates maxval from raw binary pixel raster.
    if pos >= n or ppm_bytes[pos] not in b" \t\r\n":
        raise ValueError("missing whitespace delimiter after PPM maxval")
    pos += 1
    magic, w_s, h_s, maxval_s = tokens
    if magic != "P6":
        raise ValueError(f"expected P6 PPM magic, got {magic!r}")
    w = int(w_s)
    h = int(h_s)
    maxval = int(maxval_s)
    if w <= 0 or h <= 0 or maxval != 255:
        raise ValueError(f"unexpected PPM geometry/maxval: {w}x{h} maxval={maxval}")
    expected_len = w * h * 3
    pixels = ppm_bytes[pos:]
    if len(pixels) != expected_len:
        raise ValueError(
            f"PPM payload length mismatch: got {len(pixels)} B, expected {expected_len} B"
        )
    return w, h, maxval, pixels


def _png_chunk(chunk_type, data):
    body = chunk_type + data
    return (
        struct.pack(">I", len(data))
        + body
        + struct.pack(">I", zlib.crc32(body) & 0xFFFFFFFF)
    )


def write_png_rgb_stdlib(out_path, width, height, rgb_bytes):
    """Encode 8-bit RGB24 raster into PNG using only Python stdlib zlib + struct."""
    row_bytes = width * 3
    raw = bytearray((row_bytes + 1) * height)
    for y in range(height):
        src_off = y * row_bytes
        dst_off = y * (row_bytes + 1)
        raw[dst_off] = 0  # Filter type 0 (None)
        raw[dst_off + 1 : dst_off + 1 + row_bytes] = rgb_bytes[src_off : src_off + row_bytes]
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    idat = zlib.compress(bytes(raw), level=6)
    png_bytes = (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", idat)
        + _png_chunk(b"IEND", b"")
    )
    with open(out_path, "wb") as pf:
        pf.write(png_bytes)
    return png_bytes


def measure_rgb24_metrics(width, height, rgb_bytes):
    """Compute exact full-frame unique color count, non-zero pixel count, and mean Rec.709 luma."""
    total_px = width * height
    mv = memoryview(rgb_bytes)
    colors = set()
    nonzero_px = 0
    luma_sum = 0.0
    for off in range(0, len(rgb_bytes), 3):
        r = mv[off]
        g = mv[off + 1]
        b = mv[off + 2]
        colors.add((r, g, b))
        if r or g or b:
            nonzero_px += 1
        luma_sum += 0.2126 * r + 0.7152 * g + 0.0722 * b
    mean_luma = (luma_sum / total_px) if total_px else 0.0
    return len(colors), nonzero_px, mean_luma


def read_guest_phys_via_control(sock_path, base_addr, total_len):
    """Read `total_len` bytes of guest physical RAM from Vaahana's `--control` Unix socket."""
    deadline = time.monotonic() + 15.0
    while not os.path.exists(sock_path):
        if time.monotonic() >= deadline:
            raise FileNotFoundError(f"missing Vaahana control socket: {sock_path}")
        time.sleep(0.2)

    out = bytearray()
    chunk_max = 524288  # <= 1 MiB limit per vaahana `read` command
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(30.0)
        sock.connect(sock_path)
        sf = sock.makefile("rw", encoding="utf-8", errors="replace", newline="\n")
        offset = 0
        while offset < total_len:
            chunk_len = min(chunk_max, total_len - offset)
            addr = base_addr + offset
            sf.write(f"read 0x{addr:x} {chunk_len}\n")
            sf.flush()
            resp = sf.readline()
            if not resp:
                raise RuntimeError(f"EOF from control socket reading 0x{addr:x} ({chunk_len}B)")
            line = resp.strip()
            if line.lower().startswith("err"):
                # Probe help text once to make diagnostics actionable if syntax differs.
                sf.write("help\n")
                sf.flush()
                help_line = sf.readline().strip()
                raise RuntimeError(
                    f"control read 0x{addr:x} {chunk_len} failed: {line!r} (help={help_line!r})"
                )
            if line.lower().startswith("ok "):
                line = line[3:].strip()
            hex_str = re.sub(r"\s+", "", line)
            try:
                raw_chunk = bytes.fromhex(hex_str)
            except ValueError as exc:
                raise RuntimeError(
                    f"unexpected control read response at 0x{addr:x}: {resp[:120]!r}"
                ) from exc
            if len(raw_chunk) != chunk_len:
                raise RuntimeError(
                    f"short control read at 0x{addr:x}: got {len(raw_chunk)} B, expected {chunk_len} B"
                )
            out.extend(raw_chunk)
            offset += chunk_len
    return bytes(out)


def xrgb8888_to_rgb24(raw_bytes, width, height):
    """Convert little-endian XRGB8888 (B, G, R, X memory order) pixels to packed RGB24."""
    expected = width * height * 4
    if len(raw_bytes) != expected:
        raise ValueError(f"XRGB8888 buffer size mismatch: got {len(raw_bytes)} B, expected {expected} B")
    out = bytearray(width * height * 3)
    out[0::3] = raw_bytes[2::4]
    out[1::3] = raw_bytes[1::4]
    out[2::3] = raw_bytes[0::4]
    return bytes(out)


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
stage_ok = False

# =============================================================================
# Check 2: host_stage_tar_and_nvme
# =============================================================================
try:
    for p in (PPM_DUMP, PNG_OUT, BOOTFB_PNG_OUT, CTRL_SOCK):
        if os.path.exists(p):
            os.unlink(p)

    with tempfile.TemporaryDirectory(prefix="conditor-bootfb-stage-") as td:
        bin_map = [
            ("conditord", CONDITORD_BIN),
            ("atrium-install", INSTALL_GUI_BIN),
            ("atrium-install-tui", INSTALL_TUI_BIN),
            ("frescod", FRESCOD_BIN),
            ("tactusd", TACTUSD_BIN),
        ]
        with tarfile.open(STAGE_TAR, "w") as tf:
            for arcname, hostpath in bin_map:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
                os.chmod(dst, 0o755)
                tf.add(dst, arcname=arcname)

            # Stage unstripped atrium_bootfb.ko (never strip relocatable .ko).
            kmod_dst = os.path.join(td, "atrium_bootfb.ko")
            shutil.copy2(BOOTFB_KMOD, kmod_dst)
            os.chmod(kmod_dst, 0o644)
            tf.add(kmod_dst, arcname="kmod/atrium_bootfb.ko")

            phosphor = os.path.join(ROOT, "fonts/phosphor/Phosphor.ttf")
            tf.add(phosphor, arcname="fonts/phosphor/Phosphor.ttf")
            ibm_dir = os.path.join(ROOT, "fonts/ibm-plex")
            for fn in sorted(os.listdir(ibm_dir)):
                if fn.endswith(".ttf"):
                    tf.add(os.path.join(ibm_dir, fn), arcname=f"fonts/ibm-plex/{fn}")

            for bname in ("atrium-core", "atrium-text"):
                bdir = os.path.join(ROOT, "bundles", bname)
                for cur_root, _, files in os.walk(bdir):
                    for fn in sorted(files):
                        src_f = os.path.join(cur_root, fn)
                        rel_f = os.path.relpath(src_f, os.path.join(ROOT, "bundles"))
                        tf.add(src_f, arcname=f"bundles/{rel_f}")

    sz = os.path.getsize(STAGE_TAR)
    pad = (4096 - (sz % 4096)) % 4096
    if pad:
        with open(STAGE_TAR, "ab") as f:
            f.write(b"\0" * pad)

    subprocess.run(["truncate", "-s", str(NVME_SIZE_BYTES), NVME_RAW], check=True)
    if os.path.getsize(NVME_RAW) != NVME_SIZE_BYTES:
        raise RuntimeError(
            f"unexpected NVMe size {os.path.getsize(NVME_RAW)} != {NVME_SIZE_BYTES}"
        )

    stage_ok = True
    results["host_stage_tar_and_nvme"] = (
        0,
        f"stage_tar={os.path.getsize(STAGE_TAR)}B (5 stripped bins + unstripped atrium_bootfb.ko + fonts + bundles), nvme=6GiB sparse",
    )
except Exception as exc:
    results["host_stage_tar_and_nvme"] = (1, str(exc))
    for key in EXPECTED_CHECKS:
        if key not in results:
            results[key] = (1, "skipped because host_stage_tar_and_nvme failed")

lock_fd = None
try:
    if stage_ok:
        lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
        fcntl.flock(lock_fd, fcntl.LOCK_EX)

        subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)

        # Vaahana `run` attaches VirtIO-blk disks (RUN_RAW -> vtbd0, STAGE_TAR -> vtbd1),
        # PCIe ECAM + VirtIO-GPU 1280x720 (--gpu-dump), PCIe xHCI + USB HID keyboard/tablet,
        # PCI Intel HDA audio (--hda none), PCIe NVMe 6 GiB (--nvme -> nda0), and restricted
        # user-mode NAT. Serial uses stdio via Popen stdin/stdout (matching existing gates).
        GATE_DIR = "/root/conditor-bootfb-hw-gate"
        RUN_DIR = f"{GATE_DIR}/run"
        KMOD_DEST = "/usr/local/lib/atrium/atrium_bootfb.ko"
        COND_SOCK = "/atrium/sockets/installer/conditord.sock"
        TACTUS_SOCK = "/atrium/sockets/tactus/tactus.sock"
        MARKER = "/etc/atrium/live-media.marker"

        # Vaahana `run` attaches VirtIO-blk disks (RUN_RAW -> vtbd0, STAGE_TAR -> vtbd1),
        # PCIe ECAM + VirtIO-GPU 1280x720 (--gpu-dump), PCIe xHCI + USB HID keyboard/tablet,
        # PCI Intel HDA audio (--hda none), PCIe NVMe 6 GiB (--nvme -> nda0), and restricted
        # user-mode NAT. Serial uses stdio via Popen stdin/stdout (matching existing gates).
        vm_cmd = [
            VAAHANA,
            "run",
            "--kernel",
            UEFI,
            "--smp",
            "4",
            "--mem",
            "4G",
            "--pci",
            "--gpu",
            "1280x720",
            "--gpu-dump",
            PPM_DUMP,
            "--xhci",
            "--usb",
            "hid:kbd",
            "--usb",
            "hid:tablet",
            "--hda",
            "none",
            "--disk",
            RUN_RAW,
            "--disk",
            STAGE_TAR,
            "--nvme",
            NVME_RAW,
            "--net",
            "user",
            "--net-restrict",
        ]

        # ---------------------------------------------------------------------
        # Boot #1: default PixelBltOnly UEFI GOP (`hint.vtgpu.0.disabled=1` set at
        # loader prompt so FreeBSD 16 GENERIC vtgpu0 does not hang on attach).
        # Verifies fail-closed `kldload` -> ENXIO, compiles FDT simple-framebuffer
        # + reserved-memory overlay via in-guest `dtc`, and updates loader.conf.local.
        # ---------------------------------------------------------------------
        dts_lines = [
            "/dts-v1/;",
            "/plugin/;",
            "/ {",
            "    fragment@0 {",
            '        target-path = "/";',
            "        __overlay__ {",
            "            reserved-memory {",
            "                #address-cells = <2>;",
            "                #size-cells = <2>;",
            "                ranges;",
            "                framebuffer@80000000 {",
            '                    compatible = "shared-dma-pool";',
            f"                    reg = <0x0 0x{BOOTFB_PHYS_ADDR:x} 0x0 0x{BOOTFB_RESERVE_BYTES:x}>;",
            "                    no-map;",
            "                };",
            "            };",
            "        };",
            "    };",
            "    fragment@1 {",
            '        target-path = "/chosen";',
            "        __overlay__ {",
            "            #address-cells = <2>;",
            "            #size-cells = <2>;",
            "            framebuffer@80000000 {",
            '                compatible = "simple-framebuffer";',
            f"                reg = <0x0 0x{BOOTFB_PHYS_ADDR:x} 0x0 0x{BOOTFB_RESERVE_BYTES:x}>;",
            f"                width = <{BOOTFB_WIDTH}>;",
            f"                height = <{BOOTFB_HEIGHT}>;",
            f"                stride = <{BOOTFB_STRIDE}>;",
            '                format = "x8r8g8b8";',
            '                status = "okay";',
            "            };",
            "        };",
            "    };",
            "};",
        ]
        dts_printf = " ".join(f"'{ln}'" for ln in dts_lines)
        lconf_lines = [
            'hint.vtgpu.0.disabled="1"',
            'autoboot_delay="1"',
            'fdt_overlays="atrium-simplefb.dtbo"',
        ]
        lconf_printf = " ".join(f"'{ln}'" for ln in lconf_lines)

        with open(SERIAL_BOOT1_LOG, "wb") as logf1:
            proc1 = subprocess.Popen(
                vm_cmd,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
            )
            active_proc = proc1
            reader1 = SerialReader(proc1, logf1)
            _, p_ab = reader1.wait_for(rb"Autoboot in", 90)
            proc1.stdin.write(b"3")
            proc1.stdin.flush()
            _, p_ok = reader1.wait_for(rb"OK ", 30, start_pos=p_ab)
            proc1.stdin.write(b"set hint.vtgpu.0.disabled=1\r")
            proc1.stdin.flush()
            _, p_ok2 = reader1.wait_for(rb"OK ", 15, start_pos=p_ok)
            proc1.stdin.write(b"boot\r")
            proc1.stdin.flush()

            _, p_login1 = reader1.wait_for(rb"login:", 240, start_pos=p_ok2)
            proc1.stdin.write(b"root\r")
            proc1.stdin.flush()
            reader1.wait_for(ROOT_PROMPT_RX, 60, start_pos=p_login1)

            boot1_cmd = (
                f"rm -rf {GATE_DIR}; (umask 077 && mkdir -p {GATE_DIR} {RUN_DIR}) && "
                f"tar xf /dev/vtbd1 -C {GATE_DIR} && "
                f"mkdir -p /usr/local/bin /usr/local/lib/atrium /etc/atrium /boot/dtb/overlays "
                f"/atrium/sockets/installer /atrium/sockets/tactus /atrium/sockets/fresco "
                f"/usr/share/fonts/atrium/phosphor /usr/share/fonts/atrium/ibm-plex "
                f"/usr/local/share/fonts/ibm-plex /usr/local/share/atrium/bundles && "
                f"install -m 0755 {GATE_DIR}/conditord /usr/local/bin/conditord && "
                f"install -m 0755 {GATE_DIR}/atrium-install /usr/local/bin/atrium-install && "
                f"install -m 0755 {GATE_DIR}/atrium-install-tui /usr/local/bin/atrium-install-tui && "
                f"install -m 0755 {GATE_DIR}/frescod /usr/local/bin/frescod && "
                f"install -m 0755 {GATE_DIR}/tactusd /usr/local/bin/tactusd && "
                f"install -m 0644 {GATE_DIR}/kmod/atrium_bootfb.ko {KMOD_DEST} && "
                f"cp {GATE_DIR}/fonts/phosphor/Phosphor.ttf /usr/share/fonts/atrium/phosphor/Phosphor.ttf && "
                f"cp {GATE_DIR}/fonts/phosphor/Phosphor.ttf /usr/local/share/fonts/ibm-plex/Phosphor.ttf && "
                f"cp {GATE_DIR}/fonts/ibm-plex/*.ttf /usr/share/fonts/atrium/ibm-plex/ && "
                f"cp {GATE_DIR}/fonts/ibm-plex/*.ttf /usr/local/share/fonts/ibm-plex/ && "
                f"rm -rf /usr/local/share/atrium/bundles/atrium-core /usr/local/share/atrium/bundles/atrium-text && "
                f"cp -R {GATE_DIR}/bundles/atrium-core /usr/local/share/atrium/bundles/atrium-core && "
                f"cp -R {GATE_DIR}/bundles/atrium-text /usr/local/share/atrium/bundles/atrium-text && "
                f"(pw groupshow _installer >/dev/null 2>&1 || pw groupadd _installer) && "
                f"(pw usershow _installer >/dev/null 2>&1 || pw useradd _installer -g _installer -d /nonexistent -s /usr/sbin/nologin) && "
                f"(pw groupshow _tactus >/dev/null 2>&1 || pw groupadd _tactus -g 65018) && "
                f"(pw usershow _tactus >/dev/null 2>&1 || pw useradd _tactus -u 65018 -g _tactus -d /nonexistent -s /usr/sbin/nologin) && "
                f"(pw groupshow _frescod >/dev/null 2>&1 || pw groupadd _frescod -g 65010) && "
                f"(pw usershow _frescod >/dev/null 2>&1 || pw useradd _frescod -u 65010 -g _frescod -d /nonexistent -s /usr/sbin/nologin) && "
                f"printf 'mode=live-installer\\narch=arm64\\n' > {MARKER} && cp {MARKER} /etc/atrium/live-media && "
                f"kldunload atrium_bootfb 2>/dev/null || true; "
                f"kldload {KMOD_DEST} > {RUN_DIR}/neg-kldload.log 2>&1; neg_rc=$?; "
                f"cat {RUN_DIR}/neg-kldload.log; "
                f"neg_cdev=0; test -e /dev/atrium-bootfb0 && neg_cdev=1; "
                f"neg_dmesg=0; dmesg | tail -n 10 | grep -q 'atrium-bootfb: no supported boot framebuffer found' && neg_dmesg=1; "
                f"printf '%s\\n' {dts_printf} > {GATE_DIR}/atrium-simplefb.dts && "
                f"dtc -@ -I dts -O dtb -o /boot/dtb/overlays/atrium-simplefb.dtbo {GATE_DIR}/atrium-simplefb.dts; dtc_rc=$?; "
                f"ls -la /boot/dtb/overlays/atrium-simplefb.dtbo 2>&1 || true; "
                f"printf '%s\\n' {lconf_printf} > /boot/loader.conf.local && sync && "
                f"printf '\\nBOOT1_NEG NEG_RC=%s NEG_CDEV=%s NEG_DMESG=%s DTC_RC=%s\\n' "
                f"\"$neg_rc\" \"$neg_cdev\" \"$neg_dmesg\" \"$dtc_rc\""
            )
            boot1_out = send_cmd(proc1, reader1, boot1_cmd, "BOOT1SETUP", 180)
            write_evidence("guest_boot1_pixelblt_neg_and_fdt_overlay.log", boot1_out)
            m_neg = re.search(
                r"^BOOT1_NEG NEG_RC=(\d+) NEG_CDEV=(\d+) NEG_DMESG=(\d+) DTC_RC=(\d+)\r?$",
                boot1_out,
                re.M,
            )
            neg_ok = bool(
                m_neg
                and m_neg.group(1) != "0"
                and m_neg.group(2) == "0"
                and m_neg.group(3) == "1"
                and m_neg.group(4) == "0"
            )
            b1_po_rc, b1_po_note = poweroff_vm(proc1, timeout_s=120)
            active_proc = None
            if b1_po_rc != 0:
                raise RuntimeError(f"Boot #1 poweroff failed: {b1_po_note}")
            if not neg_ok:
                raise RuntimeError(
                    f"Boot #1 negative PixelBltOnly / FDT dtc check failed: {m_neg.group(0) if m_neg else boot1_out[-240:]}"
                )

        # ---------------------------------------------------------------------
        # Boot #2: autonomous boot with hint.vtgpu.0.disabled=1 and
        # fdt_overlays=atrium-simplefb.dtbo, plus --control socket for live
        # physical framebuffer readback of 0x80000000.
        # ---------------------------------------------------------------------
        for stale in (PPM_DUMP, CTRL_SOCK):
            if os.path.exists(stale):
                os.unlink(stale)

        with open(SERIAL_LOG, "wb") as logf:
            proc = subprocess.Popen(
                vm_cmd + ["--control", CTRL_SOCK],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
            )
            active_proc = proc
            reader = SerialReader(proc, logf)
            _, p = reader.wait_for(rb"login:", 240)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(ROOT_PROMPT_RX, 60, start_pos=p)

            # =================================================================
            # Check 3: guest_kldload_atrium_bootfb
            # =================================================================
            kld_cmd = (
                f"kldunload atrium_bootfb 2>/dev/null || true; "
                f"kldload {KMOD_DEST} > {RUN_DIR}/kldload.log 2>&1; kld_rc=$?; "
                f"cat {RUN_DIR}/kldload.log; "
                f"kldstat_ok=0; kldstat -m atrium_bootfb > {RUN_DIR}/kldstat.log 2>&1 && kldstat_ok=1; "
                f"cat {RUN_DIR}/kldstat.log; "
                f"cdev_ok=0; test -c /dev/atrium-bootfb0 && cdev_ok=1; "
                f"cdev_mode=0; [ \"$cdev_ok\" = 1 ] && cdev_mode=$(stat -f %Lp /dev/atrium-bootfb0); "
                f"ls -la /dev/atrium-bootfb0 2>&1 || true; "
                f"dmesg_fb=$(dmesg | grep -i 'atrium-bootfb' | tail -n 5 | tr '\\n' ';' || true); "
                f"dmesg_ok=0; printf '%s' \"$dmesg_fb\" | grep -q 'atrium-bootfb: simplefb 1280x720 32bpp' && dmesg_ok=1; "
                f"printf '\\nKLDLOAD RC=%s KLDSTAT=%s CDEV=%s MODE=%s DMESG=%s MSG=[%s]\\n' "
                f"\"$kld_rc\" \"$kldstat_ok\" \"$cdev_ok\" \"$cdev_mode\" \"$dmesg_ok\" \"$dmesg_fb\""
            )
            kld_out = send_cmd(proc, reader, kld_cmd, "KLDLOAD", 120)
            write_evidence("guest_kldload_atrium_bootfb.log", kld_out)
            m_kld = re.search(
                r"^KLDLOAD RC=(\d+) KLDSTAT=(\d+) CDEV=(\d+) MODE=(\d+) DMESG=(\d+) MSG=\[([^\]]*)\]\r?$",
                kld_out,
                re.M,
            )
            kld_ok = bool(
                neg_ok
                and m_kld
                and m_kld.group(1) == "0"
                and m_kld.group(2) == "1"
                and m_kld.group(3) == "1"
                and m_kld.group(4) == "660"
                and m_kld.group(5) == "1"
            )
            results["guest_kldload_atrium_bootfb"] = (
                0 if kld_ok else 1,
                (
                    f"boot1_neg_pixelblt=ENXIO dtbo=ok; {m_kld.group(0)}"
                    if m_kld
                    else f"atrium_bootfb kldload failed: {kld_out[-300:]}"
                ),
            )

            # =================================================================
            # Check 4: guest_probe_real_hw_bootfb_gpu_nvme_hda_hid
            # =================================================================
            probe_cmd = (
                f"kldload -n snd_hda nvme nda 2>/dev/null || true; "
                f"pkill -x conditord 2>/dev/null || true; rm -f {COND_SOCK}; "
                f"daemon -f -o {RUN_DIR}/conditord.log /usr/local/bin/conditord "
                f"--socket {COND_SOCK} --live-marker {MARKER} </dev/null; "
                f"i=0; while [ $i -lt 30 ] && [ ! -S {COND_SOCK} ]; do sleep 1; i=$((i+1)); done; "
                f"cd_ok=0; cd_mode=0; cd_grp=MISSING; "
                f"if [ -S {COND_SOCK} ]; then cd_ok=1; cd_mode=$(stat -f %Lp {COND_SOCK}); cd_grp=$(stat -f %Sg {COND_SOCK}); fi; "
                f"printf '\\nCONDITORD OK=%s MODE=%s GRP=%s\\n' \"$cd_ok\" \"$cd_mode\" \"$cd_grp\"; "
                f"if [ \"$cd_ok\" = 1 ]; then "
                f"  /usr/local/bin/atrium-install-tui --socket {COND_SOCK} --probe > {RUN_DIR}/probe.txt 2>&1; "
                f"  cat {RUN_DIR}/probe.txt; "
                f"  printf '\\n__PROBE_JSON_BEGIN__\\n'; "
                f"  /usr/local/bin/atrium-install-tui --socket {COND_SOCK} --probe --json; "
                f"  prc=$?; printf '\\n__PROBE_JSON_END__\\nPROBE_JSON_RC=%s\\n' \"$prc\"; "
                f"  /usr/local/bin/atrium-install-tui --socket {COND_SOCK} --list-disks > {RUN_DIR}/disks.txt 2>&1; "
                f"  cat {RUN_DIR}/disks.txt; "
                f"  printf '\\n__DISKS_JSON_BEGIN__\\n'; "
                f"  /usr/local/bin/atrium-install-tui --socket {COND_SOCK} --list-disks --json; "
                f"  drc=$?; printf '\\n__DISKS_JSON_END__\\nDISKS_JSON_RC=%s\\n' \"$drc\"; "
                f"fi; "
                f"printf '\\n__USBCONFIG_BEGIN__\\n'; usbconfig list 2>&1 || true; printf '__USBCONFIG_END__\\n'; "
                f"printf '\\n__PCICONF_BEGIN__\\n'; pciconf -lv 2>&1 || true; printf '__PCICONF_END__\\n'; "
                f"printf '\\n__DEVINFO_BEGIN__\\n'; devinfo 2>&1 || true; printf '__DEVINFO_END__\\n'; "
                f"printf '\\n__DMESG_HW_BEGIN__\\n'; dmesg | grep -E 'atrium-bootfb|virtio|vgapci|nda|nvme|hdac|pcm|xhci|ukbd|ums|uhid|usbhid|hidraw' || true; printf '__DMESG_HW_END__\\n'"
            )
            probe_out = send_cmd(proc, reader, probe_cmd, "PROBEHW", 120)
            write_evidence("guest_probe_real_hw.log", probe_out)

            hw_ok = False
            hw_note = "hardware probe assertions failed"
            try:
                m_cd = re.search(r"^CONDITORD OK=(\d+) MODE=(\d+) GRP=(\S+)\r?$", probe_out, re.M)
                m_prc = re.search(r"^PROBE_JSON_RC=(\d+)\r?$", probe_out, re.M)
                m_drc = re.search(r"^DISKS_JSON_RC=(\d+)\r?$", probe_out, re.M)
                if not (
                    m_cd
                    and m_cd.group(1) == "1"
                    and m_cd.group(2) == "660"
                    and m_cd.group(3) == "_installer"
                    and m_prc
                    and m_prc.group(1) == "0"
                    and m_drc
                    and m_drc.group(1) == "0"
                ):
                    raise ValueError(
                        f"conditord/tui probe command failed (cd={m_cd.group(0) if m_cd else None})"
                    )

                hw = extract_json_block(probe_out, "__PROBE_JSON_BEGIN__", "__PROBE_JSON_END__")
                dlist = extract_json_block(probe_out, "__DISKS_JSON_BEGIN__", "__DISKS_JSON_END__")

                # 4a. bootfb
                disp = hw.get("display", {})
                stride_bytes = int(disp.get("stride", 0))
                bootfb_ok = (
                    disp.get("bootfb_available") is True
                    and int(disp.get("width", 0)) == 1280
                    and int(disp.get("height", 0)) == 720
                    and int(disp.get("bpp", 0)) == 32
                    and stride_bytes >= 5120
                    and disp.get("source") in ("EfiFb", "SimpleFb")
                )

                # 4b. gpus: PCIe VirtIO GPU (1af4:1050) -> AtriumVirtioGpu (trial_eligible == true)
                gpus = hw.get("gpus", [])
                virtio_gpus = [
                    g
                    for g in gpus
                    if int(g.get("vendor_id", 0)) == 0x1AF4
                    and int(g.get("device_id", 0)) == 0x1050
                    and g.get("matched_driver") == "AtriumVirtioGpu"
                    and g.get("trial_eligible") is True
                ]

                # 4c. audio: PCI Intel HDA (hdac0 / pcm in probe JSON or devinfo/pciconf)
                audio_devs = hw.get("audio_devices", [])
                m_devinfo = re.search(r"__DEVINFO_BEGIN__\r?\n(.*?)\r?\n__DEVINFO_END__", probe_out, re.S)
                devinfo_txt = m_devinfo.group(1) if m_devinfo else ""
                m_pci = re.search(r"__PCICONF_BEGIN__\r?\n(.*?)\r?\n__PCICONF_END__", probe_out, re.S)
                pciconf_txt = m_pci.group(1) if m_pci else ""
                m_usb = re.search(r"__USBCONFIG_BEGIN__\r?\n(.*?)\r?\n__USBCONFIG_END__", probe_out, re.S)
                usb_txt = m_usb.group(1) if m_usb else ""
                m_dmesg = re.search(r"__DMESG_HW_BEGIN__\r?\n(.*?)\r?\n__DMESG_HW_END__", probe_out, re.S)
                dmesg_hw_txt = m_dmesg.group(1) if m_dmesg else ""

                has_pcm_json = any(
                    "pcm" in str(a.get("name", "")).lower()
                    or "hda" in str(a.get("driver", "")).lower()
                    or "hda" in str(a.get("description", "")).lower()
                    for a in audio_devs
                )
                has_hdac_devinfo = bool(
                    re.search(r"\bhdac\d+|\bpcm\d+", devinfo_txt)
                    or re.search(r"\bhdac\d+", pciconf_txt)
                )
                audio_ok = has_pcm_json or has_hdac_devinfo

                # 4d. disks: nda0 (~6 GiB) eligible (blocked_reason is None) while vtbd0 is live media
                nda0_ok = False
                vtbd0_live_ok = False
                for d in dlist.get("disks", []):
                    ident = d.get("identity", {})
                    dev = ident.get("dev_node", "")
                    sz_b = int(ident.get("size_bytes", 0))
                    reason = d.get("blocked_reason")
                    is_live_flag = d.get("is_live_media") is True
                    if dev == "nda0" and sz_b == NVME_SIZE_BYTES and reason is None:
                        nda0_ok = True
                    if dev == "vtbd0" and (
                        is_live_flag
                        or reason == "LiveMedia"
                        or (isinstance(reason, dict) and "ActiveMount" in reason)
                    ):
                        vtbd0_live_ok = True

                # 4e. usb/hid: xhci0 + USB HID devices in usbconfig / devinfo / dmesg
                has_xhci = bool(
                    re.search(r"\bxhci\d+", devinfo_txt)
                    or re.search(r"\bxhci\d+", dmesg_hw_txt)
                    or re.search(r"xHCI", usb_txt)
                )
                has_usb_hid = bool(
                    re.search(r"Keyboard|Tablet|Mouse|HID|ukbd|ums|uhid|usbhid|hidraw", usb_txt + "\n" + dmesg_hw_txt + "\n" + devinfo_txt, re.I)
                )
                usb_hid_ok = has_xhci and has_usb_hid

                if bootfb_ok and virtio_gpus and audio_ok and nda0_ok and vtbd0_live_ok and usb_hid_ok:
                    hw_ok = True
                    hw_note = (
                        f"bootfb={disp.get('source')} {disp.get('width')}x{disp.get('height')}x{disp.get('bpp')} stride={stride_bytes}, "
                        f"gpu=1af4:1050(AtriumVirtioGpu,trial=1), "
                        f"audio_pcm={len(audio_devs)}(hdac={has_hdac_devinfo}), "
                        f"nvme=nda0(6GiB,eligible), vtbd0=live, xhci+hid=ok"
                    )
                else:
                    hw_note = (
                        f"hw mismatch: bootfb={bootfb_ok}({disp}) virtio_gpu={len(virtio_gpus)}({gpus}) "
                        f"audio={audio_ok}(json={len(audio_devs)},hdac={has_hdac_devinfo}) "
                        f"nda0={nda0_ok} vtbd0_live={vtbd0_live_ok} usb_hid={usb_hid_ok}(xhci={has_xhci},hid={has_usb_hid})"
                    )
            except Exception as exc:
                hw_note = f"probe parse/assert error: {exc}"

            results["guest_probe_real_hw_bootfb_gpu_nvme_hda_hid"] = (
                0 if hw_ok else 1,
                hw_note,
            )

            # =================================================================
            # Check 5: guest_tactusd_enumerates_usb_hid
            # =================================================================
            tactus_cmd = (
                f"sysctl hw.usb.usbhid.enable=1 2>/dev/null || true; "
                f"kldload -n hidraw usbhid 2>/dev/null || true; "
                f"sleep 1; "
                f"hid_nodes=$(ls /dev/hidraw* /dev/ukbd* /dev/ums* 2>/dev/null | tr '\\n' ' ' || true); "
                f"hidraw_cnt=$(ls /dev/hidraw* 2>/dev/null | wc -l | tr -d ' '); "
                f"ukbd_ums_cnt=$(ls /dev/ukbd* /dev/ums* 2>/dev/null | wc -l | tr -d ' '); "
                f"/usr/local/bin/tactusd --list > {RUN_DIR}/tactus-list.log 2>&1 || true; "
                f"cat {RUN_DIR}/tactus-list.log; "
                f"pkill -x tactusd 2>/dev/null || true; rm -f {TACTUS_SOCK}; "
                f"env TACTUS_PEERS=any TACTUS_BLUETOOTH_SOCKET=off "
                f"daemon -f -o {RUN_DIR}/tactusd.log /usr/local/bin/tactusd --socket {TACTUS_SOCK} </dev/null; "
                f"i=0; while [ $i -lt 30 ] && [ ! -S {TACTUS_SOCK} ]; do sleep 0.5; i=$((i+1)); done; "
                f"sleep 2; "
                f"sock_ok=0; test -S {TACTUS_SOCK} && sock_ok=1; "
                f"alive=0; pgrep -x tactusd >/dev/null 2>&1 && alive=1; "
                f"serving=0; grep -q 'tactusd: serving' {RUN_DIR}/tactusd.log 2>/dev/null && serving=1; "
                f"panicked=0; grep -qiE 'panicked|tactusd: bind ' {RUN_DIR}/tactusd.log 2>/dev/null && panicked=1; "
                f"dev_cnt=$(grep -c '^tactusd: device ' {RUN_DIR}/tactusd.log 2>/dev/null || true); "
                f"list_cnt=$(grep -c '^/dev/hidraw' {RUN_DIR}/tactus-list.log 2>/dev/null || true); "
                f"cat {RUN_DIR}/tactusd.log 2>/dev/null || true; "
                f"printf '\\nTACTUS_CHK SOCK=%s ALIVE=%s SERVING=%s PANICKED=%s HIDRAW_CNT=%s UKBD_UMS_CNT=%s DEV_CNT=%s LIST_CNT=%s NODES=[%s]\\n' "
                f"\"$sock_ok\" \"$alive\" \"$serving\" \"$panicked\" \"$hidraw_cnt\" \"$ukbd_ums_cnt\" \"$dev_cnt\" \"$list_cnt\" \"$hid_nodes\""
            )
            tactus_out = send_cmd(proc, reader, tactus_cmd, "TACTUSD", 90)
            write_evidence("guest_tactusd_enumerates_usb_hid.log", tactus_out)
            m_tac = re.search(
                r"^TACTUS_CHK SOCK=(\d+) ALIVE=(\d+) SERVING=(\d+) PANICKED=(\d+) HIDRAW_CNT=(\d+) UKBD_UMS_CNT=(\d+) DEV_CNT=(\d+) LIST_CNT=(\d+) NODES=\[([^\]]*)\]\r?$",
                tactus_out,
                re.M,
            )
            tac_ok = False
            if m_tac:
                t_sock = m_tac.group(1) == "1"
                t_alive = m_tac.group(2) == "1"
                t_serving = m_tac.group(3) == "1"
                t_panicked = m_tac.group(4) == "0"
                t_hidraw = int(m_tac.group(5))
                t_ukbd_ums = int(m_tac.group(6))
                t_devs = int(m_tac.group(7))
                # If /dev/hidraw* nodes exist, tactusd must have enumerated >= 1 of them;
                # otherwise USB HID nodes (/dev/ukbd*/ums*) must exist and tactusd runs cleanly.
                enum_ok = (t_devs >= 1) if t_hidraw > 0 else (t_ukbd_ums > 0)
                tac_ok = bool(t_sock and t_alive and t_serving and t_panicked and enum_ok)
            results["guest_tactusd_enumerates_usb_hid"] = (
                0 if tac_ok else 1,
                m_tac.group(0) if m_tac else f"tactusd check failed: {tactus_out[-240:]}",
            )

            # =================================================================
            # Check 6: guest_frescod_real_bootfb_scanout
            # =================================================================
            FRESCO_SOCK = f"{RUN_DIR}/fresco.sock"
            FRESCO_WM_SOCK = f"{RUN_DIR}/wm.sock"
            FRESCO_INJ_SOCK = f"{RUN_DIR}/inject.sock"
            fresco_cmd = (
                f"pkill -x atrium-install 2>/dev/null || true; "
                f"pkill -x frescod 2>/dev/null || true; "
                f"rm -f {FRESCO_SOCK} {FRESCO_WM_SOCK} {FRESCO_INJ_SOCK}; "
                f"env FRESCOD_SCANOUT=bootfb FRESCOD_SPLIT=0 "
                f"FRESCOD_SOCK={FRESCO_SOCK} FRESCOD_WM_SOCK={FRESCO_WM_SOCK} "
                f"FRESCOD_INPUT_SOCK={FRESCO_INJ_SOCK} FRESCOD_TACTUS_SOCKET={TACTUS_SOCK} "
                f"ATRIUM_BUNDLES_DIR=/usr/local/share/atrium/bundles "
                f"FRESCOD_BUNDLES=/usr/local/share/atrium/bundles/atrium-core:/usr/local/share/atrium/bundles/atrium-text "
                f"ATRIUM_FONT_PATH=/usr/share/fonts/atrium/ibm-plex:/usr/share/fonts/atrium/phosphor "
                f"daemon -f -o {RUN_DIR}/frescod.log /usr/local/bin/frescod </dev/null; "
                f"i=0; while [ $i -lt 45 ] && {{ [ ! -S {FRESCO_SOCK} ] || ! grep -q 'frescod-bootfb: /dev/atrium-bootfb0' {RUN_DIR}/frescod.log 2>/dev/null; }}; do "
                f"  sleep 1; i=$((i+1)); "
                f"done; "
                f"fsock_ok=0; test -S {FRESCO_SOCK} && fsock_ok=1; "
                f"bootfb_line=$(grep 'frescod-bootfb: /dev/atrium-bootfb0' {RUN_DIR}/frescod.log 2>/dev/null | head -n 1 || true); "
                f"bootfb_log_ok=0; [ -n \"$bootfb_line\" ] && bootfb_log_ok=1; "
                f"app_alive=0; app_panic=0; app_conn_err=0; "
                f"if [ \"$fsock_ok\" = 1 ] && [ \"$bootfb_log_ok\" = 1 ]; then "
                f"  env HOME={RUN_DIR} CONDITORD_SOCKET={COND_SOCK} "
                f"  FRESCO_SOCKET={FRESCO_SOCK} FRESCOD_SOCK={FRESCO_SOCK} FRESCOD_WM_SOCK={FRESCO_WM_SOCK} "
                f"  ATRIUM_FONT_PATH=/usr/share/fonts/atrium/ibm-plex:/usr/share/fonts/atrium/phosphor "
                f"  daemon -f -o {RUN_DIR}/atrium-install.log /usr/local/bin/atrium-install --socket {COND_SOCK} --step 2 </dev/null; "
                f"  sleep 7; "
                f"  pgrep -x atrium-install >/dev/null 2>&1 && app_alive=1; "
                f"  grep -qiE 'panicked|frescod error' {RUN_DIR}/atrium-install.log 2>/dev/null && app_panic=1; "
                f"  grep -qi 'failed to connect' {RUN_DIR}/atrium-install.log 2>/dev/null && app_conn_err=1; "
                f"fi; "
                f"f_alive=0; pgrep -x frescod >/dev/null 2>&1 && f_alive=1; "
                f"f_panic=0; grep -qi 'panicked' {RUN_DIR}/frescod.log 2>/dev/null && f_panic=1; "
                f"printf '\\n__FRESCOD_LOG__\\n'; cat {RUN_DIR}/frescod.log 2>/dev/null || true; "
                f"printf '\\n__ATRIUM_INSTALL_LOG__\\n'; cat {RUN_DIR}/atrium-install.log 2>/dev/null || true; "
                f"printf '\\nBOOTFB_SCANOUT FSOCK=%s FALIVE=%s FPANIC=%s BLOG=%s AALIVE=%s APANIC=%s ACONNERR=%s LINE=[%s]\\n' "
                f"\"$fsock_ok\" \"$f_alive\" \"$f_panic\" \"$bootfb_log_ok\" \"$app_alive\" \"$app_panic\" \"$app_conn_err\" \"$bootfb_line\""
            )
            fresco_out = send_cmd(proc, reader, fresco_cmd, "BOOTFBSCO", 150)
            write_evidence("guest_frescod_real_bootfb_scanout.log", fresco_out)
            m_fb = re.search(
                r"^BOOTFB_SCANOUT FSOCK=(\d+) FALIVE=(\d+) FPANIC=(\d+) BLOG=(\d+) AALIVE=(\d+) APANIC=(\d+) ACONNERR=(\d+) LINE=\[([^\]]*)\]\r?$",
                fresco_out,
                re.M,
            )
            fresco_ok = bool(
                m_fb
                and m_fb.group(1) == "1"
                and m_fb.group(2) == "1"
                and m_fb.group(3) == "0"
                and m_fb.group(4) == "1"
                and m_fb.group(5) == "1"
                and m_fb.group(6) == "0"
                and m_fb.group(7) == "0"
                and "1280x720" in m_fb.group(8)
                and "32bpp" in m_fb.group(8)
            )
            results["guest_frescod_real_bootfb_scanout"] = (
                0 if fresco_ok else 1,
                m_fb.group(0) if m_fb else f"frescod BootFb scanout failed: {fresco_out[-300:]}",
            )

            # =================================================================
            # Check 7: guest_verify_bootfb_gpu_dump_and_hw_png
            # =================================================================
            dump_ok = False
            dump_note = "BootFb/GOP scanout verification failed"
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                if os.path.exists(PPM_DUMP) and os.path.getsize(PPM_DUMP) > 32:
                    break
                time.sleep(0.5)
            try:
                if not os.path.exists(PPM_DUMP):
                    raise FileNotFoundError(f"missing {PPM_DUMP}")
                with open(PPM_DUMP, "rb") as pf:
                    ppm_bytes = pf.read()
                w, h, maxval, rgb_bytes = parse_ppm_p6(ppm_bytes)
                if (w, h, maxval) != (BOOTFB_WIDTH, BOOTFB_HEIGHT, 255):
                    raise ValueError(f"expected 1280x720 maxval=255, got {w}x{h} maxval={maxval}")
                png_bytes = write_png_rgb_stdlib(PNG_OUT, w, h, rgb_bytes)
                n_colors, nonzero_px, mean_luma = measure_rgb24_metrics(w, h, rgb_bytes)
                ppm_sha = hashlib.sha256(ppm_bytes).hexdigest()
                png_sha = hashlib.sha256(png_bytes).hexdigest()

                # Direct readback of physical framebuffer RAM (0x80000000) written live
                # by `frescod` via /dev/atrium-bootfb0 mmap (`VM_MEMATTR_WRITE_COMBINING`).
                raw_fb = read_guest_phys_via_control(CTRL_SOCK, BOOTFB_PHYS_ADDR, BOOTFB_FB_BYTES)
                fb_rgb = xrgb8888_to_rgb24(raw_fb, BOOTFB_WIDTH, BOOTFB_HEIGHT)
                fb_png_bytes = write_png_rgb_stdlib(BOOTFB_PNG_OUT, BOOTFB_WIDTH, BOOTFB_HEIGHT, fb_rgb)
                fb_colors, fb_nonzero, fb_luma = measure_rgb24_metrics(
                    BOOTFB_WIDTH, BOOTFB_HEIGHT, fb_rgb
                )
                fb_png_sha = hashlib.sha256(fb_png_bytes).hexdigest()

                if n_colors >= 2 and nonzero_px > 0 and fb_colors >= 16 and fb_nonzero > 10000:
                    dump_ok = True
                    dump_note = (
                        f"gop_ppm->{os.path.basename(PNG_OUT)}({len(png_bytes)}B,colors={n_colors},luma={mean_luma:.1f}); "
                        f"bootfb_ram->{os.path.basename(BOOTFB_PNG_OUT)}({len(fb_png_bytes)}B,colors={fb_colors},nonzero={fb_nonzero}/{w*h},luma={fb_luma:.1f},sha={fb_png_sha[:12]})"
                    )
                else:
                    dump_note = (
                        f"insufficient rendered pixels: gop(colors={n_colors},nonzero={nonzero_px}) "
                        f"bootfb(colors={fb_colors},nonzero={fb_nonzero},luma={fb_luma:.1f})"
                    )
                write_evidence(
                    "guest_verify_bootfb_gpu_dump_and_hw_png.log",
                    f"gop_ppm={PPM_DUMP} ({len(ppm_bytes)} B, sha256={ppm_sha})\n"
                    f"gop_png={PNG_OUT} ({len(png_bytes)} B, sha256={png_sha})\n"
                    f"gop_width={w} gop_height={h} gop_colors={n_colors} gop_nonzero={nonzero_px}/{w*h} gop_luma={mean_luma:.3f}\n"
                    f"bootfb_phys=0x{BOOTFB_PHYS_ADDR:08x} bytes={len(raw_fb)}\n"
                    f"bootfb_png={BOOTFB_PNG_OUT} ({len(fb_png_bytes)} B, sha256={fb_png_sha})\n"
                    f"bootfb_colors={fb_colors} bootfb_nonzero={fb_nonzero}/{w*h} bootfb_luma={fb_luma:.3f}\n",
                )
            except Exception as exc:
                dump_note = f"PPM/BootFb PNG verification failed: {exc}"
                write_evidence("guest_verify_bootfb_gpu_dump_and_hw_png.log", dump_note + "\n")
            results["guest_verify_bootfb_gpu_dump_and_hw_png"] = (0 if dump_ok else 1, dump_note)

            # =================================================================
            # Check 8: guest_kldunload_atrium_bootfb
            # =================================================================
            unload_cmd = (
                f"pkill -TERM -x atrium-install 2>/dev/null || true; "
                f"pkill -TERM -x frescod 2>/dev/null || true; "
                f"pkill -TERM -x tactusd 2>/dev/null || true; "
                f"pkill -TERM -x conditord 2>/dev/null || true; "
                f"i=0; while [ $i -lt 20 ]; do "
                f"  if ! pgrep -x atrium-install >/dev/null 2>&1 && "
                f"     ! pgrep -x frescod >/dev/null 2>&1 && "
                f"     ! pgrep -x tactusd >/dev/null 2>&1 && "
                f"     ! pgrep -x conditord >/dev/null 2>&1; then break; fi; "
                f"  sleep 0.25; i=$((i+1)); "
                f"done; "
                f"pkill -KILL -x 'atrium-install|frescod|tactusd|conditord' 2>/dev/null || true; "
                f"kldunload atrium_bootfb > {RUN_DIR}/kldunload.log 2>&1; u_rc=$?; "
                f"cat {RUN_DIR}/kldunload.log; "
                f"still_loaded=0; kldstat -q -m atrium_bootfb 2>/dev/null && still_loaded=1; "
                f"cdev_gone=0; test ! -e /dev/atrium-bootfb0 && cdev_gone=1; "
                f"printf '\\nKLDUNLOAD RC=%s STILL_LOADED=%s CDEV_GONE=%s\\n' "
                f"\"$u_rc\" \"$still_loaded\" \"$cdev_gone\""
            )
            unload_out = send_cmd(proc, reader, unload_cmd, "KLDUNLOAD", 60)
            write_evidence("guest_kldunload_atrium_bootfb.log", unload_out)
            m_un = re.search(
                r"^KLDUNLOAD RC=(\d+) STILL_LOADED=(\d+) CDEV_GONE=(\d+)\r?$",
                unload_out,
                re.M,
            )
            unload_ok = bool(
                m_un
                and m_un.group(1) == "0"
                and m_un.group(2) == "0"
                and m_un.group(3) == "1"
            )
            results["guest_kldunload_atrium_bootfb"] = (
                0 if unload_ok else 1,
                m_un.group(0) if m_un else f"kldunload atrium_bootfb failed: {unload_out[-240:]}",
            )

            # =================================================================
            # Check 9: guest_poweroff
            # =================================================================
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
            NVME_RAW_NAME,
        ],
        check=False,
    )
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    if os.path.exists(CTRL_SOCK):
        os.unlink(CTRL_SOCK)
    if lock_fd is not None:
        fcntl.flock(lock_fd, fcntl.LOCK_UN)
        os.close(lock_fd)

cleanup_ok = 0 if (
    not os.path.exists(RUN_RAW)
    and not os.path.exists(NVME_RAW)
    and not os.path.exists(STAGE_TAR)
) else 1

with open(RESULTS_FILE, "w") as rf:
    for name in EXPECTED_CHECKS:
        rc, summary = results.get(name, (1, "missing check result"))
        safe_summary = re.sub(r"[\t\r\n]+", " ", str(summary)).strip()
        rf.write(f"{name}\t{rc}\t{safe_summary}\n")
    rf.write(
        f"__cleanup__\t{cleanup_ok}\tall disposable .raw disks (root, nvme) & stage tar removed\n"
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
