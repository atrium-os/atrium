#!/bin/sh
# Cross-build atrium_bootfb.ko: the screen the firmware set up, as a device frescod
# draws on when no driver for the graphics card is loaded (docs/spec/conditor.md §5.9).
#
#   TARGET=arm64|amd64 sh scripts/bootfb-kmod.sh   # atrium-kmod/bootfb/out/<target>-<kernconf>/atrium_bootfb.ko
#
# Needs a kernel already built for $KERNCONF in $OBJ (RUNBOOK §13.2). Like
# scripts/hospes-kmod.sh this runs buildkernel -DKERNFAST with LOCAL_MODULES, which reuses
# that kernel and builds only this module. Environment: SRC, OBJ, TARGET, KERNCONF, LLVM.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC="${SRC:-$HOME/freebsd-src}"
TARGET="${TARGET:-arm64}"
case "$TARGET" in
    # amd64 kmods need LLVM 19: clang 18 emits GOTPCRELX, which kldload rejects.
    arm64) TARGET_ARCH=aarch64; LLVM_DEF=18 ;;
    amd64) TARGET_ARCH=amd64;   LLVM_DEF=19 ;;
    *) echo "TARGET must be arm64 or amd64" >&2; exit 2 ;;
esac
OBJ="${OBJ:-$HOME/obj-$TARGET}"
KERNCONF="${KERNCONF:-ATRIUM-NODEBUG}"
OUT="$ROOT/atrium-kmod/bootfb/out/$TARGET-$KERNCONF"
LLVMBIN="${LLVMBIN:-/usr/lib/llvm-${LLVM:-$LLVM_DEF}/bin}"

mdir="$OBJ$SRC/$TARGET.$TARGET_ARCH/sys/$KERNCONF/modules$ROOT/atrium-kmod/bootfb"
[ -d "$mdir" ] && [ ! -L "$mdir" ] && rm -rf "$mdir"
env CC="$LLVMBIN/clang" CXX="$LLVMBIN/clang++" CPP="$LLVMBIN/clang-cpp" \
    MAKEOBJDIRPREFIX="$OBJ" XOBJCOPY="$LLVMBIN/llvm-objcopy" \
    "$SRC/tools/build/make.py" --cross-bindir="$LLVMBIN" \
    TARGET="$TARGET" TARGET_ARCH="$TARGET_ARCH" \
    -j"$(nproc)" buildkernel KERNCONF="$KERNCONF" -DKERNFAST \
    LOCAL_MODULES_DIR="$ROOT/atrium-kmod" LOCAL_MODULES=bootfb \
    MODULES_OVERRIDE= WITHOUT_CTF=yes
ko="$mdir/atrium_bootfb.ko"
[ -f "$ko" ] || { echo "no $ko" >&2; exit 1; }
# Without the loader's metadata names the module builds and never finds a screen.
"$LLVMBIN/llvm-nm" "$ko" | grep -q ' [tT] atrium_bootfb_modevent$' \
    && grep -q 'efifb' "$ko" || { echo "atrium_bootfb.ko: parts missing" >&2; exit 1; }
mkdir -p "$OUT"
cp "$ko" "$OUT/atrium_bootfb.ko"
ls -l "$OUT/atrium_bootfb.ko"
