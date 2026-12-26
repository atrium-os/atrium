#!/bin/sh
# igpu-guest.sh up|run '<cmd>'|put <file>|get <file> <dest>|down  — disposable iGPU guest
set -u
K=$HOME/.ssh/fresco_bsd_ed25519; P=2230; F=$HOME/atrium-vm-amd64/igpu-tools/run-dir
O="-i $K -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
case $1 in
up) R=$HOME/atrium-vm-amd64/igpu-$(date -u +%Y%m%dT%H%M%SZ); mkdir -p $R; echo $R > $F
    cp --reflink=auto --sparse=always $HOME/atrium-vm-amd64/vm.raw $R/guest.raw
    $HOME/vaahana/target/release/vaahana x86-sys --accel kvm --firmware $HOME/vaahana/guest/uefi/vaahana-uefi-x86.fd --pci --smp 4 --mem 8G --disk $R/guest.raw --net --hostfwd $P:22 --vfio 0000:7c:00.0 --control $R/ctl.sock < /dev/null > $R/serial.log 2>&1 &
    echo $! > $R/pid
    for i in $(seq 1 60); do kill -0 $(cat $R/pid) 2>/dev/null || { echo "vaahana exited"; exit 1; }
      ssh $O -o ConnectTimeout=3 -p $P root@127.0.0.1 true 2>/dev/null && { echo "up $R"
        printf 'help\n' | timeout 10 socat - UNIX-CONNECT:$R/ctl.sock > $R/ctl-help.txt 2>&1
        grep -q -i dump $R/ctl-help.txt && echo "control: dump listed" || echo "control: NO dump command listed (see $R/ctl-help.txt)"; exit 0; }; sleep 3; done; echo "no ssh"; exit 1;;
run) shift; ssh $O -o ConnectTimeout=10 -p $P root@127.0.0.1 "$@";;
put) scp -q $O -P $P "$2" root@127.0.0.1:/root/;;
get) scp -q $O -P $P root@127.0.0.1:"$2" "$3";;
down) R=$(cat $F); ssh $O -o ConnectTimeout=10 -p $P root@127.0.0.1 'sync; shutdown -p now' >/dev/null 2>&1
    for i in $(seq 1 45); do kill -0 $(cat $R/pid) 2>/dev/null || break; sleep 1; done
    kill -0 $(cat $R/pid) 2>/dev/null && { kill $(cat $R/pid); echo "killed"; }
    rm -f $R/guest.raw; echo "down; iGPU driver: $(basename $(readlink /sys/bus/pci/devices/0000:7c:00.0/driver))";;
esac
