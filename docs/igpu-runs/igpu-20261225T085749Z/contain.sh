#!/bin/sh
# contain.sh [module]: si_contain on the given module, then what dmesg said.
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
kenv hw.atrium_rdna2.copy=1 >/dev/null; kenv hw.atrium_rdna2.inject=16 >/dev/null  # copy queues on; a marked fill hangs SDMA
KO=${1:-/boot/atrium/atrium_gpu_amd_rdna2.ko}; echo "module $KO md5 $(md5 -q $KO)"; kldload $KO || echo LOAD-FAILED
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1; dmesg -c >/dev/null
timeout 300 /boot/atrium/bin/si-contain; echo "si-contain exit $?"
kenv -u hw.atrium_rdna2.copy; kenv -u hw.atrium_rdna2.inject
echo "== dmesg"; dmesg | grep -E 'recover|charged|giving up|hq:' | tail -20
sleep 1
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
M=$(kldstat | awk '/rdna2/{print $5}'); kldunload $M && echo unloaded
