#!/bin/sh
# ctl2.sh: who may mint through the rdna2 control node. Root mints; the node's
# non-root owner mints but can't reset; a fd root opened and then passed to
# another uid mints nothing; a non-owner can't open the node.
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
KO=${1:-/boot/atrium/atrium_gpu_amd_rdna2.ko}; echo "module $KO"; kldload $KO || echo LOAD-FAILED
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1
P=/boot/atrium/bin/ctlprobe N=/dev/atrium-gpu0ctl
ls -l $N
echo "== root";               $P $N
echo "== nobody, not owner";  su -m nobody -c "$P $N"
chown nobody $N; ls -l $N
echo "== nobody, owner";      su -m nobody -c "$P $N"
echo "== root-opened fd, then uid 65533"; $P $N 65533
chown root $N
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kldunload atrium_gpu_amd_rdna2 && echo unloaded
