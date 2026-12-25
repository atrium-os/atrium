#!/bin/sh
# exs.sh: every loader_* example through the Khronos loader on the iGPU, one
# broker; prints one line per example: name, exit, PASS/FAIL line.
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1
B=/boot/atrium/bin K=/root/phase0/kit S=/tmp/rdna4-broker.sock; rm -f $S
AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined RDNA4_DIRECT_DUMP=1 RUST_LOG=info $B/aqueduct-gpu-host --backend rdna4-direct --transport broker --socket $S >> /tmp/broker.log 2>&1 &
BP=$!
i=0; while [ ! -S $S ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
export LD_LIBRARY_PATH=$K/loader VK_ICD_FILENAMES=$K/icd.json ATRIUM_VK_ICD_SOCKET=$S
mkdir -p /root/exs; cd $K/ex
for e in loader_graphics_cull loader_graphics_frontface loader_graphics_depth_bias loader_graphics_depth_cmp loader_graphics_depth_dynamic loader_graphics_lines loader_graphics_points loader_graphics_shadow loader_graphics_stencil_dynamic loader_graphics_cull_dynamic loader_graphics_linestrip loader_graphics_pcf loader_graphics_shadow_cmp; do
  : > /tmp/broker.log
  timeout 60 ./$e > /root/exs/$e.txt 2>&1; rc=$?
  r=$(grep -m1 -E '^(PASS|FAIL)' /root/exs/$e.txt); [ -z "$r" ] && r="$(grep -m1 -iE 'error|refused|unsupported|panicked' /root/exs/$e.txt | cut -c1-140)"
  echo "$e | exit $rc | $r"; cp /tmp/broker.log /root/exs/$e.dump
  dmesg | grep -q 'recover: done' && { echo "  (GPU reset after $e)"; dmesg -c >/dev/null; }
done
cd /
kill $BP; sleep 1; kill -9 $BP 2>/dev/null; pkill -9 -f aqueduct-gpu-host; sleep 1
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kldunload atrium_gpu_amd_rdna2 && echo unloaded
