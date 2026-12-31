# keep.sh (guest): next65, power saving on (gfxoff=1). A new graphics queue made after one closed never runs; one kept open always does (next63).
# amdgpu maps its graphics ring once, at start. With turns, or gfx_share, the driver keeps one ring for all clients. Does that avoid the fault?
#  DECIDED BEFORE THE BOOT, 3 runs each on a fresh attach. mod-vgq.ko is main's driver as merged; mod-trial.ko only for the waits and the probe.
#  on gfxjob, a ring for each queue: must FAIL 3 of 3, or nothing here counts.
#  tj gfxjob, tr gfxjob after a GPU reset, tc turnclose, td turndraw after a GPU reset; turns on. 3 of 3 each: turns avoid the
#   failing path, for they never make a second ring. It does NOT say that gfxoff=1 is safe with turns: that still needs the spec's three
#   conditions (thousands of wakes in real use, idle power measured, a KIQ that hangs unnoticed found).
#  sj gfxjob, sh hangclose, sk killsib; turns off, gfx_share on. 3 of 3 each: a kept ring is enough, turns or not. Context, not the way chosen.
#  A run after a reset that alone fails: the ring made again is a second ring too, and the reset is still to be solved.
#  In every gfxjob run but on's, the queue kept open must run too (it is part of gfxjob); in on it must run 2 of 2, only the new ones fail.
#  A new queue beside one still open can't be tried without a shared ring: this driver has one graphics queue in hardware, as amdgpu enables one.
#  ip: the trial's probe at the stall, five looks 1 ms apart, IB1 among them: was the job's IB taken at all? Two runs, read, no verdict.
#  d1 d10 d50 d200: 1, 10, 50 and 200 ms of waiting before the map, and after it before the first doorbell. REPORTED, no cure is taken from it: 3 of 3 says
#  that next62's cure was the time its console lines took.
#  Every counted run must really have had GFX off: SI_WAIT_OFF=1 waits for it between each close and the next job (td: before the first draw),
#  and GATE gated fails if one place saw no wake after that. Without it no run counts, on included: a ring kept busy could hold GFX up.
. /root/lib.sh; GATE_N=7; T=0
idle2() { sleep 2; }
reset2() { was_reset && sleep 2; }
kv() { kenv hw.atrium_rdna2.$1=$2 >/dev/null; }
kv gfxoff 1; kv gfxoff_cg 1; PRE=idle2; J="SI_GFXJOB=2 SI_WAIT_OFF=1" O=SI_WAIT_OFF=1
for r in 1 2 3; do
  use mod-vgq.ko; cl on$r 0 gfxjob $J
  T=1; cl tj$r 0 gfxjob $J; cl tc$r 0 turnclose $F $O; PRE=reset2; cl tr$r 0 gfxjob $J; cl td$r 0 turndraw $F $O; PRE=idle2; T=0
  SH=1; cl sj$r 0 gfxjob $J; cl sh$r 0 hangclose $O; cl sk$r 0 killsib $O; SH=0
  use mod-trial.ko; kv gfxoff_act 8; kv gfxoff_at 3; for d in 1 10 50 200; do kv gfxoff_act_d1 ${d}000; kv gfxoff_act_d2 ${d}000; cl d${d}x$r 0 gfxjob $J; done; for x in act at act_d1 act_d2; do kv gfxoff_$x 0; done
done
use mod-trial.ko; kv gfxoff_test 8; for r in 1 2; do cl ip$r 0 gfxjob $J; done; kv gfxoff_test 0
for r in 1 2; do grep -a 'ibprobe: .*: look\|ibprobe: LANDED\|ibprobe: NOTHING' /root/out/ip$r.dmesg | sed "s/^/REPORT ip$r /"; done
for a in on tj tr sj d1x d10x d50x d200x; do for r in 1 2 3; do echo "REPORT arm $a run $r: $(grep -a '^RESULT: gfxjob: a' /root/out/$a$r.txt | sed 's/^RESULT: gfxjob: //; s/ ran, then/,/' | tr '\n' ';') resets $(v $a$r gpu_resets), wakes $(v $a$r gfxoff_wakes)"; done; done
for d in 1 10 50 200; do p=0; for r in 1 2 3; do grep -a -q '^GATE gfxjob PASS' /root/out/d${d}x$r.txt && p=$((p+1)); done; echo "REPORT arm wait of $d ms: gfxjob $p of 3; waited us $(v d${d}x1 ga_us1) and $(v d${d}x1 ga_us2)"; done
ga() { for a in on tj tc tr td sj sh sk; do grep -a -q '^GATE gated PASS' /root/out/$a$1.txt || { echo "$a$1: $(grep -a '^RESULT: gated' /root/out/$a$1.txt | tr '\n' ';')"; return 1; }; done; }
ck "GFX was off and woken between each close and the next job, in all 8 counted cases, 3 of 3" 'all3 ga'
on_() { grep -a -q '^GATE gfxjob FAIL' /root/out/on$1.txt && grep -a -q '^RESULT: gfxjob: a queue kept open: 2 of 2 ran, then done' /root/out/on$1.txt; }
ck "the run counts: with a ring for each queue the kept one runs and the second fails, 3 of 3" 'all3 on_'
t_() { o tj gfxjob $1 && w tc close $1; }
ck "turns on: jobs after a queue closed, and a queue closed under its job, 3 of 3" 'all3 t_'
tr_() { o tr gfxjob $1 && [ "$(v tr$1 gpu_resets)" = 1 ] && g td $1 PASS turndraw-exact turndraw-order turndraw-switches; }
ck "turns on, after a GPU reset: the same jobs, and three accounts' draws, 3 of 3" 'all3 tr_'
s_() { o sj gfxjob $1 && o sh hangclose $1 && o sk killsib $1; }
ck "turns off, one ring kept (gfx_share): gfxjob, hangclose and killsib, 3 of 3" 'all3 s_'
ck "all $NR runs finished, 38 of them, none refused by its guard, each after 12 slots took a queue" '[ $NR = 38 ] && [ $MB = 0 ] && runs "*[0-9]" 38'
ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish keep
