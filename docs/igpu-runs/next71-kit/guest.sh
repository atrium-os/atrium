#!/bin/bash
# guest.sh up DIR each|bg | run CMD | put FILE... | down DIR   The guest as on 2026-12-28 (vaahana-1228).
# Its console goes to DIR/serial.log: each = vaahana-lines: the driver's trail goes to COM2, DIR/trail.log, and every line of either is on disk before the guest goes on; bg = the guest is not slowed, the file is synced every 20 ms.
# DRY=1: a guest without the iGPU.
set -u; V='--vfio 0000:7c:00.0'; [ "${DRY:-}" = 1 ] && V=
H=$HOME/atrium-vm-amd64/igpu-tools/next71; P=2230
O="-i $HOME/.ssh/fresco_bsd_ed25519 -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ServerAliveInterval=15 -o ServerAliveCountMax=4"
c=$1; shift
case $c in
up) R=$1; W= B=vaahana-1228; [ $2 = each ] && W="python3 -I $H/dsync.py $R/serial.log" B=vaahana-lines V="$V --serial2 file:$R/trail.log"; : > $R/serial.log; cp --reflink=auto --sparse=always $HOME/atrium-vm-amd64/vm.raw $R/guest.raw
  $W $H/$B x86-sys --accel kvm --firmware $HOME/vaahana/guest/uefi/vaahana-uefi-x86.fd --pci --smp 4 --mem 8G --disk $R/guest.raw --net --hostfwd $P:22 $V --control $R/ctl.sock < /dev/null >> $R/serial.log 2>&1 &
  echo $! > $R/pid; [ $2 = each ] || python3 -I $H/syncer.py $R/serial.log $! < /dev/null > /dev/null 2>&1 &
  for i in $(seq 1 60); do kill -0 $(cat $R/pid) 2>/dev/null || { echo "vaahana exited"; exit 1; }
    ssh $O -o ConnectTimeout=3 -p $P root@127.0.0.1 true < /dev/null 2>/dev/null && exit 0; sleep 3; done; echo "no ssh"; exit 1;;
run) ssh $O -o ConnectTimeout=10 -p $P root@127.0.0.1 "$@" < /dev/null;;
put) D=${!#}; scp -q $O -P $P "${@:1:$#-1}" root@127.0.0.1:$D;;
get) scp -q $O -P $P "root@127.0.0.1:$1" "$2";;
down) R=$1; p=$(cat $R/pid); ssh $O -o ConnectTimeout=10 -p $P root@127.0.0.1 'sync; shutdown -p now' < /dev/null >/dev/null 2>&1
  for i in $(seq 1 45); do kill -0 $p 2>/dev/null || break; sleep 1; done
  kill -0 $p 2>/dev/null && { kill $p; echo "the guest did not power off: stopped it"; }
  rm -f $R/guest.raw; echo "down; iGPU driver: $(basename $(readlink /sys/bus/pci/devices/0000:7c:00.0/driver))";;
esac
