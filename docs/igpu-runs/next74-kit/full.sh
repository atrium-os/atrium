#!/bin/sh
# full.sh (guest): next44's set but for its GFXOFF runs (on.sh has those). What was decided for it:
# MANIFEST.md5 and the reviewed commit). 3 runs a case, each on a fresh attach. gfx=1, excl=1, gfx_share=0.
#  DECIDED BEFORE THE BOOT:
#  - A control that does not fire fails the verdict: the check beside it then proves nothing.
#  - turnstate SKIP (that part does not stay even within one account) fails the state check, and is said so, not read as a pass.
#  - The latch control (turns_test 0x200) is REPORTED and gates nothing: what a latched fault does to the next job is not known.
#  - turn_overlap and turn_foreign read 0 after every run with turns on. The constant engine runs (next40: with it halted the CP
#    reads no ring); its RAM is cleared between owners, turns on or off. Halted again on purpose (ht, the last runs) nothing may draw. No switch sequence is written with turns off.
#  - GDS by its registers: whether a client reaches it is REPORTED (either answer is a result). That its word outlives a handover
#    without clean_gds, and does not with it, is checked by root's own reads, reachable or not.
#  - If turndummy-written passes (a draw's store does reach the dummy page), mode plant must run before anyone claims that the
#    handover zeroes that page. It is not in this kit.
#  - Not in this kit: 9.5 item 3.
#  - Turns OFF arm (merge condition): next31, 32 and 34's reset and charge checks on this module, with the same controls. gfx_share 1
#    and excl 0 only where those kits had them. ringfail's B is another account: ECANCELED now, was EIO.
#  - stopmany (a compute queue that will not stop, 1 of 67 on next43) is a COUNT, reported for this module and for main's driver
#    (mod-main.ko, next39's mod-gds.ko, the module merged). It gates only that it ran. If main's shows it too it is main's bug, for HANDOFF;
#    none in 300 stops of either says only that it is rarer than about 1 in 100.
#  - turnshare and turncomporder must charge no one (kill_charges 0): next43 charged the closer there.
# waits_off: GFX was allowed off, then a second idle; was_reset: one GPU reset, before the test starts
# cl NAME INJECT MODE [ENV=V...]: attach with clients on (turns T, turns_test TT, turn_ms MS), one si-leftover mode
# g NAME RUN PASS|FAIL TOKEN...: each GATE token has that verdict
# w ARM HOW RUN: turn_wrong's three gates
# WITNESS and asserts over every attach, run and detach so far. An assert panics, so then no verdict is printed: FAIL.
# runs PATTERN COUNT: that many runs, each finished, no guard, and each attach's 15 slots took a queue
. /root/lib.sh; GATE_N=56	# next74: with power saving on, the module's default; main's module has it off
ex_() { o ${P}ex excl $1; }; ks_() { o ${P}ks killsib $1; }; hc_() { o ${P}hc hangclose $1; }; ho_() { o ${P}ho hangother $1; }
kc_() { clean ${P}kc $1 0 && ! grep -a -q '^GATE .* FAIL$' /root/out/${P}kc$1.txt && g ${P}kc $1 PASS kill-free-cs kill-charge-cs kill-charge-gfx; }

for r in 1 2 3; do
  cl dr$r 0 turndraw $F
  # Stop only when nothing can be learnt: no graphics queue came up, or the GPU was given up. A failed check does not stop the rest.
  [ $r = 1 ] && { ! grep -a -q 'gfx queue check (stage 9b): passed' /root/out/dmesg-all.txt || [ "$(v dr1 gpu_dead)" != 0 ]; } && { cat /root/out/dr1.txt /root/out/dr1.dmesg; tail -60 /root/out/dmesg-all.txt; echo 'VGQ: FAIL, stopped: no graphics queue, or the GPU given up'; echo 'next.sh done'; exit 1; }
  PRE=was_reset; cl drr$r 0 turndraw $F; PRE=
  cl st$r 0 turnstate $F
  TT=0x20; cl sta$r 0 turnstate $F; TT=0x40; cl stb$r 0 turnstate $F; TT=0x80; cl stc$r 0 turnstate $F
  TT=0; cl ce$r 0 turnce $F; TT=0x8000; cl cr$r 0 turnceraw $F; TT=0x8100; cl crc$r 0 turnceraw $F; TT=0
  cl gtl$r 0 turnleak $F; cl gtlc$r 0x100 turnleak SI_TURN_ROUNDS=50 $F
  cl gli$r 0 turnlimit $F; cl gcm$r 0 turncomp $F; cl gfa$r 0 turnfault $F; cl gcl$r 0 turnclose $F; cl ghg$r 0 turnhang $F
  TT=8; cl grs$r 0 turnreset $F; TT=0; cl grg$r 8 turnring $F
  cl gdg$r 0 turndodge $F; cl gsb$r 0 turnsib $F; cl gal$r 0 turnalone $F; cl gsh$r 0 turnshare $F; cl gco$r 0 turncomporder $F
  cl gsl$r 0 turnslots $F; cl gab$r 0 turnabab $F; cl glo$r 8 turnlost $F; TT=1; cl gin$r 8 turninno $F; TT=0; cl gas$r 0 turnasked $F; cl gfr$r 0 turnfree $F
  cl tgh$r 0 gfxhang SI_GFXHANG=hang; cl tgf$r 0 gfxhang SI_GFXHANG=fault; TT=0x200; cl tgl$r 0 gfxhang SI_GFXHANG=fault; TT=0
  TT=0x400; cl swh$r 0 turnswhang $F; TT=0
  cl tb$r 0 turnbase $F; TT=0x80; cl tbc$r 0 turnbase $F; TT=0
  cl td$r 0 turndummy $F; cl tdc$r 0x100 turndummy $F
  cl pf$r 0 perfleft; cl pfg$r 0 perfleft $F; TT=0x800; cl pfc$r 0 perfleft; cl pfh$r 0 perfleft $F; TT=0
  cl wa$r 0 gdsreg; cl wb$r 0 gdsreg $F; CG=1; cl wc$r 0 gdsreg; cl wd$r 0 gdsreg $F; cl wdr$r 0 turndraw $F; cl wt$r 0 turntime SI_TURN_ROUNDS=200; CG=0; cl wu$r 0 turntime SI_TURN_ROUNDS=200
  TT=0x1000; PRE=was_reset; cl zf$r 0 turndraw $F; TT=0x2000; PRE=plant; cl zr$r 0 turndraw $F; PRE=; TT=0
  cl tl$r 0 turnleak; cl tli$r 0 turnlimit; cl sl$r 0 turnslots
  T=0; cl dx$r 0 drawexcl; TT=0x8000; cl cq$r 0 turnceraw; TT=0x8100; cl cqc$r 0 turnceraw; TT=0; cl ex$r 0 excl; cl ks$r 0 killsib; cl kc$r 0 killcharge; cl ho$r 0 hangother
  cl gh$r 0 gfxhang SI_GFXHANG=hang; cl gf$r 0 gfxhang SI_GFXHANG=fault; T=1
done
# Turns off, forced: one GPU reset owed at a close, and who is charged.
T=0; for r in 1 2 3; do
  E=SI_X=0; [ $r = 1 ] && E=SI_BAN_END=1
  cl fs$r 0x1000000 stuckclose SI_CLOSE_WANT=35 $E; cl fp$r 0x2000000 stuckclose SI_CLOSE_WANT=37 $E
  cl fsc$r 0x5000000 stuckclose SI_CLOSE_WANT=35; cl fpc$r 0x6000000 stuckclose SI_CLOSE_WANT=37; cl kcc$r 0x4000000 killcharge; cl ksc$r 0x40000000 killsib
  cl hc$r 0 hangclose; cl fgh$r 0x8 gfxhang SI_GFXHANG=hang
  SH=1; cl hcs$r 0 hangclose; cl kss$r 0 killsib; EX=0; cl bl$r 0x8 blame; cl rf$r 0x400008 ringfail; cl rfc$r 0xc00008 ringfail; SH=0 EX=1
  cl sm$r 0 stopmany SI_STOPS=100
done
# csp: a clean run in which the other account had no copy in flight at the reset says nothing (next58's third run): it is repeated on a
# fresh attach, up to 5 tries for 3 runs. Anything else wrong in a try is a failure and is not repeated.
CSP="" TRIES=0; CP=1 TT=8 T=0
while [ $TRIES -lt 5 ] && [ $(echo $CSP | wc -w) -lt 3 ]; do TRIES=$((TRIES+1)); t=$TRIES; cl csp$t 0 copyspare
  if clean csp $t 1 && [ "$(v csp$t gpu_dead)" = 0 ] && grep -a -q "^RESULT: copyspare: setup 0, child 0; .* sent; the culprit's copies [05], B's 60, B's next on that queue 0; gpu_resets +1, reset_charges +1, spared_jobs +0, B's mint 0\$" /root/out/csp$t.txt; then x="nothing in flight, repeated"; else CSP="$CSP $t"; x=counts; fi
  echo "REPORT copies, try $t: $x: $(grep -a '^RESULT: copyspare' /root/out/csp$t.txt)"; done
CP=0 TT=0
# next33's dead ranges, the driver's own test at attach (gmc 6, no clients, turns off): 287 all right; 266 every hang done; 285 the work
# between failed; 282 both reset hangs done.
kenv hw.atrium_rdna2.turns=0 >/dev/null; kenv hw.atrium_rdna2.turns_test=0 >/dev/null
dr() { attach $2 6 0; SI_LEFT_ONLY=deadcheck SI_DEAD_WANT=$3 timeout 60 /root/si-leftover > /root/out/dead-$1.dc 2>&1; echo "exit $?" >> /root/out/dead-$1.dc
  dmesg | grep -a -E 'hq: (dead ranges|B reset alone|a stop with|inject)|queue check \(stage 5b\)' >> /root/out/dead-$1.dc; detach; echo "-- dead-$1 (inject $2)"; grep -a -E '^(GATE|FAIL)' /root/out/dead-$1.dc; }
for r in 1 2 3; do dr new$r 0 287; dr race$r 0x400000 287; dr late$r 0xC00000 266; dr widen$r 0x100000 285; dr none$r 0x200000 282; done
use mod-main.ko; OLD=1; for r in 1 2 3; do cl smm$r 0 stopmany SI_STOPS=100; done; OLD=; use mod-vgq.ko; T=1
# Last, since no graphics queue comes up in them.
for r in 1 2 3; do TT=0x4000; cl ht$r 0 turndraw $F; TT=0; done
d_() { clean $1 $2 0 && g $1 $2 PASS turndraw-exact turndraw-order turndraw-switches; }
ck "three accounts' draws by turns: every one exact, in order, one owner at a time, the state put back each time, 3 of 3" 'all3 d_ dr'
ck "the same after a GPU reset, 3 of 3" 'all3 d_ drr'
st_() { clean st $1 0 && g st $1 PASS turnstate-context turnstate-regs turnstate-cp turnstate-exact; }
ck "state: what A left in registers, context and the CP stays within A, and B sees none of it; B's draws exact, 3 of 3" 'all3 st_'
sc_() { clean $1 $3 1 && g $1 $3 FAIL turnstate-$2 && g $1 $3 PASS turnstate-$2-left; }
ck "its controls, one part of the switch left out each: B sees that part, 3 of 3 each" 'all3 sc_ sta context && all3 sc_ stb regs && all3 sc_ stc cp'
ce_() { clean ce $1 0 && g ce $1 PASS turnce-ram turnce-wait turnce-count turnce-both turnce-spin && ! g ce $1 PASS turnce-left; }
ck "the constant engine from an ordinary IB: only A pays for a wait that never ends, in its job or left behind it; the next draw is exact, 3 of 3" 'all3 ce_'
for r in 1 2 3; do echo "REPORT the engine reached from an ordinary IB, run $r: $(grep -a '^GATE turnce-reach' /root/out/ce$r.txt); $(grep -a '^RESULT: turnce ram: A' /root/out/ce$r.txt)"; done
cr_() { clean $1 $2 0 && g $1 $2 PASS turnceraw-ran turnceraw-clear; }
crc_() { clean $1 $2 1 && g $1 $2 PASS turnceraw-ran turnceraw-left; }
ck "the constant engine's own IBs (0x8000): A's words stay for A and B reads zeros, turns on and off, 3 of 3 each" 'all3 cr_ cr && all3 cr_ cq'
ck "its control (RAM not cleared): B reads A's words, turns on and off, 3 of 3 each" 'all3 crc_ crc && all3 crc_ cqc'
tl_() { clean $1 $2 0 || return 1; for k in $K3; do g $1 $2 PASS turnleak-$k turnleak-ran-$k turnleak-turns-$k || return 1; done; }
tlc_() { clean gtlc $1 1 || return 1; for k in $K3; do g gtlc $1 PASS turnleak-ran-$k && g gtlc $1 FAIL turnleak-$k || return 1; done; }
ck "turnleak on graphics queues: B reads zeros in LDS and registers, 3 of 3" 'all3 tl_ gtl'
ck "its control (no clean): B reads A's marker in all three kinds, 3 of 3" 'all3 tlc_'
ck "graphics: an endless job is killed at the limit, sooner with the compositor waiting, 3 of 3 each" 'all3 w gli limit && all3 w gcm comp'
ck "graphics: a VM fault, and a queue closed under its job: B's waiting job runs, 3 of 3 each" 'all3 w gfa fault && all3 w gcl close'
ck "graphics: a 4 s hang found with B waiting: charged at once, 3 of 3" 'all3 w ghg hang'
ck "graphics: a close that leaves a reset owed, and the ring stuck: one reset, A charged, B's job lands, 3 of 3 each" 'all3 w grs reset && all3 w grg ring'
ck "graphics: kills count together and the fourth bans, 3 of 3" 'all3 p1 gdg turndodge'
sb_() { clean gsb $1 0 && g gsb $1 PASS turnsib-hang turnsib-limit; }
ck "graphics: a job waiting behind a killed one of its VM runs and reads done, 3 of 3" 'all3 sb_'
ck "graphics: alone, no limit but the 4 s check, 3 of 3" 'all3 p1 gal turnalone'
ck "graphics: one place in the round a uid, and the compositor after every turn, 3 of 3 each" 'all3 p1 gsh turnshare && all3 p1 gco turncomporder'
ck "graphics: 15 queues for apps, then EBUSY, and the client node still gets one, 3 of 3" 'all3 p1 gsl turnslots'
gb_() { clean gab $1 0 && g gab $1 PASS turnabab-alone turnabab-behind turnabab-first; }
grep -a -h -o "work ended after [0-9]* kill(s)" /root/out/dmesg-all.txt | sort | uniq -c | sed 's/^/REPORT /'
echo "REPORT graphics rings a kill did not free: $(grep -a -c 'waves killed, the ring is stuck' /root/out/dmesg-all.txt); cleans refused before an owed reset: $(grep -a -c 'clean: refused' /root/out/dmesg-all.txt)"
for r in 1 2 3; do grep -a '^RESULT: turnabab' /root/out/gab$r.txt | sed 's/^/REPORT /'; done
ck "one owner's clients on one ring, one hung (nothing behind it, one behind it, the first): the kill leaves the others' done, 3 of 3" 'all3 gb_'
ck "a job a stuck ring dropped reads EIO, 3 of 3; freeing memory beside a hang resets nothing, 3 of 3" 'all3 p1 glo turnlost && all3 p1 gfr turnfree'
ck "a job written behind another account's stuck one reads ECANCELED and is counted; that account is not charged, its queue runs on; the culprit reads EIO and is charged, 3 of 3" 'all3 p1 gin turninno'
ck "a reset root asked for under a job: ECANCELED, counted, no one charged, the queue runs on, 3 of 3" 'all3 p1 gas turnasked'
h_() { clean $1 $3 0 && g $1 $3 PASS gfx$2-eio gfx$2-noreset gfx$2-other gfx$2-next; }
ck "gfxhang with turns on, hung and faulted, 3 of 3 each" 'all3 h_ tgh hang && all3 h_ tgf fault'
for r in 1 2 3; do echo "REPORT latch control run $r: $(grep -a '^GATE gfxfault-next' /root/out/tgl$r.txt)"; done
ck "compute by turns as before: turnleak, turnlimit, turnslots, 3 of 3 each" 'all3 tl_ tl && all3 w tli limit && all3 p1 sl turnslots'
ck "turns off: excl, killsib, hangother, killcharge, gfxhang both ways, 3 of 3 each" 'all3 ex_ && all3 ks_ && all3 ho_ && all3 kc_ && all3 h_ gh hang && all3 h_ gf fault'
ck "a switch sequence that hangs: one reset, charged to the client before it and counted; the next draws, 3 of 3" 'all3 p1 swh turnswhang'
tb_() { clean tb $1 0 && g tb $1 PASS turnbase-stays turnbase-none turnbase-next; }
tbc_() { clean tbc $1 1 && g tbc $1 PASS turnbase-stays && g tbc $1 FAIL turnbase-none; }
ck "SET_BASE: B does not draw by A's base, 3 of 3" 'all3 tb_'
ck "its control (CP state left out): B does, 3 of 3" 'all3 tbc_'
td_() { clean td $1 0 && g td $1 PASS turndummy-ran && ! g td $1 FAIL turndummy-none; }
tdn_() { g td $1 SKIP turndummy-none; }
# where the same run's draw did reach the page (td, turndummy-written) the control must bring A's marker
tdc_() { if g td $1 PASS turndummy-written; then clean tdc $1 1 && g tdc $1 PASS turndummy-ran turndummy-crossed; else g tdc $1 PASS turndummy-ran; fi; }
for r in 1 2 3; do echo "REPORT dummy page, run $r: $(grep -a '^GATE turndummy-written' /root/out/td$r.txt); $(grep -a '^RESULT: turndummy' /root/out/td$r.txt); control: $(grep -a '^RESULT: turndummy' /root/out/tdc$r.txt)"; done
ck "a draw that stores where nothing is mapped: B's load there brings none of it, 3 of 3 (a load that brought nothing at all is said below, and shows nothing)" 'all3 td_'
for r in 1 2 3; do tdn_ $r && echo "REPORT dummy page, run $r: NOTHING READ by B: not shown either way"; done
ck "its control (no clean): B reads A's marker wherever the page was reached at all, 3 of 3" 'all3 tdc_'
pf_() { clean $1 $2 0 && g $1 $2 PASS perfleft-stays perfleft-none; }
pfc_() { clean $1 $2 1 && g $1 $2 PASS perfleft-stays && g $1 $2 FAIL perfleft-none; }
ck "performance counters: stopped and 0 for B, compute and graphics, 3 of 3 each" 'all3 pf_ pf && all3 pf_ pfg'
ck "their control (left on): B finds them counting, 3 of 3 each" 'all3 pfc_ pfc && all3 pfc_ pfh'
for a in wa wb; do for r in 1 2 3; do echo "REPORT GDS by registers, $a run $r: $(grep -a '^GATE gdsreg-reach' /root/out/$a$r.txt); $(grep -a '^RESULT: gdsreg' /root/out/$a$r.txt)"; done; done
wm_() { clean $1 $2 0 && g $1 $2 PASS gdsreg-method gdsreg-crossed; }
wc_() { clean $1 $2 0 && g $1 $2 PASS gdsreg-method && g $1 $2 FAIL gdsreg-crossed; }
ck "GDS's word (control, clean_gds 0) is still there after a handover, 3 of 3 each queue family" 'all3 wm_ wa && all3 wm_ wb'
ck "clean_gds 1: it is 0 after the handover and B reads none of it, 3 of 3 each; draws by turns are exact with it, 3 of 3" 'all3 wc_ wc && all3 wc_ wd && all3 d_ wdr'
gz_() { ls /root/out/*[1-5].gds2 >/dev/null 2>&1 && { echo "first reads that failed (a second read does not make up for it): $(ls /root/out/*[1-5].gds2 | xargs -n1 basename | tr '\n' ' ')"; return 1; }
  for f in /root/out/*[1-5].gdsw; do case $f in */zf*|*/zr*) continue;; esac; [ -n "$(cat $f)" ] || { echo "$f: NOTHING READ, twice"; return 1; }; [ "$(cat $f)" = 0 ] || { echo "$f: $(cat $f)"; return 1; }; done
  [ "$(cat /root/out/*[1-5].gdsw | wc -l)" -eq $((NR-3)) ] || return 1
  for r in 1 2 3; do [ "$(cat /root/out/drr$r.planted)" = 1515870810 ] || { echo "drr$r: the planted word reads $(cat /root/out/drr$r.planted)"; return 1; }; done
  [ "$(cat /root/out/*[1-5].dmesg | grep -a -c 'gds: attach: zeroed (0)')" -eq $((NR-6)) ] || return 1
  for f in /root/out/*[1-5].txt; do n=$(basename $f .txt); case $n in zf*|zr*|smm*) continue;; esac; [ "$(v $n gds_zero_failed)" = 0 ] || { echo "$n: gds_zero_failed $(v $n gds_zero_failed)"; return 1; }; done; }
ck "GDS's first word reads 0 after every attach, and after a GPU reset with a word planted before it, 3 of 3" gz_
zf_() { d_ zf $1 && [ "$(v zf$1 gds_zero_failed)" = 2 ] && [ "$(v zf$1 gpu_resets)" = 1 ]; }
ck "that zeroing made to fail (attach, a GPU reset, then many handovers): two tries in all, no reset of its own, draws still exact, 3 of 3" 'all3 zf_'
zr_() { d_ zr $1 && [ "$(cat /root/out/zr$1.gdsw)" = 1515870810 ] && [ "$(v zr$1 gds_zero_failed) $(v zr$1 gds_word) $(v zr$1 gpu_resets)" = "1 0 0" ]; }
ck "made to fail at attach only, then a word planted: the handover's second try zeroes it, one failure counted, 3 of 3" 'all3 zr_'
grep -a -h -i -o 'gds: [a-z ]*: .*zeroed.*' /root/out/*[1-5].dmesg | sort | uniq -c | sort -rn | head -12 | sed 's/^/REPORT /'
for a in wt wu; do for r in 1 2 3; do echo "REPORT cost, clean_gds $([ $a = wt ] && echo 1 || echo 0), run $r: clean_us_last $(v $a$r clean_us_last), max $(v $a$r clean_us_max); $(grep -a '^RESULT: turntime two' /root/out/$a$r.txt)"; done; done
echo "REPORT thread traces found running: $(cat /root/out/*[1-5].dmesg | grep -a -c 'left a thread trace')"
ck "both cost runs finished, 3 of 3 each" 'all3 p1 wt turntime-two && all3 p1 wu turntime-two'
forced() { clean $1 $2 0 && g $1 $2 PASS close-path close-reset close-charge close-other close-work; }
fctl() { clean $1 $2 1 && g $1 $2 PASS close-path close-reset close-other close-work && g $1 $2 FAIL close-charge; }
kcctl() { clean kcc $1 1 && g kcc $1 FAIL kill-charge-gfx kill-charge-cs && g kcc $1 PASS kill-free-gfx kill-free-cs; }
ck "turns off: the ring stuck, or its preempt failed, at a close: one reset, charged to A alone, B runs, A's job never done, 3 of 3 each" 'all3 forced fs && all3 forced fp'
ck "A's ban ends after its minute, once a path" 'g fs 1 PASS close-ban-end && g fp 1 PASS close-ban-end'
ck "controls (nobody charged): only the charge checks fail, 3 of 3 each" 'all3 fctl fsc && all3 fctl fpc && all3 kcctl'
fgh_() { clean fgh $1 1 && [ "$(v fgh$1 gpu_resets)" = 1 ] && g fgh $1 FAIL gfxhang-noreset gfxhang-other; }
ck "turns off, waves left by the kill (0x8): one GPU reset, and the check sees it, 3 of 3" 'all3 fgh_'
ksc_() { clean ksc $1 1 && g ksc $1 FAIL sib-cs-cs sib-gfx-cs sib-cs-gfx sib-hang; }
ck "killsib's control (the marks left out): the killed neighbour reads done, 3 of 3" 'all3 ksc_'
dd_() { for a in new race late widen none; do grep -a -q '^GATE deadcheck PASS$' /root/out/dead-$a$1.dc && grep -a -q '^exit 0$' /root/out/dead-$a$1.dc || { echo "dead-$a$1"; return 1; }; done; }
ck "dead ranges: no inject and the forced race read right, the three old behaviours are seen, the fence moved in each race and late run, 3 of 3" 'all3 dd_ && [ "$(cat /root/out/dead-race?.dc /root/out/dead-late?.dc | grep -a -c "second hang seq 3; fence 2 before the wave kill, 3 after")" = 6 ]'
hcs_() { o hcs hangclose $1; }; kss_() { o kss killsib $1; }; bl_() { o bl blame $1; }; rf_() { o rf ringfail $1; }
ck "turns off: hangclose; with gfx_share 1 hangclose and killsib, 3 of 3 each" 'all3 hc_ && all3 hcs_ && all3 kss_'
ck "blame (gfx_share 1, excl 0): one culprit, 3 of 3" 'all3 bl_'
rfc_() { [ ! -e /root/out/rfc$1.guard ] && grep -a -q "^FAIL.*B's job, dropped behind it.*DONE" /root/out/rfc$1.txt && grep -a "the GPU was reset" /root/out/rfc$1.txt | grep -a -q -v '^FAIL'; }
ck "ringfail: the culprit's job reads EIO and the other account's ECANCELED; the control reads DONE, 3 of 3 each" 'all3 rf_ && all3 rfc_'
cs_() { [ $(echo $CSP | wc -w) = 3 ] || return 1; for x in $CSP; do p1 csp copyspare $x || return 1; done; }
ck "copies in flight at another account's reset read ECANCELED, the culprit's own EIO, 3 of 3" cs_
for a in sm smm; do for r in 1 2 3; do echo "REPORT compute stops, $([ $a = sm ] && echo this module || echo main), run $r: $(grep -a '^RESULT: stopmany: .* stops' /root/out/$a$r.txt)"; done; done
ck "both stop counts ran, 3 of 3 each" 'all3 p1 sm stopmany-ran && all3 p1 smm stopmany-ran'
nc_() { [ "$(v gsh$1 kill_charges) $(v gco$1 kill_charges)" = "0 0" ]; }
ck "one closed hung queue with others waiting charges no one, 3 of 3 each" 'all3 nc_'
dx_() { clean dx $1 0 && g dx $1 PASS drawexcl; }
ck "turns off: one owner after another draws exactly, 3 of 3" 'all3 dx_'
ht_() { grep -a -q '^GATE turndraw-exact FAIL$' /root/out/ht$1.txt && [ $(($(v ht$1 me_cntl) & 16777216)) != 0 ]; }
echo "REPORT first GDS reads that failed: $(ls /root/out/*[1-5].gds2 2>/dev/null | wc -l) of $NR"
ck "the constant engine halted on purpose: no draw, as on next40, and the CP read none of the ring, 3 of 3" 'all3 ht_ && [ "$(grep -a -c "did not read its clear-state preamble (rptr 0 of" /root/out/dmesg-all.txt)" -ge 3 ]'
after() { for f in /root/out/*[1-5].txt; do n=$(basename $f .txt); case $n in smm*) [ "$(v $n gpu_dead)" = 0 ] || { echo "$n: gpu_dead"; return 1; }; continue;; esac; m=$(v $n me_cntl); s=$(v $n switches)
  # gin writes B's job in A's turn on purpose: there the overlap must be counted.
  case $n in gin*) [ "$(v $n turn_overlap)" != 0 ] && [ "$(v $n gpu_dead)" = 0 ] || { echo "$n: overlap $(v $n turn_overlap), dead $(v $n gpu_dead)"; return 1; };; *) [ "$(v $n turn_overlap) $(v $n turn_foreign) $(v $n gpu_dead)" = "0 0 0" ] || { echo "$n: overlap $(v $n turn_overlap), foreign $(v $n turn_foreign), dead $(v $n gpu_dead)"; return 1; };; esac
  # All three engines halted (0x15000000) is what a GPU reset leaves when no graphics queue is made after it: compute runs only.
  case $n in ht*) ;; ex*|ks*|kc*|ho*|hc*|fs*|fp*|fgh*|bl*|rf*|csp*|sm*) { [ -n "$m" ] && [ $((m & 16777216)) = 0 ]; } || { [ "$m" = 352321536 ] && [ "$(v $n gpu_resets)" != 0 ]; } || { echo "$n: me_cntl $m, resets $(v $n gpu_resets)"; return 1; };; *) [ -n "$m" ] && [ $((m & 16777216)) = 0 ] || { echo "$n: me_cntl $m: halted"; return 1; };; esac
  case $n in dx[123]|cq[123]|cqc[123]|ex[123]|ks[123]|kc[123]|ho[123]|gh[123]|gf[123]|fs*|fp*|fgh*|kcc*|ksc*|hc[123]|sm*|csp*) [ "$s" = 0 ] || { echo "$n: $s switches with turns off"; return 1; };; esac; done; }
ck "after every run: no two owners' work at once, the GPU never given up, the constant engine running, no switch with turns off" after
ck "all $NR client runs finished, $((234 + TRIES)) of them, none refused by its guard, each after its slots took a queue; the module was the one named" '[ $NR = $((234 + TRIES)) ] && [ $MB = 0 ] && runs "[!a]*[1-5]" $((234 + TRIES))'
dmesg >> /root/out/dmesg-all.txt
ck "witness (watch $(sysctl -n debug.witness.watch 2>/dev/null)): no reversal, sleep under a mutex, assert, panic or freed-ring KASSERT in the whole run" wit
wakes_; ck "power saving was on in every run of this module: GFX let off and woken, every wake answered, gating never found on" saving
finish "full (next44)"
