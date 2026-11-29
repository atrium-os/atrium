#!/bin/sh
# Cross-build the pinned release for Opifex. Inputs are the Xiph release
# tarball, arm64 FreeBSD sysroot and host opifex binary. OUT must be new.
set -eu
[ "$#" = 4 ] || { echo "usage: $0 opus-1.6.1.tar.gz SYSROOT OPIFEX OUT" >&2; exit 2; }
archive=$1 sysroot=$(cd "$2" && pwd) opifex=$3
spec=$(dirname "$0")/../portcullis/opifex/rollout/opus.toml
mkdir "$4"
out=$(cd "$4" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp "$archive" "$work/opus-1.6.1.tar.gz"
(cd "$work" && echo '6ffcb593207be92584df15b32466ed64bbec99109f007c82205f0194572411a1  opus-1.6.1.tar.gz' | shasum -a 256 -c -)
tar -xf "$work/opus-1.6.1.tar.gz" -C "$work"
src=$work/opus-1.6.1
cmake -S "$src" -B "$work/build" -G Ninja -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_SYSTEM_NAME=FreeBSD -DCMAKE_SYSTEM_PROCESSOR=aarch64 \
    "-DCMAKE_C_FLAGS=-ffile-prefix-map=$work/=./" -DCMAKE_SYSROOT="$sysroot" -DCMAKE_C_COMPILER=clang -DCMAKE_C_COMPILER_TARGET=aarch64-unknown-freebsd \
    -DCMAKE_EXE_LINKER_FLAGS=-fuse-ld=lld -DCMAKE_SHARED_LINKER_FLAGS=-fuse-ld=lld \
    -DOPUS_BUILD_SHARED_LIBRARY=ON -DOPUS_BUILD_TESTING=OFF -DOPUS_BUILD_PROGRAMS=OFF
cmake --build "$work/build" --target opus
mkdir "$out/runtime"
llvm-objcopy --add-section ".atrium.license=$src/COPYING" "$work/build/libopus.so.0" "$out/runtime/libopus.so.0"
cp "$src/COPYING" "$out/COPYING"
"$opifex" runtime pack "$out/runtime" --manifest "$spec"
"$opifex" sign --list "$out/runtime" > "$out/contents"
