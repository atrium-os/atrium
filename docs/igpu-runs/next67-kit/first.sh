# first.sh (guest): next67, gfxoff=1, one trial driver (rdna2-gate-probe) for every arm. Two cures of main's fault side by side, at the bad time.
# next66 left: a graphics queue's FIRST job is lost when it comes 130 to 325 us after the clear-state preamble; no later job is.
#  fix  = rdna2-gq-first (kenv gq_first=1): RLC power gating paused while a graphics HQD starts, until an empty kernel IB's fence has landed.
#  hold = gfxoff_test 0x100, gq_first=0: no RLC power gating at all while anyone holds GFX.
#  ctl  = gq_first=0: main's way.
# newfirst makes a queue, and the driver holds its first job back until exactly N us after the queue was ready (after a reset: after gating is on again).
#  DECIDED BEFORE THE BOOT, 3 runs each on a fresh attach:
#  c100 c150 c200 c250 c300: ctl, one time each, up to 30 queues, ends at the first loss. 150, 200 and 250 must each lose a job, 3 of 3, on time, or
#   nothing counts. 100 and 300 are at the edges: reported.
#  f, h: fix and hold, all five times, 30 queues of each: none lost.
#  rc rf rh: the turns ring, made anew for each queue, 200 us, 30 of them: ctl reported, fix and hold none lost.
#  sc sf sh: one kept queue, its first job 200 us after gating came back, after each of 2 GPU resets: ctl reported, fix and hold none lost.
#  q: a new compute queue's first job at all five times: none lost (no cure is meant to be needed there).
#  j k t: fix with EVERY fresh queue's first job at 200 us, the cleaner's too: gfxjob, hangclose, turnclose (turns on).
#  l: a queue whose empty first IB is lost on purpose: refused, one GPU reset, then 30 queues run.
#  The cure really ran: gq_firsts and pg_pauses count every queue in f, both 0 in ctl and hold; pg_ons counts in hold only.
#  REPORTED, the power: u16 v16 u500 v500: fix (u) and hold (v), one kept queue, a small job each 16 or 500 ms for 6 s, a sample each second.
#  If both pass, power and simplicity decide; if one fails, the other is the cure.
. /root/lib.sh; GATE_N=11; T=0
idle2() { sleep 2; }
kv() { kenv hw.atrium_rdna2.$1=$2 >/dev/null; }
ctl() { kv gq_first 0; kv gfxoff_test ${1:-0}; }
fix() { kv gq_first 1; kv gfxoff_test ${1:-0}; }
hold() { kv gq_first 0; kv gfxoff_test ${1:-0x100}; }
kv gfxoff 1; kv gfxoff_cg 1; kv gfxoff_at 0; kv gfxoff_act 0; kv gfxoff_hyst 0; kv first_us 0; PRE=idle2; S=SI_FIRST_US
for r in 1 2 3; do
  ctl; for u in 100 150 200 250 300; do cl c$u$r 0 newfirst $S=$u; done
  fix; cl f$r 0 newfirst; hold; cl h$r 0 newfirst
  T=1; ctl 0x400; cl rc$r 0 newfirst $S=200; fix 0x400; cl rf$r 0 newfirst $S=200; hold 0x500; cl rh$r 0 newfirst $S=200; T=0
  ctl; cl sc$r 0 newfirst $S=200 SI_FIRST_RESET=2; fix; cl sf$r 0 newfirst $S=200 SI_FIRST_RESET=2; hold; cl sh$r 0 newfirst $S=200 SI_FIRST_RESET=2
  fix; cl q$r 0 newfirst SI_FIRST_CS=1; cl l$r 0 newfirst $S=200 SI_FIRST_LOST=1
  kv first_us 200; cl j$r 0 gfxjob SI_GFXJOB=2 SI_WAIT_OFF=1; cl k$r 0 hangclose SI_WAIT_OFF=1; T=1; cl t$r 0 turnclose; T=0; kv first_us 0
  for pw in 16 500; do fix; cl u$pw$r 0 gfxpace SI_PACE_US=${pw}000; hold; cl v$pw$r 0 gfxpace SI_PACE_US=${pw}000; done
done
for a in c100 c150 c200 c250 c300 f h rc rf rh sc sf sh q l; do echo "REPORT arm $a: $(cat /root/out/$a[123].txt | sed -n 's/^RESULT: newfirst: [a-z ]*, \([0-9]*\) us: \([0-9]* of [0-9]*\) lost.*first jobs \(.*\)$/\1us \2 (\3);/p' | tr '\n' ' ')"; done
med() { sort -n | awk '{a[NR]=$1} END{print NR ? a[int((NR+1)/2)] " (" a[1] " to " a[NR] ", " NR ")" : "none"}'; }
for a in u16 v16 u500 v500; do for p in 'mA \([0-9]*\) mW, SOC' 'socket \([0-9]*\) mW'; do echo "REPORT power $a, $(echo "$p" | grep -q SOC && echo GFX || echo socket) mW: $(cat /root/out/$a[123].dmesg | sed -n "s/.*(sysctl).*$p.*/\1/p" | med)"; done; done
n0() { [ "$(v $1 pg_pauses) $(v $1 gq_firsts)" = "0 0" ]; }
jobs() { sed -n 's/^RESULT: newfirst: .*first jobs \([0-9]*\), .*/\1/p' /root/out/$1.txt | awk -v m=$2 '$1<m{b=1} END{exit !(NR && !b)}'; }
pass() { clean $1 $2 0 && g $1 $2 PASS newfirst-ran newfirst-on-time newfirst; }
c_() { for u in 150 200 250; do g c$u $1 FAIL newfirst && g c$u $1 PASS newfirst-ran newfirst-on-time && n0 c$u$1 && [ "$(v c$u$1 pg_ons)" = 0 ] || { echo "c$u$1: no loss, late, or not the control"; return 1; }; done; }
ck "the run counts: main's way loses a first job at 150, 200 and 250 us, on time, 3 of 3" 'all3 c_'
f_() { pass f $1 && jobs f$1 30; }
ck "fix: no first job lost at 100 to 300 us, 3 of 3" 'all3 f_'
h_() { pass h $1 && jobs h$1 30; }
ck "hold: no first job lost at 100 to 300 us, 3 of 3" 'all3 h_'
r_() { for a in rf rh; do pass $a $1 && jobs $a$1 30 || return 1; done; }
ck "the turns ring's first job, a new ring each time, fix and hold: none lost, 3 of 3" 'all3 r_'
s_() { for a in sf sh; do pass $a $1 && jobs $a$1 2 && [ "$(v $a$1 gpu_resets)" = 2 ] || return 1; done; }
ck "a kept queue's first job after each of 2 GPU resets, fix and hold: none lost, 3 of 3" 'all3 s_'
q_() { pass q $1 && jobs q$1 30; }
ck "a new compute queue's first job: none lost, 3 of 3" 'all3 q_'
e_() { o j gfxjob $1 && o k hangclose $1 && clean t $1 0 && g t $1 PASS turnclose-b turnclose-a turnclose-charge && [ "$(v t$1 cleans)" -gt 0 ]; }
ck "every fresh queue's first job at 200 us, the cleaner's too: gfxjob, hangclose, turnclose, 3 of 3" 'all3 e_'
l_() { pass l $1 && g l $1 PASS newfirst-refused && [ "$(v l$1 gpu_resets)" = 1 ] && [ "$(v l$1 gpu_dead)" = 0 ]; }
ck "a lost first IB: the queue refused, one GPU reset, then all run, 3 of 3" 'all3 l_'
w_() { [ "$(v f$1 pg_pauses)" -ge 150 ] && [ "$(v f$1 gq_firsts)" -ge 150 ] && [ "$(v rf$1 gq_firsts)" -ge 30 ] && [ "$(v f$1 pg_ons)" = 0 ] && [ "$(v h$1 pg_ons)" -gt 0 ] && n0 h$1 && n0 rh$1 && n0 sh$1 && [ "$(v rh$1 pg_ons)" -gt 0 ] || { echo "run $1: f $(v f$1 pg_pauses) $(v f$1 gq_firsts), h $(v h$1 pg_ons)"; return 1; }; }
ck "each cure really ran, in its own arms only, 3 of 3" 'all3 w_'
ck "all $NR runs finished, 66 of them, none refused by its guard, each after 12 slots took a queue" '[ $NR = 66 ] && [ $MB = 0 ] && runs "*[0-9]" 66 && [ "$(cat /root/out/[uv]*[0-9].txt | grep -c "^GATE gfxpace PASS")" = 12 ]'
ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish first
