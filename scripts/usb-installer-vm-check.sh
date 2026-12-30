#!/bin/sh
# usb-installer-vm-check.sh: the installer's stick, used as a person with a PC
# uses it (docs/spec/conditor.md §2.5). The machine starts from a write-protected
# USB stick bigger than the image, with an empty disk, a USB keyboard and a USB
# mouse; the check sees only the screen and the disk, and adds nothing to the image.
#
#   sh scripts/usb-installer-vm-check.sh STICK.raw [workdir]
#
# Two machines at once, each 2 processors and 3 GB:
#   window  the installer's window, by mouse, onto an NVMe disk
#   text    text mode chosen in the start menu, by keyboard, onto a virtio disk
# Each disk then starts alone, takes a passcode and signs its person in.
#
# Needs a stick from scripts/build-live-installer.sh, python3 with PIL, and
#   VAAHANA_BIN      vaahana with --framebuffer
#   VAAHANA_UEFI_X86 firmware of its scripts/build-uefi-x86.sh, with USB
#   VAAHANA_ACCEL    soft (default) or kvm
# LANES=window or LANES=text runs one of the two.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
STICK="${1:?the stick image}"
W="${2:-$(mktemp -d)}"
: "${VAAHANA_BIN:?vaahana}" "${VAAHANA_UEFI_X86:?the firmware}"
for f in "$STICK" "$VAAHANA_BIN" "$VAAHANA_UEFI_X86"; do [ -f "$f" ] || gate_abort "missing $f"; done
python3 -c 'import PIL' 2>/dev/null || gate_abort "python3 has no PIL"
mkdir -p "$W/window" "$W/text"
LANES="${LANES:-window text}"
case "$LANES" in
    "window text") gate_begin usb-installer 23 ;;
    window) gate_begin usb-installer-window 14 ;;
    text) gate_begin usb-installer-text 9 ;;
    *) gate_abort "LANES: window, text, or both" ;;
esac
trap 'rm -f "$W/stick.raw" "$W/window/disk.raw" "$W/text/disk.raw"' EXIT
cp --sparse=always "$STICK" "$W/stick.raw" && truncate -s 8G "$W/stick.raw" || gate_abort "copying the stick"

cat > "$W/pc.py" <<'PY'
import os, re, socket, struct, subprocess, sys, time
from PIL import Image

lane, work, stick, vaahana, firmware, accel = sys.argv[1:7]
D = f"{work}/{lane}"
DISK, SCREEN, CTL, SERIAL = (f"{D}/{n}" for n in ("disk.raw", "screen.ppm", "ctl.sock", "serial.log"))
PASS = "Marble-Lantern-42"
out = open(f"{D}/results", "w", buffering=1)
pc = None

def result(name, good, why=""):
    out.write(f"{'ok' if good else 'bad'} {name}{'' if good else ': ' + why}\n")

def start(with_stick):
    global pc
    for f in (SCREEN, CTL):
        if os.path.exists(f): os.remove(f)
    args = [vaahana, "x86-sys", "--accel", accel, "--firmware", firmware, "--pci", "--smp", "2", "--mem", "3G",
            "--nvme" if lane == "window" else "--disk", DISK, "--net", "--no-reboot", "--xhci"]
    if with_stick: args += ["--usb", f"storage:{stick},ro"]
    args += ["--usb", "hid:kbd", "--usb", "hid:tablet", "--framebuffer", "1280x720", "--framebuffer-dump", SCREEN,
             "--control", CTL, "--serial", "stdio"]
    pc = subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=open(SERIAL, "wb"), stderr=subprocess.STDOUT)

def send(line):
    s = socket.socket(socket.AF_UNIX); s.settimeout(20); s.connect(CTL)
    s.sendall((line + "\n").encode()); a = s.recv(200); s.close()
    if not a.startswith(b"ok"): sys.exit(f"{line}: {a!r}")

def key(*names):
    for k in names:
        send(f"sendkey {k}"); time.sleep(0.2)

def text(t):
    for c in t:
        key({"-": "minus", " ": "spc"}.get(c, "shift-" + c.lower() if c.isupper() else c))

def click(x, y):
    send(f"mouse-move abs {x * 32767 // 1279} {y * 32767 // 719}"); time.sleep(0.4)
    send("mouse-button 1"); time.sleep(0.2); send("mouse-button 0"); time.sleep(0.5)

def screen():
    try: im = Image.open(SCREEN).convert("RGB"); im.load(); return im
    except Exception: return None  # not there yet, or being written

def serial():
    return re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", "", open(SERIAL, "rb").read().decode("utf-8", "replace"))

def wait(seconds, cond):
    end = time.time() + seconds
    while time.time() < end:
        if cond(): return True
        if pc.poll() is not None: return bool(cond())
        time.sleep(0.5)
    return False

def saw(name, seconds, cond):
    """The screen comes to show COND; the picture is kept either way."""
    good = wait(seconds, lambda: (im := screen()) is not None and cond(im))
    time.sleep(1.5)
    im = screen()
    if im: im.save(f"{D}/{re.sub('[^a-z]+', '-', name.lower())[:40]}.png")
    result(name, good, "the screen never showed it")
    if not good: sys.exit(1)

near = lambda a, b: all(abs(x - y) <= 12 for x, y in zip(a, b))
WHITE, TEAL, ACCENT, LINE = (255, 255, 255), (10, 128, 140), (158, 101, 41), (189, 127, 58)
# The step the installer is at: a white row with an accent line in its list.
def at_step(n):
    y = 123 + 42 * (n - 1)
    return lambda im: near(im.getpixel((200, y)), WHITE) and near(im.getpixel((42, y)), LINE)
passcode = lambda im: near(im.getpixel((640, 480)), WHITE) and near(im.getpixel((100, 400)), TEAL)
# Accent button and two white fields on the bare background.
login = lambda im: near(im.getpixel((100, 400)), TEAL) and near(im.getpixel((640, 480)), TEAL) and \
    any(near(im.getpixel((450, y)), ACCENT) for y in range(340, 430, 4))
desktop = lambda im: near(im.getpixel((640, 12)), (13, 17, 20)) and near(im.getpixel((560, 652)), WHITE) and \
    min(im.getpixel((200, 400))) > 200
def arrow(im, x, y):
    box = im.crop((x, y, x + 14, y + 20)).getcolors(400) or []
    return any(max(c) < 40 for _, c in box) and any(min(c) > 240 for _, c in box)

def labels():
    """Names of the disk's GPT partitions."""
    with open(DISK, "rb") as f:
        f.seek(512); h = f.read(92)
        if h[:8] != b"EFI PART": return []
        lba, n, size = struct.unpack("<QII", h[72:88])
        f.seek(lba * 512); t = f.read(min(n, 128) * min(size, 512))
    e = [t[i:i + size] for i in range(0, len(t), size)]
    return [x[56:128].decode("utf-16-le").rstrip("\0") for x in e if x[:16] != bytes(16)]

def restarted(name, seconds):
    good = wait(seconds, lambda: pc.poll() is not None)
    result(name, good and pc.returncode == 0, f"machine ended with {pc.poll()}")
    if not good: sys.exit(1)

try:
    with open(DISK, "wb") as f: f.truncate(20 << 30)
    start(True)
    if lane == "window":
        saw("the installer's window opens by itself", 180, at_step(1))
        click(1170, 655); saw("the mouse reaches the button, and the machine's parts are listed", 40, at_step(2))
        im = screen(); result("a mouse pointer is drawn", bool(im and arrow(im, 1169, 654)), "none at the mouse's place")
        click(1170, 655); saw("the disks are listed", 40, at_step(3))
        im = screen()
        result("the NVMe disk is chosen, and the stick is greyed out", bool(im) and near(im.getpixel((800, 144)), (242, 244, 246))
               and max(im.getpixel((354, 232))) - min(im.getpixel((354, 232))) > 60, "colours of the two rows")
        click(1170, 655); saw("the account is asked for", 40, at_step(4))
        click(1170, 655); saw("the plan is shown", 40, at_step(5))
        click(1170, 655); time.sleep(4)
        im = screen(); result("nothing is erased without the phrase", bool(im and at_step(5)(im)) and labels() == [], str(labels()))
        click(500, 529); text("ERASE nda0"); time.sleep(3); click(1170, 655)
        saw("the disk is installed", 300, at_step(7))
        result("with two systems and the person's data", sum("atrium-root-" in l for l in labels()) == 2 and len(labels()) == 5, str(labels()))
        click(1170, 655); restarted("its button restarts the machine", 90)
    else:
        good = wait(60, lambda: "sseeccoonnddss" in serial() or "seconds" in serial())
        key("2")
        good = good and wait(180, lambda: "Target disk device [" in serial())
        result("text mode is chosen in the start menu", good, "no text installer")
        s = serial()
        result("the empty disk is offered, and the stick is not", bool(re.search(r"- da0 .*BLOCKED \(LiveMedia\)", s)) and "Target disk device [vtbd0]" in s, "the list on the serial line")
        time.sleep(5); im = screen()
        result("no window covers the text", bool(im) and im.getpixel((100, 400)) == (0, 0, 0) and im.convert("L").getextrema()[1] > 100, "not a text screen")
        if not good: sys.exit(1)
        key(*["ret"] * 8); time.sleep(3)
        result("nothing is erased before the phrase", labels() == [], str(labels()))
        text("ERASE vtbd0"); key("ret")
        # The kernel's two unmount lines come after everything is unpacked; the start files follow.
        good = wait(300, lambda: serial().count("unmount ENTRY") >= 2)
        time.sleep(20); im = screen(); im and im.save(f"{D}/installed.png")
        result("the disk is installed, with two systems", good and sum("atrium-root-" in l for l in labels()) == 2, str(labels()))
        key("ret"); restarted("and Enter restarts the machine", 90)
    start(False)
    saw("the disk starts alone, and asks for a passcode", 240, passcode)
    text(PASS); key("tab"); text(PASS); key("tab", "ret"); time.sleep(8)
    key("tab", "ret"); time.sleep(5); key("tab", "tab", "tab", "tab", "spc", "tab", "tab", "ret")
    saw("the login screen follows", 120, login)
    text("atrium"); key("tab"); text(PASS); key("ret")
    saw("the passcode opens the desktop", 120, desktop)
finally:
    if pc and pc.poll() is None: pc.terminate(); pc.wait()
PY
for l in $LANES; do
    python3 -I "$W/pc.py" $l "$W" "$W/stick.raw" "$VAAHANA_BIN" "$VAAHANA_UEFI_X86" "${VAAHANA_ACCEL:-soft}" > "$W/$l/log" 2>&1 &
done
wait
for l in $LANES; do
    while read -r r name; do
        if [ "$r" = ok ]; then ok "$l: $name"; else bad "$l: $name"; fi
    done < "$W/$l/results"
    [ -s "$W/$l/log" ] && sed "s/^/  $l: /" "$W/$l/log" | tail -5
done
gate_end
