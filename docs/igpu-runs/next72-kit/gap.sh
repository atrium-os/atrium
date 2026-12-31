# gap.sh (guest): next72. Is a new graphics queue's first job lost when RLC power gating starts again AFTER the wake, before the driver clears its enable bit?
#  DECIDED BEFORE THE BOOT. wakegap: each wake is a new queue's, its first job sent at once; the driver waits wake_gap_us between its ping and the clear.
#  b1-3: as the branch is, no delay, 1000 wakes each. Next71 lost 1 in 560. By the time from the SMU's OK to the clear: where do the lost ones lie?
#  f1-3: the same with RLC_PG_DELAY_3 at its most (655 us, not 200) and the SMU polled each 10 us: the likely cure, 1000 wakes each. Reported; 3000 wakes prove little by themselves.
#  ga: delays 0 to 2000 us, 300 wakes each; ga0 polls the SMU as shipped, gb each 10 us, so that the time is known to about 10 us. A delay that lost 3 stops.
#  gc: gb with the long RLC delay: the losses must move out. gn: never arm power gating at all: does the SMU's OK still take as long (GFX was off)? Reported.
#  THE CAUSE IS SHOWN if, in gb, a delay of 100 to 500 us loses 3 in at most 100 wakes and no delay loses at most 1 % ; and gc loses none at 300 us and 3 in at most 100 at some longer one.
. /root/lib.sh; GATE_N=5; T=0; TO=1000
kv() { kenv hw.atrium_rdna2.$1=$2 >/dev/null; }
kv gfxoff 1; kv gfxoff_cg 1; kv pg_hold 1; kv off_min_us 2000; kv pg_never 0
poll() { sysctl $N.smu_poll_us=$PO >/dev/null; [ "$(sysctl -n $N.smu_poll_us)" = $PO ] && { [ $PN = 1 ] || dmesg | grep -a -q "RLC_PG_DELAY_3 $(printf %#x $PD)"; }; }
gap() { a=$1; PO=$2; PD=$3; PN=$4; kv pg_delay $PD; kv pg_never $PN; PRE=poll; cl $a 0 wakegap SI_GAPS=$5 SI_WA=$6 SI_WA_LOST=$7
  grep -a -E '^RESULT: wakegap|^wakegap: lost' /root/out/$a.txt | sed "s/^RESULT: wakegap:/REPORT gap $a:/; s/^wakegap: lost/REPORT gap $a: LOST/"
  grep -a 'gfxoff: the last wake' /root/out/$a.dmesg | sed "s/^.*gfxoff: the last wake/REPORT gap $a: stuck queue: the last wake/"; }
gap gb1 10 20000 0 0,100,200,250,300,400,500 ${W:-300} 3
for r in 1 2 3; do gap ba$r 0 20000 0 0 ${W1:-1000} 6; gap fa$r 10 65535 0 0 ${W1:-1000} 6; done
gap gc1 10 65535 0 0,300,500,700,800,900,1100 ${W:-300} 3
gap ga1 0 20000 0 0,100,200,300,500,1000,2000 ${W:-300} 3
gap gn1 10 20000 1 0,300 100 3
# lost and tried of one delay in one run
at_() { sed -n "s/^RESULT: wakegap: $2 us: \([0-9]*\) of \([0-9]*\) lost.*/\1 \2/p" /root/out/$1.txt; }
hot() { r=$1; shift; for d in "$@"; do set_="$(at_ $r $d)"; [ -n "$set_" ] && [ ${set_% *} -ge 3 ] && [ ${set_#* } -le 100 ] && return 0; done; return 1; }
few() { set_="$(at_ $1 $2)"; [ -n "$set_" ] && [ $((${set_% *} * 100)) -le ${set_#* } ]; }
rn_() { for r in gb1 gc1 ga1 gn1 ba1 ba2 ba3 fa1 fa2 fa3; do [ ! -e /root/out/$r.guard ] && grep -a -q '^GATE wakegap-ran PASS$' /root/out/$r.txt || { echo "REPORT gap $r did not run as planned"; return 1; }; done; }
ck "every arm ran as planned" rn_
ck "a delay of 100 to 500 us after the wake loses first jobs (3 in at most 100)" 'hot gb1 100 200 250 300 400 500'
ck "no delay loses at most 1 %" 'few gb1 0'
ck "with the long RLC delay, 300 us loses none and a longer one does" '[ "$(at_ gc1 300 | cut -d" " -f1)" = 0 ] && hot gc1 500 700 800 900 1100'
dmesg >> /root/out/dmesg-all.txt; ck "witness, and 10 runs" 'wit && [ $NR = 10 ] && [ $MB = 0 ] && runs "*[0-9]" 10'
finish gap
