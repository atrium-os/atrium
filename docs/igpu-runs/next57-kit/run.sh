#!/bin/bash
# next57, host side. Run it as: box run --who atrium-igpu -q alone --gpu --mem 14 --time 60m -- env LIMIT=3600 bash run.sh (box holds both locks).
# GFXOFF on, as in both freezes. Guest 0: the queue setup, GFXOFF not yet. Guest 1 loses a ping on purpose: the guard the later guests rely on.
# Guest 2: old against new setup after a GFXOFF wake, 14 rounds. Only if the new one keeps the job there (the gate) do guests 3 to 5 soak it.
# Everything is under $D and on disk as it happens: steps.log, host.log (per-CPU heartbeat), kernel.log, N/serial.log, N/trail.log.
set -u; H=$HOME/atrium-vm-amd64/igpu-tools/next57; cd $H; G="bash $H/guest.sh"; T=$HOME/atrium-vm-amd64/igpu-tools
D=$HOME/atrium-vm-amd64/hang-$(date -u +%Y%m%dT%H%M%SZ); mkdir -p $D
say() { echo "$(date -u +%T.%3N) $*" | tee -a $D/steps.log; sync -d $D/steps.log; }
md5sum -c --quiet MANIFEST.md5 || { say "the kit is not the sealed one"; exit 1; }
if [ "${DRY:-}" != 1 ]; then
bash capture.sh status > $D/capture.txt 2>&1; tail -1 $D/capture.txt
grep -q '^CAPTURE ON' $D/capture.txt || { say "crash recording is not on: nothing started"; exit 1; }
[ "$(basename $(readlink /sys/bus/pci/devices/0000:7c:00.0/driver))" = vfio-pci ] || { say "the iGPU is not on vfio-pci"; exit 1; }
[ "${BOX_LOCKS:-}" = "cpu:exclusive gpu:exclusive" ] || { say "not under box with both locks: ${BOX_LOCKS:-none}"; exit 1; }
for i in 1 2 3 4 5 6; do b=$(ps -eo comm=,args= | grep -E '^(vaahana|qemu)|UnrealEditor|gamescope|[Hh]eroic/.*\.exe|wineserver|vkmark|glmark|steamapps' | grep -v grep | head -1 | cut -c1-90)
  [ -z "$b" ] && [ $(free -g | awk '/Mem:/{print $7}') -ge 24 ] || { say "the machine is in use: ${b:-memory}"; exit 1; }; sleep 10; done
fi
./hostrec $D/host.log & HR=$!
python3 -I dsync.py $D/kernel.log journalctl -k -f -n 0 -o short-precise & JR=$!
trap 'kill $HR $JR 2>/dev/null; sync' EXIT
# DRY=1: one guest without the iGPU, to try the plumbing; every attach there fails. DRYM=a module without a trail must be stopped before any attach.
PCI=/sys/bus/pci/devices/0000:7c:00.0
# Read only, from sysfs and the kernel log; nothing of the iGPU's own registers is read from the host.
state() { say "iGPU $1: $(cat $PCI/power_state) driver $(basename $(readlink $PCI/driver)); last reset lines: $(grep -a '7c:00.0' $D/kernel.log | tail -2 | sed 's/.*kernel: //' | tr '\n' ';')"; }
. $H/health.sh
# The slot booked is --time long (box only flags an overrun, others wait for it). So no guest starts unless its worst case still fits: up to 6 min to
# come up, 7 for the reboot, 15 for the runs, 1 to go down, and some copying.
LIMIT=${LIMIT:-9000}; GUEST_MAX=1740
arm() { cat $D/2/ones 2>/dev/null | awk -v a=$1 '$2==a{n++; l+=$8} END{print n+0, l+0}'; }
gate() { local a b c m; read -r a b < <(arm map3); read -r c m < <(arm ctl3); say "gate: map3 lost $b of $a, ctl3 lost $m of $c"; [ $a = 14 ] && [ $c = 14 ] && [ $b -le 1 ] && [ $m -ge 9 ]; }
# realping DIR ARMS: did a guest other than the deliberate one lose a ping, or did the driver give GFX up (a silent KIQ with GFXOFF on)?
realping() { [ $2 != lost ] && cat $1/ones $1/next.txt $1/dmesg-all.txt $1/serial.log 2>/dev/null | grep -a -q -E '^ONE .* other-(ping|dead) |KIQ SILENT|PING LOST'; }
# number, module, trail, rounds, arms (next.sh).
while read -r n m t r a <&3; do [ $n -ge ${FROM:-0} ] || continue	# FROM=2: go on after guest 1
  [ $((SECONDS + GUEST_MAX)) -le $LIMIT ] || { say "guest $n: not started, $((SECONDS / 60)) min gone and a guest can take $((GUEST_MAX / 60)): stopped cleanly"; exit 1; }
  [ $n != 3 ] || [ "${DRY:-}" = 1 ] || gate || { say "the fix did not clearly cure the lost job: no soak, stopped cleanly"; break; }
  w=each; case $t in -|0) w=bg;; esac; R=$D/$n; mkdir $R; say "guest $n: $m trail $t, $a x $r: start"
  $G up $R $w || { say "guest $n did not start"; $G down $R; exit 1; }
  state "at the start of guest $n"; say "guest $n: up; copying"
  $G run 'mkdir -p /boot/atrium /boot/firmware/amdgpu' && $G put ~/obj-amd64/home/user/freebsd-src/amd64.amd64/sys/ATRIUM/kernel $H/$m /boot/atrium/ && $G run "cp /boot/atrium/$m /boot/atrium/atrium_gpu_amd_rdna2.ko" &&
    $G put $T/fw/*.bin /boot/firmware/amdgpu/ && $G put $H/next.sh $H/si-leftover $H/$m /root/ || { say "guest $n: copy failed"; $G down $R; exit 1; }
  say "guest $n: reboot into the atrium kernel"; $G run 'nextboot -k atrium && sync && (sleep 1; shutdown -r now) >/dev/null 2>&1 &'; sleep 25
  k=0; until $G run 'kenv kernelname' 2>/dev/null | grep -q /boot/atrium/; do k=$((k+1)); [ $k -gt 30 ] && { say "guest $n: no reboot"; $G down $R; exit 1; }; sleep 3; done
  # With a trail: the driver's own first line, said at load before any device is touched, must be in trail.log, or no attach is made.
  if [ $w = each ]; then $G run "kenv hw.atrium_rdna2.trail=$t && kldload /boot/atrium/atrium_gpu_amd_rdna2.ko && kldunload atrium_gpu_amd_rdna2" > $R/load.txt 2>&1
    L=$(grep -a -m1 -E '^@s [0-9]+ cpu[0-9]+ load '"$t 0\$" $R/trail.log); [ -n "$L" ] || { say "guest $n: NO TRAIL from the driver at load: stopped before any attach: $(tail -1 $R/load.txt)"; $G down $R; exit 1; }; say "guest $n: trail path ok: $L"; fi
  say "guest $n: the run"; timeout 900 $G run "DRY=${DRY:-} sh /root/next.sh $m $t $r $a > /root/next.txt 2>&1"; rc=$?
  $G get /root/next.txt $R/; $G get '/root/out/*' $R/; grep -E "^ARM|^REGS|^REPORT lost|^REPORT queues" $R/next.txt | tee -a $D/steps.log; say "guest $n: rc $rc; $(grep '^REPORT.*runs' $R/next.txt)"
  # And the steps of the run itself: SMU messages, PSP commands and doorbells.
  if [ $w = each ]; then X=$(for s in 'smu>' 'psp>' doorbell; do echo "$s $(grep -a -c "^@s .* $s" $R/trail.log)"; done; [ $a = all ] && echo "reads $(grep -a -c '^@r' $R/trail.log)"); X=$(echo "$X" | tr '\n' ' '); say "guest $n: trail lines: $X"
    [ "${DRY:-}" = 1 ] || ! echo " $X " | grep -q ' 0 ' || { say "guest $n: a kind of trail line is missing: stopped"; $G down $R; exit 1; }; fi
  say "$($G down $R)"; realping $R $a && { say "guest $n: A PING WAS REALLY LOST OR THE KIQ WENT SILENT: everything stops. THE HOST NEEDS A POWER CYCLE before the next iGPU guest (the reset at a guest's exit is not a full one)"; exit 1; }
  [ $rc = 0 ] || [ "${DRY:-}" = 1 ] || { say "guest $n: stopped here, to look first"; exit 1; }; state "after guest $n"; health $n
done 3< <([ "${DRY:-}" = 1 ] && echo "1 mod-wake.ko 1 1 ${DRYA:-all}" || cat <<L
0 mod-wake.ko 1 1 quick
1 mod-wake.ko 1 1 lost
2 mod-wake.ko 1 14 wake
3 mod-wake.ko 1 25 soak
4 mod-wake.ko 1 25 soak
5 mod-wake.ko 1 25 soak
L
)
for a in ctl3 map3 fix3 pgon3 pgmap3 oldpg oldmap soak; do cat $D/[0-9]/ones 2>/dev/null | awk -v a=$a '$2==a{n++; j+=$6; l+=$8} END{if(n)print "TOTAL " a ": lost " l " of " j " jobs in " n " attaches"}' | tee -a $D/steps.log; done
say "finished and the host did not freeze"; echo $D
