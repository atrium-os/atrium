#!/bin/sh
# prof.sh: the per-texel tiled-colour example at 5 formats and 5 sizes, the
# direct gate, then Ludus's yard: frame times at 640x360 and 320x180, the
# instrumented worker (LUDUS_PROF: per-pass record/submit/fence-wait and GPU
# timestamps, readback), CPU time of game+worker and broker+executor, and
# LUDUS_REPEAT redraws of one snapshot compared bit for bit.
echo "=== gate"; sh /root/vkdirect.sh 2>&1 | grep -a GATE
kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=1 >/dev/null
kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=1 >/dev/null
kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null
devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED
sync; sleep 1
B=/boot/atrium/bin K=/root/phase0/kit S=/tmp/rdna4-broker.sock L=/root/ludus
start() { rm -f $S; env AQUEDUCT_GPU_WORKER_LAUNCHER=unconfined RUST_LOG=${1:-info} \
  $B/aqueduct-gpu-host --backend rdna4-direct --transport broker --socket $S > /tmp/broker.log 2>&1 &
  BP=$!; i=0; while [ ! -S $S ] && [ $i -lt 50 ]; do sleep 0.1; i=$((i+1)); done; }
stop() { kill $BP 2>/dev/null; sleep 1; kill -9 $BP 2>/dev/null; pkill -9 -f aqueduct-gpu-host 2>/dev/null; sleep 1; }
cput() { ps -axo time,command | grep -a '[a]queduct-gpu-host' | awk '{print $1}' | tr '\n' ' '; }
start aqueduct_gpu_host=debug
(export LD_LIBRARY_PATH=$K/loader VK_ICD_FILENAMES=$K/icd.json ATRIUM_VK_ICD_SOCKET=$S
 cd $K/ex; timeout 300 ./loader_graphics_tiled_colour 2>&1 | tail -40; echo "tiled_colour exit $?")
echo "-- swizzles (format usage swizzle):"; grep -a 'swizzle' /tmp/broker.log | sed 's/.*format/format/; s/image [0-9]* //; s/ [0-9]*x[0-9]* / /' | sort | uniq -c
stop
start
yard() { # name extent input worker [env...]
  n=$1 e=$2 in=$3 w=$4; shift 4
  c0=$(cput)
  (cd $L/kit && env LD_LIBRARY_PATH=$L/kit ATRIUM_VK_ICD_SOCKET=$S LUDUS_VK_DEVICE=atrium-vk-icd "$@" \
     /usr/bin/time -l timeout 300 ./ludus-yard --bundle bundle --worker ./$w --shaders shaders --frames 300 \
     --extent $e --input $in.input --dump-last $L/$n.frame > $L/$n.log 2>&1)
  echo "ludus $n exit $? $(grep -a '^frame-us\|^draw-us\|^show-us' $L/$n.log | tr '\n' ' ')"
  echo "   game+worker cpu: $(grep -a 'real\|user\|sys' $L/$n.log | grep -a 'real' | head -1)  broker+executor cpu before/after: $c0 / $(cput)"
}
for i in 1 2; do yard still640-$i 640x360 still ludus-worker; yard still320-$i 320x180 still ludus-worker; done
yard prof640 640x360 still ludus-worker-prof LUDUS_PROF=1
yard prof320 320x180 still ludus-worker-prof LUDUS_PROF=1
yard pushedprof640 640x360 pushed ludus-worker-prof LUDUS_PROF=1
yard repeat640 640x360 still ludus-worker-prof LUDUS_REPEAT=5
yard repeatpushed640 640x360 pushed ludus-worker-prof LUDUS_REPEAT=5
grep -a '^REPEAT' $L/repeat640.log $L/repeatpushed640.log
for n in prof640 prof320 pushedprof640; do echo "--- $n"; grep -a '^PROF' $L/$n.log | sed -n '40,52p'; done
stop
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kldunload atrium_gpu_amd_rdna2 && echo unloaded
