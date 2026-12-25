kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 2>/dev/null
sync; sleep 1
K=/root/phase0/kit S=/tmp/rdna4-broker.sock
for z in ${ZS-1 0}; do
  rm -f $S; env AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined SCRATCH_ZORDER=$z $BENV ${BR:-/root/broker-scratch} --backend rdna4-direct --transport broker --socket $S > /tmp/b.log 2>&1 &
  BP=$!; i=0; while [ ! -S $S ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done
  (export LD_LIBRARY_PATH=$K/loader VK_ICD_FILENAMES=$K/icd.json ATRIUM_VK_ICD_SOCKET=$S; cd $K/ex
   for cfg in ${CFGS-640x360:400 640x360:2000 256x256:400 1024x768:1000}; do
     echo "z$z $cfg: $(DEPTH_ORDER_SIZE=${cfg%:*} DEPTH_ORDER_QUADS=${cfg#*:} timeout 120 ./loader_graphics_depth_order 2>&1 | tail -3 | tr '\n' ' ' | cut -c1-400)"; done)
  kill $BP; sleep 1; pkill -9 -f aqueduct-gpu-host; sleep 1
done
devctl set driver -f atrium_gpu_amd_rdna20 vgapci 2>/dev/null; kldunload atrium_gpu_amd_rdna2 && echo unloaded
