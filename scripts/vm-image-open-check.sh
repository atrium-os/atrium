#!/bin/sh
# Image, opened from Files (docs/spec/image-viewer.md §6, review M3): the
# second half of Image's VM gate, after everyday-apps-display-vm-check.sh.
# The real Scrinium in its jail on a headless frescod, real presses, the
# real portcullisd (built with `image-default`, so pictures default to
# Image) starting Image in its own jail, and Image decoding only through
# the system's image decoder, org.atrium.image-decode, a one-shot jail as
# _imagedec. Runs on the HOST of the cloud amd64 VM after
# vm-automount-check.sh (users, jaild, dispensatord, devfs rules, jclient):
#
#   ARCH=amd64 VAAHANA_EXTRA="--xhci" sh scripts/cloud-vm.sh up
#   sh scripts/vm-automount-check.sh
#   sh scripts/cloud-vm.sh down; ARCH=amd64 VAAHANA_EXTRA="--xhci" sh scripts/cloud-vm.sh up
#   sh scripts/vm-image-open-check.sh [out-dir]
# (a fresh boot after the automount check: its eject and replug leave a
# later stick unserved in the same boot, which that check reports)
#   sh scripts/cloud-vm.sh down
#
# forum-wm runs too: it lays Files and Image at one rect with the focused
# window on top, so forum-ctl focuses Files before each row is opened and
# Image before its screenshots and keys. The pictures are on a FAT stick plugged in through Vaahana's control
# socket; each is one solid colour with a dark grid every 256 px, so a
# screenshot shows whether that picture landed and whether its 1024 px
# tiles meet (review L6). The host needs python3 with Pillow (JPEG, GIF,
# WebP). Checks:
#
#   - Image and the decoder installed and signed; Image's manifest asks for
#     `decoders = ["image"]` and nothing that reaches files or the network;
#   - a PNG double-clicked in Files opens in Image without the Open with
#     sheet (the default), in Image's own jail and uid; Files says so;
#   - the picture is on screen (its colour covers part of the screen, and
#     didn't before); a 12 MP JPEG, a GIF, a WebP, an SVG and a 16 px PNG
#     go to the running Image the same way, each on screen in turn;
#   - the decodes ran as _imagedec in a decoder jail of their own, never
#     as Image: one decoder session serves the run (image-viewer.md §3,
#     review L2), at most PER_CALLER (4) are started, and its jail goes
#     when Image quits;
#   - Left goes back through them to the JPEG; Ctrl+0 shows it at actual
#     size (its grid lines 256 px apart on screen), Ctrl+9 fits it again,
#     Right is the GIF;
#   - a broken PNG goes to the decoder, not Image, and Image keeps running;
#   - frescod refused nothing (no budget or payload refusals in its log),
#     and Image ran to the end with no panic.
# Screenshots land in out-dir. Ends "image-open: N failed".
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/scratch/image-open}
export ARCH=amd64
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
WAIT=${WAIT:-40}
K="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
V() { VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" "$@"; }
get() { scp -q $K -P 2222 "root@localhost:$1" "$2"; }
fails=0
ok() { echo "  ok $1"; }
bad() { echo "  FAIL $1"; fails=$((fails+1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }
die() { bad "$1"; echo "image-open: $fails failed"; exit 1; }
# shellcheck source=lib/vaahana-ctl.sh
. "$ROOT/scripts/lib/vaahana-ctl.sh"
CTL=$(vaahana_ctl_sock)
ctl() { vaahana_ctl "$CTL" "$@"; }
mkdir -p "$OUT"
rm -f "$OUT"/*.png

python3 -c 'from PIL import Image, features; assert features.check("webp")' 2>/dev/null || die "the host needs python3 with Pillow and WebP"
V 'test -x /root/am/atrium-portcullisd-jclient && id grantfm >/dev/null' || die "run vm-automount-check.sh first"
V 'pgrep -qf atrium-jaild || service atrium-jaild start; pgrep -qf atrium-dispensatord || service atrium-dispensatord start; sleep 2; pgrep -qf atrium-jaild && pgrep -qf atrium-dispensatord' >/dev/null 2>&1 || die "jaild or dispensatord is not running"

# What an earlier run that was stopped left: its sticks, Scrinium's jails.
for d in $( (ctl "usb-list" 2>/dev/null || true) | tr ';' '\n' | sed -n 's/.*id=\(img[0-9]*\).*/\1/p'); do ctl "usb-detach $d" >/dev/null 2>&1 || true; done
V "pkill -f /bin/scrinium; pkill -x atrium-image; pkill -x forum-wm; pkill -x frescod; for j in \$(jls name | grep '^app-scrinium-i'); do for m in \$(mount -p | awk -v r=/var/lib/atrium/jails/\$j/ 'index(\$2, r)==1 {print \$2}' | sort -r); do umount -f \$m; done; /root/am/atrium-portcullisd-jclient /var/run/atrium/jaild.sock remove \$j >/dev/null; done; true"
sleep 3

echo "=== the stick: six pictures and a broken one"
IMG=$VMDIR/image-stick.img
SD=$(mktemp -d)
python3 -I - "$SD" <<'PY'
import sys
from PIL import Image, ImageDraw
d = sys.argv[1]
def solid(w, h, rgb, mode="RGB"):
    im = Image.new(mode, (w, h), rgb)
    g = ImageDraw.Draw(im)
    for x in range(0, w, 256):
        g.line([(x, 0), (x, h)], fill=(16, 16, 16), width=3)
    for y in range(0, h, 256):
        g.line([(0, y), (w, y)], fill=(16, 16, 16), width=3)
    return im
solid(1600, 400, (220, 40, 200)).save(d + "/a-wide.png")            # magenta
solid(4000, 3000, (240, 140, 20)).save(d + "/b-big.jpg", quality=90)  # orange, 12 MP
solid(300, 900, (40, 200, 60)).save(d + "/c-tall.gif")               # green
solid(800, 600, (30, 90, 230)).save(d + "/d-photo.webp", quality=90)  # blue
open(d + "/e-logo.svg", "w").write('<svg xmlns="http://www.w3.org/2000/svg" width="640" height="480" viewBox="0 0 640 480"><rect width="640" height="480" fill="#18c8d8"/></svg>')  # cyan
Image.new("RGB", (16, 16), (230, 220, 30)).save(d + "/f-tiny.png")    # yellow
open(d + "/g-broken.png", "wb").write(b"\x89PNG\r\n\x1a\n" + b"\0" * 64)
PY
[ -s "$SD/b-big.jpg" ] && [ -s "$SD/d-photo.webp" ] || die "fixtures"
rm -f "$IMG"; truncate -s 64M "$IMG"
python3 -I - "$IMG" <<'PY'
import struct,sys
f=open(sys.argv[1],"r+b"); size=64*1024*1024//512
e=struct.pack("<B3sB3sII",0,b"\0\2\0",0x0C,b"\xfe\xff\xff",2048,size-2048)
f.seek(446); f.write(e); f.seek(510); f.write(b"\x55\xaa")
PY
mkfs.fat -F 32 --offset 2048 -n PICTURES "$IMG" $(( (64*1024*1024 - 1048576) / 1024 )) >/dev/null || die "mkfs"
for f in a-wide.png b-big.jpg c-tall.gif d-photo.webp e-logo.svg f-tiny.png g-broken.png; do MTOOLS_SKIP_CHECK=1 mcopy -i "$IMG@@1M" "$SD/$f" ::$f || die "mcopy $f"; done
rm -rf "$SD"
ok "stick image"

echo "=== cross-build"
xb() { (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || die "build of $1"; }
xb frescod "--bin frescod"
xb scrinium "--bin scrinium"
xb dispensator "--bin atrium-dispensatord"
xb portcullis "-p portcullisd -p portcullis-cli -p opifex --features portcullisd/image-default --bin portcullisd --bin portcullis --bin opifex"
xb atrium-image "--bin atrium-image"
xb atrium-image-decode ""
xb forum-wm "--bin forum-wm"
xb forum-ctl "--bin forum-ctl"

echo "=== copy and set up"
B=/var/tmp/imo
V "pkill -x portcullisd; sleep 1; rm -rf $B; mkdir -p $B; chmod 755 $B"
for b in "frescod/target/$TARGET/release/frescod" "scrinium/target/$TARGET/release/scrinium" "dispensator/target/$TARGET/release/atrium-dispensatord" \
         "portcullis/target/$TARGET/release/portcullisd" "portcullis/target/$TARGET/release/portcullis" "portcullis/target/$TARGET/release/opifex" \
         "atrium-image/target/$TARGET/release/atrium-image" "atrium-image/atrium.toml" \
         "atrium-image-decode/target/$TARGET/release/atrium-image-decode" "scripts/image-decode-bundle.sh" \
         "forum-wm/target/$TARGET/release/forum-wm" "forum-ctl/target/$TARGET/release/forum-ctl"; do
    scp -q $K -P 2222 "$ROOT/$b" root@localhost:$B/ || die "copy $b"
    [ "$(sha256sum "$ROOT/$b" | cut -d' ' -f1)" = "$(V "sha256 -q $B/$(basename $b)")" ] || die "$(basename $b) arrived damaged"
done
V "mkdir -p /usr/local/share/fonts/ibm-plex"
for f in "$ROOT"/fonts/ibm-plex/*.ttf "$ROOT"/fonts/phosphor/*.ttf; do
  V "test -f /usr/local/share/fonts/ibm-plex/$(basename "$f")" || scp -q $K -P 2222 "$f" root@localhost:/usr/local/share/fonts/ibm-plex/
done
REG=/var/run/atrium/app-registry; APPS=/var/lib/atrium/apps
PSOCK=/atrium/sockets/portcullis/portcullis.sock
PLOG=/var/log/atrium/portcullisd-image.log
RUN=$$
JC=/root/am/atrium-portcullisd-jclient; JS=/var/run/atrium/jaild.sock
JF=app-scrinium-i$RUN; RF=/var/lib/atrium/jails/$JF
V 'sh -s' <<EOS
set -e
install -m 0755 $B/portcullisd /usr/local/bin/portcullisd
install -m 0755 $B/portcullis /usr/local/bin/portcullis
install -m 0755 $B/opifex /usr/local/bin/opifex
# The decoder's memory and CPU limits are rctl rules.
P=/etc/atrium/jaild.policy.toml
if ! grep -q '^allow_rctl = true' \$P; then
    if grep -q '^allow_rctl' \$P; then sed -i '' 's/^allow_rctl.*/allow_rctl = true/' \$P
    elif grep -q '^\[resource_control\]' \$P; then sed -i '' '/^\[resource_control\]/a\\
allow_rctl = true
' \$P
    else printf '\n[resource_control]\nallow_rctl = true\n' >> \$P; fi
    service atrium-jaild restart >/dev/null 2>&1; sleep 2
fi
mkdir -p /var/run/atrium $APPS/org.test.files /var/log/atrium /etc/atrium/publishers
touch $REG
grep -q '^50603 ' $REG || printf '50603 alice org.test.files\n' >> $REG
printf '[app]\nid = "org.test.files"\nname = "Files"\nversion = "1"\nentry = "bin/scrinium"\n[capabilities]\ngraphics = "fresco"\nremovable-files = true\n' > $APPS/org.test.files/atrium.toml
test -f /root/imo-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/imo-key.pem
openssl ec -in /root/imo-key.pem -pubout -out /etc/atrium/publishers/imo-gate.pem 2>/dev/null
opifex uninstall org.atrium.image-decode >/dev/null 2>&1 || true
cd $B && sh image-decode-bundle.sh $B/atrium-image-decode /root/imo-key.pem /usr/local/bin/opifex >/dev/null
# Image, as shipped: its own manifest, signed with this gate's key.
O=$B/bundle; rm -rf \$O; mkdir -p \$O/bin; cp $B/atrium-image \$O/bin/; cp $B/atrium.toml \$O/atrium.toml
openssl dgst -sha256 -sign /root/imo-key.pem -out \$O/atrium.toml.sig \$O/atrium.toml
opifex uninstall org.atrium.image >/dev/null 2>&1 || true
opifex install \$O >/dev/null
cmp -s $B/atrium.toml $APPS/org.atrium.image/atrium.toml
# alice approves Image once, as from Applications (its first launch): her
# own policy file, which her CLI writes, before portcullisd reads it.
install -d -o alice -m 0700 /var/db/atrium/alice; chown alice /var/db/atrium/alice
chown alice /var/db/atrium/alice/policy.toml 2>/dev/null || true
su -m alice -c 'portcullis policy grant org.atrium.image' >/dev/null
su -m alice -c 'portcullis policy show org.atrium.image' >/dev/null
rm -f /var/db/atrium/alice/opens.toml
rm -rf /tmp/imo; mkdir -p /tmp/imo; chmod 777 /tmp/imo
mkdir -p $RF/bin $RF/tmp/imo $RF/sock $RF/dev $RF/atrium/sockets/portcullis $RF/atrium/sockets/fresco $RF/media $RF/usr/bin
$JC $JS create $JF $RF >/dev/null
cp $B/scrinium $RF/bin/; cp $B/atrium-dispensatord $RF/bin/dd; cp /usr/bin/env $RF/usr/bin/env
for l in \$(ldd -f '%p\n' $B/scrinium $B/atrium-dispensatord /usr/bin/env | grep '^/') /libexec/ld-elf.so.1; do mkdir -p $RF\$(dirname \$l); cp \$l $RF\$l; done
mount_nullfs /tmp/imo $RF/tmp/imo
mount_nullfs -o ro /atrium/sockets/removable-media $RF/sock
mkdir -p /atrium/sockets/portcullis; rm -f $PSOCK
mount_nullfs /atrium/sockets/portcullis $RF/atrium/sockets/portcullis
mkdir -p /atrium/sockets/fresco; chmod 755 /atrium/sockets/fresco; rm -f /atrium/sockets/fresco/fresco.sock
mount_nullfs /atrium/sockets/fresco $RF/atrium/sockets/fresco
: > $PLOG
PORTCULLISD_FRESCO_ACTIVATION=/tmp/imo/activation.sock daemon -f -o $PLOG /usr/local/bin/portcullisd --socket $PSOCK
sleep 3; test -S $PSOCK
test -S /atrium/sockets/workers/workers.sock
EOS
[ $? = 0 ] && ok "portcullisd (pictures default to Image), the decoder and Image installed, Scrinium's jail $JF" || die "setup: $(V "tail -3 $PLOG")"
M=$(V "cat $APPS/org.atrium.image/atrium.toml")
if echo "$M" | grep -q '^decoders *= *\["image"\]' && echo "$M" | grep -q '^network *= *"none"'; then ok "Image asks for the image decoder and no network"
else bad "Image's manifest: $(echo "$M" | grep -E '^(decoders|network)' | tr '\n' ' ')"; fi
if echo "$M" | grep -v '^#' | grep -qE 'removable-files|documents|home-files'; then bad "Image asks for files"; else ok "and for no files: it gets each picture as a descriptor"; fi

echo "=== alice logs in; the stick"
V "printf 'alice\n' > /atrium/sockets/ostiarius/active-session; : > /atrium/sockets/ostiarius/session-locked"; sleep 6
before=$(V "sysctl -n kern.disks")
ctl "usb-attach storage id=img$RUN file=$IMG" 2>&1 | grep -iE "error|fail" | sed 's/^/  vaahana: /'
sleep 12
DA=$(V "sysctl -n kern.disks" | tr ' ' '\n' | grep '^da' | while read d; do echo " $before " | grep -q " $d " || echo $d; done | head -1)
PART=${DA}s1
i=0; while [ $i -lt 45 ] && ! V "test -f /media/$PART/a-wide.png"; do sleep 2; i=$((i+1)); done
if V "test -f /media/$PART/a-wide.png"; then ok "the stick is /media/$PART for alice"
else
    # Nothing after this can pass: say what the guest saw and stop.
    echo "  disks: $(V "sysctl -n kern.disks") (new: ${DA:-none})"
    V "dmesg | tail -15; gpart show $DA; ls -la /media; service atrium-dispensatord status; tail -30 /var/log/atrium/dispensatord.log; cat /atrium/sockets/ostiarius/active-session" 2>&1 | sed 's/^/  guest: /'
    die "no stick at /media/$PART"
fi
out=$(V "jexec -u grantfm $JF /bin/dd --media-socket /sock/removable-media.sock --attach-all" 2>&1)
case "$out" in "ok "*) ok "the file manager's jail has the stick ($out)" ;; *) bad "attach-all: $out" ;; esac

echo "=== frescod and Scrinium"
V "cd /tmp/imo && env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG=/tmp/imo/screen FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK=/tmp/imo/wm.sock \
   FRESCOD_INPUT_SOCK=/tmp/imo/inject.sock FRESCOD_ACTIVATION_SOCK=/tmp/imo/activation.sock FRESCOD_DEV_CAPS=all \
   FRESCOD_INJECT_ACTIVATION=1 FRESCOD_ACTIVATION_UIDS=0 \
   daemon -f -o /tmp/imo/frescod.log $B/frescod </dev/null"
i=0; while [ $i -lt 60 ] && ! V "test -S /atrium/sockets/fresco/fresco.sock"; do sleep 2; i=$((i+1)); done
V "chmod 666 /tmp/imo/*.sock /atrium/sockets/fresco/fresco.sock"
WENV="FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock FRESCO_WM_SOCKET=/tmp/imo/wm.sock FORUM_CTL_SOCKET=/tmp/imo/ctl.sock"
V "cd /tmp/imo && env $WENV daemon -f -o /tmp/imo/wm.log $B/forum-wm </dev/null"
i=0; while [ $i -lt 20 ] && ! V "test -S /tmp/imo/ctl.sock"; do sleep 1; i=$((i+1)); done
V "test -S /tmp/imo/ctl.sock" && ok "forum-wm up" || bad "forum-wm: $(V 'tail -3 /tmp/imo/wm.log' | tr '\n' ';')"
# The session's windows: "[*] ID Role owner WxH+X+Y ..." (forum-ctl).
surfs() { V "env FORUM_CTL_SOCKET=/tmp/imo/ctl.sock $B/forum-ctl surfaces" 2>/dev/null | sed 's/^\*/ /' | awk '$2 == "Document"'; }
# Files is the first document window, Image the newest.
files_line() { surfs | sort -n -k1 | head -1; }
image_line() { surfs | sort -n -k1 | tail -1; }
geom() { echo "$1" | awk '{print $4}' | tr 'x+' '  '; }   # -> W H X Y
SENV="FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock SCRINIUM_MEDIA_SOCKET=/sock/removable-media.sock SCRINIUM_TRACE=1"
V "daemon -f -o /tmp/imo/scrinium.log jexec -u grantfm $JF env $SENV /bin/scrinium --no-picker"
inj() { V "printf '%s\n' $(printf "'%s' " "$@") | nc -w 3 -N -U /tmp/imo/inject.sock" >/dev/null; }
press() { inj "MOVE $1 $2" "BTN 1 1" "BTN 1 0"; sleep ${GAP:-5}; }
double() { inj "MOVE $1 $2" "BTN 1 1" "BTN 1 0" "BTN 1 1" "BTN 1 0"; sleep ${GAP:-5}; }
key() { inj "KEY $1 1 ${2:-0}" "KEY $1 0 ${2:-0}"; sleep ${GAP:-5}; }
shot() { sleep ${1:-4}; rm -f "$OUT/$2.png"; f=$(V "ls -t /tmp/imo/screen*.png 2>/dev/null | head -1"); [ -n "$f" ] && get "$f" "$OUT/$2.png" 2>/dev/null; [ -s "$OUT/$2.png" ] && echo "  screenshot $2.png" || echo "  (no screenshot for $2)"; }
trace() { V "grep 'scrinium: window:' /tmp/imo/scrinium.log | tail -1"; }
waitfor() { # pattern [secs]
    i=0; while [ $i -lt ${2:-30} ] && ! V "grep 'scrinium: window:' /tmp/imo/scrinium.log | tail -1 | grep -q -- '$1'"; do sleep 2; i=$((i+2)); done
    V "grep 'scrinium: window:' /tmp/imo/scrinium.log | tail -1 | grep -q -- '$1'"
}
# Decoder sessions started, and whether one runs now as _imagedec (65056)
# in a decoder jail.
decodes() { V "grep -c 'system worker org.atrium.image-decode .* runs as _imagedec' $PLOG" | tr -d ' '; }
decoding() { [ "$(V "for j in \$(jls jid name | awk '\$2 ~ /image-decode/ {print \$1}'); do ps -ax -o uid= -o jid= | awk -v j=\$j '\$1 == 65056 && \$2 == j'; done | wc -l" | tr -d ' ')" -ge 1 ]; }
by_decoder() { # name
    if decoding && [ "$(decodes)" -ge 1 ] && [ "$(decodes)" -le 4 ]; then ok "$1 decoded in the decoder jail as _imagedec ($(decodes) session(s))"
    else bad "$1: decoder sessions $(decodes), one running as _imagedec: $(decoding && echo yes || echo no)"; fi
}
# The share of a screenshot in one colour (each channel within 28), in %.
share() { # png r g b
    python3 -I - "$@" <<'PY'
import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert("RGB")
r, g, b = (int(v) for v in sys.argv[2:5])
w, h = im.size
px = im.load()
n = hit = 0
for y in range(0, h, 4):
    for x in range(0, w, 4):
        p = px[x, y]
        n += 1
        hit += abs(p[0] - r) <= 28 and abs(p[1] - g) <= 28 and abs(p[2] - b) <= 28
print(hit * 100 // max(n, 1))
PY
}
# The most common gap, in pixels, between dark vertical grid lines along
# the middle row of a screenshot's coloured area.
grid_gap() { # png r g b
    python3 -I - "$@" <<'PY'
import sys
from collections import Counter
from PIL import Image
im = Image.open(sys.argv[1]).convert("RGB")
r, g, b = (int(v) for v in sys.argv[2:5])
w, h = im.size
px = im.load()
near = lambda p: abs(p[0] - r) <= 28 and abs(p[1] - g) <= 28 and abs(p[2] - b) <= 28
rows = [y for y in range(0, h, 2) if sum(near(px[x, y]) for x in range(0, w, 8)) > w // 32]
if not rows:
    print(0); sys.exit()
y = rows[len(rows) // 2]
dark, run = [], 0
for x in range(w):
    p = px[x, y]
    if max(p) < 60:
        run += 1
    else:
        if run:
            dark.append(x - run // 2)
        run = 0
gaps = Counter(b - a for a, b in zip(dark, dark[1:]) if b - a > 20)
print(gaps.most_common(1)[0][0] if gaps else 0)
PY
}
sleep $WAIT
waitfor "places=\[$PART\]" 30 && ok "up with the stick" || bad "Scrinium: $(trace | cut -c1-200) $(V 'tail -3 /tmp/imo/scrinium.log' | tr '\n' ';')"
set -- $(geom "$(files_line)")
waitfor "place=$PART" 4 || { press $(( ${3:-0} + 90 )) $(( ${4:-0} + 92 )); waitfor "place=$PART" 10 || press $(( ${3:-0} + 90 )) $(( ${4:-0} + 80 )); }
waitfor "entries=\[a-wide.png,b-big.jpg,c-tall.gif,d-photo.webp,e-logo.svg,f-tiny.png,g-broken.png\]" 20 && ok "the stick's pictures listed" || bad "listing: $(trace | cut -c1-240)"
shot 2 image-0-files
s0=$(share "$OUT/image-0-files.png" 220 40 200)

# Rows, inside Files' window wherever forum-wm put it: the list's first
# row is at y = toolbar + header (48 + 38) under forum-wm, rows 30 high,
# and the names a little right of the window's middle. (The first run
# with 116 opened the next row down each time.)
# forum-wm lays both windows at one rect and keeps the focused one on top,
# so Files is focused before each row is opened and Image before each
# screenshot of it.
focus_line() { id=$(echo "$1" | awk '{print $1}'); [ -n "$id" ] && V "env FORUM_CTL_SOCKET=/tmp/imo/ctl.sock $B/forum-ctl focus $id" >/dev/null; sleep 2; }
open_row() { # row
    focus_line "$(files_line)"
    set -- $1 $(geom "$(files_line)")
    [ -n "${2:-}" ] || { bad "no Files window: $(surfs | tr '\n' ';')"; return; }
    double $(( $4 + $2 * 3 / 5 )) $(( $5 + 86 + 30 * $1 + 15 ))
}
focus_image() { [ "$(surfs | wc -l)" -ge 2 ] && focus_line "$(image_line)"; }

echo "=== a PNG: straight to Image"
d0=$(decodes)
open_row 0
i=0; while [ $i -lt 60 ] && ! V "pgrep -x atrium-image >/dev/null"; do sleep 2; i=$((i+2)); done
V "pgrep -x atrium-image >/dev/null" && ok "Image started" || bad "no Image: $(V "tail -5 $PLOG" | tr '\n' ';') $(trace | cut -c1-200)"
check "without the Open with sheet" "-" "$(trace | sed 's/.* open=//; s/ .*//')"
waitfor 'notice=Opened “a-wide.png” in Image' 10 && ok "Files says where it opened" || bad "notice: $(trace | cut -c1-260)"
check "in its own jail" 1 "$(V "jls name | grep org_atrium_image | grep -vc decode" | tr -d ' ')"
IU=$(V "ps -axo uid,comm | awk '\$2==\"atrium-image\" {print \$1}'" | head -1)
case "$IU" in 5[0-9][0-9][0-9][0-9]) [ "$IU" != 50603 ] && ok "as its own uid ($IU)" || bad "as the file manager's uid" ;; *) bad "Image's uid [$IU]" ;; esac
focus_image
shot 8 image-1-png
s1=$(share "$OUT/image-1-png.png" 220 40 200)
[ "${s0:-100}" -lt 2 ] && [ "${s1:-0}" -ge 4 ] && ok "the PNG is on screen (magenta: $s0% before, $s1% after)" || bad "the PNG on screen? magenta $s0% before, $s1% after"
[ "$(decodes)" -gt "$d0" ] && decoding && ok "decoded as _imagedec" || bad "no decode as _imagedec: $(V "grep -i 'system worker' $PLOG | tail -3" | tr '\n' ';')"

# name, row, colour, its share at least
# (Image has the whole window: the shares below are floors; the
# 16 px PNG is shown at its own size, so only its opening is checked.)
for p in "b-big.jpg 1 240 140 20 12" "c-tall.gif 2 40 200 60 4" "d-photo.webp 3 30 90 230 12" "e-logo.svg 4 24 200 216 12" "f-tiny.png 5 230 220 30 0"; do
    set -- $p
    name=$1; r=$2; col="$3 $4 $5"; least=$6
    echo "=== $name: to the running Image"
    open_row $r
    waitfor "notice=Opened “$name” in Image" 20 && ok "Files opened it in Image" || bad "$name: $(trace | cut -c1-260)"
    focus_image
    shot 10 "image-$((r + 1))-${name%%.*}"
    s=$(share "$OUT/image-$((r + 1))-${name%%.*}.png" $col)
    if [ "$least" = 0 ]; then echo "  $name: $s% of the screen its colour (too small to check)"
    elif [ "${s:-0}" -ge "$least" ]; then ok "$name is on screen ($s% of the screen its colour)"
    else bad "$name on screen? its colour covers $s%"; fi
    by_decoder "$name"
done
check "one Image for all of them" 1 "$(V "pgrep -x atrium-image | wc -l" | tr -d ' ')"
echo "  windows: $(surfs | tr '\n' ';')"

echo "=== the 12 MP JPEG at actual size, fitted again, and back"
focus_image
key 0x50; key 0x50; key 0x50; key 0x50   # Left x4: f-tiny -> e-logo -> d-photo -> c-tall -> b-big
shot 6 image-7-big-fit
s=$(share "$OUT/image-7-big-fit.png" 240 140 20)
[ "${s:-0}" -ge 12 ] && ok "Left four times is the JPEG again ($s%)" || bad "back to the JPEG? orange $s%"
gfit=$(grid_gap "$OUT/image-7-big-fit.png" 240 140 20)
key 0x27 1                       # Ctrl+0
shot 6 image-8-big-actual
gact=$(grid_gap "$OUT/image-8-big-actual.png" 240 140 20)
[ "${gact:-0}" -ge 250 ] && [ "${gact:-0}" -le 262 ] && ok "at actual size its grid is 256 px apart ($gact; fitted $gfit)" || bad "actual size: grid gap $gact (fitted $gfit)"
key 0x26 1                       # Ctrl+9
shot 6 image-9-big-fit-again
g2=$(grid_gap "$OUT/image-9-big-fit-again.png" 240 140 20)
# Fitted, the grid is a sixth of its size or too thin to see (0): either
# way not 256 px apart.
s=$(share "$OUT/image-9-big-fit-again.png" 240 140 20)
[ "${g2:-999}" -lt 200 ] && [ "${s:-0}" -ge 12 ] && ok "fitted again (grid $g2 px, $s% orange)" || bad "fit: grid gap $g2, orange $s%"
key 0x4F                         # Right: the GIF
shot 6 image-10-next
s=$(share "$OUT/image-10-next.png" 40 200 60)
[ "${s:-0}" -ge 3 ] && ok "Right is the GIF ($s%)" || bad "Right: green $s%"

echo "=== a broken PNG"
open_row 6
waitfor 'notice=Opened “g-broken.png” in Image' 20 && ok "Files handed it to Image" || bad "broken: $(trace | cut -c1-260)"
sleep 10
focus_image
shot 4 image-11-broken
by_decoder "the broken PNG"
V "pgrep -x atrium-image >/dev/null" && ok "Image keeps running after the refusal" || bad "Image died: $(V "grep atrium-image $PLOG | tail -3" | tr '\n' ';')"

echo "=== after"
V "pkill -x atrium-image"; sleep 4
check "Image quit: no decoder jail is left" 0 "$(V "jls name | grep -c image-decode" | tr -d ' ')"
check "Image never ran the decoder as itself" 0 "$(V "grep -c 'system worker org.atrium.image-decode .* runs as [^_]' $PLOG" | tr -d ' ')"
FR=$(V "grep -iE 'refus|too large|exceed|budget|drop' /tmp/imo/frescod.log | grep -v FRESCOD_DEV_CAPS | head -3")
[ -z "$FR" ] && ok "frescod refused nothing" || bad "frescod: $FR"
check "no panic" 0 "$(V "grep -c panicked $PLOG /tmp/imo/frescod.log | awk -F: '{s+=\$2} END {print s}'" | tr -d ' ')"
for f in frescod.log scrinium.log wm.log; do get /tmp/imo/$f "$OUT/$f" 2>/dev/null; done
get $PLOG "$OUT/portcullisd.log" 2>/dev/null

echo "=== clean up"
V "pkill -x atrium-image; pkill -f /bin/scrinium; sleep 2; pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; umount $RF/tmp/imo $RF/sock $RF/atrium/sockets/portcullis $RF/atrium/sockets/fresco 2>/dev/null; for m in \$(mount -p | awk '\$2 ~ \"^$RF/\" {print \$2}' | sort -r); do umount -f \$m; done; $JC $JS remove $JF >/dev/null 2>&1; true"
ctl "usb-detach img$RUN" >/dev/null 2>&1 || true
rm -f "$IMG"
echo "image-open: $fails failed"
[ $fails = 0 ]
