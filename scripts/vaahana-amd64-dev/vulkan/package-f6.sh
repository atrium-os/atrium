#!/bin/sh
# Package the authority binaries produced by ../build.sh.
set -eu
bin=${1:?directory of cross-built Portcullis binaries}
out=${2:?output directory}
here=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
mkdir -p "$out"
out=$(cd "$out" && pwd)
work=$(mktemp -d "$out/f6.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
p="$work/atrium-vulkan-f6"
mkdir -p "$p/bin"
for exe in opifex portcullis portcullisd; do
    file "$bin/$exe" | grep -E 'ELF 64-bit LSB.*x86-64.*FreeBSD'
    cp "$bin/$exe" "$p/bin/"
done
cp "$here/f6-policy.awk" "$here/install-f6.sh" "$here/stage-retained-worker.sh" "$here/retained-worker.toml" "$p/"
(cd "$p" && shasum -a 256 bin/* f6-policy.awk install-f6.sh stage-retained-worker.sh retained-worker.toml > SHA256SUMS)
COPYFILE_DISABLE=1 tar --no-xattrs -czf "$out/atrium-vulkan-f6.tgz" -C "$work" atrium-vulkan-f6
shasum -a 256 "$out/atrium-vulkan-f6.tgz"
