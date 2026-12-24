#!/bin/sh
# Build, sign and install Photos (org.atrium.photos, docs/spec/photos.md) as
# a Portcullis bundle. Runs IN the FreeBSD guest, after
# image-decode-bundle.sh has installed the decoder it asks for:
#
#   sh photos-bundle.sh <atrium-photos> <photos> <atrium.toml> <signing key.pem> [opifex]
#
# Photos is not system-granted: `pictures` is the person's to allow on the
# install sheet ("Look at your Pictures folder (not change it)"), and the
# app keeps its console, where `photos` lists and clears Photos' own data.
# Without the grant it says how to allow it.
set -e
BIN=$1 CLI=$2 MANIFEST=$3 KEY=$4 OPIFEX=${5:-./opifex}
[ -x "$BIN" ] && [ -x "$CLI" ] && [ -f "$MANIFEST" ] && [ -f "$KEY" ] || { echo "usage: $0 <atrium-photos> <photos> <atrium.toml> <key.pem> [opifex]"; exit 2; }
[ -d /var/lib/atrium/apps/org.atrium.image-decode ] || { echo "photos-bundle: FAIL: install the decoder first (image-decode-bundle.sh)"; exit 1; }
B=/root/photos-bundle
rm -rf $B && mkdir -p $B/bin
cp "$BIN" $B/bin/atrium-photos
cp "$CLI" $B/bin/photos
cp "$MANIFEST" $B/atrium.toml
openssl dgst -sha256 -sign "$KEY" -out $B/atrium.toml.sig $B/atrium.toml
"$OPIFEX" install $B
I=/var/lib/atrium/apps/org.atrium.photos
[ -x $I/bin/atrium-photos ] && [ -x $I/bin/photos ] || { echo "photos-bundle: FAIL: $I lacks bin/atrium-photos or bin/photos"; exit 1; }
cmp -s "$MANIFEST" $I/atrium.toml || { echo "photos-bundle: FAIL: the installed manifest isn't the one given"; exit 1; }
echo "photos-bundle: installed org.atrium.photos with bin/photos"
