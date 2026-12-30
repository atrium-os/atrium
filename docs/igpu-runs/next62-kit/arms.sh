# arms.sh (guest): next61. Why a second graphics queue does not run with clock and RLC power gating both on (next59), and which cure does.
#  DECIDED BEFORE THE BOOT. next59: its job is fetched, then PFP and ME stand on INDIRECT_BUFFER. CP_STALLED_STAT1 0xc00 is in ordinary hangs too, so it is
#  not the constant engine. gfxjob, on fresh attaches: a queue kept open, a new queue on the same VM, a new VM and queue; 2 rounds each, a second apart.
#  - ip: the probe (gfxoff_test 8): the VMID's hub context, SH_MEM and any latched fault at the stall, for comparison with what was written; then its TLB
#    flushed, the context written again, SH_MEM again, safe mode, and gating off piece by piece, until the job lands. The FIRST step that helps names it.
#  - on: the control, must fail. sf (0x10): map and unmap in RLC safe mode. un (0x20): no gating while no graphics queue is mapped. cx (0x40): every VMID's hub context
#    written again and flushed before each graphics map, and the queue's own once more before its first job. gfxjob and hangclose.
#    An arm that is 3 of 3 in both is a cure. If a new VM alone fails and a new queue on the same VM runs, it is the VM's state.
. /root/lib.sh; GATE_N=4; use mod-trial.ko; cp /root/si-leftover-trial /root/si-leftover
arm() { kenv hw.atrium_rdna2.gfxoff=1 >/dev/null; kenv hw.atrium_rdna2.gfxoff_cg=1 >/dev/null; kenv hw.atrium_rdna2.gfxoff_test=$1 >/dev/null; }
idle2() { sleep 2; }
T=0 PRE=idle2; arm 8; for r in 1 2 3; do cl ip$r 0 gfxjob SI_GFXJOB=2; done
echo "== the probe"; grep -a 'ibprobe' /root/out/dmesg-all.txt | sed 's/^atrium_gpu_amd_rdna20: //' | cut -c1-600
awk '/gfxoff: test 0x/ {d = 0} /ibprobe: (LANDED|NOTHING)/ && !d {d = 1; x = $0; sub(/.*ibprobe: /, "", x); print "REPORT probe: " x}' /root/out/dmesg-all.txt
for r in 1 2 3; do for a in on:0 sf:16 un:32 cx:64; do arm ${a#*:}; cl gj${a%:*}$r 0 gfxjob SI_GFXJOB=2; cl hc${a%:*}$r 0 hangclose; done; done
for a in on sf un cx; do for m in gj:gfxjob hc:hangclose; do p=0; for r in 1 2 3; do grep -a -q "si_leftover ${m#*:}: PASS" /root/out/${m%:*}$a$r.txt && p=$((p+1)); done; echo "REPORT arm $a: ${m#*:} ran on in $p of 3"; done
  for r in 1 2 3; do grep -a '^RESULT: gfxjob: a' /root/out/gj$a$r.txt | sed "s/^RESULT:/REPORT arm $a run $r:/"; done; done
on_() { grep -a -q '^GATE gfxjob FAIL' /root/out/gjon$1.txt; }
ck "control: with everything on the second queue fails, 3 of 3" 'all3 on_'
cx_() { [ "$(grep -a -c "written again before the map" /root/out/dmesg-all.txt)" -ge 6 ] && [ "$(grep -a -c "before its queue.s first job" /root/out/dmesg-all.txt)" -ge 6 ] && [ "$(grep -a -c "ibprobe: baseline" /root/out/dmesg-all.txt)" -ge 3 ]; }
ck "the baseline was read on each probe run, and the context arm did write the contexts" cx_
ck "all $NR runs finished, 27 of them, none refused by its guard, each after 12 slots took a queue" '[ $NR = 27 ] && [ $MB = 0 ] && runs "*[0-9]" 27'
ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish arms
