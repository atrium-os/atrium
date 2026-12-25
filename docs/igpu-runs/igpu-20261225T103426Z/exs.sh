#!/bin/sh
# exs.sh: every loader_* example through the Khronos loader on the iGPU, one
# broker; prints one line per example: name, exit, PASS/FAIL line.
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
mkdir -p /root/exs; cd $K/ex
n=0; np=0; nf=0
for e in ${EXS:-*}; do
  timeout 60 ./$e > /root/exs/$e.txt 2>&1; rc=$?
  r=$(grep -m1 -E '^(PASS|FAIL)' /root/exs/$e.txt); [ -z "$r" ] && r="$(grep -m1 -iE 'error|refused|unsupported|panicked' /root/exs/$e.txt | cut -c1-140)"
  echo "$e | exit $rc | $r"
  n=$((n+1)); [ $rc -eq 0 ] && np=$((np+1)); [ $rc -ne 0 ] && nf=$((nf+1))
  dmesg | grep -q 'recover: done' && { echo "  (GPU reset after $e)"; dmesg -c >/dev/null; }
done
echo "SWEEP: $np of $n exit 0, $nf do not"
cd /
kill $BP; sleep 1; kill -9 $BP 2>/dev/null; pkill -9 -f aqueduct-gpu-host; sleep 1
devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED
kldunload atrium_gpu_amd_rdna2 && echo unloaded
