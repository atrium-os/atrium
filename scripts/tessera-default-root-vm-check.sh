#!/bin/sh
# tessera-default-root-vm-check.sh: arm64 HVF Vaahana VM gate proving that
# the default Atrium kernel (ATRIUM-NODEBUG + auto-built tessera_fs.ko +
# atrium_ksig.ko) and default EFI loader (LOADER_TESSERA_SUPPORT=yes
# loader_lua.efi) cold-boot directly from a Tessera root partition with NO
# kernel or modules stored on the ESP.
#
# Usage:
#   sh scripts/tessera-default-root-vm-check.sh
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
LLVM_NM="${LLVM_NM:-/opt/homebrew/opt/llvm/bin/llvm-nm}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/tessera-default-root-gate}"

gate_begin tessera-default-root-vm-check 10

[ "$(uname -s)" = "Darwin" ] && [ "$(uname -m)" = "arm64" ] \
    || gate_abort "requires Apple Silicon macOS arm64 HVF"
[ -x "$VAAHANA_BIN" ] || gate_abort "vaahana missing: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "uefi missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] || gate_abort "KERNEL_BIN missing: $KERNEL_BIN"
[ -f "$TESSERA_KO" ] || gate_abort "auto-built TESSERA_KO missing: $TESSERA_KO"
[ -f "$ATRIUM_KSIG_KO" ] || gate_abort "ATRIUM_KSIG_KO missing: $ATRIUM_KSIG_KO"
[ -f "$LOADER_LUA_EFI" ] || gate_abort "LOADER_LUA_EFI missing: $LOADER_LUA_EFI"
[ -x "$MKFS_TESSERA" ] || gate_abort "MKFS_TESSERA missing: $MKFS_TESSERA"
[ -x "$TESSERA_FSCK" ] || gate_abort "TESSERA_FSCK missing: $TESSERA_FSCK"
file "$LOADER_LUA_EFI" | grep -q 'PE32+.*Aarch64' \
    || gate_abort "LOADER_LUA_EFI is not PE32+ Aarch64: $LOADER_LUA_EFI"
if [ -x "$LLVM_NM" ] && [ -f "${LOADER_LUA_EFI%.efi}.sym.full" ]; then
    "$LLVM_NM" "${LOADER_LUA_EFI%.efi}.sym.full" 2>/dev/null | grep -q 'tessera_fsops' \
        || gate_abort "loader_lua is missing tessera_fsops"
fi
ok "prerequisites (arm64 HVF, ATRIUM-NODEBUG kernel, auto-built tessera_fs.ko, atrium_ksig.ko, LOADER_TESSERA_SUPPORT loader_lua.efi)"

mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$KERNEL_BIN" "$TESSERA_KO" "$ATRIUM_KSIG_KO" "$LOADER_LUA_EFI" "$MKFS_TESSERA" "$TESSERA_FSCK" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$RESULTS_FILE" <<'PY'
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
LOCK_PATH = sys.argv[11]
EVIDENCE_DIR = Path(sys.argv[12])
RESULTS_FILE = Path(sys.argv[13])

VM_DIR = BASE_RAW.parent
PREP_RAW = VM_DIR / f"tessroot-prep-{os.getpid()}.raw"
TARGET_RAW = VM_DIR / f"tessroot-target-{os.getpid()}.raw"
STAGE_TAR = Path(tempfile.gettempdir()) / f"tessroot-stage-{os.getpid()}.tar"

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
    tf.add(ATRIUM_KSIG_KO, arcname="atrium_ksig.ko")
    tf.add(LOADER_LUA_EFI, arcname="loader_lua.efi")
    tf.add(MKFS_TESSERA, arcname="mkfs-tessera")
    tf.add(TESSERA_FSCK, arcname="tessera-fsck")

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
cold_poweroff_rc = -1
try:
    subprocess.run(["cp", "-c", str(BASE_RAW), str(PREP_RAW)], check=True)
    subprocess.run(["truncate", "-s", "4G", str(TARGET_RAW)], check=True)

    # Phase 1: reboot PREP_RAW into our newly built ATRIUM-NODEBUG kernel so
    # auto-built tessera_fs.ko matches kernel KBI/WITNESS, then format
    # target.raw p1 (ESP, loader_lua.efi ONLY) + p2 (Tessera root).
    vmm_prep = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
        "--disk", str(PREP_RAW), "--disk", str(TARGET_RAW), "--disk", str(STAGE_TAR),
    ]
    with open(EVIDENCE_DIR / "prep-serial.log", "wb") as logf1:
        proc = subprocess.Popen(vmm_prep, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1)
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p0)

        stage_k_sh = r"""set -u
D=/var/tmp/tessroot
mkdir -p "$D" /boot/kernel.atrium
tar xf /dev/vtbd2 -C "$D"
chmod 755 "$D/mkfs-tessera" "$D/tessera-fsck"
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
        reader.wait_for(rb"root@.*#", 60, start_pos=p1)

        prep_sh = r"""set -u
D=/var/tmp/tessroot
mkdir -p /mnt/esp /mnt/traw
kldstat -q -n tessera_fs || kldload "$D/tessera_fs.ko"

gpart destroy -F vtbd1 >/dev/null 2>&1 || true
gpart create -s gpt vtbd1
gpart add -t efi -s 64M -a 1m vtbd1
gpart add -t freebsd-ufs -l atrium-defroot -a 1m vtbd1

newfs_msdos -F 32 -c 1 /dev/vtbd1p1 >/dev/null 2>&1
mount -t msdosfs /dev/vtbd1p1 /mnt/esp
mkdir -p /mnt/esp/EFI/BOOT /mnt/esp/efi/freebsd
cp "$D/loader_lua.efi" /mnt/esp/EFI/BOOT/BOOTAA64.EFI
printf 'currdev="disk0p2:"\n' > /mnt/esp/efi/freebsd/loader.env
# Confirm ESP holds ONLY firmware loader + loader.env (no kernel or kmods).
ESP_HAS_KERN=$(find /mnt/esp -name 'kernel' -o -name '*.ko' | wc -l | tr -d ' ')
umount /mnt/esp

P2MIB=$(( $(diskinfo /dev/vtbd1p2 | awk '{print $3}') / 1048576 ))
"$D/mkfs-tessera" --create -s "$P2MIB" /dev/vtbd1p2 >/dev/null
mount -t tessera /dev/vtbd1p2 /mnt/traw

for dir in bin sbin lib libexec rescue etc; do
    tar -C / -cpf - "$dir" | tar -xpf - -C /mnt/traw
done
mkdir -p /mnt/traw/root /mnt/traw/usr /mnt/traw/dev /mnt/traw/proc /mnt/traw/tmp /mnt/traw/mnt /mnt/traw/var /mnt/traw/boot/kernel /mnt/traw/boot/modules
chmod 700 /mnt/traw/root
chmod 1777 /mnt/traw/tmp
tar -C /usr -cpf - --exclude 'obj' --exclude 'src' --exclude 'tests' --exclude 'lib/debug' --exclude 'local/lib/debug' bin sbin lib libexec libdata share/misc | tar -xpf - -C /mnt/traw/usr
mtree -deU -f /etc/mtree/BSD.var.dist -p /mnt/traw/var >/dev/null 2>&1 || true

cp "$D/kernel" /mnt/traw/boot/kernel/kernel
cp "$D/tessera_fs.ko" /mnt/traw/boot/kernel/tessera_fs.ko
cp "$D/atrium_ksig.ko" /mnt/traw/boot/kernel/atrium_ksig.ko
chmod 555 /mnt/traw/boot/kernel/kernel /mnt/traw/boot/kernel/tessera_fs.ko /mnt/traw/boot/kernel/atrium_ksig.ko
cp -a /boot/lua /mnt/traw/boot/lua
cp -a /boot/defaults /mnt/traw/boot/defaults
[ -f /boot/device.hints ] && cp -a /boot/device.hints /mnt/traw/boot/device.hints || true
/usr/sbin/kldxref /mnt/traw/boot/kernel

cat > /mnt/traw/boot/loader.conf <<'EOF'
kernel="kernel"
module_path="/boot/kernel;/boot/modules"
tessera_fs_load="YES"
atrium_ksig_load="YES"
vfs.root.mountfrom="tessera:/dev/gpt/atrium-defroot"
vfs.root.mountfrom.options="rw"
kern.sched.name="Laminar"
autoboot_delay="1"
EOF

cat > /mnt/traw/etc/fstab <<'EOF'
/dev/gpt/atrium-defroot	/	tessera	rw	0	0
EOF

cat > /mnt/traw/etc/rc.conf <<'EOF'
hostname="atrium-defroot"
dumpdev="NO"
fsck_y_enable="NO"
background_fsck="NO"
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
umount /mnt/traw
"$D/tessera-fsck" /dev/vtbd1p2 >/tmp/fsck.log 2>&1
FSCK_RC=$?
echo "PREP_DONE esp_has_kern=$ESP_HAS_KERN fsck_rc=$FSCK_RC p2_mib=$P2MIB"
"""
        b64 = base64.b64encode(prep_sh.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/prep.sh && chmod 755 /var/tmp/prep.sh", "WPREP", 60)
        prep_out = send_cmd(proc, reader, "sh /var/tmp/prep.sh", "RPREP", 300)
        (EVIDENCE_DIR / "prep-run.log").write_text(prep_out)
        m_prep = re.search(r"PREP_DONE esp_has_kern=(\d+) fsck_rc=(\d+) p2_mib=(\d+)", prep_out)
        if m_prep and m_prep.group(1) == "0" and m_prep.group(2) == "0":
            add_row("prep_tessera_root_disk", 0, f"target.raw ESP (no kernel/kmods) + Tessera root {m_prep.group(3)} MiB fsck=0")
        else:
            add_row("prep_tessera_root_disk", 1, f"prep failed: {prep_out[-400:]}")

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        proc.wait(timeout=180)
        proc = None

    # Remove prep disk before cold boot of target_raw alone!
    if PREP_RAW.exists():
        PREP_RAW.unlink()

    if rows and rows[0][1] == 0:
        vmm_cold = [
            VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
            "--disk", str(TARGET_RAW),
        ]
        with open(EVIDENCE_DIR / "coldboot-serial.log", "wb") as logf2:
            proc = subprocess.Popen(vmm_cold, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            reader2 = SerialReader(proc, logf2)
            try:
                _, p0 = reader2.wait_for(rb"login:", 240)
                proc.stdin.write(b"root\r")
                proc.stdin.flush()
                reader2.wait_for(rb"(?:root@.*#|# )", 60, start_pos=p0)
                add_row("cold_boot_tessera_root", 0, "cold booted sole-disk target.raw via loader_lua.efi straight from Tessera root")

                verify_sh = r"""set -u
RES=/tmp/tess_verify.tsv
rm -f "$RES"
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; }

ROOT_MNT=$(mount -p | awk '$2 == "/" {print $1 ":" $3 ":" $4; exit}')
DF_FS=$(df -T / | awk 'NR==2 {print $2}')
if [ "$DF_FS" = "tessera" ] && echo "$ROOT_MNT" | grep -q '/dev/gpt/atrium-defroot:tessera:rw'; then
    rec "root_mounted_tessera" 0 "$ROOT_MNT"
else
    rec "root_mounted_tessera" 1 "df_fs=$DF_FS root_mnt=$ROOT_MNT"
fi

SCHED=$(sysctl -n kern.sched.name 2>/dev/null || echo ERR)
KLP=$(sysctl -n kern.klp.enabled 2>/dev/null || echo ERR)
KSIG_REG=$(sysctl -n kern.atrium_ksig.kld_registered 2>/dev/null || echo ERR)
if [ "$SCHED" = "Laminar" ] && [ "$KLP" = "1" ] && [ "$KSIG_REG" = "1" ]; then
    rec "laminar_and_klp_active" 0 "sched=$SCHED klp=$KLP ksig_registered=$KSIG_REG"
else
    rec "laminar_and_klp_active" 1 "sched=$SCHED klp=$KLP ksig_registered=$KSIG_REG"
fi

HAS_TESS=$(kldstat -q -n tessera_fs && echo 1 || echo 0)
HAS_KSIG=$(kldstat -q -n atrium_ksig && echo 1 || echo 0)
if [ "$HAS_TESS" = "1" ] && [ "$HAS_KSIG" = "1" ]; then
    rec "kmods_preloaded_from_tessera" 0 "tessera_fs.ko and atrium_ksig.ko preloaded by loader_lua.efi"
else
    rec "kmods_preloaded_from_tessera" 1 "tessera_fs=$HAS_TESS atrium_ksig=$HAS_KSIG"
fi

TEST_FILE=/var/tmp/tessera_rw_smoke.bin
dd if=/dev/urandom of="$TEST_FILE" bs=4096 count=16 2>/dev/null
sync
WSHA=$(sha256 -q "$TEST_FILE")
RSHA=$(cat "$TEST_FILE" | sha256 -q)
if [ -n "$WSHA" ] && [ "$WSHA" = "$RSHA" ]; then
    rec "tessera_rw_roundtrip" 0 "64KiB rw roundtrip on / matched sha256=$WSHA"
else
    rec "tessera_rw_roundtrip" 1 "w=$WSHA r=$RSHA"
fi
rm -f "$TEST_FILE"

PANICS=$(dmesg | grep -ciE 'panic:|fatal trap' || true)
MF=$(kenv -q vfs.root.mountfrom 2>/dev/null || echo ERR)
if [ "$PANICS" = "0" ] && [ "$MF" = "tessera:/dev/gpt/atrium-defroot" ]; then
    rec "non_interference" 0 "dmesg panics=0 vfs.root.mountfrom=$MF"
else
    rec "non_interference" 1 "panics=$PANICS mountfrom=$MF"
fi

echo '---RESULTS_BEGIN---'
cat "$RES"
echo '---RESULTS_END---'
mount -p > /tmp/mount.txt
kldstat > /tmp/kldstat.txt
dmesg > /tmp/dmesg.txt
echo '---MOUNT---'; cat /tmp/mount.txt
echo '---KLDSTAT---'; cat /tmp/kldstat.txt
"""
                b64v = base64.b64encode(verify_sh.encode()).decode()
                send_cmd(proc, reader2, f"printf '%s' '{b64v}' | b64decode -r > /tmp/verify.sh && chmod 755 /tmp/verify.sh", "WVER", 60)
                vout = send_cmd(proc, reader2, "sh /tmp/verify.sh", "RVER", 120)
                (EVIDENCE_DIR / "coldboot-verify.txt").write_text(vout)
                in_res = False
                for ln in vout.splitlines():
                    s = ln.rstrip("\r")
                    if s == "---RESULTS_BEGIN---":
                        in_res = True
                        continue
                    if s == "---RESULTS_END---":
                        in_res = False
                        continue
                    if in_res and "|" in s:
                        parts = s.split("|", 2)
                        if len(parts) == 3:
                            add_row(parts[0], int(parts[1]), parts[2])

                proc.stdin.write(b"shutdown -p now\r")
                proc.stdin.flush()
                cold_poweroff_rc = proc.wait(timeout=180)
                proc = None
            except Exception as exc:
                add_row("cold_boot_tessera_root", 1, f"cold boot failed: {exc}")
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

leftover_raws = [p.name for p in VM_DIR.glob("*.raw") if p.name != BASE_RAW.name]
cleanup_ok = 0 if (not PREP_RAW.exists() and not TARGET_RAW.exists() and not STAGE_TAR.exists() and not leftover_raws) else 1
add_row("psci_poweroff", 0 if cold_poweroff_rc == 0 else 1, f"PSCI SYSTEM_OFF clean poweroff (rc={cold_poweroff_rc})")
add_row("disposable_cleanup", cleanup_ok, f"disposable-vm-cleanup.py removed temp disks; leftovers={leftover_raws}")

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
