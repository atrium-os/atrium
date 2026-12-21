#!/bin/sh
# Build, sign and install Screenshot (org.atrium.screenshot,
# docs/spec/screenshot.md §4) as a Portcullis bundle. Runs IN the FreeBSD
# guest:
#
#   sh screenshot-bundle.sh <atrium-screenshot binary> <atrium.toml> <signing key.pem> [opifex]
#
# Forum's pictures of the screen go to Screenshot only when the system
# policy holds a grant for it whose hash matches the manifest installed
# (portcullisd launch::installed_by_system), so this grants it --system
# after the install and checks the hash it wrote. Without that grant every
# Print Screen is refused.
set -e
BIN=$1 MANIFEST=$2 KEY=$3 OPIFEX=${4:-./opifex}
[ -x "$BIN" ] && [ -f "$MANIFEST" ] && [ -f "$KEY" ] || { echo "usage: $0 <atrium-screenshot> <atrium.toml> <key.pem> [opifex]"; exit 2; }
B=/root/screenshot-bundle
rm -rf $B && mkdir -p $B/bin
cp "$BIN" $B/bin/atrium-screenshot
cp "$MANIFEST" $B/atrium.toml
openssl dgst -sha256 -sign "$KEY" -out $B/atrium.toml.sig $B/atrium.toml
"$OPIFEX" install $B
portcullis policy grant --system org.atrium.screenshot

# The grant must name the manifest now installed: ask the file, not the tool.
P=/etc/atrium/policy.toml
INSTALLED=/var/lib/atrium/apps/org.atrium.screenshot/atrium.toml
WANT="sha256:$(sha256 -q "$INSTALLED")"
awk -v want="$WANT" '
    /^\[grants\."org\.atrium\.screenshot"\]/ { in_g = 1; next }
    /^\[/ { in_g = 0 }
    in_g && $1 == "manifest_hash" { gsub(/"/, "", $3); if ($3 == want) found = 1 }
    END { exit found ? 0 : 1 }
' "$P" || { echo "screenshot-bundle: FAIL: no system grant for the installed manifest ($WANT) in $P"; exit 1; }
[ "$(stat -f %u "$P")" = 0 ] || { echo "screenshot-bundle: FAIL: $P is not root's"; exit 1; }
echo "screenshot-bundle: installed, system grant matches $WANT"
