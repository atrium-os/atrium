#!/bin/sh
# next49 (guest): where does the first job after a GFXOFF wake get lost? $1 the module, $2 trail (1), $3 rounds; every round does all arms once.
#  t3     trail=3, as in next48: loses most jobs (positive control)     ctl    no waits, trail=1: loses few (negative control)
#  s15    5 ms at all four places of programming the queue; s1 before its EOP pointers are read, s2 before the fetcher starts, s4 between that
#         and ACTIVE, s8 between ACTIVE and the doorbell
#  The others are s15 and one thing changed: pgon the SMU is never told AllowGfxOff, RLC power gating on; cgon neither (hq_try 8), clock gating
#  on; cg0 no clock gating (gfxoff_cg=0); off GFXOFF not in use at all; safe the whole job in RLC safe mode (hq_try 4)
N=dev.atrium_gpu_amd_rdna2.0; M=$1; TR=$2; ROUNDS=$3; BAD=0; NR=0
mkdir -p /root/out; dmesg -c > /root/out/dmesg-all.txt
pciconf -lc vgapci0 > /root/out/pciconf-before.txt 2>&1; sync
say() { echo "@k $(date -u +%T) $*" > /dev/console; }
cp /root/$M /boot/atrium/atrium_gpu_amd_rdna2.ko; [ "$(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)" = "$(md5 -q /root/$M)" ] || { echo "module not in place"; exit 1; }
sync
one() { a=$1; n=$a$2; NR=$((NR+1)); G=; X=0; C=1
  T=1; O=1; S=15; WAKES=1; case $a in t3) T=3 S=0;; ctl) S=0;; s15) ;; s[1248]) S=${a#s};; pgon) X=32 WAKES=0;; cgon) X=8 WAKES=0;; cg0) C=0;; off) O=0 WAKES=0;; safe) X=4;; *) echo "no arm $a"; exit 1;; esac
  for kv in gfxoff=$O gfxoff_cg=$C hq_try=$X slow_at=$S slow_us=5000 psp=4 gmc=1 gfx=1 client=1 inject=0; do kenv hw.atrium_rdna2.$kv >/dev/null; done
  kenv hw.atrium_rdna2.trail=$T >/dev/null
  say "$n kldload"; kldload /boot/atrium/atrium_gpu_amd_rdna2.ko
  say "$n attach"; devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || G=attach; sync; sleep 1
  dmesg | grep -a -q "trail $T, " || G=trail; if [ $S = 0 ]; then dmesg | grep -a -q "slow_at" && G=slow; else dmesg | grep -a -q "slow_at 0x$(printf %x $S), 5000 us" || G=slow; fi
  L=$(dmesg | grep -a -c "hq_try 0x$(printf %x $X): TEST"); [ $X = 0 ] || [ $L = 1 ] || G=try
  say "$n wait for GFXOFF"
  if [ $WAKES = 0 ]; then sleep 1.2; else k=0; while [ "$(sysctl -n $N.gfxoff_allows)" -eq 0 ]; do k=$((k+1)); [ $k -gt 100 ] && { G=waits_off; break; }; sleep 0.1; done; sleep 1; fi
  say "$n job"
  w=$(sysctl -n $N.gds_word 2>/root/out/$n.txt); [ -n "$w" ] && R=0 || R=60
  [ "$(sysctl -n $N.gpu_dead)" = 0 ] || G=dead
  [ "$(sysctl -n $N.safe_timeouts)" = 0 ] || G=safe
  [ $O = 0 ] || [ "$(sysctl -n $N.gfxoff_wakes)" = $WAKES ] || G=wakes
  L="allows $(sysctl -n $N.gfxoff_allows) wakes $(sysctl -n $N.gfxoff_wakes)"
  say "$n detach"; devctl set driver -f atrium_gpu_amd_rdna20 vgapci || G=detach; sleep 1; say "$n kldunload"; kldunload atrium_gpu_amd_rdna2; dmesg | grep -a -q "rlc: safe mode .*no answer" && G=safe; GC=$(dmesg | sed -n "s/.*RLC power gating on (RLC_PG_CNTL \([^ ]*\).*/PG \1/p; s/.*gds: job: .*; EOP_RPTR/EOP/p" | tr "\n" " "); dmesg -c >> /root/out/dmesg-all.txt
  case "$G$R" in 0) V=ok;; 60) V=MISS;; *) V="other-$G-$R"; BAD=1;; esac
  say "$n done $V"; echo "ONE $a $2 $V $L $GC" | tee -a /root/out/ones; sync; }
r=1; while [ $r -le $ROUNDS ]; do A="ctl t3 s15 s1 s2 s4 s8 pgon cgon cg0 off safe"; [ $((r % 2)) = 1 ] || A="safe off cg0 cgon pgon s8 s4 s2 s1 s15 t3 ctl"; for a in $A; do one $a $r; [ $BAD = 0 ] || [ "${DRY:-}" = 1 ] || { say "stopped at the first odd run"; break 2; }; done; r=$((r+1)); done
grep -a -i -c -E 'lock order reversal|panic|KASSERT|non-sleepable' /root/out/dmesg-all.txt | sed 's/^/REPORT witness lines: /'
echo "REPORT $M trail $TR: $NR runs, landed $(grep -c ' ok ' /root/out/ones), lost $(grep -c ' MISS ' /root/out/ones), bad $BAD"
for a in ctl t3 s15 s1 s2 s4 s8 pgon cgon cg0 off safe; do echo "ARM $a: lost $(grep -c "^ONE $a .* MISS " /root/out/ones) of $(grep -c "^ONE $a " /root/out/ones)"; done
awk '$4=="MISS"{m++; if(p=="MISS")f++} {if(p=="MISS")n++; p=$4} END{print "REPORT lost right after a lost run: " f+0 " of " n+0 "; lost in all: " m+0 " of " NR}' /root/out/ones
exit $BAD
