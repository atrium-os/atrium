#!/bin/sh
# A persona's folders brought back on a new computer (docs/spec/backup.md
# §15.9-15.12), at the kernel: this tree's tessera_fs.ko booted once in the
# cloud amd64 VM (nextboot), an "old computer" volume whose Personal group
# 101 backs Documents and Pictures up to a backup disk, then a "new
# computer" volume that adopts the same group (GROUP_ADOPT with the old
# key uuid, the key loaded TKEY_LOAD_RESTORED) and makes three empty roots
# waiting for a restore (QUOTA_GROUP_RESTORE). Checks:
#   - the kernel booted with tessera_fs;
#   - a version of the old Documents and Pictures on the disk;
#   - GROUP_ADOPT on the new volume, three roots flagged (GROUP_INFO says
#     restore-root), and QUOTA_GROUP_RESTORE refused for a group the volume
#     made itself (EPERM);
#   - a restore that fails (no such generation) leaves the flag;
#   - Documents restored into its root: the old files read back, the
#     root's owner, mode and domain unchanged, the flag gone;
#   - a second restore into that root refused;
#   - Start fresh on Pictures clears its flag; again is ENOENT; a restore
#     into it is then refused;
#   - after unmount and mount, the restored file still reads, Music still
#     waits and Pictures still doesn't;
#   - no panic.
# Not here: Start fresh while a job holds a root, then the job cancelled
# (the tool's one ioctl can't be held open); horreumd's press end to end.
#
#   ARCH=amd64 VAAHANA_EXTRA="--xhci" sh scripts/cloud-vm.sh up
#   VMDIR=... KERNEL_BIN=... TESSERA_KO=... sh scripts/vm-restore-root-check.sh [out-dir]
#   sh scripts/cloud-vm.sh down
#
# Ends "restore-root: N ok, M failed" (scripts/lib/gate.sh).
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/scratch/restore-root-check}
export ARCH=amd64
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
K="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
V() { VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" "$@"; }
get() { scp -q $K -P 2222 "root@localhost:$1" "$2"; }
put() { scp -q $K -P 2222 "$1" "root@localhost:$2"; }
. "$ROOT/scripts/lib/gate.sh"
gate_begin restore-root 13
T=/tmp/rrc; B=/var/tmp/rrc
OLD=/mnt/rrold; NEW=/mnt/rrnew; BK=/mnt/rrdisk
logs() { get $T-setup.log "$OUT/setup.log" 2>/dev/null; V "dmesg | tail -60" > "$OUT/dmesg.txt" 2>/dev/null; }
die() { logs; gate_abort "$1"; }
mkdir -p "$OUT"

[ -f "${KERNEL_BIN:-}" ] || die "KERNEL_BIN: this tree's ATRIUM-NODEBUG amd64 kernel"
[ -f "${TESSERA_KO:-}" ] || die "TESSERA_KO: this tree's tessera_fs.ko"
CLANG=${CLANG:-$(command -v clang)}
[ -x "$CLANG" ] || die "clang missing"

W=$(mktemp -d)
for t in tessera-keyload tessera-quota-set tessera-backup; do
    "$CLANG" -target x86_64-unknown-freebsd16.0 --sysroot="$SYSROOT" -fuse-ld=lld -O2 -Wall \
        -I"$ROOT/atrium-tessera/core/include" -o "$W/$t" "$ROOT/atrium-tessera/kmod/$t.c" || die "cross-compile $t"
done

echo "=== this tree's module, booted once"
V "mkdir -p /boot/kernel.atrium $B"
put "$KERNEL_BIN" /boot/kernel.atrium/kernel || die "copy the kernel"
put "$TESSERA_KO" /boot/kernel.atrium/tessera_fs.ko || die "copy the module"
V "chmod 555 /boot/kernel.atrium/kernel /boot/kernel.atrium/tessera_fs.ko
   printf 'tessera_fs_load=\"YES\"\nkern.tessera.backup_host=\"1\"\n' > /boot/loader.conf.local
   nextboot -k kernel.atrium >/dev/null && (sleep 1; reboot) >/dev/null 2>&1 &" >/dev/null 2>&1
sleep 20
i=0; while [ $i -lt 300 ] && ! V "true" >/dev/null 2>&1; do sleep 5; i=$((i+5)); done
KB=$(V "sysctl -n kern.bootfile; kldstat -q -n tessera_fs && echo loaded; rm -f /boot/loader.conf.local")
if echo "$KB" | grep -q '^/boot/kernel.atrium/kernel$' && echo "$KB" | grep -q '^loaded$'; then
    ok "booted kernel.atrium with tessera_fs"
else
    die "the kernel: $(echo "$KB" | tr '\n' ' ')"
fi
for t in tessera-keyload tessera-quota-set tessera-backup; do put "$W/$t" $B/ || die "copy $t"; done
rm -rf "$W"

SRC=deadbeef0102030405060708090a0b0c; DSK=cafebabe0102030405060708090a0b0c; NU=feedface0102030405060708090a0b0c
SU=$(V 'sh -s' <<EOS
set -e
exec 3>&1 >$T-setup.log 2>&1
set -x
chmod 755 $B/*
PATH=$B:\$PATH
id alice || pw useradd alice -m -s /bin/sh
rm -rf $T; mkdir -p $T $OLD $NEW $BK; : > $T/mds
for k in vk dk pk nk; do head -c 32 /dev/random > $T/\$k.key; done
# The old computer: Personal group 101 holds Documents and Pictures.
truncate -s 256M $T/old.img; S=/dev/\$(mdconfig -a -t vnode -f $T/old.img); echo \$S >> $T/mds
tessera-keyload load $T/vk.key 11223344556677889900aabbccddeeff $SRC
tessera-keyload format 11223344556677889900aabbccddeeff $SRC \$S
mount -t tessera \$S $OLD
tessera-keyload load-group $T/pk.key a1111111111111111111111111111111 $SRC 101
tessera-keyload group-create $OLD a1111111111111111111111111111111 101
for f in Documents Pictures; do mkdir $OLD/\$f; tessera-quota-set $OLD/\$f 67108864; tessera-keyload quota-group $OLD/\$f 101; done
mkdir -p $OLD/Documents/docs $OLD/Pictures/docs
echo "first words" > $OLD/Documents/docs/b.txt
dd if=/dev/urandom of=$OLD/Documents/docs/a.bin bs=65536 count=4
sha256 -q $OLD/Documents/docs/a.bin > $T/a.sum
echo "a picture" > $OLD/Pictures/docs/b.txt
chown -R alice $OLD/Documents $OLD/Pictures
sync
# The disk, adopting group 101 (its key uuid: the old volume's).
truncate -s 256M $T/disk.img; K2=/dev/\$(mdconfig -a -t vnode -f $T/disk.img); echo \$K2 >> $T/mds
tessera-keyload load $T/dk.key 22223344556677889900aabbccddeeff $DSK
tessera-backup format 22223344556677889900aabbccddeeff $DSK \$K2
mount -t tessera \$K2 $BK
tessera-keyload load-group $T/pk.key a2222222222222222222222222222222 $DSK 101
tessera-backup adopt $BK a2222222222222222222222222222222 101 $SRC
DD=\$(tessera-backup domain $OLD/Documents); DP=\$(tessera-backup domain $OLD/Pictures)
tessera-backup copy $SRC \$DD $DSK
tessera-backup copy $SRC \$DP $DSK
GD=\$(tessera-backup list $DSK 101 \$DD | awk '{print \$2}' | tail -1)
# The old computer is gone; its key stays out of the new one's keyring.
umount $OLD
tessera-keyload drop a1111111111111111111111111111111
# The new computer: its own volume, group 101 adopted with the old key
# uuid from a key brought back by the restore.
truncate -s 256M $T/new.img; N=/dev/\$(mdconfig -a -t vnode -f $T/new.img); echo \$N >> $T/mds
tessera-keyload load $T/nk.key 33223344556677889900aabbccddeeff $NU
tessera-keyload format 33223344556677889900aabbccddeeff $NU \$N
mount -t tessera \$N $NEW
tessera-keyload load-group $T/pk.key a3333333333333333333333333333333 $NU 101 restored
tessera-keyload group-adopt $NEW a3333333333333333333333333333333 101 $SRC
echo "\$DD \$DP \$GD" >&3
EOS
)
set -- $SU
DD=${1:-}; DP=${2:-}; GD=${3:-}
[ -n "$GD" ] && ok "the old Documents ($DD) and Pictures ($DP) have a version on the disk ($GD)" \
    || die "setup: $(V "tail -6 $T-setup.log" | tr '\n' ';')"
ok "the new volume adopted group 101 under the old key uuid"

KL="$B/tessera-keyload"
info() { V "$KL group-info $1 2>&1"; }
R=$(V "PATH=$B:\$PATH; set -x
   for f in Documents Pictures Music; do mkdir $NEW/\$f; tessera-quota-set $NEW/\$f 67108864; tessera-keyload quota-group-restore $NEW/\$f 101 || echo QGR_FAIL; done
   chown alice $NEW/Documents $NEW/Pictures $NEW/Music; chmod 0700 $NEW/Documents
   # A group this volume made itself takes no restore root.
   tessera-keyload load-group $T/nk.key a4444444444444444444444444444444 $NU 102
   tessera-keyload group-create $NEW a4444444444444444444444444444444 102
   mkdir $NEW/Other; tessera-quota-set $NEW/Other 67108864
   tessera-keyload quota-group-restore $NEW/Other 102 2>&1 | grep -q 'not permitted' && echo OWN_REFUSED" 2>&1)
n=0; for f in Documents Pictures Music; do info $NEW/$f | grep -q ' restore-root ' && n=$((n+1)); done
[ $n = 3 ] && ! echo "$R" | grep -q QGR_FAIL && ok "three empty roots wait for a restore (GROUP_INFO restore-root)" \
    || bad "roots waiting $n of 3: $(echo "$R" | grep -v '^+' | tr '\n' ';') $(info $NEW/Documents)"
echo "$R" | grep -q OWN_REFUSED && ok "QUOTA_GROUP_RESTORE refused for a group the volume made itself" \
    || bad "own group: $(echo "$R" | tail -3 | tr '\n' ';')"
BEFORE=$(V "stat -f '%u %p' $NEW/Documents"; info $NEW/Documents | awk '{print $2}')

r=$(V "$B/tessera-backup restore $DSK 101 $DD 999999 $NEW/Documents 2>&1; echo rc=\$?")
echo "$r" | grep -q 'rc=1' && info $NEW/Documents | grep -q ' restore-root ' && ok "a restore that fails (no such generation) leaves the flag" \
    || bad "failed restore: $(echo "$r" | tr '\n' ';') $(info $NEW/Documents)"

r=$(V "$B/tessera-backup restore $DSK 101 $DD $GD $NEW/Documents 2>&1; echo rc=\$?")
words=$(V "cat $NEW/Documents/docs/b.txt; [ \"\$(sha256 -q $NEW/Documents/docs/a.bin)\" = \"\$(cat $T/a.sum)\" ] && echo SUM_OK")
if echo "$r" | grep -q 'rc=0' && echo "$words" | grep -q 'first words' && echo "$words" | grep -q SUM_OK; then
    ok "Documents restored into its root: the old files read back"
else
    bad "restore: $(echo "$r" | tr '\n' ';') read: $(echo "$words" | tr '\n' ';')"
fi
AFTER=$(V "stat -f '%u %p' $NEW/Documents"; info $NEW/Documents | awk '{print $2}')
[ "$BEFORE" = "$AFTER" ] && ! info $NEW/Documents | grep -q restore-root && ok "the root kept its owner, mode and domain ($(echo $AFTER | tr '\n' ' ')); its flag is gone" \
    || bad "before [$(echo $BEFORE | tr '\n' ' ')] after [$(echo $AFTER | tr '\n' ' ')] $(info $NEW/Documents)"
r=$(V "$B/tessera-backup restore $DSK 101 $DD $GD $NEW/Documents 2>&1; echo rc=\$?")
echo "$r" | grep -q 'rc=1' && ok "a second restore into the root is refused" || bad "second restore: $(echo "$r" | tr '\n' ';')"

r=$(V "$KL restore-root-clear $NEW/Pictures 2>&1; $KL restore-root-clear $NEW/Pictures 2>&1; $B/tessera-backup restore $DSK 101 $DP $GD $NEW/Pictures 2>&1; echo rc=\$?")
if echo "$r" | grep -q '^cleared' && echo "$r" | grep -qi 'no such file' && echo "$r" | grep -q 'rc=1' && ! info $NEW/Pictures | grep -q restore-root; then
    ok "Start fresh clears Pictures' flag; again is ENOENT; no restore into it after"
else
    bad "start fresh: $(echo "$r" | tr '\n' ';') $(info $NEW/Pictures)"
fi

r=$(V "umount $NEW && mount -t tessera \$(sed -n 3p $T/mds) $NEW && cat $NEW/Documents/docs/b.txt" 2>&1)
echo "$r" | grep -q 'first words' && ok "after unmount and mount the restored file still reads" || bad "remount: $(echo "$r" | tr '\n' ';')"
info $NEW/Music | grep -q ' restore-root ' && ! info $NEW/Pictures | grep -q restore-root && ok "Music still waits and Pictures still doesn't, from the sealed records" \
    || bad "after mount: Music [$(info $NEW/Music)] Pictures [$(info $NEW/Pictures)]"

n=$(V "dmesg | grep -ci 'panic\|integrity'" | tr -d ' ')
[ "${n:-1}" = 0 ] && ok "no panic and no integrity error in the kernel log" || bad "kernel log: $(V "dmesg | grep -i 'panic\|integrity' | head -3" | tr '\n' ';')"
logs
V "umount $NEW; umount $BK; for m in \$(cat $T/mds); do mdconfig -d -u \${m#/dev/md}; done; rm -rf $T $B" >/dev/null 2>&1
gate_end
