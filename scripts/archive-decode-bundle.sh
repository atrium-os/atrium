#!/bin/sh
# Build, sign and install the system's archive decoder as a Portcullis bundle
# (org.atrium.archive-decode; archive.md §6, app-composition.md C6).
# Runs IN the FreeBSD guest:
#
#   sh archive-decode-bundle.sh <atrium-archive-decode binary> <signing key.pem> [opifex]
#
# An app whose manifest names `decoders = ["archive"]` asks portcullisd for it
# (SystemWorker, through atrium_worker::system("archive")); portcullisd starts this
# bundle in a one-shot jail of its own, as _archivedec (never as the app),
# with the app's call on its stdin. It holds no capability: the jail has
# no network and no files but the bundle, and the decoder enters capability
# mode before it reads a call. ExecInstance can't start it as anyone else:
# the worker rule has no callers.
set -e
BIN=$1 KEY=$2 OPIFEX=${3:-./opifex}
[ -x "$BIN" ] && [ -f "$KEY" ] || { echo "usage: $0 <atrium-archive-decode> <key.pem> [opifex]"; exit 2; }
B=/root/archive-decode-bundle
rm -rf $B && mkdir -p $B/bin
cp "$BIN" $B/bin/atrium-archive-decode
cat > $B/atrium.toml <<'T'
[app]
id = "org.atrium.archive-decode"
name = "Archive decoder"
version = "1"
entry = "bin/atrium-archive-decode"

[resources]
memory = "256M"
cpu = 100
T
openssl dgst -sha256 -sign "$KEY" -out $B/atrium.toml.sig $B/atrium.toml
"$OPIFEX" install $B

# Its own uid, above the jaild policy's user range (65000) and below nobody.
pw groupshow _archivedec >/dev/null 2>&1 || pw groupadd _archivedec -g 65061
id _archivedec >/dev/null 2>&1 || pw useradd _archivedec -u 65061 -g _archivedec -d /nonexistent -s /usr/sbin/nologin -c "Archive decoder"
test "$(id -u _archivedec):$(id -g _archivedec)" = 65061:65061
P=/etc/atrium/policy.toml
if ! grep -q 'workers."org.atrium.archive-decode"' $P 2>/dev/null; then
    # No callers: no other user or app is delegated to start it as
    # _archivedec. SystemWorker uses only run_as and the concurrency cap; a
    # person's own CLI can still start the bundle, as that person.
    cat >> $P <<'T'

[workers."org.atrium.archive-decode"]
callers    = []
run_as     = "_archivedec"
concurrent = 64
T
    chown root:wheel $P && chmod 644 $P
fi
echo "archive-decode-bundle: installed $(du -sh $B | cut -f1)"
