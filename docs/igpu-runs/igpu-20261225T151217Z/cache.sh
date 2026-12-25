#!/bin/sh
# cache.sh KO INJECT: attach module KO (kenv inject INJECT), run si-cache,
# print the driver's GL2/recover lines, detach and unload.
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.client=1 >/dev/null
kenv hw.atrium_rdna2.inject=$2 >/dev/null
kldload $1 || echo LOAD-FAILED
md5 $1
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
kenv -u hw.atrium_rdna2.inject
dmesg -c >/dev/null
timeout 300 /root/si-cache; echo "si-cache exit $?"
sysctl dev.atrium_gpu_amd_rdna2.0.gpu_resets dev.atrium_gpu_amd_rdna2.0.gpu_resets_ok dev.atrium_gpu_amd_rdna2.0.gpu_dead dev.atrium_gpu_amd_rdna2.0.gl2_parked_pages 2>&1
dmesg | grep -E 'recover:|GL2|gl2|wedged|would not|inject|fault' | sed 's/atrium_gpu_amd_rdna20: //' | head -30
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kldunload atrium_gpu_amd_rdna2 && echo unloaded
