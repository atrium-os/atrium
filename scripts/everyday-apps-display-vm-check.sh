#!/bin/sh
# everyday-apps-display-vm-check.sh: the everyday apps on a real frescod
# (docs/spec/image-viewer.md §6 and §8, and each app's spec) in a disposable
# Vaahana guest. frescod runs headless and writes its screen as PNG; each
# app runs unjailed as root, alone on the screen, and is checked for:
#   - a window drawn (a PNG of at least 8 colours whose body is not the
#     window tone, deep teal; kept as evidence for a person to look at)
#   - still running after it drew, with no panic in its log
# The services an app talks to are not in this guest unless named below,
# so most windows show their "not available" state; that is what is
# checked, and the pictures are the evidence for layout and chrome.
#
#   image       a 4000x3000 PNG (12 MP) and a 1600x1200 PNG through the
#               local image decoder (ATRIUM_WORKERS=local); tile seams (L6)
#               are looked at in the picture
#   calc        "12*(3+4)=" typed
#   edit        a text file given on the command line
#   screenshot, monitor, passwords, notes, clock, archive, contacts
#   backup      Settings' Backup page (palette "backup") against horreumd
#               and its stand-ins for portcullisd/dispensatord/Sigillum (no
#               kernel device: one disk, Personal and Work listed)
#   restore     Files in a Documents place, its palette's "Restore from
#               Backup…" sheet, against the same horreumd
# and the command-line halves: calc, atrium-edit --info, atrium-image
# --info, notes list, clock alarms.
#
# Usage, with the coordinator's OK to boot (AGENTS.md):
#   ARCH=amd64 BASE_RAW=~/atrium-vm-amd64/vm.raw USER_SYSROOT=~/atrium-vm-amd64/sysroot \
#       sh scripts/everyday-apps-display-vm-check.sh [--skip-build]
#   sh scripts/everyday-apps-display-vm-check.sh     # arm64 HVF on Apple Silicon
# The guest boots its own kernel (nothing here needs this tree's kmods).
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
. "$ROOT/scripts/lib/vaahana-env.sh"

SKIP_BUILD=0
for a in "$@"; do
    case "$a" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help) sed -n '2,33p' "$0"; exit 0 ;;
        *) echo "unknown argument: $a" >&2; exit 2 ;;
    esac
done

HOST_OS="$(uname -s)"
HOST_ARCH="$(uname -m)"
case "${ARCH:-$HOST_ARCH}" in
    arm64|aarch64) ARCH=aarch64 ;;
    amd64|x86_64)  ARCH=amd64 ;;
    *) echo "everyday-apps-display-vm-check: ARCH must be aarch64 or amd64" >&2; exit 2 ;;
esac
VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}"
if [ "$ARCH" = aarch64 ]; then
    VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi.fd)}"
    BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
    USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot}"
    RUST_TRIPLE=aarch64-unknown-freebsd
else
    VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi-x86.fd)}"
    BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-amd64/base.raw}"
    USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot-amd64}"
    RUST_TRIPLE=x86_64-unknown-freebsd
fi
if [ "$HOST_OS" = Darwin ]; then
    VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
else
    VAAHANA_LOCK="${VAAHANA_LOCK:-/tmp/vaahana-heavy.lock}"
fi
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/everyday-apps-display-$ARCH}"

# The apps' windows, by name: the evidence PNG is <name>.png.
APPS="image calc edit screenshot monitor passwords notes clock archive contacts backup restore"
# host + stage + 12 windows + 5 commands + poweroff
gate_begin everyday-apps-display-vm-check 20

if [ "$ARCH" = aarch64 ]; then
    [ "$HOST_OS" = Darwin ] && [ "$HOST_ARCH" = arm64 ] || gate_abort "arm64 guests need Apple Silicon macOS (HVF)"
elif [ "$HOST_OS" = Linux ]; then
    [ -r /dev/kvm ] && [ -w /dev/kvm ] || gate_abort "/dev/kvm not usable by this user"
fi
[ -x "$VAAHANA_BIN" ] || gate_abort "vaahana missing: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "uefi missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -d "$USER_SYSROOT/usr/lib" ] || gate_abort "USER_SYSROOT missing: $USER_SYSROOT"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR/work"
WORK="$EVIDENCE_DIR/work"

# Cross-builds on the host (never in the guest): crate dir, then its bins
# (and examples, as example:NAME).
S="$USER_SYSROOT"
XRUST="-C link-arg=--sysroot=$S -C link-arg=-L$S/lib -C link-arg=-L$S/usr/lib -C link-arg=--dynamic-linker=/libexec/ld-elf.so.1 -C link-arg=$S/usr/lib/Scrt1.o -C link-arg=$S/usr/lib/crti.o -C link-arg=$S/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$S/usr/lib/crtendS.o -C link-arg=$S/usr/lib/crtn.o"
BUILDS="frescod:frescod
atrium-image:atrium-image
atrium-image-decode:atrium-image-decode
atrium-calc:atrium-calc,calc
atrium-edit:atrium-edit
atrium-screenshot:atrium-screenshot
atrium-monitor:atrium-monitor
arca/arca-passwords:arca-passwords
atrium-notes:atrium-notes,notes
atrium-clock:atrium-clock,clock
atrium-archive:atrium-archive
atrium-contacts:atrium-contacts
curia:curia
scrinium:scrinium
horreum:horreumd,example:horreum-stand-in"
echo "$BUILDS" | while IFS=: read -r dir bins; do
    args=""
    for b in $(echo "$bins" | tr ',' ' '); do
        case "$b" in example:*) args="$args --example ${b#example:}" ;; *) args="$args --bin $b" ;; esac
    done
    if [ "$SKIP_BUILD" -eq 0 ]; then
        (cd "$ROOT/$dir" && RUSTFLAGS="$XRUST" cargo build -q --release --target "$RUST_TRIPLE" $args) \
            || { echo "BUILD_FAILED $dir" > "$WORK/build.failed"; exit 1; }
    fi
    for b in $(echo "$bins" | tr ',' ' '); do
        case "$b" in
            example:*) src="$ROOT/$dir/target/$RUST_TRIPLE/release/examples/${b#example:}" ;;
            *) src="$ROOT/$dir/target/$RUST_TRIPLE/release/$b" ;;
        esac
        cp "$src" "$WORK/" || { echo "MISSING $src" > "$WORK/build.failed"; exit 1; }
    done
done
[ -f "$WORK/build.failed" ] && gate_abort "$(cat "$WORK/build.failed")"
ok "host prerequisites + cross-built frescod, 11 apps, the image decoder and horreumd"

RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$WORK" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$RESULTS_FILE" "$ARCH" "$HOST_OS" "$APPS" <<'PY'
import base64
import fcntl
import os
import re
import struct
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import zlib
from pathlib import Path

ROOT = Path(sys.argv[1])
VAAHANA, UEFI = sys.argv[2], sys.argv[3]
BASE_RAW = Path(sys.argv[4])
WORK = Path(sys.argv[5])
LOCK_PATH = sys.argv[6]
EVIDENCE_DIR = Path(sys.argv[7])
RESULTS_FILE = Path(sys.argv[8])
ARCH, HOST_OS = sys.argv[9], sys.argv[10]
APPS = sys.argv[11].split()

VM_DIR = BASE_RAW.parent
PREP_RAW = VM_DIR / f"apps-display-{os.getpid()}.raw"
STAGE_TAR = Path(tempfile.gettempdir()) / f"apps-display-stage-{os.getpid()}.tar"
OUT_RAW = Path(tempfile.gettempdir()) / f"apps-display-out-{os.getpid()}.raw"
rows = []

def add_row(name, rc, summary):
    rows.append((name, rc, summary))

def png(w, h, pixel):
    """An RGB PNG whose pixel (x, y) is pixel(x, y), written row by row."""
    raw = bytearray()
    for y in range(h):
        raw.append(0)
        raw.extend(pixel(y))
    def chunk(t, d):
        c = struct.pack(">I", len(d)) + t + d
        return c + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)) + \
        chunk(b"IDAT", zlib.compress(bytes(raw), 6)) + chunk(b"IEND", b"")

def gradient(w, h):
    # Colour bands and a grid every 256 px, so a seam at a 1024 px tile
    # edge shows as a broken line.
    def row(y):
        r = bytearray(w * 3)
        for x in range(w):
            if x % 256 == 0 or y % 256 == 0:
                r[3 * x:3 * x + 3] = b"\x10\x10\x10"
            else:
                r[3 * x] = (x * 255 // w) & 255
                r[3 * x + 1] = (y * 255 // h) & 255
                r[3 * x + 2] = ((x + y) // 16) & 255
        return r
    return png(w, h, row)

# Semantic::LIGHT bg_window (pergola palette deep_teal #0A808C).
WINDOW_TONE = bytes((0x0A, 0x80, 0x8C))
TEAL_MAX = 25


def unfilter(raw, w, h, bpp):
    """The PNG's rows with each row's filter undone (PNG spec §9)."""
    stride = w * bpp
    rows, prev = [], bytearray(stride)
    for y in range(h):
        o = y * (stride + 1)
        f, cur = raw[o], bytearray(raw[o + 1:o + 1 + stride])
        for i in range(stride):
            a = cur[i - bpp] if i >= bpp else 0
            b, c = prev[i], (prev[i - bpp] if i >= bpp else 0)
            if f == 1:
                cur[i] = (cur[i] + a) & 255
            elif f == 2:
                cur[i] = (cur[i] + b) & 255
            elif f == 3:
                cur[i] = (cur[i] + (a + b) // 2) & 255
            elif f == 4:
                pa, pb, pc = abs(b - c), abs(a - c), abs(a + b - 2 * c)
                cur[i] = (cur[i] + (a if pa <= pb and pa <= pc else b if pb <= pc else c)) & 255
        rows.append(cur)
        prev = cur
    return rows


def pixels_ok(data):
    if len(data) < 33 or data[:8] != b"\x89PNG\r\n\x1a\n":
        return False, "not a PNG"
    w, h = struct.unpack(">II", data[16:24])
    depth, ctype = data[24], data[25]
    idat, pos = bytearray(), 8
    while pos + 12 <= len(data):
        n = struct.unpack(">I", data[pos:pos + 4])[0]
        t = data[pos + 4:pos + 8]
        if t == b"IDAT":
            idat.extend(data[pos + 8:pos + 8 + n])
        elif t == b"IEND":
            break
        pos += 12 + n
    try:
        raw = zlib.decompress(bytes(idat))
    except zlib.error as e:
        return False, f"bad IDAT: {e}"
    bpp = {2: 3, 6: 4, 0: 1, 4: 2}.get(ctype, 4)
    stride = 1 + w * bpp
    if depth != 8 or len(raw) < stride * h:
        return False, f"{w}x{h} depth {depth}: short"
    rows = unfilter(raw, w, h, bpp)
    grid = {}
    for y in range(0, h, max(1, h // 64)):
        r = rows[y]
        for x in range(0, w, max(1, w // 64)):
            grid[(x, y)] = bytes(r[x * bpp:x * bpp + 3])
    seen = set(grid.values())
    # The desktop around a window is the same tone, so measure only inside
    # the box of everything that isn't it: the window's header and status
    # bar bound it even when its body is the window tone.
    drawn = [p for p, px in grid.items() if px != WINDOW_TONE]
    if not drawn:
        return False, f"{w}x{h}, nothing but the window tone"
    x0, x1 = min(p[0] for p in drawn), max(p[0] for p in drawn)
    y0, y1 = min(p[1] for p in drawn), max(p[1] for p in drawn)
    inside = [px for (x, y), px in grid.items() if x0 <= x <= x1 and y0 <= y <= y1]
    share = sum(px == WINDOW_TONE for px in inside) * 100 // max(len(inside), 1)
    # A window is drawn (8 or more colours: a plain empty state has about
    # 12), and its body is a content area, not the window tone: deep teal
    # on light, which is never more than the margins.
    fine = len(seen) >= 8 and share <= TEAL_MAX
    return fine, f"{w}x{h}, {len(seen)} colours, {share}% window tone inside {x1 - x0}x{y1 - y0}"

class SerialReader:
    def __init__(self, proc, logf):
        self.proc, self.logf = proc, logf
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

def send_cmd(proc, reader, cmd, marker, timeout_s=240):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i + 16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

with tarfile.open(STAGE_TAR, "w") as tf:
    for f in sorted(WORK.iterdir()):
        tf.add(f, arcname=f"bin/{f.name}")
    for sub in ("ibm-plex", "phosphor"):
        d = ROOT / "fonts" / sub
        if d.is_dir():
            for f in sorted(d.glob("*.ttf")):
                tf.add(f, arcname=f"fonts/{f.name}")
    for name, data in (("big.png", gradient(4000, 3000)), ("small.png", gradient(1600, 1200))):
        ti = tarfile.TarInfo(f"fixtures/{name}")
        ti.size = len(data)
        import io
        tf.addfile(ti, io.BytesIO(data))
    text = "Notes for the display run.\nSecond line, with words.\n".encode()
    ti = tarfile.TarInfo("fixtures/notes.txt")
    ti.size = len(text)
    tf.addfile(ti, __import__("io").BytesIO(text))
pad = (4096 - STAGE_TAR.stat().st_size % 4096) % 4096
with open(STAGE_TAR, "ab") as f:
    f.write(b"\0" * pad)
with open(OUT_RAW, "wb") as f:
    f.truncate(64 << 20)

GUEST_SH = r"""set -u
G=/root/apps-display
rm -rf $G && mkdir -m 0700 -p $G/run $G/out
tar xf /dev/vtbd1 -C $G || { echo STAGE_FAIL; exit 1; }
chmod 755 $G/bin/*
mkdir -p /usr/local/share/fonts/ibm-plex && cp $G/fonts/*.ttf /usr/local/share/fonts/ibm-plex/ 2>/dev/null
B=$G/bin; R=$G/run; O=$G/out
PATH="$B:$PATH"
: > $O/results
rep() { printf 'RESULT|%s|%s|%s|END\n' "$1" "$2" "$(printf '%s' "$3" | tr -d '|\r\n' | cut -c1-300)" >> $O/results; }
inject() { printf '%b' "$1" | nc -w 3 -N -U $R/inject.sock >/dev/null 2>&1; }
# Letters, digits and a few signs as HID usages (modifier 2 = left Shift).
typed() {
    s="$1"; out=""
    while [ -n "$s" ]; do
        c="${s%"${s#?}"}"; s="${s#?}"
        case "$c" in
            [a-z]) u=$(( $(printf '%d' "'$c") - 97 + 4 )); m=0 ;;
            [1-9]) u=$(( $(printf '%d' "'$c") - 49 + 30 )); m=0 ;;
            0) u=39; m=0 ;;
            ' ') u=44; m=0 ;;
            '=') u=46; m=0 ;;
            '+') u=46; m=2 ;;
            '*') u=37; m=2 ;;
            '(') u=38; m=2 ;;
            ')') u=39; m=2 ;;
            *) continue ;;
        esac
        out="${out}KEY $u 1 $m\nKEY $u 0 $m\n"
    done
    inject "$out"
}
palette() { inject 'MOVE 640 360\nBTN 1 1\nBTN 1 0\n'; sleep 1; inject 'KEY 19 1 3\nKEY 19 0 3\n'; sleep 1; typed "$1"; sleep 1; inject 'KEY 40 1\nKEY 40 0\n'; }

env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG=$R/screen FRESCOD_HEADLESS_EVERY_FRAME=1 \
    FRESCOD_SOCK=$R/fresco.sock FRESCOD_WM_SOCK=$R/wm.sock FRESCOD_INPUT_SOCK=$R/inject.sock \
    daemon -f -o $O/frescod.log $B/frescod </dev/null
i=0; while [ $i -lt 60 ] && [ ! -S $R/fresco.sock ]; do sleep 1; i=$((i+1)); done
export FRESCO_SOCKET=$R/fresco.sock HOME=$R ATRIUM_WORKERS=local ATRIUM_DECODER_IMAGE=$B/atrium-image-decode

# horreumd and its stand-ins (no kernel device): one disk, two personas.
H=/var/db/appsdisp
rm -rf $H && mkdir -m 755 $H
horreum-stand-in setup $H root > $O/hk-setup.log 2>&1
echo no > $H/sheet
horreum-stand-in serve $H root 0 deadbeef0102030405060708090a0b0c 101 cafebabe0102030405060708090a0b0c "3=Documents" "4=.atrium/apps" > $O/hk-serve.log 2>&1 &
sleep 1
HORREUM_SOCKET=$H/horreum.sock HORREUM_REGISTRY=$H/registry HORREUM_PORTCULLIS=$H/portcullis.sock \
    HORREUM_MEDIA=$H/media.sock HORREUM_SIGILLUM=$H/sigillum.sock HORREUM_POLICY=$H/etc/policy.toml HORREUM_APPS=$H/apps \
    daemon -f -o $O/horreumd.log $B/horreumd </dev/null
i=0; while [ $i -lt 20 ] && [ ! -S $H/horreum.sock ]; do sleep 1; i=$((i+1)); done
mkdir -p $R/home/Documents $R/home/Pictures $R/notes-data $R/clock-data && cp $G/fixtures/notes.txt $R/home/Documents/

# One app on the screen: start it, act on it, keep its last frame.
# window NAME PROC ACT CMD...
window() {
    name=$1; proc=$2; act=$3; shift 3
    rm -f $R/screen*.png
    "$@" > $O/$name.log 2>&1 &
    pid=$!
    i=0; while [ $i -lt 40 ]; do [ -n "$(ls $R/screen*.png 2>/dev/null)" ] && break; sleep 1; i=$((i+1)); done
    sleep 3
    [ -n "$act" ] && { eval "$act"; sleep 4; }
    shot=$(ls -t $R/screen*.png 2>/dev/null | head -1)
    [ -n "$shot" ] && cp "$shot" $O/$name.png
    alive=0; kill -0 $pid 2>/dev/null && alive=1
    panic=0; grep -qi panicked $O/$name.log && panic=1
    rep "win_$name" $([ $alive = 1 ] && [ $panic = 0 ] && [ -s $O/$name.png ] && echo 0 || echo 1) \
        "alive=$alive panic=$panic shot=$([ -s $O/$name.png ] && echo yes || echo no) log: $(tail -2 $O/$name.log | tr '\n' ' ')"
    kill $pid 2>/dev/null; sleep 1; kill -9 $pid 2>/dev/null; pkill -x "$proc" 2>/dev/null
    sleep 1
}

window image atrium-image "" atrium-image $G/fixtures/big.png $G/fixtures/small.png
window calc atrium-calc 'typed "12*(3+4)="' atrium-calc
window edit atrium-edit "" atrium-edit $R/home/Documents/notes.txt
window screenshot atrium-screenshot "" atrium-screenshot
window monitor atrium-monitor "" atrium-monitor
window passwords arca-passwords "" arca-passwords
window notes atrium-notes "" env HOME=$R/notes-data ATRIUM_APP_DATA=plain atrium-notes
window clock atrium-clock "" env HOME=$R/clock-data ATRIUM_APP_DATA=plain TZ=Asia/Kolkata atrium-clock
window archive atrium-archive "" atrium-archive
window contacts atrium-contacts "" atrium-contacts
window backup curia 'palette backup' env CURIA_HORREUM_SOCK=$H/horreum.sock CURIA_MEDIA_SOCK=$H/media.sock curia
window restore scrinium 'palette restore' env SCRINIUM_HOME=$R/home SCRINIUM_OPEN=home:documents SCRINIUM_HORREUM_SOCK=$H/horreum.sock SCRINIUM_TRACE=1 scrinium

# The command-line halves.
C=$(calc '12*(3+4)' 2>&1)
rep cli_calc $([ "$C" = 84 ] && echo 0 || echo 1) "calc 12*(3+4) = $C"
E=$(atrium-edit --info $R/home/Documents/notes.txt 2>&1)
rep cli_edit_info $(echo "$E" | grep -q '2 lines' && echo 0 || echo 1) "$E"
I=$(atrium-image --info $G/fixtures/big.png 2>&1)
rep cli_image_info $(echo "$I" | grep -q '4000' && echo 0 || echo 1) "$I"
N=$(env HOME=$R/notes-data notes list 2>&1); NR=$?
rep cli_notes $([ $NR -eq 0 ] && ! echo "$N" | grep -qi panicked && echo 0 || echo 1) "notes list: $N"
K=$(env HOME=$R/clock-data clock alarms 2>&1); KR=$?
rep cli_clock $([ $KR -eq 0 ] && ! echo "$K" | grep -qi panicked && echo 0 || echo 1) "clock alarms: $K"

pkill -x horreumd; pkill -f horreum-stand-in; pkill -x frescod
cp $O/results $O/results.txt
tar cf /dev/vtbd2 -C $O . && echo OUT_OK
cat $O/results
"""

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
try:
    clone = ["cp", "-c"] if HOST_OS == "Darwin" else ["cp", "--reflink=auto", "--sparse=always"]
    subprocess.run(clone + [str(BASE_RAW), str(PREP_RAW)], check=True)
    if ARCH == "aarch64":
        vmm = [VAAHANA, "run", "--kernel", UEFI, "--mem", "4G", "--smp", "4",
               "--disk", str(PREP_RAW), "--disk", str(STAGE_TAR), "--disk", str(OUT_RAW)]
    else:
        vmm = [VAAHANA, "x86-sys"] + (["--accel", "auto"] if HOST_OS == "Linux" else [])
        vmm += ["--firmware", UEFI, "--pci", "--mem", "4G", "--smp", "4",
                "--disk", str(PREP_RAW), "--disk", f"{STAGE_TAR},ro", "--disk", str(OUT_RAW)]
    with open(EVIDENCE_DIR / "guest-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p0)
        b64 = base64.b64encode(GUEST_SH.encode()).decode()
        out = send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/apps_display.sh && sh /var/tmp/apps_display.sh", "ENDAD", 1500)
        (EVIDENCE_DIR / "guest-test.out").write_text(out)
        add_row("stage", 1 if "STAGE_FAIL" in out else 0, "binaries, fonts and fixtures staged")
        proc.stdin.write(b"poweroff\r")
        proc.stdin.flush()
        proc.wait(timeout=120)
        poweroff = proc.returncode
    # The guest's evidence, from its output disk.
    got = {}
    try:
        with tarfile.open(OUT_RAW) as tf:
            tf.extractall(EVIDENCE_DIR / "guest", filter="data")
    except tarfile.TarError as e:
        add_row("evidence", 1, f"output disk unreadable: {e}")
    res = EVIDENCE_DIR / "guest" / "results.txt"
    text = res.read_text(errors="replace") if res.exists() else out
    for m in re.finditer(r"RESULT\|([a-z_]+)\|([01])\|([^|\r\n]*)\|END", text):
        got.setdefault(m.group(1), (int(m.group(2)), m.group(3)))
    for app in APPS:
        rc, summary = got.get(f"win_{app}", (1, "no result"))
        shot = EVIDENCE_DIR / "guest" / f"{app}.png"
        if shot.exists():
            fine, why = pixels_ok(shot.read_bytes())
            summary = f"{summary}; {why}"
            rc = rc or (0 if fine else 1)
        add_row(f"window_{app}", rc, summary)
    for c in ("cli_calc", "cli_edit_info", "cli_image_info", "cli_notes", "cli_clock"):
        rc, summary = got.get(c, (1, "no result"))
        add_row(c, rc, summary)
    add_row("clean_poweroff", 0 if poweroff == 0 else 1, f"rc={poweroff}")
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait(timeout=10)
    with open(RESULTS_FILE, "w") as rf:
        for name, rc, summary in rows:
            rf.write(f"{name}\t{rc}\t{summary}\n")
    for p in (STAGE_TAR, OUT_RAW):
        if p.exists():
            p.unlink()
    if PREP_RAW.exists():
        subprocess.run(["python3", str(ROOT / "scripts/disposable-vm-cleanup.py"), str(VM_DIR), PREP_RAW.name], check=False)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)
PY

[ -f "$RESULTS_FILE" ] || gate_abort "missing results.tsv"
while IFS='	' read -r name rc summary; do
    [ -n "$name" ] || continue
    if [ "$rc" -eq 0 ]; then ok "$name ($summary)"; else bad "$name ($summary)"; fi
done < "$RESULTS_FILE"
echo "everyday-apps-display: pictures in $EVIDENCE_DIR/guest/*.png"

gate_end
