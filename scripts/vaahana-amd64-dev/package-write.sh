#!/bin/sh
set -eu
W=$(cd "$1" && pwd)
B=$(cd "$2" && pwd)
D=$(cd "$3" && pwd)
P=$D/atrium-write
mkdir "$P"
file "$B/atrium-write" | grep -q 'ELF 64-bit.*x86-64.*FreeBSD'
cp "$B/atrium-write" "$P/"
cp "$W/atrium-write/atrium.toml" "$P/"
cp "$(dirname "$0")/install-write.sh" "$P/"
(cd "$B" && shasum -a 256 atrium-write officina-convert) >"$P/SHA256-BINARIES"
git -C "$W" rev-parse HEAD >"$P/ATRIUM-REVISION"
COPYFILE_DISABLE=1 tar --format ustar --no-xattrs --no-acls --no-fflags --no-mac-metadata -C "$D" -czf "$D/atrium-amd64-write.tar.gz" atrium-write
shasum -a 256 "$D/atrium-amd64-write.tar.gz"
