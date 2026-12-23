#!/bin/sh
# Build, sign and install Contacts (org.atrium.contacts, docs/spec/contacts.md)
# with its `contacts` command, and its store service Album (albumd), on the
# FreeBSD guest, as root, after the current Portcullis and jaild policy:
#
#   sh contacts-bundle.sh <atrium-contacts> <contacts> <contacts-ui> <albumd> <atrium.toml> <signing key.pem> [opifex]
#
# contacts-ui draws the contact picker and field inside other apps
# (contacts.md §14), started by limend as Contacts in the app's persona.
#
# The vCard decoder goes first (contacts-decode-bundle.sh). Contacts is not
# system-granted: it keeps its console, where `contacts` runs as Contacts'
# uid on the same Album socket. portcullisd starts one albumd per person and
# persona, as _album, only for a Contacts signed by the publisher pinned here.
set -eu
[ "$#" -ge 6 ] || { echo "usage: $0 <atrium-contacts> <contacts> <contacts-ui> <albumd> <atrium.toml> <key.pem> [opifex]" >&2; exit 2; }
BIN=$1 CLI=$2 UI=$3 ALBUMD=$4 MANIFEST=$5 KEY=$6 OPIFEX=${7:-./opifex}
[ -x "$BIN" ] && [ -x "$CLI" ] && [ -x "$UI" ] && [ -x "$ALBUMD" ] && [ -f "$MANIFEST" ] && [ -f "$KEY" ] || { echo "contacts-bundle: a file is missing" >&2; exit 2; }
test "$(id -u)" = 0
[ -d /var/lib/atrium/apps/org.atrium.contacts-decode ] || { echo "contacts-bundle: FAIL: install the decoder first (contacts-decode-bundle.sh)"; exit 1; }

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
openssl pkey -in "$KEY" -pubout -outform DER -out "$stage/publisher.der"
sha256 -q "$stage/publisher.der" >"$stage/publisher"
pin=/etc/atrium/contacts-publisher
if [ -e "$pin" ] && ! cmp -s "$pin" "$stage/publisher"; then
    echo "contacts-bundle: FAIL: Contacts' publisher differs from the installed Album grant" >&2
    exit 1
fi

# Album's own uid, above the jaild policy's user range and below nobody.
pw groupshow _album >/dev/null 2>&1 || pw groupadd _album -g 65062
id _album >/dev/null 2>&1 || pw useradd _album -u 65062 -g _album -d /nonexistent -s /usr/sbin/nologin -c "Contacts store"
test "$(id -u _album):$(id -g _album)" = 65062:65062

B=/root/contacts-bundle
rm -rf $B && mkdir -p $B/bin
cp "$BIN" $B/bin/atrium-contacts
cp "$CLI" $B/bin/contacts
cp "$UI" $B/bin/contacts-ui
cp "$MANIFEST" $B/atrium.toml
openssl dgst -sha256 -sign "$KEY" -out $B/atrium.toml.sig $B/atrium.toml
"$OPIFEX" install $B
I=/var/lib/atrium/apps/org.atrium.contacts
[ -x $I/bin/atrium-contacts ] && [ -x $I/bin/contacts ] && [ -x $I/bin/contacts-ui ] || { echo "contacts-bundle: FAIL: $I lacks bin/atrium-contacts, bin/contacts or bin/contacts-ui"; exit 1; }
cmp -s "$MANIFEST" $I/atrium.toml || { echo "contacts-bundle: FAIL: the installed manifest isn't the one given"; exit 1; }

install -d -o root -g wheel -m 0755 /usr/local/libexec/atrium/album
install -o root -g wheel -m 0555 "$ALBUMD" /usr/local/libexec/atrium/album/atrium-albumd
install -d -o root -g wheel -m 0755 /etc/atrium
install -o root -g wheel -m 0444 "$stage/publisher" "$pin"
echo "contacts-bundle: installed org.atrium.contacts, contacts, contacts-ui, albumd; publisher pinned"
