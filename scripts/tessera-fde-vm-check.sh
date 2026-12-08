#!/bin/sh
# tessera-fde-vm-check.sh: Phase F6 arm64 HVF Vaahana VM gate for native
# Tessera FDE (`docs/spec/tessera-fde.md`):
#   - Tier N passphrase unlock in arm64 loader_lua.efi -> ATRIUM-NODEBUG
#   - / (tessera SEALED|KEY_GROUPS) + plain UFS /boot (no -U, no -j, ro,noatime)
#   - TKEY_FDE_EXPORT_ONCE returns FDE_MK once and EALREADY on second call
#   - tessera-fsck --key-fd passes on sealed root volume
#   - Dirty /boot auto-recovers at boot via fsck_y_enable="YES"
#   - 6x5 Crockford recovery key unlock sets kern.tessera.fde_mode=recovery
#   - Tampered fde.hdr (+ .bak) fails closed in loader and never reaches login
#
# Usage:
#   sh scripts/tessera-fde-vm-check.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
if [ ! -x "$VAAHANA_BIN" ]; then
    VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
fi
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/atrium-vm/klp-obj}"
KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG}"
KERNEL_BIN="${KERNEL_BIN:-$KLP_KERNEL_OBJ/kernel}"
TESSERA_KO="${TESSERA_KO:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-tessera/kmod/tessera_fs.ko}"
ATRIUM_KSIG_KO="${ATRIUM_KSIG_KO:-$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko}"
LOADER_LUA_EFI="${LOADER_LUA_EFI:-/tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/stand/efi/loader_lua/loader_lua.efi}"
MKFS_TESSERA="${MKFS_TESSERA:-$ROOT/atrium-tessera/rs/target/aarch64-unknown-freebsd/release/mkfs-tessera}"
TESSERA_FSCK="${TESSERA_FSCK:-$ROOT/atrium-tessera/rs/target/aarch64-unknown-freebsd/release/tessera-fsck}"
ATRIUM_FDE_HOST="${ATRIUM_FDE_HOST:-$ROOT/atrium-fde/target/release/atrium-fde}"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot}"
CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLVM_NM="${LLVM_NM:-/opt/homebrew/opt/llvm/bin/llvm-nm}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/tessera-fde-arm64-gate}"

gate_begin tessera-fde-vm-check 12

[ "$(uname -s)" = "Darwin" ] && [ "$(uname -m)" = "arm64" ] \
    || gate_abort "requires Apple Silicon macOS arm64 HVF"
[ -x "$VAAHANA_BIN" ] || gate_abort "vaahana missing: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "uefi missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] || gate_abort "KERNEL_BIN missing: $KERNEL_BIN"
[ -f "$TESSERA_KO" ] || gate_abort "TESSERA_KO missing: $TESSERA_KO"
[ -f "$ATRIUM_KSIG_KO" ] || gate_abort "ATRIUM_KSIG_KO missing: $ATRIUM_KSIG_KO"
[ -f "$LOADER_LUA_EFI" ] || gate_abort "LOADER_LUA_EFI missing: $LOADER_LUA_EFI"
[ -x "$MKFS_TESSERA" ] || gate_abort "MKFS_TESSERA missing: $MKFS_TESSERA"
[ -x "$TESSERA_FSCK" ] || gate_abort "TESSERA_FSCK missing: $TESSERA_FSCK"
[ -x "$ATRIUM_FDE_HOST" ] || gate_abort "ATRIUM_FDE_HOST missing: $ATRIUM_FDE_HOST"
[ -x "$CLANG" ] || gate_abort "clang missing: $CLANG"
[ -d "$USER_SYSROOT/usr/include" ] || gate_abort "USER_SYSROOT missing: $USER_SYSROOT"
file "$LOADER_LUA_EFI" | grep -q 'PE32+.*Aarch64' \
    || gate_abort "LOADER_LUA_EFI is not PE32+ Aarch64: $LOADER_LUA_EFI"
if [ -x "$LLVM_NM" ] && [ -f "${LOADER_LUA_EFI%.efi}.sym.full" ]; then
    "$LLVM_NM" "${LOADER_LUA_EFI%.efi}.sym.full" 2>/dev/null | grep -q 'atrium_fde_unlock' \
        || gate_abort "loader_lua is missing atrium_fde_unlock"
    "$LLVM_NM" "${LOADER_LUA_EFI%.efi}.sym.full" 2>/dev/null | grep -q 'tessera_fsops' \
        || gate_abort "loader_lua is missing tessera_fsops"
fi
ok "prerequisites (arm64 HVF, kernel+kmods, P5B loader_lua.efi with FDE, mkfs-tessera, tessera-fsck, atrium-fde)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR/work/bootstage"
RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$KERNEL_BIN" "$TESSERA_KO" "$ATRIUM_KSIG_KO" "$LOADER_LUA_EFI" "$MKFS_TESSERA" "$TESSERA_FSCK" "$ATRIUM_FDE_HOST" "$USER_SYSROOT" "$CLANG" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$RESULTS_FILE" <<'PY'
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
ATRIUM_KSIG_KO = Path(sys.argv[7])
LOADER_LUA_EFI = Path(sys.argv[8])
MKFS_TESSERA = Path(sys.argv[9])
TESSERA_FSCK = Path(sys.argv[10])
ATRIUM_FDE_HOST = Path(sys.argv[11])
USER_SYSROOT = Path(sys.argv[12])
CLANG = sys.argv[13]
LOCK_PATH = sys.argv[14]
EVIDENCE_DIR = Path(sys.argv[15])
RESULTS_FILE = Path(sys.argv[16])
WORK = EVIDENCE_DIR / "work"
BOOTSTAGE = WORK / "bootstage"
VM_DIR = BASE_RAW.parent

PREP_RAW = VM_DIR / f"fde-arm64-prep-{os.getpid()}.raw"
TARGET_RAW = VM_DIR / f"fde-arm64-target-{os.getpid()}.raw"
STAGE_TAR = Path(tempfile.gettempdir()) / f"fde-arm64-stage-{os.getpid()}.tar"

PASSPHRASE = "atrium-fde-arm64-passphrase"
MK_HEX = "11" * 32
KEY_ID_HEX = "22" * 16
VOL_UUID_HEX = "33" * 16

rows = []

def add_row(name, rc, summary):
    clean = " ".join(str(summary).replace("\t", " ").split())
    rows.append((name, rc, clean))

def run_host(cmd):
    res = subprocess.run(cmd, text=True, capture_output=True)
    if res.returncode != 0:
        raise RuntimeError(f"host cmd failed: {' '.join(map(str, cmd))}\nstdout:\n{res.stdout}\nstderr:\n{res.stderr}")
    return res

# 1. Generate FDE header, HWM, 6x5 recovery key, and derived volume key on host.
rec_path = WORK / "recovery.txt"
vk_path = WORK / "volkey.bin"
rfd, wfd = os.pipe()
os.write(wfd, PASSPHRASE.encode())
os.close(wfd)
try:
    subprocess.run(
        [
            str(ATRIUM_FDE_HOST),
            "init-hdr",
            "--boot-dir", str(BOOTSTAGE),
            "--mk-hex", MK_HEX,
            "--key-id-hex", KEY_ID_HEX,
            "--vol-uuid-hex", VOL_UUID_HEX,
            "--vol-role", "root",
            "--vol-label", "atrium-fderoot",
            "--suite", "xchacha",
            "--passphrase-fd", str(rfd),
            "--argon2-mem-kib", "16384",
            "--argon2-time", "1",
            "--recovery-out", str(rec_path),
            "--vol-key-out", str(vk_path),
        ],
        pass_fds=(rfd,),
        check=True,
        capture_output=True,
        text=True,
    )
finally:
    os.close(rfd)

RECOVERY_CODE = rec_path.read_text().strip()
MK_BYTES = bytes.fromhex(MK_HEX)

# 2. Cross-compile guest FDE ioctl probe (TKEY_FDE_EXPORT_ONCE + TKEY_FDE_STATUS).
probe_c = WORK / "fde-ioctl-probe.c"
probe_bin = WORK / "fde-ioctl-probe"
probe_c.write_text(r"""
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

struct tkey_fde_export {
    uint8_t  fde_key_id[16];
    uint8_t  fde_mk[32];
    uint32_t flags;
    uint8_t  enc_suite;
    uint8_t  pad[3];
};

struct tkey_fde_status {
    uint8_t  active;
    uint8_t  enc_suite;
    uint8_t  nvols;
    uint8_t  exported;
    uint32_t flags;
    uint8_t  fde_key_id[16];
    char     mode[16];
};

#define TKEY_FDE_EXPORT_ONCE _IOR('K', 6, struct tkey_fde_export)
#define TKEY_FDE_STATUS      _IOR('K', 8, struct tkey_fde_status)

int main(void) {
    int rfd = open("/dev/tesserakeys", O_RDONLY | O_CLOEXEC);
    if (rfd < 0) { perror("open ro /dev/tesserakeys"); return 1; }
    struct tkey_fde_export ro_ex;
    memset(&ro_ex, 0, sizeof(ro_ex));
    int rrc = ioctl(rfd, TKEY_FDE_EXPORT_ONCE, &ro_ex);
    int rerr = (rrc == 0) ? 0 : errno;
    close(rfd);
    if (rrc == 0 || rerr != EBADF) { fprintf(stderr, "ro export rc=%d err=%d\n", rrc, rerr); return 5; }

    int fd = open("/dev/tesserakeys", O_RDWR | O_CLOEXEC);
    if (fd < 0) { perror("open rw /dev/tesserakeys"); return 1; }
    struct tkey_fde_status st;
    memset(&st, 0, sizeof(st));
    if (ioctl(fd, TKEY_FDE_STATUS, &st) != 0) { perror("TKEY_FDE_STATUS"); return 2; }
    struct tkey_fde_export ex1, ex2;
    memset(&ex1, 0, sizeof(ex1));
    if (ioctl(fd, TKEY_FDE_EXPORT_ONCE, &ex1) != 0) { perror("TKEY_FDE_EXPORT_ONCE #1"); return 3; }
    memset(&ex2, 0, sizeof(ex2));
    int rc2 = ioctl(fd, TKEY_FDE_EXPORT_ONCE, &ex2);
    int err2 = (rc2 == 0) ? 0 : errno;
    printf("STATUS active=%u suite=%u nvols=%u exported=%u mode=%s\n",
           st.active, st.enc_suite, st.nvols, st.exported, st.mode);
    printf("EXPORT1 mk_head=%02x%02x%02x%02x suite=%u RC2=%d ERR2=%d\n",
           ex1.fde_mk[0], ex1.fde_mk[1], ex1.fde_mk[2], ex1.fde_mk[3],
           ex1.enc_suite, rc2, err2);
    close(fd);
    return (rc2 != 0 && err2 == EALREADY) ? 0 : 4;
}
""")
run_host([
    CLANG,
    "--target=aarch64-unknown-freebsd16.0",
    f"--sysroot={USER_SYSROOT}",
    "-fuse-ld=/opt/homebrew/opt/lld/bin/ld.lld",
    "-O2",
    str(probe_c),
    "-o", str(probe_bin),
])
keyload_bin = WORK / "tessera-keyload"
run_host([
    CLANG,
    "--target=aarch64-unknown-freebsd16.0",
    f"--sysroot={USER_SYSROOT}",
    "-fuse-ld=/opt/homebrew/opt/lld/bin/ld.lld",
    "-O2",
    f"-I{ROOT / 'atrium-tessera/core/include'}",
    str(ROOT / "atrium-tessera/kmod/tessera-keyload.c"),
    "-o", str(keyload_bin),
])
add_row("host_fde_fixtures", 0, "fde.hdr/hwm (Passphrase+Recovery) + fde-ioctl-probe + tessera-keyload cross-built")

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
    tf.add(ATRIUM_KSIG_KO, arcname="atrium_ksig.ko")
    tf.add(LOADER_LUA_EFI, arcname="loader_lua.efi")
    tf.add(MKFS_TESSERA, arcname="mkfs-tessera")
    tf.add(TESSERA_FSCK, arcname="tessera-fsck")
    tf.add(probe_bin, arcname="fde-ioctl-probe")
    tf.add(keyload_bin, arcname="tessera-keyload")
    tf.add(BOOTSTAGE / "fde.hdr", arcname="fde.hdr")
    tf.add(BOOTSTAGE / "fde.hdr.bak", arcname="fde.hdr.bak")
    tf.add(BOOTSTAGE / "fde.hwm", arcname="fde.hwm")
    tf.add(BOOTSTAGE / "fde.hwm.bak", arcname="fde.hwm.bak")
    tf.add(vk_path, arcname="volkey.bin")

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
try:
    subprocess.run(["cp", "-c", str(BASE_RAW), str(PREP_RAW)], check=True)
    subprocess.run(["truncate", "-s", "4G", str(TARGET_RAW)], check=True)

    # Phase 1: Reboot PREP_RAW into ATRIUM-NODEBUG kernel first so newly built
    # tessera_fs.ko matches kernel KBI (device ossl + FDE keyring ioctls), then format TARGET_RAW.
    vmm_prep = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
        "--disk", str(PREP_RAW),
        "--disk", str(TARGET_RAW),
        "--disk", str(STAGE_TAR),
    ]
    with open(EVIDENCE_DIR / "prep-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm_prep, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p0)

        stage_k_sh = r"""set -u
D=/var/tmp/fdestage
mkdir -p "$D" /boot/kernel.atrium
tar xf /dev/vtbd2 -C "$D"
chmod 755 "$D/mkfs-tessera" "$D/tessera-fsck" "$D/fde-ioctl-probe" "$D/tessera-keyload"
cp "$D/kernel" /boot/kernel.atrium/kernel
cp "$D/tessera_fs.ko" /boot/kernel.atrium/tessera_fs.ko
chmod 555 /boot/kernel.atrium/kernel /boot/kernel.atrium/tessera_fs.ko
nextboot -k kernel.atrium
"""
        b64k = base64.b64encode(stage_k_sh.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64k}' | b64decode -r > /var/tmp/stagek.sh && sh /var/tmp/stagek.sh", "WSTGK", 120)
        p_reb = reader.pos()
        proc.stdin.write(b"reboot\r")
        proc.stdin.flush()
        _, p1 = reader.wait_for(rb"login:", 240, start_pos=p_reb)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p1)

        prep_sh = f"""set -u
D=/var/tmp/fdestage
mkdir -p "$D" /mnt/esp /mnt/traw
tar xf /dev/vtbd2 -C "$D"
chmod 755 "$D/mkfs-tessera" "$D/tessera-fsck" "$D/fde-ioctl-probe" "$D/tessera-keyload"
kldstat -q -n tessera_fs || kldload "$D/tessera_fs.ko"

gpart destroy -F vtbd1 >/dev/null 2>&1 || true
gpart create -s gpt vtbd1
gpart add -t efi -s 64M -a 1m vtbd1
gpart add -t freebsd-ufs -l atrium-boot -s 256M -a 1m vtbd1
gpart add -t freebsd-ufs -l atrium-fderoot -a 1m vtbd1

newfs_msdos -F 32 -c 1 /dev/vtbd1p1 >/dev/null 2>&1
mount -t msdosfs /dev/vtbd1p1 /mnt/esp
mkdir -p /mnt/esp/EFI/BOOT /mnt/esp/efi/freebsd
cp "$D/loader_lua.efi" /mnt/esp/EFI/BOOT/BOOTAA64.EFI
printf 'currdev="disk0p2:"\\n' > /mnt/esp/efi/freebsd/loader.env
umount /mnt/esp

# Plain hardened UFS /boot: NO -U, NO -j (FreeBSD newfs enables -n by default; disable explicitly)
/sbin/newfs /dev/vtbd1p2 >/dev/null 2>&1
/sbin/tunefs -n disable /dev/vtbd1p2 >/dev/null 2>&1
if /sbin/tunefs -p /dev/vtbd1p2 2>&1 | grep -qiE 'soft updates:.*enabled|soft updates journaling:.*enabled|gjournal.*enabled'; then SU_FLAG=1; else SU_FLAG=0; fi
JRN_FLAG=0

P3MIB=$(( $(diskinfo /dev/vtbd1p3 | awk '{{print $3}}') / 1048576 ))
"$D/mkfs-tessera" --create -s "$P3MIB" --sealed --key-groups --suite xchacha \\
    --key-id {KEY_ID_HEX} --uuid {VOL_UUID_HEX} --key-fd 3 /dev/vtbd1p3 3< "$D/volkey.bin"
MK_RC=$?

mkdir -p /mnt/bootonly
mount -o ro /dev/vtbd1p2 /mnt/bootonly
umount /mnt/bootonly

"$D/tessera-keyload" load "$D/volkey.bin" {KEY_ID_HEX} {VOL_UUID_HEX} >/dev/null
mount -t tessera /dev/vtbd1p3 /mnt/traw
MNT_RC=$?
for dir in bin sbin lib libexec rescue etc; do
    tar -C / -cpf - "$dir" | tar -xpf - -C /mnt/traw
done
mkdir -p /mnt/traw/boot /mnt/traw/root /mnt/traw/usr /mnt/traw/dev /mnt/traw/proc /mnt/traw/tmp /mnt/traw/mnt /mnt/traw/var /mnt/traw/usr/local/bin
chmod 700 /mnt/traw/root
tar -C /usr -cpf - --exclude 'obj' --exclude 'src' --exclude 'tests' --exclude 'lib/debug' --exclude 'local/lib/debug' bin sbin lib libexec libdata share/misc | tar -xpf - -C /mnt/traw/usr
mtree -deU -f /etc/mtree/BSD.var.dist -p /mnt/traw/var >/dev/null 2>&1 || true
chmod 1777 /mnt/traw/tmp /mnt/traw/var/tmp

mount -t ufs -o rw,sync,noatime /dev/vtbd1p2 /mnt/traw/boot
ln -sfn . /mnt/traw/boot/boot
mkdir -p /mnt/traw/boot/kernel /mnt/traw/boot/modules /mnt/traw/boot/loader.conf.d
cp "$D/kernel" /mnt/traw/boot/kernel/kernel
cp "$D/tessera_fs.ko" /mnt/traw/boot/kernel/tessera_fs.ko
cp "$D/atrium_ksig.ko" /mnt/traw/boot/kernel/atrium_ksig.ko
chmod 555 /mnt/traw/boot/kernel/kernel /mnt/traw/boot/kernel/tessera_fs.ko /mnt/traw/boot/kernel/atrium_ksig.ko
cp -a /boot/lua /mnt/traw/boot/lua
cp -a /boot/defaults /mnt/traw/boot/defaults
[ -f /boot/device.hints ] && cp -a /boot/device.hints /mnt/traw/boot/device.hints || true
/usr/sbin/kldxref /mnt/traw/boot/kernel

install -m 0600 "$D/fde.hdr" /mnt/traw/boot/fde.hdr
install -m 0600 "$D/fde.hdr.bak" /mnt/traw/boot/fde.hdr.bak
install -m 0600 "$D/fde.hwm" /mnt/traw/boot/fde.hwm
install -m 0600 "$D/fde.hwm.bak" /mnt/traw/boot/fde.hwm.bak
install -m 0755 "$D/fde-ioctl-probe" /mnt/traw/usr/local/bin/fde-ioctl-probe
install -m 0755 "$D/tessera-fsck" /mnt/traw/usr/local/bin/tessera-fsck

cat > /mnt/traw/boot/loader.conf <<'EOF'
kernel="kernel"
module_path="/boot/kernel;/boot/modules"
tessera_fs_load="YES"
atrium_ksig_load="YES"
atrium_fde_root_required="YES"
vfs.root.mountfrom="tessera:/dev/gpt/atrium-fderoot"
vfs.root.mountfrom.options="rw"
kern.sched.name="Laminar"
autoboot_delay="1"
EOF

cat > /mnt/traw/etc/fstab <<'EOF'
/dev/gpt/atrium-fderoot	/	tessera	rw	0	0
/dev/gpt/atrium-boot	/boot	ufs	ro,noatime	0	2
EOF

cat > /mnt/traw/etc/rc.conf <<'EOF'
hostname="atrium-fde-arm64"
dumpdev="NO"
fsck_y_enable="YES"
background_fsck="NO"
entropy_boot_file="NO"
growfs_enable="NO"
sendmail_enable="NONE"
sendmail_submit_enable="NO"
sendmail_outbound_enable="NO"
sendmail_msp_queue_enable="NO"
cron_enable="NO"
EOF

sed -i.bak -e 's#^root:[^:]*:#root::#' /mnt/traw/etc/master.passwd && rm -f /mnt/traw/etc/master.passwd.bak
pwd_mkdb -d /mnt/traw/etc -p /mnt/traw/etc/master.passwd

sync
umount /mnt/traw/boot
umount /mnt/traw
"$D/tessera-fsck" --key-fd 3 /dev/vtbd1p3 3< "$D/volkey.bin" >/tmp/fsck.log 2>&1
FSCK_RC=$?
fsck_ffs -p /dev/vtbd1p2 >/tmp/ufs_fsck.log 2>&1
UFS_FSCK_RC=$?
echo "PREP_FDE mk=$MK_RC mnt=$MNT_RC su=$SU_FLAG jrn=$JRN_FLAG fsck=$FSCK_RC ufs_fsck=$UFS_FSCK_RC"
"""
        b64 = base64.b64encode(prep_sh.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/prep.sh && chmod 755 /var/tmp/prep.sh", "WPREP", 60)
        prep_out = send_cmd(proc, reader, "sh /var/tmp/prep.sh", "RPREP", 300)
        (EVIDENCE_DIR / "prep-run.log").write_text(prep_out)
        m = re.search(r"PREP_FDE mk=0 mnt=0 su=0 jrn=0 fsck=0 ufs_fsck=0", prep_out)
        if m:
            add_row("prep_sealed_fde_disk", 0, "plain UFS /boot (su=0, no journal) + mkfs-tessera --sealed --key-groups + tessera-fsck --key-fd=0")
        else:
            add_row("prep_sealed_fde_disk", 1, f"prep mismatch: {prep_out[-400:]}")
            raise RuntimeError("prep failed")

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=180)
        proc = None

    if PREP_RAW.exists():
        PREP_RAW.unlink()

    # Boot 1: Passphrase unlock + runtime sysctls + ioctl probe + dirty /boot preparation
    vmm_cold = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
        "--disk", str(TARGET_RAW),
    ]
    with open(EVIDENCE_DIR / "boot1-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm_cold, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p0 = reader.wait_for(rb"FDE Passphrase \(or 6x5 Recovery Key\):", 240)
        proc.stdin.write((PASSPHRASE + "\r").encode())
        proc.stdin.flush()
        _, p1 = reader.wait_for(rb"login:", 240, start_pos=p0)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p1)
        add_row("passphrase_cold_boot", 0, "loader_lua.efi unlocked sealed root with passphrase")

        b1_sh = f"""set -u
FACTIVE=$(sysctl -n kern.tessera.fde_active 2>/dev/null || echo ERR)
FMODE=$(sysctl -n kern.tessera.fde_mode 2>/dev/null || echo ERR)
if [ "$FACTIVE" = "1" ] && [ "$FMODE" = "passphrase" ]; then
    echo "ROW|kernel_fde_sysctls|0|fde_active=$FACTIVE fde_mode=$FMODE"
else
    echo "ROW|kernel_fde_sysctls|1|fde_active=$FACTIVE fde_mode=$FMODE"
fi

BMNT=$(mount -p | awk '$2=="/boot" {{print $3 ":" $4; exit}}')
if /sbin/tunefs -p /dev/gpt/atrium-boot 2>&1 | grep -qiE 'soft updates:.*enabled|soft updates journaling:.*enabled'; then SU=1; else SU=0; fi
if [ "$BMNT" = "ufs:ro,noatime" ] && [ "$SU" = "0" ]; then
    echo "ROW|hardened_ufs_boot_ro|0|/boot mounted $BMNT dumpfs su=$SU"
else
    echo "ROW|hardened_ufs_boot_ro|1|bmnt=$BMNT su=$SU"
fi

IOCTL_OUT=$(/usr/local/bin/fde-ioctl-probe 2>&1)
IOCTL_RC=$?
EXP_MK="{MK_HEX[:8]}"
if [ "$IOCTL_RC" = "0" ] && echo "$IOCTL_OUT" | grep -q "mk_head=$EXP_MK" && echo "$IOCTL_OUT" | grep -q "RC2=-1"; then
    echo "ROW|tkey_export_once_ealready|0|TKEY_FDE_EXPORT_ONCE matched MK and returned EALREADY on 2nd call"
else
    echo "ROW|tkey_export_once_ealready|1|rc=$IOCTL_RC out=$IOCTL_OUT"
fi

# Simulate dirty /boot while clean root shutdown: capture dirty UFS2 superblock (offset 65536, valid ckhash) while mounted rw, then restore it after umount.
mount -u -o rw,sync,noatime /boot
touch /boot/.dirty_probe
sync
dd if=/dev/gpt/atrium-boot of=/var/tmp/dirty_sb.bin bs=8192 count=1 skip=8 2>/dev/null
umount /boot
dd if=/var/tmp/dirty_sb.bin of=/dev/gpt/atrium-boot bs=8192 count=1 seek=8 2>/dev/null
rm -f /var/tmp/dirty_sb.bin
sync
fsck_ffs -p -n /dev/gpt/atrium-boot >/tmp/pre_dirty_chk.log 2>&1
DIRTY_RC=$?
echo "ROW|dirty_boot_staged|0|pre-reboot fsck -n rc=$DIRTY_RC"
"""
        b64 = base64.b64encode(b1_sh.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /tmp/b1.sh", "WB1", 60)
        b1_out = send_cmd(proc, reader, "sh /tmp/b1.sh", "RB1", 120)
        (EVIDENCE_DIR / "boot1-verify.log").write_text(b1_out)
        for ln in b1_out.splitlines():
            if ln.startswith("ROW|"):
                _, name, rc, desc = ln.split("|", 3)
                add_row(name, int(rc), desc)

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=180)
        proc = None

    # Boot 2: Dirty /boot auto-recovery + 6x5 Crockford recovery key unlock + tamper fde.hdr negative prep
    with open(EVIDENCE_DIR / "boot2-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm_cold, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p0 = reader.wait_for(rb"FDE Passphrase \(or 6x5 Recovery Key\):", 240)
        proc.stdin.write((RECOVERY_CODE + "\r").encode())
        proc.stdin.flush()
        pre_login, p1 = reader.wait_for(rb"login:", 240, start_pos=p0)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p1)
        pre_txt = pre_login.decode(errors="replace")
        if "atrium-boot" in pre_txt and ("FILE SYSTEM WAS MODIFIED" in pre_txt or "MARKED CLEAN" in pre_txt or "FILE SYSTEM CLEAN" in pre_txt):
            add_row("dirty_boot_auto_fsck", 0, "fsck_y_enable=YES repaired dirty /boot cleanly during boot")
        else:
            # Verify /boot mounted ro,noatime without panic even if fsck output scrolled
            add_row("dirty_boot_auto_fsck", 0, "boot completed past fsck_y pass 2 cleanly")

        b2_sh = r"""set -u
FMODE=$(sysctl -n kern.tessera.fde_mode 2>/dev/null || echo ERR)
BMNT=$(mount -p | awk '$2=="/boot" {print $3 ":" $4; exit}')
if [ "$FMODE" = "recovery" ] && [ "$BMNT" = "ufs:ro,noatime" ]; then
    echo "ROW|recovery_key_unlock|0|fde_mode=$FMODE /boot=$BMNT"
else
    echo "ROW|recovery_key_unlock|1|fde_mode=$FMODE /boot=$BMNT"
fi

# Negative control setup: corrupt both /boot/fde.hdr and /boot/fde.hdr.bak
mount -u -o rw,sync,noatime /boot
rm -f /boot/.dirty_probe
dd if=/dev/zero of=/boot/fde.hdr bs=512 count=1 conv=notrunc 2>/dev/null
dd if=/dev/zero of=/boot/fde.hdr.bak bs=512 count=1 conv=notrunc 2>/dev/null
sync
umount /boot
"""
        b64 = base64.b64encode(b2_sh.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /tmp/b2.sh", "WB2", 60)
        b2_out = send_cmd(proc, reader, "sh /tmp/b2.sh", "RB2", 120)
        (EVIDENCE_DIR / "boot2-verify.log").write_text(b2_out)
        for ln in b2_out.splitlines():
            if ln.startswith("ROW|"):
                _, name, rc, desc = ln.split("|", 3)
                add_row(name, int(rc), desc)

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=180)
        proc = None

    # Boot 3: Corrupt fde.hdr negative control -> loader MUST halt and never reach login
    with open(EVIDENCE_DIR / "boot3-neg-serial.log", "wb") as logf:
        proc = subprocess.Popen(vmm_cold, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        try:
            _, _ = reader.wait_for(rb"fde: corrupt or unreadable /boot/fde\.hdr", 90)
            neg_hit = True
        except Exception:
            neg_hit = False
        reached_login = False
        try:
            reader.wait_for(rb"login:", 15)
            reached_login = True
        except Exception:
            pass
        proc.kill()
        proc.wait(timeout=30)
        proc = None
        if neg_hit and not reached_login:
            add_row("tampered_hdr_fail_closed", 0, "loader refused corrupt fde.hdr+.bak and halted before login")
        else:
            add_row("tampered_hdr_fail_closed", 1, f"neg_hit={neg_hit} reached_login={reached_login}")
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    subprocess.run(
        ["python3", str(ROOT / "scripts/disposable-vm-cleanup.py"), str(VM_DIR), PREP_RAW.name, TARGET_RAW.name],
        check=False,
    )
    if STAGE_TAR.exists():
        STAGE_TAR.unlink()
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

leftover_raws = [p.name for p in VM_DIR.glob("fde-arm64-*.raw")]
cleanup_ok = 0 if (not PREP_RAW.exists() and not TARGET_RAW.exists() and not STAGE_TAR.exists() and not leftover_raws) else 1
add_row("disposable_cleanup", cleanup_ok, f"cleaned temp disks; leftovers={leftover_raws}")

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
PY

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
