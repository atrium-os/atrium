#!/bin/sh
# Install the daily seat's compositor under the normal boot supervisor.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
cd "$(dirname "$0")"
test "$(id -u)" = 0
test "$(cat /etc/atrium/vaahana-desktop-owner)" = atriumdev
test "$(sha256 -q /boot/kernel/kernel)" = 72f1d6a529502841d80998dbfda96ad994a3a6e03feeb9efff2d497c73576f7d
# The login-class supervisor owns the compositor; the rc helper starts Forum.
test "$(id -u _frescod):$(id -g _frescod)" = 65010:65010
for dir in fresco fresco-wm fresco-activation; do
    install -d -o _frescod -g _frescod -m 0755 "/atrium/sockets/$dir"
done
rootfs=/var/lib/atrium/jails/frescod
install -d -o root -g wheel -m 0755 "$rootfs/etc"
if [ ! -e "$rootfs/etc/pwd.db" ]; then
    install -m 0644 /dev/null "$rootfs/etc/pwd.db"
fi
if ! jls -j atrium-frescod jid >/dev/null 2>&1; then
    for dir in dev libexec lib usr/lib usr/local/lib usr/local/bin usr/local/share/atrium var/db/atrium var/run/atrium atrium/sockets frames; do
        install -d -o root -g wheel -m 0755 "$rootfs/$dir"
    done
    if [ ! -e "$rootfs/var/run/atrium/app-registry" ]; then
        install -m 0644 /dev/null "$rootfs/var/run/atrium/app-registry"
    fi
fi
policy=$(mktemp /root/atrium-jaild-policy.XXXXXXXX)
trap 'rm -f "$policy"' EXIT
awk -f frescod-policy.awk /etc/atrium/jaild.policy.toml > "$policy"
atrium-jaild check-policy --policy "$policy"
install -S -m 0644 "$policy" /etc/atrium/jaild.policy.toml
install -S -m 0555 /usr/local/bin/frescod /usr/local/bin/atrium-frescod
install -S -m 0644 40-atrium-frescod.toml /etc/atrium/services.d/
sysrc -q atrium_frescod_enable=NO
install -S -m 0755 atrium-dev-desktop /usr/local/etc/rc.d/atrium-dev-desktop
install -S -m 0755 atrium-dev-check /usr/local/sbin/atrium-dev-check
install -S -m 0755 desktop.sh /usr/local/libexec/atrium/desktop.sh
