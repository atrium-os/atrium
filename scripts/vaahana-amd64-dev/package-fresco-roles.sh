#!/bin/sh
# Build the second viewport gate's service upgrade from the same Hostkey release directories.
set -eu
test "$#" = 4 || { echo "usage: $0 GATE_RELEASE PORTCULLIS_RELEASE FRESCOD_RELEASE NEW_ARCHIVE.tgz" >&2; exit 2; }
archive=$4
test ! -e "$archive"
test ! -L "$archive"
here=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/atrium-roles.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
kit=$work/atrium-fresco-roles
mkdir -p "$kit/bin"
for source in "$1/fresco-3d-gate-host" "$2/atrium-portcullisd-bootstrap" "$2/portcullisd" "$3/frescod"; do
    test -x "$source"
    file "$source" | grep -E 'ELF 64-bit LSB.*x86-64.*FreeBSD' >/dev/null
    name=$(basename "$source")
    cp "$source" "$kit/bin/$name"
    "${LLVM_STRIP:-llvm-strip}" --strip-unneeded "$kit/bin/$name"
    chmod 0755 "$kit/bin/$name"
done
cp "$here/install-fresco-roles.sh" "$here/../lib/gate.sh" "$kit/"
git -C "$here" rev-parse --verify HEAD > "$kit/checkout-revision.txt"
(cd "$kit" && shasum -a 256 bin/fresco-3d-gate-host bin/atrium-portcullisd-bootstrap bin/portcullisd bin/frescod gate.sh install-fresco-roles.sh checkout-revision.txt > SHA256SUMS)
COPYFILE_DISABLE=1 tar -czf "$archive" -C "$work" atrium-fresco-roles
shasum -a 256 "$archive"
