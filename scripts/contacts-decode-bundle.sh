#!/bin/sh
# Build, sign and install the system's vCard decoder as a Portcullis bundle
# (org.atrium.contacts-decode; contacts.md §12, app-composition.md C6).
# Runs IN the FreeBSD guest:
#
#   sh contacts-decode-bundle.sh <atrium-contacts-decode binary> <signing key.pem> [opifex]
#
# An app whose manifest names `decoders = ["contacts"]` asks portcullisd for it
# (SystemWorker, through atrium_worker::system("contacts")); portcullisd starts this
# bundle in a one-shot jail of its own, as _contactsdec (never as the app),
# with the app's call on its stdin. It holds no capability: the jail has
# no network and no files but the bundle, and the decoder enters capability
# mode before it reads a call. ExecInstance can't start it as anyone else:
# the worker rule has no callers.
set -e
BIN=$1 KEY=$2 OPIFEX=${3:-./opifex}
[ -x "$BIN" ] && [ -f "$KEY" ] || { echo "usage: $0 <atrium-contacts-decode> <key.pem> [opifex]"; exit 2; }
B=/root/contacts-decode-bundle
rm -rf $B && mkdir -p $B/bin
cp "$BIN" $B/bin/atrium-contacts-decode
cat > $B/atrium.toml <<'T'
[app]
id = "org.atrium.contacts-decode"
name = "vCard decoder"
version = "1"
entry = "bin/atrium-contacts-decode"

[resources]
memory = "512M"
cpu = 100
T
openssl dgst -sha256 -sign "$KEY" -out $B/atrium.toml.sig $B/atrium.toml
"$OPIFEX" install $B

# Its own uid, above the jaild policy's user range (65000) and below nobody.
pw groupshow _contactsdec >/dev/null 2>&1 || pw groupadd _contactsdec -g 65063
id _contactsdec >/dev/null 2>&1 || pw useradd _contactsdec -u 65063 -g _contactsdec -d /nonexistent -s /usr/sbin/nologin -c "vCard decoder"
test "$(id -u _contactsdec):$(id -g _contactsdec)" = 65063:65063
P=/etc/atrium/policy.toml
if ! grep -q 'workers."org.atrium.contacts-decode"' $P 2>/dev/null; then
    # No callers: no other user or app is delegated to start it as
    # _contactsdec. SystemWorker uses only run_as and the concurrency cap; a
    # person's own CLI can still start the bundle, as that person.
    cat >> $P <<'T'

[workers."org.atrium.contacts-decode"]
callers    = []
run_as     = "_contactsdec"
concurrent = 64
T
    chown root:wheel $P && chmod 644 $P
fi
echo "contacts-decode-bundle: installed $(du -sh $B | cut -f1)"
