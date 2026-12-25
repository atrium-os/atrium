#!/bin/sh
# gl2st.sh: the GL2 self-test (module /root/st, a SELF-TEST build), 3 runs with the upkeep and 3 with inject 0x40.
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.client=1 >/dev/null; kenv -u hw.atrium_rdna2.gfx 2>/dev/null
KO=/root/st/atrium_gpu_amd_rdna2.ko
for inj in 0 0x40; do
  kenv hw.atrium_rdna2.inject=$inj >/dev/null
  kldload $KO || echo LOAD-FAILED; md5 $KO
  devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
  kenv -u hw.atrium_rdna2.inject
  for i in 1 2 3; do
    dmesg -c >/dev/null
    echo "== inject $inj run $i"
    timeout 60 sysctl dev.atrium_gpu_amd_rdna2.0.gl2_selftest=1; echo "sysctl exit $?"
    dmesg | grep -E 'gl2 selftest|recover|lost|would not' | sed 's/atrium_gpu_amd_rdna20: //'
    sysctl -n dev.atrium_gpu_amd_rdna2.0.gpu_resets | sed 's/^/gpu_resets /'
  done
  devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
  kldunload atrium_gpu_amd_rdna2 && echo unloaded
done
