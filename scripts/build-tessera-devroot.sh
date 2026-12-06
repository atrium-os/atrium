#!/bin/sh
# Build a FULL DEV Tessera root on a spare disk (default vtbd3, the Mac dev VM's
# tessera-devroot.img, ~25 GiB; the amd64 cloud VM passes D=vtbd1): the
# stripped multiuser root (build_multiuser_boot.sh) plus the dev toolchain
# (/usr/src, /usr/obj, /usr/include, /usr/local), network (DHCP), sshd with the
# vssh key, and a boot-time 9p mount of the host share at /mnt/host — so the dev
# VM can boot ENTIRELY on Tessera and do real work (kernel/kmod builds, git,
# edit-compile). ZFS vm.qcow2 stays untouched as the fallback. Runs INSIDE the
# ZFS dev VM.
set -e
# Arch-neutral: the EFI loader name follows the machine (BOOTAA64 / BOOTX64).
# Overrides: D (target disk), BIN (mkfs-tessera + tessera-fsck dir), KMOD,
# LOADER, EXCLUDE_OBJ=1 (skip /usr/obj, for small cloud disks).
D=${D:-vtbd3}
case $(uname -m) in
    arm64)  TRIPLE=aarch64-unknown-freebsd; EFIBOOT=BOOTAA64.EFI ;;
    amd64)  TRIPLE=x86_64-unknown-freebsd;  EFIBOOT=BOOTX64.EFI ;;
    *) echo "unsupported machine $(uname -m)"; exit 1 ;;
esac
BIN=${BIN:-/mnt/host/atrium-tessera/rs/target/$TRIPLE/release}
KMOD=${KMOD:-/mnt/host/atrium-tessera/kmod/tessera_fs.ko}
LOADER=${LOADER:-$(find /usr/obj -name loader_lua.efi | head -1)}
test -n "$LOADER"; test -e "$KMOD"
kldstat -q -n tessera_fs || kldload "$KMOD"
umount /mnt/espd 2>/dev/null || true; umount /mnt/tpd 2>/dev/null || true
T=/mnt/tpd

echo "=== partition $D: EFI(64M) + tessera(rest) ==="
gpart destroy -F $D 2>/dev/null || true
gpart create -s gpt $D
gpart add -t efi -s 64M -a 1m $D
gpart add -t freebsd-ufs -a 1m $D

echo "=== ESP (p1) ==="
newfs_msdos -F 32 -c 1 /dev/${D}p1 >/dev/null 2>&1
mkdir -p /mnt/espd; mount -t msdosfs /dev/${D}p1 /mnt/espd
mkdir -p /mnt/espd/EFI/BOOT /mnt/espd/efi/freebsd
cp "$LOADER" /mnt/espd/EFI/BOOT/$EFIBOOT
printf 'currdev="disk0p2:"\n' > /mnt/espd/efi/freebsd/loader.env
umount /mnt/espd

echo "=== tessera (p2): full dev userland ==="
P2MIB=$(( $(diskinfo /dev/${D}p2 | awk '{print $3}') / 1048576 ))
echo "    p2 = ${P2MIB} MiB"
$BIN/mkfs-tessera --create -s "$P2MIB" /dev/${D}p2 >/dev/null 2>&1
mkdir -p $T; mount -t tessera /dev/${D}p2 $T

cd /
echo "--- base bin/lib dirs ---"
for d in bin sbin lib libexec rescue; do
    echo "    $d"; tar -cpf - $d | tar -xpf - -C $T
done
echo "--- /usr FULL incl src/obj/include/local (minus debug/tests) — large ---"
if [ "${EXCLUDE_OBJ:-0}" = 1 ]; then XOBJ="--exclude usr/obj"; else XOBJ=""; fi
# shellcheck disable=SC2086
tar -cpf - --exclude usr/lib/debug --exclude usr/tests $XOBJ usr | tar -xpf - -C $T
echo "--- /etc ---"
tar -cpf - etc | tar -xpf - -C $T
echo "--- fresh /root + vssh key ---"
mkdir -p $T/root/.ssh; chmod 700 $T/root; chmod 700 $T/root/.ssh
cp /root/.ssh/authorized_keys $T/root/.ssh/ 2>/dev/null || true
echo "--- runtime dir skeleton + /var + 9p mountpoint ---"
mkdir -p $T/dev $T/proc $T/tmp $T/mnt $T/media $T/var $T/mnt/host
chmod 1777 $T/tmp
mtree -deU -f $T/etc/mtree/BSD.var.dist -p $T/var >/dev/null 2>&1 || true

echo "=== kernel + tessera_fs.ko + atrium_ksig.ko + lua loader ==="
mkdir -p $T/boot/kernel
KSRC=""
if [ -f /boot/atrium/kernel ]; then
    KSRC=/boot/atrium
elif [ -f /boot/laminar/kernel ]; then
    KSRC=/boot/laminar
else
    KSRC=/boot/kernel
fi
cp "$KSRC/kernel" $T/boot/kernel/kernel
# Modules built alongside the Atrium kernel (zfs, pf, ...) come too.
cp "$KSRC"/*.ko $T/boot/kernel/ 2>/dev/null || true
# loader.conf preloads p9fs; portcullis jails need nullfs + unionfs. All must be
# built from the SAME tree as the kernel: a stock /boot/kernel copy fails
# with "depends on kernel - version mismatch", and jails then die at
# mount_nullfs. If $KSRC lacks them, build them from /usr/src (the
# fork tree).
for m in p9fs nullfs unionfs tmpfs fdescfs; do
    [ -e $T/boot/kernel/$m.ko ] && continue
    o=$(cd /usr/src/sys/modules/$m && make -V .OBJDIR)
    [ -f $o/$m.ko ] || (cd /usr/src/sys/modules/$m && make SYSDIR=/usr/src/sys >/dev/null)
    cp $o/$m.ko $T/boot/kernel/
done
cp "$KMOD" $T/boot/kernel/tessera_fs.ko
for _ksig in /boot/modules/atrium_ksig.ko /boot/kernel/atrium_ksig.ko /mnt/host/atrium-ksig/kmod/atrium_ksig.ko; do
    if [ -f "$_ksig" ]; then
        cp "$_ksig" $T/boot/kernel/atrium_ksig.ko
        break
    fi
done
cp -a /boot/lua $T/boot/lua
cp -a /boot/defaults $T/boot/defaults
cp -a /boot/device.hints $T/boot/device.hints 2>/dev/null || true

echo "=== loader.conf (tessera root, p9fs preloaded) ==="
cat > $T/boot/loader.conf <<'EOF'
kernel="kernel"
module_path="/boot/kernel"
tessera_fs_load="YES"
atrium_ksig_load="YES"
p9fs_load="YES"
nullfs_load="YES"
vfs.root.mountfrom="tessera:/dev/vtbd0p2"
vfs.root.mountfrom.options="rw"
kern.sched.name="Laminar"
autoboot_delay="2"
EOF
# amd64 (QEMU q35): FreeBSD's MSI blacklist matches q35's emulated Intel host
# bridge (8086:29c0), so pci_alloc_msix fails for gpusim and atrium-gpu-amd
# falls back to polling (no IRQ, kqueue syncobjs never fire). The bridge is
# virtual and its MSI works.
if [ "$(uname -m)" = amd64 ]; then
    echo 'hw.pci.honor_msi_blacklist="0"' >> $T/boot/loader.conf
    echo 'hw.dmar.enable="1"' >> $T/boot/loader.conf
else
    echo 'tpm_load="YES"' >> $T/boot/loader.conf
fi

echo "=== /etc: fstab (tessera root + 9p host share), rc.conf (net+sshd) ==="
cat > $T/etc/fstab <<'EOF'
/dev/vtbd0p2	/		tessera	rw		0	0
bsd_share	/mnt/host	p9fs	trans=virtio,rw,late,failok	0	0
EOF
# Keep the source root's service settings (the Portcullis stack's
# atrium_*_enable, devfs_rulesets, pf_*, gateway_enable written by
# deploy-portcullis.sh). Dropping them leaves jaild down and devfs ruleset 22
# empty, so every jail is refused. ZFS-only and identity lines are dropped;
# the devroot lines below come last and win.
grep -vE '^(zfs_enable|zfsd_enable|zpool_[a-z]*|growfs_enable|hostname|ifconfig_[A-Za-z0-9_]*|kld_list)=' /etc/rc.conf > $T/etc/rc.conf 2>/dev/null || true
for _rc in atrium-ab-commit atrium-liveupd; do
    if [ -f "/mnt/host/etc/rc.d/$_rc" ]; then
        install -m 755 "/mnt/host/etc/rc.d/$_rc" "$T/etc/rc.d/$_rc"
    elif [ -f "/etc/rc.d/$_rc" ]; then
        install -m 755 "/etc/rc.d/$_rc" "$T/etc/rc.d/$_rc"
    fi
done
cat >> $T/etc/rc.conf <<'EOF'
hostname="atrium-devroot"
ifconfig_vtnet0="DHCP"
sshd_enable="YES"
atrium_ab_commit_enable="YES"
atrium_liveupd_enable="YES"
sendmail_enable="NONE"
sendmail_submit_enable="NO"
sendmail_outbound_enable="NO"
sendmail_msp_queue_enable="NO"
update_motd="NO"
# No kernel crash dumps: a dump is the whole of RAM, decrypted mail and
# keys included, written to swap (mail.md §6.4a A3). Off until encrypted
# dumps (dumpon -k) are set up.
dumpdev="NO"
EOF
rm -f $T/etc/rc.conf.d/* 2>/dev/null || true
# passwordless root for the console; key auth (authorized_keys) covers ssh
sed -i.bak -e 's#^root:[^:]*:#root::#' $T/etc/master.passwd && rm -f $T/etc/master.passwd.bak
pwd_mkdb -d $T/etc -p $T/etc/master.passwd

sync
umount $T
echo "=== fsck ==="
$BIN/tessera-fsck /dev/${D}p2 2>&1 | tail -4
echo "=== DONE build_devroot ==="
