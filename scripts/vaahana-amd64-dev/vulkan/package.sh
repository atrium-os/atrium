#!/bin/sh
# ROOT is the Atrium checkout. Build the four FreeBSD Cargo products first.
# Supply the cross-built upstream Khronos loader and its distribution license.
set -eu
test "$#" -eq 3 || test "$#" -eq 4 || { echo "usage: $0 libvulkan.so.1 loader-LICENSE output-directory [control|native|triangle|vertex-color]" >&2; exit 2; }
here=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
loader=$1 license=$2 out=$3 mode=${4:-control}
case "$mode" in control|native|triangle|vertex-color) ;; *) exit 2;; esac
mkdir -p "$out"
out=$(cd "$out" && pwd)
work=$(mktemp -d "$out/package.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
p="$work/atrium-vulkan"
mkdir -p "$p/bin" "$p/lib"
target=x86_64-unknown-freebsd/release
product_dir() {
    printf '%s/%s\n' "${CARGO_TARGET_DIR:-$root/$1/target}" "$target"
}
host=$(product_dir aqueduct-gpu-host)
compiler=$(product_dir atrium-spv-compile)
icd=$(product_dir atrium-vk-icd)
service=$(product_dir frescod)
cp "$host/aqueduct-gpu-host" "$p/bin/"
cp "$compiler/atrium-spv-compile" "$p/bin/"
cp "$icd/examples/loader_compute_roundtrip" "$p/bin/"
cp "$icd/libatrium_vk_icd.so" "$p/lib/"
cp "$loader" "$p/lib/libvulkan.so.1"
cp "$license" "$p/LICENSE-Vulkan-Loader"
cp "$root/atrium-vk-icd/atrium_icd.json" "$p/"
cp "$here"/app.toml "$here/worker.toml" "$here/native.toml" "$here/install.sh" "$here/verify.sh" "$here/as-atriumdev.sh" "$root/scripts/lib/gate.sh" "$p/"
if [ "$mode" = vertex-color ]; then
    cp "$icd/examples/loader_graphics_vertex_color" "$p/bin/"
    cp "$here/vertex-color.toml" "$here/vertex-color-rgba8.sha256" "$p/"
fi
if [ "$mode" = triangle ] || [ "$mode" = vertex-color ]; then
    cp "$icd/examples/loader_graphics_clear" "$p/bin/"
    cp "$here/triangle.toml" "$here/triangle-readback.awk" "$here/triangle-gfx.awk" "$here/triangle-rgba8.sha256" "$p/"
    mkdir "$p/service"
    cp "$service/frescod" "$p/service/frescod"
    file "$p/service/frescod" | grep -E 'ELF 64-bit LSB.*x86-64.*FreeBSD'
    "${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}" --strip-unneeded "$p/service/frescod"
    chmod 0755 "$p/service/frescod"
    cp "$here/install-frescod-completion.sh" "$p/service/"
    (cd "$p/service" && shasum -a 256 frescod install-frescod-completion.sh > SHA256SUMS)
    (cd "$p" && shasum -a 256 *.awk *-rgba8.sha256 service/SHA256SUMS > SHA256SUMS)
fi
for f in "$p"/bin/* "$p"/lib/*; do
    file "$f" | grep -E 'ELF 64-bit LSB.*x86-64.*FreeBSD'
    "${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}" --strip-unneeded "$f"
done
sh "$here/check-icd-elf.sh" "$p/lib/libatrium_vk_icd.so"
(cd "$p" && shasum -a 256 bin/* lib/* *.sh *.toml *.json LICENSE-* >> SHA256SUMS)
(cd "$work" && COPYFILE_DISABLE=1 tar --no-xattrs -czf "$out/atrium-vulkan-$mode.tgz" atrium-vulkan)
shasum -a 256 "$out/atrium-vulkan-$mode.tgz"
