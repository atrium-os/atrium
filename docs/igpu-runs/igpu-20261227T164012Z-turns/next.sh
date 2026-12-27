#!/bin/sh
# next36 (guest): two arms with a verdict each, 3 runs a case, each run on a fresh attach. gfx=1, excl=1, gfx_share=0 throughout.
#  ARM A, first: 4 queues a MEC pipe. The module is branch rdna2-mec-queues (mod-mq.ko), which has no turns: the code main would get.
#  ARM B: owners take turns (rdna2_turn.c), kenv turns=1, and the submit path it changed with turns=0: branch rdna2-turns (mod-new.ko).
#  Arm B's early stop comes after arm A's verdict. The script exits 0 only if both pass; each arm's word is in its own line.
#  DECIDED BEFORE THE BOOT:
#  - turnleak's control (inject 0x100, no clean) must show the marker in all three kinds, or the leak checks prove nothing.
#  - turn_overlap and turn_foreign must read 0 after every run with turns on, but the runs that make them count (tov).
#  - The times (turntime, handovers) are reported and gate nothing.
sysctl debug.debugger_on_panic=0 kern.panic_reboot_wait_time=0 >/dev/null 2>&1
N=dev.atrium_gpu_amd_rdna2.0
mkdir -p /root/out; rm -f /root/out/dmesg-all.txt; dmesg -c >> /root/out/dmesg-all.txt
attach() { kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=${2:-1} >/dev/null; kenv hw.atrium_rdna2.gfx=$GFX >/dev/null
  kenv hw.atrium_rdna2.client=${3:-1} >/dev/null; kenv hw.atrium_rdna2.inject=$1 >/dev/null
  kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null; devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED; sync; sleep 1; }
detach() { devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED; sleep 1; kldunload atrium_gpu_amd_rdna2 2>/dev/null
  dmesg -c >> /root/out/dmesg-all.txt; }
GATE_N=8 RAN=0 FAILS=0
ck() { RAN=$((RAN+1)); if eval "$2"; then echo "gate ok: $1"; else echo "gate FAIL: $1"; FAILS=$((FAILS+1)); fi; }
GFX=1; MB=0
use() { cp /root/$1 /boot/atrium/atrium_gpu_amd_rdna2.ko; [ "$(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)" = "$(md5 -q /root/$1)" ] || { echo "module not in place"; MB=1; }
  echo "module: $1 $(md5 -q /root/$1)"; }
use mod-mq.ko
echo "kernel $(uname -v | cut -c1-60)"
kenv hw.atrium_rdna2.gfx_share=0 >/dev/null; kenv hw.atrium_rdna2.excl=1 >/dev/null
A=1 T=0 TT=0 MS=250 NR=0
# cl NAME INJECT MODE [ENV=V...]: attach with clients on (turns T, turns_test TT, turn_ms MS), one si-leftover mode
cl() { n=$1; i=$2; m=$3; shift 3; NR=$((NR+1))
  kenv hw.atrium_rdna2.turns=$T >/dev/null; kenv hw.atrium_rdna2.turns_test=$TT >/dev/null; kenv hw.atrium_rdna2.turn_ms=$MS >/dev/null
  attach $i 1 1
  [ "$(sysctl -n $N.slot_check)" = 0 ] && dmesg | grep -a 'hq: slot check: 15 compute slots took a queue' > /root/out/$n.slots
  if [ $A = 1 ]; then sysctl -n $N.turns >/dev/null 2>&1 && echo "guard: the module has turns" > /root/out/$n.guard
  else G="$(sysctl -n $N.turns) $(dmesg | grep -a -c "turns: on, $MS ms a job")"; [ "$G" = "$T $T" ] || echo "guard: turns, its line: $G, want $T $T" > /root/out/$n.guard; fi
  env SI_LEFT_ONLY=$m "$@" timeout 300 /root/si-leftover > /root/out/$n.txt 2>&1; echo "exit $?" >> /root/out/$n.txt
  sysctl $N.gpu_resets $N.gpu_dead $N.hang_kills $N.kill_charges $N.reset_charges $N.charge_uid $N.turn_handovers $N.turn_us_last $N.turn_us_max $N.turn_overruns $N.turn_overlap $N.turn_foreign >> /root/out/$n.txt 2>/dev/null
  dmesg | grep -a -E 'inject: this|turns|clean|queue lost|would not|failed EIO|recover: ' > /root/out/$n.dmesg; detach
  echo "-- $n"; grep -a -E '^(PASS|FAIL|RESULT|GATE|SKIP|exit)|gpu_dead|turn_(us_max|overlap|foreign)' /root/out/$n.txt | cut -c1-260; }
all3() { for r in 1 2 3; do "$@" $r || return 1; done; }
# g NAME RUN PASS|FAIL TOKEN...: each GATE token has that verdict
g() { f=/root/out/$1$2.txt; w=$3; shift 3; for t in "$@"; do grep -a -q "^GATE $t $w\$" $f || return 1; done; }
clean() { [ ! -e /root/out/$1$2.guard ] && grep -a -q "^exit $3\$" /root/out/$1$2.txt; }
o() { clean $1 $3 0 && grep -a -q "si_leftover $2: PASS" /root/out/$1$3.txt; }
# w ARM HOW RUN: turn_wrong's three gates
w() { clean $1 $3 0 && g $1 $3 PASS turn$2-b turn$2-a turn$2-charge; }
v() { sed -n "s/^$N.$2: //p" /root/out/$1.txt; }
K3="lds-cu lds-wgp gpr"
tl_() { clean tl $1 0 || return 1; for k in $K3; do g tl $1 PASS turnleak-$k turnleak-ran-$k turnleak-turns-$k || return 1; done; }
tlc_() { clean tlc $1 1 || return 1; for k in $K3; do g tlc $1 PASS turnleak-ran-$k && g tlc $1 FAIL turnleak-$k || return 1; done; }
sb_() { clean tsb $1 0 && g tsb $1 PASS turnsib-hang turnsib-limit; }
sbc_() { clean tsbc $1 1 && g tsbc $1 FAIL turnsib-hang turnsib-limit && g tsbc $1 PASS turnsib-marked; }
p1() { clean $1 $3 0 && g $1 $3 PASS $2; }
loc_() { clean tloc $1 1 && g tloc $1 FAIL turnlong && g tloc $1 PASS turnlong-lost; }
# WITNESS and asserts over every attach, run and detach so far. An assert panics, so then no verdict is printed: FAIL.
wit() { W=$(sysctl -n debug.witness.watch 2>/dev/null)
  NW=$(grep -a -i -c -E 'lock order reversal|sleeping with|non-sleepable|could sleep|duplicate lock|panic|KASSERT|failed to assert|mtx_assert|lock .* not (exclusively )?(locked|owned)|shared ring was freed|freed under a live' /root/out/dmesg-all.txt)
  grep -a -i -E 'non-sleepable|lock order reversal|duplicate lock' /root/out/dmesg-all.txt | head -5
  [ "${W:-0}" -gt 0 ] && [ "$NW" = 0 ] && [ -s /root/out/dmesg-all.txt ]; }
ex_() { o ${P}ex excl $1; }; ks_() { o ${P}ks killsib $1; }; hc_() { o ${P}hc hangclose $1; }; ho_() { o ${P}ho hangother $1; }
kc_() { clean ${P}kc $1 0 && ! grep -a -q '^GATE .* FAIL$' /root/out/${P}kc$1.txt && g ${P}kc $1 PASS kill-free-cs kill-charge-cs kill-charge-gfx; }
gh_() { clean ${P}gh $1 0 && g ${P}gh $1 PASS gfxhang-eio gfxhang-noreset gfxhang-other gfxhang-next; }
gf_() { clean ${P}gf $1 0 && g ${P}gf $1 PASS gfxfault-eio gfxfault-noreset gfxfault-other gfxfault-next; }
# runs PATTERN COUNT: that many runs, each finished, no guard, and each attach's 15 slots took a queue
runs() { [ "$(cat /root/out/$1.txt | grep -a -c "^exit [01]\$")" = $2 ] && [ "$(cat /root/out/$1.slots | wc -l)" -eq $2 ] && ! ls /root/out/$1.guard >/dev/null 2>&1; }

for r in 1 2 3; do
  cl a_sl$r 0 slots; cl a_ex$r 0 excl; cl a_ks$r 0 killsib; cl a_kc$r 0 killcharge; cl a_hc$r 0 hangclose; cl a_ho$r 0 hangother
  cl a_gh$r 0 gfxhang SI_GFXHANG=hang; cl a_gf$r 0 gfxhang SI_GFXHANG=fault
done
# The slot check's own control: it fails on purpose, so no client node may appear; the next attach has one again.
SF=0; attach 0x8000000 1 1; ls /dev/atrium-gpu0 >/dev/null 2>&1 && SF=1; dmesg | grep -a 'hq: SLOT CHECK FAILED' || SF=1; [ "$(sysctl -n $N.slot_check)" = 15 ] || SF=1; detach
attach 0 1 1; ls /dev/atrium-gpu0 >/dev/null 2>&1 || SF=1; [ "$(sysctl -n $N.slot_check)" = 0 ] || SF=1; dmesg | grep -a 'hq: slot check'; detach
P=a_
ck "A: 15 compute queues each run a job, a 16th gets EBUSY and no GPU reset, 3 of 3" 'all3 p1 a_sl slots'
ck "A: excl, killsib, hangclose, hangother, 3 of 3 each" 'all3 ex_ && all3 ks_ && all3 hc_ && all3 ho_'
ck "A: killcharge, 3 of 3" 'all3 kc_'
ck "A: a hung and a faulted graphics queue freed without a GPU reset, 3 of 3 each" 'all3 gh_ && all3 gf_'
ck "A: a slot check that fails leaves no client node, and the next attach has one" '[ $SF = 0 ]'
ck "A: all 24 client runs finished, each after 15 slots took a queue" "runs 'a_*' 24"
ck "A: the module was the one named" '[ $MB = 0 ]'
ck "A: witness (watch $(sysctl -n debug.witness.watch 2>/dev/null)): no reversal, assert or panic" wit
AV=FAIL; [ $RAN = $GATE_N ] && [ $FAILS = 0 ] && AV=PASS
echo "ARM A (4 queues a pipe, rdna2-mec-queues): $AV, $RAN of $GATE_N checks ran, $FAILS failed"

GATE_N=28 RAN=0 FAILS=0 A=0 T=1 NR=0 P=
use mod-new.ko
for r in 1 2 3; do
  cl tl$r 0 turnleak
  # next35 ran 93 clients with no turn ever given: stop at the first instead.
  [ $r = 1 ] && [ "$(sed -n "s/^$N.turn_handovers: //p" /root/out/tl1.txt)" = 0 ] && { cat /root/out/tl1.dmesg; echo 'ARM B (turns, rdna2-turns): FAIL, stopped: no turn was given'; echo 'next.sh done'; exit 1; }
  cl tlc$r 0x100 turnleak SI_TURN_ROUNDS=50
  cl tli$r 0 turnlimit; cl tcm$r 0 turncomp; cl tfa$r 0 turnfault; cl tcl$r 0 turnclose; cl thg$r 0 turnhang
  TT=8; cl trs$r 0 turnreset; TT=0
  cl tdg$r 0 turndodge; cl tsb$r 0 turnsib; TT=4; cl tsbc$r 0 turnsib; TT=0
  cl tal$r 0 turnalone; cl tsh$r 0 turnshare; cl tco$r 0 turncomporder; cl tcc$r 0 turnclaim
  MS=4000; cl tlo$r 0 turnlong; TT=2; cl tloc$r 0 turnlong; TT=0 MS=250
  TT=1; cl tov$r 0 turnoverlap; TT=0
  cl tt$r 0 turntime; T=0; cl tz$r 0 turntime; T=1
  cl sl$r 0 turnslots; T=0; cl sz$r 0 slots; T=1
  cl hct$r 0 hangclose; cl kst$r 0 killsib
  T=0; cl ex$r 0 excl; cl ks$r 0 killsib; cl kc$r 0 killcharge; cl hc$r 0 hangclose; cl ho$r 0 hangother
  cl st$r 0x1000000 stuckclose SI_CLOSE_WANT=35; cl pr$r 0x2000000 stuckclose SI_CLOSE_WANT=37
  cl gh$r 0 gfxhang SI_GFXHANG=hang; cl gf$r 0 gfxhang SI_GFXHANG=fault; T=1
done
ck "turnleak: 500 turns each, B reads zeros after every one of A's, in LDS and registers, 3 of 3" 'all3 tl_'
ck "its control (no clean): B reads A's marker in all three kinds, 3 of 3" 'all3 tlc_'
ck "limit: A's endless job killed, B runs within 600 ms, a free kill, 3 of 3" 'all3 w tli limit'
ck "the compositor waiting: killed sooner, it runs within 450 ms, 3 of 3" 'all3 w tcm comp'
ck "a VM fault of A's: B's waiting job runs, 3 of 3" 'all3 w tfa fault'
ck "A's queue closed under its job: B's runs, 3 of 3" 'all3 w tcl close'
ck "a close that leaves a GPU reset owed: B's waiting job runs after it, A charged, 3 of 3" 'all3 w trs reset'
ck "a 4 s hang found with B waiting: charged at once, 3 of 3" 'all3 w thg hang'
ck "limit kills and closes that kill count together, the fourth bans, 3 of 3" 'all3 p1 tdg turndodge'
ck "a job waiting behind a killed one of its VM runs and reads done, 3 of 3" 'all3 sb_'
ck "its control (waiting jobs marked): it reads EIO, 3 of 3" 'all3 sbc_'
ck "alone: no limit but the 4 s check, 3 of 3" 'all3 p1 tal turnalone'
ck "two clients of one uid share one place in the round, 3 of 3" 'all3 p1 tsh turnshare'
ck "the compositor goes after every app's turn, 3 of 3" 'all3 p1 tco turncomporder'
ck "every unknown mint flag is refused, 3 of 3" 'all3 p1 tcc turnclaim'
ck "a job that waited past 4 s for its turn is not killed, 3 of 3" 'all3 p1 tlo turnlong'
ck "its control (clock from the submit): it is, 3 of 3" 'all3 loc_'
ck "the overlap counters count, and that kill is charged, 3 of 3" 'all3 p1 tov turnoverlap'
ck "turns on: two apps get 13 compute queues, then EBUSY with no reset, and the client node still gets one; off: 15; 3 of 3 each" 'all3 p1 sl turnslots && all3 p1 sz slots'
hct_() { o hct hangclose $1; }; kst_() { o kst killsib $1; }
ck "hangclose and killsib with turns on, 3 of 3 each" 'all3 hct_ && all3 kst_'
ck "turns off: one owner at a time as before (excl), killsib, hangclose, hangother, 3 of 3 each" 'all3 ex_ && all3 ks_ && all3 hc_ && all3 ho_'
ck "turns off: killcharge, 3 of 3" 'all3 kc_'
forced() { clean $1 $2 0 && g $1 $2 PASS close-path close-reset close-charge close-other close-work; }
ck "turns off: a graphics ring stuck at a close, and a failed preempt: one reset each, charged to A alone, 3 of 3 each" 'all3 forced st && all3 forced pr'
ck "turns off: a hung and a faulted graphics queue freed without a GPU reset, 3 of 3 each" 'all3 gh_ && all3 gf_'
none() { for f in /root/out/t*.txt /root/out/sl*.txt /root/out/hct*.txt /root/out/kst*.txt; do n=$(basename $f .txt); case $n in tov*) continue;; esac
  [ "$(v $n turn_overlap) $(v $n turn_foreign) $(v $n gpu_dead)" = "0 0 0" ] || { echo "$n: overlap $(v $n turn_overlap), foreign $(v $n turn_foreign), dead $(v $n gpu_dead)"; return 1; }; done; }
ck "no two owners' work at once, and the GPU never given up, in every run with turns but tov" none
ck "all $NR client runs finished, 99 of them, none refused by its guard, each after 15 slots took a queue" '[ $NR = 99 ] && runs "[!ad]*" 99'
ck "the module was the one named" '[ $MB = 0 ]'
dmesg >> /root/out/dmesg-all.txt
ck "witness (watch $(sysctl -n debug.witness.watch 2>/dev/null)): no reversal, sleep under a mutex, assert, panic or freed-ring KASSERT in the whole run" wit
BV=FAIL; [ $RAN = $GATE_N ] && [ $FAILS = 0 ] && BV=PASS
echo "ARM B (turns, rdna2-turns): $BV, $RAN of $GATE_N checks ran, $FAILS failed"; echo "next.sh done"
[ $AV = PASS ] && [ $BV = PASS ]
