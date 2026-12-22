#!/bin/sh
# Build, sign and install Passwords (org.atrium.passwords,
# docs/spec/passwords.md §5) as a Portcullis bundle. Runs IN the FreeBSD
# guest:
#
#   sh passwords-bundle.sh <arca-passwords binary> <atrium.toml> <signing key.pem> [opifex]
#
# arcad serves Passwords the PW_* ops only when ARCA_PASSWORDS names its id
# and publisher and the system policy holds a grant for it whose hash
# matches the manifest installed (portcullis_policy::installed_by_system),
# so this grants it --system after the install and checks the hash it
# wrote. Without that grant arcad treats it as an unknown peer.
set -e
BIN=$1 MANIFEST=$2 KEY=$3 OPIFEX=${4:-./opifex}
[ -x "$BIN" ] && [ -f "$MANIFEST" ] && [ -f "$KEY" ] || { echo "usage: $0 <arca-passwords> <atrium.toml> <key.pem> [opifex]"; exit 2; }
B=/root/passwords-bundle
rm -rf $B && mkdir -p $B/bin
cp "$BIN" $B/bin/arca-passwords
cp "$MANIFEST" $B/atrium.toml
openssl dgst -sha256 -sign "$KEY" -out $B/atrium.toml.sig $B/atrium.toml
"$OPIFEX" install $B
portcullis policy grant --system org.atrium.passwords

# The grant must name the manifest now installed: ask the file, not the tool.
P=/etc/atrium/policy.toml
INSTALLED=/var/lib/atrium/apps/org.atrium.passwords/atrium.toml
WANT="sha256:$(sha256 -q "$INSTALLED")"
awk -v want="$WANT" '
    /^\[grants\."org\.atrium\.passwords"\]/ { in_g = 1; next }
    /^\[/ { in_g = 0 }
    in_g && $1 == "manifest_hash" { gsub(/"/, "", $3); if ($3 == want) found = 1 }
    END { exit found ? 0 : 1 }
' "$P" || { echo "passwords-bundle: FAIL: no system grant for the installed manifest ($WANT) in $P"; exit 1; }
[ "$(stat -f %u "$P")" = 0 ] || { echo "passwords-bundle: FAIL: $P is not root's"; exit 1; }
echo "passwords-bundle: installed, system grant matches $WANT"
echo "passwords-bundle: now give arcad ARCA_PASSWORDS=\"org.atrium.passwords <publisher hex>\" (the publisher column of Passwords' line in the launch registry once it runs) and restart arcad"
