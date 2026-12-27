#!/bin/sh
# lock.sh (guest): hq_mtx around every queue select, asserted in grbm_select. Module mod-lock.ko, branch rdna2-select-lock (main, no
# turns). Runs after next.sh has its verdict and its files are off the guest: an assert here panics the guest, and that is a FAIL.
#  - 3 attaches with gmc=6 and no clients: the CP check and the two-queue check, whose selects ran without the lock.
#  - one client run of each kind that stops, resets or reports a queue, for the assert in every other caller.
sysctl debug.debugger_on_panic=0 kern.panic_reboot_wait_time=0 >/dev/null 2>&1
N=dev.atrium_gpu_amd_rdna2.0
mkdir -p /root/out-lock; rm -f /root/out-lock/dmesg-all.txt; dmesg -c >> /root/out-lock/dmesg-all.txt
attach() { kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=${2:-1} >/dev/null; kenv hw.atrium_rdna2.gfx=$GFX >/dev/null
  kenv hw.atrium_rdna2.client=${3:-1} >/dev/null; kenv hw.atrium_rdna2.inject=$1 >/dev/null
  kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null; devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED; sync; sleep 1; }
detach() { devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED; sleep 1; kldunload atrium_gpu_amd_rdna2 2>/dev/null
  dmesg -c >> /root/out-lock/dmesg-all.txt; }
GATE_N=5 RAN=0 FAILS=0
ck() { RAN=$((RAN+1)); if eval "$2"; then echo "gate ok: $1"; else echo "gate FAIL: $1"; FAILS=$((FAILS+1)); fi; }
GFX=1; MB=0
use() { cp /root/$1 /boot/atrium/atrium_gpu_amd_rdna2.ko; [ "$(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)" = "$(md5 -q /root/$1)" ] || { echo "module not in place"; MB=1; }
  echo "module: $1 $(md5 -q /root/$1)"; }
use mod-lock.ko
echo "kernel $(uname -v | cut -c1-60)"
kenv hw.atrium_rdna2.gfx_share=0 >/dev/null; kenv hw.atrium_rdna2.excl=1 >/dev/null
T=0 TT=0 MS=250 NR=0 P=
# cl NAME INJECT MODE [ENV=V...]: attach with clients on (turns T, turns_test TT, turn_ms MS), one si-leftover mode
cl() { n=$1; i=$2; m=$3; shift 3; NR=$((NR+1))
  kenv hw.atrium_rdna2.turns=$T >/dev/null; kenv hw.atrium_rdna2.turns_test=$TT >/dev/null; kenv hw.atrium_rdna2.turn_ms=$MS >/dev/null
  attach $i 1 1
  [ "$(sysctl -n $N.slot_check)" = 0 ] && dmesg | grep -a 'hq: slot check: 15 compute slots took a queue' > /root/out-lock/$n.slots
  sysctl -n $N.turns >/dev/null 2>&1 && echo "guard: the module has turns" > /root/out-lock/$n.guard
  env SI_LEFT_ONLY=$m "$@" timeout 300 /root/si-leftover > /root/out-lock/$n.txt 2>&1; echo "exit $?" >> /root/out-lock/$n.txt
  sysctl $N.gpu_resets $N.gpu_dead $N.hang_kills $N.kill_charges $N.reset_charges $N.charge_uid $N.turn_handovers $N.turn_us_last $N.turn_us_max $N.turn_overruns $N.turn_overlap $N.turn_foreign >> /root/out-lock/$n.txt 2>/dev/null
  dmesg | grep -a -E 'inject: this|turns|clean|queue lost|would not|failed EIO|recover: ' > /root/out-lock/$n.dmesg; detach
  echo "-- $n"; grep -a -E '^(PASS|FAIL|RESULT|GATE|SKIP|exit)|gpu_dead|turn_(us_max|overlap|foreign)' /root/out-lock/$n.txt | cut -c1-260; }
all3() { for r in 1 2 3; do "$@" $r || return 1; done; }
# g NAME RUN PASS|FAIL TOKEN...: each GATE token has that verdict
g() { f=/root/out-lock/$1$2.txt; w=$3; shift 3; for t in "$@"; do grep -a -q "^GATE $t $w\$" $f || return 1; done; }
clean() { [ ! -e /root/out-lock/$1$2.guard ] && grep -a -q "^exit $3\$" /root/out-lock/$1$2.txt; }
o() { clean $1 $3 0 && grep -a -q "si_leftover $2: PASS" /root/out-lock/$1$3.txt; }
# w ARM HOW RUN: turn_wrong's three gates
w() { clean $1 $3 0 && g $1 $3 PASS turn$2-b turn$2-a turn$2-charge; }
v() { sed -n "s/^$N.$2: //p" /root/out-lock/$1.txt; }
K3="lds-cu lds-wgp gpr"
tl_() { clean tl $1 0 || return 1; for k in $K3; do g tl $1 PASS turnleak-$k turnleak-ran-$k turnleak-turns-$k || return 1; done; }
tlc_() { clean tlc $1 1 || return 1; for k in $K3; do g tlc $1 PASS turnleak-ran-$k && g tlc $1 FAIL turnleak-$k || return 1; done; }
sb_() { clean tsb $1 0 && g tsb $1 PASS turnsib-hang turnsib-limit; }
sbc_() { clean tsbc $1 1 && g tsbc $1 FAIL turnsib-hang turnsib-limit && g tsbc $1 PASS turnsib-marked; }
p1() { clean $1 $3 0 && g $1 $3 PASS $2; }
loc_() { clean tloc $1 1 && g tloc $1 FAIL turnlong && g tloc $1 PASS turnlong-lost; }
# WITNESS and asserts over every attach, run and detach so far. An assert panics, so then no verdict is printed: FAIL.
wit() { W=$(sysctl -n debug.witness.watch 2>/dev/null)
  NW=$(grep -a -i -c -E 'lock order reversal|sleeping with|non-sleepable|could sleep|duplicate lock|panic|KASSERT|failed to assert|mtx_assert|lock .* not (exclusively )?(locked|owned)|shared ring was freed|freed under a live' /root/out-lock/dmesg-all.txt)
  grep -a -i -E 'non-sleepable|lock order reversal|duplicate lock' /root/out-lock/dmesg-all.txt | head -5
  [ "${W:-0}" -gt 0 ] && [ "$NW" = 0 ] && [ -s /root/out-lock/dmesg-all.txt ]; }
ex_() { o ${P}ex excl $1; }; ks_() { o ${P}ks killsib $1; }; hc_() { o ${P}hc hangclose $1; }; ho_() { o ${P}ho hangother $1; }
kc_() { clean ${P}kc $1 0 && ! grep -a -q '^GATE .* FAIL$' /root/out-lock/${P}kc$1.txt && g ${P}kc $1 PASS kill-free-cs kill-charge-cs kill-charge-gfx; }
gh_() { clean ${P}gh $1 0 && g ${P}gh $1 PASS gfxhang-eio gfxhang-noreset gfxhang-other gfxhang-next; }
gf_() { clean ${P}gf $1 0 && g ${P}gf $1 PASS gfxfault-eio gfxfault-noreset gfxfault-other gfxfault-next; }
# runs PATTERN COUNT: that many runs, each finished, no guard, and each attach's 15 slots took a queue
runs() { [ "$(cat /root/out-lock/$1.txt | grep -a -c "^exit [01]\$")" = $2 ] && [ "$(cat /root/out-lock/$1.slots | wc -l)" -eq $2 ] && ! ls /root/out-lock/$1.guard >/dev/null 2>&1; }

GFX=0; for r in 1 2 3; do attach 0 6 0; dmesg | grep -a -E 'CP check|queue check|mec: ' > /root/out-lock/cp$r.txt; detach; grep -a check /root/out-lock/cp$r.txt; done
GFX=1; cl sl1 0 slots; cl ex1 0 excl; cl kc1 0 killcharge; cl hc1 0 hangclose; cl ho1 0 hangother
cl gh1 0 gfxhang SI_GFXHANG=hang; cl gf1 0 gfxhang SI_GFXHANG=fault; cl st1 0x1000000 stuckclose SI_CLOSE_WANT=35
cp_() { grep -a -q 'CP check (gmc=6): passed' /root/out-lock/cp$1.txt && grep -a -q 'queue check (stage 5b): passed' /root/out-lock/cp$1.txt; }
ck "gmc=6, no clients: the CP check and the two-queue check pass, 3 of 3" 'all3 cp_'
cli_() { for n in sl ex kc hc ho gh gf st; do clean $n 1 0 && ! grep -a -q '^GATE .* FAIL$' /root/out-lock/${n}1.txt || { echo "$n"; return 1; }; done; }
ck "the 8 client runs pass" cli_
ck "all 8 finished, each after 15 slots took a queue" '[ $NR = 8 ] && runs "[a-z]*1" 8'
ck "the module was the one named" '[ $MB = 0 ]'
ck "witness (watch $(sysctl -n debug.witness.watch 2>/dev/null)): no reversal, assert or panic" wit
V=FAIL; [ $RAN = $GATE_N ] && [ $FAILS = 0 ] && V=PASS
echo "LOCK (rdna2-select-lock): $V, $RAN of $GATE_N checks ran, $FAILS failed"; echo "lock.sh done"
[ $V = PASS ]
