#!/bin/sh
# Package just the F6 service executable for the commissioned R9700 guest.
set -eu
binary=${1:?cross-built amd64 frescod}
output=${2:?output directory}
here=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
mkdir -p "$output"
output=$(cd "$output" && pwd)
work=$(mktemp -d "$output/frescod.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
p=$work/atrium-frescod-completion
mkdir "$p"
file "$binary" | grep -E 'ELF 64-bit LSB.*x86-64.*FreeBSD 16\.0 \(1600031\)'
cp "$binary" "$p/frescod"
"${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}" --strip-unneeded "$p/frescod"
chmod 0755 "$p/frescod"
cp "$here/install-frescod-completion.sh" "$p/"
(cd "$p" && shasum -a 256 frescod install-frescod-completion.sh > SHA256SUMS)
COPYFILE_DISABLE=1 tar --format ustar --no-xattrs -czf "$output/atrium-frescod-completion.tgz" -C "$work" atrium-frescod-completion
shasum -a 256 "$output/atrium-frescod-completion.tgz"
