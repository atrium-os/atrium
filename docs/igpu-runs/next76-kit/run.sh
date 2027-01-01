#!/bin/bash
# next76, host side: run.sh 2 | 3, which cold boot. See README. A failed check, a given-up GPU or a host that is not healthy ends the run.
# Everything is under $D and on disk as it happens: steps.log, host.log (per-CPU heartbeat), kernel.log, N/serial.log (the driver's own lines and each step).
set -u; BOOT=${1:-}; H=$HOME/atrium-vm-amd64/igpu-tools/next76; cd $H; G="bash $H/guest.sh"; T=$HOME/atrium-vm-amd64/igpu-tools
D=$HOME/atrium-vm-amd64/hang-$(date -u +%Y%m%dT%H%M%SZ); mkdir -p $D
ST=$H/STATUS; status() { echo "$(date "+%F %T %Z") $*" >> $ST; echo "$*" > $D/STATUS; sync $ST $D/STATUS; }
say() { echo "$(date -u +%T.%3N) $*" | tee -a $D/steps.log; sync -d $D/steps.log; }
OWED=$T/POWER-CYCLE-OWED	# written before the guest that loses a ping; only a new boot lifts it, and that boot must follow a full power-off
last() { rc=$?; [ $rc = 0 ] && status "FINISHED, boot $BID: $(tail -1 $D/steps.log)" || status "ENDED rc $rc, boot ${BID:-}: $(grep -a -E 'STOP|POWER|not|NOT|FAILED|GATING|reset|stopped' $D/steps.log | tail -3 | cut -c1-300 | tr '\n' ' ')"; }
trap last EXIT; BID=$(cat /proc/sys/kernel/random/boot_id); WORD=$T/POWERED-OFF	# this boot's id, then the owner's word that the machine was powered off before it
case $BOOT in 2) SEED=5;; 3) SEED=7;; *) say "run.sh 2 or run.sh 3: nothing started"; exit 1;; esac
status "cold boot $BOOT started, boot $BID, kernel $(uname -r), the owner's word: $(sed -n 2p $WORD 2>/dev/null)"
if [ "${DRY:-}" != 1 ]; then
[ "$(head -1 $WORD 2>/dev/null)" = "$BID" ] && [ -n "$(sed -n 2p $WORD)" ] || { say "no word of the owner that the machine was powered off before this boot: nothing started"; exit 1; }
journalctl -b -1 --no-pager -o cat -n 300 | grep -q 'Reached target poweroff.target' || { say "the boot before this one did not end in a power-off: nothing started"; exit 1; }
[ "$(journalctl -k -b --no-pager -o cat | grep -c 'vfio-pci 0000:7c:00.0: resetting')" = 0 ] || { say "the iGPU was used in this boot, so it is not a cold one: nothing started"; exit 1; }
fi
[ "${DRY:-}" = 1 ] || [ ! -e $OWED ] || [ "$(head -1 $OWED)" != "$(cat /proc/sys/kernel/random/boot_id)" ] || { say "a power cycle is owed since this boot: nothing started"; exit 1; }
md5sum -c --quiet MANIFEST.md5 || { say "the kit is not the sealed one"; exit 1; }
if [ "${DRY:-}" != 1 ]; then
bash capture.sh status > $D/capture.txt 2>&1; tail -1 $D/capture.txt
[ $BOOT = 3 ] || [ $(($(date +%s) - $(stat -c %Y $H/power.log 2>/dev/null || echo 0))) -lt 10 ] && { [ $BOOT = 3 ] || grep -q '^# max' $H/power.log; } || { say "powerlog.sh is not running: nothing started"; exit 1; }
grep -q '^CAPTURE ON' $D/capture.txt || { say "crash recording is not on: nothing started"; exit 1; }
[ "$(basename $(readlink /sys/bus/pci/devices/0000:7c:00.0/driver))" = vfio-pci ] || { say "the iGPU is not on vfio-pci"; exit 1; }
[ "${BOX_LOCKS:-}" = "cpu:exclusive gpu:exclusive" ] || { say "not under box with both locks: ${BOX_LOCKS:-none}"; exit 1; }
for i in 1 2 3 4 5 6; do b=$(ps -eo comm=,args= | grep -E '^(vaahana|qemu)|UnrealEditor|gamescope|[Hh]eroic/.*\.exe|wineserver|vkmark|glmark|steamapps' | grep -v grep | head -1 | cut -c1-90)
  [ -z "$b" ] && [ $(free -g | awk '/Mem:/{print $7}') -ge 24 ] || { say "the machine is in use: ${b:-memory}"; exit 1; }; sleep 10; done
fi
# Nothing else busy on the host: over 60 s the CPUs outside this run used at most QUIET cores, or no guest starts. Tried for 10 min.
quiet() { [ "${DRY:-}" = 1 ] && return 0; local i b; for i in 1 2 3 4 5 6 7 8 9 10; do b=$(python3 -I $H/cpulog.py once 60 ${QUIET:-0.4}) && { say "quiet: $b"; return 0; }; say "not quiet, try $i: $b"; done; return 1; }
# The owner's apps closed, for the watts of cold boot 2: any of these alone spoiled a comparison in next74. Waited for, 20 min at most.
APPS='claude-desktop|antigravity-app|language_server|firefox|chrome|UnrealEditor|steam|heroic|code'
if [ "${DRY:-}" != 1 ] && [ $BOOT = 2 ]; then for i in $(seq 1 120); do a=$(ps -eo comm= | grep -xE "$APPS" | sort | uniq -c | tr -s ' \n' ' '); [ -n "$a" ] || break; [ $((i % 6)) != 1 ] || say "waiting for these to be closed:$a"; sleep 10; done
[ -z "$a" ] || { say "still open after 20 min:$a: nothing started"; exit 1; }; say "no app open"; fi
(cd $T/fw && md5sum *.bin) > $D/firmware.md5; say "firmware: $(wc -l < $D/firmware.md5) files, md5 of the list $(md5sum < $D/firmware.md5 | cut -c1-32)"
./hostrec $D/host.log & HR=$!
python3 -I dsync.py $D/kernel.log journalctl -k -f -n 0 -o short-precise & JR=$!
python3 -I cpulog.py log $D/cpu.log $D & CR=$!
trap 'last; kill $HR $JR $CR ${WA:-} 2>/dev/null; sync' EXIT
# DRY=1: the guests without the iGPU, to try the plumbing; every attach there fails, and so does every part.
PCI=/sys/bus/pci/devices/0000:7c:00.0
# Read only, from sysfs and the kernel log; nothing of the iGPU's own registers is read from the host.
state() { say "iGPU $1: $(cat $PCI/power_state) driver $(basename $(readlink $PCI/driver)); last reset lines: $(grep -a '7c:00.0' $D/kernel.log | tail -2 | sed 's/.*kernel: //' | tr '\n' ';')"; }
. $H/health.sh
# No guest starts unless its worst case still fits the slot: up to 6 min to come up, 7 for the reboot, its own limit, and some copying.
LIMIT=${LIMIT:-10200}; FAILED= L=
# The guest's clock less the host's, before and after: the power log is the host's, the arms' times are the guest's.
clk() { local a=$EPOCHREALTIME g; g=$($G run 'date +%s'); echo "$a $g $EPOCHREALTIME" >> $R/clock; }
owe() { [ "${DRY:-}" != 1 ] || return 0; local b; b=$(cat /proc/sys/kernel/random/boot_id); [ "$(head -1 $OWED 2>/dev/null)" != "$b" ] || return 0
  printf '%s\n%s\n' "$b" "next76 guest ${n:-}, $(date): full power-off before any iGPU guest" > $OWED; sync $OWED
  status "A FULL POWER-OFF IS OWED before any iGPU guest. The kit cannot tell a warm reboot from a power-off: only Shankar's word that the machine was powered off releases the guard (../POWER-CYCLE-OWED and the GPU bookings)"
  local t0 i; t0=$(date +%s); for i in 0 1 2 3 4 5 6; do	# a booking is 24 h at most: seven in a row
    ${BOOK:-/data/booking/book} add atrium-igpu gpu "@$((t0 + i * 86400))" "@$((t0 + (i + 1) * 86400))" 'iGPU: FULL POWER-OFF OWED (next76). Released by atrium-igpu after it' 2>&1 | tee -a $D/steps.log; done; }
power() { owe; say "THE HOST NEEDS A POWER CYCLE before the next iGPU guest (the reset at a guest's exit is not a full one)"; }
# number, script, its limit in seconds, does a failed check end the run (stop) or not (go).
while read -r n s t w <&3; do [ -n "$n" ] || continue; [ $n -ge ${FROM:-0} ] || continue
  [ $((SECONDS + t + 840)) -le $LIMIT ] || { say "guest $n: not started, $((SECONDS / 60)) min gone and it can take $(((t + 840) / 60)): stopped cleanly"; FAILED="$FAILED $s:not-run"; break; }
  [ $s != light ] || quiet || { say "guest $n: the machine is busy: nothing started"; exit 1; }
  R=$D/$n; mkdir $R; say "guest $n: $s: start"
  $G up $R bg || { say "guest $n did not start"; $G down $R; exit 1; }
  state "at the start of guest $n"
  $G run 'mkdir -p /boot/atrium /boot/firmware/amdgpu' && $G put ~/obj-amd64/home/user/freebsd-src/amd64.amd64/sys/ATRIUM/kernel $H/mod-vgq.ko /boot/atrium/ && $G run "cp /boot/atrium/mod-vgq.ko /boot/atrium/atrium_gpu_amd_rdna2.ko" &&
    $G put $T/fw/*.bin /boot/firmware/amdgpu/ && $G put $H/{lib,$s}.sh $H/si-leftover $H/mod-{vgq,armed}.ko /root/ || { say "guest $n: copy failed"; $G down $R; exit 1; }
  say "guest $n: reboot into the atrium kernel"; $G run 'nextboot -k atrium && sync && (sleep 1; shutdown -r now) >/dev/null 2>&1 &'; sleep 25
  k=0; until $G run 'kenv kernelname' 2>/dev/null | grep -q /boot/atrium/; do k=$((k+1)); [ $k -gt 30 ] && { say "guest $n: no reboot"; $G down $R; exit 1; }; sleep 3; done
  # A machine that stays busy: the power guest is told to end before its next arm.
  WR=; [ $s != light ] || { while sleep 60; do b=$(python3 -I $H/cpulog.py busy $D/cpu.log) && { say "THE HOST STAYS BUSY ($b): no more arms"; $G run 'touch /root/stop'; break; }; done & WR=$!; }
  # A host error while the guest runs: the guest ends before its next step, and the run after it.
  ( while sleep 10; do e=$(D=$D; . $H/health.sh; say() { echo "$*"; }; health $n) || { echo "$e" > $R/host-error; say "$e"; $G run 'touch /root/stop'; break; }; done ) & WA=$!
  clk; say "guest $n: the run"; timeout $t $G run "SEED=$SEED WS=${WS:-600} AC=${AC:-3000} PS=${PS:-60} ARM_S=${ARM_S:-150} sh /root/$s.sh > /root/next.txt 2>&1"; rc=$?; [ -z "$WR" ] || kill $WR 2>/dev/null; kill $WA 2>/dev/null
  # 124: over its limit; 255: the guest does not answer. An ELF core of it, taken before it is reset.
  if [ $rc = 255 ]; then say "guest $n does not answer: a core of it first"; printf 'pause\ndump %s/guest.core\n' "$R" | timeout 600 socat - UNIX-CONNECT:$R/ctl.sock > $R/ctl.txt 2>&1; ls -la $R/guest.core; else clk
    $G get /root/next.txt $R/; $G get '/root/out/*' $R/; fi
  grep -a -E '^VGQ|^gate FAIL|^STOP|^REPORT (power|wakes|queues by|busy apps|compute stops|handover, middle|allows put off|arm|power|gap|probe|copies|silent|soak|use)' $R/next.txt | cut -c1-400 | tee -a $D/steps.log; say "guest $n: $s: rc $rc"
  [ $s != light ] || { cp $H/power.log $R/power.log; cp $D/cpu.log $R/cpu.log; python3 -I $H/light.py $R/power.log $R/next.txt $R/clock $R/cpu.log | tee -a $D/steps.log $R/light.txt
    # Whatever the watts say, they do not fail the run: COSTS is for the owner to decide, NO RESULT (too noisy, or cut short because the host was busy) is reported.
    L=$(grep '^LIGHT: ' $R/light.txt); L=${L:-LIGHT: NO RESULT: light.py failed}
    [ $rc != 1 ] || ! grep -q '^REPORT power: STOPPED before' $R/next.txt || ! grep -q '^gate ok: witness' $R/next.txt || [ -e $R/host-error ] || rc=0; }
  # A wake that found RLC power gating on is a finding in itself, whatever else passed.
  b=$(grep -a -H 'pg_found: [1-9]' $R/*.txt | sed 's#.*/##' | head -5 | tr '\n' ';'); [ -z "$b" ] || { say "guest $n: A WAKE FOUND GATING ON: $b"; [ $rc != 0 ] || rc=1; }
  sync -f $R; say "guest $n: its results are on disk ($(ls $R | wc -l) files)"
  say "$($G down $R)"
  [ $rc = 0 ] || FAILED="$FAILED $s:$rc"
  [ $rc != 3 ] || { say "guest $n: GFX TAKEN AS LOST, OR THE SMU SILENT: everything stops"; power; exit 1; }
  case $rc in 0|1) ;; *) [ "${DRY:-}" = 1 ] || { say "guest $n: stopped here, to look first"; exit 1; };; esac
  ! grep -a -q '^STOP: ' $R/next.txt || [ "${DRY:-}" = 1 ] || { say "guest $n: stopped at the first fault"; exit 1; }
  [ $rc = 0 ] || [ $w = go ] || [ "${DRY:-}" = 1 ] || { say "guest $n: stopped here, to look first"; exit 1; }
  state "after guest $n"; health $n
done 3< <(cat ${TABLE:-/dev/stdin} <<L
1 soak 2400 stop
$([ $BOOT != 2 ] || echo 2 light 3900 stop)
L
)
say "finished and the host did not freeze; cold boot $BOOT: ${FAILED:-every part passed}${L:+; $L}"; echo $D
[ -z "$FAILED" ]
