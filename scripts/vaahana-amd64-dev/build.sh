#!/bin/sh
# Cross-build the binaries on the Mac. Cargo uses the repository's shared build-dir.
set -eu
W=$(cd "$(dirname "$0")/../.." && pwd)
S=$(cd "${1:?path to the FreeBSD 16 amd64 sysroot}" && pwd)
D=${2:?output directory}
mkdir -p "$D/bin" "$D/lib"
D=$(cd "$D" && pwd)
T=x86_64-unknown-freebsd
LLVM=${LLVM_BIN:-/opt/homebrew/opt/llvm/bin}
export CC_x86_64_unknown_freebsd="$LLVM/clang" AR_x86_64_unknown_freebsd="$LLVM/llvm-ar"
export CFLAGS_x86_64_unknown_freebsd="--target=$T --sysroot=$S"
export TESSERA_CORE_LIB="$D/lib"
# A partial sysroot can take its missing libmd/libpam link inputs from LINK_LIBDIR.
extra=
if [ -n "${LINK_LIBDIR:-}" ]; then extra="-C link-arg=-L$LINK_LIBDIR"; fi
export RUSTFLAGS="-C link-arg=--sysroot=$S -C link-arg=-L$S/lib -C link-arg=-L$S/usr/lib $extra -C link-arg=--dynamic-linker=/libexec/ld-elf.so.1 -C link-arg=$S/usr/lib/Scrt1.o -C link-arg=$S/usr/lib/crti.o -C link-arg=$S/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$S/usr/lib/crtendS.o -C link-arg=$S/usr/lib/crtn.o"
TRIPLE=x86_64-unknown-freebsd16.0 OUT="$D/lib/libtessera_core.a" TESSERA_CROSS_SYSROOT="$S" CC_BIN="$LLVM/clang" AR_BIN="$LLVM/llvm-ar" sh "$W/scripts/cross-build-core.sh"
for crate in portcullis limen frescod forum-wm forum-bar forum-dock atrium-paint atrium-sheets atrium-write officina-convert fenestrad fenestra-session; do
    case "$crate" in
        portcullis) bins='atrium-jaild atrium-volumes atrium-portcullisd-bootstrap portcullisd portcullis opifex sesstest';;
        limen) bins=limend;;
        frescod) bins='frescod fresco-renderer';;
        fenestrad) bins='fenestrad fenestra-shell';;
        *) bins=$crate;;
    esac
    set --
    for bin in $bins; do set -- "$@" --bin "$bin"; done
    (cd "$W/$crate" && cargo build --locked --release --target "$T" -j 4 "$@")
    for bin in $bins; do install -m 0755 "$W/$crate/target/$T/release/$bin" "$D/bin/$bin"; done
done
