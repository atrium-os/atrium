# hold.sh (guest): next68, gfxoff=1, the cure's own branch (rdna2-pg-hold, no trial code): RLC power gating only while GFX may go off.
#  DECIDED BEFORE THE BOOT, 3 runs each on a fresh attach:
#  oc gfxjob with pg_hold=0 (main's way): must FAIL 3 of 3 with its kept queue at 2 of 2, or nothing counts. gj the same with the cure: 3 of 3.
#  wn (turns off), wt (turns on) wakenew: queues made by the very call that wakes GFX, the first job at once, 100 and 150 us after, 30 of each; then
#   queues made, used once and closed back to back: 200 at once, 30 each at 100 and 150 us. None lost; the real gap is reported. next67's other cure lost a job that came microseconds after the gating bit was cleared: this is where the
#   hold could do the same.
#  REPORTED, the power: u16 u500 (cure), v16 v500 (pg_hold=0): one kept queue, a small job each 16 or 500 ms for 6 s, a sample a second.
. /root/lib.sh; GATE_N=7; T=0
idle2() { sleep 2; }
kv() { kenv hw.atrium_rdna2.$1=$2 >/dev/null; }
kv gfxoff 1; kv gfxoff_cg 1; PRE=idle2
for r in 1 2 3; do
  kv pg_hold 0; cl oc$r 0 gfxjob SI_GFXJOB=2; kv pg_hold 1; cl gj$r 0 gfxjob SI_GFXJOB=2
  cl wn$r 0 wakenew; T=1; cl wt$r 0 wakenew; T=0
  for pw in 16 500; do kv pg_hold 1; cl u$pw$r 0 gfxpace SI_PACE_US=${pw}000; kv pg_hold 0; cl v$pw$r 0 gfxpace SI_PACE_US=${pw}000; done
done
for a in wn wt; do for r in 1 2 3; do grep -a '^RESULT: wakenew' /root/out/$a$r.txt | sed "s/^RESULT: wakenew:/REPORT arm $a run $r:/"; done; done
med() { sort -n | awk '{a[NR]=$1} END{print NR ? a[int((NR+1)/2)] " (" a[1] " to " a[NR] ", " NR ")" : "none"}'; }
for a in u16 v16 u500 v500; do for p in 'mA \([0-9]*\) mW, SOC:GFX mW' 'socket \([0-9]*\) mW:socket' 'gfx \([0-9]*\) MHz:GFX MHz'; do echo "REPORT power $a, ${p##*:}: $(cat /root/out/$a[123].dmesg | sed -n "s/.*(sysctl).*${p%:*}.*/\1/p" | med)"; done; done
oc_() { grep -a -q '^GATE gfxjob FAIL' /root/out/oc$1.txt && grep -a -q '^RESULT: gfxjob: a queue kept open: 2 of 2 ran, then done' /root/out/oc$1.txt; }
ck "the run counts: main's way loses the new queue's first job, its kept queue runs, 3 of 3" 'all3 oc_'
ck "with the cure every job runs, 3 of 3" 'all3 o gj gfxjob'
wn_() { clean $1 $2 0 && g $1 $2 PASS wakenew-ran wakenew; }
ck "a queue made by the call that wakes GFX, and back to back, at once and after 100 and 150 us: no first job lost, turns off and on, 3 of 3 each" 'all3 wn_ wn && all3 wn_ wt'
pg_() { for a in gj wn wt u16 u500; do [ "$(v $a$1 pg_ons)" -gt 0 ] && [ "$(v $a$1 pg_offs)" = "$(v $a$1 gfxoff_wakes)" ] || { echo "$a$1: pg_ons $(v $a$1 pg_ons), pg_offs $(v $a$1 pg_offs), wakes $(v $a$1 gfxoff_wakes)"; return 1; }; done
  for a in oc v16 v500; do [ "$(v $a$1 pg_ons) $(v $a$1 pg_offs)" = "0 0" ] || return 1; done; [ "$(v wn$1 gfxoff_wakes)" -ge 90 ]; }
ck "power gating cleared at each wake with the cure, untouched without, and wakenew really woke GFX 90 times, 3 of 3" 'all3 pg_'
pw_() { for a in u16 v16 u500 v500; do p1 $a gfxpace $1 || return 1; done; }
ck "the power runs ran, 3 of 3 each" 'all3 pw_'
ck "all $NR runs finished, 24 of them, none refused by its guard, each after 12 slots took a queue" '[ $NR = 24 ] && [ $MB = 0 ] && runs "*[0-9]" 24'
ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish hold
