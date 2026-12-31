# power.sh (guest): next70. Does GFXOFF save power? gfxoff 0 (a) and 1 (b) by turns, 3 times each, a fresh attach an arm, 330 s; the host drops the first
# 30 s of each. i: the client node up and nothing using it. p: one kept graphics queue, a small job each 16 ms. The host has the watts (powerlog.sh, power.py);
# here only that each arm was what it says: gfxoff_ms, allows, every job ran. The order is a b, b a, a b, so that a slow drift does not look like a saving.
. /root/lib.sh; GATE_N=4; T=0; S=${ARM_S:-330}; TO=$((S + 60))
rest() { q=0; while [ $q -lt $S ]; do sleep 10; q=$((q+10)); sysctl $N.power_sample=1 >/dev/null; done; }
arm() { kenv hw.atrium_rdna2.gfxoff=$2 >/dev/null; PRE=mark0; case $1 in i) PRE=idle0;; esac; A=$1$3$4; M0=slots; [ $1 = p ] && M0=gfxpace
  cl $A 0 $M0 SI_PACE_US=16000 SI_PACE_S=$S; echo "ARM $1 $3 $4 $(cat /root/out/$A.t0) $(($(cat /root/out/$A.t0) + S)) gfxoff_ms $(v $A gfxoff_ms) allows $(v $A gfxoff_allows)"; }
mark0() { date +%s > /root/out/$A.t0; }
# Idle: the rest is before the test's own work, which then shows that GFX still runs.
idle0() { mark0; rest; }
# l: first, does what the host measures see this GPU at all? gfxoff 0, one attach: at rest (a) and with the vector units busy (b), 60 s each, 3 times.
smu() { dmesg | grep -a 'smu: metrics' | tail -5 > /root/out/$1.smu; }
loads() { for lr in 1 2 3; do echo "ARM l a $lr $(date +%s) $(($(date +%s) + L))" >> /root/out/loads.arms; q=0; while [ $q -lt $L ]; do sleep 10; q=$((q+10)); sysctl $N.power_sample=1 >/dev/null; done; smu la$lr
    echo "ARM l b $lr $(date +%s) $(($(date +%s) + L))" >> /root/out/loads.arms; SI_LEFT_ONLY=gpuload SI_LOAD_S=$((L + 5)) timeout $((L + 60)) /root/si-leftover > /root/out/load$lr.gl 2>&1 & q=0; while [ $q -lt $L ]; do sleep 10; q=$((q+10)); sysctl $N.power_sample=1 >/dev/null; done; smu lb$lr; wait; done; }
L=${LOAD_S:-60}; kenv hw.atrium_rdna2.gfxoff=0 >/dev/null; PRE=loads; cl ld1 0 slots; PRE=; cat /root/out/loads.arms
for lr in 1 2 3; do echo "REPORT power load $lr: $(grep -a '^RESULT: gpuload' /root/out/load$lr.gl)"; done
for fam in i p; do for o in "1 0:a 1:b" "2 1:b 0:a" "3 0:a 1:b"; do set -- $o; r=$1; for ax in $2 $3; do arm $fam ${ax%:*} ${ax#*:} $r; done; done; done
l_() { grep -a -q '^GATE gpuload PASS' /root/out/load$1.gl; }
ck "the load ran, 3 of 3" 'all3 l_ && p1 ld slots 1'
i_() { [ "$(v ib$1 gfxoff_ms)" -ge $((S * 900)) ] && [ "$(v ia$1 gfxoff_allows)" = 0 ] && p1 ia slots $1 && p1 ib slots $1; }
ck "idle: GFXOFF allowed for 90 % of the arm with it on, never with it off, and all 12 places run after, 3 of 3" 'all3 i_'
p_() { p1 pa gfxpace $1 && p1 pb gfxpace $1 && [ "$(v pa$1 gfxoff_allows)" = 0 ] && [ "$(v pb$1 pg_ons)" -ge 1 ]; }
ck "a job each 16 ms: every one ran, 3 of 3 each" 'all3 p_'
dmesg >> /root/out/dmesg-all.txt; ck "witness, and 13 runs" 'wit && [ $NR = 13 ] && [ $MB = 0 ] && runs "*[0-9]" 13'
finish power
