# wake.sh (guest): next74. Does any first job after a wake get lost by the driver that ships (mod-vgq.ko, power saving on by default, RLC power gating never set)?
#  DECIDED BEFORE THE BOOT:
#  ac: the control: next72's module, which sets gating for each allow, at most 3000 wakes 0.1 to 3 ms after the allow, ended by its first loss. It must lose one, or the test sees nothing
#   (1 in 140 to 560 before: none in 3000 by chance in less than 1 run in 200).
#  ws1 (turns off), ws2 (on): wakesoak, 850 wakes each, 0.1 ms to 3 s after the allow, most near 100 to 300 ms. wa: wakeat, 20 at each of 13 set times. wn, wt: wakenew, turns off and on. gj: gfxjob.
#  wk, wkt: wakejob, five kinds of first job after GFX was off, turns off and on; rw: the same after a GPU reset. 3 runs each but ws. None may lose a job.
. /root/lib.sh; GATE_N=6; T=0; TO=1200
use mod-armed.ko; OLD=1; kenv hw.atrium_rdna2.gfxoff=1 >/dev/null; cl ac1 0 wakesoak SI_WA=${AC:-3000} SI_SOAK_US=1000 SI_WA_LOST=1; OLD=; use mod-vgq.ko
kenv -u hw.atrium_rdna2.gfxoff >/dev/null 2>&1
cl ws1 0 wakesoak SI_WA=${WS:-850} SI_SEED=1; T=1; cl ws2 0 wakesoak SI_WA=${WS:-850} SI_SEED=2; T=0
for r in 1 2 3; do cl gj$r 0 gfxjob SI_GFXJOB=2; cl wa$r 0 wakeat; cl wn$r 0 wakenew; cl wk$r 0 wakejob; T=1; cl wt$r 0 wakenew; cl wkt$r 0 wakejob SI_WAKES=4; T=0; PRE=was_reset; cl rw$r 0 wakejob SI_WAKES=2; PRE=; done
for a in ac1 ws1 ws2; do grep -a -E '^RESULT: wakesoak|^wakesoak: lost' /root/out/$a.txt | sed "s/^/REPORT soak $a: /"; done
ck "the control: with gating set for each allow a first job is lost" 'grep -a -q "^RESULT: wakesoak: 1 lost, .* setup 0" /root/out/ac1.txt && grep -a -q "^GATE wakesoak-ran PASS$" /root/out/ac1.txt'
ws_() { p1 ws wakesoak-ran $1 && p1 ws wakesoak $1; }
ck "the soak: 1700 wakes, none lost, turns off and on" 'ws_ 1 && ws_ 2'
wn_() { clean $1 $2 0 && g $1 $2 PASS wakenew-ran wakenew; }
wj_() { clean $1 $2 0 && g $1 $2 PASS wakejob-ran && [ "$(grep -a -c '^RESULT: wakejob: first job after GFX was off, .*: 0 of [1-9][0-9]* failed$' /root/out/$1$2.txt)" = 5 ]; }
rw_() { wj_ rw $1 && [ "$(v rw$1 gpu_resets)" = 1 ]; }
ck "first jobs at set times, on new and kept queues, by turns, and after a GPU reset: none lost, 3 of 3 each" 'all3 o gj gfxjob && all3 p1 wa wakeat && all3 wn_ wn && all3 wn_ wt && all3 wj_ wk && all3 wj_ wkt && all3 rw_'
wakes_; ck "power saving was on in every run of this module: GFX let off and woken, every wake answered, gating never found on" saving
dmesg >> /root/out/dmesg-all.txt; ck "all $NR runs finished, 24 of them, none refused by its guard, each after 12 slots took a queue" '[ $NR = 24 ] && [ $MB = 0 ] && runs "*[0-9]" 24'
ck "witness: no reversal, sleep under a mutex, assert or panic" wit
finish wake
