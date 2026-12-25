#!/bin/sh
# lim2.sh: si_privreg (node and minted fd) and si_quota (minted fd) on the installed module.
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
kldload /boot/atrium/atrium_gpu_amd_rdna2.ko || echo LOAD-FAILED
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1; dmesg -c >/dev/null
B=/boot/atrium/bin
echo "== si-quota, minted fd"; timeout 120 $B/mintexec $B/si-quota; echo "exit $?"
echo "== si-privreg, client node"; timeout 120 $B/si-privreg; echo "exit $?"
echo "== si-privreg, minted fd"; timeout 120 $B/mintexec $B/si-privreg; echo "exit $?"
echo "== si-quota without a minted fd"; timeout 30 $B/si-quota; echo "exit $?"
echo "== dmesg"; dmesg | grep -vE '^$' | tail -15
sleep 1
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kldunload atrium_gpu_amd_rdna2 && echo unloaded
