# park.sh (guest): next68, module mod-park.ko (rdna2-flush-park, the small fix for main), power saving off. A copy queue's close and a VM's, each while
# its TLB flush fails: kept until the GPU reset, given back after it, then a new copy and a new job work, gpu_dead 0. 3 of 3.
. /root/lib.sh; GATE_N=3; cp /root/si-leftover-park /root/si-leftover; T=0; CP=1
use mod-park.ko; for r in 1 2 3; do cl fp$r 0 flushpark; done
for a in fp; do for r in 1 2 3; do echo "REPORT arm $a run $r: $(grep -a '^RESULT: flushpark' /root/out/$a$r.txt)"; done; done
ck "the small fix keeps what a failed flush leaves until a reset, 3 of 3" 'all3 p1 fp flushpark'
ck "all $NR runs finished, 3 of them, none refused by its guard, each after 12 slots took a queue" '[ $NR = 3 ] && [ $MB = 0 ] && runs "*[0-9]" 3'
ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish park
