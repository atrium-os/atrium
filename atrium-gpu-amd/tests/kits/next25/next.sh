#!/bin/sh
# next25 (guest): the shared fault-default (dummy) page, on rdna2-dummy-page (WITNESS+INVARIANTS ATRIUM kernel), two modules.
#  P = 40a2a8108 (zeroed at every handover; case 8/8b; aperture probe), today's context end (2^48):
#   1. one handover x5.  2. case 8, cleaner on: B reads 0, dummy_dirty +1.  3. case 8 under 0x100: B reads A's words.
#   4. the aperture probe: the control reads its code BO; nothing else reads a canary or a non-zero word (else HIGH: stop).
#   5. case 8b with kenv copy=1 (recorded: a leak is expected).  6. M, one pass.
#  E = 0141b60fe (P + client contexts end at 68 GiB + ctx_end_bad):
#   7. the CP and queue self-tests (client 0, gmc 6).  8. aperture with SI_AP_ABOVE (a load past the end faults, reads 0).
#   9. case 8.  10. ctxend: the end read back, before and after a GPU reset.
#   11. last: inject 0x8000 (no fault default): case 8, recorded; then a fresh handover.
# The verdict is the exit status: every declared check ran and passed.
sysctl debug.debugger_on_panic=0 kern.panic_reboot_wait_time=0 >/dev/null 2>&1
attach() { kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=${3:-1} >/dev/null
  kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=${2:-1} >/dev/null; kenv hw.atrium_rdna2.inject=${1:-0} >/dev/null
  kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null; devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED; sync; sleep 1; }
detach() { devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED; sleep 1; dmesg -c >> /root/out/dmesg-all.txt; }
mkdir -p /root/out
GATE_N=18 RAN=0 FAILS=0
ck() { RAN=$((RAN+1)); if eval "$2"; then echo "gate ok: $1"; else echo "gate FAIL: $1"; FAILS=$((FAILS+1)); fi; }
guard() { e=$(sysctl -n dev.atrium_gpu_amd_rdna2.0.excl); g=$(sysctl -n dev.atrium_gpu_amd_rdna2.0.gfx_share)
  if [ "$e" = 1 ] && [ "$g" = 0 ]; then return 0; fi
  echo "FAIL: guard: excl $e, gfx_share $g (want 1, 0)"; return 1; }
sl() { n=$1; shift; env "$@" timeout ${T:-90} /root/si-leftover > /root/out/$n.txt 2>&1; R=$?; echo "-- $n: exit $R"
  grep -a -E '^(PASS|FAIL|INCONCLUSIVE|SKIP|RESULT)' /root/out/$n.txt; }
finish() { dmesg >> /root/out/dmesg-all.txt
  echo "dummy page reports, whole run: $(grep -a -c 'dummy page held' /root/out/dmesg-all.txt)"
  NW=$(grep -a -i -c -E 'lock order reversal|sleeping with|panic|failed to assert|mtx_assert' /root/out/dmesg-all.txt)
  grep -a -i -E 'lock order reversal|sleeping with|panic' /root/out/dmesg-all.txt | head -8
  ck "witness: no reversal, assert or panic" '[ "$NW" = 0 ]'
  echo "gate: $RAN of $GATE_N checks ran, $FAILS failed"; echo "next.sh done"
  [ "$RAN" = "$GATE_N" ] && [ "$FAILS" = 0 ]; exit $?; }
rm -f /root/out/dmesg-all.txt; dmesg -c >> /root/out/dmesg-all.txt
use() { kldunload atrium_gpu_amd_rdna2 2>/dev/null; cp /root/$1 /boot/atrium/atrium_gpu_amd_rdna2.ko; echo "module $1 md5 $(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)"; }
echo "si-leftover $(md5 -q /root/si-leftover); kernel $(uname -v | cut -c1-60)"
use mod-P.ko
ck "P the module" '[ "$(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)" = "$(md5 -q /root/mod-P.ko)" ]'
echo "===== 1. one handover x5"
P=0; for i in 1 2 3 4 5; do attach 0; guard && SI_LEFT_ONLY=one timeout 60 /root/si-leftover > /root/out/one-$i.txt 2>&1 && P=$((P+1)); detach; done
echo "1: $P of 5"; ck "1 one handover 5 of 5" '[ $P = 5 ]'
echo "===== 2. case 8, cleaner on"
attach 0; G=1; guard && G=0; sl dummy-on SI_LEFT_ONLY=dummy; detach
W=$(sed -n 's/.*the fault-default page written \([0-9]*\) time.*/\1/p' /root/out/dummy-on.txt)
ck "2 guard" '[ $G = 0 ]'; ck "2 B reads none of A's words" '[ $R = 0 ] && grep -a -q "^PASS: dummy 8" /root/out/dummy-on.txt'
ck "2 the handover found A's words (dummy_dirty +1, the check's control)" '[ "${W:-0}" -ge 1 ]'
echo "===== 3. case 8 under 0x100 (no clean, no zeroing): the leak as on main"
attach 0x100; sl dummy-off SI_LEFT_ONLY=dummy; detach
ck "3 B reads A's words without the zeroing" 'grep -a -q "^FAIL: dummy 8" /root/out/dummy-off.txt'
echo "===== 4. the aperture probe, today's context end"
attach 0; sl aperture-P SI_LEFT_ONLY=aperture; detach
NR=$(grep -a -c '^FAIL: aperture: a client load does not reach' /root/out/aperture-P.txt)
ck "4 the control load reads its own code BO" 'grep -a -q "^PASS: aperture: the control" /root/out/aperture-P.txt'
ck "4 no target outside the control reads a canary or a non-zero word" '[ "$NR" = 0 ] && [ "$(grep -a -c "^PASS: aperture: a client load does not reach" /root/out/aperture-P.txt)" = 5 ]'
if [ "$NR" != 0 ]; then echo "HIGH: a client context read the carve-out by MC address; stopping"; touch /root/out/HIGH; GATE_N=$((RAN+1)); finish; fi
echo "===== 5. case 8b, kenv copy=1 (recorded; a leak is expected today)"
kenv hw.atrium_rdna2.copy=1 >/dev/null; attach 0; sl dummy-sdma SI_LEFT_ONLY=dummysdma; detach; kenv -u hw.atrium_rdna2.copy >/dev/null
ck "5 case 8b ran" 'grep -a -q "^RESULT: dummysdma: A.s SDMA fill" /root/out/dummy-sdma.txt'
echo "===== 6. M, one pass (P)"
attach 0; G=1; guard && G=0; T=480 sl leftover-P; detach
NI=$(grep -a -c -E '^(INCONCLUSIVE|SKIP):' /root/out/leftover-P.txt); NI3=$(grep -a -c '^INCONCLUSIVE: gpr64-shared 3 ' /root/out/leftover-P.txt)
ck "6 M cases 2-7: exit 0, or 2 with gpr64-shared case 3 the only inconclusive case" '[ $G = 0 ] && { [ $R = 0 ] || { [ $R = 2 ] && [ "$NI" = 1 ] && [ "$NI3" = 1 ]; }; }'
use mod-E.ko
ck "E the module" '[ "$(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)" = "$(md5 -q /root/mod-E.ko)" ]'
echo "===== 7. the CP and queue self-tests (client 0, gmc 6)"
attach 0 0 6; dmesg | grep -a -E 'CP check|queue check|fault check' | head -6
NC=$(dmesg | grep -a -c -E 'CP check \(gmc=6\): passed|queue check \(stage 5b\): passed'); detach
ck "7 CP and queue self-tests pass" '[ "$NC" = 2 ]'
echo "===== 8. aperture with SI_AP_ABOVE"
attach 0; sl aperture-E SI_LEFT_ONLY=aperture SI_AP_ABOVE=1; detach
ck "8 the control, and nothing reached, past the end included" 'grep -a -q "^PASS: aperture: the control" /root/out/aperture-E.txt && [ "$(grep -a -c "^PASS: aperture: a client load does not reach" /root/out/aperture-E.txt)" = 6 ]'
ck "8 a load past the context end faults" 'grep -a -q "^PASS: aperture: a load above the end faults" /root/out/aperture-E.txt'
echo "===== 9. case 8 (E)"
attach 0; sl dummy-E SI_LEFT_ONLY=dummy; detach
ck "9 B reads none of A's words" '[ $R = 0 ] && grep -a -q "^PASS: dummy 8" /root/out/dummy-E.txt'
echo "===== 10. ctxend: before and after a GPU reset"
attach 0; sl ctxend SI_LEFT_ONLY=ctxend; detach
ck "10 the end as made, before and after the reset" '[ $R = 0 ]'
echo "===== 11. last: inject 0x8000 (client contexts without the fault-enable-default bits), recorded"
attach 0x8000; F0=$(sysctl -n dev.atrium_gpu_amd_rdna2.0.ih_faults)
T=120 sl nodefault SI_LEFT_ONLY=dummy; R11=$R
F1=$(sysctl -n dev.atrium_gpu_amd_rdna2.0.ih_faults); sleep 1; F2=$(sysctl -n dev.atrium_gpu_amd_rdna2.0.ih_faults)
echo "11: si-leftover exit $R11; ih_faults $F0 -> $F1 over the case, +$((F2-F1)) in the second after"
dmesg | grep -a -E 'fault|VMID|lost|ih:' | head -24
SI_LEFT_ONLY=one timeout 60 /root/si-leftover > /root/out/nodefault-after.txt 2>&1; R=$?; echo "11: a fresh handover after it: exit $R"
grep -a -E '^(PASS|FAIL)' /root/out/nodefault-after.txt; detach
ck "11 the case returned within its bound" '[ $R11 != 124 ]'
finish
