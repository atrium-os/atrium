#!/bin/sh
# nc.sh: leaf PTE MTYPE UC (3, today) against NC (0, amdgpu's default), two
# rounds each, alternating: the depth-order example (32 runs a size), the
# Ludus still redraws, W3 and the Ludus pass timings; then the full example
# sweep under NC.
B=/boot/atrium/bin S=/tmp/rdna4-broker.sock L=/root/ludus K=/root/phase0/kit
up() { kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
  kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
  kenv hw.atrium_rdna2.mtype=$1 >/dev/null
  kldload /root/m/atrium_gpu_amd_rdna2.ko || echo LOAD-FAILED
  devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED; sync; sleep 1
  rm -f $S; env AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined $B/aqueduct-gpu-host --backend rdna4-direct --transport broker --socket $S > /tmp/b.log 2>&1 &
  BP=$!; i=0; while [ ! -S $S ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; }
down() { kill $BP; sleep 1; pkill -9 -f aqueduct-gpu-host; sleep 1
  devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
  kldunload atrium_gpu_amd_rdna2 || echo UNLOAD-FAILED; }
for m in 3 0 3 0; do
  up $m; echo "##### mtype=$m"
  (export LD_LIBRARY_PATH=$K/loader VK_ICD_FILENAMES=$K/icd.json ATRIUM_VK_ICD_SOCKET=$S; cd $K/ex
   for cfg in 640x360:400 640x360:2000 256x256:400 1024x768:1000; do
     echo "order $cfg: $(DEPTH_ORDER_RUNS=32 DEPTH_ORDER_SIZE=${cfg%:*} DEPTH_ORDER_QUADS=${cfg#*:} timeout 200 ./loader_graphics_depth_order 2>&1 | grep -E '^(PASS|FAIL)')"; done
   for i in 1 2 3; do BENCH_W3_SIZE=512 BENCH_W3_TRIS=1024 timeout 300 ./rdna4_perf_parity_bench --run-id $i --skip-rt 2>&1 | grep -o "gpu_med_us=[0-9.]*" | sed "s/^/W3 /"; done)
  (cd $L/kit && env LD_LIBRARY_PATH=$L/kit ATRIUM_VK_ICD_SOCKET=$S LUDUS_VK_DEVICE=atrium-vk-icd LUDUS_REPEAT=3 \
     timeout 300 ./ludus-yard --bundle bundle --worker ./ludus-worker-prof --shaders shaders --frames 120 \
     --extent 640x360 --input pushed.input --dump-last $L/nc.frame > $L/nc-r$m.log 2>&1; echo "yard redraw exit $?"
   grep -a '^REPEAT.*redraw' $L/nc-r$m.log | sed 's/ by_id=.*//; s/REPEAT //'
   env LD_LIBRARY_PATH=$L/kit ATRIUM_VK_ICD_SOCKET=$S LUDUS_VK_DEVICE=atrium-vk-icd LUDUS_PROF=1 timeout 300 ./ludus-yard --bundle bundle --worker ./ludus-worker-prof --shaders shaders --frames 300 --extent 640x360 --input still.input --dump-last $L/zp.frame > $L/np$m.log 2>&1
   echo "yard $(grep -a '^frame-us' $L/np$m.log) scene gpu_us: $(grep -a 'PROF pass shadow=false' $L/np$m.log | sed -n '20,80p' | sed 's/.*gpu_us=//' | sort -n | sed -n '30p') shadow gpu_us: $(grep -a 'PROF pass shadow=true' $L/np$m.log | sed -n '20,80p' | sed 's/.*gpu_us=//' | sort -n | sed -n '30p')")
  down
done
echo "##### sweep, mtype=0"
sed 's|kldload /boot/atrium/atrium_gpu_amd_rdna2.ko|kenv hw.atrium_rdna2.mtype=0; kldload /root/m/atrium_gpu_amd_rdna2.ko|' /root/exs.sh > /root/exs-nc.sh
sh /root/exs-nc.sh 2>&1 | grep -v '| exit 0 | PASS' 
echo "##### sweep, mtype=3"
sed 's|kldload /boot/atrium/atrium_gpu_amd_rdna2.ko|kenv hw.atrium_rdna2.mtype=3; kldload /root/m/atrium_gpu_amd_rdna2.ko|' /root/exs.sh > /root/exs-uc.sh
sh /root/exs-uc.sh 2>&1 | grep -v '| exit 0 | PASS'
