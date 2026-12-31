#!/bin/sh
# quick.sh (guest): GFXOFF off, by kenv: it is on by default now. The new queue setup on this module for the first time, so a setup fault shows here and costs a few minutes.
#  - slots: all 12 compute places run a job at once, one more is refused, one given back works again.
#  - idlejob: kernel jobs after idle gaps of 0.1 ms to 1 s with RLC power gating off: every fence lands and GDS keeps its word. Its
#    control (SI_IDLE_BAD=1) must fail idlejob-kept, or the check proves nothing.
. /root/lib.sh; GATE_N=5; T=0; kenv hw.atrium_rdna2.gfxoff=0 >/dev/null
for r in 1 2 3; do
  cl qs$r 0 slots
  [ $r = 1 ] && [ ! -s /root/out/qs1.slots ] && { cat /root/out/qs1.txt; tail -60 /root/out/dmesg-all.txt; echo 'VGQ: FAIL, stopped: the slot check did not take 12 queues'; exit 1; }
  cl qi$r 0 idlejob
done
cl qb1 0 idlejob SI_IDLE_N=3 SI_IDLE_BAD=1
ck "all 12 compute places at once, and no 13th, 3 of 3" 'all3 p1 qs slots'
qi_() { clean qi $1 0 && g qi $1 PASS idlejob-off idlejob-landed idlejob-kept; }
for r in 1 2 3; do grep -a '^RESULT: idlejob: (' /root/out/qi$r.txt | sed "s/^RESULT:/REPORT run $r:/"; done
ck "jobs after idle gaps, power gating off: every one lands and GDS keeps its word, 3 of 3" 'all3 qi_'
ck "its control fails" 'clean qb 1 0 && g qb 1 PASS idlejob-landed && g qb 1 FAIL idlejob-kept'
km_() { [ "$(v qs$1 hq_maps)" -ge 25 ] && [ "$(v qs$1 hq_unmaps)" -ge 25 ]; }
for r in 1 2 3; do echo "REPORT queues by the KIQ, run $r: $(v qs$r hq_maps) maps, slowest $(v qs$r hq_map_us) us; $(v qs$r hq_unmaps) unmaps, slowest $(v qs$r hq_unmap_us) us"; done
ck "the KIQ mapped and unmapped them (12 at attach, 13 in the test, at least), and never failed to" 'all3 km_ && ! grep -a -q -E "UNMAP_QUEUES failed|not active after|KIQ fence .* missing" /root/out/dmesg-all.txt'
dmesg >> /root/out/dmesg-all.txt; ck "witness, and 7 runs" 'wit && [ $NR = 7 ] && [ $MB = 0 ]'
finish quick
