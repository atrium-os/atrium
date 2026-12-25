#!/bin/sh
# vkdirect.sh: attach (client, gfx queue), run the native Vulkan backend's
# direct gate (rdna4-direct-gate W1..W6) through an unconfined broker, detach.
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=${GFX-1} >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
dmesg -c >/dev/null
kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1
B=/boot/atrium/bin
rm -f /tmp/rdna4-broker.sock
AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined ATRIUM_RDNA4_DISABLE_ISA_CACHE=1 RUST_LOG=${RUST_LOG-info} \
	$B/aqueduct-gpu-host --backend rdna4-direct --transport broker --socket /tmp/rdna4-broker.sock > /tmp/broker.log 2>&1 &
BP=$!
i=0; while [ ! -S /tmp/rdna4-broker.sock ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
timeout ${T-120} $B/rdna4-direct-gate --socket /tmp/rdna4-broker.sock 2>&1; echo "gate exit $?"
cd /root/ludus/kit && for run in ${RUNS-still pushed}; do echo "--- ludus $run"; LD_LIBRARY_PATH=/root/ludus/kit ATRIUM_VK_ICD_SOCKET=/tmp/rdna4-broker.sock LUDUS_VK_DEVICE=atrium-vk-icd timeout ${LT-300} ./ludus-yard --bundle bundle --worker ./ludus-worker --shaders shaders --frames 300 --extent 640x360 --input $run.input --dump-last $run.frame > /root/ludus/$run.log 2>&1; echo "ludus $run exit $?"; tail -40 /root/ludus/$run.log; done; cd /
kill $BP 2>/dev/null; sleep 1; kill -9 $BP 2>/dev/null; pkill -9 -f aqueduct-gpu-host 2>/dev/null
echo "--- broker log (tail)"; tail -40 /tmp/broker.log
echo "--- dmesg"; dmesg | grep -vE '^\s*$' | tail -25 | sed 's/atrium_gpu_amd_rdna20: //'
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kenv -u hw.atrium_rdna2.gfx
kldunload atrium_gpu_amd_rdna2 && echo unloaded
