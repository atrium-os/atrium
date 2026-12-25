#!/bin/sh
# phase0.sh: the Khronos loader + atrium-vk-icd on the iGPU (rdna4-direct
# backend on gfx1036, unconfined broker): compute round trip, solid and
# smooth 8x8 triangles (3 runs each, RGBA8 against the Mac reference),
# then the Ludus yard through the same loader.
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
dmesg -c >/dev/null
kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1
B=/boot/atrium/bin K=/root/phase0/kit S=/tmp/rdna4-broker.sock
rm -f $S
AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined RUST_LOG=info $B/aqueduct-gpu-host --backend rdna4-direct --transport broker --socket $S > /tmp/broker.log 2>&1 &
BP=$!
i=0; while [ ! -S $S ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
export LD_LIBRARY_PATH=$K/loader VK_ICD_FILENAMES=$K/icd.json VK_DRIVER_FILES=$K/icd.json ATRIUM_VK_ICD_SOCKET=$S
cd $K
for n in 1 2 3; do
  timeout 60 ./loader_compute_roundtrip > c$n.txt 2>&1; echo "compute $n exit $? $(grep -c 'PASS: full compute round-trip through the Khronos loader' c$n.txt) pass-line"
  for w in triangle vertex-color; do
    p=loader_graphics_clear; [ $w = vertex-color ] && p=loader_graphics_vertex_color
    timeout 60 ./$p > $w$n.txt 2>&1; e=$?
    LC_ALL=C awk -v workload=$w -f triangle-readback.awk $w$n.txt > $w$n.raw; a=$?
    echo "$w $n exit $e awk $a sha $(sha256 -q $w$n.raw) want $(cat $w-rgba8.sha256)"
  done
done
grep -h 'device\|adapter\|deviceName' c1.txt triangle1.txt | head -3
cd /root/ludus/kit
for run in still pushed; do
  rm -f libvulkan.so.1.shim; [ -f libvulkan.so.1 ] && mv libvulkan.so.1 libvulkan.so.1.shim
  LUDUS_VK_DEVICE=atrium-vk-icd timeout 300 ./ludus-yard --bundle bundle --worker ./ludus-worker --shaders shaders --frames 300 --extent 640x360 --input $run.input --dump-last $run.frame > /root/ludus/$run-loader.log 2>&1
  echo "ludus $run (Khronos loader) exit $?"; cat /root/ludus/$run-loader.log
done
cd /
kill $BP 2>/dev/null; sleep 1; kill -9 $BP 2>/dev/null; pkill -9 -f aqueduct-gpu-host 2>/dev/null
echo "--- broker refusals"; grep -n 'refused\|ERROR' /tmp/broker.log | head
echo "--- dmesg"; dmesg | tail -8
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kenv -u hw.atrium_rdna2.gfx
kldunload atrium_gpu_amd_rdna2 && echo unloaded
