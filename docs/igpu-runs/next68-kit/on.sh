#!/bin/sh
# on.sh (guest): everything with GFXOFF and RLC power gating on. This part can freeze the host. 3 runs a case, each on a fresh attach.
#  DECIDED BEFORE THE BOOT:
#  - wakejob: every first job after GFX was off must land: a client's on a queue it had, on a new queue, a new owner's, and the
#    driver's. next45 lost 6 of 9 first ones with the old setup. main's module does not run here: it programs queues by registers
#    after a wake, which is what froze the host twice, so "no more often than main's" became "none".
#  - The hang, kill and reset modes must pass as they do with GFXOFF off. The hung job starts after a wake (waits_off).
#  - A KIQ silent for one unmap is silent.sh's.
#  - kb and sb are COUNTS of compute stops that did not take (main: 1 of 120): they gate only that they ran.
#  - soak: SOAK attaches of 10 wakes, each wake followed by a job on a new queue, then all 12 places at once. 250 clean wakes bound the
#    freeze rate below 1.2 % (95 %); with the other wakes here it is said at the end. The freezes were at the 5th and 7th wake.
#  - GFXOFF must really go on and off in the soak: each attach's own count of allows and wakes, or the soak fails.
#  - Any lost ping, refused GC access, silent SMU or given-up device stops the run at once, without a detach (lib.sh, exit 3).
. /root/lib.sh; GATE_N=14; SOAK=${SOAK:-25}
wakes10() { w=1; W0=$(sysctl -n $N.gfxoff_wakes) A0=$(sysctl -n $N.gfxoff_allows); while [ $w -le 10 ]; do k=0; while [ "$(sysctl -n $N.gfxoff_allows)" -le "$(sysctl -n $N.gfxoff_wakes)" ]; do k=$((k+1)); [ $k -gt 100 ] && { echo "GFX not let off"; return 1; }; sleep 0.1; done
  sleep 1; say "$n wake $w"; x=$(sysctl -n $N.gds_word) && [ -n "$x" ] || { echo "job $w lost"; return 1; }; w=$((w+1)); done
  echo "SOAK wakes $(($(sysctl -n $N.gfxoff_wakes) - W0)) allows $(($(sysctl -n $N.gfxoff_allows) - A0 + (A0 > W0)))"; }
# mute: one app's job, its first after a wake, and the close whose unmap the KIQ does not hear; then the reset that is owed for it.
mute() { waits_off || return 1; SI_LEFT_ONLY=wakefirst timeout 60 /root/si-leftover; k=0; while [ "$(sysctl -n $N.gpu_resets)" = 0 ]; do k=$((k+1)); [ $k -gt 100 ] && return 1; sleep 0.1; done; sleep 1; }
kenv hw.atrium_rdna2.gfxoff=1 >/dev/null
for r in 1 2 3; do
  T=0; cl wk$r 0 wakejob; T=1; cl wkt$r 0 wakejob SI_WAKES=4
  PRE=waits_off; cl drg$r 0 turndraw $F; cl gli$r 0 turnlimit $F; cl gfa$r 0 turnfault $F; cl ghg$r 0 turnhang $F; cl chh$r 0 turnhang; TT=8; cl grs$r 0 turnreset $F; TT=0
  T=0; cl ks$r 0 killsib; cl hc$r 0 hangclose; cl ho$r 0 hangother; cl gh$r 0 gfxhang SI_GFXHANG=hang
  cl kb$r 0 killbusy SI_STOPS=40; cl sb$r 0 stopmany SI_STOPS=40
  T=1; cl gas$r 0 turnasked $F;
  T=0 PRE=was_reset; cl rw$r 0 wakejob SI_WAKES=2; T=1; cl drr$r 0 turndraw $F; PRE=
done
T=0 PRE=wakes10; r=1; while [ $r -le $SOAK ]; do cl so$r 0 slots; r=$((r+1)); done; PRE=
wn() { clean $1 $2 0 && g $1 $2 PASS wakejob-ran && [ "$(grep -a -c '^RESULT: wakejob: first job after GFX was off, .*: 0 of [1-9][0-9]* failed$' /root/out/$1$2.txt)" = 5 ]; }
for a in wk wkt rw; do for r in 1 2 3; do grep -a '^RESULT: wakejob' /root/out/$a$r.txt | sed "s/^RESULT:/REPORT $a run $r:/"; done; done
ck "first jobs after GFX was off: none lost, five kinds, turns off and on, 3 of 3 each" 'all3 wn wk && all3 wn wkt'
d_() { clean $1 $2 0 && g $1 $2 PASS turndraw-exact turndraw-order turndraw-switches; }
ck "three accounts' draws by turns after GFX was off, and after a GPU reset: exact, 3 of 3 each" 'all3 d_ drg && all3 d_ drr'
ck "graphics by turns: a job killed at the limit, a VM fault, a 4 s hang: B runs, A pays, 3 of 3 each" 'all3 w gli limit && all3 w gfa fault && all3 w ghg hang'
ck "compute by turns: a 4 s hang found with B waiting, 3 of 3" 'all3 w chh hang'
ck "a close that leaves a reset owed: one reset, A charged, B's job lands, 3 of 3" 'all3 w grs reset'
h_() { clean gh $1 0 && g gh $1 PASS gfxhang-eio gfxhang-noreset gfxhang-other gfxhang-next; }
ex() { o $1 $2 $3; }
ck "turns off: killsib, hangclose, hangother, gfxhang, 3 of 3 each" 'all3 ex ks killsib && all3 ex hc hangclose && all3 ex ho hangother && all3 h_'
for a in kb sb; do for r in 1 2 3; do echo "REPORT compute stops, $a run $r: $(grep -a -E '^RESULT: (killbusy|stopmany): .* (kills|stops)' /root/out/$a$r.txt)"; done; done
ck "both stop counts ran, 3 of 3 each" 'all3 p1 kb killbusy-ran && all3 p1 sb stopmany-ran'
ck "a reset root asked for under a job: ECANCELED, counted, no one charged, the queue runs on, 3 of 3" 'all3 p1 gas turnasked'
rw_() { wn rw $1 && [ "$(v rw$1 gpu_resets)" = 1 ]; }
ck "after a GPU reset GFX goes off and wakes again, and no first job is lost, 3 of 3" 'all3 rw_'
# Really off and on again: 10 allows and 10 wakes in each attach's ten rounds (the driver's own wakes may add some), none skipped.
so_() { r=1; while [ $r -le $SOAK ]; do p1 so slots $r && awk '/^SOAK wakes/ && $3 >= 10 && $5 >= 10 {ok=1} END{exit !ok}' /root/out/so$r.pre && [ "$(v so$r gfxoff_allow_skips)" = 0 ] || { echo "so$r: $(cat /root/out/so$r.guard /root/out/so$r.pre 2>/dev/null | tail -2)"; return 1; }; r=$((r+1)); done; }
ck "soak: $SOAK attaches of 10 wakes, no job lost, then every place at once" so_
# Every wake was pinged and answered, nothing was refused, and the KIQ failed only where it was told to.
all() { for f in /root/out/*[0-9].txt; do n=$(basename $f .txt); [ "$(v $n pings)" = "$(v $n gfxoff_wakes)" ] && [ "$(v $n gfx_refused) $(v $n gpu_dead) $(v $n turn_foreign)" = "0 0 0" ] || { echo "$n: pings $(v $n pings) of $(v $n gfxoff_wakes), refused $(v $n gfx_refused), dead $(v $n gpu_dead), foreign $(v $n turn_foreign)"; return 1; }
  case $n in ki*) ;; *) grep -a -q -E 'UNMAP_QUEUES failed|not active after|KIQ fence .* missing' /root/out/$n.dmesg && { echo "$n: the KIQ failed"; return 1; };; esac; done; return 0; }
# After a reset with no graphics queue the driver leaves gating off, and says so: allows without it are right there.
pg_() { for f in /root/out/*[0-9].txt; do n=$(basename $f .txt); d=$(($(v $n pg_ons) - $(v $n gfxoff_allows))); [ "$(v $n pg_offs)" = "$(v $n gfxoff_wakes)" ] && [ "$(v $n pg_ons)" -gt 0 ] && [ $d -le 1 ] && { [ $d -ge -1 ] || grep -a -q "clock and power gating stay off" /root/out/$n.dmesg; } || { echo "$n: pg_ons $(v $n pg_ons) of $(v $n gfxoff_allows) allows, pg_offs $(v $n pg_offs) of $(v $n gfxoff_wakes) wakes"; return 1; }; done; }
ck "after every run: RLC power gating set at each allow and cleared at each wake" pg_
ck "after every run: each wake pinged and answered, no GC access refused, the GPU never given up, the KIQ silent only where told" all
echo "REPORT allows put off for an owed reset: $(for f in /root/out/*[0-9].txt; do n=$(basename $f .txt); k=$(v $n gfxoff_allow_skips); [ "${k:-0}" = 0 ] || echo "$n $k"; done | tr '\n' ' ')"
W=$(cat /root/out/*[0-9].txt | sed -n "s/^$N.gfxoff_wakes: //p" | awk '{s+=$1} END{print s+0}'); echo "REPORT wakes: $W, no freeze: the rate is below $(echo $W | awk '{printf "%.2f", ($1 > 0 ? 300 / $1 : 100)}') % (95 %); slowest ping $(cat /root/out/*[0-9].txt | sed -n "s/^$N.ping_max_us: //p" | sort -n | tail -1) us, slowest map $(cat /root/out/*[0-9].txt | sed -n "s/^$N.hq_map_us: //p" | sort -n | tail -1) us, slowest unmap $(cat /root/out/*[0-9].txt | sed -n "s/^$N.hq_unmap_us: //p" | sort -n | tail -1) us"
WANT=$((51 + SOAK))
ck "all $NR runs finished, $WANT of them, none refused by its guard, each after 12 slots took a queue; the module was the one named" '[ $NR = $WANT ] && [ $MB = 0 ] && runs "*[0-9]" $WANT'
dmesg >> /root/out/dmesg-all.txt; ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish on
