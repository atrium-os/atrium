# repeat.sh (guest): the checks of next58 that have to pass again before rdna2-vgq goes to main, on its final commit 984738f50 (mod-vgq.ko; no trial code).
#  DECIDED BEFORE THE BOOT. Power saving off but for ki1-3.
#  - csp: next58 had one run of 3 in which the other account had no copy in flight at the reset (spared_jobs +0, its wait 60): that proves nothing, so
#    such a run is repeated on a fresh attach, up to 5 tries for 3 runs. Any other failure fails.
#  - handover: main's module and this one in turn; next58 lost only the middle value, to awk. Limits as named there: 15 %, 10 ms, 100 ms.
#  - ki: the KIQ is silent for one app's unmap: one GPU reset, the device lives, later jobs land. next58's first client was root's, which the injection
#    skips; now it has its own account. ko: with power saving off, then all 12 places at once. ki: with it on, as in next58.
#  - dead ranges (gmc 6), which failed on next58's commit: 5 kinds, 3 of 3.
. /root/lib.sh; GATE_N=8; T=0
reset_seen() { k=0; while [ "$(sysctl -n $N.gpu_resets)" = 0 ]; do k=$((k+1)); [ $k -gt 100 ] && return 1; sleep 0.1; done; sleep 1; }
mute() { SI_LEFT_ONLY=wakefirst SI_MINT=1 timeout 60 /root/si-leftover; reset_seen; }
mute_on() { waits_off && mute; }
CSP=""; t=1; CP=1 TT=8
while [ $t -le 5 ] && [ $(echo $CSP | wc -w) -lt 3 ]; do cl csp$t 0 copyspare
  if grep -a -q "^RESULT: copyspare: setup 0, child 0; .*B's 60, .*spared_jobs +0," /root/out/csp$t.txt; then echo "REPORT copies, run $t: the other account had none in flight, repeated"; else CSP="$CSP $t"; fi; t=$((t+1)); done
CP=0
for r in 1 2 3; do TT=0x10000 PRE=mute; cl ko$r 0 slots; kenv hw.atrium_rdna2.gfxoff=1 >/dev/null; PRE=mute_on; cl ki$r 0 wakejob SI_WAKES=2; kenv hw.atrium_rdna2.gfxoff=0 >/dev/null; done; TT=0 PRE=
hand_main() { use mod-main.ko; OLD=1; T=1; cl ttm$r 0 turntime SI_TURN_ROUNDS=500; T=0; cl htm$r 0 handtime SI_HANDS=100; OLD=; }
hand_this() { use mod-vgq.ko; T=1; cl tt$r 0 turntime SI_TURN_ROUNDS=500; T=0; cl ht$r 0 handtime SI_HANDS=100; }
for r in 1 2 3; do if [ $r = 2 ]; then hand_this; hand_main; else hand_main; hand_this; fi; done; T=1

use mod-vgq.ko; kenv hw.atrium_rdna2.turns=0 >/dev/null; kenv hw.atrium_rdna2.turns_test=0 >/dev/null
dr() { attach $2 6 0; SI_LEFT_ONLY=deadcheck SI_DEAD_WANT=$3 timeout 60 /root/si-leftover > /root/out/dead-$1.dc 2>&1; echo "exit $?" >> /root/out/dead-$1.dc
  dmesg | grep -a -E 'hq: (dead ranges|B reset alone|a stop with|inject)|queue check \(stage 5b\)|KIQ fence' >> /root/out/dead-$1.dc; detach; }
for r in 1 2 3; do dr new$r 0 287; dr race$r 0x400000 287; dr late$r 0xC00000 266; dr widen$r 0x100000 285; dr none$r 0x200000 282; done
cs_() { [ $(echo $CSP | wc -w) = 3 ] || return 1; for x in $CSP; do p1 csp copyspare $x || return 1; done; }
ck "copies in flight at another account's reset read ECANCELED; the culprit's last is EIO or done, 3 of 3" cs_
# med ARM PATTERN: the middle one of the three runs' figures
med() { cat /root/out/$1[123].txt | sed -n "s/$2/\\1/p" | sort -n | awk '{a[NR]=$1} END{print (NR == 3) ? a[2] : "none"}'; }
TW='^RESULT: turntime two accounts: error 0, \([0-9.]*\) us a job.*'; HW='^RESULT: handtime: .*open, job and close \([0-9]*\) us median.*'
A=$(med tt "$TW") B=$(med ttm "$TW") C=$(med ht "$HW") E=$(med htm "$HW")
for a in ttm tt htm ht; do for r in 1 2 3; do grep -a -E '^RESULT: (turntime two|handtime)' /root/out/$a$r.txt | sed "s/^RESULT:/REPORT handover, $a run $r:/"; done; done
echo "REPORT handover, middle of 3: turns on $A us a job, main $B; turns off $C us an owner, main $E"
ck "a handover with turns on costs no more than on main (middle of 3 runs, 15 % for the spread: 91 to 98 us on next44)" '[ "$A" != none ] && [ "$B" != none ] && awk "BEGIN{exit !($A <= 1.15 * $B)}"'
# Turns off is where the KIQ's map and unmap are paid. The reviewer's limits, named before the run: the middle run's median at most main's
# plus 10 ms (over it is a COST, recorded, not a fault: main is then decided apart), and no single change of 100 ms or more (a fault).
LW='^RESULT: handtime: .* us median, \([0-9]*\) longest$'
slow() { cat /root/out/$1[123].txt | sed -n "s/$LW/\\1/p" | sort -n | tail -1; }
echo "REPORT handover, middle with turns off: $C us against main's $E us, $(awk "BEGIN{print ($C + 0 <= $E + 10000) ? \"within\" : \"COST: OVER\"}") main's plus 10 ms; slowest single change $(slow ht) us, main's $(slow htm) us"
sl_() { x=$(slow ht); [ -n "$x" ] && [ "$x" -lt 100000 ]; }
ck "turns off: no single change of owner took 100 ms or more" sl_
ck "with turns off both ran, 3 of 3 each" 'all3 p1 ht handtime && all3 p1 htm handtime && [ "$C" != none ] && [ "$E" != none ]'

q_() { grep -q '^RESULT: wakefirst: 0$' /root/out/$1$2.pre && [ "$(v $1$2 gpu_resets) $(v $1$2 gpu_dead)" = "1 0" ] && [ "$(grep -a -c 'the KIQ is silent for this unmap' /root/out/$1$2.dmesg)" = 1 ]; }
for a in ko ki; do for r in 1 2 3; do echo "REPORT silent KIQ, $a run $r: $(grep -a '^RESULT: wakefirst' /root/out/$a$r.pre), resets $(v $a$r gpu_resets), dead $(v $a$r gpu_dead)"; done; done
ko_() { q_ ko $1 && p1 ko slots $1; }
ki_() { q_ ki $1 && clean ki $1 0 && g ki $1 PASS wakejob-ran && [ "$(grep -a -c '^RESULT: wakejob: first job after GFX was off, .*: 0 of [1-9][0-9]* failed$' /root/out/ki$1.txt)" = 5 ]; }
ck "a KIQ silent for one unmap: one GPU reset, the device lives, every later job lands; power saving off and on, 3 of 3 each" 'all3 ko_ && all3 ki_'
dd_() { for a in new race late widen none; do grep -a -q '^GATE deadcheck PASS$' /root/out/dead-$a$1.dc && grep -a -q '^exit 0$' /root/out/dead-$a$1.dc || { echo "dead-$a$1"; return 1; }; done; }
ck "dead ranges (gmc 6), 5 kinds, 3 of 3" 'all3 dd_'
ck "all $NR client runs finished, none refused by its guard, each after its slots took a queue; the module was the one named" '[ $NR -ge 21 ] && [ $MB = 0 ] && runs "*[0-9]" $NR'
dmesg >> /root/out/dmesg-all.txt; ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish repeat
