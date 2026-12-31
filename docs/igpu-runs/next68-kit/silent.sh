# silent.sh (guest): the KIQ is silent for one app's unmap: one GPU reset, the device lives, later jobs land. next58's first client was root's, which the
# injection skips; here it has its own account. ko: power saving off, then all 12 places at once. ki: on, as in next58, then first jobs after a wake.
. /root/lib.sh; GATE_N=3; T=0
reset_seen() { k=0; while [ "$(sysctl -n $N.gpu_resets)" = 0 ]; do k=$((k+1)); [ $k -gt 100 ] && return 1; sleep 0.1; done; sleep 1; }
mute() { SI_LEFT_ONLY=wakefirst SI_MINT=1 timeout 60 /root/si-leftover; reset_seen; }
mute_on() { waits_off && mute; }
for r in 1 2 3; do TT=0x10000 PRE=mute; cl ko$r 0 slots; kenv hw.atrium_rdna2.gfxoff=1 >/dev/null; PRE=mute_on; cl ki$r 0 wakejob SI_WAKES=2; kenv hw.atrium_rdna2.gfxoff=0 >/dev/null; done; TT=0 PRE=
q_() { grep -q '^RESULT: wakefirst: 0$' /root/out/$1$2.pre && [ "$(v $1$2 gpu_resets) $(v $1$2 gpu_dead)" = "1 0" ] && [ "$(grep -a -c 'the KIQ is silent for this unmap' /root/out/$1$2.dmesg)" = 1 ]; }
for a in ko ki; do for r in 1 2 3; do echo "REPORT silent KIQ, $a run $r: $(grep -a '^RESULT: wakefirst' /root/out/$a$r.pre), resets $(v $a$r gpu_resets), dead $(v $a$r gpu_dead)"; done; done
ko_() { q_ ko $1 && p1 ko slots $1; }
ki_() { q_ ki $1 && clean ki $1 0 && g ki $1 PASS wakejob-ran && [ "$(grep -a -c '^RESULT: wakejob: first job after GFX was off, .*: 0 of [1-9][0-9]* failed$' /root/out/ki$1.txt)" = 5 ]; }
ck "a KIQ silent for one unmap: one GPU reset, the device lives, every later job lands; power saving off and on, 3 of 3 each" 'all3 ko_ && all3 ki_'
ck "all $NR client runs finished, none refused by its guard, each after its slots took a queue; the module was the one named" '[ $NR = 6 ] && [ $MB = 0 ] && runs "*[0-9]" $NR'
dmesg >> /root/out/dmesg-all.txt; ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish silent
