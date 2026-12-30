#!/bin/bash
# crashtest.sh [SECS]: an ordinary guest (no iGPU) writes numbered trail lines through the same path as the driver's. With SECS it runs that
# long and stops, and prints the rate; without, it runs until the machine is crashed (at most 15 min), then crashcheck.sh reads what is left.
set -u; export DRY=1; H=$HOME/atrium-vm-amd64/igpu-tools/next47; cd $H; G="bash $H/guest.sh"
D=$HOME/atrium-vm-amd64/crashtest-$(date -u +%Y%m%dT%H%M%SZ); mkdir -p $D
[ -n "${1:-}" ] || bash capture.sh status | grep -q '^CAPTURE ON' || { echo "crash recording is not on: nothing started"; exit 1; }
./hostrec $D/host.log & HR=$!; trap 'kill $HR 2>/dev/null; $G down $D' EXIT
$G up $D each && $G put trailer /root/ || exit 1
n0=$(grep -a -c '^@t' $D/serial.log); timeout ${1:-900} $G run /root/trailer & TR=$!; sleep 3; echo "trail running: $(grep -a '^@t' $D/serial.log | tail -1)"
[ -n "${1:-}" ] || { sync; echo "READY for the crash"; }
wait $TR; n=$(grep -a -c '^@t' $D/serial.log); echo "$((n - n0)) lines in ${1:-900} s, $(stat -c %s $D/serial.log) bytes"; echo $D
