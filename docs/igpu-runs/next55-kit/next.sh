#!/bin/sh
# next55 (guest): do compute queues set up as Linux does (hq_try 512: a filled MQD, mapped by the KIQ) keep the first job after idle, power gating on?
# $1 the module, $2 trail for the module load, $3 rounds, $4 what:
#  all    every round does each arm once, at trail=3 (every register read from the wake to the job's doorbell takes about 1 ms):
#    ctl3   as before: loses most jobs        map3   the same with hq_try 512        fix3  hq_try 256 (power gating only while nobody holds GFX), always pings
#    pgon3  power gating on, GFXOFF never allowed (hq_try 32): lost 21 of 21        pgmap3  the same with hq_try 512
#  old    jobs on ONE client queue after gaps of 1, 5, 20 and 300 ms, at normal speed: oldpg (hq_try 32) and oldmap (32 and 512)
#  soak   hq_try 512 and wake_ping=100 at normal speed (trail=1, as in both freezes), three wakes an attach
#  quick  pgmap3 and oldmap: the new queue setup with GFXOFF never allowed, so a setup fault shows first
#  pair   pgon3 and pgmap3 in turn
#  kiqold a control: the KIQ on MEC1 pipe 0 queue 0 as in next54 (hq_try 2048), pipe 0's queues mapped and unmapped last (4096)
#  lost   once: the ping's doorbell is not rung (hq_try 128): the driver must give GFX up and touch no GC register again
N=dev.atrium_gpu_amd_rdna2.0; M=$1; ROUNDS=$3; WHAT=$4; BAD=0; NR=0
mkdir -p /root/out; dmesg -c > /root/out/dmesg-all.txt; : > /root/out/ones
pciconf -lc vgapci0 > /root/out/pciconf-before.txt 2>&1; sync
say() { echo "@k $(date -u +%T) $*" > /dev/console; }
sy() { sysctl -n $N.$1 2>/dev/null || echo none; }
cp /root/$M /boot/atrium/atrium_gpu_amd_rdna2.ko; [ "$(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)" = "$(md5 -q /root/$M)" ] || { echo "module not in place"; exit 1; }
sync
one() { a=$1; n=$a$2; NR=$((NR+1)); G=; X=0; OLD=0; T=3; P=0; W=1; PG=1; MISS=0
  # 1024 in every arm but the soak and the lost ping: the same 18 register reads before the doorbell, and again after the job.
  case $a in ctl3) X=1024;; map3) X=1536;; fix3) X=1280 P=100 PG=0;; pgon3) X=1056 W=0;; pgmap3) X=1568 W=0;; oldpg) X=1056 T=1 W=0 OLD=1;; oldmap) X=1568 T=1 W=0 OLD=1;; soak) X=512 T=1 P=100 W=3;; kiqold) X=7712 T=1 W=0;; lost) T=1 P=100 X=128;; *) echo "no arm $a"; exit 1;; esac
  for kv in gfxoff=1 gfxoff_cg=1 hq_try=$X slow_at=0 slow_us=0 wake_us=0 wake_ping=$P psp=4 gmc=1 gfx=1 client=1 inject=0 trail=$T; do kenv hw.atrium_rdna2.$kv >/dev/null; done
  say "$n kldload"; kldload /boot/atrium/atrium_gpu_amd_rdna2.ko
  say "$n attach"; devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || G=attach; sync
  # The first thing that went wrong gives the run its name.
  [ -n "$G" ] || [ -e /dev/atrium-gpu0 ] || G=attach
  if [ -z "$G" ]; then dmesg | grep -a -q "trail $T, " || G=trail; [ $X = 0 ] || dmesg | grep -a -q "hq_try 0x$(printf %x $X): TEST" || G=try
  # The driver's own line after it set the bit.
  g=$(dmesg | sed -n 's/.*RLC power gating on (RLC_PG_CNTL \([^ ]*\).*/\1/p' | tail -1); [ -n "$g" ] && [ $((g & 1)) = $PG ] || G=pg
  dmesg | grep -a -q 'power gating: attach: RLC_PG_CNTL .* -> 0,' || G=pgoff; fi
  i=1; J=$W; [ $J = 0 ] && J=1
  if [ $OLD = 1 ] && [ -z "$G" ]; then i=2; say "$n one queue"; sleep 0.5
    env SI_LEFT_ONLY=oldqueue SI_OLD_N=${OLDN:-15} timeout 120 /root/si-leftover > /root/out/$n.txt 2>&1; grep -q 'oldqueue: new queues' /root/out/$n.txt || G=tool
    OUT=$(sed -n 's/^RESULT: oldqueue: gap [0-9]* ms: \([0-9]*\) of \([0-9]*\) failed/\1 \2/p' /root/out/$n.txt | awk '{l+=$1; j+=$2} END{print j+0, l+0}'); J=${OUT% *} MISS=${OUT#* }; [ $J -gt 0 ] || G=tool; [ "$(sy gpu_dead)" = 0 ] || G=dead; fi
  while [ $i -le $J ] && [ $OLD = 0 ] && [ -z "$G" ]; do
    say "$n wait for GFXOFF $i"
    if [ $W = 0 ]; then sleep 1.2; else k=0; while [ "$(sy gfxoff_allows)" -le "$(sy gfxoff_wakes)" ]; do k=$((k+1)); [ $k -gt 100 ] && { G=waits_off; break; }; sleep 0.1; done; sleep 1; fi
    [ -z "$G" ] || break
    say "$n job $i"; w=$(sysctl -n $N.gds_word 2>>/root/out/$n.txt); [ -n "$w" ] || MISS=$((MISS+1))
    [ "$(sy gpu_dead)" = 0 ] || G=dead; i=$((i+1)); done
  dmesg | grep -a -q 'PING LOST' && G=ping
  if [ -z "$G" ]; then [ "$(sy safe_timeouts)" = 0 ] || G=safe; [ "$(sy gfx_refused)" = 0 ] || G=refused; w=$(sy gfxoff_wakes)
    # The driver may wake GFX for itself between the soak's jobs; every wake must have been pinged.
    if [ $a = soak ]; then [ $w -ge $W ] || G=wakes; else [ $w = $W ] || G=wakes; fi
    [ $P = 0 ] && q=0 || q=$w; [ "$(sy pings)" = $q ] || G=pings
    # The fix's two steps: on before every allow (one may be under way), off after every wake, and off while a job ran.
    if [ $((X & 512)) != 0 ]; then { [ "$(sy hq_maps)" -ge 1 ] && [ "$(sy hq_unmaps)" -ge 1 ]; } || [ $MISS != 0 ] || G=nomap; fi
    if [ $((X & 256)) != 0 ]; then [ "$(sy pg_offs)" = $w ] || G=pgsteps; k=$(sy gfxoff_allows); m=$(sy pg_ons); [ $k -ge 1 ] && { [ "$m" = $k ] || [ "$m" = $((k+1)) ]; } || G=pgsteps
      dmesg | grep -a 'gds: job:' | grep -a -q 'RLC_PG_CNTL 0$' || G=pgheld; dmesg | grep -a 'gds: job:' | grep -a -q 'RLC_PG_CNTL 0x' && G=pgheld; fi; fi
  L="allows $(sy gfxoff_allows) wakes $(sy gfxoff_wakes) pings $(sy pings) max_us $(sy ping_max_us) maps $(sy hq_maps) $(sy hq_map_us) us unmaps $(sy hq_unmaps) $(sy hq_unmap_us) us differs $(sy hq_differs) changed $(sy hq_changed)"
  # A lost ping or a dead device: nothing more is asked of it, not even a detach. The guest is powered off, and the driver refuses GC registers then too.
  if [ "$G" = ping ] || [ "$G" = dead ]; then dmesg -c >> /root/out/dmesg-all.txt; V=other-$G; else
    say "$n detach"; devctl set driver -f atrium_gpu_amd_rdna20 vgapci || G=detach; sleep 0.5; say "$n kldunload"; kldunload atrium_gpu_amd_rdna2; dmesg | grep -a -q "rlc: safe mode .*no answer\|SAFE MODE DID NOT\|RLC power gating .* failed" && G=safe
    dmesg | grep -a -q 'PING LOST' && G=ping	# detach wakes GFX too
    # In the job, or at detach.
    [ -n "$G" ] || ! dmesg | grep -a -q 'UNMAP_QUEUES failed\|not active after MAP_QUEUES\|the KIQ did not map it\|KIQ SILENT\|KIQ fence .* missing' || G=mapfail
    # A message the SMU did not answer: its mailbox stays busy, so no further attach. An attach after a detach must not ask it at all.
    [ -n "$G" ] || ! dmesg | grep -a -q 'smu: no answer\|smu: busy' || G=smu
    [ -n "$G" ] || [ $NR = 1 ] || dmesg | grep -a -q 'attach: the last driver detached' || G=notgone
    dmesg -c >> /root/out/dmesg-all.txt; if [ -n "$G" ]; then V=other-$G; elif [ $MISS = 0 ]; then V=ok; else V=MISS; fi; fi
  case $V in other-*) BAD=1;; esac
  say "$n done $V"; echo "ONE $a $2 $V jobs $J lost $MISS $L" | tee -a /root/out/ones; sync; }
r=1; while [ $r -le $ROUNDS ]; do
  case $WHAT in all) A="ctl3 map3 fix3 pgon3 pgmap3"; [ $((r % 2)) = 1 ] || A="pgmap3 pgon3 fix3 map3 ctl3";; old) A="oldpg oldmap"; [ $((r % 2)) = 1 ] || A="oldmap oldpg";; quick) A="pgmap3 oldmap";; pair) A="pgon3 pgmap3"; [ $((r % 2)) = 1 ] || A="pgmap3 pgon3";; *) A=$WHAT;; esac
  for a in $A; do one $a $r; [ $BAD = 0 ] || [ "${DRY:-}" = 1 ] || { say "stopped at the first odd run"; break 2; }; done; r=$((r+1)); done
grep -a -i -c -E 'lock order reversal|panic|KASSERT|non-sleepable' /root/out/dmesg-all.txt | sed 's/^/REPORT witness lines: /'
for a in ctl3 map3 fix3 pgon3 pgmap3 oldpg oldmap soak kiqold lost; do awk -v a=$a '$2==a{n++; j+=$6; l+=$8; if($4~/^other/)o++; if($16+0>m)m=$16+0} END{if(n)print "ARM " a ": lost " l+0 " of " j " jobs, " n " attaches, odd " o+0 ", slowest ping " m+0 " us"}' /root/out/ones; done
grep -a -h "its MQD says\|before the job it was" /root/out/dmesg-all.txt | sed "s/^[^:]*: //; s/pipe [0-9]* queue [0-9]*: //" | sort | uniq -c | sort -rn | head -12 | sed "s/^/REGS /"
echo "REPORT $M $WHAT: $NR runs, bad $BAD"
grep -a 'hq: KIQ on ME\|KIQ took\|KIQ fence\|SLOT CHECK FAILED\|slot check: .* took' /root/out/dmesg-all.txt | sort | uniq -c | sed 's/^/REPORT /' | head -12
# kiqold says where the KIQ stops, if it does: either answer is a result, as long as the detach went through.
if [ "$WHAT" = kiqold ]; then grep -a -q 'mode-2 reset (detach): done, response 0x1' /root/out/dmesg-all.txt || exit 1; grep -a -q 'SLOT CHECK FAILED\|slot check: .* took' /root/out/dmesg-all.txt || exit 1; exit 0; fi
# The arm "lost" passes only if the ping was seen lost and nothing else went wrong; the driver says so itself.
if [ "$WHAT" = lost ]; then grep -a -c 'PING LOST: no answer from the KIQ after a wake (60,' /root/out/dmesg-all.txt | grep -qx 1 && grep -q '^ONE lost 1 other-ping ' /root/out/ones && { echo "REPORT the lost ping was caught"; exit 0; }; exit 1; fi
exit $BAD
