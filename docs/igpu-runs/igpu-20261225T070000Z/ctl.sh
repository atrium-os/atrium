#!/bin/sh
# ctl.sh: the rdna2 control node. Load, check the node and its mode, refuse
# it to an unprivileged user, then the gate and Ludus with broker-minted fds.
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1
dmesg | grep 'control node'
ls -l /dev/atrium-gpu0 /dev/atrium-gpu0ctl
su -m nobody -c 'exec 3</dev/atrium-gpu0ctl && echo NOBODY-OPENED-CTL || echo nobody refused' 2>&1 | tail -1
B=/boot/atrium/bin S=/tmp/rdna4-broker.sock; rm -f $S
AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined RUST_LOG=info $B/aqueduct-gpu-host --backend rdna4-direct --transport broker --socket $S > /tmp/broker.log 2>&1 &
BP=$!
i=0; while [ ! -S $S ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
timeout 300 $B/rdna4-direct-gate --socket $S 2>&1 | grep -E 'ALL PASS|FAIL' | tail -2
cd /root/ludus/kit
for run in still pushed; do
  LD_LIBRARY_PATH=/root/phase0/kit/loader VK_ICD_FILENAMES=/root/phase0/kit/icd.json ATRIUM_VK_ICD_SOCKET=$S LUDUS_VK_DEVICE=atrium-vk-icd timeout 300 ./ludus-yard --bundle bundle --worker ./ludus-worker --shaders shaders --frames 300 --extent 640x360 --input $run.input --dump-last $run.frame > /root/ludus/$run-ctl.log 2>&1
  echo "ludus $run exit $?"; grep -E 'adapter|at ball|^commits|^shown|device-bytes|frame-us' /root/ludus/$run-ctl.log
done
cd /
echo "minted: $(grep -c 'GpuCtl client_open' /tmp/broker.log) client_open failures, $(grep -c 'worker gpu' /tmp/broker.log) workers"
grep -n 'refused\|ERROR' /tmp/broker.log | head -5
kill $BP; sleep 1; kill -9 $BP 2>/dev/null; pkill -9 -f aqueduct-gpu-host; sleep 1
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
ls /dev/atrium-gpu0ctl 2>/dev/null && echo CTL-NODE-LEFT || echo ctl node gone
kldunload atrium_gpu_amd_rdna2 && echo unloaded
