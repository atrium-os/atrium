#!/bin/sh
# Cross-build Khronos' loader and the Atrium guest gates.
# Input is the upstream vulkan-sdk-1.4.341.0 source tar.gz and matching SDK headers.
set -eu
test "$#" -eq 3 || test "$#" -eq 4 || { echo "usage: $0 FreeBSD-amd64-sysroot Vulkan-Loader-1.4.341.0.tar.gz output-dir [native|triangle|vertex-color]" >&2; exit 2; }
here=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
sysroot=$(cd "$1" && pwd)
archive=$2
mode=${4:-native}
case "$mode" in native|triangle|vertex-color) ;; *) exit 2;; esac
expected=fe982697c780a950641bfcf94707135c26c501352242d285fa95d087d691292e
test "$(shasum -a 256 "$archive" | awk '{print $1}')" = "$expected"
mkdir -p "$3"
build=$(cd "$3" && pwd)
tar -xzf "$archive" -C "$build"
src=$build/Vulkan-Loader-vulkan-sdk-1.4.341.0
llvm=${LLVM_PREFIX:-/opt/homebrew/opt/llvm}
headers=${VULKAN_HEADERS_PREFIX:-/opt/homebrew/opt/vulkan-headers}
target=x86_64-unknown-freebsd
export CC_x86_64_unknown_freebsd="$llvm/bin/clang"
export AR_x86_64_unknown_freebsd="$llvm/bin/llvm-ar"
export CFLAGS_x86_64_unknown_freebsd="--target=${target}16.0 --sysroot=$sysroot"
export CARGO_TARGET_X86_64_UNKNOWN_FREEBSD_LINKER="$llvm/bin/clang"
export RUSTFLAGS="-C link-arg=--target=${target}16.0 -C link-arg=--sysroot=$sysroot -C link-arg=-fuse-ld=lld"
# Upstream's nested ASM try_compile does not inherit CMAKE_ASM_COMPILER_TARGET.
cat > "$build/clang-amd64" <<'WRAPPER'
#!/bin/sh
exec "$CC_x86_64_unknown_freebsd" --target=x86_64-unknown-freebsd16.0 -fuse-ld=lld "$@"
WRAPPER
chmod 0755 "$build/clang-amd64"
cmake -G Ninja -S "$src" -B "$build/amd64" -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_SYSTEM_NAME=FreeBSD -DCMAKE_SYSTEM_PROCESSOR=amd64 -DCMAKE_SYSROOT="$sysroot" \
    -DCMAKE_C_COMPILER="$build/clang-amd64" -DCMAKE_ASM_COMPILER="$build/clang-amd64" \
    -DCMAKE_LINKER_TYPE=LLD -DVulkanHeaders_DIR="$headers/share/cmake/VulkanHeaders" \
    -DBUILD_WSI_XLIB_SUPPORT=OFF -DBUILD_WSI_XCB_SUPPORT=OFF -DBUILD_WSI_WAYLAND_SUPPORT=OFF \
    -DBUILD_WSI_XLIB_XRANDR_SUPPORT=OFF -DBUILD_TESTS=OFF
cmake --build "$build/amd64" --target vulkan
test -s "$build/amd64/loader/gen_defines.asm"
for crate in aqueduct-gpu-host atrium-spv-compile; do
    (cd "$repo/$crate" && cargo build --locked --release --target "$target")
done
set -- --example loader_compute_roundtrip
if [ "$mode" = vertex-color ]; then set -- "$@" --example loader_graphics_vertex_color; fi
if [ "$mode" != native ]; then
    set -- "$@" --example loader_graphics_clear
    (cd "$repo/frescod" && cargo build --locked --release --target "$target" --features rdna4 --bin frescod)
fi
(cd "$repo/atrium-vk-icd" && cargo build --locked --release --target "$target" --lib "$@")
LLVM_READELF="$llvm/bin/llvm-readelf" LLVM_STRIP="$llvm/bin/llvm-strip" sh "$here/package.sh" "$build/amd64/loader/libvulkan.so.1" "$src/LICENSE.txt" "$build" "$mode"
