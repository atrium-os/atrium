# gate.sh (guest): next59. Why a graphics ring is not read with GFXOFF on, and the two fixes of next58's faults.
#  DECIDED BEFORE THE BOOT. next58: with gfxoff=1 a graphics queue's first job after the preamble was never read (killsib: rptr 957 of 997),
#  a killed one's ring was stuck, and after a GPU reset not even the preamble was read (0 of 957).
#  - pj, pr: the probe (gfxoff_test 8). On a ring that is not read: the registers, then the same doorbell again, RLC safe mode, the write pointer by
#    register, then coarse clock gating, memory sleep, all clock gating and power gating off, one after another, until it is read.
#  - gj, hc: graphics alone after idle (no compute, no kill) and hangclose, 3 runs an arm: on (everything), cg0 (no clock gating), pg0 (no RLC power
#    gating), na (AllowGfxOff never sent), off (gfxoff=0, the control). These COUNT: which arms run on names the cause. Only the control gates.
#  - dn, do: draws by turns after a GPU reset, gating after the preamble (the fix, gates 3 of 3) and before it (next58's order, once, must fail).
#  - gmc 6: the driver's own dead-ranges test, now off the KIQ's queue: 5 kinds, 3 of 3.
. /root/lib.sh; GATE_N=6
arm() { kenv hw.atrium_rdna2.gfxoff=$1 >/dev/null; kenv hw.atrium_rdna2.gfxoff_cg=$2 >/dev/null; kenv hw.atrium_rdna2.gfxoff_test=$3 >/dev/null; }
idle2() { sleep 2; }
T=0
PRE=idle2; arm 1 1 8; for r in 1 2; do cl pj$r 0 gfxjob SI_GFXJOB=2; done
PRE=was_reset; arm 1 1 8; cl pr1 0 gfxjob SI_GFXJOB=2; arm 1 1 12; cl pr2 0 gfxjob SI_GFXJOB=2
probes() { for f in /root/out/dmesg-all.txt; do grep -a 'gqprobe' $f | sed 's/^atrium_gpu_amd_rdna20: //' | cut -c1-600; done; }
echo "== the probe"; probes
# A probe leaves gating partly off, so only the first one of each attach counts, and nothing else of those attaches does (pj and pr gate nothing).
awk '/gfxoff: test 0x/ {t = $0; sub(/.*test /, "", t); d = 0} /gqprobe.*(READ after|NOTHING HELPED)/ && !d {d = 1; x = $0; sub(/.*gqprobe: /, "", x); print "REPORT probe, test " t ": " x}' /root/out/dmesg-all.txt
PRE=was_reset T=1; arm 1 1 0; for r in 1 2 3; do cl dn$r 0 turndraw $F; done; arm 1 1 4; cl do1 0 turndraw $F
T=0 PRE=idle2
for r in 1 2 3; do
  arm 0 1 0; cl gjoff$r 0 gfxjob SI_GFXJOB=2; cl hcoff$r 0 hangclose
  arm 1 1 0; cl gjon$r 0 gfxjob SI_GFXJOB=2; cl hcon$r 0 hangclose
  arm 1 0 0; cl gjcg$r 0 gfxjob SI_GFXJOB=2; cl hccg$r 0 hangclose
  arm 1 1 1; cl gjpg$r 0 gfxjob SI_GFXJOB=2; cl hcpg$r 0 hangclose
  arm 1 1 2; cl gjna$r 0 gfxjob SI_GFXJOB=2; cl hcna$r 0 hangclose
done
PRE=; arm 0 1 0; kenv hw.atrium_rdna2.turns=0 >/dev/null; kenv hw.atrium_rdna2.turns_test=0 >/dev/null
dr() { attach $2 6 0; SI_LEFT_ONLY=deadcheck SI_DEAD_WANT=$3 timeout 60 /root/si-leftover > /root/out/dead-$1.dc 2>&1; echo "exit $?" >> /root/out/dead-$1.dc
  dmesg | grep -a -E 'hq: (dead ranges|B reset alone|a stop with|inject)|queue check \(stage 5b\)|KIQ fence' >> /root/out/dead-$1.dc; detach; }
for r in 1 2 3; do dr new$r 0 287; dr race$r 0x400000 287; dr late$r 0xC00000 266; dr widen$r 0x100000 285; dr none$r 0x200000 282; done
for a in off on cg pg na; do for m in gj:gfxjob hc:hangclose; do p=0; for r in 1 2 3; do grep -a -q "si_leftover ${m#*:}: PASS" /root/out/${m%:*}$a$r.txt && p=$((p+1)); done
  echo "REPORT arm $a: ${m#*:} ran on in $p of 3; stuck or unread rings: $(cat /root/out/${m%:*}$a[123].dmesg | grep -a -c 'is stuck\|did not read')"; done; done
ho_() { o gjoff gfxjob $1 && o hcoff hangclose $1; }
ck "control, gfxoff off: graphics alone and hangclose, 3 of 3" 'all3 ho_'
dn_() { clean dn $1 0 && g dn $1 PASS turndraw-exact turndraw-order turndraw-switches; }
ck "fix: draws by turns after a GPU reset, gating after the preamble, 3 of 3" 'all3 dn_'
ck "its control, gating first, fails" 'grep -a -q "^GATE turndraw-exact FAIL" /root/out/do1.txt'
dd_() { for a in new race late widen none; do grep -a -q '^GATE deadcheck PASS$' /root/out/dead-$a$1.dc && grep -a -q '^exit 0$' /root/out/dead-$a$1.dc || { echo "dead-$a$1"; return 1; }; done; }
ck "fix: dead ranges (gmc 6) off the KIQ's queue, 5 kinds, 3 of 3" 'all3 dd_'
ck "all $NR runs finished, 38 of them, none refused by its guard, each after 12 slots took a queue" '[ $NR = 38 ] && [ $MB = 0 ] && runs "*[0-9]" 38'
ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish gate
