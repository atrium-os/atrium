#!/bin/sh
# Build the second viewport gate's service upgrade from the same Hostkey release directories.
set -eu
case $# in 4|5) ;; *) echo "usage: $0 GATE_RELEASE PORTCULLIS_RELEASE FRESCOD_RELEASE NEW_ARCHIVE.tgz [LIMEN_RELEASE]" >&2; exit 2;; esac
archive=$4
test ! -e "$archive"
test ! -L "$archive"
here=$(CDPATH= cd -- "$(dirname "$0")" && pwd)
work=$(mktemp -d "${TMPDIR:-/tmp}/atrium-roles.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
kit=$work/atrium-fresco-roles
mkdir -p "$kit/bin"
limen_release=${5:-}
gate_release=$1
set -- "$1/fresco-3d-gate-host" "$2/atrium-portcullisd-bootstrap" "$2/portcullisd" "$3/frescod"
if [ -n "$limen_release" ]; then
    set -- "$@" "$limen_release/limend" "$gate_release/limen-roles-gate"
    cp "$here/check-limen-roles.sh" "$kit/"
fi
for source do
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
if [ -n "$limen_release" ]; then
    (cd "$kit" && shasum -a 256 bin/limend bin/limen-roles-gate check-limen-roles.sh >> SHA256SUMS)
fi
COPYFILE_DISABLE=1 tar -czf "$archive" -C "$work" atrium-fresco-roles
shasum -a 256 "$archive"
