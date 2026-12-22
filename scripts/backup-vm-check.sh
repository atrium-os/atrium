#!/bin/sh
# backup-vm-check.sh: the B1 kernel half of Backup (docs/spec/backup.md §12)
# in a disposable arm64 HVF Vaahana guest, on ATRIUM-NODEBUG with this
# tree's tessera_fs.ko preloaded and kern.tessera.backup_host=1:
#   - a sealed source volume with a Personal key group, and a backup disk
#     (TESSERA_FEATURE_BACKUP) that adopts the group
#   - BK_COPY twice (the second copies fewer blobs), BK_LIST, GC on the disk
#     keeps both versions, BK_RETIRE refuses the newest and drops the oldest
#   - BK_RESTORE refuses a descriptor with more than CAP_FSTAT, a folder
#     that isn't empty and a folder of another group; restores the version
#     into an empty folder: same bytes, setuid gone, the fifo dropped, the
#     hard link kept, the symlink's target, the descriptor consumed; the
#     restore survives a remount and a GC pass on the source; a dup of the
#     folder's descriptor (CAP_FSTAT only) can't open or stat what was
#     restored; a put failing
#     halfway (kern.tessera.backup_restore_fail_at) leaves the folder empty
# Once, set KERNEL_BIN to a WITNESS kernel: the restore takes the folder's
# vnode lock and then the flush gate, as vop_mkdir does.
#
# Usage, after building the kernel and tessera_fs.ko from this tree for the
# guest's architecture (ask the coordinator before booting):
#   sh scripts/backup-vm-check.sh                      # arm64 HVF on Apple Silicon
#   ARCH=amd64 KERNEL_BIN=... TESSERA_KO=... BASE_RAW=... \
#       sh scripts/backup-vm-check.sh                  # x86-64 Linux, KVM (`--accel auto`)
# ARCH defaults to the host's. On Linux the clone is `cp --reflink=auto`.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
. "$ROOT/scripts/lib/vaahana-env.sh"

HOST_OS="$(uname -s)"
HOST_ARCH="$(uname -m)"
case "${ARCH:-$HOST_ARCH}" in
    arm64|aarch64) ARCH=aarch64 ;;
    amd64|x86_64)  ARCH=amd64 ;;
    *) echo "backup-vm-check: ARCH must be aarch64 or amd64" >&2; exit 2 ;;
esac
VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}"
if [ "$ARCH" = aarch64 ]; then
    VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi.fd)}"
    BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
    KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/atrium-vm/klp-obj}"
    KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG}"
    USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot}"
    XTARGET=aarch64-unknown-freebsd16.0
else
    VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi-x86.fd)}"
    BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-amd64/base.raw}"
    KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/obj}"
    KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/amd64.amd64/sys/ATRIUM-NODEBUG}"
    USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot-amd64}"
    XTARGET=x86_64-unknown-freebsd16.0
fi
KERNEL_BIN="${KERNEL_BIN:-$KLP_KERNEL_OBJ/kernel}"
TESSERA_KO="${TESSERA_KO:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-tessera/kmod/tessera_fs.ko}"
if [ "$HOST_OS" = Darwin ]; then
    CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
    VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
else
    CLANG="${CLANG:-$(command -v clang || true)}"
    VAAHANA_LOCK="${VAAHANA_LOCK:-/tmp/vaahana-heavy.lock}"
fi
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/backup-vm-check-$ARCH}"

# host + stage + 16 guest checks + poweroff
gate_begin backup-vm-check 21

if [ "$ARCH" = aarch64 ]; then
    [ "$HOST_OS" = Darwin ] && [ "$HOST_ARCH" = arm64 ] \
        || gate_abort "arm64 guests need Apple Silicon macOS (HVF)"
else
    [ "$HOST_ARCH" = x86_64 ] || [ "$HOST_OS" = Darwin ] \
        || gate_abort "amd64 guests need an x86-64 host (KVM) or macOS"
    if [ "$HOST_OS" = Linux ]; then
        [ -r /dev/kvm ] && [ -w /dev/kvm ] \
            || gate_abort "/dev/kvm not usable by this user (TCG would take hours)"
    fi
fi
[ -x "$VAAHANA_BIN" ] || gate_abort "vaahana missing: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "uefi missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] || gate_abort "KERNEL_BIN missing: $KERNEL_BIN"
[ -f "$TESSERA_KO" ] || gate_abort "TESSERA_KO missing: $TESSERA_KO"
[ -x "$CLANG" ] || gate_abort "clang missing: $CLANG"
[ -d "$USER_SYSROOT/usr/include" ] || gate_abort "USER_SYSROOT missing: $USER_SYSROOT"
# The module must be this tree's: one with BK_RESTORE.
strings "$TESSERA_KO" | grep -q 'restored into inode' \
    || gate_abort "TESSERA_KO has no BK_RESTORE; rebuild it from this tree"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR/work"
WORK="$EVIDENCE_DIR/work"

# Guest helpers, cross-compiled on the host (never inside the VM).
XCC_FLAGS="-target $XTARGET --sysroot=$USER_SYSROOT -fuse-ld=lld -O2 -Wall -I$ROOT/atrium-tessera/core/include"
for t in tessera-keyload tessera-quota-set tessera-gc tessera-backup; do
    "$CLANG" $XCC_FLAGS -o "$WORK/$t" "$ROOT/atrium-tessera/kmod/$t.c" \
        || gate_abort "cross-compile $t failed"
done
ok "host prerequisites + cross-compiled guest helpers"

RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$KERNEL_BIN" "$TESSERA_KO" "$WORK" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$RESULTS_FILE" "$ARCH" "$HOST_OS" <<'PY'
import base64
import fcntl
import os
import re
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(sys.argv[1])
VAAHANA = sys.argv[2]
UEFI = sys.argv[3]
BASE_RAW = Path(sys.argv[4])
KERNEL_BIN = Path(sys.argv[5])
TESSERA_KO = Path(sys.argv[6])
WORK = Path(sys.argv[7])
LOCK_PATH = sys.argv[8]
EVIDENCE_DIR = Path(sys.argv[9])
RESULTS_FILE = Path(sys.argv[10])
ARCH = sys.argv[11]
HOST_OS = sys.argv[12]

VM_DIR = BASE_RAW.parent
PREP_RAW = VM_DIR / f"backup-check-{os.getpid()}.raw"
STAGE_TAR = Path(tempfile.gettempdir()) / f"backup-check-stage-{os.getpid()}.tar"
TOOLS = ("tessera-keyload", "tessera-quota-set", "tessera-gc", "tessera-backup")
rows = []

def add_row(name, rc, summary):
    rows.append((name, rc, summary))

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
    tf.add(KERNEL_BIN, arcname="kernel")
    tf.add(TESSERA_KO, arcname="tessera_fs.ko")
    for tool in TOOLS:
        tf.add(WORK / tool, arcname=tool)

STAGE_SH = r"""set -u
D=/var/tmp/bkchk
rm -rf "$D" && mkdir -p "$D" /boot/kernel.atrium
tar xf /dev/vtbd1 -C "$D"
chmod 755 "$D"/tessera-*
cp "$D/kernel" /boot/kernel.atrium/kernel
cp "$D/tessera_fs.ko" /boot/kernel.atrium/tessera_fs.ko
chmod 555 /boot/kernel.atrium/kernel /boot/kernel.atrium/tessera_fs.ko
cat > /boot/loader.conf.local <<'LC'
tessera_fs_load="YES"
kern.tessera.backup_host="1"
LC
nextboot -k kernel.atrium
echo STAGE_OK
"""

TEST_SH = r"""set -u
D=/var/tmp/bkchk
PATH="$D:$PATH"
M=/mnt/bksrc
B=/mnt/bkdisk
# Results go to a file and are printed at the end, twice: kernel messages on
# the serial console can cut into a line, and the host keeps the first whole
# copy of each.
: > "$D/results"
rep() { printf 'RESULT|%s|%s|%s|END\n' "$1" "$2" "$(printf '%s' "$3" | tr -d '|\r\n' | cut -c1-400)" >> "$D/results"; }
# errno name a refusal printed, or "none"
why() { sed -n 's/.*errno [0-9]* (\(.*\))$/\1/p' "$1" | tail -1; }

SRC_UUID=deadbeef0102030405060708090a0b0c
DSK_UUID=cafebabe0102030405060708090a0b0c
VK_ID=11223344556677889900aabbccddeeff
DK_ID=22223344556677889900aabbccddeeff
PK_ID=a1111111111111111111111111111111
PKD_ID=a2222222222222222222222222222222
WK_ID=b3333333333333333333333333333333
for k in vk dk pk wk; do head -c 32 /dev/random > "$D/$k.key"; done

# 1. The source: sealed, Personal (101) and Work (102) groups.
truncate -s 256M "$D/src.img"
SDEV=/dev/$(mdconfig -a -t vnode -f "$D/src.img")
mkdir -p "$M" "$B"
if tessera-keyload load "$D/vk.key" $VK_ID $SRC_UUID >/dev/null &&
   tessera-keyload format $VK_ID $SRC_UUID $SDEV >/dev/null &&
   mount -t tessera $SDEV $M &&
   mkdir -p $M/personal $M/papps $M/work &&
   tessera-quota-set $M/personal 134217728 &&
   tessera-quota-set $M/papps 67108864 &&
   tessera-quota-set $M/work 67108864 &&
   tessera-keyload load-group "$D/pk.key" $PK_ID $SRC_UUID 101 >/dev/null &&
   tessera-keyload load-group "$D/wk.key" $WK_ID $SRC_UUID 102 >/dev/null &&
   tessera-keyload group-create $M $PK_ID 101 &&
   tessera-keyload group-create $M $WK_ID 102 &&
   tessera-keyload quota-group $M/personal 101 &&
   tessera-keyload quota-group $M/papps 101 &&
   tessera-keyload quota-group $M/work 102; then
    P=$M/personal/docs
    mkdir -p $P/sub
    dd if=/dev/urandom of=$P/a.bin bs=65536 count=5 2>/dev/null
    echo "first words" > $P/b.txt
    dd if=/dev/urandom of=$P/sub/c.bin bs=65536 count=2 2>/dev/null
    ln $P/a.bin $P/a.link
    ln -s b.txt $P/s
    mkfifo $P/f
    cp /bin/echo $P/su && chmod 4755 $P/su
    sync
    echo "app data" > $M/papps/settings
    sync
    DOM=$(tessera-backup domain $M/personal)
    DOM2=$(tessera-backup domain $M/papps)
    rep source_volume 0 "sealed source; Personal domains $DOM and $DOM2 in group 101"
else
    rep source_volume 1 "source setup failed"
    DOM=0
    DOM2=0
fi

# 2. The disk: a backup disk that adopts group 101 under the source's key uuid.
truncate -s 256M "$D/disk.img"
BDEV=/dev/$(mdconfig -a -t vnode -f "$D/disk.img")
if tessera-keyload load "$D/dk.key" $DK_ID $DSK_UUID >/dev/null &&
   tessera-backup format $DK_ID $DSK_UUID $BDEV >/dev/null &&
   mount -t tessera $BDEV $B &&
   tessera-keyload load-group "$D/pk.key" $PKD_ID $DSK_UUID 101 >/dev/null &&
   tessera-backup adopt $B $PKD_ID 101 $SRC_UUID >/dev/null; then
    rep backup_disk 0 "backup disk formatted, mounted, group 101 adopted"
else
    rep backup_disk 1 "backup disk setup failed: $(dmesg | tail -3 | tr '\n' ' ')"
fi

# 3-4. Two copies; the second copies only what changed.
C1=$(tessera-backup copy $SRC_UUID $DOM $DSK_UUID 2>"$D/c1.err")
G1=$(echo "$C1" | awk '{print $2}'); N1=$(echo "$C1" | awk '{print $4}')
if [ -n "$G1" ] && [ "${G1:-0}" -gt 0 ] && [ "${N1:-0}" -gt 0 ]; then
    rep copy_first 0 "$C1"
else
    rep copy_first 1 "copy: $(cat "$D/c1.err") $C1"
fi
dd if=/dev/urandom of=$M/personal/docs/d.bin bs=65536 count=1 2>/dev/null
echo "second words" > $M/personal/docs/b.txt
sync
C2=$(tessera-backup copy $SRC_UUID $DOM $DSK_UUID 2>"$D/c2.err")
G2=$(echo "$C2" | awk '{print $2}'); N2=$(echo "$C2" | awk '{print $4}')
if [ -n "$G2" ] && [ "${G2:-0}" -gt "${G1:-0}" ] && [ "${N2:-0}" -gt 0 ] &&
   [ "${N2:-0}" -lt "${N1:-0}" ]; then
    rep copy_second_incremental 0 "$C2 (first copied $N1 blobs)"
else
    rep copy_second_incremental 1 "copy: $(cat "$D/c2.err") $C2 (first $C1)"
fi

# The group's other domain (its app data), copied after the first with no
# commit between: its own versions, not refused as an older generation of
# the group, and the first domain's list unchanged.
C3=$(tessera-backup copy $SRC_UUID $DOM2 $DSK_UUID 2>"$D/c3.err")
G3=$(echo "$C3" | awk '{print $2}')
L3=$(tessera-backup list $DSK_UUID 101 $DOM2 2>&1 | tr '\n' ' ')
if [ -n "$G3" ] && [ "${G3:-0}" -gt 0 ] && [ "$L3" = "generation $G3 " ] &&
   [ "$DOM2" != "$DOM" ]; then
    rep second_domain 0 "domain $DOM2: $C3"
else
    rep second_domain 1 "copy of domain $DOM2: $(cat "$D/c3.err") $C3; list [$L3]"
fi

# 5-6. Both listed, newest first, and still there after a GC pass on the disk.
L=$(tessera-backup list $DSK_UUID 101 $DOM 2>&1 | tr '\n' ' ')
if [ "$L" = "generation $G2 generation $G1 " ]; then
    rep list_two 0 "$L"
else
    rep list_two 1 "list: [$L] want $G2 then $G1"
fi
tessera-gc $B >/dev/null 2>&1
L=$(tessera-backup list $DSK_UUID 101 $DOM 2>&1 | tr '\n' ' ')
if [ "$L" = "generation $G2 generation $G1 " ] &&
   dmesg | grep -q "backup version backup/"; then
    rep gc_keeps_versions 0 "after GC: $L"
else
    rep gc_keeps_versions 1 "after GC: [$L]"
fi

# 7-8. Retire: never the newest; the oldest goes.
tessera-backup retire $DSK_UUID 101 $DOM $G2 >/dev/null 2>"$D/r1.err"
if [ "$(why "$D/r1.err")" = "Device busy" ]; then
    rep retire_newest_refused 0 "EBUSY for the newest"
else
    rep retire_newest_refused 1 "retire newest: $(cat "$D/r1.err")"
fi
if tessera-backup retire $DSK_UUID 101 $DOM $G1 >/dev/null 2>"$D/r2.err" &&
   [ "$(tessera-backup list $DSK_UUID 101 $DOM | tr '\n' ' ')" = "generation $G2 " ]; then
    rep retire_oldest 0 "generation $G1 retired"
else
    rep retire_oldest 1 "retire oldest: $(cat "$D/r2.err")"
fi

# 9-11. Restore refusals.
mkdir -p $M/personal/r1 $M/personal/r2 $M/work/r
touch $M/personal/r2/x
tessera-backup restore $DSK_UUID 101 $DOM $G2 $M/personal/r1 unlimited >/dev/null 2>"$D/x1.err"
W=$(why "$D/x1.err")
if [ "$W" = "Capabilities insufficient" ] && [ -z "$(ls -A $M/personal/r1)" ]; then
    rep restore_refuses_unlimited 0 "ENOTCAPABLE for a descriptor with all rights"
else
    rep restore_refuses_unlimited 1 "unlimited: [$W] $(cat "$D/x1.err")"
fi
tessera-backup restore $DSK_UUID 101 $DOM $G2 $M/personal/r2 >/dev/null 2>"$D/x2.err"
W=$(why "$D/x2.err")
if [ "$W" = "Directory not empty" ] && [ "$(ls -A $M/personal/r2)" = "x" ]; then
    rep restore_refuses_nonempty 0 "ENOTEMPTY"
else
    rep restore_refuses_nonempty 1 "not empty: [$W] $(cat "$D/x2.err")"
fi
tessera-backup restore $DSK_UUID 101 $DOM $G2 $M/work/r >/dev/null 2>"$D/x3.err"
W=$(why "$D/x3.err")
if [ "$W" = "Operation not permitted" ] && [ -z "$(ls -A $M/work/r)" ]; then
    rep restore_refuses_other_group 0 "EPERM for a folder in group 102"
else
    rep restore_refuses_other_group 1 "other group: [$W] $(cat "$D/x3.err")"
fi

# 12-13. The restore.
P=$M/personal/docs
R=$M/personal/r1/docs
same() {
    for f in a.bin b.txt sub/c.bin d.bin a.link; do
        cmp -s "$P/$f" "$R/$f" || { echo "$f differs"; return 1; }
    done
    return 0
}
RS=$(tessera-backup restore $DSK_UUID 101 $DOM $G2 $M/personal/r1 2>"$D/x4.err")
if [ $? -eq 0 ] && same > "$D/same.out" && [ "$(cat $R/b.txt)" = "second words" ] &&
   echo "$RS" | grep -q 'dup refused$'; then
    rep restore_version 0 "$RS; files match, descriptor consumed"
else
    rep restore_version 1 "restore: $RS $(cat "$D/x4.err") $(cat "$D/same.out" 2>/dev/null) $(dmesg | tail -3 | tr '\n' ' ')"
fi
MODE=$(stat -f %p $R/su 2>/dev/null); LINKS=$(stat -f %l $R/a.bin 2>/dev/null)
TGT=$(readlink $R/s 2>/dev/null); OWN=$(stat -f %u $R/a.bin 2>/dev/null)
if [ -n "$MODE" ] && [ $((0$MODE & 04000)) -eq 0 ] && [ ! -e $R/f ] &&
   [ "$LINKS" = "2" ] && [ "$TGT" = "b.txt" ] && [ "$OWN" = "$(stat -f %u $M/personal)" ]; then
    rep restore_cleaned 0 "mode $MODE, fifo dropped, nlink $LINKS, symlink -> $TGT, owner $OWN"
else
    rep restore_cleaned 1 "mode=$MODE fifo=$(ls -l $R/f 2>&1) nlink=$LINKS target=$TGT owner=$OWN"
fi

# 14. A put failing halfway: every record put is taken back.
mkdir -p $M/personal/r3
sysctl kern.tessera.backup_restore_fail_at=3 >/dev/null
tessera-backup restore $DSK_UUID 101 $DOM $G2 $M/personal/r3 >/dev/null 2>"$D/x5.err"
W=$(why "$D/x5.err")
sysctl kern.tessera.backup_restore_fail_at=0 >/dev/null
if [ "$W" = "Input/output error" ] && [ -z "$(ls -A $M/personal/r3)" ] &&
   dmesg | grep -q 'records taken back; the folder stays empty'; then
    rep restore_undo 0 "EIO at the 3rd put; folder empty; $(dmesg | grep 'records taken back' | tail -1)"
else
    rep restore_undo 1 "fault point: [$W] $(ls -A $M/personal/r3 | head -3) $(dmesg | tail -2 | tr '\n' ' ')"
fi

# 15-16. It was committed, and GC keeps what it names.
umount $M && mount -t tessera $SDEV $M
if same > "$D/same2.out" && [ -z "$(ls -A $M/personal/r3)" ]; then
    rep restore_survives_remount 0 "files match after umount/mount; r3 still empty"
else
    rep restore_survives_remount 1 "$(cat "$D/same2.out")"
fi
tessera-gc $M >/dev/null 2>&1
if same > "$D/same3.out" && [ "$(cat $R/b.txt)" = "second words" ]; then
    rep restore_after_gc 0 "files match after a GC pass on the source"
else
    rep restore_after_gc 1 "$(cat "$D/same3.out")"
fi

# PD-M1: a folder of the group whose own folder (another domain of the
# group) sits inside it. A domain's root can't be renamed into another
# group's directory (EXDEV), so here the inner domain is made first and the
# outer around it. The outer's copy leaves the inner's entry out as a
# boundary, its restore has no such name, and the inner restores on its own.
mkdir -p $M/outer/inner 2>"$D/mv.err" &&
   tessera-quota-set $M/outer/inner 16777216 2>>"$D/mv.err" &&
   tessera-quota-set $M/outer 16777216 2>>"$D/mv.err" &&
   tessera-keyload quota-group $M/outer/inner 101 2>>"$D/mv.err" &&
   tessera-keyload quota-group $M/outer 101 2>>"$D/mv.err"
echo "outer words" > $M/outer/o.txt
echo "inner words" > $M/outer/inner/i.txt
sync
DO=$(tessera-backup domain $M/outer); DI=$(tessera-backup domain $M/outer/inner)
C4=$(tessera-backup copy $SRC_UUID ${DO:-0} $DSK_UUID 2>"$D/c4.err")
G4=$(echo "$C4" | awk '{print $2}')
C5=$(tessera-backup copy $SRC_UUID ${DI:-0} $DSK_UUID 2>"$D/c5.err")
G5=$(echo "$C5" | awk '{print $2}')
mkdir -p $M/personal/r4 $M/personal/r5
tessera-backup restore $DSK_UUID 101 ${DO:-0} ${G4:-0} $M/personal/r4 >/dev/null 2>"$D/x6.err"
tessera-backup restore $DSK_UUID 101 ${DI:-0} ${G5:-0} $M/personal/r5 >/dev/null 2>"$D/x7.err"
if [ -n "$G4" ] && [ -n "$G5" ] && [ "$DO" != "$DI" ] &&
   [ "$(cat $M/personal/r4/o.txt 2>/dev/null)" = "outer words" ] &&
   [ ! -e $M/personal/r4/inner ] &&
   [ "$(cat $M/personal/r5/i.txt 2>/dev/null)" = "inner words" ]; then
    rep nested_domain 0 "domain $DI inside $DO: the outer copied without it, the inner on its own"
else
    rep nested_domain 1 "setup: $(cat "$D/mv.err"); copy $C4 $(cat "$D/c4.err"); copy2 $C5 $(cat "$D/c5.err"); restore $(cat "$D/x6.err") $(cat "$D/x7.err"); r4: $(ls -A $M/personal/r4 2>&1 | tr '\n' ' '); r5: $(ls -A $M/personal/r5 2>&1)"
fi

dmesg | grep 'tessera_fs: backup' > "$D/dmesg-backup.txt" || true
cat "$D/dmesg-backup.txt"
sleep 2
cat "$D/results"
sleep 1
cat "$D/results"
umount $M; umount $B
mdconfig -d -u "${SDEV#/dev/md}"; mdconfig -d -u "${BDEV#/dev/md}"
for id in $PK_ID $PKD_ID $WK_ID $VK_ID $DK_ID; do
    tessera-keyload drop $id >/dev/null 2>&1 || true
done
"""

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
try:
    clone = ["cp", "-c"] if HOST_OS == "Darwin" else ["cp", "--reflink=auto", "--sparse=always"]
    subprocess.run(clone + [str(BASE_RAW), str(PREP_RAW)], check=True)
    if ARCH == "aarch64":
        vmm = [
            VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
            "--disk", str(PREP_RAW), "--disk", str(STAGE_TAR),
        ]
    else:
        vmm = [VAAHANA, "x86-sys"]
        if HOST_OS == "Linux":
            vmm += ["--accel", "auto"]
        vmm += ["--firmware", UEFI, "--pci", "--mem", "4G", "--smp", "4",
                "--disk", str(PREP_RAW), "--disk", f"{STAGE_TAR},ro"]
    with open(EVIDENCE_DIR / "guest-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p0)

        b64s = base64.b64encode(STAGE_SH.encode()).decode()
        out = send_cmd(proc, reader, f"printf '%s' '{b64s}' | b64decode -r > /var/tmp/stage_bk.sh && sh /var/tmp/stage_bk.sh", "STG", 120)
        add_row("stage_kernel", 0 if "STAGE_OK" in out else 1, f"staged kernel from {KERNEL_BIN.parent.name} + {TESSERA_KO.name}")

        p_reb = reader.pos()
        proc.stdin.write(b"reboot\r")
        proc.stdin.flush()
        _, p1 = reader.wait_for(rb"login:", 240, start_pos=p_reb)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p1)

        b64t = base64.b64encode(TEST_SH.encode()).decode()
        out2 = send_cmd(proc, reader, f"printf '%s' '{b64t}' | b64decode -r > /var/tmp/test_bk.sh && sh /var/tmp/test_bk.sh", "ENDBK", 900)
        (EVIDENCE_DIR / "guest-test.out").write_text(out2)
        seen, cut = set(), 0
        for m in re.finditer(r"RESULT\|([a-z_]+)\|([01])\|([^|\r\n]*)\|END", out2):
            if m.group(1) not in seen:
                seen.add(m.group(1))
                add_row(m.group(1), int(m.group(2)), m.group(3))
        cut = out2.count("RESULT|") - 2 * len(seen)
        if cut > 0:
            print(f"backup-vm-check: {cut} result line(s) cut by console output", file=sys.stderr)

        proc.stdin.write(b"poweroff\r")
        proc.stdin.flush()
        proc.wait(timeout=120)
        add_row("clean_poweroff", 0 if proc.returncode == 0 else 1, f"rc={proc.returncode}")
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait(timeout=10)
    with open(RESULTS_FILE, "w") as rf:
        for name, rc, summary in rows:
            rf.write(f"{name}\t{rc}\t{summary}\n")
    if STAGE_TAR.exists():
        STAGE_TAR.unlink()
    if PREP_RAW.exists():
        subprocess.run(["python3", str(ROOT / "scripts/disposable-vm-cleanup.py"),
                        str(VM_DIR), PREP_RAW.name], check=False)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)
PY

[ -f "$RESULTS_FILE" ] || gate_abort "missing results.tsv"
while IFS='	' read -r name rc summary; do
    [ -n "$name" ] || continue
    if [ "$rc" -eq 0 ]; then
        ok "$name ($summary)"
    else
        bad "$name ($summary)"
    fi
done < "$RESULTS_FILE"

gate_end
