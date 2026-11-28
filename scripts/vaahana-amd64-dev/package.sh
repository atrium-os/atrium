#!/bin/sh
# package.sh <Atrium checkout> <amd64 binary directory> <empty staging parent>
set -eu
W=$(cd "$1" && pwd)
B=$(cd "$2" && pwd)
D=$(cd "$3" && pwd)
here=$(cd "$(dirname "$0")" && pwd)
mkdir "$D/atrium-amd64"
P=$D/atrium-amd64
mkdir "$P/bin" "$P/policy" "$P/rc.d" "$P/manifest" "$P/fonts"
for b in atrium-jaild atrium-volumes atrium-portcullisd-bootstrap portcullisd portcullis opifex limend forum-wm forum-bar forum-dock frescod fresco-renderer; do
    file "$B/$b" | grep -q 'ELF 64-bit.*x86-64.*FreeBSD'
    cp "$B/$b" "$P/bin/"
done
cp "$here/secure-policy-path.sh" "$here/install.sh" "$here/desktop.sh" "$here/atrium-dev-check" "$P/"
cp "$here/atrium-dev-desktop" "$P/rc.d/"
cp "$W/scripts/lib/gate.sh" "$P/"
cp "$W/scripts/limen-service.sh" "$W/scripts/fresco-renderer-bundle.sh" "$W/limen/etc/services.d/41-atrium-limend.toml" "$P/"
for name in forum-wm forum-bar forum-dock; do cp "$W/$name/atrium.toml" "$P/manifest/$name.toml"; done
cp "$W/portcullis/portcullisd/install/portcullisd" "$W/portcullis/portcullisd/etc/atrium-portcullisd-bootstrap" "$W/portcullis/jaild/etc/atrium-jaild" "$W/portcullis/atrium-volumes/etc/atrium-volumes" "$P/rc.d/"
cp -R "$W/fonts/ibm-plex" "$W/fonts/phosphor" "$P/fonts/"
cp "$W/etc/atrium.devfs.rules" "$P/policy/devfs.rules"
ALLOW_RCTL=true sh "$W/scripts/jaild-policy-merge.sh" "$W/etc/jaild.policy.toml" - >"$P/policy/jaild.policy.toml"
awk '!done && /^\[/ {print "plain_app_data = true\n"; done=1} {print}' "$W/etc/volumes.policy.toml" >"$P/policy/volumes.policy.toml"
git -C "$W" rev-parse HEAD > "$P/ATRIUM-REVISION"
git -C "$W" diff HEAD -- forum-bar/Cargo.lock forum-dock/Cargo.lock >"$P/lockfile.patch"
(cd "$P" && find bin -type f | sort | xargs shasum -a 256) > "$P/SHA256-BINARIES"
COPYFILE_DISABLE=1 tar --format ustar --no-xattrs --no-acls --no-fflags --no-mac-metadata -C "$D" -czf "$D/atrium-amd64-dev.tar.gz" atrium-amd64
shasum -a 256 "$D/atrium-amd64-dev.tar.gz"
