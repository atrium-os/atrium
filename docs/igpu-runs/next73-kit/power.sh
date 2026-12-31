# power.sh (guest): next73. Does GFXOFF save power at idle, and does it without RLC power gating? The client node up and nothing using it: gfxoff 0 (a), gfxoff 1 as
# shipped (b), gfxoff 1 with pg_never (c); a fresh attach an arm, 150 s, the first 30 s dropped by the host; 7 rounds, the order turning. The host has the watts and
# its CPUs' use (powerlog.sh, cpulog.py, power.py); here only that each arm was what it says. Nothing is read from the GPU during an arm, so that nothing of ours stirs it.
. /root/lib.sh; GATE_N=2; T=0; S=${ARM_S:-150}; TO=$((S + 60)); kv() { kenv hw.atrium_rdna2.$1=$2 >/dev/null; }
kv gfxoff_cg 1; kv pg_hold 1; kv off_min_us 2000; kv pg_delay 20000
idle0() { date +%s > /root/out/$A.t0; sleep $S; }
arm() { case $1 in a) kv gfxoff 0; kv pg_never 0;; b) kv gfxoff 1; kv pg_never 0;; c) kv gfxoff 1; kv pg_never 1;; esac
  A=i$1$2; PRE=idle0; cl $A 0 slots; echo "ARM i $1 $2 $(cat /root/out/$A.t0) $(($(cat /root/out/$A.t0) + S)) gfxoff_ms $(v $A gfxoff_ms) allows $(v $A gfxoff_allows) wakes $(v $A gfxoff_wakes) armed $(v $A pg_ons)"; }
for o in "1 a b c" "2 b c a" "3 c a b" "4 c b a" "5 b a c" "6 a c b" "7 a b c"; do set -- $o; r=$1; for x in $2 $3 $4; do
  [ ! -e /root/stop ] || { echo "REPORT power: STOPPED before arm $x$r: the host is busy"; break 2; }; arm $x $r; done; done
as_() { for r in 1 2 3 4 5 6 7; do for x in a b c; do p1 i$x slots $r || { echo "REPORT power i$x$r did not run"; return 1; }; done
  [ "$(v ia$r gfxoff_allows)" = 0 ] && [ "$(v ib$r gfxoff_ms)" -ge $((S * 900)) ] && [ "$(v ic$r gfxoff_ms)" -ge $((S * 900)) ] && [ "$(v ib$r pg_ons)" -ge 1 ] && [ "$(v ic$r pg_ons)" = 0 ] || { echo "REPORT power round $r: an arm was not what it says"; return 1; }; done; }
ck "every arm what it says: allowed for 90 % of the time in b and c, never in a; gating armed in b only; all 12 places run after" as_
dmesg >> /root/out/dmesg-all.txt; ck "witness, and 21 runs" 'wit && [ $NR = 21 ] && [ $MB = 0 ] && runs "*[0-9]" 21'
finish power
