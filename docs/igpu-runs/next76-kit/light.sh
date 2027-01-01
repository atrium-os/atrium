# light.sh (guest): next76, cold boot 2 only. What does GFXOFF cost an app that draws now and then? One kept graphics queue, a small job each 500 ms, so that each job
# means a wake: gfxoff 0 (a), gfxoff on by the module's own default (b); a fresh attach an arm, 150 s, the first 30 s dropped by the host; 5 rounds, the order turning.
# Rounds 0, 8 and 9 are the A/A pairs: both arms (x, y) off, at the start, after round 2 and at the end. The host has the watts and its CPUs' use (powerlog.sh, cpulog.py,
# light.py, where the rule is); here only that each arm was what it says. The test reads the SMU's table once a second, in every arm alike.
. /root/lib.sh; GATE_N=3; T=0; S=${ARM_S:-150}; TO=$((S + 60)); MIN=$((S * 16 / 10))
mark0() { date +%s > /root/out/$A.t0; }
arm() { case $1 in b) kenv -u hw.atrium_rdna2.gfxoff >/dev/null 2>&1;; *) kenv hw.atrium_rdna2.gfxoff=0 >/dev/null;; esac
  A=q$1$2; PRE=mark0; cl $A 0 gfxpace SI_PACE_US=500000 SI_PACE_S=$S; echo "ARM q $1 $2 $(cat /root/out/$A.t0) $(($(cat /root/out/$A.t0) + S)) gfxoff_ms $(v $A gfxoff_ms) allows $(v $A gfxoff_allows) wakes $(v $A gfxoff_wakes) pg_found $(v $A pg_found) $(grep -a -o 'gfxpace: [0-9]* jobs' /root/out/$A.txt)"; }
for o in "0 x y" "1 a b" "2 b a" "8 y x" "3 a b" "4 b a" "5 a b" "9 x y"; do set -- $o; r=$1; for x in $2 $3; do
  [ ! -e /root/stop ] || { echo "REPORT power: STOPPED before arm $x$r: the host is busy"; break 2; }; arm $x $r; ! stop_ q$x$r || break 2; done; done
wakes_
off_() { p1 q$1 gfxpace $2 && [ "$(v q$1$2 gfxoff_allows) $(v q$1$2 gfxoff_wakes)" = "0 0" ]; }
as_() { for r in 0 8 9; do off_ x $r && off_ y $r || { echo "REPORT power: an off arm of pair $r did not run or was not off"; return 1; }; done
  for r in 1 2 3 4 5; do off_ a $r && p1 qb gfxpace $r && [ "$(v qb$r gfxoff_ms)" -ge $((S * 600)) ] && [ "$(v qb$r gfxoff_wakes)" -ge $MIN ] && [ "$(v qb$r pg_found)" = 0 ] || { echo "REPORT power round $r: an arm was not what it says"; return 1; }; done; }
ck "every arm what it says: off for 60 % of the time and woken for 8 of 10 jobs in b, never off in the others, gating never found on, every job ran" as_
dmesg >> /root/out/dmesg-all.txt; ck "witness: no reversal, sleep under a mutex, assert or panic" wit
ck "all 16 runs finished" '[ $NR = 16 ] && [ $MB = 0 ] && runs "*[0-9]" 16'
finish light
