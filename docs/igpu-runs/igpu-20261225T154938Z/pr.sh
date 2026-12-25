#!/bin/sh
# pr.sh [module]: si-privreg three ways on a fresh load (default, bypass marker, a GL2 flush before the read).
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
KO=${1:-/boot/atrium/atrium_gpu_amd_rdna2.ko}; echo "module $KO $(md5 -q $KO)"; kldload $KO || echo LOAD-FAILED
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1
for m in default bypass flush default; do
  echo "== mode $m"; PRIVREG_MODE=$m timeout 120 /root/si_privreg_diag; echo "exit $?"
  sysctl -n dev.atrium_gpu_amd_rdna2.0.gpu_resets 2>/dev/null | sed 's/^/gpu_resets /'
  sleep 65
done
dmesg | grep -iE "fault|hang|recover|reset|lost|priv" | tail -20
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kldunload atrium_gpu_amd_rdna2 && echo unloaded
