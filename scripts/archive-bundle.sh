#!/bin/sh
# Build, sign and install Archive (org.atrium.archive, docs/spec/archive.md)
# as a Portcullis bundle. Runs IN the FreeBSD guest, after
# archive-decode-bundle.sh has installed the decoder it asks for:
#
#   sh archive-bundle.sh <atrium-archive> <atrium.toml> <signing key.pem> [opifex]
#
# Archive holds nothing of its own: archives come as descriptors (Files or
# the picker), and it writes only into the folder the person picks.
set -e
BIN=$1 MANIFEST=$2 KEY=$3 OPIFEX=${4:-./opifex}
[ -x "$BIN" ] && [ -f "$MANIFEST" ] && [ -f "$KEY" ] || { echo "usage: $0 <atrium-archive> <atrium.toml> <key.pem> [opifex]"; exit 2; }
[ -d /var/lib/atrium/apps/org.atrium.archive-decode ] || { echo "archive-bundle: FAIL: install the decoder first (archive-decode-bundle.sh)"; exit 1; }
B=/root/archive-bundle
rm -rf $B && mkdir -p $B/bin
cp "$BIN" $B/bin/atrium-archive
cp "$MANIFEST" $B/atrium.toml
openssl dgst -sha256 -sign "$KEY" -out $B/atrium.toml.sig $B/atrium.toml
"$OPIFEX" install $B
I=/var/lib/atrium/apps/org.atrium.archive
[ -x $I/bin/atrium-archive ] || { echo "archive-bundle: FAIL: $I lacks bin/atrium-archive"; exit 1; }
cmp -s "$MANIFEST" $I/atrium.toml || { echo "archive-bundle: FAIL: the installed manifest isn't the one given"; exit 1; }
echo "archive-bundle: installed org.atrium.archive"
