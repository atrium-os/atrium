# split.sh (guest): next63. next62 cured the second graphics queue's fault (gfxoff=1) by writing the hub contexts again and flushing them,
# before the graphics map (point 1, every VMID in use) and before the queue's first job (point 2, its own VMID). Which part does it?
#  DECIDED BEFORE THE BOOT. gfxjob on a fresh attach each: a queue kept open, a new queue on the same VM, a new VM and queue; 3 runs an arm.
#  The run counts only if on (nothing) fails 3 of 3 and cx (next62's cure, now without its log lines) passes 3 of 3.
#  fl flush only; wr write only; f1 flush at point 1 only; f2 at point 2 only; l2 the GFX hub's L2 only; ot at point 2, every VMID but the job's (so VMID 0, the kernel's).
#  dl waits as long as cx took at each point, and does nothing. 3 of 3 rules the guess out: it is time, not translation state.
#  rd only reads the contexts. 3 of 3: any access of the hub will do (a wake), not the flush.
#  rg base and flush from the ring, by the PFP, before every job, as amdgpu does. 3 of 3 in gfxjob and hangclose: the shape of the lasting fix.
#  An arm that passes 1 or 2 of 3 is no cure and says nothing else. ot 3 of 3: the stale state is not the job's own VMID's.
#  ip: the probe with the CPF's stall register; bit 9 of "stalled" (GFX_UTCL1_WAITING_ON_TRANS) set at the stall and not in the baseline: the fetch
#  waits for a translation. Clear: it does not, and the guess needs another reading.
. /root/lib.sh; GATE_N=6; T=0
idle2() { sleep 2; }
kv() { kenv hw.atrium_rdna2.$1=$2 >/dev/null; }
kv gfxoff 1; kv gfxoff_cg 1; PRE=idle2
arm() { kv gfxoff_test $1; kv gfxoff_act $2; kv gfxoff_at $3; }
most() { cat /root/out/cx?.txt | sed -n "s/^$N.ga_us$1: //p" | sort -n | tail -1; }
arm 8 0 0; for r in 1 2; do cl ip$r 0 gfxjob SI_GFXJOB=2; done
for r in 1 2 3; do
  for a in on:0:0 cx:3:3 fl:2:3 wr:1:3 dl:8:3 rd:16:3 f1:2:1 f2:2:2 l2:4:3 ot:34:2 rg:64:0; do n=${a%%:*}; x=${a#*:}
    [ $n = dl ] && { D1=$(most 1) D2=$(most 2); kv gfxoff_act_d1 $((${D1:-0} + 5)); kv gfxoff_act_d2 $((${D2:-0} + 5)); }
    arm 0 ${x%:*} ${x#*:}; cl $n$r 0 gfxjob SI_GFXJOB=2; done
  arm 0 3 3; cl hcx$r 0 hangclose; arm 0 64 0; cl hrg$r 0 hangclose
done
echo "== the probe"; grep -a 'ibprobe' /root/out/dmesg-all.txt | sed 's/^atrium_gpu_amd_rdna20: //' | cut -c1-600
score() { p=0; for r in 1 2 3; do grep -a -q "si_leftover $2: PASS" /root/out/$1$r.txt && p=$((p+1)); done; echo $p; }
for a in on cx fl wr dl rd f1 f2 l2 ot rg; do w=; [ $a = ot ] && w=" (flushes VMID 0 only; 3 of 3: the stale state is the kernel's, the ring or MQD fetch, not the IB's VM)"; echo "REPORT arm $a$w: gfxjob $(score $a gfxjob) of 3; acted $(for r in 1 2 3; do v $a$r ga_n; done | tr '\n' ' ')times; us at the map and the job: $(for r in 1 2 3; do echo "$(v $a$r ga_us1)/$(v $a$r ga_us2)"; done | tr '\n' ' ')"
  for r in 1 2 3; do echo "REPORT arm $a run $r: $(grep -a '^RESULT: gfxjob: a' /root/out/$a$r.txt | sed 's/^RESULT: gfxjob: //; s/ ran, then/,/' | tr '\n' ';')"; done; done
[ $(score cx gfxjob) = 3 ] || echo "REPORT arm cx is under 3 of 3: the cure needed its log lines' time or reads: read dl and rd"
for a in hcx hrg; do echo "REPORT arm $a: hangclose $(score $a hangclose) of 3"; done
onf_() { grep -a -q '^GATE gfxjob FAIL' /root/out/on$1.txt; }
ck "the run counts: with nothing done the second queue fails, 3 of 3" '[ $(score on gfxjob) = 0 ] && all3 onf_'
ck "the run counts: next62's cure holds without its log lines, 3 of 3" '[ $(score cx gfxjob) = 3 ]'
act_() { [ "$(v on$1 ga_n)" = 0 ] && for a in cx fl wr dl rd f1 f2 l2 ot rg hcx hrg; do [ "$(v $a$1 ga_n)" -gt 0 ] || { echo "$a$1 did nothing"; return 1; }; done; }
ck "every arm did act, and the control did not" 'all3 act_'
dl_() { [ "$(v dl$1 ga_us1)" -ge "$(v cx$1 ga_us1)" ] && [ "$(v dl$1 ga_us2)" -ge "$(v cx$1 ga_us2)" ]; }
ck "the delay was at least as long as the cure took, at both points" 'all3 dl_'
ck "all $NR runs finished, 41 of them, none refused by its guard, each after 12 slots took a queue" '[ $NR = 41 ] && [ $MB = 0 ] && runs "*[0-9]" 41'
ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish split
