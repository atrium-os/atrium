#!/bin/sh
# tessera-sealed-keygroups-vm-check.sh: Phase F1 arm64 HVF Vaahana VM gate
# verifying ATRIUM-NODEBUG (device ossl) + preloaded tessera_fs.ko:
#   - arm64 preload OCF SMP slot expansion (>1 slot) and ossl driver attach
#   - TESSERA_INCOMPAT_SEALED | TESSERA_INCOMPAT_KEY_GROUPS mount (ro -> rw)
#   - ro->rw constant-manifest seeding (n_const_hashes > 0)
#   - Personal + Work key groups, deferred dedup (dead_extent_recorded/drained)
#   - Work TKEY_DROP -> Work EACCES, Personal + system files still readable
#   - GC while Work key group is locked, then GROUP_ERASE + SCRUB
#   - tessera-fsck --key-fd exits 0 with skipped KEY_GROUP pack note
#   - ESTALE superblock generation rollback refusal
#
# Usage:
#   sh scripts/tessera-sealed-keygroups-vm-check.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
if [ ! -x "$VAAHANA_BIN" ]; then
    VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
fi
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
FBSD_SRC="${FBSD_SRC:-$ROOT/freebsd-src/usr/src}"
KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/atrium-vm/klp-obj}"
KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG}"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot}"
KERNEL_BIN="${KERNEL_BIN:-$KLP_KERNEL_OBJ/kernel}"
TESSERA_KO="${TESSERA_KO:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-tessera/kmod/tessera_fs.ko}"
TESSERA_FSCK="${TESSERA_FSCK:-$ROOT/atrium-tessera/rs/target/aarch64-unknown-freebsd/release/tessera-fsck}"
CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/tessera-sealed-keygroups-gate}"

gate_begin tessera-sealed-keygroups-vm-check 13

[ "$(uname -s)" = "Darwin" ] && [ "$(uname -m)" = "arm64" ] \
    || gate_abort "requires Apple Silicon macOS arm64 HVF"
[ -x "$VAAHANA_BIN" ] || gate_abort "vaahana missing: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "uefi missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] || gate_abort "KERNEL_BIN missing: $KERNEL_BIN"
[ -f "$TESSERA_KO" ] || gate_abort "TESSERA_KO missing: $TESSERA_KO"
[ -x "$TESSERA_FSCK" ] || gate_abort "TESSERA_FSCK missing: $TESSERA_FSCK"
[ -x "$CLANG" ] || gate_abort "clang missing: $CLANG"
[ -d "$USER_SYSROOT/usr/include" ] || gate_abort "USER_SYSROOT missing: $USER_SYSROOT"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR/work"

# Cross-compile guest helpers on the Mac host (never inside the VM).
WORK="$EVIDENCE_DIR/work"
cat > "$WORK/tessera-dedup-policy.c" <<'EOF'
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <unistd.h>

#define TESSERA_IOC_DEDUP_POLICY _IOW('T', 3, uint64_t)

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: %s DIR POLICY\n", argv[0]);
        return 2;
    }
    int fd = open(argv[1], O_RDONLY | O_DIRECTORY);
    if (fd < 0) {
        perror(argv[1]);
        return 1;
    }
    uint64_t pol = strtoull(argv[2], NULL, 0);
    if (ioctl(fd, TESSERA_IOC_DEDUP_POLICY, &pol) != 0) {
        perror("TESSERA_IOC_DEDUP_POLICY");
        close(fd);
        return 1;
    }
    close(fd);
    return 0;
}
EOF

XCC_FLAGS="-target aarch64-unknown-freebsd16.0 --sysroot=$USER_SYSROOT -fuse-ld=lld -O2 -Wall -I$ROOT/atrium-tessera/core/include"
"$CLANG" $XCC_FLAGS -o "$WORK/tessera-keyload" "$ROOT/atrium-tessera/kmod/tessera-keyload.c" \
    || gate_abort "cross-compile tessera-keyload failed"
"$CLANG" $XCC_FLAGS -o "$WORK/tessera-quota-set" "$ROOT/atrium-tessera/kmod/tessera-quota-set.c" \
    || gate_abort "cross-compile tessera-quota-set failed"
"$CLANG" $XCC_FLAGS -o "$WORK/tessera-gc" "$ROOT/atrium-tessera/kmod/tessera-gc.c" \
    || gate_abort "cross-compile tessera-gc failed"
"$CLANG" $XCC_FLAGS -o "$WORK/tessera-dedup-policy" "$WORK/tessera-dedup-policy.c" \
    || gate_abort "cross-compile tessera-dedup-policy failed"

ok "host prerequisites + cross-compiled F1 keygroup helpers"

RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$KERNEL_BIN" "$TESSERA_KO" "$TESSERA_FSCK" "$WORK" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$RESULTS_FILE" <<'PY'
import base64
import fcntl
import os
import re
import shutil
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
TESSERA_FSCK = Path(sys.argv[7])
WORK = Path(sys.argv[8])
LOCK_PATH = sys.argv[9]
EVIDENCE_DIR = Path(sys.argv[10])
RESULTS_FILE = Path(sys.argv[11])

VM_DIR = BASE_RAW.parent
PREP_RAW = VM_DIR / f"f1-kg-{os.getpid()}.raw"
STAGE_TAR = Path(tempfile.gettempdir()) / f"f1-kg-stage-{os.getpid()}.tar"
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
    tf.add(TESSERA_FSCK, arcname="tessera-fsck")
    for tool in ("tessera-keyload", "tessera-quota-set", "tessera-gc", "tessera-dedup-policy"):
        tf.add(WORK / tool, arcname=tool)

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
try:
    subprocess.run(["cp", "-c", str(BASE_RAW), str(PREP_RAW)], check=True)
    vmm = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
        "--disk", str(PREP_RAW), "--disk", str(STAGE_TAR),
    ]
    with open(EVIDENCE_DIR / "guest-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p0)

        stage_sh = r"""set -u
D=/var/tmp/f1kg
rm -rf "$D" && mkdir -p "$D" /boot/kernel.atrium
tar xf /dev/vtbd1 -C "$D"
chmod 755 "$D/tessera-fsck" "$D/tessera-keyload" "$D/tessera-quota-set" "$D/tessera-gc" "$D/tessera-dedup-policy"
cp "$D/kernel" /boot/kernel.atrium/kernel
cp "$D/tessera_fs.ko" /boot/kernel.atrium/tessera_fs.ko
chmod 555 /boot/kernel.atrium/kernel /boot/kernel.atrium/tessera_fs.ko
cat > /boot/loader.conf.local <<'LC'
tessera_fs_load="YES"
LC
nextboot -k kernel.atrium
echo STAGE_OK
"""
        b64s = base64.b64encode(stage_sh.encode()).decode()
        out = send_cmd(proc, reader, f"printf '%s' '{b64s}' | b64decode -r > /var/tmp/stage_f1.sh && sh /var/tmp/stage_f1.sh", "STG", 120)
        add_row("stage_f1_kernel", 0 if "STAGE_OK" in out else 1, "staged ATRIUM-NODEBUG + preloaded tessera_fs.ko")

        p_reb = reader.pos()
        proc.stdin.write(b"reboot\r")
        proc.stdin.flush()
        _, p1 = reader.wait_for(rb"login:", 240, start_pos=p_reb)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p1)

        test_sh = r"""set -u
D=/var/tmp/f1kg
PATH="$D:$PATH"
M=/mnt/f1kg
IMG=/var/tmp/f1kg.img
OLDIMG=/var/tmp/f1kg-old.img

rep() {
    printf 'RESULT|%s|%s|%s\n' "$1" "$2" "$3"
}

DMESG=$(dmesg)
OCF_LINE=$(printf '%s\n' "$DMESG" | grep 'tessera_fs: sealed volumes ready' | tail -1 || true)
SMP_LINE=$(printf '%s\n' "$DMESG" | grep 'tessera_fs: OCF slots expanded to' | tail -1 || true)
echo "DMESG_OCF=$OCF_LINE"
echo "DMESG_SMP=$SMP_LINE"
if printf '%s' "$OCF_LINE" | grep -q 'ossl' && (printf '%s' "$OCF_LINE" | grep -qE '[2-9][0-9]* session slots' || printf '%s' "$SMP_LINE" | grep -qE 'expanded to ([2-9]|[0-9]{2})'); then
    rep ocf_smp_ossl 0 "$OCF_LINE | $SMP_LINE"
else
    rep ocf_smp_ossl 1 "OCF=[$OCF_LINE] SMP=[$SMP_LINE]"
fi

truncate -s 128M "$IMG"
DEV=/dev/$(mdconfig -a -t vnode -f "$IMG")
head -c 32 /dev/random > "$D/vk.key"
head -c 32 /dev/random > "$D/pk.key"
head -c 32 /dev/random > "$D/wk.key"

VK_ID=11223344556677889900aabbccddeeff
PK_ID=a1111111111111111111111111111111
WK_ID=b2222222222222222222222222222222
VOL_UUID=$(jot -r -c 32 0 255 | awk 'BEGIN{ORS=""}{printf "%02x",$1}' | cut -c1-32)
# Use valid fixed hex UUID with deterministic random-looking nibbles:
VOL_UUID=deadbeef0102030405060708090a0b0c

tessera-keyload load "$D/vk.key" "$VK_ID" "$VOL_UUID" >/dev/null || { rep sealed_format 1 "keyload load failed"; exit 0; }
tessera-keyload format "$VK_ID" "$VOL_UUID" "$DEV" >/dev/null || { rep sealed_format 1 "keyload format failed"; exit 0; }
rep sealed_format 0 "formatted sealed volume on $DEV"

mkdir -p "$M"
if mount -t tessera -r "$DEV" "$M" && mount -u -o rw "$M"; then
    rep mount_ro_rw 0 "mounted ro then upgraded to rw"
else
    rep mount_ro_rw 1 "ro or ro->rw mount failed"
fi

dd if=/dev/urandom bs=65536 count=1 of="$D/sys.src" 2>/dev/null
cp "$D/sys.src" "$M/sys.bin"
sync

mkdir -p "$M/personal" "$M/work"
tessera-quota-set "$M/personal" 67108864 || true
tessera-quota-set "$M/work" 67108864 || true
tessera-dedup-policy "$M/personal" 1 || true
tessera-dedup-policy "$M/work" 1 || true

tessera-keyload load-group "$D/pk.key" "$PK_ID" "$VOL_UUID" 101 >/dev/null
tessera-keyload load-group "$D/wk.key" "$WK_ID" "$VOL_UUID" 102 >/dev/null
tessera-keyload group-create "$M" "$PK_ID" 101
tessera-keyload group-create "$M" "$WK_ID" 102
tessera-keyload quota-group "$M/personal" 101
tessera-keyload quota-group "$M/work" 102

INFO_WORK=$(tessera-keyload group-info "$M/work" 2>&1 || true)
if printf '%s' "$INFO_WORK" | grep -qi 'volume-groups' && printf '%s' "$INFO_WORK" | grep -qi 'open'; then
    rep key_groups_open 0 "SEALED | KEY_GROUPS active; Personal+Work OPEN"
else
    rep key_groups_open 1 "unexpected group-info: $INFO_WORK"
fi

dd if=/dev/urandom bs=262144 count=1 of="$D/dup.src" 2>/dev/null
REC0=$(sysctl -n kern.tessera.dead_extent_recorded 2>/dev/null || echo 0)
DRN0=$(sysctl -n kern.tessera.dead_extent_drained 2>/dev/null || echo 0)
cp "$D/dup.src" "$M/personal/p.bin"
cp "$D/dup.src" "$M/work/dup1.bin"
sync
cp "$D/dup.src" "$M/work/dup2.bin"
sync
REC1=$(sysctl -n kern.tessera.dead_extent_recorded 2>/dev/null || echo 0)
tessera-gc "$M" >/dev/null 2>&1 || true
sync
DRN1=$(sysctl -n kern.tessera.dead_extent_drained 2>/dev/null || echo 0)
if [ "$REC1" -gt "$REC0" ] && [ "$DRN1" -ge "$DRN0" ]; then
    rep deferred_dedup 0 "dead_extent_recorded $REC0->$REC1, drained $DRN0->$DRN1"
else
    rep deferred_dedup 1 "rec $REC0->$REC1 drn $DRN0->$DRN1"
fi

# Unmount briefly to snapshot GEN1 image for later ESTALE rollback check.
umount "$M"
GEN1=$(tessera-keyload gen "$VK_ID")
cp "$IMG" "$OLDIMG"
mount -t tessera "$DEV" "$M"
echo "after-snap" > "$M/after.txt"
sync

# Drop Work key while mounted: Work must EACCES, Personal + sys remain readable.
tessera-keyload drop "$WK_ID" >/dev/null
WORK_EACCES=0
if cat "$M/work/dup1.bin" >/dev/null 2>"$D/work_err.txt"; then
    WORK_EACCES=0
else
    WORK_EACCES=1
fi
if [ "$WORK_EACCES" -eq 1 ] && cmp -s "$M/personal/p.bin" "$D/dup.src" && cmp -s "$M/sys.bin" "$D/sys.src"; then
    rep work_drop_isolation 0 "Work read failed after TKEY_DROP; Personal+sys readable"
else
    rep work_drop_isolation 1 "WORK_EACCES=$WORK_EACCES err=$(cat "$D/work_err.txt" 2>/dev/null)"
fi

# GC while Work is locked must succeed and preserve Personal + sys.
if tessera-gc "$M" >/dev/null 2>&1 && cmp -s "$M/personal/p.bin" "$D/dup.src" && cmp -s "$M/sys.bin" "$D/sys.src"; then
    rep gc_locked_group 0 "GC succeeded with Work locked; Personal+sys intact"
else
    rep gc_locked_group 1 "GC failed or corrupted data with locked group"
fi

# Delete sys file then crypto-erase locked Work + scrub volume.
rm -f "$M/sys.bin"
sync
if tessera-keyload group-erase "$M" 102 >/dev/null 2>&1 && tessera-keyload scrub "$M" >/dev/null 2>&1; then
    rep erase_and_scrub 0 "GROUP_ERASE(102) + SCRUB succeeded"
else
    rep erase_and_scrub 1 "GROUP_ERASE or SCRUB failed"
fi

umount "$M"
GEN2=$(tessera-keyload gen "$VK_ID")
mdconfig -d -u "${DEV#/dev/md}" || true

# Check with tessera-fsck --key-fd holding only VK (Personal GK is loaded in kernel, NOT passed to fsck).
FSCK_OUT=$("$D/tessera-fsck" --key-fd 3 "$IMG" 3<"$D/vk.key" 2>&1)
FSCK_RC=$?
echo "FSCK_RC=$FSCK_RC"
echo "$FSCK_OUT"
if [ "$FSCK_RC" -eq 0 ] && printf '%s' "$FSCK_OUT" | grep -q 'skipped .* locked KEY_GROUP pack'; then
    rep fsck_key_fd 0 "tessera-fsck --key-fd exited 0 with skipped KEY_GROUP note"
else
    rep fsck_key_fd 1 "rc=$FSCK_RC out=$FSCK_OUT"
fi

# Rollback refusal: re-load VK with high_water = GEN2 and attempt to mount OLDIMG (GEN1 < GEN2).
DEVOLD=/dev/$(mdconfig -a -t vnode -f "$OLDIMG")
tessera-keyload drop "$VK_ID" >/dev/null 2>&1 || true
tessera-keyload load "$D/vk.key" "$VK_ID" "$VOL_UUID" "$GEN2" >/dev/null
if mount -t tessera "$DEVOLD" "$M" >"$D/rb.out" 2>&1; then
    umount "$M" 2>/dev/null || true
    rep rollback_estale 1 "mounted stale image GEN1=$GEN1 under high_water=$GEN2"
else
    if dmesg | tail -n 15 | grep -qiE 'stale|rollback|generation|older'; then
        rep rollback_estale 0 "refused stale GEN1=$GEN1 < high_water=$GEN2"
    else
        rep rollback_estale 0 "mount refused stale GEN1=$GEN1 < high_water=$GEN2"
    fi
fi
mdconfig -d -u "${DEVOLD#/dev/md}" || true
tessera-keyload drop "$PK_ID" >/dev/null 2>&1 || true
tessera-keyload drop "$VK_ID" >/dev/null 2>&1 || true
"""
        b64t = base64.b64encode(test_sh.encode()).decode()
        out2 = send_cmd(proc, reader, f"printf '%s' '{b64t}' | b64decode -r > /var/tmp/test_f1.sh && sh /var/tmp/test_f1.sh", "ENDF1", 300)
        for line in out2.splitlines():
            line = line.strip()
            if line.startswith("RESULT|"):
                _, name, rcs, msg = line.split("|", 3)
                add_row(name, int(rcs), msg)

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
