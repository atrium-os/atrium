#!/bin/sh
# Build, sign and install System Monitor (org.atrium.monitor,
# docs/spec/system-monitor.md §4) as a Portcullis bundle. Runs IN the FreeBSD
# guest:
#
#   sh monitor-bundle.sh <atrium-monitor binary> <atrium.toml> <signing key.pem> [opifex]
#
# portcullisd shows Monitor the whole session, and lets it quit apps, only
# when the system policy holds a grant for it whose hash matches the
# manifest installed (portcullisd launch::installed_by_system), so this
# grants it --system after the install and checks the hash it wrote.
# Without that grant Usage refuses it.
set -e
BIN=$1 MANIFEST=$2 KEY=$3 OPIFEX=${4:-./opifex}
[ -x "$BIN" ] && [ -f "$MANIFEST" ] && [ -f "$KEY" ] || { echo "usage: $0 <atrium-monitor> <atrium.toml> <key.pem> [opifex]"; exit 2; }
B=/root/monitor-bundle
rm -rf $B && mkdir -p $B/bin
cp "$BIN" $B/bin/atrium-monitor
cp "$MANIFEST" $B/atrium.toml
openssl dgst -sha256 -sign "$KEY" -out $B/atrium.toml.sig $B/atrium.toml
"$OPIFEX" install $B
portcullis policy grant --system org.atrium.monitor

# The grant must name the manifest now installed: ask the file, not the tool.
P=/etc/atrium/policy.toml
INSTALLED=/var/lib/atrium/apps/org.atrium.monitor/atrium.toml
WANT="sha256:$(sha256 -q "$INSTALLED")"
awk -v want="$WANT" '
    /^\[grants\."org\.atrium\.monitor"\]/ { in_g = 1; next }
    /^\[/ { in_g = 0 }
    in_g && $1 == "manifest_hash" { gsub(/"/, "", $3); if ($3 == want) found = 1 }
    END { exit found ? 0 : 1 }
' "$P" || { echo "monitor-bundle: FAIL: no system grant for the installed manifest ($WANT) in $P"; exit 1; }
[ "$(stat -f %u "$P")" = 0 ] || { echo "monitor-bundle: FAIL: $P is not root's"; exit 1; }
echo "monitor-bundle: installed, system grant matches $WANT"
