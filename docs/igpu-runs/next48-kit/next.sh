#!/bin/sh
# next48 (guest): one arm again and again, to find the register read that hung the host on 2026-12-30. $1 the module, $2 trail, $3 how many
# runs, $4 the arm: base; try2 (hq_try 2, the arm that hung); try2d (try2, and a wait of 10 ms after the SMU's OK to the wake).
N=dev.atrium_gpu_amd_rdna2.0; M=$1; TR=$2; ROUNDS=$3; ARM=$4; BAD=0; NR=0
mkdir -p /root/out; dmesg -c > /root/out/dmesg-all.txt
pciconf -lc vgapci0 > /root/out/pciconf-before.txt 2>&1; sync
say() { echo "@k $(date -u +%T) $*" > /dev/console; }
cp /root/$M /boot/atrium/atrium_gpu_amd_rdna2.ko; [ "$(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)" = "$(md5 -q /root/$M)" ] || { echo "module not in place"; exit 1; }
sync
one() { a=$1; n=$a$2; NR=$((NR+1)); G=; X=0; C=1
  W=0; case $a in try2) X=2;; try2d) X=2; W=10000;; esac
  for kv in gfxoff=1 gfxoff_cg=$C hq_try=$X wake_us=$W psp=4 gmc=1 gfx=1 client=1 inject=0; do kenv hw.atrium_rdna2.$kv >/dev/null; done
  [ $TR = - ] || kenv hw.atrium_rdna2.trail=$TR >/dev/null
  say "$n kldload"; kldload /boot/atrium/atrium_gpu_amd_rdna2.ko
  say "$n attach"; devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || G=attach; sync; sleep 1
  case $TR in -|0) ;; *) dmesg | grep -a -q "trail $TR, " || G=trail;; esac
  L=$(dmesg | grep -a -c "hq_try 0x$(printf %x $X): TEST"); [ $X = 0 ] || [ $L = 1 ] || G=try
  say "$n wait for GFXOFF"
  if [ $a = cgon ]; then sleep 1; else k=0; while [ "$(sysctl -n $N.gfxoff_allows)" -eq 0 ]; do k=$((k+1)); [ $k -gt 100 ] && { G=waits_off; break; }; sleep 0.1; done; sleep 1; fi
  say "$n job"
  case $a in own) env SI_LEFT_ONLY=wakefirst timeout 60 /root/si-leftover > /root/out/$n.txt 2>&1; R=$(sed -n 's/^RESULT: wakefirst: //p' /root/out/$n.txt);;
  *) [ $a = held ] && { sysctl -n $N.me_cntl >/dev/null; sleep 0.02; }; w=$(sysctl -n $N.gds_word 2>/root/out/$n.txt); [ -n "$w" ] && R=0 || R=60;; esac
  [ "$(sysctl -n $N.gpu_dead)" = 0 ] || G=dead
  L="allows $(sysctl -n $N.gfxoff_allows) wakes $(sysctl -n $N.gfxoff_wakes)"
  say "$n detach"; devctl set driver -f atrium_gpu_amd_rdna20 vgapci || G=detach; sleep 1; say "$n kldunload"; kldunload atrium_gpu_amd_rdna2; GC=$(dmesg | sed -n "s/.*gfxoff: GRBM_CNTL //p" | tail -1); dmesg -c >> /root/out/dmesg-all.txt
  case "$G$R" in 0) V=ok;; 60) V=MISS;; *) V="other-$G-$R"; BAD=1;; esac
  say "$n done $V"; echo "ONE $a $2 $V $L GRBM_CNTL $GC" | tee -a /root/out/ones; sync; }
r=1; while [ $r -le $ROUNDS ]; do for a in $ARM; do one $a $r; [ $BAD = 0 ] || [ "${DRY:-}" = 1 ] || { say "stopped at the first odd run"; break 2; }; done; r=$((r+1)); done
grep -a -i -c -E 'lock order reversal|panic|KASSERT|non-sleepable' /root/out/dmesg-all.txt | sed 's/^/REPORT witness lines: /'
echo "REPORT $M trail $TR: $NR runs, landed $(grep -c ' ok ' /root/out/ones), lost $(grep -c ' MISS ' /root/out/ones), bad $BAD"; exit $BAD
