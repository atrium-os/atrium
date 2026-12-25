#!/bin/sh
# deploy.sh: fresh guest with the atrium kernel, the rdna2 module, firmware, si-client-test; reboots into it.
T=$HOME/atrium-vm-amd64/igpu-tools; G=$T/igpu-guest.sh
O="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
sh $G up || exit 1
sh $G run 'mkdir -p /boot/atrium /boot/firmware/amdgpu'
scp -q $O -P 2230 ~/obj-amd64/home/user/freebsd-src/amd64.amd64/sys/ATRIUM-NODEBUG/kernel /home/user/atrium/atrium-gpu-amd/out/amd64-ATRIUM-NODEBUG/atrium_gpu_amd_rdna2.ko $T/cycle.sh $T/client.sh $T/sdma.sh $T/contain.sh $T/power.sh $T/gpucheck-n.sh root@127.0.0.1:/boot/atrium/ || exit 1
scp -q $O -P 2230 $T/fw/*.bin root@127.0.0.1:/boot/firmware/amdgpu/ || exit 1
scp -q $O -P 2230 /home/user/atrium/atrium-gpu-amd/out/si-client-test root@127.0.0.1:/root/ || exit 1
sh $G run 'nextboot -k atrium && (sleep 1; shutdown -r now) >/dev/null 2>&1 &'; sleep 25
for i in $(seq 1 30); do sh $G run 'uname -v' 2>/dev/null | grep -q . && { echo booted; exit 0; }; sleep 3; done; echo "no reboot"; exit 1
