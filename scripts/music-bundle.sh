#!/bin/sh
# Build, sign and install Music (org.atrium.music, docs/spec/music.md) as a
# Portcullis bundle. Runs IN the FreeBSD guest:
#
#   sh music-bundle.sh <atrium-music> <atrium-music-worker> <music> <atrium.toml> <signing key.pem> [opifex]
#
# Music is not system-granted: `music` is the person's to allow on the
# install sheet ("Play the songs in your Music folder (not change them)").
# Without the grant it says how to allow it.
set -e
BIN=$1 WORKER=$2 CLI=$3 MANIFEST=$4 KEY=$5 OPIFEX=${6:-./opifex}
[ -x "$BIN" ] && [ -x "$WORKER" ] && [ -x "$CLI" ] && [ -f "$MANIFEST" ] && [ -f "$KEY" ] || { echo "usage: $0 <atrium-music> <atrium-music-worker> <music> <atrium.toml> <key.pem> [opifex]"; exit 2; }
B=/root/music-bundle
rm -rf $B && mkdir -p $B/bin
cp "$BIN" $B/bin/atrium-music
cp "$WORKER" $B/bin/atrium-music-worker
cp "$CLI" $B/bin/music
cp "$MANIFEST" $B/atrium.toml
openssl dgst -sha256 -sign "$KEY" -out $B/atrium.toml.sig $B/atrium.toml
"$OPIFEX" install $B
I=/var/lib/atrium/apps/org.atrium.music
[ -x $I/bin/atrium-music ] && [ -x $I/bin/atrium-music-worker ] && [ -x $I/bin/music ] || { echo "music-bundle: FAIL: $I lacks bin/atrium-music, bin/atrium-music-worker or bin/music"; exit 1; }
cmp -s "$MANIFEST" $I/atrium.toml || { echo "music-bundle: FAIL: the installed manifest isn't the one given"; exit 1; }
echo "music-bundle: installed org.atrium.music"
