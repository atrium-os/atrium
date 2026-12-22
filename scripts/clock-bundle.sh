#!/bin/sh
# Build, sign and install Clock (org.atrium.clock, docs/spec/clock.md) as a
# Portcullis bundle, with its `clock` command beside the window. Runs IN the
# FreeBSD guest:
#
#   sh clock-bundle.sh <atrium-clock> <clock> <atrium.toml> <signing key.pem> [opifex]
#
# Clock is not system-granted: its `alarms` capability is the person's
# to grant on the install sheet ("Ring alarms, even in quiet hours"), and
# without it alarms are ordinary notices. `clock` runs in Clock's console
# (Terminal), where the console's PATH has the bundle's bin/ after the
# toolbox; it edits the same file as the window and never rings anything.
set -e
BIN=$1 CLI=$2 MANIFEST=$3 KEY=$4 OPIFEX=${5:-./opifex}
[ -x "$BIN" ] && [ -x "$CLI" ] && [ -f "$MANIFEST" ] && [ -f "$KEY" ] || { echo "usage: $0 <atrium-clock> <clock> <atrium.toml> <key.pem> [opifex]"; exit 2; }
B=/root/clock-bundle
rm -rf $B && mkdir -p $B/bin
cp "$BIN" $B/bin/atrium-clock
cp "$CLI" $B/bin/clock
cp "$MANIFEST" $B/atrium.toml
openssl dgst -sha256 -sign "$KEY" -out $B/atrium.toml.sig $B/atrium.toml
"$OPIFEX" install $B
I=/var/lib/atrium/apps/org.atrium.clock
[ -x $I/bin/atrium-clock ] && [ -x $I/bin/clock ] || { echo "clock-bundle: FAIL: $I lacks bin/atrium-clock or bin/clock"; exit 1; }
cmp -s "$MANIFEST" $I/atrium.toml || { echo "clock-bundle: FAIL: the installed manifest isn't the one given"; exit 1; }
echo "clock-bundle: installed org.atrium.clock with bin/clock"
