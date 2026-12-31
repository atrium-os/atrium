# soak.sh (guest): next75, a cold boot's wakes. DECIDED BEFORE THE BOOT:
#  ws1 (turns off), ws2 (on): wakesoak, 850 wakes each on the driver that ships, 0.1 ms to 3 s after the allow, most near 100 to 300 ms. None may lose its first job.
#  The control comes last, so that nothing but the shipping driver ran since the power-off: ac, next72's module, which sets gating for each allow, at most 3000 wakes,
#  ended by its first loss. It must lose one, or the test sees nothing. The soak ends at its first loss, and nothing runs after a STOP.
. /root/lib.sh; GATE_N=5; TO=1200
kenv -u hw.atrium_rdna2.gfxoff >/dev/null 2>&1
on_() { [ -z "$STOPPED" ] && [ ! -e /root/stop ]; }
T=0; cl ws1 0 wakesoak SI_WA=${WS:-850} SI_WA_LOST=1 SI_SEED=${SEED:-3}; stop_ ws1 || :
! on_ || { T=1; cl ws2 0 wakesoak SI_WA=${WS:-850} SI_WA_LOST=1 SI_SEED=$((${SEED:-3} + 1)); T=0; stop_ ws2 || :; }
wakes_; saving && SV=1 || SV=0
! on_ || { use mod-armed.ko; OLD=1; kenv hw.atrium_rdna2.gfxoff=1 >/dev/null; cl ac1 0 wakesoak SI_WA=${AC:-3000} SI_SOAK_US=1000 SI_WA_LOST=1; OLD=; use mod-vgq.ko; }
for a in ws1 ws2 ac1; do grep -a -E '^RESULT: wakesoak|^wakesoak: lost' /root/out/$a.txt | sed "s/^/REPORT soak $a: /"; done
ws_() { p1 ws wakesoak-ran $1 && p1 ws wakesoak $1 && [ "$(v ws$1 allow_ping_fails) $(v ws$1 gpu_resets) $(v ws$1 gpu_dead) $(v ws$1 pg_found)" = "0 0 0 0" ]; }
ck "the soak: 1700 wakes, none lost, no give-up, no reset, every ping before an allow answered, gating never found on, turns off and on" 'ws_ 1 && ws_ 2'
ck "power saving was on in both: GFX let off and woken, every wake answered" '[ $SV = 1 ]'
ck "the control: with gating set for each allow a first job is lost" 'grep -a -q "^RESULT: wakesoak: 1 lost, .* setup 0" /root/out/ac1.txt && grep -a -q "^GATE wakesoak-ran PASS$" /root/out/ac1.txt'
dmesg >> /root/out/dmesg-all.txt; ck "all 3 runs finished, none refused by its guard, each after 12 slots took a queue" '[ $NR = 3 ] && [ $MB = 0 ] && runs "*[0-9]" 3'
ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish soak
