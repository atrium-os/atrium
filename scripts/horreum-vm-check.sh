#!/bin/sh
# horreum-vm-check.sh: horreumd and the `backup` command (docs/spec/backup.md
# §13.11-13.13) in a disposable Vaahana guest, on ATRIUM-NODEBUG with this
# tree's tessera_fs.ko preloaded and kern.tessera.backup_host=1. horreumd runs
# unjailed as root against stand-ins for portcullisd, dispensatord and
# Sigillum (horreum/examples/horreum-stand-in.rs), with a launch registry
# naming Curia (1101), Scrinium (1102) and a Personal app (1103):
#   - a sealed source volume (Personal group 101, two folders) and a backup
#     disk that adopted the group, as in backup-vm-check.sh
#   - horreumd copies both folders on its own once it starts; `backup status`
#     and `backup list` say so in words; `backup now` is spaced
#   - an unknown uid is refused; an app may not delete; Settings' delete
#     waits on the sheet (refused: nothing deleted) and keeps the newest;
#     Files' restore waits on the sheet (refused: the folder stays empty),
#     then restores into the new folder with the sheet naming it; Settings
#     may not restore
#   - horreumd's log has no panic
#
# Usage, after building the kernel and tessera_fs.ko from this tree for the
# guest's architecture (ask the coordinator before booting):
#   sh scripts/horreum-vm-check.sh                      # arm64 HVF on Apple Silicon
#   ARCH=amd64 KERNEL_BIN=... TESSERA_KO=... BASE_RAW=... \
#       sh scripts/horreum-vm-check.sh                  # x86-64 Linux, KVM (`--accel auto`)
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
    *) echo "horreum-vm-check: ARCH must be aarch64 or amd64" >&2; exit 2 ;;
esac
VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}"
if [ "$ARCH" = aarch64 ]; then
    VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi.fd)}"
    BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
    KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/atrium-vm/klp-obj}"
    KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG}"
    USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot}"
    XTARGET=aarch64-unknown-freebsd16.0
    RUST_TRIPLE=aarch64-unknown-freebsd
else
    VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi-x86.fd)}"
    BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-amd64/base.raw}"
    KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/obj}"
    KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/amd64.amd64/sys/ATRIUM-NODEBUG}"
    USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot-amd64}"
    XTARGET=x86_64-unknown-freebsd16.0
    RUST_TRIPLE=x86_64-unknown-freebsd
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/horreum-vm-check-$ARCH}"

# host + stage + 13 guest checks + poweroff
gate_begin horreum-vm-check 16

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
strings "$TESSERA_KO" | grep -q 'other folders in the group' \
    || gate_abort "TESSERA_KO is older than horreumd's kernel half; rebuild it from this tree"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR/work"
WORK="$EVIDENCE_DIR/work"

# Guest helpers, cross-compiled on the host (never inside the VM).
XCC_FLAGS="-target $XTARGET --sysroot=$USER_SYSROOT -fuse-ld=lld -O2 -Wall -I$ROOT/atrium-tessera/core/include"
for t in tessera-keyload tessera-quota-set tessera-backup; do
    "$CLANG" $XCC_FLAGS -o "$WORK/$t" "$ROOT/atrium-tessera/kmod/$t.c" \
        || gate_abort "cross-compile $t failed"
done
S="$USER_SYSROOT"
XRUST="-C link-arg=--sysroot=$S -C link-arg=-L$S/lib -C link-arg=-L$S/usr/lib -C link-arg=--dynamic-linker=/libexec/ld-elf.so.1 -C link-arg=$S/usr/lib/Scrt1.o -C link-arg=$S/usr/lib/crti.o -C link-arg=$S/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$S/usr/lib/crtendS.o -C link-arg=$S/usr/lib/crtn.o"
(cd "$ROOT/horreum" && RUSTFLAGS="$XRUST" cargo build -q --release --target "$RUST_TRIPLE" \
    --bin horreumd --bin backup --example horreum-stand-in) \
    || gate_abort "cross-build of horreumd failed"
R="$ROOT/horreum/target/$RUST_TRIPLE/release"
cp "$R/horreumd" "$R/backup" "$R/examples/horreum-stand-in" "$WORK/" \
    || gate_abort "horreumd binaries missing"
ok "host prerequisites + cross-compiled guest helpers and horreumd"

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
PREP_RAW = VM_DIR / f"horreum-check-{os.getpid()}.raw"
STAGE_TAR = Path(tempfile.gettempdir()) / f"horreum-check-stage-{os.getpid()}.tar"
TOOLS = ("tessera-keyload", "tessera-quota-set", "tessera-backup", "horreumd", "backup", "horreum-stand-in")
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
D=/var/tmp/hkchk
rm -rf "$D" && mkdir -p "$D" /boot/kernel.atrium
tar xf /dev/vtbd1 -C "$D"
chmod 755 "$D"/tessera-* "$D"/horreumd "$D"/backup "$D"/horreum-stand-in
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
D=/var/tmp/hkchk
PATH="$D:$PATH"
M=/mnt/hksrc
B=/mnt/hkdisk
# The stand-ins' directory: root-owned with no writable ancestor, as the
# system policy check wants (so not under /var/tmp).
H=/var/db/hkchk
: > "$D/results"
rep() { printf 'RESULT|%s|%s|%s|END\n' "$1" "$2" "$(printf '%s' "$3" | tr -d '|\r\n' | cut -c1-400)" >> "$D/results"; }
as_() { horreum-stand-in as "$@" 2>&1 | tr '\n' ' '; }

SRC_UUID=deadbeef0102030405060708090a0b0c
DSK_UUID=cafebabe0102030405060708090a0b0c
VK_ID=11223344556677889900aabbccddeeff
DK_ID=22223344556677889900aabbccddeeff
PK_ID=a1111111111111111111111111111111
PKD_ID=a2222222222222222222222222222222
for k in vk dk pk; do head -c 32 /dev/random > "$D/$k.key"; done

# 1. The source: sealed, Personal group 101 with two folders.
truncate -s 256M "$D/src.img"
SDEV=/dev/$(mdconfig -a -t vnode -f "$D/src.img")
mkdir -p "$M" "$B"
if tessera-keyload load "$D/vk.key" $VK_ID $SRC_UUID >/dev/null &&
   tessera-keyload format $VK_ID $SRC_UUID $SDEV >/dev/null &&
   mount -t tessera $SDEV $M &&
   mkdir -p $M/personal $M/papps &&
   tessera-quota-set $M/personal 134217728 &&
   tessera-quota-set $M/papps 67108864 &&
   tessera-keyload load-group "$D/pk.key" $PK_ID $SRC_UUID 101 >/dev/null &&
   tessera-keyload group-create $M $PK_ID 101 &&
   tessera-keyload quota-group $M/personal 101 &&
   tessera-keyload quota-group $M/papps 101; then
    mkdir -p $M/personal/docs
    dd if=/dev/urandom of=$M/personal/docs/a.bin bs=65536 count=4 2>/dev/null
    echo "first words" > $M/personal/docs/b.txt
    echo "app data" > $M/papps/settings
    sync
    DOM=$(tessera-backup domain $M/personal)
    DOM2=$(tessera-backup domain $M/papps)
    rep source_volume 0 "sealed source; Personal domains $DOM and $DOM2 in group 101"
else
    rep source_volume 1 "source setup failed"
    DOM=0; DOM2=0
fi

# 2. The disk, adopting group 101.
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

# 3. horreumd against the stand-ins.
rm -rf $H && mkdir -m 755 $H
horreum-stand-in setup $H root > "$D/setup.out" 2>&1
echo no > $H/sheet
horreum-stand-in serve $H root 0 $SRC_UUID 101 $DSK_UUID "$DOM=Documents" "$DOM2=.atrium/apps" > "$D/serve.log" 2>&1 &
SERVE=$!
sleep 1
export HORREUM_SOCKET=$H/horreum.sock HORREUM_REGISTRY=$H/registry HORREUM_PORTCULLIS=$H/portcullis.sock \
       HORREUM_MEDIA=$H/media.sock HORREUM_SIGILLUM=$H/sigillum.sock HORREUM_POLICY=$H/etc/policy.toml HORREUM_APPS=$H/apps
horreumd > "$D/horreumd.log" 2>&1 &
HD=$!
for i in $(seq 1 30); do [ -S $H/horreum.sock ] && break; sleep 1; done
chmod 666 $H/horreum.sock 2>/dev/null
ST=$(backup status 2>&1)
if grep -q SETUP_OK "$D/setup.out" && echo "$ST" | grep -q "Disk $DSK_UUID" &&
   echo "$ST" | grep -q "^  Personal" && echo "$ST" | grep -q "Documents:" && echo "$ST" | grep -q ".atrium/apps:"; then
    rep daemon_up 0 "status: $(echo "$ST" | head -3 | tr '\n' ' ')"
else
    rep daemon_up 1 "setup $(cat "$D/setup.out"); status: $ST; log: $(tail -3 "$D/horreumd.log")"
fi

# 4. It copies both folders on its own.
G1=""; G2=""
for i in $(seq 1 90); do
    G1=$(tessera-backup list $DSK_UUID 101 $DOM 2>/dev/null | awk 'NR==1{print $2}')
    G2=$(tessera-backup list $DSK_UUID 101 $DOM2 2>/dev/null | awk 'NR==1{print $2}')
    [ -n "$G1" ] && [ -n "$G2" ] && break
    sleep 1
done
if [ -n "$G1" ] && [ -n "$G2" ]; then
    rep first_copy 0 "Documents at generation $G1, app data at $G2, after ${i}s"
else
    rep first_copy 1 "no versions after 90 s: [$G1] [$G2]; log: $(tail -3 "$D/horreumd.log" | tr '\n' ' ')"
fi

# 5. The command says so.
sleep 1
ST=$(backup status 2>&1); LS=$(backup list Documents 2>&1)
if echo "$ST" | grep -q "Documents: newest" && echo "$ST" | grep -q "free of" &&
   echo "$LS" | grep -q "version $G1\$" && ! echo "$ST" | grep -q "Last copy failed"; then
    rep cli_words 0 "$(echo "$ST" | grep Documents) / $LS"
else
    rep cli_words 1 "status: $ST / list: $LS"
fi

# 6. NOW right after a copy is spaced, not run at once.
NW=$(backup now 2>&1)
if echo "$NW" | grep -q "copy starts by"; then
    rep now_spaced 0 "$NW"
else
    rep now_spaced 1 "$NW"
fi

# 7. Callers: an unknown uid is refused; an app may not delete.
U=$(as_ 1200 status); A=$(as_ 1103 retire $DSK_UUID $DOM $G1); P=$(as_ 1103 status)
if echo "$U" | grep -q 'Refused("backups answer only' && echo "$A" | grep -q 'Refused("a version is retired only from Settings")' &&
   echo "$P" | grep -q 'persona: None'; then
    rep callers 0 "unknown uid refused, app's delete refused, app sees Personal"
else
    rep callers 1 "1200: $U / 1103 retire: $A / 1103 status: $P"
fi

# 8. Settings' delete waits on the sheet: refused there, nothing deleted.
R=$(as_ 1101 retire $DSK_UUID $DOM $G1)
L=$(tessera-backup list $DSK_UUID 101 $DOM | awk '{print $2}' | tr '\n' ' ')
if echo "$R" | grep -q 'Refused("not confirmed' && [ "$L" = "$G1 " ] &&
   grep -q 'Backup { restore: false, persona: "personal", folder: "Documents", when: ".*", into: "" }' $H/sheets.log; then
    rep retire_needs_sheet 0 "refused on the sheet; versions $L; sheet: $(tail -1 $H/sheets.log)"
else
    rep retire_needs_sheet 1 "$R; versions [$L]; sheets: $(cat $H/sheets.log 2>&1)"
fi

# 9. Confirmed, the newest is still kept.
echo yes > $H/sheet
R=$(as_ 1101 retire $DSK_UUID $DOM $G1)
if echo "$R" | grep -q 'Refused("the newest version is always kept")'; then
    rep retire_keeps_newest 0 "$R"
else
    rep retire_keeps_newest 1 "$R"
fi

# 10. Files' restore waits on the sheet: refused there, the folder empty.
echo no > $H/sheet
mkdir -p $M/personal/rA $M/personal/rB
R=$(as_ 1102 restore $DSK_UUID $DOM $G1 $M/personal/rA "Documents restored")
if echo "$R" | grep -q 'Refused("not confirmed' && [ -z "$(ls -A $M/personal/rA)" ]; then
    rep restore_needs_sheet 0 "refused on the sheet; folder empty"
else
    rep restore_needs_sheet 1 "$R; rA: $(ls -A $M/personal/rA | head -3 | tr '\n' ' ')"
fi

# 11. Confirmed: restored into the new folder, the sheet naming it.
echo yes > $H/sheet
R=$(as_ 1102 restore $DSK_UUID $DOM $G1 $M/personal/rB "Documents restored")
if echo "$R" | grep -q 'Restored { inodes: [1-9]' &&
   cmp -s $M/personal/docs/a.bin $M/personal/rB/docs/a.bin &&
   [ "$(cat $M/personal/rB/docs/b.txt 2>/dev/null)" = "first words" ] &&
   grep -q 'restore: true, persona: "personal", folder: "Documents", when: ".*", into: "Documents restored"' $H/sheets.log; then
    rep restore 0 "$R; files match; sheet: $(tail -1 $H/sheets.log)"
else
    rep restore 1 "$R; rB: $(ls -AR $M/personal/rB 2>&1 | head -5 | tr '\n' ' '); log: $(tail -2 "$D/horreumd.log" | tr '\n' ' ')"
fi

# 12. Settings may not restore.
mkdir -p $M/personal/rC
R=$(as_ 1101 restore $DSK_UUID $DOM $G1 $M/personal/rC "x")
if echo "$R" | grep -q 'Refused("a restore is started only from Files' && [ -z "$(ls -A $M/personal/rC)" ]; then
    rep restore_only_from_files 0 "$R"
else
    rep restore_only_from_files 1 "$R"
fi

# 13. Nothing panicked.
if ! grep -qi "panick" "$D/horreumd.log" "$D/serve.log" && kill -0 $HD 2>/dev/null; then
    rep no_panic 0 "horreumd still running; log: $(head -3 "$D/horreumd.log" | tr '\n' ' ')"
else
    rep no_panic 1 "$(grep -i -A2 panick "$D/horreumd.log" "$D/serve.log" | head -4 | tr '\n' ' ')"
fi

kill $HD $SERVE 2>/dev/null
dmesg | grep 'tessera_fs: backup' | tail -20 || true
sleep 2
cat "$D/results"
sleep 1
cat "$D/results"
umount $M; umount $B
mdconfig -d -u "${SDEV#/dev/md}"; mdconfig -d -u "${BDEV#/dev/md}"
for id in $PK_ID $PKD_ID $VK_ID $DK_ID; do
    tessera-keyload drop $id >/dev/null 2>&1 || true
done
rm -rf $H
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
        out = send_cmd(proc, reader, f"printf '%s' '{b64s}' | b64decode -r > /var/tmp/stage_hk.sh && sh /var/tmp/stage_hk.sh", "STG", 120)
        add_row("stage_kernel", 0 if "STAGE_OK" in out else 1, f"staged kernel from {KERNEL_BIN.parent.name} + {TESSERA_KO.name}")

        p_reb = reader.pos()
        proc.stdin.write(b"reboot\r")
        proc.stdin.flush()
        _, p1 = reader.wait_for(rb"login:", 240, start_pos=p_reb)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p1)

        b64t = base64.b64encode(TEST_SH.encode()).decode()
        out2 = send_cmd(proc, reader, f"printf '%s' '{b64t}' | b64decode -r > /var/tmp/test_hk.sh && sh /var/tmp/test_hk.sh", "ENDHK", 900)
        (EVIDENCE_DIR / "guest-test.out").write_text(out2)
        seen, cut = set(), 0
        for m in re.finditer(r"RESULT\|([a-z_]+)\|([01])\|([^|\r\n]*)\|END", out2):
            if m.group(1) not in seen:
                seen.add(m.group(1))
                add_row(m.group(1), int(m.group(2)), m.group(3))
        cut = out2.count("RESULT|") - 2 * len(seen)
        if cut > 0:
            print(f"horreum-vm-check: {cut} result line(s) cut by console output", file=sys.stderr)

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
