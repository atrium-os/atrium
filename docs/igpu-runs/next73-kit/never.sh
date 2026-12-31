# never.sh (guest): next73. GFXOFF with RLC power gating never armed (kenv pg_never): is any new graphics queue's first job lost?
#  DECIDED BEFORE THE BOOT. wakegap: each wake is a new queue's, its first job sent at once. n1-3: 1200 wakes each, half with 300 us between the ping and the clear: with
#  gating armed that delay lost every one (next72). PASS: 3600 wakes (at most 5 % left out, where another wake came too), none lost, gating armed 0 times.
#  0 of 3600 means fewer than 1 in 1200 (0.083 %), with 95 % confidence; armed it was about 0.7 % (18 of 2604).
#  bc: the control, armed, as shipped, 1000 wakes: it must lose at least 1 (at 0.7 % none would come by chance about once in 1000 runs), or the run does not count.
#  bp: armed, the SMU polled each 10 us as in n1-3, 300 wakes: how long the SMU's OK takes, to compare. As long without gating armed: GFX was really down. Reported.
#  RLC_GPM_STAT before and after the clear is counted for every wake. Is 0x140016 after it seen only on the lost ones? Reported.
. /root/lib.sh; GATE_N=4; T=0; TO=900
kv() { kenv hw.atrium_rdna2.$1=$2 >/dev/null; }
kv gfxoff 1; kv gfxoff_cg 1; kv pg_hold 1; kv off_min_us 2000; kv pg_delay 20000
poll() { sysctl $N.smu_poll_us=$PO >/dev/null; [ "$(sysctl -n $N.smu_poll_us)" = $PO ]; }
gap() { a=$1; kv pg_never $2; PO=$3; PRE=poll; cl $a 0 wakegap SI_GAPS=$4 SI_WA=$5 SI_WA_LOST=$6
  grep -a -E '^RESULT: wakegap|^wakegap: lost' /root/out/$a.txt | sed "s/^RESULT: wakegap:/REPORT gap $a:/; s/^wakegap: lost/REPORT gap $a: LOST/"; }
gap bc1 0 0 0 1000 4
for r in 1 2 3; do gap n$r 1 10 0,300 600 2; done
gap bp1 0 10 0 300 2
# lost and tried of one run, and of one delay in it
sum_() { sed -n 's/^RESULT: wakegap: \([0-9]*\) of \([0-9]*\) lost, .*/\1 \2/p' /root/out/$1.txt; }
at_() { sed -n "s/^RESULT: wakegap: $2 us: \([0-9]*\) of \([0-9]*\) lost.*/\1 \2/p" /root/out/$1.txt; }
none() { for r in 1 2 3; do for d in 0 300; do set_="$(at_ n$r $d)"; [ "${set_% *}" = 0 ] && [ ${set_#* } -ge 570 ] && grep -a -q '^GATE wakegap PASS$' /root/out/n$r.txt || { echo "REPORT gap n$r: $d us: lost and tried: $set_"; return 1; }; done; done; }
ck "gating never armed: 3 times 600 wakes each at 0 and 300 us, less at most 5 %, no first job lost" none
ctl_() { set_="$(sum_ bc1)"; echo "REPORT gap control: lost and tried: $set_"; [ "${set_% *}" -ge 1 ] && grep -a -q '^GATE wakegap-ran PASS$' /root/out/bc1.txt; }
ck "the armed control lost at least one" ctl_
off_() { for r in n1 n2 n3; do [ "$(v $r pg_ons)" = 0 ] && [ "$(v $r gfxoff_allows)" -ge 1140 ] || return 1; done; [ "$(v bc1 pg_ons)" -ge 1 ] && [ "$(v bp1 pg_ons)" -ge 1 ]; }
ck "the setting took: gating armed 0 times in n1-3, and armed in both others" off_
dmesg >> /root/out/dmesg-all.txt; ck "witness, and 5 runs" 'wit && [ $NR = 5 ] && [ $MB = 0 ] && runs "*[0-9]" 5'
finish never
