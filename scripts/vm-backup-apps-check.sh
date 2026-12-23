#!/bin/sh
# Backup from the apps (docs/spec/backup.md §14.2, §14.3) against the real
# kernel half: this tree's ATRIUM kernel and tessera_fs.ko booted once in
# the cloud amd64 VM (nextboot), a sealed source volume whose Personal
# folder is alice's Documents, a backup disk that adopted its group, and
# the real horreumd. Settings (Curia) and Files (Scrinium) run on a
# headless frescod as the uids the launch registry gives them, and are
# driven by clicks and keys. Stand-ins answer for portcullisd's backup
# sources, dispensatord's disk list and Sigillum's sheet (yes or no, as
# the check sets it); horreum-vm-check.sh covers horreumd's own rules.
#
#   ARCH=amd64 VAAHANA_EXTRA="--xhci" sh scripts/cloud-vm.sh up
#   VMDIR=... KERNEL_BIN=... TESSERA_KO=... sh scripts/vm-backup-apps-check.sh [out-dir]
#   sh scripts/cloud-vm.sh down
#
# KERNEL_BIN and TESSERA_KO are this tree's ATRIUM-NODEBUG kernel and
# module for amd64 (RUNBOOK §4). The guest boots its own kernel again at
# the next reboot. Checks:
#   - the kernel booted with tessera_fs and kern.tessera.backup_host=1;
#   - horreumd makes the first version of both folders;
#   - Settings' Backup page: Back Up Now reaches horreumd as Settings;
#   - Files' Restore from Backup: refused on the sheet (no folder left),
#     then confirmed: a new "Documents (restored)" in Documents holding the
#     first version's files, the sheet naming that folder;
#   - after the spacing the second version comes; Settings' Delete… on the
#     older one is refused on the sheet (both kept), then confirmed (the
#     older one goes, the newest stays);
#   - nothing panicked, and both apps and horreumd still run.
# Ends "backup-apps: N ok, M failed" (scripts/lib/gate.sh).
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/scratch/backup-apps-check}
export ARCH=amd64
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
K="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
V() { VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" "$@"; }
get() { scp -q $K -P 2222 "root@localhost:$1" "$2"; }
put() { scp -q $K -P 2222 "$1" "root@localhost:$2"; }
. "$ROOT/scripts/lib/gate.sh"
gate_begin backup-apps 17
T=/tmp/hka          # frescod, logs, the stand-ins' run files
HS=/var/db/hkapps   # the stand-ins' directory: root's, no writable ancestor
B=/var/tmp/hka      # binaries
M=/mnt/hksrc; BK=/mnt/hkdisk
# Files' home is the source volume, so Documents is its Personal domain
# (ATRIUM-NODEBUG has no nullfs to mount it elsewhere).
H=$M; D=$H/Documents
HLOG=$T/horreumd.log
logs() {
    for f in frescod.log horreumd.log serve.log curia.log curia2.log scrinium.log; do get $T/$f "$OUT/$f" 2>/dev/null; done
    get $HS/sheets.log "$OUT/sheets.log" 2>/dev/null
}
die() { logs; gate_abort "$1"; }
mkdir -p "$OUT"; rm -f "$OUT"/*.png

python3 -c 'import PIL' 2>/dev/null || die "the host needs python3 with Pillow"
[ -f "${KERNEL_BIN:-}" ] || die "KERNEL_BIN: this tree's ATRIUM-NODEBUG amd64 kernel"
[ -f "${TESSERA_KO:-}" ] || die "TESSERA_KO: this tree's tessera_fs.ko"
strings "$TESSERA_KO" | grep -q 'other folders in the group' || die "TESSERA_KO is older than horreumd's kernel half; rebuild it from this tree"
CLANG=${CLANG:-$(command -v clang)}
[ -x "$CLANG" ] || die "clang missing"

echo "=== cross-build"
xb() { (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || die "build of $1"; }
xb frescod "--bin frescod"
xb curia "--bin curia"
xb scrinium "--bin scrinium"
xb horreum "--bin horreumd --bin backup --example horreum-stand-in"
W=$(mktemp -d)
for t in tessera-keyload tessera-quota-set tessera-backup; do
    "$CLANG" -target x86_64-unknown-freebsd16.0 --sysroot="$SYSROOT" -fuse-ld=lld -O2 -Wall \
        -I"$ROOT/atrium-tessera/core/include" -o "$W/$t" "$ROOT/atrium-tessera/kmod/$t.c" || die "cross-compile $t"
done
ok "frescod, Settings, Files, horreumd and the stand-ins built; the Tessera tools compiled"

echo "=== this tree's kernel, booted once"
V "pkill -x curia; pkill -x scrinium; pkill -x frescod; pkill -x horreumd; pkill -f horreum-stand-in; mkdir -p /boot/kernel.atrium $B; true"
put "$KERNEL_BIN" /boot/kernel.atrium/kernel || die "copy the kernel"
put "$TESSERA_KO" /boot/kernel.atrium/tessera_fs.ko || die "copy the module"
V "chmod 555 /boot/kernel.atrium/kernel /boot/kernel.atrium/tessera_fs.ko
   printf 'tessera_fs_load=\"YES\"\nkern.tessera.backup_host=\"1\"\n' > /boot/loader.conf.local
   nextboot -k kernel.atrium >/dev/null && (sleep 1; reboot) >/dev/null 2>&1 &" >/dev/null 2>&1
sleep 20
i=0; while [ $i -lt 300 ] && ! V "true" >/dev/null 2>&1; do sleep 5; i=$((i+5)); done
# The module and the knob go with this boot only: the next is the guest's own.
KB=$(V "sysctl -n kern.bootfile; kldstat -q -n tessera_fs && echo loaded; sysctl -n kern.tessera.backup_host; rm -f /boot/loader.conf.local")
if echo "$KB" | grep -q '^/boot/kernel.atrium/kernel$' && echo "$KB" | grep -q '^loaded$' && echo "$KB" | grep -qx 1; then
    ok "booted kernel.atrium with tessera_fs and backup_host=1"
else
    die "the kernel: $(echo "$KB" | tr '\n' ' ')"
fi

echo "=== copy and set up"
for f in "frescod/target/$TARGET/release/frescod" "curia/target/$TARGET/release/curia" "scrinium/target/$TARGET/release/scrinium" \
         "horreum/target/$TARGET/release/horreumd" "horreum/target/$TARGET/release/backup" "horreum/target/$TARGET/release/examples/horreum-stand-in"; do
    put "$ROOT/$f" $B/ || die "copy $f"
done
for t in tessera-keyload tessera-quota-set tessera-backup; do put "$W/$t" $B/ || die "copy $t"; done
rm -rf "$W"
V "mkdir -p /usr/local/share/fonts/ibm-plex"
for f in "$ROOT"/fonts/ibm-plex/*.ttf "$ROOT"/fonts/phosphor/*.ttf; do
    V "test -f /usr/local/share/fonts/ibm-plex/$(basename "$f")" || put "$f" /usr/local/share/fonts/ibm-plex/
done
SRC=deadbeef0102030405060708090a0b0c; DSK=cafebabe0102030405060708090a0b0c
SU=$(V 'sh -s' <<EOS
set -e
# fd 3 carries the answer: the daemons started here must not hold it, or
# ssh never sees the end.
exec 3>&1 >$T-setup.log 2>&1
set -x
chmod 755 $B/*
PATH=$B:\$PATH
id alice || pw useradd alice -m -s /bin/sh
pw groupshow files-alice || pw groupadd files-alice
# Settings and Files as the uids the stand-ins' registry names.
id 1101 || pw useradd hkcuria -u 1101 -d /nonexistent -s /usr/sbin/nologin
id 1102 || pw useradd hkfiles -u 1102 -d /nonexistent -s /usr/sbin/nologin
pw groupmod files-alice -m \$(id -un 1102)
rm -rf $T; mkdir -p $T $T/apphome; chmod 755 $T; chmod 1777 $T/apphome
for k in vk dk pk; do head -c 32 /dev/random > $T/\$k.key; done
# The source: sealed, Personal group 101, Documents and the app data.
truncate -s 256M $T/src.img; S=/dev/\$(mdconfig -a -t vnode -f $T/src.img); echo \$S > $T/mds
mkdir -p $M $BK
tessera-keyload load $T/vk.key 11223344556677889900aabbccddeeff $SRC
tessera-keyload format 11223344556677889900aabbccddeeff $SRC \$S
mount -t tessera \$S $M
mkdir -p $D $M/papps
tessera-quota-set $D 134217728; tessera-quota-set $M/papps 67108864
tessera-keyload load-group $T/pk.key a1111111111111111111111111111111 $SRC 101
tessera-keyload group-create $M a1111111111111111111111111111111 101
tessera-keyload quota-group $D 101; tessera-keyload quota-group $M/papps 101
mkdir -p $D/docs
dd if=/dev/urandom of=$D/docs/a.bin bs=65536 count=4
echo "first words" > $D/docs/b.txt
echo "app data" > $M/papps/settings
chown -R alice:files-alice $D; chmod 2770 $D $D/docs
chmod 0660 $D/docs/*
sync
chmod 755 $M
# The disk, adopting group 101.
truncate -s 256M $T/disk.img; K2=/dev/\$(mdconfig -a -t vnode -f $T/disk.img); echo \$K2 >> $T/mds
tessera-keyload load $T/dk.key 22223344556677889900aabbccddeeff $DSK
tessera-backup format 22223344556677889900aabbccddeeff $DSK \$K2
mount -t tessera \$K2 $BK
tessera-keyload load-group $T/pk.key a2222222222222222222222222222222 $DSK 101
tessera-backup adopt $BK a2222222222222222222222222222222 101 $SRC
DOM=\$(tessera-backup domain $D); DOM2=\$(tessera-backup domain $M/papps)
# The stand-ins and horreumd.
rm -rf $HS; mkdir -m 755 $HS
horreum-stand-in setup $HS alice > $T/setup.out 2>&1
grep -q SETUP_OK $T/setup.out
echo no > $HS/sheet
daemon -f -o $T/serve.log horreum-stand-in serve $HS alice \$(id -u alice) $SRC 101 $DSK "\$DOM=Documents" "\$DOM2=.atrium/apps" 3>&-
sleep 1
env HORREUM_SOCKET=$HS/horreum.sock HORREUM_REGISTRY=$HS/registry HORREUM_PORTCULLIS=$HS/portcullis.sock \
    HORREUM_MEDIA=$HS/media.sock HORREUM_SIGILLUM=$HS/sigillum.sock HORREUM_POLICY=$HS/etc/policy.toml HORREUM_APPS=$HS/apps \
    daemon -f -o $HLOG $B/horreumd 3>&-
for i in \$(seq 1 30); do [ -S $HS/horreum.sock ] && break; sleep 1; done
chmod 666 $HS/horreum.sock $HS/media.sock
echo "\$DOM \$DOM2" >&3
EOS
)
set -- $SU
DOM=${1:-}; DOM2=${2:-}
[ -n "$DOM" ] && [ -n "$DOM2" ] && V "test -S $HS/horreum.sock" && ok "a sealed source (Documents = domain $DOM) and a backup disk; horreumd up" \
    || die "setup: $(V "tail -4 $T-setup.log; tail -3 $HLOG" | tr '\n' ';')"
gens() { V "$B/tessera-backup list $DSK 101 $1 2>/dev/null | awk '{print \$2}'" | tr '\n' ' '; }
i=0; while [ $i -lt 90 ] && [ -z "$(gens $DOM)" -o -z "$(gens $DOM2)" ]; do sleep 3; i=$((i+3)); done
G1=$(gens $DOM | awk '{print $1}')
[ -n "$G1" ] && [ -n "$(gens $DOM2)" ] && ok "horreumd made the first version of both folders (Documents at $G1)" \
    || die "no first version: [$(gens $DOM)] [$(gens $DOM2)] $(V "tail -3 $HLOG" | tr '\n' ';')"
# What the second version holds.
V "echo 'second words' > $D/docs/b.txt; sync"

echo "=== frescod"
V "cd $T && env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG=$T/screen FRESCOD_HEADLESS_EVERY_FRAME=1 FRESCOD_SOCK=$T/fresco.sock \
   FRESCOD_WM_SOCK=$T/wm.sock FRESCOD_INPUT_SOCK=$T/inject.sock FRESCOD_ACTIVATION_SOCK=$T/activation.sock FRESCOD_DEV_CAPS=all \
   FRESCOD_INJECT_ACTIVATION=1 FRESCOD_ACTIVATION_UIDS=0 daemon -f -o $T/frescod.log $B/frescod </dev/null"
i=0; while [ $i -lt 60 ] && ! V "test -S $T/fresco.sock"; do sleep 2; i=$((i+2)); done
V "chmod 666 $T/*.sock" || die "frescod: $(V "tail -3 $T/frescod.log" | tr '\n' ';')"
inj() { V "printf '%b' '$1' | nc -w 3 -N -U $T/inject.sock" >/dev/null; }
press() { inj "MOVE $1 $2\nBTN 1 1\nBTN 1 0\n"; sleep ${GAP:-4}; }
# Letters and spaces as HID usages.
typed() {
    s="$1"; out=""
    while [ -n "$s" ]; do
        c="${s%"${s#?}"}"; s="${s#?}"
        case "$c" in
            [a-z]) u=$(( $(printf '%d' "'$c") - 97 + 4 )) ;;
            ' ') u=44 ;;
            *) continue ;;
        esac
        out="${out}KEY $u 1 0\nKEY $u 0 0\n"
    done
    inj "$out"
}
palette() { press 640 700; inj 'KEY 19 1 3\nKEY 19 0 3\n'; sleep 1; typed "$1"; sleep 1; inj 'KEY 40 1\nKEY 40 0\n'; sleep 4; }
shot() { sleep ${1:-3}; rm -f "$OUT/$2.png"; f=$(V "ls -t $T/screen*.png 2>/dev/null | head -1"); [ -n "$f" ] && get "$f" "$OUT/$2.png" 2>/dev/null; [ -s "$OUT/$2.png" ] && echo "  screenshot $2.png" || echo "  (no screenshot for $2)"; }
logwait() { # file pattern [secs]
    i=0; while [ $i -lt ${3:-30} ] && ! V "grep -q -- '$2' $1"; do sleep 2; i=$((i+2)); done
    V "grep -q -- '$2' $1"
}
sheet() { V "echo $1 > $HS/sheet"; }
# The bordered buttons whose left edge is near x in the newest screenshot,
# as "top bottom" lines (Settings' Versions buttons).
buttons_at() {
    python3 -I - "$OUT/$2.png" "$1" <<'PY'
import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert("L")
x = int(sys.argv[2]); w, h = im.size
dark = [any(im.getpixel((c, y)) < 235 for c in range(x - 3, x + 4)) for y in range(h)]
y = 90
while y < h - 40:
    if dark[y]:
        e = y
        while e < h and dark[e]:
            e += 1
        if 20 <= e - y <= 44:
            print(y, e)
        y = e
    y += 1
PY
}
SENV="FRESCO_SOCKET=$T/fresco.sock HOME=$T/apphome"
alive() { V "pgrep -x $1 >/dev/null" && echo yes || echo no; }

echo "=== Settings: Back Up Now"
V "daemon -f -o $T/curia.log su -m hkcuria -c 'env $SENV CURIA_HORREUM_SOCK=$HS/horreum.sock CURIA_MEDIA_SOCK=$HS/media.sock $B/curia' </dev/null"
sleep 8
palette backup
shot 6 backup-1-page
press 1163 68
logwait $HLOG 'uid 1101 (Curia) asked to now: queued' 20 && ok "Settings' Back Up Now reaches horreumd as Settings, and is queued" \
    || bad "Back Up Now: $(V "grep 'asked to' $HLOG | tail -2; tail -2 $T/curia.log" | tr '\n' ';')"
shot 3 backup-2-now
V "pkill -x curia"; sleep 2

echo "=== Files: Restore from Backup"
V "daemon -f -o $T/scrinium.log su -m hkfiles -c 'env $SENV SCRINIUM_HOME=$H SCRINIUM_OPEN=home:documents SCRINIUM_HORREUM_SOCK=$HS/horreum.sock SCRINIUM_TRACE=1 $B/scrinium' </dev/null"
logwait $T/scrinium.log 'entries=\[docs\]' 30 && ok "Files shows Documents (the sealed Personal folder)" \
    || bad "Files doesn't show Documents: $(V "tail -3 $T/scrinium.log" | tr '\n' ';')"
palette restore
shot 4 restore-1-folders
press 640 249                     # the first folder: Documents
shot 4 restore-2-versions
press 856 530                     # Restore… (the newest is picked)
logwait $HLOG 'uid 1102 (Scrinium) asked to restore: refused: not confirmed' 30 \
    && ok "the restore waits on the sheet: refused there" \
    || bad "restore, sheet no: $(V "grep 'asked to' $HLOG | tail -2" | tr '\n' ';')"
check "and no restored folder is left" "" "$(V "ls $D | grep restored")"
shot 3 restore-3-refused
sheet yes
press 856 530
logwait $HLOG 'uid 1102 (Scrinium) asked to restore: restored [1-9]' 60 \
    && ok "confirmed: $(V "grep 'Scrinium) asked to restore: restored' $HLOG | tail -1 | sed 's/.*: //'")" \
    || bad "restore, sheet yes: $(V "grep 'asked to' $HLOG | tail -2; tail -2 $T/scrinium.log" | tr '\n' ';')"
RD="$D/Documents (restored)"
check "the first version's words, in Documents (restored)" "first words" "$(V "cat '$RD/docs/b.txt'" 2>/dev/null)"
V "cmp -s $D/docs/a.bin '$RD/docs/a.bin'" && ok "and its bytes" || bad "a.bin: $(V "ls -la '$RD' '$RD/docs'" 2>&1 | tr '\n' ';')"
V "grep -q 'restore: true, persona: \"personal\", folder: \"Documents\", when: \".*\", into: \"Documents (restored)\"' $HS/sheets.log" \
    && ok "the sheet named the folder it restores into" || bad "the sheet: $(V "tail -2 $HS/sheets.log" | tr '\n' ';')"
shot 3 restore-4-done
V "pkill -x scrinium"
# The control: a folder in Documents that isn't in the person's group.
R=$(V "mkdir -m 0770 $D/notours && chown root:wheel $D/notours && HORREUM_SOCKET=$HS/horreum.sock $B/horreum-stand-in as 1102 restore $DSK $DOM $G1 $D/notours notours 2>&1")
echo "$R" | grep -q "the folder isn't the person's" && [ -z "$(V "ls -A $D/notours")" ] \
    && ok "a folder outside the person's group is refused, and stays empty" || bad "the control: $R"
sheet no

echo "=== the second version"
# Back Up Now is spaced 10 minutes after the last copy.
i=0; while [ $i -lt 780 ] && [ "$(gens $DOM | wc -w)" -lt 2 ]; do sleep 15; i=$((i+15)); done
G=$(gens $DOM)
[ "$(echo $G | wc -w)" -ge 2 ] && ok "the second version came after ${i}s ($G)" || bad "one version after ${i}s: [$G]; $(V "tail -2 $HLOG" | tr '\n' ';')"

echo "=== Settings: Delete… the older version"
V "daemon -f -o $T/curia2.log su -m hkcuria -c 'env $SENV CURIA_HORREUM_SOCK=$HS/horreum.sock CURIA_MEDIA_SOCK=$HS/media.sock $B/curia' </dev/null"
sleep 8
palette backup
shot 6 backup-3-page
set -- $(buttons_at 1086 backup-3-page | head -1)
if [ -n "${1:-}" ]; then
    VC=$(( ($1 + $2) / 2 ))
    press 1110 $VC                # Versions (Documents)
    shot 4 backup-4-versions
    press 1110 $(( VC + 98 ))     # Delete… on the second row (the older one)
    logwait $HLOG 'uid 1101 (Curia) asked to delete a version: refused: not confirmed' 30 \
        && check "Delete… waits on the sheet: refused, both kept" 2 "$(gens $DOM | wc -w | tr -d ' ')" \
        || bad "delete, sheet no: $(V "grep 'asked to' $HLOG | tail -2" | tr '\n' ';')"
    sheet yes
    # The refusal's words above the card move the rows: find them again.
    shot 2 backup-4b-refused
    set -- $(buttons_at 1086 backup-4b-refused | head -1)
    VC=$(( (${1:-0} + ${2:-0}) / 2 ))
    press 1110 $(( VC + 98 ))
    logwait $HLOG 'uid 1101 (Curia) asked to delete a version: done' 30 \
        && check "confirmed: the older version goes, the newest stays" "$(echo $G | awk '{print $1}')" "$(gens $DOM | tr -d ' ')" \
        || bad "delete, sheet yes: $(V "grep 'asked to' $HLOG | tail -2" | tr '\n' ';'); versions [$(gens $DOM)]"
    shot 4 backup-5-deleted
else
    bad "no Versions button found in backup-3-page.png"; bad "(the delete steps did not run)"
fi

echo "=== after"
n=$(V "grep -ci panicked $HLOG $T/curia.log $T/curia2.log $T/scrinium.log $T/frescod.log | awk -F: '{s+=\$2} END {print s}'" | tr -d ' ')
[ "$n" = 0 ] && [ "$(alive horreumd)" = yes ] && [ "$(alive curia)" = yes ] && ok "no panic; horreumd and Settings still run" \
    || bad "panics $n, horreumd $(alive horreumd), Settings $(alive curia): $(V "grep -h -A2 panicked $HLOG $T/*.log | head -4" | tr '\n' ';')"
logs
V "pkill -x curia; pkill -x scrinium; pkill -x frescod; pkill -x horreumd; pkill -f horreum-stand-in; sleep 2
   umount $M; umount $BK
   for m in \$(cat $T/mds); do mdconfig -d -u \${m#/dev/md}; done
   for id in a1111111111111111111111111111111 a2222222222222222222222222222222 11223344556677889900aabbccddeeff 22223344556677889900aabbccddeeff; do $B/tessera-keyload drop \$id >/dev/null 2>&1; done
   rm -rf $HS $T; true" >/dev/null 2>&1
gate_end
