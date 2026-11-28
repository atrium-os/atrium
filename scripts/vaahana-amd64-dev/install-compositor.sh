#!/bin/sh
# Install the daily seat's compositor under the normal boot supervisor.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
cd "$(dirname "$0")"
test "$(id -u)" = 0
test "$(cat /etc/atrium/vaahana-desktop-owner)" = atriumdev
test "$(sha256 -q /boot/kernel/kernel)" = 72f1d6a529502841d80998dbfda96ad994a3a6e03feeb9efff2d497c73576f7d
# Validate the matched launcher/daemon/runtime before changing the existing seat.
for name in atrium-portcullisd-bootstrap portcullisd frescod; do
    digest=$(sha256 -q "runtime/$name")
    grep -Fqx "$digest  runtime/$name" SHA256-BINARIES
done
preflight=$(mktemp -d /root/atrium-compositor-check.XXXXXXXX)
trap 'rm -rf "$preflight"' EXIT
mkdir "$preflight/services"
cp 40-atrium-frescod.toml "$preflight/services/"
RUST_LOG=info ./runtime/atrium-portcullisd-bootstrap --dry-run --services-dir "$preflight/services" > "$preflight/services.log" 2>&1
awk '/name=atrium-frescod([[:space:]]|$)/ {n++} END {exit n!=1}' "$preflight/services.log"
awk -f frescod-policy.awk 40-atrium-frescod.toml /etc/atrium/jaild.policy.toml > "$preflight/policy"
atrium-jaild check-policy --policy "$preflight/policy"
# The login-class supervisor owns the compositor; the rc helper starts Forum.
test "$(id -u _frescod):$(id -g _frescod)" = 65010:65010
for dir in fresco fresco-wm fresco-activation; do
    install -d -o _frescod -g _frescod -m 0755 "/atrium/sockets/$dir"
done
rootfs=/var/lib/atrium/jails/frescod
if ! jls -j atrium-frescod jid >/dev/null 2>&1; then
    for dir in dev libexec lib usr/lib usr/local/lib usr/local/bin usr/local/share/atrium var/db/atrium var/run/atrium atrium/sockets frames; do
        install -d -o root -g wheel -m 0755 "$rootfs/$dir"
    done
    if [ ! -e "$rootfs/var/run/atrium/app-registry" ]; then
        install -m 0644 /dev/null "$rootfs/var/run/atrium/app-registry"
    fi
fi
for name in atrium-portcullisd-bootstrap portcullisd frescod; do
    install -S -o root -g wheel -m 0755 "runtime/$name" "/usr/local/bin/$name"
done
install -S -m 0644 "$preflight/policy" /etc/atrium/jaild.policy.toml
install -S -m 0555 /usr/local/bin/frescod /usr/local/bin/atrium-frescod
install -S -m 0644 40-atrium-frescod.toml /etc/atrium/services.d/
sysrc -q atrium_frescod_enable=NO
install -S -m 0755 atrium-dev-desktop /usr/local/etc/rc.d/atrium-dev-desktop
install -S -m 0755 atrium-dev-check /usr/local/sbin/atrium-dev-check
sh ./install-session-bar.sh
