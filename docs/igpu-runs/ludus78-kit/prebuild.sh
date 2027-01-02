#!/bin/bash
# prebuild.sh: the programs the Ludus gate builds late, built ahead, so a missing one is known in a minute. All are tried; the gate builds them again itself.
set -u; W=$HOME/atrium-scratch/w/ludus-dec29; cd $W; . "$HOME/.cargo/env"; export ARCH=amd64 CARGO_NET_OFFLINE=true; . scripts/cloud-vm.sh env > /dev/null 2>&1; T=x86_64-unknown-freebsd; L=$(mktemp -d); bad=0
b() { local d=$1 n=$2 f=$CROSS_RUSTFLAGS; shift 2; [ $n != icd ] || f="-C link-arg=--sysroot=$SYSROOT -C link-arg=-L$SYSROOT/lib -C link-arg=-L$SYSROOT/usr/lib -C link-arg=$SYSROOT/usr/lib/crti.o -C link-arg=$SYSROOT/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$SYSROOT/usr/lib/crtendS.o -C link-arg=$SYSROOT/usr/lib/crtn.o"
  (cd $d && RUSTFLAGS="$f" cargo build --release -j 6 --target $T "$@") > $L/$n.log 2>&1 && echo "$n ok" || { bad=1; echo "$n FAILED"; tail -6 $L/$n.log | cut -c1-240; }; }
b atrium-spv-compile spv; b aqueduct-gpu-host gpu-host; b atrium-vk-icd icd --lib; b portcullis/jaild jaild --bin atrium-jaild
b portcullis/portcullisd portcullisd --bin portcullisd --bin atrium-portcullisd-bootstrap
b aqueduct-gpu-host probes --example gpu_doors_probe --example gpu_mint_exec; b ludus-render fixture --locked --example fixture_only
git status --short --untracked-files=no; exit $bad
