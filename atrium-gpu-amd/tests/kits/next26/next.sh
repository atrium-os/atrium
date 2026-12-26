#!/bin/sh
# next26 (guest): the fault-default (dummy) page and the aperture probe, again, with a positive control for every writer.
#  D = rdna2-dummy-page (zeroed at every handover, client contexts end at 68 GiB, sysctl dummy_plant).
#   1. one handover x3.  2. (inject 0x80000) a planted word is counted, logged and zeroed at the next handover (the check's own control).
#   3. case 8, compute stores: the control lands; B reads none.  4. the same under 0x100 (recorded).
#   5. the aperture probe: the control reads a data BO (first after attach, recorded; again after a second handover, gated); nothing else reads (else HIGH: stop); past the end faults.
#   6. case 8b, the copy engine (copy=1): the control lands (recorded).  7. case 8d, the CP's WRITE_DATA: the control lands (recorded).
#   8. ctxend.  9. M, one pass.  The dummy page's writes per case are recorded, not gated.
# The verdict is the exit status: every declared check ran and passed.
sysctl debug.debugger_on_panic=0 kern.panic_reboot_wait_time=0 >/dev/null 2>&1
attach() { kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=${3:-1} >/dev/null
  kenv hw.atrium_rdna2.gfx=1 >/dev/null; kenv hw.atrium_rdna2.client=${2:-1} >/dev/null; kenv hw.atrium_rdna2.inject=${1:-0} >/dev/null
  kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null; devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED; sync; sleep 1; }
detach() { devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED; sleep 1; dmesg -c >> /root/out/dmesg-all.txt; }
mkdir -p /root/out
GATE_N=17 RAN=0 FAILS=0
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
# The gate reads si-leftover's fixed tokens ("GATE <case> PASS|FAIL|SKIP"), never its free text.
tok() { grep -a -c -E "^GATE $1 $2\$" /root/out/$3.txt; }
use mod-D.ko
ck "D the module" '[ "$(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)" = "$(md5 -q /root/mod-D.ko)" ]'
echo "===== 1. one handover x3"
P=0; for i in 1 2 3; do attach 0; guard && SI_LEFT_ONLY=one timeout 60 /root/si-leftover > /root/out/one-$i.txt 2>&1 && P=$((P+1)); detach; done
echo "1: $P of 3"; ck "1 one handover 3 of 3" '[ $P = 3 ]'
echo "===== 2. the handover check's own control: a planted word"
attach 0x80000; sl plant SI_LEFT_ONLY=plant; dmesg | grep -a -E 'dummy page' | head -4
NP=$(dmesg | grep -a -c 'the dummy page held 2 non-zero words (the first two 0x9a17c0de'); detach
ck "2 counted at the next handover, with its log line" '[ "$(tok plant-count PASS plant)" = 1 ] && [ "$NP" = 1 ]'
ck "2 and zeroed" '[ "$(tok plant-zeroed PASS plant)" = 1 ]'
echo "===== 3. case 8: compute stores (cleaner on)"
attach 0; sl dummy-on SI_LEFT_ONLY=dummy; detach
ck "3 the control: A's store lands at a mapped address" '[ "$(tok d8-control PASS dummy-on)" = 1 ]'
ck "3 B reads none of A's words (only after the control)" '[ "$(tok d8-control PASS dummy-on)" = 1 ] && [ "$(tok d8-none PASS dummy-on)" = 1 ]'
echo "===== 4. case 8 under 0x100 (no clean, no zeroing; recorded)"
attach 0x100; sl dummy-off SI_LEFT_ONLY=dummy; detach
ck "4 the control lands" '[ "$(tok d8-control PASS dummy-off)" = 1 ]'
echo "===== 5. the aperture probe (68 GiB end, SI_AP_ABOVE)"
attach 0; sl aperture SI_LEFT_ONLY=aperture SI_AP_ABOVE=1; detach
NR=$(tok ap-reach FAIL aperture)
echo "5: the control as the first work after attach (recorded): $(grep -a -E '^GATE ap-control-first ' /root/out/aperture.txt)"
ck "5 the control reads a data BO of its own, after a second handover" '[ "$(tok ap-control-second PASS aperture)" = 1 ]'
ck "5 no target reads a canary or a non-zero word (only with the control passing)" '[ "$(tok ap-control-second PASS aperture)" = 1 ] && [ "$NR" = 0 ] && [ "$(tok ap-reach PASS aperture)" = 6 ]'
ck "5 a load past the context end faults" '[ "$(tok ap-above-faults PASS aperture)" = 1 ]'
if [ "$NR" != 0 ]; then echo "HIGH: a client context read the carve-out by MC address; stopping"; touch /root/out/HIGH; GATE_N=$((RAN+1)); finish; fi
echo "===== 6. case 8b: the copy engine (kenv copy=1; recorded)"
kenv hw.atrium_rdna2.copy=1 >/dev/null; attach 0; sl dummy-sdma SI_LEFT_ONLY=dummysdma; detach; kenv -u hw.atrium_rdna2.copy >/dev/null
ck "6 the control: A's SDMA fill lands at a mapped address" '[ "$(tok d8b-control PASS dummy-sdma)" = 1 ]'
ck "6 case 8b ran" '[ "$(tok d8b-ran PASS dummy-sdma)" = 1 ]'
echo "===== 7. case 8d: the CP (WRITE_DATA; recorded)"
attach 0; sl dummy-cp SI_LEFT_ONLY=dummycp; detach
ck "7 the control: A's CP write lands at a mapped address" '[ "$(tok d8d-control PASS dummy-cp)" = 1 ]'
ck "7 case 8d ran (only after the control)" '[ "$(tok d8d-ran PASS dummy-cp)" = 1 ]'
echo "===== 8. ctxend: before and after a GPU reset"
attach 0; sl ctxend SI_LEFT_ONLY=ctxend; detach
ck "8 the end as made, before and after the reset" '[ $R = 0 ]'
echo "===== 9. M, one pass"
attach 0; G=1; guard && G=0; T=480 sl leftover; detach
NI=$(grep -a -c -E '^(INCONCLUSIVE|SKIP):' /root/out/leftover.txt); NI3=$(grep -a -c -E '^INCONCLUSIVE: ([a-z0-9-]+ )?gpr64-shared 3 |^INCONCLUSIVE: gpr64-shared 3 ' /root/out/leftover.txt)
ck "9 M cases 2-7: exit 0, or 2 with gpr64-shared case 3 the only inconclusive case" '[ $G = 0 ] && { [ $R = 0 ] || { [ $R = 2 ] && [ "$NI" = 1 ] && [ "$NI3" = 1 ]; }; }'
echo "recorded: the fault-default page written, per case:"; grep -a -h -E '^GATE d8d?-written ' /root/out/dummy-*.txt
echo "recorded: EIOs no other line names (a reset dropped the work):"; grep -a -c 'dropped by an engine or GPU reset' /root/out/dmesg-all.txt
finish
