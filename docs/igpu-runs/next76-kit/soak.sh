# soak.sh (guest): next76, a cold boot's wakes and some use. DECIDED BEFORE THE BOOT:
#  ws1 (turns off), ws2 (on): wakesoak, 600 wakes each on the driver that ships, 0.1 ms to 3 s after the allow, most near 100 to 300 ms. None may lose its first job.
#  Then use, turns on, 3 times each: td, two apps drawing by turns, 150 draws, each exact; ts, three clients sharing by turns; tc, the same for compute;
#  and tp once: an app that draws every 500 ms for a minute, each draw a wake.
#  The control comes last, so that nothing but the shipping driver ran since the power-off: ac, next72's module, which sets gating for each allow, at most 3000 wakes,
#  ended by its first loss. It must lose one, or the test sees nothing. Everything ends at the first fault, and nothing runs after a STOP.
. /root/lib.sh; GATE_N=7; TO=1200
kenv -u hw.atrium_rdna2.gfxoff >/dev/null 2>&1
on_() { [ -z "$STOPPED" ] && [ ! -e /root/stop ]; }
u_() { ! on_ || { cl "$@"; stop_ $1 || :; }; }
T=0; u_ ws1 0 wakesoak SI_WA=${WS:-600} SI_WA_LOST=1 SI_SEED=${SEED:?}
T=1; u_ ws2 0 wakesoak SI_WA=${WS:-600} SI_WA_LOST=1 SI_SEED=$((SEED + 1))
for r in 1 2 3; do u_ td$r 0 turndraw $F; u_ ts$r 0 turnshare $F; u_ tc$r 0 turncomporder $F; done
u_ tp1 0 gfxpace SI_PACE_US=500000 SI_PACE_S=${PS:-60}; T=0
wakes_; saving && SV=1 || SV=0
! on_ || { use mod-armed.ko; OLD=1; kenv hw.atrium_rdna2.gfxoff=1 >/dev/null; cl ac1 0 wakesoak SI_WA=${AC:-3000} SI_SOAK_US=1000 SI_WA_LOST=1; OLD=; use mod-vgq.ko; }
for a in ws1 ws2 ac1; do grep -a -E '^RESULT: wakesoak|^wakesoak: lost' /root/out/$a.txt | sed "s/^/REPORT soak $a: /"; done
for a in td1 td2 td3 ts1 ts2 ts3 tc1 tc2 tc3 tp1; do grep -a '^RESULT' /root/out/$a.txt | cut -c1-200 | sed "s/^/REPORT use $a: /"; done
z_() { [ "$(v $1 allow_ping_fails) $(v $1 gpu_resets) $(v $1 gpu_dead) $(v $1 pg_found)" = "0 0 0 0" ]; }
ws_() { p1 ws wakesoak-ran $1 && p1 ws wakesoak $1 && z_ ws$1; }
ck "the soak: 1200 wakes, none lost, no give-up, no reset, every ping before an allow answered, gating never found on, turns off and on" 'ws_ 1 && ws_ 2'
us_() { clean td $1 0 && g td $1 PASS turndraw-exact turndraw-order turndraw-switches && z_ td$1 && clean ts $1 0 && ! grep -a -q "^GATE .* FAIL$" /root/out/ts$1.txt && z_ ts$1 &&
  clean tc $1 0 && ! grep -a -q "^GATE .* FAIL$" /root/out/tc$1.txt && z_ tc$1; }
ck "use by turns: every draw exact, both kinds shared in order, no reset, 3 of 3" 'all3 us_'
ck "an app that draws twice a second: every job ran, each after a wake (at least 8 of 10)" 'p1 tp gfxpace 1 && z_ tp1 && [ "$(v tp1 gfxoff_wakes)" -ge $((${PS:-60} * 16 / 10)) ]'
ck "power saving was on in all 12: GFX let off and woken, every wake answered" '[ $SV = 1 ]'
ck "the control: with gating set for each allow a first job is lost" 'grep -a -q "^RESULT: wakesoak: 1 lost, .* setup 0" /root/out/ac1.txt && grep -a -q "^GATE wakesoak-ran PASS$" /root/out/ac1.txt'
dmesg >> /root/out/dmesg-all.txt; ck "all 13 runs finished, none refused by its guard, each after 12 slots took a queue" '[ $NR = 13 ] && [ $MB = 0 ] && runs "*[0-9]" 13'
ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish soak
