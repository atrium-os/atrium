#!/bin/sh
# Photos' VM check (docs/spec/photos.md, P5): the person's grant of
# `pictures`, the read-only mount, the walk, thumbnails through the system's
# image decoder, Delete through Files' sheet, a revoke, and a Work instance.
# The real portcullisd starts Photos in its own jail; the decoder is
# org.atrium.image-decode as _imagedec; the real Scrinium in its jail
# provides the picker (as org.atrium.scrinium) to a limend of this run's
# own, on a headless frescod with forum-wm. Runs on the HOST of the cloud
# amd64 VM after vm-automount-check.sh (users, jaild, devfs rules, jclient):
#
#   VMDIR=~/atrium-vm-amd64-apps ARCH=amd64 VAAHANA_EXTRA="--xhci" sh scripts/cloud-vm.sh up
#   VMDIR=~/atrium-vm-amd64-apps sh scripts/vm-automount-check.sh
#   VMDIR=~/atrium-vm-amd64-apps sh scripts/vm-photos-check.sh [out-dir]
#   sh scripts/cloud-vm.sh down
#
# alice's Pictures holds three pictures (one with an EXIF date in July
# 2024), a file that only looks like a JPEG (the newest, so it is decoded
# first), and a link to /etc/master.passwd. Checks:
#   - Photos installed and signed, asking for `pictures`, the image decoder
#     and the picker, and for no network and no other files;
#   - alice's grant; Photos in its own jail and uid; its jail's only mount
#     of anything under /home is alice's Pictures, read-only; its process
#     holds her files group for this launch while group(5) never names it;
#     a write into the mount is refused;
#   - the walk finds 4 pictures and leaves the link out; the index ends
#     with 4 pictures, 3 thumbnails and 1 refused, so the hostile file
#     didn't stop the ones after it; the decodes ran as _imagedec, never
#     as Photos, and the three colours are on screen;
#   - `photos list` in Photos' console lists the 4 with the refused one
#     marked, and its July picture under 2024-07;
#   - a picture opened and Delete pressed: Files' sheet in Photos' window,
#     the person's Delete there, and only that file is gone;
#   - after `portcullis policy revoke`, Delete gets Files' refusal sheet
#     (portcullisd's AppHolds says no) and Photos hears only "kept"; the
#     file stays; a new launch is refused until alice allows Photos again;
#   - Photos in Work sees Work's Pictures, and its console's `photos list`
#     names none of Personal's pictures;
#   - no decoder jail is left after Photos quits, and nothing panicked.
# Screenshots and logs land in out-dir. Ends "photos: N ok, M failed".
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/scratch/photos-check}
export ARCH=amd64
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
K="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
V() { VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" "$@"; }
get() { scp -q $K -P 2222 "root@localhost:$1" "$2"; }
. "$ROOT/scripts/lib/gate.sh"
gate_begin photos 41
T=/tmp/pho
PLOG=/var/log/atrium/portcullisd-photos.log
logs() {
    for f in frescod.log scrinium.log wm.log limend.log launch.log launch-2.log launch-work.log; do get $T/$f "$OUT/$f" 2>/dev/null; done
    get $PLOG "$OUT/portcullisd.log" 2>/dev/null
}
die() { logs; gate_abort "$1"; }
mkdir -p "$OUT"
rm -f "$OUT"/*.png

python3 -c 'import PIL' 2>/dev/null || die "the host needs python3 with Pillow"
V 'test -x /root/am/atrium-portcullisd-jclient && id grantfm >/dev/null && id alice >/dev/null' || die "run vm-automount-check.sh first"
V 'pgrep -qf atrium-jaild || service atrium-jaild start; sleep 2; pgrep -qf atrium-jaild' >/dev/null 2>&1 || die "jaild is not running"
JC=/root/am/atrium-portcullisd-jclient; JS=/var/run/atrium/jaild.sock
# What an earlier run left: its apps, daemons and Scrinium's jails.
V "pkill -f /bin/scrinium; pkill -x atrium-photos; pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; pkill -x limend; for j in \$(jls name | grep '^app-scrinium-p'); do for m in \$(mount -p | awk -v r=/var/lib/atrium/jails/\$j/ 'index(\$2, r)==1 {print \$2}' | sort -r); do umount -f \$m; done; $JC $JS remove \$j >/dev/null; done; true"
sleep 3

echo "=== the pictures"
SD=$(mktemp -d)
python3 -I - "$SD" <<'PY'
import sys
from PIL import Image
d = sys.argv[1]
red = Image.new("RGB", (1200, 900), (220, 30, 30))
exif = red.getexif()
exif[306] = "2024:07:14 10:02:00"
exif.get_ifd(0x8769)[36867] = "2024:07:14 10:02:00"
red.save(d + "/a-red.jpg", quality=90, exif=exif)
Image.new("RGB", (800, 600), (30, 200, 60)).save(d + "/b-green.png")
Image.new("RGB", (600, 800), (30, 80, 230)).save(d + "/c-blue.jpg", quality=90)
open(d + "/evil.jpg", "wb").write(b"\xff\xd8\xff\xe1\xff\xff" + b"\xa5" * 4096)
open(d + "/evil2.jpg", "wb").write(b"\xff\xd8\xff\xdb\x00\x02" + b"\x5a" * 4096)
PY
[ -s "$SD/a-red.jpg" ] && [ -s "$SD/evil2.jpg" ] || die "fixtures"
ok "three pictures (one dated July 2024 by EXIF), two hostile files, and a link to come"

echo "=== cross-build"
xb() { (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || die "build of $1"; }
xb frescod "--bin frescod"
xb scrinium "--bin scrinium"
xb limen "--bin limend"
xb portcullis "-p portcullisd -p portcullis-cli -p opifex --bin portcullisd --bin portcullis --bin opifex"
xb atrium-photos "--bin atrium-photos --bin photos"
xb atrium-image-decode ""
xb forum-wm "--bin forum-wm"
xb forum-ctl "--bin forum-ctl"

echo "=== copy and set up"
B=/var/tmp/pho
V "rm -rf $B; mkdir -p $B; chmod 755 $B"
for b in "frescod/target/$TARGET/release/frescod" "scrinium/target/$TARGET/release/scrinium" "limen/target/$TARGET/release/limend" \
         "portcullis/target/$TARGET/release/portcullisd" "portcullis/target/$TARGET/release/portcullis" "portcullis/target/$TARGET/release/opifex" \
         "atrium-photos/target/$TARGET/release/atrium-photos" "atrium-photos/target/$TARGET/release/photos" "atrium-photos/atrium.toml" "scripts/photos-bundle.sh" \
         "atrium-image-decode/target/$TARGET/release/atrium-image-decode" "scripts/image-decode-bundle.sh" \
         "forum-wm/target/$TARGET/release/forum-wm" "forum-ctl/target/$TARGET/release/forum-ctl"; do
    scp -q $K -P 2222 "$ROOT/$b" root@localhost:$B/ || die "copy $b"
    [ "$(sha256sum "$ROOT/$b" | cut -d' ' -f1)" = "$(V "sha256 -q $B/$(basename $b)")" ] || die "$(basename $b) arrived damaged"
done
for f in a-red.jpg b-green.png c-blue.jpg evil.jpg evil2.jpg; do scp -q $K -P 2222 "$SD/$f" root@localhost:$B/ || die "copy $f"; done
rm -rf "$SD"
V "mkdir -p /usr/local/share/fonts/ibm-plex"
for f in "$ROOT"/fonts/ibm-plex/*.ttf "$ROOT"/fonts/phosphor/*.ttf; do
  V "test -f /usr/local/share/fonts/ibm-plex/$(basename "$f")" || scp -q $K -P 2222 "$f" root@localhost:/usr/local/share/fonts/ibm-plex/
done
REG=/var/run/atrium/app-registry; APPS=/var/lib/atrium/apps
PSOCK=/atrium/sockets/portcullis/portcullis.sock
RUN=$$
JF=app-scrinium-p$RUN; RF=/var/lib/atrium/jails/$JF
AH=$(V "pw usershow alice | cut -d: -f9")
[ -n "$AH" ] || die "alice has no home"
P=$AH/Pictures
V 'sh -s' <<EOS
set -e
install -m 0755 $B/portcullisd /usr/local/bin/portcullisd
install -m 0755 $B/portcullis /usr/local/bin/portcullis
install -m 0755 $B/opifex /usr/local/bin/opifex
J=/etc/atrium/jaild.policy.toml
if ! grep -q '^allow_rctl = true' \$J; then
    if grep -q '^allow_rctl' \$J; then sed -i '' 's/^allow_rctl.*/allow_rctl = true/' \$J
    elif grep -q '^\[resource_control\]' \$J; then sed -i '' '/^\[resource_control\]/a\\
allow_rctl = true
' \$J
    else printf '\n[resource_control]\nallow_rctl = true\n' >> \$J; fi
    service atrium-jaild restart >/dev/null 2>&1; sleep 2
fi
mkdir -p /var/run/atrium $APPS/org.atrium.scrinium /var/log/atrium /etc/atrium/publishers
touch $REG
GU=\$(id -u grantfm)
# The picker is a system role: limend takes only org.atrium.scrinium, and
# portcullisd answers AppHolds only to it, both by registry identity.
sed -i '' "/^\$GU /d" $REG; printf '%s alice org.atrium.scrinium\n' \$GU >> $REG
test -f $APPS/org.atrium.scrinium/atrium.toml.sig || printf '[app]\nid = "org.atrium.scrinium"\nname = "Files"\nversion = "1"\nentry = "bin/scrinium"\n[capabilities]\ngraphics = "fresco"\nremovable-files = true\n' > $APPS/org.atrium.scrinium/atrium.toml
test -f /root/pho-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/pho-key.pem
openssl ec -in /root/pho-key.pem -pubout -out /etc/atrium/publishers/pho-gate.pem 2>/dev/null
for a in org.atrium.photos org.atrium.image-decode; do opifex uninstall \$a >/dev/null 2>&1 || true; done
cd $B
sh image-decode-bundle.sh $B/atrium-image-decode /root/pho-key.pem /usr/local/bin/opifex >/dev/null
sh photos-bundle.sh $B/atrium-photos $B/photos $B/atrium.toml /root/pho-key.pem /usr/local/bin/opifex >/dev/null
# alice allows Photos (its Pictures) as on the install sheet; no Work
# persona yet; her policy file is hers.
install -d -o alice -m 0700 /var/db/atrium/alice; chown alice /var/db/atrium/alice
chown alice /var/db/atrium/alice/policy.toml 2>/dev/null || true
su -m alice -c 'portcullis policy revoke org.atrium.photos' >/dev/null 2>&1 || true
su -m alice -c 'portcullis policy grant org.atrium.photos' >/dev/null
PF=/var/db/atrium/alice/policy.toml; sed -i '' '/^\[personas.work\]/,+1d' \$PF
# Her Pictures, as at login: alice:files-alice 2770, Files' uid in the
# group (so Files can delete), the pictures with set times: a hostile
# file newest, then green, the other hostile file, blue; red is dated by
# its EXIF.
pw groupshow files-alice >/dev/null 2>&1 || pw groupadd files-alice
pw groupmod files-alice -m grantfm
rm -rf $P; mkdir -p $P/2024
chown -R alice:files-alice $P; chmod 2770 $P $P/2024
install -o alice -g files-alice -m 0660 $B/a-red.jpg $P/2024/
install -o alice -g files-alice -m 0660 $B/b-green.png $B/c-blue.jpg $B/evil.jpg $B/evil2.jpg $P/
# evil2.jpg comes between green and blue, never the first picture of a
# decoder session, so its refusal is asked again in a fresh one (P3-L1).
touch -t 202612190900 $P/c-blue.jpg; touch -t 202612200900 $P/evil2.jpg; touch -t 202612210900 $P/b-green.png; touch -t 202612220900 $P/evil.jpg
ln -s /etc/master.passwd $P/link.jpg
# Photos' own data from an earlier run goes: this run's index is new.
rm -rf $AH/.atrium/apps/org.atrium.photos* $AH/.atrium/persona-apps/*/org.atrium.photos* 2>/dev/null || true
rm -rf $T; mkdir -p $T; chmod 777 $T
install -d -m 0755 /atrium/sockets/forum-status
# Scrinium's jail: its binary, alice's home at /home, the sockets.
mkdir -p $RF/bin $RF$T $RF/home $RF/dev $RF/atrium/sockets/portcullis $RF/atrium/sockets/fresco $RF/atrium/sockets/limen $RF/usr/bin
$JC $JS create $JF $RF >/dev/null
cp $B/scrinium $RF/bin/; cp /usr/bin/env $RF/usr/bin/env
for l in \$(ldd -f '%p\n' $B/scrinium /usr/bin/env | grep '^/') /libexec/ld-elf.so.1; do mkdir -p $RF\$(dirname \$l); cp \$l $RF\$l; done
mount_nullfs $T $RF$T
mount_nullfs $AH $RF/home
mkdir -p /atrium/sockets/portcullis /atrium/sockets/limen; rm -f $PSOCK /atrium/sockets/limen/limend.sock
mount_nullfs /atrium/sockets/portcullis $RF/atrium/sockets/portcullis
mount_nullfs /atrium/sockets/limen $RF/atrium/sockets/limen
mkdir -p /atrium/sockets/fresco; chmod 755 /atrium/sockets/fresco; rm -f /atrium/sockets/fresco/fresco.sock
mount_nullfs /atrium/sockets/fresco $RF/atrium/sockets/fresco
: > $PLOG
PORTCULLISD_FRESCO_ACTIVATION=$T/activation.sock daemon -f -o $PLOG /usr/local/bin/portcullisd --socket $PSOCK
sleep 3; test -S $PSOCK
EOS
[ $? = 0 ] && ok "portcullisd, the decoder and Photos installed; alice's Pictures; Scrinium's jail $JF" || die "setup: $(V "tail -3 $PLOG")"
M=$(V "cat $APPS/org.atrium.photos/atrium.toml")
if echo "$M" | grep -q '^pictures *= *true' && echo "$M" | grep -q '^decoders *= *\["image"\]' && echo "$M" | grep -q '^network *= *"none"' && echo "$M" | grep -q '^embeds *= *\["picker"\]'; then
    ok "Photos asks for pictures, the image decoder, the picker and no network"
else bad "Photos' manifest: $(echo "$M" | grep -E '^(pictures|decoders|network|embeds)' | tr '\n' ' ')"; fi
if echo "$M" | grep -v '^#' | grep -qE 'removable-files|documents|home-files|filesystem'; then bad "Photos asks for other files"; else ok "and for no other files"; fi
G=$(V "su -m alice -c 'portcullis policy show org.atrium.photos'" 2>&1)
echo "$G" | grep -q 'manifest_hash' && echo "$G" | grep -q 'pictures' && ok "alice allowed Photos its Pictures" || bad "alice's grant: $(echo "$G" | tr '\n' ' ' | cut -c1-200)"

echo "=== alice logs in; frescod, limend, forum-wm and Files"
V "printf 'alice\n' > /atrium/sockets/ostiarius/active-session; : > /atrium/sockets/ostiarius/session-locked"; sleep 4
V "cd $T && env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG=$T/screen FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK=$T/wm.sock \
   FRESCOD_INPUT_SOCK=$T/inject.sock FRESCOD_ACTIVATION_SOCK=$T/activation.sock FRESCOD_DEV_CAPS=all \
   FRESCOD_INJECT_ACTIVATION=1 FRESCOD_ACTIVATION_UIDS=0 FRESCOD_SLOT_UIDS=0 \
   daemon -f -o $T/frescod.log $B/frescod </dev/null"
i=0; while [ $i -lt 60 ] && ! V "test -S /atrium/sockets/fresco/fresco.sock"; do sleep 2; i=$((i+1)); done
V "chmod 666 $T/*.sock /atrium/sockets/fresco/fresco.sock"
V "cd $T && env LIMEN_SOCKET=/atrium/sockets/limen/limend.sock LIMEN_FRESCOD_ACTIVATION=$T/activation.sock \
   daemon -f -o $T/limend.log $B/limend </dev/null"
i=0; while [ $i -lt 20 ] && ! V "test -S /atrium/sockets/limen/limend.sock"; do sleep 1; i=$((i+1)); done
V "test -S /atrium/sockets/limen/limend.sock" || die "limend: $(V "tail -3 $T/limend.log" | tr '\n' ';')"
WENV="FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock FRESCO_WM_SOCKET=$T/wm.sock FORUM_CTL_SOCKET=$T/ctl.sock"
V "cd $T && env $WENV daemon -f -o $T/wm.log $B/forum-wm </dev/null"
i=0; while [ $i -lt 20 ] && ! V "test -S $T/ctl.sock"; do sleep 1; i=$((i+1)); done
V "test -S $T/ctl.sock" || die "forum-wm: $(V "tail -3 $T/wm.log" | tr '\n' ';')"
surfs() { V "env FORUM_CTL_SOCKET=$T/ctl.sock $B/forum-ctl surfaces" 2>/dev/null | sed 's/^\*/ /' | awk '$2 == "Document"'; }
newest_line() { surfs | sort -n -k1 | tail -1; }
geom() { echo "$1" | awk '{print $4}' | tr 'x+' '  '; }   # -> W H X Y
SENV="FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock SCRINIUM_HOME=/home SCRINIUM_OPEN=home:pictures SCRINIUM_TRACE=1"
V "daemon -f -o $T/scrinium.log jexec -u grantfm $JF env $SENV /bin/scrinium"
inj() { V "printf '%s\n' $(printf "'%s' " "$@") | nc -w 3 -N -U $T/inject.sock" >/dev/null; }
press() { inj "MOVE $1 $2" "BTN 1 1" "BTN 1 0"; sleep ${GAP:-5}; }
key() { inj "KEY $1 1 ${2:-0}" "KEY $1 0 ${2:-0}"; sleep ${GAP:-4}; }
shot() { sleep ${1:-4}; rm -f "$OUT/$2.png"; f=$(V "ls -t $T/screen*.png 2>/dev/null | head -1"); [ -n "$f" ] && get "$f" "$OUT/$2.png" 2>/dev/null; [ -s "$OUT/$2.png" ] && echo "  screenshot $2.png" || echo "  (no screenshot for $2)"; }
logwait() { # file pattern [secs]
    i=0; while [ $i -lt ${3:-30} ] && ! V "grep -q -- '$2' $1"; do sleep 2; i=$((i+2)); done
    V "grep -q -- '$2' $1"
}
count() { V "grep -c -- '$2' $1" | tr -d ' '; }
focus_line() { id=$(echo "$1" | awk '{print $1}'); [ -n "$id" ] && V "env FORUM_CTL_SOCKET=$T/ctl.sock $B/forum-ctl focus $id" >/dev/null; sleep 2; }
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
print(hit * 1000 // max(n, 1))
PY
}
logwait $T/scrinium.log 'providing picker' 30 || die "Files provides no picker: $(V "tail -3 $T/scrinium.log; tail -3 $T/limend.log" | tr '\n' ';')"
decodes() { V "grep -c 'system worker org.atrium.image-decode .* runs as _imagedec' $PLOG" | tr -d ' '; }

echo "=== Photos, in Personal"
# Through alice's grant: --no-prompt would grant the whole manifest.
V "daemon -f -o $T/launch.log su -m alice -c 'portcullis launch org.atrium.photos' </dev/null"
i=0; while [ $i -lt 60 ] && ! V "pgrep -x atrium-photos >/dev/null"; do sleep 2; i=$((i+2)); done
PID=$(V "pgrep -x atrium-photos | head -1")
[ -n "$PID" ] && ok "Photos started" || die "no Photos: $(V "tail -3 $T/launch.log; grep -iE 'refus|error' $PLOG | tail -3" | tr '\n' ';')"
PJ=$(V "ps -o jid= -p $PID" | tr -d ' '); PU=$(V "ps -o uid= -p $PID" | tr -d ' ')
PROOT=$(V "jls -j $PJ path" 2>/dev/null); GU=$(V "id -u grantfm"); ALICE=$(V "id -u alice")
case "$PU" in ''|0|"$ALICE"|"$GU") bad "Photos' uid [$PU] jail [$PJ]" ;; *) ok "in jail $PJ as its own uid ($PU)" ;; esac
HM=$(V "mount -p | awk -v r=$PROOT/ 'index(\$2, r)==1 && \$1 ~ \"^(/usr)?/home/\"'")
check "its jail's only mount from /home is alice's Pictures" "$P $PROOT/atrium/home/Pictures" "$(echo "$HM" | awk '{print $1, $2}' | tr '\n' ';' | sed 's/;$//')"
echo "$HM" | awk '{print $4}' | tr ',' '\n' | grep -qx ro && ok "read-only ($(echo "$HM" | awk '{print $4}'))" || bad "the mount's options: $(echo "$HM" | awk '{print $4}')"
FG=$(V "pw groupshow files-alice | cut -d: -f3")
# procstat -s: the last field is the groups, comma-separated.
PG=$(V "procstat -s $PID" | awk 'NR > 1 {print $NF}' | tr ',' '\n')
case "$FG" in ''|*[!0-9]*) bad "files-alice's gid [$FG]" ;;
  *) echo "$PG" | grep -qx "$FG" && ok "the process holds files-alice ($FG) for this launch" || bad "Photos' groups: $(echo "$PG" | tr '\n' ',')" ;; esac
PN=$(V "id -nu $PU")
if [ -z "$PN" ]; then bad "Photos' account name for uid $PU"
elif V "pw groupshow files-alice" | cut -d: -f4 | tr ',' '\n' | grep -qx "$PN"; then bad "group(5) names Photos ($PN) in files-alice"
else ok "and group(5) never names it ($PN)"; fi
# The jail (the bundle) has no shell: root writes through the jail's
# mount point, which a read-only mount refuses whoever asks.
# EROFS comes from the mount itself, for every uid: root refused there
# means the app's uid is refused too (the bundle jail has no shell).
W=$(V "sh -c 'echo x > $PROOT/atrium/home/Pictures/written.jpg' 2>&1; test -e $P/written.jpg && echo WROTE")
case "$W" in *WROTE*) bad "Photos wrote into Pictures" ;; *"Read-only file system"*) ok "a write into the mount is refused (EROFS)" ;; *) bad "the write: [$W]" ;; esac

logwait $T/launch.log 'atrium-photos: walked Pictures' 60 && ok "walked" || bad "no walk: $(V "tail -3 $T/launch.log" | tr '\n' ';')"
WK=$(V "grep 'atrium-photos: walked Pictures' $T/launch.log | tail -1")
case "$WK" in *": 5 pictures, "[1-9]*" left out"*) ok "5 pictures, the link left out ($WK)" ;; *) bad "the walk: $WK" ;; esac
logwait $T/launch.log 'index saved: .* 0 to go' 120 || true
check "the index: 3 thumbnails, both hostile files refused, the ones after them done" "atrium-photos: index saved: 5 pictures, 3 thumbnails, 2 refused by the decoder, 0 to go" "$(V "grep 'index saved' $T/launch.log | tail -1")"
# Photos decodes the pictures in view first, in walk order before its
# window is laid out, so whether evil.jpg opens a session varies; evil2.jpg
# never does. At least one refusal is asked again, and at most one per
# hostile file: a fresh session's refusal is believed.
AG=$(count $T/launch.log 'a refusal asked again in a fresh decoder session')
case "$AG" in 1|2) ok "a mid-session refusal was asked again in a fresh session, $AG of 2 (P3-L1)" ;; *) bad "refusals asked again: [$AG], want 1 or 2 (P3-L1)" ;; esac
[ "$(decodes)" -ge 2 ] && ok "decoded as _imagedec ($(decodes) sessions: the fresh one too)" || bad "no decoder session as _imagedec: $(V "grep -i 'system worker' $PLOG | tail -3" | tr '\n' ';')"
check "the decoder never ran as Photos" 0 "$(V "grep -c 'system worker org.atrium.image-decode .* runs as [^_]' $PLOG" | tr -d ' ')"
PL=$(newest_line); set -- $(geom "$PL"); PW=${1:-0}; PH=${2:-0}; PX=${3:-0}; PY=${4:-0}
[ "$PW" -gt 0 ] && ok "Photos' window ${PW}x$PH+$PX+$PY" || bad "Photos' window: $(surfs | tr '\n' ';')"
focus_line "$PL"
shot 6 photos-0-timeline
R=$(share "$OUT/photos-0-timeline.png" 220 30 30); Gr=$(share "$OUT/photos-0-timeline.png" 30 200 60); Bl=$(share "$OUT/photos-0-timeline.png" 30 80 230)
[ "${R:-0}" -ge 5 ] && [ "${Gr:-0}" -ge 5 ] && [ "${Bl:-0}" -ge 5 ] && ok "red, green and blue tiles on screen (‰ $R $Gr $Bl)" || bad "tiles on screen? ‰ red $R green $Gr blue $Bl"

echo "=== photos in Photos' console"
CHOME=$(V "procstat -e $PID" | tr ' ' '\n' | sed -n 's/^HOME=//p' | head -1)
PC() { V "env HOME=$CHOME jexec -u $PN $PJ /bin/photos $*" 2>&1; }
L=$(PC list)
check "photos list: 5 lines" 5 "$(echo "$L" | grep -c .)"
check "the hostile files marked" 2 "$(echo "$L" | grep -c 'evil.*not a picture the decoder shows')"
check "photos list 2024-07: the EXIF-dated picture" "2024/a-red.jpg" "$(PC list 2024-07 | awk -F'\t' '{print $3}')"

echo "=== Delete a picture through Files"
# Newest first, one month heading (40) under the header (38) and padding
# (16): the first row of 160 pt tiles, 4 apart. Tile 0 is evil.jpg, 1
# b-green.png, 2 evil2.jpg, 3 c-blue.jpg; red is in July 2024's row below.
tile() { focus_line "$(newest_line)"; press $(( PX + 16 + $1 * 164 + 80 )) $(( PY + 38 + 16 + 40 + 80 )); }
# Files' sheet in Photos' window: 640 x 440, centred, 48 below the top;
# its right button (Delete, or Close on a refusal) 100 from the right,
# 46 from the bottom, 84 wide.
SX=$(( PX + (PW - 640) / 2 )); SY=$(( PY + 48 ))
sheet_button() { press $(( SX + 640 - 58 )) $(( SY + 440 - 30 )); }
tile 1
key 0x4C                                     # Delete
logwait $T/scrinium.log 'asking whether to delete a file for uid' 20 && ok "Files asks the person, in its own sheet" || bad "no sheet: $(V "grep -E 'picker' $T/scrinium.log | tail -3" | tr '\n' ';')"
check "not a refusal" 0 "$(count $T/scrinium.log 'asking whether to delete a file .*(refused)')"
shot 3 photos-1-sheet
sheet_button
logwait $T/scrinium.log "deleted a file on the person.s press" 20 && ok "Files deleted on the person's press" || bad "no delete: $(V "grep picker $T/scrinium.log | tail -3" | tr '\n' ';')"
logwait $T/launch.log 'Files deleted a picture' 10 && ok "Photos heard it" || bad "Photos: $(V "tail -2 $T/launch.log" | tr '\n' ';')"
check "only b-green.png is gone" "2024 c-blue.jpg evil.jpg evil2.jpg link.jpg" "$(V "ls $P" | tr '\n' ' ' | sed 's/ $//')"
shot 4 photos-2-deleted

echo "=== after a revoke, Files refuses"
sleep 12                                     # Files' rest after a sheet (10 s)
V "su -m alice -c 'portcullis policy revoke org.atrium.photos'" >/dev/null 2>&1
G=$(V "su -m alice -c 'portcullis policy show org.atrium.photos'" 2>&1)
echo "$G" | grep -q manifest_hash && bad "the grant is still there: $(echo "$G" | head -2 | tr '\n' ' ')" || ok "alice took Photos' grant back"
n0=$(count $T/scrinium.log 'asking whether to delete a file .*(refused)')
key 0x29; sleep 2                            # Escape: the timeline again
tile 2                                       # c-blue.jpg now
key 0x4C
i=0; while [ $i -lt 20 ] && [ "$(count $T/scrinium.log 'asking whether to delete a file .*(refused)')" -le "$n0" ]; do sleep 2; i=$((i+2)); done
[ "$(count $T/scrinium.log 'asking whether to delete a file .*(refused)')" -gt "$n0" ] && ok "Files' sheet refuses" || bad "no refusal: $(V "grep picker $T/scrinium.log | tail -3" | tr '\n' ';')"
check "because portcullisd says Photos no longer holds pictures in Personal" 1 "$(count $PLOG "AppHolds: uid $PU (personal) pictures: no")"
shot 3 photos-3-refused
sheet_button                                 # Close
logwait $T/launch.log 'the person kept the picture' 15 && ok "Photos hears only that the picture was kept" || bad "Photos: $(V "tail -2 $T/launch.log" | tr '\n' ';')"
V "test -f $P/c-blue.jpg" && ok "c-blue.jpg stays" || bad "c-blue.jpg was deleted"
V "pkill -x atrium-photos"; sleep 4
V "daemon -f -o $T/launch-2.log su -m alice -c 'portcullis launch org.atrium.photos' </dev/null"; sleep 12
if V "pgrep -x atrium-photos >/dev/null"; then bad "Photos started again without alice's grant"
elif V "grep -qiE 'approv|not allowed|no grant|not yet granted|refus' $T/launch-2.log"; then ok "a new launch is refused without her grant ($(V "tail -1 $T/launch-2.log" | cut -c1-120))"
else bad "the launch didn't start, but said no refusal: $(V "tail -2 $T/launch-2.log" | tr '\n' ';')"; fi
check "Photos quit: no decoder jail is left" 0 "$(V "jls name | grep -c image-decode" | tr -d ' ')"

echo "=== Photos in Work"
V "su -m alice -c 'portcullis policy grant org.atrium.photos'" >/dev/null
# portcullisd keeps her policy cached: it rereads it on reload.
V "PF=/var/db/atrium/alice/policy.toml; printf '[personas.work]\ncolour = \"blue\"\n' >> \$PF; su -m alice -c 'portcullis daemon reload' >/dev/null"
wlaunch() { V "daemon -f -o $T/launch-work.log su -m alice -c 'portcullis launch --persona work org.atrium.photos' </dev/null"; }
# The first launch makes Work's Pictures; a picture of Work's own goes in,
# and Photos starts again to walk it.
WP=$AH/.atrium/personas/work/Pictures
wlaunch
i=0; while [ $i -lt 60 ] && ! V "pgrep -x atrium-photos >/dev/null"; do sleep 2; i=$((i+2)); done
V "test -d $WP && install -o alice -g \$(stat -f %g $WP) -m 0660 $B/b-green.png $WP/w-work.png; pkill -x atrium-photos"; sleep 4
wlaunch
i=0; while [ $i -lt 60 ] && ! V "pgrep -x atrium-photos >/dev/null"; do sleep 2; i=$((i+2)); done
WPID=$(V "pgrep -x atrium-photos | head -1")
[ -n "$WPID" ] && ok "Photos started in Work" || bad "no Photos in Work: $(V "tail -3 $T/launch-work.log; grep -iE 'refus|error' $PLOG | tail -3" | tr '\n' ';')"
if [ -n "$WPID" ]; then
    WJ=$(V "ps -o jid= -p $WPID" | tr -d ' '); WU=$(V "ps -o uid= -p $WPID" | tr -d ' ')
    WROOT=$(V "jls -j $WJ path" 2>/dev/null); WN=$(V "id -nu $WU")
    WM=$(V "mount -p | awk -v r=$WROOT/ 'index(\$2, r)==1 && \$1 ~ \"^(/usr)?/home/\" {print \$1}'")
    check "its only /home mount is Work's Pictures" "$WP" "$WM"
    logwait $T/launch-work.log 'atrium-photos: walked Pictures' 40 || true
    WHOME=$(V "procstat -e $WPID" | tr ' ' '\n' | sed -n 's/^HOME=//p' | head -1)
    WL=$(V "env HOME=$WHOME jexec -u $WN $WJ /bin/photos list" 2>&1)
    check "Work's photos list has Work's picture" 1 "$(echo "$WL" | grep -c 'w-work.png')"
    check "and names none of Personal's" 0 "$(echo "$WL" | grep -cE 'red|green|blue|evil')"
else
    bad "Work's mount: no instance"; bad "Work's list: no instance"; bad "Work's list: no instance"
fi

echo "=== after"
V "pkill -x atrium-photos"; sleep 4
check "no decoder jail is left" 0 "$(V "jls name | grep -c image-decode" | tr -d ' ')"
check "no panic" 0 "$(V "grep -c panicked $PLOG $T/frescod.log $T/scrinium.log $T/limend.log $T/launch.log $T/launch-work.log 2>/dev/null | awk -F: '{s+=\$2} END {print s}'" | tr -d ' ')"
logs

echo "=== clean up"
V "pkill -f /bin/scrinium; sleep 2; pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; pkill -x limend; for m in \$(mount -p | awk '\$2 ~ \"^$RF/\" {print \$2}' | sort -r); do umount -f \$m; done; $JC $JS remove $JF >/dev/null 2>&1; test -z \"\$(mount -p | awk '\$2 ~ \"^$RF/\"')\" && rm -rf $RF; PF=/var/db/atrium/alice/policy.toml; sed -i '' '/^\[personas.work\]/,+1d' \$PF; rm -rf $T; true"
gate_end
