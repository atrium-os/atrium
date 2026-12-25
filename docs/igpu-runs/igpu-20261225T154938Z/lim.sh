#!/bin/sh
# lim.sh [module]: per-client limits of minted fds (limprobe), on the given module.
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
KO=${1:-/boot/atrium/atrium_gpu_amd_rdna2.ko}; echo "module $KO"; kldload $KO || echo LOAD-FAILED
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1
timeout 60 /boot/atrium/bin/limprobe; echo "limprobe exit $?"
timeout 120 /boot/atrium/bin/si-privreg; echo "si-privreg exit $?"
dmesg | grep -iE "fault|hang|recover|reset" | tail -8
sleep 1
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kldunload $(kldstat -n atrium_gpu_amd_rdna2 >/dev/null 2>&1 && echo atrium_gpu_amd_rdna2 || basename $KO .ko) && echo unloaded
