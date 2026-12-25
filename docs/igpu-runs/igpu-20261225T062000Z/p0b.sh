#!/bin/sh
# p0b.sh: the vertex-color hang, cache off then on (fresh dir), 3 runs each.
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
dmesg -c >/dev/null
kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1
B=/boot/atrium/bin K=/root/phase0/kit S=/tmp/rdna4-broker.sock
export LD_LIBRARY_PATH=$K/loader VK_ICD_FILENAMES=$K/icd.json ATRIUM_VK_ICD_SOCKET=$S
for arm in off on; do
  rm -f $S; rm -rf /tmp/atrium-rdna4-isa-cache
  if [ $arm = off ]; then export ATRIUM_RDNA4_DISABLE_ISA_CACHE=1; else unset ATRIUM_RDNA4_DISABLE_ISA_CACHE; fi
  AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined RUST_LOG=info $B/aqueduct-gpu-host --backend rdna4-direct --transport broker --socket $S > /tmp/broker-$arm.log 2>&1 &
  BP=$!
  i=0; while [ ! -S $S ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
  cd $K
  for n in 1 2 3; do
    timeout 60 ./loader_graphics_vertex_color > vc-$arm$n.txt 2>&1; e=$?
    LC_ALL=C awk -v workload=vertex-color -f triangle-readback.awk vc-$arm$n.txt > vc-$arm$n.raw
    echo "cache $arm vertex-color $n exit $e sha-ok $([ "$(sha256 -q vc-$arm$n.raw)" = "$(cat vertex-color-rgba8.sha256)" ] && echo yes || echo NO)"
  done
  ls /tmp/atrium-rdna4-isa-cache 2>/dev/null | wc -l | sed 's/^/cache entries /'
  cd /
  kill $BP; sleep 1; kill -9 $BP 2>/dev/null
  echo "--- dmesg $arm"; dmesg -c | grep -v 'psp:\|gmc:\|ih:' | tail -25
done
pkill -9 -f aqueduct-gpu-host
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kldunload atrium_gpu_amd_rdna2 && echo unloaded
