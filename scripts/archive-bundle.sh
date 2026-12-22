#!/bin/sh
# Build, sign and install Archive (org.atrium.archive, docs/spec/archive.md)
# as a Portcullis bundle. Runs IN the FreeBSD guest, after
# archive-decode-bundle.sh has installed the decoder it asks for:
#
#   sh archive-bundle.sh <atrium-archive> <atrium.toml> <signing key.pem> [opifex]
#
# Archive holds nothing of its own: archives come as descriptors (Files or
# the picker), and it writes only into what the person picks. It is
# granted --system for `open-attachments` (Open one file), so it has no
# console (it has no command of its own either, archive.md §7).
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
# Open one file uses `open-attachments`, which only a system-granted app
# holds; the grant must name the manifest now installed.
portcullis policy grant --system org.atrium.archive
P=/etc/atrium/policy.toml
WANT="sha256:$(sha256 -q $I/atrium.toml)"
awk -v want="$WANT" '
    /^\[grants\."org\.atrium\.archive"\]/ { in_g = 1; next }
    /^\[/ { in_g = 0 }
    in_g && $1 == "manifest_hash" { gsub(/"/, "", $3); if ($3 == want) found = 1 }
    END { exit found ? 0 : 1 }
' "$P" || { echo "archive-bundle: FAIL: no system grant for the installed manifest ($WANT) in $P"; exit 1; }
[ "$(stat -f %u "$P")" = 0 ] || { echo "archive-bundle: FAIL: $P is not root's"; exit 1; }
echo "archive-bundle: installed org.atrium.archive, system grant matches $WANT"
