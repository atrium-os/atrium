#!/bin/sh
# On the build host after cross-building fresco-3d's four binaries for FreeBSD.
set -eu
products=${1:?usage: package-physical-scene.sh FREEBSD_RELEASE_DIRECTORY NEW_ARCHIVE.tgz}
archive=${2:?usage: package-physical-scene.sh FREEBSD_RELEASE_DIRECTORY NEW_ARCHIVE.tgz}
test "$#" = 2
test ! -e "$archive"
test ! -L "$archive"
here=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
products=$(CDPATH= cd -- "$products" && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/atrium-physical.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
kit=$work/atrium-physical-scene
mkdir -p "$kit/bin"
for name in fresco-3d-gate-host fresco-3d-gate-app fresco-3d-gate-verify fresco-3d-renderer; do
    src=$products/$name
    test -x "$src"
    file "$src" | grep -E 'ELF 64-bit LSB.*x86-64.*FreeBSD' >/dev/null
    cp "$src" "$kit/bin/$name"
    "${LLVM_STRIP:-llvm-strip}" --strip-unneeded "$kit/bin/$name"
    chmod 0755 "$kit/bin/$name"
done
cp "$here/physical-scene-gate.sh" "$here/../lib/gate.sh" "$kit/"
git -C "$here" rev-parse --verify HEAD > "$kit/checkout-revision.txt"
(cd "$kit" && shasum -a 256 bin/fresco-3d-gate-app bin/fresco-3d-gate-host bin/fresco-3d-gate-verify bin/fresco-3d-renderer gate.sh physical-scene-gate.sh checkout-revision.txt > SHA256SUMS)
COPYFILE_DISABLE=1 tar -czf "$archive" -C "$work" atrium-physical-scene
shasum -a 256 "$archive"
du -sk "$kit"
