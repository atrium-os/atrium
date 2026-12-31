# silent.sh (guest): the KIQ is silent for one app's unmap: one GPU reset, the device lives, later jobs land. next58's first client was root's, which the
# injection skips; here it has its own account. ko: power saving off, then all 12 places at once. ki: on, as in next58, then first jobs after a wake.
# kd (next70): silent from an allow on, while nothing runs, so that only the ping before the allow can see it. One reset, no one charged, no device lost,
# the first jobs after later wakes land. Without that ping the next wake's would be lost, and the device (lost.sh).
. /root/lib.sh; GATE_N=4; T=0; kenv hw.atrium_rdna2.gfxoff=0 >/dev/null
reset_seen() { k=0; while [ "$(sysctl -n $N.gpu_resets)" = 0 ]; do k=$((k+1)); [ $k -gt 100 ] && return 1; sleep 0.1; done; sleep 1; }
mute() { SI_LEFT_ONLY=wakefirst SI_MINT=1 timeout 60 /root/si-leftover; reset_seen; }
mute_on() { waits_off && mute; }
for r in 1 2 3; do TT=0x10000 PRE=mute; cl ko$r 0 slots; kenv hw.atrium_rdna2.gfxoff=1 >/dev/null; PRE=mute_on; cl ki$r 0 wakejob SI_WAKES=2; kenv hw.atrium_rdna2.gfxoff=0 >/dev/null; done
kenv hw.atrium_rdna2.gfxoff=1 >/dev/null; for r in 1 2 3; do TT=0x20000 PRE=mute_on; cl kd$r 0 wakejob SI_WAKES=2; done; TT=0 PRE=
kd_() { grep -q '^RESULT: wakefirst: 0$' /root/out/kd$1.pre && [ "$(v kd$1 gpu_resets) $(v kd$1 gpu_dead) $(v kd$1 allow_ping_fails) $(v kd$1 reset_charges)" = "1 0 1 0" ] && clean kd $1 0 && g kd $1 PASS wakejob-ran &&
  [ "$(grep -a -c '^RESULT: wakejob: first job after GFX was off, .*: 0 of [1-9][0-9]* failed$' /root/out/kd$1.txt)" = 5 ] && [ "$(v kd$1 gfxoff_wakes)" -ge 10 ] && grep -a -q 'the KIQ is silent until a GPU reset' /root/out/kd$1.dmesg; }
for r in 1 2 3; do echo "REPORT silent KIQ, kd run $r: resets $(v kd$r gpu_resets), dead $(v kd$r gpu_dead), allow_ping_fails $(v kd$r allow_ping_fails), charges $(v kd$r reset_charges), wakes $(v kd$r gfxoff_wakes), allow_pings $(v kd$r allow_pings) of $(v kd$r gfxoff_allows) allows"; done
ck "a KIQ silent while idle is found before the allow: one GPU reset, no one charged, the device lives, wakes go on, 3 of 3" 'all3 kd_'
q_() { grep -q '^RESULT: wakefirst: 0$' /root/out/$1$2.pre && [ "$(v $1$2 gpu_resets) $(v $1$2 gpu_dead)" = "1 0" ] && [ "$(grep -a -c 'the KIQ is silent for this unmap' /root/out/$1$2.dmesg)" = 1 ]; }
for a in ko ki; do for r in 1 2 3; do echo "REPORT silent KIQ, $a run $r: $(grep -a '^RESULT: wakefirst' /root/out/$a$r.pre), resets $(v $a$r gpu_resets), dead $(v $a$r gpu_dead)"; done; done
ko_() { q_ ko $1 && p1 ko slots $1; }
ki_() { q_ ki $1 && clean ki $1 0 && g ki $1 PASS wakejob-ran && [ "$(grep -a -c '^RESULT: wakejob: first job after GFX was off, .*: 0 of [1-9][0-9]* failed$' /root/out/ki$1.txt)" = 5 ]; }
ck "a KIQ silent for one unmap: one GPU reset, the device lives, every later job lands; power saving off and on, 3 of 3 each" 'all3 ko_ && all3 ki_'
ck "all $NR client runs finished, none refused by its guard, each after its slots took a queue; the module was the one named" '[ $NR = 9 ] && [ $MB = 0 ] && runs "*[0-9]" $NR'
dmesg >> /root/out/dmesg-all.txt; ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish silent
