#!/bin/sh
# Build, sign and install Notes (org.atrium.notes, docs/spec/notes.md) as a
# Portcullis bundle, with its `notes` command beside the window. Runs IN the
# FreeBSD guest:
#
#   sh notes-bundle.sh <atrium-notes> <notes> <atrium.toml> <signing key.pem> [opifex]
#
# Notes is not system-granted: it holds only the person's own notes, in its
# own app data. `notes` runs in Notes' console (Terminal), where the
# console's PATH has the bundle's bin/ after the toolbox.
set -e
BIN=$1 CLI=$2 MANIFEST=$3 KEY=$4 OPIFEX=${5:-./opifex}
[ -x "$BIN" ] && [ -x "$CLI" ] && [ -f "$MANIFEST" ] && [ -f "$KEY" ] || { echo "usage: $0 <atrium-notes> <notes> <atrium.toml> <key.pem> [opifex]"; exit 2; }
B=/root/notes-bundle
rm -rf $B && mkdir -p $B/bin
cp "$BIN" $B/bin/atrium-notes
cp "$CLI" $B/bin/notes
cp "$MANIFEST" $B/atrium.toml
openssl dgst -sha256 -sign "$KEY" -out $B/atrium.toml.sig $B/atrium.toml
"$OPIFEX" install $B
I=/var/lib/atrium/apps/org.atrium.notes
[ -x $I/bin/atrium-notes ] && [ -x $I/bin/notes ] || { echo "notes-bundle: FAIL: $I lacks bin/atrium-notes or bin/notes"; exit 1; }
cmp -s "$MANIFEST" $I/atrium.toml || { echo "notes-bundle: FAIL: the installed manifest isn't the one given"; exit 1; }
echo "notes-bundle: installed org.atrium.notes with bin/notes"
