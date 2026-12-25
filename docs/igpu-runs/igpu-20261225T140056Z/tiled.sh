#!/bin/sh
# tiled.sh: tiled colour on gfx1036. The per-texel example with the broker's
# image swizzles logged, then W3 (512^2, 1024 tris) and Ludus's yard, 3 runs
# per arm, with ATRIUM_RDNA2_TILED_COLOR=0 (linear) and 1 (tiled).
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1
B=/boot/atrium/bin K=/root/phase0/kit S=/tmp/rdna4-broker.sock
start() { rm -f $S; env ATRIUM_RDNA2_TILED_COLOR=$1 AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined RUST_LOG=aqueduct_gpu_host=debug \
  $B/aqueduct-gpu-host --backend rdna4-direct --transport broker --socket $S > /tmp/broker-$1.log 2>&1 &
  BP=$!; i=0; while [ ! -S $S ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; }
stop() { kill $BP 2>/dev/null; sleep 1; kill -9 $BP 2>/dev/null; pkill -9 -f aqueduct-gpu-host 2>/dev/null; sleep 1; }
for arm in ${ARMS-1 0}; do
  echo "=== ATRIUM_RDNA2_TILED_COLOR=$arm"
  start $arm
  (export LD_LIBRARY_PATH=$K/loader VK_ICD_FILENAMES=$K/icd.json ATRIUM_VK_ICD_SOCKET=$S
   cd $K/ex; timeout 120 ./loader_graphics_tiled_colour 2>&1 | tail -12; echo "tiled_colour exit $?"
   for i in 1 2 3; do BENCH_W3_SIZE=512 BENCH_W3_TRIS=1024 timeout 300 ./rdna4_perf_parity_bench --run-id $i --skip-rt 2>&1 | grep -o "W3_GRAPHICS size=[0-9]* tris=[0-9]* .*gpu_med_us=[0-9.]*\|W3.*FAIL.*"; done)
  echo "-- image swizzles logged (format usage swizzle):"; grep -a 'swizzle' /tmp/broker-$arm.log | sed 's/.*format/format/; s/image [0-9]* //' | sort | uniq -c | head -20
  (cd /root/ludus/kit && for i in 1 2 3; do for run in still pushed; do LD_LIBRARY_PATH=/root/ludus/kit ATRIUM_VK_ICD_SOCKET=$S LUDUS_VK_DEVICE=atrium-vk-icd timeout 300 ./ludus-yard --bundle bundle --worker ./ludus-worker --shaders shaders --frames 300 --extent 640x360 --input $run.input --dump-last /root/ludus/$run-$arm-$i.frame > /root/ludus/$run-$arm-$i.log 2>&1; echo "ludus $run run $i exit $? $(grep -a '^frame-us\|^draw-us' /root/ludus/$run-$arm-$i.log | tr '\n' ' ')"; done; done)
  grep -a 'ludus.*swizzle\|swizzle' /tmp/broker-$arm.log | sed 's/.*format/format/; s/image [0-9]* //' | sort | uniq -c | sort -rn | head -8
  stop
done
md5 /root/ludus/still-1-1.frame /root/ludus/still-0-1.frame /root/ludus/pushed-1-1.frame /root/ludus/pushed-0-1.frame 2>&1 | sed 's/.*(//'
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kldunload atrium_gpu_amd_rdna2 && echo unloaded
