#!/bin/sh
# Archive's deeper path (docs/spec/archive.md §16): opened from Files, its
# entries listed through the jailed decoder, Extract into a new folder in
# Documents that Files fills step by step, and Open one file. The real
# Scrinium in its jail (providing the picker) on a headless frescod, a
# limend of this run's own, the real portcullisd starting Archive in its
# own jail and the decoder org.atrium.archive-decode as _archivedec. Runs
# on the HOST of the cloud amd64 VM after vm-automount-check.sh (users,
# jaild, devfs rules, jclient):
#
#   ARCH=amd64 VAAHANA_EXTRA="--xhci" sh scripts/cloud-vm.sh up
#   sh scripts/vm-automount-check.sh
#   sh scripts/vm-archive-check.sh [out-dir]
#   sh scripts/cloud-vm.sh down
#
# Checks:
#   - Archive and the decoder installed and signed; Archive asks for the
#     archive decoder and the picker, and for no files and no network;
#   - a zip double-clicked in Files (the person chose Archive for zips)
#     opens in Archive, in its own jail and uid; the list comes through the
#     decoder as _archivedec: 7 entries, 3 refused (`../evil.txt`,
#     `/abs.txt`, and the link `zlink`, which is never taken out);
#   - Ctrl+E puts up the picker in Documents; "Make folder" makes
#     `a-photos`, and Files fills it: docs/readme.txt, pic.png and run.sh
#     with the archive's bytes, owned by Files' uid in the person's files
#     group (never Archive's), no setuid bit (run.sh is 04755 in the zip),
#     no link, no part file left, nothing outside the folder;
#   - Down, Down, Enter opens pic.png in Image through portcullisd;
#   - a .tar.gz opened from Files is listed too (2 entries, none refused);
#   - when Archive quits no decoder jail is left, and nothing panicked.
# Screenshots land in out-dir. Ends "archive: N ok, M failed" (scripts/lib/gate.sh).
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/scratch/archive-check}
export ARCH=amd64
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
K="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
V() { VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" "$@"; }
get() { scp -q $K -P 2222 "root@localhost:$1" "$2"; }
. "$ROOT/scripts/lib/gate.sh"
gate_begin archive 39
T=/tmp/arc
PLOG=/var/log/atrium/portcullisd-archive.log
logs() {
    for f in frescod.log scrinium.log wm.log limend.log; do get $T/$f "$OUT/$f" 2>/dev/null; done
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
V "pkill -f /bin/scrinium; pkill -x atrium-archive; pkill -x atrium-image; pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; pkill -x limend; pkill -x atrium-limend; for j in \$(jls name | grep '^app-scrinium-a'); do for m in \$(mount -p | awk -v r=/var/lib/atrium/jails/\$j/ 'index(\$2, r)==1 {print \$2}' | sort -r); do umount -f \$m; done; $JC $JS remove \$j >/dev/null; done; true"
sleep 3

echo "=== the archives"
SD=$(mktemp -d)
python3 -I - "$SD" <<'PY'
import io, sys, tarfile, zipfile
from PIL import Image
d = sys.argv[1]
png = io.BytesIO()
Image.new("RGB", (640, 480), (220, 40, 200)).save(png, "PNG")
open(d + "/pic.png", "wb").write(png.getvalue())
z = zipfile.ZipFile(d + "/a-photos.zip", "w", zipfile.ZIP_DEFLATED)
def put(name, data, mode):
    i = zipfile.ZipInfo(name, (2024, 5, 1, 12, 0, 0))
    i.external_attr = mode << 16
    i.create_system = 3
    z.writestr(i, data)
put("docs/", b"", 0o040755)
put("docs/readme.txt", b"hello from the archive\n", 0o100644)
put("pic.png", png.getvalue(), 0o100644)
put("run.sh", b"#!/bin/sh\necho hi\n", 0o104755)   # setuid in the zip
put("zlink", b"../../etc/passwd", 0o120777)        # a link: left out
put("../evil.txt", b"out\n", 0o100644)              # refused
put("/abs.txt", b"abs\n", 0o100644)                 # refused
z.close()
t = tarfile.open(d + "/b-notes.tar.gz", "w:gz")
for n, data in (("one.txt", b"one\n"), ("two.txt", b"two\n")):
    i = tarfile.TarInfo(n); i.size = len(data); i.mode = 0o644
    t.addfile(i, io.BytesIO(data))
t.close()
PY
[ -s "$SD/a-photos.zip" ] && [ -s "$SD/b-notes.tar.gz" ] || die "fixtures"
ok "a zip with a folder, a picture, a setuid script, a link and two bad names; a .tar.gz"

echo "=== cross-build"
xb() { (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || die "build of $1"; }
xb frescod "--bin frescod"
xb scrinium "--bin scrinium"
xb limen "--bin limend"
xb portcullis "-p portcullisd -p portcullis-cli -p opifex --bin portcullisd --bin portcullis --bin opifex"
xb atrium-archive "--bin atrium-archive"
xb atrium-archive-decode ""
xb atrium-image "--bin atrium-image"
xb atrium-image-decode ""
xb forum-wm "--bin forum-wm"
xb forum-ctl "--bin forum-ctl"

echo "=== copy and set up"
B=/var/tmp/arc
V "rm -rf $B; mkdir -p $B; chmod 755 $B"
for b in "frescod/target/$TARGET/release/frescod" "scrinium/target/$TARGET/release/scrinium" "limen/target/$TARGET/release/limend" \
         "portcullis/target/$TARGET/release/portcullisd" "portcullis/target/$TARGET/release/portcullis" "portcullis/target/$TARGET/release/opifex" \
         "atrium-archive/target/$TARGET/release/atrium-archive" "atrium-archive/atrium.toml" \
         "atrium-archive-decode/target/$TARGET/release/atrium-archive-decode" "scripts/archive-decode-bundle.sh" "scripts/archive-bundle.sh" \
         "atrium-image/target/$TARGET/release/atrium-image" "atrium-image-decode/target/$TARGET/release/atrium-image-decode" "scripts/image-decode-bundle.sh" \
         "forum-wm/target/$TARGET/release/forum-wm" "forum-ctl/target/$TARGET/release/forum-ctl"; do
    scp -q $K -P 2222 "$ROOT/$b" root@localhost:$B/ || die "copy $b"
    [ "$(sha256sum "$ROOT/$b" | cut -d' ' -f1)" = "$(V "sha256 -q $B/$(basename $b)")" ] || die "$(basename $b) arrived damaged"
done
scp -q $K -P 2222 "$ROOT/atrium-image/atrium.toml" root@localhost:$B/image.toml || die "copy Image's manifest"
for f in a-photos.zip b-notes.tar.gz pic.png; do scp -q $K -P 2222 "$SD/$f" root@localhost:$B/ || die "copy $f"; done
rm -rf "$SD"
V "mkdir -p /usr/local/share/fonts/ibm-plex"
for f in "$ROOT"/fonts/ibm-plex/*.ttf "$ROOT"/fonts/phosphor/*.ttf; do
  V "test -f /usr/local/share/fonts/ibm-plex/$(basename "$f")" || scp -q $K -P 2222 "$f" root@localhost:/usr/local/share/fonts/ibm-plex/
done
REG=/var/run/atrium/app-registry; APPS=/var/lib/atrium/apps
PSOCK=/atrium/sockets/portcullis/portcullis.sock
RUN=$$
JF=app-scrinium-a$RUN; RF=/var/lib/atrium/jails/$JF
H=$T/home; D=$H/Documents
V 'sh -s' <<EOS
set -e
install -m 0755 $B/portcullisd /usr/local/bin/portcullisd
install -m 0755 $B/portcullis /usr/local/bin/portcullis
install -m 0755 $B/opifex /usr/local/bin/opifex
P=/etc/atrium/jaild.policy.toml
if ! grep -q '^allow_rctl = true' \$P; then
    if grep -q '^allow_rctl' \$P; then sed -i '' 's/^allow_rctl.*/allow_rctl = true/' \$P
    elif grep -q '^\[resource_control\]' \$P; then sed -i '' '/^\[resource_control\]/a\\
allow_rctl = true
' \$P
    else printf '\n[resource_control]\nallow_rctl = true\n' >> \$P; fi
    service atrium-jaild restart >/dev/null 2>&1; sleep 2
fi
mkdir -p /var/run/atrium $APPS/org.atrium.scrinium /var/log/atrium /etc/atrium/publishers
touch $REG
GU=\$(id -u grantfm)
# The picker is a system role: limend takes only org.atrium.scrinium as
# its provider, by registry identity (LIMEN_DEFAULTS names user roles).
sed -i '' "/^\$GU /d" $REG; printf '%s alice org.atrium.scrinium\n' \$GU >> $REG
test -f $APPS/org.atrium.scrinium/atrium.toml.sig || printf '[app]\nid = "org.atrium.scrinium"\nname = "Files"\nversion = "1"\nentry = "bin/scrinium"\n[capabilities]\ngraphics = "fresco"\nremovable-files = true\n' > $APPS/org.atrium.scrinium/atrium.toml
test -f /root/arc-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/arc-key.pem
openssl ec -in /root/arc-key.pem -pubout -out /etc/atrium/publishers/arc-gate.pem 2>/dev/null
for a in org.atrium.archive org.atrium.archive-decode org.atrium.image org.atrium.image-decode; do opifex uninstall \$a >/dev/null 2>&1 || true; done
cd $B
sh archive-decode-bundle.sh $B/atrium-archive-decode /root/arc-key.pem /usr/local/bin/opifex >/dev/null
sh archive-bundle.sh $B/atrium-archive $B/atrium.toml /root/arc-key.pem /usr/local/bin/opifex >/dev/null
sh image-decode-bundle.sh $B/atrium-image-decode /root/arc-key.pem /usr/local/bin/opifex >/dev/null
O=$B/image-bundle; rm -rf \$O; mkdir -p \$O/bin; cp $B/atrium-image \$O/bin/; cp $B/image.toml \$O/atrium.toml
openssl dgst -sha256 -sign /root/arc-key.pem -out \$O/atrium.toml.sig \$O/atrium.toml
opifex install \$O >/dev/null
# alice approves Image (Archive is system-granted by its bundle script),
# and chose Archive for zips and tarballs: her own files.
install -d -o alice -m 0700 /var/db/atrium/alice; chown alice /var/db/atrium/alice
chown alice /var/db/atrium/alice/policy.toml 2>/dev/null || true
su -m alice -c 'portcullis policy grant org.atrium.image' >/dev/null
printf '[chosen]\n"application/zip" = "org.atrium.archive"\n"application/gzip" = "org.atrium.archive"\n' > /var/db/atrium/alice/opens.toml
chown alice /var/db/atrium/alice/opens.toml
# Her Documents, as at login (scrinium.md H1): alice:files-alice 2770,
# and only Files' uid in the group.
pw groupshow files-alice >/dev/null 2>&1 || pw groupadd files-alice
pw groupmod files-alice -m grantfm
rm -rf $T; mkdir -p $D; chmod 777 $T
chown alice:files-alice $D; chmod 2770 $D
install -o alice -g files-alice -m 0660 $B/a-photos.zip $B/b-notes.tar.gz $D/
# Scrinium's jail: its binary, the person's home, the sockets.
mkdir -p $RF/bin $RF$T $RF/home $RF/dev $RF/atrium/sockets/portcullis $RF/atrium/sockets/fresco $RF/atrium/sockets/limen $RF/usr/bin
$JC $JS create $JF $RF >/dev/null
cp $B/scrinium $RF/bin/; cp /usr/bin/env $RF/usr/bin/env
for l in \$(ldd -f '%p\n' $B/scrinium /usr/bin/env | grep '^/') /libexec/ld-elf.so.1; do mkdir -p $RF\$(dirname \$l); cp \$l $RF\$l; done
mount_nullfs $T $RF$T
mount_nullfs $H $RF/home
mkdir -p /atrium/sockets/portcullis /atrium/sockets/limen; rm -f $PSOCK /atrium/sockets/limen/limend.sock
mount_nullfs /atrium/sockets/portcullis $RF/atrium/sockets/portcullis
mount_nullfs /atrium/sockets/limen $RF/atrium/sockets/limen
mkdir -p /atrium/sockets/fresco; chmod 755 /atrium/sockets/fresco; rm -f /atrium/sockets/fresco/fresco.sock
mount_nullfs /atrium/sockets/fresco $RF/atrium/sockets/fresco
: > $PLOG
PORTCULLISD_FRESCO_ACTIVATION=$T/activation.sock daemon -f -o $PLOG /usr/local/bin/portcullisd --socket $PSOCK
sleep 3; test -S $PSOCK
EOS
[ $? = 0 ] && ok "portcullisd, the decoders, Archive and Image installed; Documents alice:files-alice 2770; Scrinium's jail $JF" || die "setup: $(V "tail -3 $PLOG")"
M=$(V "cat $APPS/org.atrium.archive/atrium.toml")
if echo "$M" | grep -q '^decoders *= *\["archive"\]' && echo "$M" | grep -q '^network *= *"none"' && echo "$M" | grep -q '^embeds *= *\["picker"\]'; then ok "Archive asks for the archive decoder, the picker and no network"
else bad "Archive's manifest: $(echo "$M" | grep -E '^(decoders|network|embeds)' | tr '\n' ' ')"; fi
if echo "$M" | grep -v '^#' | grep -qE 'removable-files|documents|home-files|filesystem'; then bad "Archive asks for files"; else ok "and for no files: archives come as descriptors, and Files makes what it extracts"; fi

echo "=== alice logs in; frescod, limend, forum-wm and Files"
V "printf 'alice\n' > /atrium/sockets/ostiarius/active-session; : > /atrium/sockets/ostiarius/session-locked"; sleep 4
V "cd $T && env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG=$T/screen FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK=$T/wm.sock \
   FRESCOD_INPUT_SOCK=$T/inject.sock FRESCOD_ACTIVATION_SOCK=$T/activation.sock FRESCOD_DEV_CAPS=all \
   FRESCOD_INJECT_ACTIVATION=1 FRESCOD_ACTIVATION_UIDS=0 FRESCOD_SLOT_UIDS=0 \
   daemon -f -o $T/frescod.log $B/frescod </dev/null"
i=0; while [ $i -lt 60 ] && ! V "test -S /atrium/sockets/fresco/fresco.sock"; do sleep 2; i=$((i+1)); done
V "chmod 666 $T/*.sock /atrium/sockets/fresco/fresco.sock"
# limend of this run's own: it binds slots on this frescod (as root, which
# FRESCOD_ACTIVATION_UIDS allows) and takes Files (org.atrium.scrinium in
# the registry) as the picker.
V "cd $T && env LIMEN_SOCKET=/atrium/sockets/limen/limend.sock LIMEN_FRESCOD_ACTIVATION=$T/activation.sock \
   daemon -f -o $T/limend.log $B/limend </dev/null"
i=0; while [ $i -lt 20 ] && ! V "test -S /atrium/sockets/limen/limend.sock"; do sleep 1; i=$((i+1)); done
V "test -S /atrium/sockets/limen/limend.sock" && ok "limend up" || die "limend: $(V "tail -3 $T/limend.log" | tr '\n' ';')"
WENV="FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock FRESCO_WM_SOCKET=$T/wm.sock FORUM_CTL_SOCKET=$T/ctl.sock"
V "cd $T && env $WENV daemon -f -o $T/wm.log $B/forum-wm </dev/null"
i=0; while [ $i -lt 20 ] && ! V "test -S $T/ctl.sock"; do sleep 1; i=$((i+1)); done
V "test -S $T/ctl.sock" && ok "forum-wm up" || bad "forum-wm: $(V "tail -3 $T/wm.log" | tr '\n' ';')"
surfs() { V "env FORUM_CTL_SOCKET=$T/ctl.sock $B/forum-ctl surfaces" 2>/dev/null | sed 's/^\*/ /' | awk '$2 == "Document"'; }
files_line() { surfs | sort -n -k1 | head -1; }
newest_line() { surfs | sort -n -k1 | tail -1; }
geom() { echo "$1" | awk '{print $4}' | tr 'x+' '  '; }   # -> W H X Y
SENV="FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock SCRINIUM_HOME=/home SCRINIUM_OPEN=home:documents SCRINIUM_TRACE=1"
V "daemon -f -o $T/scrinium.log jexec -u grantfm $JF env $SENV /bin/scrinium"
inj() { V "printf '%s\n' $(printf "'%s' " "$@") | nc -w 3 -N -U $T/inject.sock" >/dev/null; }
press() { inj "MOVE $1 $2" "BTN 1 1" "BTN 1 0"; sleep ${GAP:-5}; }
double() { inj "MOVE $1 $2" "BTN 1 1" "BTN 1 0" "BTN 1 1" "BTN 1 0"; sleep ${GAP:-5}; }
key() { inj "KEY $1 1 ${2:-0}" "KEY $1 0 ${2:-0}"; sleep ${GAP:-4}; }
shot() { sleep ${1:-4}; rm -f "$OUT/$2.png"; f=$(V "ls -t $T/screen*.png 2>/dev/null | head -1"); [ -n "$f" ] && get "$f" "$OUT/$2.png" 2>/dev/null; [ -s "$OUT/$2.png" ] && echo "  screenshot $2.png" || echo "  (no screenshot for $2)"; }
trace() { V "grep 'scrinium: window:' $T/scrinium.log | tail -1"; }
waitfor() { # pattern [secs]
    i=0; while [ $i -lt ${2:-30} ] && ! V "grep 'scrinium: window:' $T/scrinium.log | tail -1 | grep -q -- '$1'"; do sleep 2; i=$((i+2)); done
    V "grep 'scrinium: window:' $T/scrinium.log | tail -1 | grep -q -- '$1'"
}
logwait() { # file pattern [secs]
    i=0; while [ $i -lt ${3:-30} ] && ! V "grep -q -- '$2' $1"; do sleep 2; i=$((i+2)); done
    V "grep -q -- '$2' $1"
}
focus_line() { id=$(echo "$1" | awk '{print $1}'); [ -n "$id" ] && V "env FORUM_CTL_SOCKET=$T/ctl.sock $B/forum-ctl focus $id" >/dev/null; sleep 2; }
# The row of `name` in Files' list (0 first), from its trace.
row_of() { trace | sed 's/.* entries=\[//; s/\].*//' | tr ',' '\n' | grep -nx -- "$1" | cut -d: -f1 | awk '{print $1 - 1}'; }
open_row() { # row (as vm-image-open-check.sh: rows 30 high under a 48 + 38 top)
    focus_line "$(files_line)"
    set -- $1 $(geom "$(files_line)")
    [ -n "${2:-}" ] || { bad "no Files window: $(surfs | tr '\n' ';')"; return; }
    double $(( $4 + $2 * 3 / 5 )) $(( $5 + 86 + 30 * $1 + 15 ))
}
logwait $T/scrinium.log 'providing picker' 30 && ok "Files provides the picker" || bad "no picker: $(V "tail -3 $T/scrinium.log; tail -3 $T/limend.log" | tr '\n' ';')"
waitfor 'entries=\[a-photos.zip,b-notes.tar.gz\]' 30 && ok "Files shows Documents" || die "Files: $(trace | cut -c1-240) $(V "tail -3 $T/scrinium.log" | tr '\n' ';')"
shot 2 archive-0-files

decodes() { V "grep -c 'system worker org.atrium.archive-decode .* runs as _archivedec' $PLOG" | tr -d ' '; }

echo "=== the zip: opened in Archive"
open_row "$(row_of a-photos.zip)"
i=0; while [ $i -lt 60 ] && ! V "pgrep -x atrium-archive >/dev/null"; do sleep 2; i=$((i+2)); done
V "pgrep -x atrium-archive >/dev/null" && ok "Archive started" || die "no Archive: $(V "tail -5 $PLOG" | tr '\n' ';') $(trace | cut -c1-200)"
check "in its own jail" 1 "$(V "jls name | grep org_atrium_archive | grep -vc decode" | tr -d ' ')"
AU=$(V "ps -axo uid,comm | awk '\$2==\"atrium-archive\" {print \$1}'" | head -1)
GU=$(V "id -u grantfm")
case "$AU" in 5[0-9][0-9][0-9][0-9]) [ "$AU" != "$GU" ] && ok "as its own uid ($AU)" || bad "as Files' uid" ;; *) bad "Archive's uid [$AU]" ;; esac
logwait $PLOG 'atrium-archive: listed' 40 && ok "listed" || bad "no listing: $(V "grep atrium-archive $PLOG | tail -3" | tr '\n' ';')"
check "7 entries, 3 refused (two names, one link)" "atrium-archive: listed 7 entries (3 refused)" "$(V "grep 'atrium-archive: listed' $PLOG | head -1")"
[ "$(decodes)" -ge 1 ] && ok "through the decoder as _archivedec ($(decodes) session)" || bad "no decoder session as _archivedec: $(V "grep -i 'system worker' $PLOG | tail -3" | tr '\n' ';')"
AL=$(newest_line)
set -- $(geom "$AL"); AW=${1:-0}; AH=${2:-0}; AX=${3:-0}; AY=${4:-0}
[ "$AW" -gt 0 ] && ok "Archive's window ${AW}x$AH+$AX+$AY" || bad "Archive's window: $(surfs | tr '\n' ';')"
focus_line "$AL"
shot 4 archive-1-listed

echo "=== Extract into a new folder in Documents"
key 0x08 1                                  # Ctrl+E
logwait $T/scrinium.log 'picker .* for org.atrium.archive' 20 && ok "the picker came up for Archive" || bad "no picker: $(V "grep -E 'archive' $PLOG | tail -3; tail -3 $T/limend.log" | tr '\n' ';')"
i=0; while [ $i -lt 20 ] && ! V "grep 'scrinium: picker [0-9]*: place=' $T/scrinium.log | tail -1 | grep -q 'place=home:documents'"; do sleep 2; i=$((i+2)); done
V "grep 'scrinium: picker [0-9]*: place=' $T/scrinium.log | tail -1 | grep -q 'place=home:documents'" && ok "in Documents" || bad "the picker's place: $(V "grep 'scrinium: picker' $T/scrinium.log | tail -2" | tr '\n' ';')"
shot 3 archive-2-picker
# The picker is a 640 x 440 sheet centred on Archive's window, 48 below
# its top (scrinium.md §4.4); "Make folder" is its last button, 16 from
# the right and 30 above the bottom at its middle.
SX=$(( AX + (AW - 640) / 2 )); SY=$(( AY + 48 ))
press $(( SX + 640 - 66 )) $(( SY + 440 - 30 ))
if ! logwait $T/scrinium.log 'a new folder .* made, filling it' 10; then
    # The list, then Enter: Make folder from the keys.
    press $(( SX + 400 )) $(( SY + 220 )); key 0x28
fi
logwait $T/scrinium.log 'a new folder .* made, filling it' 20 && ok "Files made the folder and fills it" || bad "no folder: $(V "grep 'scrinium: picker' $T/scrinium.log | tail -3" | tr '\n' ';')"
logwait $PLOG 'atrium-archive: \(extracted\|not extracted\)' 60 || true
check "Archive's count" "atrium-archive: extracted 3 files, 1 folders, $(( 23 + $(V "stat -f %z $B/pic.png") + 18 )) bytes; 3 left out, 0 unfinished" "$(V "grep 'atrium-archive: .*extracted' $PLOG | tail -1")"
V "df -k $D | tail -1" | sed 's/^/  Documents disk: /'
logwait $T/scrinium.log 'filled with' 20 && ok "the filling finished ($(V "grep -o 'filled with [0-9]* items' $T/scrinium.log | tail -1"))" || bad "no Finish: $(V "tail -3 $T/scrinium.log" | tr '\n' ';')"
shot 4 archive-3-extracted
X=$D/a-photos
check "docs/readme.txt" "hello from the archive" "$(V "cat $X/docs/readme.txt" 2>/dev/null)"
V "cmp -s $X/pic.png $B/pic.png" && ok "pic.png byte for byte" || bad "pic.png: $(V "ls -la $X" | tr '\n' ';')"
V "test -f $X/run.sh" && ok "run.sh is there" || bad "no run.sh"
check "no setuid or setgid file" "" "$(V "find $X -type f -perm +6000")"
check "no link" "" "$(V "find $X -type l")"
check "no part file left" "" "$(V "find $X -name '.*.part-*'")"
check "made by Files' uid, never Archive's" "$GU" "$(V "stat -f %u $X/docs/readme.txt")"
check "in alice's files group" "files-alice" "$(V "stat -f %Sg $X/docs/readme.txt")"
check "nothing outside" "" "$(V "ls $H/evil.txt $D/evil.txt $T/evil.txt /evil.txt /abs.txt 2>/dev/null; find $D -maxdepth 1 -name '*.txt'")"
AJ=$(V "jls name path | awk '\$1 ~ /org_atrium_archive/ && \$1 !~ /decode/ {print \$2}'" | head -1)
check "and nothing in Archive's jail" "" "$( [ -n "$AJ" ] && V "find $AJ -xdev \( -name evil.txt -o -name abs.txt -o -name readme.txt \) 2>/dev/null")"

echo "=== Open one file"
focus_line "$AL"
key 0x51; key 0x51; key 0x28                # Down, Down (pic.png), Enter
logwait $PLOG 'atrium-archive: an entry' 30 && ok "Archive asked portcullisd" || bad "no open: $(V "grep atrium-archive $PLOG | tail -3" | tr '\n' ';')"
check "it opened in Image" "atrium-archive: an entry opened in Image" "$(V "grep 'atrium-archive: an entry' $PLOG | tail -1")"
i=0; while [ $i -lt 30 ] && ! V "pgrep -x atrium-image >/dev/null"; do sleep 2; i=$((i+2)); done
V "pgrep -x atrium-image >/dev/null" && ok "Image runs" || bad "no Image: $(V "grep -i image $PLOG | tail -3" | tr '\n' ';')"
check "Image in its own jail" 1 "$(V "jls name | grep org_atrium_image | grep -vc decode" | tr -d ' ')"
shot 8 archive-4-opened

echo "=== a .tar.gz from Files"
waitfor 'entries=\[a-photos,a-photos.zip,b-notes.tar.gz\]' 20 && ok "Files shows the new folder" || bad "Files: $(trace | cut -c1-240)"
n0=$(V "grep -c 'atrium-archive: listed' $PLOG" | tr -d ' ')
open_row "$(row_of b-notes.tar.gz)"
i=0; while [ $i -lt 40 ] && [ "$(V "grep -c 'atrium-archive: listed' $PLOG" | tr -d ' ')" -le "$n0" ]; do sleep 2; i=$((i+2)); done
check "2 entries, none refused" "atrium-archive: listed 2 entries (0 refused)" "$(V "grep 'atrium-archive: listed' $PLOG | tail -1")"
shot 4 archive-5-tarball

echo "=== after"
V "pkill -x atrium-archive; pkill -x atrium-image"; sleep 4
check "Archive quit: no decoder jail is left" 0 "$(V "jls name | grep -c archive-decode" | tr -d ' ')"
check "the decoder never ran as Archive" 0 "$(V "grep -c 'system worker org.atrium.archive-decode .* runs as [^_]' $PLOG" | tr -d ' ')"
check "no panic" 0 "$(V "grep -c panicked $PLOG $T/frescod.log $T/scrinium.log $T/limend.log | awk -F: '{s+=\$2} END {print s}'" | tr -d ' ')"
logs

echo "=== clean up"
V "pkill -f /bin/scrinium; sleep 2; pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; pkill -x limend; for m in \$(mount -p | awk '\$2 ~ \"^$RF/\" {print \$2}' | sort -r); do umount -f \$m; done; $JC $JS remove $JF >/dev/null 2>&1; test -z \"\$(mount -p | awk '\$2 ~ \"^$RF/\"')\" && rm -rf $RF; rm -rf $T; true"
gate_end
