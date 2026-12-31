# lib.sh (guest): next45's helpers, sourced by quick.sh, full.sh, follow.sh and on.sh.
sysctl debug.debugger_on_panic=0 kern.panic_reboot_wait_time=0 >/dev/null 2>&1
say() { echo "@k $(date -u +%T) $*" > /dev/console; }
# GFX taken as lost, or an SMU that does not answer: nothing more is asked of the device, not even a detach. The host stops everything on exit 3.
bad_gfx() { b=$(dmesg | grep -a -m1 -E 'PING LOST|smu: no answer|smu: busy'); [ -z "$b" ] && [ "$(sysctl -n $N.gpu_dead 2>/dev/null || echo 0)" = 0 ] && [ "$(sysctl -n $N.gfx_refused 2>/dev/null || echo 0)" = 0 ] && return 0
  dmesg >> /root/out/dmesg-all.txt; echo "STOP in $n: ${b:-gpu_dead or a refused GC access}"; echo "VGQ: FAIL, stopped"; say "STOP $n"; sync; exit 3; }
# finish NAME: the verdict
finish() { V=FAIL; [ $RAN = $GATE_N ] && [ $FAILS = 0 ] && V=PASS; echo "VGQ $1: $V, $RAN of $GATE_N checks ran, $FAILS failed"; echo "next.sh done"; [ $V = PASS ]; }
N=dev.atrium_gpu_amd_rdna2.0
mkdir -p /root/out; rm -f /root/out/dmesg-all.txt; dmesg -c >> /root/out/dmesg-all.txt
attach() { kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=${2:-1} >/dev/null; kenv hw.atrium_rdna2.gfx=$GFX >/dev/null
  kenv hw.atrium_rdna2.client=${3:-1} >/dev/null; kenv hw.atrium_rdna2.inject=$1 >/dev/null
  kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null; devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED; sync; sleep 1; }
detach() { devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED; sleep 1; kldunload atrium_gpu_amd_rdna2 2>/dev/null
  dmesg -c >> /root/out/dmesg-all.txt; }
RAN=0 FAILS=0
ck() { RAN=$((RAN+1)); if eval "$2"; then echo "gate ok: $1"; else echo "gate FAIL: $1"; FAILS=$((FAILS+1)); fi; }
GFX=1; MB=0
use() { cp /root/$1 /boot/atrium/atrium_gpu_amd_rdna2.ko; [ "$(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)" = "$(md5 -q /root/$1)" ] || { echo "module not in place"; MB=1; }
  echo "module: $1 $(md5 -q /root/$1)"; }
use mod-vgq.ko
echo "kernel $(uname -v | cut -c1-60)"
SH=0 EX=1 CP=0
T=1 TT=0 MS=250 NR=0 P= PRE= CG=0 OLD=
F=SI_TURN_FAMILY=gfx
# waits_off: GFX was allowed off, then a second idle; was_reset: one GPU reset, before the test starts
waits_off() { k=0; while [ "$(sysctl -n $N.gfxoff_allows)" -eq 0 ]; do k=$((k+1)); [ $k -gt 100 ] && return 1; sleep 0.1; done; sleep 1; }
plant() { sysctl $N.gds_word=0x5a5a5a5a; [ "$(sysctl -n $N.gds_word)" = 1515870810 ]; }
was_reset() { sysctl $N.gds_word=0x5a5a5a5a; sysctl -n $N.gds_word > /root/out/$n.planted; a=$(sysctl -n $N.gpu_resets); sysctl $N.recover=1; k=0; while [ "$(sysctl -n $N.gpu_resets)" = "$a" ]; do k=$((k+1)); [ $k -gt 100 ] && return 1; sleep 0.1; done; sleep 1; }
# cl NAME INJECT MODE [ENV=V...]: attach with clients on (turns T, turns_test TT, turn_ms MS), one si-leftover mode
cl() { n=$1; i=$2; m=$3; shift 3; NR=$((NR+1)); say "$n attach ($m, inject $i, turns $T, turns_test $TT)"
  kenv hw.atrium_rdna2.turns=$T >/dev/null; kenv hw.atrium_rdna2.turns_test=$TT >/dev/null; kenv hw.atrium_rdna2.turn_ms=$MS >/dev/null; kenv hw.atrium_rdna2.clean_gds=$CG >/dev/null
  kenv hw.atrium_rdna2.gfx_share=$SH >/dev/null; kenv hw.atrium_rdna2.excl=$EX >/dev/null; kenv hw.atrium_rdna2.copy=$CP >/dev/null
  attach $i 1 1
  [ "$(sysctl -n $N.slot_check)" = 0 ] && dmesg | grep -a "hq: slot check: $([ -n "$OLD" ] && echo 12 || echo 12) compute slots took a queue" > /root/out/$n.slots
  G="$(sysctl -n $N.turns) $(dmesg | grep -a -c "turns: on, $MS ms a job")"; [ "$G" = "$T $T" ] || echo "guard: turns, its line: $G, want $T $T" > /root/out/$n.guard
  [ -n "$OLD" ] || [ "$(sysctl -n $N.clean_gds)" = $CG ] || echo "guard: clean_gds is not $CG" >> /root/out/$n.guard
  G="$(sysctl -n $N.gfx_share) $(sysctl -n $N.excl)"; [ "$G" = "$SH $EX" ] || echo "guard: gfx_share excl $G, want $SH $EX" >> /root/out/$n.guard
  [ -z "$PRE" ] || $PRE > /root/out/$n.pre 2>&1 || echo "guard: $PRE failed: $(cat /root/out/$n.pre)" >> /root/out/$n.guard
  # The word, before any client. A read whose kernel job failed prints nothing: said, with the driver's line, and read once more to learn whether it lasts; the check fails either way.
  [ -n "$OLD" ] || { w=$(sysctl -n $N.gds_word 2>/root/out/$n.gdse); [ -n "$w" ] || { echo "REPORT $n: GDS WORD UNREAD at first: $(cat /root/out/$n.gdse) $(dmesg | grep -a 'gds: job' | tail -1)"; echo 1 > /root/out/$n.gds2; sleep 1; w=$(sysctl -n $N.gds_word 2>&1); }; echo "$w" > /root/out/$n.gdsw; }
  bad_gfx; say "$n $m"
  env SI_LEFT_ONLY=$m "$@" timeout ${TO:-300} /root/si-leftover > /root/out/$n.txt 2>&1; echo "exit $?" >> /root/out/$n.txt
  [ -n "$OLD" ] || : > /root/out/$n.new
  sysctl $N.pg_found $N.allow_pings $N.allow_ping_fails $N.allow_ping_skips $N.off_waits $N.off_last_us $N.gfxoff_ms $N.pg_pauses $N.gq_firsts $N.first_n $N.first_late $N.pg_ons $N.pg_offs $N.ga_n $N.ga_us1 $N.ga_us2 $N.gpu_resets $N.gpu_dead $N.cleans $N.gfxoff_allows $N.gfxoff_wakes $N.gfxoff_allow_skips $N.pings $N.ping_max_us $N.gfx_refused $N.hq_maps $N.hq_map_us $N.hq_unmaps $N.hq_unmap_us $N.copy_charges $N.hang_kills $N.kill_charges $N.reset_charges $N.charge_uid $N.spared_jobs $N.turn_handovers $N.turn_us_last $N.turn_us_max $N.turn_overruns $N.turn_overlap $N.turn_foreign $N.switches $N.switch_hangs $N.me_cntl $N.clean_us_last $N.clean_us_max $N.gds_zero_failed $N.gds_word $N.gds_word_reg >> /root/out/$n.txt 2>/dev/null
  dmesg | grep -a -E 'inject: this|graphics queue (stop|closed|would|is stuck|reset)|ECANCELED|turns|clean|queue lost|would not|gds: |thread trace|failed EIO|failed ECANCELED|recover: |KIQ|UNMAP|not active after|gfxoff: |gqgap: |ibprobe: |smu: metrics|power gating|first IB' > /root/out/$n.dmesg; bad_gfx; say "$n detach"; detach
  echo "-- $n"; grep -a -E '^(PASS|FAIL|RESULT|GATE|SKIP|exit)|gpu_dead|turn_(us_max|overlap|foreign)' /root/out/$n.txt | cut -c1-260; }
# saving SKIP...: every run of this module but those named (patterns) had GFX let off and woken, each wake pinged and answered, no GC access refused, no wake that found RLC
# power gating on, no ping before an allow unanswered, the device alive.
saving() { c_=0 b_=0; for f in /root/out/*.new; do n=$(basename $f .new); s_=; for x in "$@"; do case $n in $x) s_=1;; esac; done; [ -z "$s_" ] || continue; c_=$((c_+1))
  [ "$(v $n gfxoff_wakes)" -ge 1 ] && [ "$(v $n pings)" = "$(v $n gfxoff_wakes)" ] && [ "$(v $n pg_found) $(v $n gfx_refused) $(v $n gpu_dead) $(v $n allow_ping_fails)" = "0 0 0 0" ] || { echo "REPORT power saving in $n: wakes $(v $n gfxoff_wakes), pings $(v $n pings), gating found on $(v $n pg_found), refused $(v $n gfx_refused), dead $(v $n gpu_dead), allow pings unanswered $(v $n allow_ping_fails)"; b_=1; }; done; [ $c_ -gt 0 ] && [ $b_ = 0 ]; }
new_() { for f in /root/out/*.new; do sed -n "s/^$N.$1: //p" ${f%.new}.txt; done; }
wakes_() { echo "REPORT wakes of this module: $(new_ gfxoff_wakes | awk '{s+=$1} END{print s+0}') in $(new_ gfxoff_wakes | wc -l) runs, slowest ping $(new_ ping_max_us | sort -n | tail -1) us, slowest map $(new_ hq_map_us | sort -n | tail -1) us"; }
all3() { for r in 1 2 3; do "$@" $r || return 1; done; }
# g NAME RUN PASS|FAIL TOKEN...: each GATE token has that verdict
g() { f=/root/out/$1$2.txt; w=$3; shift 3; for t in "$@"; do grep -a -q "^GATE $t $w\$" $f || return 1; done; }
clean() { [ ! -e /root/out/$1$2.guard ] && grep -a -q "^exit $3\$" /root/out/$1$2.txt; }
o() { clean $1 $3 0 && grep -a -q "si_leftover $2: PASS" /root/out/$1$3.txt; }
# w ARM HOW RUN: turn_wrong's three gates
w() { clean $1 $3 0 && g $1 $3 PASS turn$2-b turn$2-a turn$2-charge; }
v() { sed -n "s/^$N.$2: //p" /root/out/$1.txt; }
K3="lds-cu lds-wgp gpr"
p1() { clean $1 $3 0 && g $1 $3 PASS $2; }
# WITNESS and asserts over every attach, run and detach so far. An assert panics, so then no verdict is printed: FAIL.
wit() { W=$(sysctl -n debug.witness.watch 2>/dev/null)
  NW=$(grep -a -i -c -E 'lock order reversal|sleeping with|non-sleepable|could sleep|duplicate lock|panic|KASSERT|failed to assert|mtx_assert|lock .* not (exclusively )?(locked|owned)|shared ring was freed|freed under a live' /root/out/dmesg-all.txt)
  grep -a -i -E 'non-sleepable|lock order reversal|duplicate lock' /root/out/dmesg-all.txt | head -5
  [ "${W:-0}" -gt 0 ] && [ "$NW" = 0 ] && [ -s /root/out/dmesg-all.txt ]; }
ex_() { o ${P}ex excl $1; }; ks_() { o ${P}ks killsib $1; }; hc_() { o ${P}hc hangclose $1; }; ho_() { o ${P}ho hangother $1; }
kc_() { clean ${P}kc $1 0 && ! grep -a -q '^GATE .* FAIL$' /root/out/${P}kc$1.txt && g ${P}kc $1 PASS kill-free-cs kill-charge-cs kill-charge-gfx; }
# runs PATTERN COUNT: that many runs, each finished, no guard, and each attach's 12 slots took a queue
runs() { [ "$(cat /root/out/$1.txt | grep -a -c "^exit [01]\$")" = $2 ] && [ "$(cat /root/out/$1.slots | wc -l)" -eq $2 ] && ! ls /root/out/$1.guard >/dev/null 2>&1; }
# next75: after each client run of the driver that ships: anything that must end the whole run at once. Says "STOP: why" and returns 0 then. STOPPED holds it.
STOPPED=
stop_() { w_=; for x in gpu_dead gpu_resets pg_found allow_ping_fails gfx_refused; do [ "$(v $1 $x)" = 0 ] || w_="$w_ $x=$(v $1 $x)"; done
  [ "$(v $1 pings)" = "$(v $1 gfxoff_wakes)" ] || w_="$w_ pings=$(v $1 pings)of$(v $1 gfxoff_wakes)"
  grep -a -q '^exit 0$' /root/out/$1.txt || w_="$w_ $(grep -a -E '^exit|: lost \(' /root/out/$1.txt | head -2 | tr '\n' ' ')"
  wit >/dev/null || w_="$w_ witness-or-panic-line"
  [ -z "$w_" ] || { STOPPED="$1:$w_"; echo "STOP: $STOPPED"; return 0; }; return 1; }
