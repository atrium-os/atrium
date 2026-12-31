# power.sh (guest): next75. Does GFXOFF save power at idle? The client node up and nothing using it: gfxoff 0 (a), gfxoff on by the module's own default (b); a fresh
# attach an arm, 150 s, the first 30 s dropped by the host; 7 rounds, the order turning. Rounds 0, 8 and 9 are the A/A pairs: both arms (x, y) off, at the start, after
# round 3 and at the end. The host has the watts and its CPUs' use (powerlog.sh, cpulog.py, power.py, where the rule is); here only that each arm was what it says.
# Nothing is read from the GPU during an arm, so that nothing of ours stirs it.
. /root/lib.sh; GATE_N=3; T=0; S=${ARM_S:-150}; TO=$((S + 60))
idle0() { date +%s > /root/out/$A.t0; sleep $S; }
arm() { case $1 in b) kenv -u hw.atrium_rdna2.gfxoff >/dev/null 2>&1;; *) kenv hw.atrium_rdna2.gfxoff=0 >/dev/null;; esac
  A=i$1$2; PRE=idle0; cl $A 0 slots; echo "ARM i $1 $2 $(cat /root/out/$A.t0) $(($(cat /root/out/$A.t0) + S)) gfxoff_ms $(v $A gfxoff_ms) allows $(v $A gfxoff_allows) wakes $(v $A gfxoff_wakes) pg_found $(v $A pg_found)"; }
for o in "0 x y" "1 a b" "2 b a" "3 a b" "8 y x" "4 b a" "5 a b" "6 b a" "7 a b" "9 x y"; do set -- $o; r=$1; for x in $2 $3; do
  [ ! -e /root/stop ] || { echo "REPORT power: STOPPED before arm $x$r: the host is busy"; break 2; }; arm $x $r; ! stop_ i$x$r || break 2; done; done
off_() { p1 i$1 slots $2 && [ "$(v i$1$2 gfxoff_allows) $(v i$1$2 gfxoff_wakes)" = "0 0" ]; }
as_() { for r in 0 8 9; do off_ x $r && off_ y $r || { echo "REPORT power: an off arm of pair $r did not run or was not off"; return 1; }; done
  for r in 1 2 3 4 5 6 7; do off_ a $r && p1 ib slots $r && [ "$(v ib$r gfxoff_ms)" -ge $((S * 900)) ] && [ "$(v ib$r pg_found)" = 0 ] || { echo "REPORT power round $r: an arm was not what it says"; return 1; }; done; }
ck "every arm what it says: off for 90 % of the time in b, never in the others, gating never found on; all 12 places run after" as_
dmesg >> /root/out/dmesg-all.txt; ck "witness: no reversal, sleep under a mutex, assert or panic" wit
ck "all 20 runs finished" '[ $NR = 20 ] && [ $MB = 0 ] && runs "*[0-9]" 20'
finish power
