#!/bin/bash
# next47, host side. Run it as: box run --who atrium-igpu -q alone --gpu --mem 14 --time 30m -- bash run.sh (box holds both locks). Six guests, one after another; each is a fresh start as on
# 2026-12-28. Everything is under $D and on disk as it happens: steps.log, host.log (per-CPU heartbeat), kernel.log, N/serial.log.
set -u; H=$HOME/atrium-vm-amd64/igpu-tools/next47; cd $H; G="bash $H/guest.sh"; T=$HOME/atrium-vm-amd64/igpu-tools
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
# DRY=1: one guest without the iGPU, to try the plumbing; every attach there fails. DRYM=mod-vgq.ko (no trail) must be stopped before any attach.
PCI=/sys/bus/pci/devices/0000:7c:00.0
# Read only, from sysfs and the kernel log; nothing of the iGPU's own registers is read from the host.
state() { say "iGPU $1: $(cat $PCI/power_state) driver $(basename $(readlink $PCI/driver)); last reset lines: $(grep -a '7c:00.0' $D/kernel.log | tail -2 | sed 's/.*kernel: //' | tr '\n' ';')"; }
. $H/health.sh
# DRY=1: one guest without the iGPU, to try the plumbing; every attach there fails. DRYM=mod-vgq.ko (no trail) must be stopped before any attach.
PCI=/sys/bus/pci/devices/0000:7c:00.0
# Read only, from sysfs and the kernel log; nothing of the iGPU's own registers is read from the host.
state() { say "iGPU $1: $(cat $PCI/power_state) driver $(basename $(readlink $PCI/driver)); last reset lines: $(grep -a '7c:00.0' $D/kernel.log | tail -2 | sed 's/.*kernel: //' | tr '\n' ';')"; }
# The host's health since the run began: kernel errors, or a CPU whose thread did not run for 2 s.
health() { b=$(grep -a -i -E 'hardware error|mce:|AER:|AMD-Vi.*(fault|event|timeout)|IO_PAGE_FAULT|lockup|rcu.*(stall|detected)|BUG:|Oops|hung task|blocked for more|ccp.*(error|fail|timeout)|nvme.*(timeout|reset)' $D/kernel.log | head -3)
  h=$(grep -a -m3 -E 'cpu[0-9]+:([2-9]|[0-9]{2,})[0-9]{3}ms' $D/host.log); [ -z "$b$h" ] || { say "HOST NOT HEALTHY after guest $1: $b $h"; exit 1; }; say "host healthy after guest $1"; }
# number, module, trail, rounds. The steps first, so a freeze at the first try is on record; then the module that froze, unchanged.
while read -r n m t r <&3; do w=each; case $t in -|0) w=bg;; esac; R=$D/$n; mkdir $R; say "guest $n: $m trail $t, $r round(s): start"
  $G up $R $w || { say "guest $n did not start"; $G down $R; exit 1; }
  state "at the start of guest $n"; say "guest $n: up; copying"
  $G run 'mkdir -p /boot/atrium /boot/firmware/amdgpu' && $G put ~/obj-amd64/home/user/freebsd-src/amd64.amd64/sys/ATRIUM/kernel $H/$m /boot/atrium/ && $G run "cp /boot/atrium/$m /boot/atrium/atrium_gpu_amd_rdna2.ko" &&
    $G put $T/fw/*.bin /boot/firmware/amdgpu/ && $G put $H/next.sh $H/$m $H/si-leftover /root/ || { say "guest $n: copy failed"; $G down $R; exit 1; }
  say "guest $n: reboot into the atrium kernel"; $G run 'nextboot -k atrium && sync && (sleep 1; shutdown -r now) >/dev/null 2>&1 &'; sleep 25
  k=0; until $G run 'kenv kernelname' 2>/dev/null | grep -q /boot/atrium/; do k=$((k+1)); [ $k -gt 30 ] && { say "guest $n: no reboot"; $G down $R; exit 1; }; sleep 3; done
  # With a trail: the driver's own first line, said at load before any device is touched, must be in trail.log, or no attach is made.
  if [ $w = each ]; then $G run "kenv hw.atrium_rdna2.trail=$t && kldload /boot/atrium/atrium_gpu_amd_rdna2.ko && kldunload atrium_gpu_amd_rdna2" > $R/load.txt 2>&1
    L=$(grep -a -m1 -E '^@s [0-9]+ cpu[0-9]+ load '"$t 0\$" $R/trail.log); [ -n "$L" ] || { say "guest $n: NO TRAIL from the driver at load: stopped before any attach: $(tail -1 $R/load.txt)"; $G down $R; exit 1; }; say "guest $n: trail path ok: $L"; fi
  say "guest $n: the run"; timeout 900 $G run "DRY=${DRY:-} sh /root/next.sh $m $t $r > /root/next.txt 2>&1"; rc=$?
  $G get /root/next.txt $R/; $G get '/root/out/*' $R/; say "guest $n: rc $rc; $(grep '^REPORT.*runs' $R/next.txt)"
  # And the steps of the run itself: SMU messages, PSP commands and doorbells.
  if [ $w = each ]; then X=$(for s in 'smu>' 'psp>' doorbell; do echo "$s $(grep -a -c "^@s .* $s" $R/trail.log)"; done | tr '\n' ' '); say "guest $n: trail lines: $X"
    [ "${DRY:-}" = 1 ] || ! echo " $X" | grep -q ' 0 ' || { say "guest $n: a kind of trail line is missing: stopped"; $G down $R; exit 1; }; fi
  say "$($G down $R)"; [ $rc = 0 ] || [ "${DRY:-}" = 1 ] || { say "guest $n: stopped here, to look first"; exit 1; }; state "after guest $n"; health $n
done 3< <([ "${DRY:-}" = 1 ] && echo "1 ${DRYM:-mod-trail.ko} 1 1" || cat <<L
1 mod-trail.ko 1 1
2 mod-trail.ko 1 1
3 mod-trail.ko 1 1
4 mod-trail.ko 0 1
5 mod-vgq.ko - 1
6 mod-vgq.ko - 2
L
)
say "all guests ran and the host did not freeze"; echo $D
