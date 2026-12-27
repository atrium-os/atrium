#!/bin/sh
# copy1 (guest): copy queues for clients (rdna2-copy-bound): the range checks, the 1 GiB in-flight bound, and blame
# for a copy that holds the shared SDMA0 ring. Module C, kenv copy=1 in every arm, each arm its own module load:
#   1. inject 0:       9c (fills, copies, refusals, EBUSY unbind), x3.
#   2. inject 0x10:    9d and 9c hang (SDMA_HANG: A's copy hangs the engine; B behind it is not charged).
#   3. inject 0x20000: 9e and 9g (SETTLE_SHORT: a moving copy at the head is charged after the 10 ms cap), x3 (9e measures a rate).
#   4. inject 0x40000: 9f (SETTLE_NOHEAD: the head never counts as stuck, nobody is charged).
#   5. inject 0x10000: 9c unchecked (the negative control: with the range checks off, a copy into a read-only
#      binding faults and loses its queue, so the checks are what refuses it in 1).
#   6. module R (rdna2-dead-range), the attach-time hq self-test (gmc=6 and client=0: client mode skips the self-tests): a queue hung, reset, ran clean work,
#      hung and reset again: both hangs read failed, the work between reads done. Then its two negative controls, each
#      the old way: 0x100000 (one widened range) must read the work between FAILED; 0x200000 (no range for a compute
#      reset) must read the first hang DONE. Last, after every gated copy check, so it cannot weaken them.
#   7. module M, the merged main tree (rdna2-dummy-main): the dummy-page plant control (inject 0x80000), case 8, and
#      the aperture probe, gated on si-leftover's GATE tokens, so the exact merged code has run once.
# Gated on si-client-test's own PASS/FAIL lines for case 9 only; sections 10-28 skipped. Verdict: the exit status.
sysctl debug.debugger_on_panic=0 kern.panic_reboot_wait_time=0 >/dev/null 2>&1
attach() { kenv hw.atrium_rdna2.psp=4 >/dev/null; kenv hw.atrium_rdna2.gmc=${2:-1} >/dev/null; kenv hw.atrium_rdna2.gfx=1 >/dev/null
  kenv hw.atrium_rdna2.client=${3:-1} >/dev/null; kenv hw.atrium_rdna2.copy=1 >/dev/null; kenv hw.atrium_rdna2.inject=$1 >/dev/null
  kldload /boot/atrium/atrium_gpu_amd_rdna2.ko 2>/dev/null; devctl set driver -f vgapci0 atrium_gpu_amd_rdna2 || echo ATTACH-FAILED; sync; sleep 1; }
detach() { devctl set driver -f atrium_gpu_amd_rdna20 vgapci || echo DETACH-FAILED; sleep 1; kldunload atrium_gpu_amd_rdna2 2>/dev/null
  dmesg -c >> /root/out/dmesg-all.txt; }
mkdir -p /root/out; rm -f /root/out/dmesg-all.txt; dmesg -c >> /root/out/dmesg-all.txt
GATE_N=25 RAN=0 FAILS=0
ck() { RAN=$((RAN+1)); if eval "$2"; then echo "gate ok: $1"; else echo "gate FAIL: $1"; FAILS=$((FAILS+1)); fi; }
# A root-only counter: root on the host reads a number; an ordinary user and a jailed root read nothing.
# Judged by what each prints, not by sysctl's exit status. Each refusal has its control: the same user,
# and the same kind of jail, print kern.ostype. Every step is logged to /root/out/rootonly.txt.
rootonly() { n=dev.atrium_gpu_amd_rdna2.0.$1
  a=$(sysctl -n $n 2>&1); b=$(su -m nobody -c "sysctl -n $n" 2>&1); bc=$(su -m nobody -c "sysctl -n kern.ostype" 2>&1)
  c=$(jail -c path=/ name=ro$$a command=/sbin/sysctl -n $n 2>&1); cc=$(jail -c path=/ name=ro$$b command=/sbin/sysctl -n kern.ostype 2>&1)
  echo "$1: root [$a] nobody [$b] (control [$bc]) jailed root [$c] (control [$cc])" | tee -a /root/out/rootonly.txt
  echo "$a" | grep -q -E '^[0-9]+$' && [ "$bc" = FreeBSD ] && [ "$cc" = FreeBSD ] &&
    ! echo "$b" | grep -q -E '^[0-9]+$' && ! echo "$c" | grep -q -E '^[0-9]+$'; }
SKIP=10,11,12,17,18,19,20,21,22,23,24,25,26,27,28
ct() { n=$1; shift; env SI_SKIP=$SKIP SI_SKIPHANG=1 "$@" timeout ${T:-300} /root/si-client-test > /root/out/$n.txt 2>&1; R=$?
  echo "-- $n: exit $R"; grep -a -E '^(PASS|FAIL|SKIP|INCONCLUSIVE): 9' /root/out/$n.txt; }
# case 9 lines only: "PASS: 9c copy ..." etc.
np() { grep -a -c -E "^PASS: $1" /root/out/$2.txt; }
# The FAIL count, or "none" when no case-9 line passed at all (an empty or cut-short run is not "no FAIL").
nf() { [ "$(grep -a -c -E "^PASS: 9" /root/out/$1.txt)" -gt 0 ] || { echo none; return; }; grep -a -c -E "^FAIL: 9" /root/out/$1.txt; }
cp /root/mod-C.ko /boot/atrium/atrium_gpu_amd_rdna2.ko
echo "module $(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko); si-client-test $(md5 -q /root/si-client-test); kernel $(uname -v | cut -c1-60)"
ck "C the module" '[ "$(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)" = "$(md5 -q /root/mod-C.ko)" ]'
echo "===== 1. 9c, inject 0, x3"
P=0; for i in 1 2 3; do attach 0; ct c9-$i; detach
  [ "$(nf c9-$i)" = 0 ] && [ "$(np '9c copy: a copy into a read-only binding is' c9-$i)" = 1 ] && [ "$(np '9c copy: unbinding a BO a pending copy' c9-$i)" = 1 ] && P=$((P+1)); done
ck "1 9c: no case-9 FAIL, the read-only refusal and the EBUSY unbind pass, 3 of 3" '[ $P = 3 ]'
ck "1 9c ran its copies (the 64 KiB fill and 9 MiB copy)" '[ "$(np "9c copy: a 64 KiB fill and a 9 MiB copy" c9-1)" = 1 ]'
echo "===== 2. 9d and 9c hang, inject 0x10"
attach 0x10; ct c9d SI_COPY_BEHIND=1 SI_COPY_HANG=1; CH=$(sysctl -n dev.atrium_gpu_amd_rdna2.0.copy_charges 2>/dev/null)
RO=0; for n in copy_charges copy_charge_uid copy_uncharged; do rootonly $n && RO=$((RO+1)); done; detach
ck "2 copy_charges, copy_charge_uid, copy_uncharged: root reads them, nobody and a jailed root are refused (3 of 3)" '[ $RO = 3 ]'
ck "2 no case-9 FAIL" '[ "$(nf c9d)" = 0 ]'
ck "2 9d ran (B behind A's hung copy)" '[ "$(np "9d copy behind" c9d)" -ge 1 ]'
ck "2 9c hang: the hung queue is lost" '[ "$(np "9c copy hang: the hung queue is lost" c9d)" = 1 ]'
echo "2: copy_charges $CH (recorded)"
echo "===== 3. 9e and 9g, inject 0x20000, x3"
P=0; for i in 1 2 3; do attach 0x20000; ct c9e-$i SI_COPY_MOVING=1; detach
  [ "$(nf c9e-$i)" = 0 ] && [ "$(np '9e copy moving' c9e-$i)" -ge 1 ] && [ "$(np '9g copy own close' c9e-$i)" -ge 1 ] && P=$((P+1)); done
ck "3 9e and 9g pass, no case-9 FAIL, 3 of 3" '[ $P = 3 ]'
echo "3: the copy rate, per run (recorded):"; grep -a -h -E '^(PASS|FAIL): 9e copy moving: ' /root/out/c9e-*.txt | head -6
echo "===== 4. 9f, inject 0x40000"
attach 0x40000; ct c9f SI_COPY_MOVING=2; detach
ck "4 no case-9 FAIL" '[ "$(nf c9f)" = 0 ]'
ck "4 9f ran (the head never stuck: nobody charged)" '[ "$(np "9f copy moving, head changing" c9f)" -ge 1 ]'
echo "===== 5. the negative control: inject 0x10000 (range checks off)"
attach 0x10000; ct c9u SI_COPY_UNCHECKED=1; detach
ck "5 unchecked: the copy into a read-only binding faults (EIO), not refused" '[ "$(np "9c copy unchecked: a copy into a read-only" c9u)" = 1 ]'
ck "5 unchecked: the read-only BO is unchanged, the faulted queue is lost" '[ "$(np "9c copy unchecked: the read-only BO" c9u)" = 1 ] && [ "$(np "9c copy unchecked: the faulted queue is lost" c9u)" = 1 ]'
ck "5 unchecked: another VM's copy queue runs on" '[ "$(np "9c copy unchecked: another VM" c9u)" = 1 ]'
echo "===== 6. module R: dead ranges across two resets (the hq self-test, gmc=6), and its two negative controls"
cp /root/mod-R.ko /boot/atrium/atrium_gpu_amd_rdna2.ko; echo "module R $(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)"
# attach's args here: inject, gmc, client. gmc=6 with client=0 runs the CP checks and then rdna2_hq_test
# (rdna2_pci.c: client mode sets gmc to 1, no self-tests), as next25's "attach 0 0 6" did.
dr() { attach $1 6 0; dmesg | grep -a -E 'hq: (dead ranges|B reset alone)|queue check \(stage 5b\)|CP check' > /root/out/dead-$2.txt; detach; cat /root/out/dead-$2.txt; }
dr 0 new; dr 0x100000 widen; dr 0x200000 none
ck "6 the self-test ran in all three loads (its result line, passed or FAILED, in each log)" '[ "$(cat /root/out/dead-new.txt /root/out/dead-widen.txt /root/out/dead-none.txt | grep -a -c "queue check (stage 5b): ")" = 3 ] && grep -a -q "queue check (stage 5b): " /root/out/dead-new.txt && grep -a -q "queue check (stage 5b): " /root/out/dead-widen.txt'
ck "6 R the module" '[ "$(md5 -q /root/mod-R.ko)" = "$(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)" ]'
ck "6 both hangs read failed, the work between done, and the self-test passed" 'grep -a -q "the first hang failed" /root/out/dead-new.txt && grep -a -q "the work between done" /root/out/dead-new.txt && grep -a -q "the second hang failed" /root/out/dead-new.txt && grep -a -q "queue check (stage 5b): passed" /root/out/dead-new.txt'
ck "6 control 0x100000 (one widened range): the work between reads FAILED, the self-test fails" 'grep -a -q "the work between FAILED" /root/out/dead-widen.txt && grep -a -q "queue check (stage 5b): FAILED" /root/out/dead-widen.txt'
ck "6 control 0x200000 (no range for a compute reset): the first hang reads DONE, the self-test fails" 'grep -a -q "B.s hung work READS DONE" /root/out/dead-none.txt && grep -a -q "the first hang DONE" /root/out/dead-none.txt && grep -a -q "queue check (stage 5b): FAILED" /root/out/dead-none.txt'
echo "===== 7. module M (the merged main tree): plant, case 8, the aperture"
cp /root/mod-M.ko /boot/atrium/atrium_gpu_amd_rdna2.ko; echo "module M $(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)"
ck "7 M the module" '[ "$(md5 -q /root/mod-M.ko)" = "$(md5 -q /boot/atrium/atrium_gpu_amd_rdna2.ko)" ]'
tok() { grep -a -c -E "^GATE $1 $2\$" /root/out/$3.txt; }
sl() { n=$1; shift; env "$@" timeout 90 /root/si-leftover > /root/out/$n.txt 2>&1; echo "-- $n: exit $?"; grep -a -E '^(FAIL|RESULT|GATE)' /root/out/$n.txt; }
attach 0x80000 1 1; sl m-plant SI_LEFT_ONLY=plant; detach
ck "7 the plant is counted, then zeroed" '[ "$(tok plant-count PASS m-plant)" = 1 ] && [ "$(tok plant-zeroed PASS m-plant)" = 1 ]'
attach 0 1 1; sl m-dummy SI_LEFT_ONLY=dummy
RO=0; for n in ih_faults dummy_dirty; do rootonly $n && RO=$((RO+1)); done; detach
ck "7 ih_faults, dummy_dirty: root reads them, nobody and a jailed root are refused (2 of 2)" '[ $RO = 2 ]'
ck "7 case 8: the control lands, then B reads none" '[ "$(tok d8-control PASS m-dummy)" = 1 ] && [ "$(tok d8-none PASS m-dummy)" = 1 ]'
attach 0 1 1; sl m-aperture SI_LEFT_ONLY=aperture SI_AP_ABOVE=1; detach
ck "7 aperture: both controls, and no target reached" '[ "$(tok ap-control-first PASS m-aperture)" = 1 ] && [ "$(tok ap-control-second PASS m-aperture)" = 1 ] && [ "$(tok ap-reach FAIL m-aperture)" = 0 ] && [ "$(tok ap-reach PASS m-aperture)" = 6 ]'
ck "7 aperture: the code BO target's clear lands now (next26 had EINVAL), and past the end faults" '! grep -a -q "clear failed" /root/out/m-aperture.txt && grep -a -q "^RESULT: aperture: its own code BO (recorded), MC 0x[0-9a-f]*: landed" /root/out/m-aperture.txt && [ "$(tok ap-above-faults PASS m-aperture)" = 1 ]'
dmesg >> /root/out/dmesg-all.txt
NW=$(grep -a -i -c -E 'lock order reversal|sleeping with|panic|failed to assert|mtx_assert' /root/out/dmesg-all.txt)
grep -a -i -E 'lock order reversal|sleeping with|panic' /root/out/dmesg-all.txt | head -8
NA=$(grep -a -c 'fe: client node' /root/out/dmesg-all.txt)
ck "witness: no reversal, assert or panic, in a log that holds every attach" '[ "$NW" = 0 ] && [ "$NA" -ge 12 ]'
echo "gate: $RAN of $GATE_N checks ran, $FAILS failed"; echo "next.sh done"
[ "$RAN" = "$GATE_N" ] && [ "$FAILS" = 0 ]
