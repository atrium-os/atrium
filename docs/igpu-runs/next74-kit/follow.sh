#!/bin/sh
# follow.sh (guest): next45's set but for its GFXOFF runs (on.sh). What was decided for it:
# main's driver (mod-main.ko, next39's mod-gds.ko). 3 runs a case, each on a fresh attach.
#  DECIDED BEFORE THE BOOT:
#  - ringfail's control (0xc00008) must read DONE again: the fence push now reaches the apps' own fence pages. next44's read
#    ECANCELED, so there it proved nothing.
#  - copyspare: B's copies ECANCELED; the culprit's last one EIO or done, never ECANCELED, never a timeout. copyhang is its other
#    half: the engine hangs on the culprit's copy, and both of that account's clients read EIO.
#  - killbusy is a COUNT for both modules: how often a killed busy app's compute queue does not stop. It gates only that it ran.
#  - wakejob is a COUNT of first jobs after GFX was off that fail. It gates that it ran, and that this module's client jobs do not
#    fail more often than main's. main has no GDS job, so the GDS reads have no counterpart there: reported, the cause still open.
#  - gdsblock: with inject 0x2000 a failed zeroing must stop the second owner; with the ranges closed it must not. Both GPU resets
#    and up to 3 failed cleans are expected in the first. gdsreg: the closed ranges must hold against a client's own packets.
#  - drg: a first GDS read that fails is REPORTED (known since next42), with the driver's lines. The draws after it must be exact.
. /root/lib.sh; GATE_N=15	# next74: with power saving on, the module's default; main's module has it off
for r in 1 2 3; do
  T=1
  TT=1; cl gin$r 8 turninno $F; TT=0; cl gas$r 0 turnasked $F; cl glo$r 8 turnlost $F; cl gsh$r 0 turnshare $F; cl gco$r 0 turncomporder $F
  T=0; SH=1 EX=0; cl rf$r 0x400008 ringfail; cl rfc$r 0xc00008 ringfail; SH=0 EX=1
  CP=1; cl chg$r 0x10 copyhang; CP=0
  cl kb$r 0 killbusy SI_STOPS=40
  TT=0x1000; cl gb$r 0 gdsblock; cl gbo$r 0x2000 gdsblock SI_GDS_WANT=blocked; TT=0; T=1
  cl wa$r 0 gdsreg; cl wb$r 0 gdsreg $F
done
# csp: a clean run in which the other account had no copy in flight at the reset says nothing (next58's third run): it is repeated on a
# fresh attach, up to 5 tries for 3 runs. Anything else wrong in a try is a failure and is not repeated.
CSP="" TRIES=0; CP=1 TT=8 T=0
while [ $TRIES -lt 5 ] && [ $(echo $CSP | wc -w) -lt 3 ]; do TRIES=$((TRIES+1)); t=$TRIES; cl csp$t 0 copyspare
  if clean csp $t 1 && [ "$(v csp$t gpu_dead)" = 0 ] && grep -a -q "^RESULT: copyspare: setup 0, child 0; .* sent; the culprit's copies [05], B's 60, B's next on that queue 0; gpu_resets +1, reset_charges +1, spared_jobs +0, B's mint 0\$" /root/out/csp$t.txt; then x="nothing in flight, repeated"; else CSP="$CSP $t"; x=counts; fi
  echo "REPORT copies, try $t: $x: $(grep -a '^RESULT: copyspare' /root/out/csp$t.txt)"; done
CP=0 TT=0 T=1
cs_() { [ $(echo $CSP | wc -w) = 3 ] || return 1; for x in $CSP; do p1 csp copyspare $x || return 1; done; }
use mod-main.ko; OLD=1 T=0
for r in 1 2 3; do cl kbm$r 0 killbusy SI_STOPS=40; done; OLD= T=1
# What a handover costs, main's module and this one in turn in the same guest. Turns on: turntime, two accounts alternating, a clean at
# every job. Turns off: handtime, two accounts making a queue, running a job and closing it in turn, so the cleaner's queue and
# theirs are made and closed each time, here by the KIQ.
hand_main() { use mod-main.ko; OLD=1; T=1; cl ttm$r 0 turntime SI_TURN_ROUNDS=500; T=0; cl htm$r 0 handtime SI_HANDS=100; OLD=; }
hand_this() { use mod-vgq.ko; T=1; cl tt$r 0 turntime SI_TURN_ROUNDS=500; T=0; cl ht$r 0 handtime SI_HANDS=100; }
for r in 1 2 3; do if [ $r = 2 ]; then hand_this; hand_main; else hand_main; hand_this; fi; done; T=1

rf_() { o rf ringfail $1; }
rfc_() { [ ! -e /root/out/rfc$1.guard ] && grep -a -q "^FAIL.*B's job, dropped behind it.*DONE" /root/out/rfc$1.txt && grep -a "the GPU was reset" /root/out/rfc$1.txt | grep -a -q -v '^FAIL'; }
ck "ringfail: the culprit's job reads EIO and the other account's ECANCELED; the control reads DONE, 3 of 3 each" 'all3 rf_ && all3 rfc_'
ck "copies in flight at another account's reset read ECANCELED; the culprit's last is EIO or done, 3 of 3" cs_
ck "a hung copy engine: both of the culprit's clients read EIO, the other account ECANCELED, no GPU reset, 3 of 3" 'all3 p1 chg copyhang'
for a in kb kbm; do for r in 1 2 3; do echo "REPORT busy apps killed, $([ $a = kb ] && echo this module || echo main), run $r: $(grep -a '^RESULT: killbusy: .* kills' /root/out/$a$r.txt)"; done; done
ck "both kill counts ran, 3 of 3 each" 'all3 p1 kb killbusy-ran && all3 p1 kbm killbusy-ran'
echo "REPORT first GDS reads that failed: $(ls /root/out/*[123].gds2 2>/dev/null | xargs -n1 basename 2>/dev/null | tr '\n' ' ')"
grep -a -E 'gds: (job on|that job)|with a GDS job|hq:   (GRBM|CP_CPC|CP_HQD_(EOP|DEQ))' /root/out/dmesg-all.txt | cut -c1-200 | sort | uniq -c | sort -rn | head -40 | sed 's/^/REPORT /'
ck "turninno, turnasked and turnlost as on next44, 3 of 3 each" 'all3 p1 gin turninno && all3 p1 gas turnasked && all3 p1 glo turnlost'
ck "GDS that is never zeroed: the next owner runs with the clients' ranges closed, gets nothing where a client may have one, 3 of 3 each" 'all3 p1 gb gdsblock && all3 p1 gbo gdsblock'
wn_() { clean $1 $2 0 && g $1 $2 PASS gdsreg-method && g $1 $2 FAIL gdsreg-reach; }
ck "a client's own packets reach GDS by its registers from neither queue family, 3 of 3 each" 'all3 wn_ wa && all3 wn_ wb'
nc_() { [ "$(v gsh$1 kill_charges) $(v gco$1 kill_charges)" = "0 0" ]; }
ck "turnshare and turncomporder, and neither charges anyone, 3 of 3 each" 'all3 p1 gsh turnshare && all3 p1 gco turncomporder && all3 nc_'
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
after() { for f in /root/out/*[1-5].txt; do n=$(basename $f .txt); case $n in *m[123]) [ "$(v $n gpu_dead)" = 0 ] || { echo "$n: gpu_dead"; return 1; }; continue;; esac; m=$(v $n me_cntl); s=$(v $n switches)
  # gin writes B's job in A's turn on purpose: there the overlap must be counted.
  case $n in gin*) [ "$(v $n turn_overlap)" != 0 ] && [ "$(v $n gpu_dead)" = 0 ] || { echo "$n: overlap $(v $n turn_overlap), dead $(v $n gpu_dead)"; return 1; };; *) [ "$(v $n turn_overlap) $(v $n turn_foreign) $(v $n gpu_dead)" = "0 0 0" ] || { echo "$n: overlap $(v $n turn_overlap), foreign $(v $n turn_foreign), dead $(v $n gpu_dead)"; return 1; };; esac
  # All three engines halted (0x15000000) is what a GPU reset leaves when no graphics queue is made after it.
  [ -n "$m" ] && [ $((m & 16777216)) = 0 ] || { [ "$m" = 352321536 ] && [ "$(v $n gpu_resets)" != 0 ]; } || { echo "$n: me_cntl $m, resets $(v $n gpu_resets)"; return 1; }
  case $n in ht[123]|csp*|chg*|kb[123]|gb*) [ "$s" = 0 ] || { echo "$n: $s switches with turns off"; return 1; };; esac; done; }
ck "after every run: no two owners' work at once, the GPU never given up, the constant engine running, no switch with turns off" after
ck "all $NR client runs finished, $((54 + TRIES)) of them, none refused by its guard, each after its slots took a queue; the module was the one named" '[ $NR = $((54 + TRIES)) ] && [ $MB = 0 ] && runs "[!a]*[1-5]" $((54 + TRIES))'
dmesg >> /root/out/dmesg-all.txt
ck "witness (watch $(sysctl -n debug.witness.watch 2>/dev/null)): no reversal, sleep under a mutex, assert, panic or freed-ring KASSERT in the whole run" wit
wakes_; ck "power saving was on in every run of this module: GFX let off and woken, every wake answered, gating never found on" saving
finish "follow (next45)"
