#!/bin/sh
# Optional third argument adds the socket-capability upgrade for the visible gate.
set -eu
usage='package-physical-scene.sh FREEBSD_RELEASE_DIRECTORY NEW_ARCHIVE.tgz [PORTCULLIS_FREEBSD_RELEASE_DIRECTORY]'
products=${1:?usage: $usage}
archive=${2:?usage: $usage}
case $# in 2|3) ;; *) echo "$usage" >&2; exit 2;; esac
test ! -e "$archive"
test ! -L "$archive"
here=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
products=$(CDPATH= cd -- "$products" && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/atrium-physical.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
kit=$work/atrium-physical-scene
stage_elf() {
    test -x "$1"
    file "$1" | grep -E 'ELF 64-bit LSB.*x86-64.*FreeBSD' >/dev/null
    cp "$1" "$2"
    "${LLVM_STRIP:-llvm-strip}" --strip-unneeded "$2"
    chmod 0755 "$2"
}
mkdir -p "$kit/bin"
for name in fresco-3d-gate-host fresco-3d-gate-app fresco-3d-gate-verify fresco-3d-renderer; do
    stage_elf "$products/$name" "$kit/bin/$name"
done
cp "$here/physical-scene-gate.sh" "$here/../lib/gate.sh" "$kit/"
git -C "$here" rev-parse --verify HEAD > "$kit/checkout-revision.txt"
(cd "$kit" && shasum -a 256 bin/fresco-3d-gate-app bin/fresco-3d-gate-host bin/fresco-3d-gate-verify bin/fresco-3d-renderer gate.sh physical-scene-gate.sh checkout-revision.txt > SHA256SUMS)
if [ "$#" = 3 ]; then
    portcullis=$(CDPATH= cd -- "$3" && pwd)
    mkdir -p "$kit/viewport/bin"
    for name in opifex portcullis portcullisd; do
        stage_elf "$portcullis/$name" "$kit/viewport/bin/$name"
    done
    cp "$here/install-portcullis.sh" "$kit/viewport/"
    (cd "$kit/viewport" && shasum -a 256 bin/opifex bin/portcullis bin/portcullisd > SHA256SUMS)
    (cd "$kit" && shasum -a 256 viewport/install-portcullis.sh viewport/SHA256SUMS >> SHA256SUMS)
fi
COPYFILE_DISABLE=1 tar -czf "$archive" -C "$work" atrium-physical-scene
shasum -a 256 "$archive"
du -sk "$kit"
