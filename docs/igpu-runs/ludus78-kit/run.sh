#!/bin/bash
# ludus78/run.sh: the Ludus gate on the iGPU twice: power saving off (the control), then as the driver has it (on). See README.
# run.sh rehearse: the same gate without the iGPU (ludus-gamemode), once: everything built, the packages fetched, the plumbing tried.
set -u; MODE=${1:-}; K=$HOME/atrium-vm-amd64/igpu-tools/ludus78; T=$HOME/atrium-vm-amd64/igpu-tools; W=$HOME/atrium-scratch/w/ludus-dec29; cd $K
D=$HOME/atrium-vm-amd64/ludus-$(date -u +%Y%m%dT%H%M%SZ); mkdir -p $D
say() { echo "$(date -u +%T.%3N) $*" | tee -a $D/steps.log; sync -d $D/steps.log; }
BID=$(cat /proc/sys/kernel/random/boot_id); last() { rc=$?; [ $rc = 0 ] && e=FINISHED || e="ENDED rc $rc"; echo "$(date "+%F %T %Z") $e, $MODE, boot $BID: $(tail -1 $D/steps.log)" >> $K/STATUS; kill ${HR:-} ${JR:-} 2>/dev/null; sync; }
trap last EXIT; say "mode $MODE, boot $BID, kernel $(uname -r), gate $(git -C $W log -1 --format=%h)"
case $MODE in run|rehearse) ;; *) say "run.sh run | rehearse: nothing started"; exit 1;; esac
[ -z "$(git -C $W status --porcelain --untracked-files=no)" ] || { say "the gate's tree is changed: nothing started"; exit 1; }
if [ $MODE = run ]; then
  md5sum -c --quiet MANIFEST.md5 || { say "the kit is not the sealed one"; exit 1; }
  [ "$(git -C $W log -1 --format=%H)" = "$(cat GATE)" ] || { say "the gate's tree is not the sealed commit: nothing started"; exit 1; }
  [ "$(head -1 $T/POWER-CYCLE-OWED 2>/dev/null)" != "$BID" ] || { say "a power cycle is owed since this boot: nothing started"; exit 1; }
  bash capture.sh status > $D/capture.txt 2>&1; grep -q '^CAPTURE ON' $D/capture.txt || { say "crash recording is not on: nothing started"; exit 1; }
  [ "$(basename $(readlink /sys/bus/pci/devices/0000:7c:00.0/driver))" = vfio-pci ] || { say "the iGPU is not on vfio-pci"; exit 1; }
  [ "${BOX_LOCKS:-}" = "cpu:exclusive gpu:exclusive" ] || { say "not under box with both locks: ${BOX_LOCKS:-none}"; exit 1; }
fi
b=$(ps -eo comm=,args= | grep -E '^(vaahana|qemu)|UnrealEditor|gamescope|[Hh]eroic/.*\.exe|wineserver' | grep -v grep | head -1 | cut -c1-90); [ -z "$b" ] || { say "the machine is in use: $b"; exit 1; }
./hostrec $D/host.log & HR=$!
python3 -I dsync.py $D/kernel.log journalctl -k -f -n 0 -o short-precise & JR=$!
. ./health.sh
export VMDIR=$HOME/atrium-vm-amd64-ludus ARCH=amd64 CARGO_NET_OFFLINE=true LUDUS_GUEST_PKGS=network SMP=4 MEM=8G VAAHANA_BIN=$K/vaahana-1228 VAAHANA_ACCEL=kvm ATRIUM_TEST_SSH_PORT=6222
export LUDUS_IGPU_KMOD=$K/rdna2-nodebug.ko LUDUS_IGPU_KMOD_MD5=$(md5sum < $K/rdna2-nodebug.ko | cut -c1-32); . "$HOME/.cargo/env"
stopguest() { VM_SSH_PORT=6222 VSSH_CONNECT_TIMEOUT=10 timeout 30 $W/scripts/vssh 'shutdown -p now' > /dev/null 2>&1; }
# arm NAME GATE GFXOFF: one gate on a guest of its own. A host error, or 50 min, shuts that guest down, which fails the gate and ends the run.
arm() { local n=$1 R=$D/$1 rc w; mkdir $R $R/tmp; say "$n: start"
  ( t=0; while sleep 10; do t=$((t + 10)); e=$(say() { echo "$*"; }; health $n) || { echo "$e" > $R/host-error; say "$e"; stopguest; break; }; [ $t -lt 3000 ] || { say "$n: over 50 min"; echo "over 50 min" > $R/host-error; stopguest; break; }; done ) & w=$!
  ( cd $W && export TMPDIR=$R/tmp; [ -z "$3" ] || export LUDUS_IGPU_GFXOFF=$3; exec sh scripts/cloud-vm.sh test $2 $R/gate ) > $R/gate.log 2>&1; rc=$?; kill $w 2>/dev/null
  cp $R/tmp/atrium-gate.*/vaahana.log $R/ 2>/dev/null
  grep -aE '^power saving:|^driver module|FAIL|failed$|ok, [0-9]+ failed|ABORT|^FAILED' $R/gate.log | cut -c1-300 | tail -15 | tee -a $D/steps.log
  grep -a -E 'whole|frames' $R/gate.log | grep -iE 'median|us' | cut -c1-200 | tail -12 | tee -a $D/steps.log
  say "$n: rc $rc; iGPU driver $(basename $(readlink /sys/bus/pci/devices/0000:7c:00.0/driver))"; [ ! -e $R/host-error ] || { say "stopped: $(cat $R/host-error)"; exit 1; }
  ! pgrep -x vaahana-1228 > /dev/null || { say "$n: its guest is still up: stopped"; exit 1; }
  ! grep -ahq 'gpu_dead: [1-9]' $R/gate/igpu-sysctl.txt 2>/dev/null || { say "$n: THE GPU WAS GIVEN UP: a full power-off before the next iGPU guest"; printf '%s\n%s\n' "$BID" "ludus78 $n, $(date)" > $T/POWER-CYCLE-OWED; exit 1; }
  health $n; [ $rc = 0 ] || { say "$n: failed: stopped here, to look first"; exit 1; }; }
if [ $MODE = rehearse ]; then arm rehearse ludus-gamemode ''; say "rehearsal passed"; exit 0; fi
arm off ludus-igpu 0
arm on ludus-igpu ''
say "both passed and the host did not freeze"
