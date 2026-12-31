# at.sh (guest): next71. Is a new graphics queue's first job lost when its wake comes within a millisecond of the allow, and does waiting 2 ms cure it?
#  DECIDED BEFORE THE BOOT. wakeat: a new queue and its first job as the allow begins (-1), then 0 us to 10 ms after it, 20 of each, 220 in all; a time that lost 2 stops.
#  wz: off_min_us 0 (as in next70), 3 runs. Its wakes must really have come within 1 ms, and it must lose at least one job in all, or nothing here is proved.
#  wc: the cure, 3 runs: none of 660 lost, and no wake sooner than 2000 us after the arming.
#  tz, tc: next70's own case, turns on, the first queue after an attach, 6 attaches each. tc: none lost. tz: reported only (it lost 1 of 6 in next68 and next70).
#  ti: turns on, one queue open, a job each 500 ms: GFX must stay allowed off for over half of 6 s (it was 1 ms a time before).
. /root/lib.sh; GATE_N=6; T=0; TO=400
idle2() { sleep 2; }
kv() { kenv hw.atrium_rdna2.$1=$2 >/dev/null; }
kv gfxoff 1; kv gfxoff_cg 1; kv pg_hold 1; PRE=idle2
for r in 1 2 3; do kv off_min_us 0; cl wz$r 0 wakeat; kv off_min_us 2000; cl wc$r 0 wakeat; T=1; cl ti$r 0 gfxpace SI_PACE_US=500000; T=0; done
T=1; PRE=; for r in 1 2 3 4 5 6; do kv off_min_us 0; cl tz$r 0 wakenew SI_WN=1 SI_WN_TIGHT=1; kv off_min_us 2000; cl tc$r 0 wakenew SI_WN=1 SI_WN_TIGHT=1; done; T=0
for a in wz wc; do for r in 1 2 3; do grep -a '^RESULT: wakeat' /root/out/$a$r.txt | sed "s/^RESULT: wakeat:/REPORT arm $a run $r:/"; done; done
for a in tz tc; do for r in 1 2 3 4 5 6; do echo "REPORT arm $a run $r: $(grep -a -c '^RESULT: wakenew: .*: 0 of 1 lost' /root/out/$a$r.txt) of 6 parts without a loss, off_waits $(v $a$r off_waits), resets $(v $a$r gpu_resets)"; done; done
for r in 1 2 3; do echo "REPORT arm ti run $r: wakes $(v ti$r gfxoff_wakes), allowed off $(v ti$r gfxoff_ms) ms"; done
lost_() { sed -n 's/^RESULT: wakeat: \([0-9]*\) of [0-9]* lost, setup 0$/\1/p' /root/out/$1.txt; }
low_() { sed -n "s/^RESULT: wakeat: $2 us: .*off \([0-9]*\) to .*/\1/p" /root/out/$1.txt | sort -n | head -1; }
soon_() { x=$(low_ wz$1 -1); [ -n "$x" ] && [ $x -lt 1000 ] && [ "$(v wz$1 off_waits)" = 0 ] && g wz $1 PASS wakeat-ran && [ ! -e /root/out/wz$1.guard ]; }
ck "the control's wakes really came within 1 ms of the arming, 3 of 3" 'all3 soon_'
s=0; for r in 1 2 3; do x=$(lost_ wz$r); s=$((s + ${x:-0})); done; echo "REPORT arm wz: $s lost in all"
ck "the control counts: without the wait at least one first job is lost" '[ $s -gt 0 ]'
wc_() { clean wc $1 0 && g wc $1 PASS wakeat-ran wakeat && x=$(low_ wc$1 '-*[0-9]*') && [ "${x:-0}" -ge 2000 ] && [ "$(v wc$1 off_waits)" -ge 100 ] && [ "$(v wc$1 gpu_resets)" = 0 ]; }
ck "with the wait none of 220 is lost, and no wake came sooner than 2000 us, 3 of 3" 'all3 wc_'
tc_() { for r in 1 2 3 4 5 6; do clean tc $r 0 && g tc $r PASS wakenew-ran wakenew && [ "$(v tc$r gpu_resets)" = 0 ] || return 1; done; }
ck "turns on, the first queue after an attach: none lost, 6 of 6 attaches" tc_
ti_() { clean ti $1 0 && g ti $1 PASS gfxpace && [ "$(v ti$1 gfxoff_ms)" -ge 3000 ]; }
ck "turns on, a queue open and little to do: GFX is left off for more than half the time, 3 of 3" 'all3 ti_'
dmesg >> /root/out/dmesg-all.txt; ck "witness, and 21 runs" 'wit && [ $NR = 21 ] && [ $MB = 0 ] && runs "*[0-9]" 21'
finish at
