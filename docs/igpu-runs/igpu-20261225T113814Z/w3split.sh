#!/bin/sh
# bench.sh: rdna4_perf_parity_bench on the iGPU through the loader, warm-up + 3 runs,
# with the SMU's gfx clock sampled every half second (clk.log, wall-clock tagged).
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1
B=/boot/atrium/bin K=/root/phase0/kit S=/tmp/rdna4-broker.sock; rm -f $S
AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined RUST_LOG=info $B/aqueduct-gpu-host --backend rdna4-direct --transport broker --socket $S > /tmp/broker.log 2>&1 &
BP=$!
i=0; while [ ! -S $S ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
export LD_LIBRARY_PATH=$K/loader VK_ICD_FILENAMES=$K/icd.json ATRIUM_VK_ICD_SOCKET=$S
cd /root; : > clk.log; dmesg -c >/dev/null
(while :; do t=$(date +%T); sysctl dev.atrium_gpu_amd_rdna2.0.power_sample=1 >/dev/null 2>&1 || echo "$t sample failed"
  dmesg -c | grep 'smu: metrics' | sed "s/^/$t /"; sleep 0.5; done) >> clk.log 2>&1 &
SP=$!
for cfg in "512 1024" "256 1024" "1024 1024" "2048 1024" "512 256" "512 4096" "512 16384" "64 16384"; do set -- $cfg; for i in 1 2 3; do
  BENCH_W3_SIZE=$1 BENCH_W3_TRIS=$2 timeout 300 ./rdna4_perf_parity_bench --run-id $i --skip-rt 2>&1 | grep -o "W3_GRAPHICS size=[0-9]* tris=[0-9]* .*gpu_med_us=[0-9.]*\|W3.*FAIL.*\|W3 failed.*"; done
done
kill $SP; kill $BP; sleep 1; kill -9 $BP 2>/dev/null; pkill -9 -f aqueduct-gpu-host; sleep 1
echo "== clock samples: $(grep -c metrics clk.log) ok, $(grep -c failed clk.log) failed"; grep metrics clk.log | awk '{print $7}' | sort -n | uniq -c
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kldunload atrium_gpu_amd_rdna2 && echo unloaded
