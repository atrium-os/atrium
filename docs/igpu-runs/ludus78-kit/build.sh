#!/bin/bash
# build.sh: main's driver for ATRIUM-NODEBUG, the kernel the Ludus guest boots, from the worktree of rdna2-ludus-gfxoff. Run through box.
set -u; W=$HOME/atrium-scratch/w/ludus-gfxoff; K=$HOME/atrium-vm-amd64/igpu-tools/ludus78; . "$HOME/.cargo/env"; T=$(mktemp -d); cd $W
sed 's/-j"$(nproc)"/-j8/' scripts/gpu-kmod-rust.sh > $T/b.sh; cp $T/b.sh scripts/.gpu-kmod-j8.sh
KERNCONF=ATRIUM-NODEBUG OUT=$T/out sh scripts/.gpu-kmod-j8.sh build > $K/build.log 2>&1; r=$?
[ $r = 0 ] && cp $T/out/atrium_gpu_amd_rdna2.ko $K/rdna2-nodebug.ko
echo "module $(git log -1 --format=%h) rc $r, warnings or errors $(grep -cE '(error|warning): ' $K/build.log), debug symbols wanted $(nm -u $K/rdna2-nodebug.ko | grep -cE '_assert|witness'), $(md5sum < $K/rdna2-nodebug.ko)"; exit $r
