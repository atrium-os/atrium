# gap.sh (guest): next66, power saving on (gfxoff=1), one trial driver for every arm; the fault is main's.
# What next65 left: a new graphics queue's first job is lost, but not after 1 ms of waiting; 25 us did not help. At the stall the CP wants the
# job's IB and has no memory request in flight. The RLC starts power gating about 200 us after GFX went idle (RLC_PG_DELAY_3 = 0x4E20 ticks of
# 100 MHz). GUESS: a job that comes just as that begins loses its fetch, on any graphics queue, a kept one or turns' too.
#  DECIDED BEFORE THE BOOT, 3 runs each on a fresh attach:
#  on gfxjob: must fail 3 of 3 with its kept queue at 2 of 2, or nothing counts. Says how long after the preamble the first job came.
#  k0 (turns off), k1 (turns on) gfxgap: 100 jobs on one kept queue after each of 14 gaps, 0 to 3000 us. Losses that crowd round one gap: the
#   guess holds, and turns alone are NO fix. None in 3 of 3: a kept queue is safe there, to 1 in 100 a gap, and the guess needs more.
#  ph gfxjob, pc hangclose, p0 and p1 gfxgap (turns off, on): power gating only while nobody holds GFX (gfxoff_test 0x100): off after each wake's
#   ping, on just before the allow. 3 of 3 each and it may be the lasting fix. GFXOFF still goes on when idle, which pg_ons and pg_offs show.
#  REPORTED: a1, a2: 1 ms before the map only, before the first job only. w1 w3 w5: 100, 300, 500 us before the first job only.
#  hy: the RLC's delay at 655 us instead of 200; h3, h6: the same with 300 and 600 us before the first job. If the guess holds, the bad time moves:
#   h3 or h6 fails where a wait of that length does not under 200 us.
. /root/lib.sh; GATE_N=7; T=0
idle2() { sleep 2; }
kv() { kenv hw.atrium_rdna2.$1=$2 >/dev/null; }
# arm TEST AT WAIT1 WAIT2 HYST
arm() { kv gfxoff_test $1; kv gfxoff_at $2; if [ $2 = 0 ]; then kv gfxoff_act 0; else kv gfxoff_act 8; fi; kv gfxoff_act_d1 $3; kv gfxoff_act_d2 $4; kv gfxoff_hyst $5; }
kv gfxoff 1; kv gfxoff_cg 1; PRE=idle2; J="SI_GFXJOB=2 SI_WAIT_OFF=1"
for r in 1 2 3; do
  arm 0x200 0 0 0 0; cl on$r 0 gfxjob $J; cl k0$r 0 gfxgap; T=1; cl k1$r 0 gfxgap; T=0
  arm 0x300 0 0 0 0; cl ph$r 0 gfxjob $J; cl pc$r 0 hangclose SI_WAIT_OFF=1; cl p0$r 0 gfxgap; T=1; cl p1$r 0 gfxgap; T=0
  arm 0x200 1 1000 0 0; cl a1$r 0 gfxjob $J; arm 0x200 2 0 1000 0; cl a2$r 0 gfxjob $J
  for w in 1 3 5; do arm 0x200 2 0 ${w}00 0; cl w$w$r 0 gfxjob $J; done
  arm 0x200 0 0 0 0xffff; cl hy$r 0 gfxjob $J; for w in 3 6; do arm 0x200 2 0 ${w}00 0xffff; cl h$w$r 0 gfxjob $J; done
done
for a in on ph a1 a2 w1 w3 w5 hy h3 h6; do p=0; for r in 1 2 3; do grep -a -q '^GATE gfxjob PASS' /root/out/$a$r.txt && p=$((p+1)); done
  echo "REPORT arm $a: gfxjob $p of 3; first jobs came after $(cat /root/out/$a[123].dmesg | sed -n 's/.*first job \([0-9]*\) us.*STAT \(0x[0-9a-f]*\).*/\1:\2/p' | tr '\n' ' ')"; done
for a in k0 k1 p0 p1; do cat /root/out/$a[123].txt | sed -n 's/^RESULT: gfxgap: \([0-9]*\) us: \([0-9]*\) of \([0-9]*\) lost/\1 \2 \3/p' | awk -v a=$a '{l[$1]+=$2; n[$1]+=$3; if (!($1 in s)) {s[$1]=1; o[++k]=$1}} END{printf "REPORT gap %s, lost of all 3 runs:", a; for (i=1;i<=k;i++) printf " %dus %d/%d", o[i], l[o[i]], n[o[i]]; print ""}'; done
ga() { for a in on ph pc; do grep -a -q '^GATE gated PASS' /root/out/$a$1.txt || { echo "$a$1: not gated"; return 1; }; done; }
on_() { ga $1 && grep -a -q '^GATE gfxjob FAIL' /root/out/on$1.txt && grep -a -q '^RESULT: gfxjob: a queue kept open: 2 of 2 ran, then done' /root/out/on$1.txt; }
ck "the run counts: the kept queue runs, the second fails, GFX off before each, 3 of 3" 'all3 on_'
gp() { clean $1 $2 0 && g $1 $2 PASS gfxgap-ran gfxgap; }
ck "turns on: no job lost after any gap on the kept ring, 3 of 3" 'all3 gp k1'
ck "turns off: no job lost after any gap on a kept queue, 3 of 3" 'all3 gp k0'
p_() { o ph gfxjob $1 && o pc hangclose $1 && gp p0 $1 && gp p1 $1; }
ck "power gating held off in use: gfxjob, hangclose, and no job lost after any gap, turns off and on, 3 of 3" 'all3 p_'
pg() { for a in ph pc p0 p1; do [ "$(v $a$1 pg_ons)" -gt 0 ] && [ "$(v $a$1 pg_offs)" -gt 0 ] && [ "$(v $a$1 gfxoff_allows)" -gt 0 ] || { echo "$a$1: pg_ons $(v $a$1 pg_ons) pg_offs $(v $a$1 pg_offs)"; return 1; }; done; for a in on k0 k1; do [ "$(v $a$1 pg_ons) $(v $a$1 pg_offs)" = "0 0" ] || return 1; done; }
ck "and it was really switched, there only, with GFXOFF allowed, 3 of 3" 'all3 pg'
ck "all $NR runs finished, 45 of them, none refused by its guard, each after 12 slots took a queue" '[ $NR = 45 ] && [ $MB = 0 ] && runs "*[0-9]" 45'
ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish gap
