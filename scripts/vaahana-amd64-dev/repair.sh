#!/bin/sh
# Apply to a clone already commissioned with the first desktop payload.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
cd "$(dirname "$0")"
sh secure-policy-path.sh
test "$(id -u _frescod)" = 65010
test "$(id -u _fresco-render)" = 65011
test "$(sha256 -q /usr/local/bin/fresco-renderer)" = 4599bcb0193e48da1a85f75988564b177a666ed27d9576c5203e0fd813f6f68a
test -f /etc/atrium/policy.toml && test ! -L /etc/atrium/policy.toml
test "$(stat -f %u /etc/atrium/policy.toml)" = 0
chmod go-w /etc/atrium/policy.toml
install -d -o _frescod -g _frescod -m 0755 /atrium/sockets/fresco-activation
work=$(mktemp -d /root/atrium-renderer-repair.XXXXXXXX)
key=$work/signing-key.pem
trap 'rm -f "$key"' EXIT
(umask 077 && openssl ecparam -name prime256v1 -genkey -noout -out "$key")
openssl ec -in "$key" -pubout -out /etc/atrium/publishers/vaahana-renderer.pem
sh fresco-renderer-bundle.sh /usr/local/bin/fresco-renderer /usr/local/share/fonts "$key" /usr/local/bin/opifex
test -s /var/lib/atrium/apps/org.atrium.fresco.renderer/content.index
install -m 0755 atrium-dev-check /usr/local/sbin/
install -m 0755 atrium-dev-desktop /usr/local/etc/rc.d/
install -m 0755 desktop.sh /usr/local/libexec/atrium/
echo 'Repair installed. Reboot this clone, then run /usr/local/sbin/atrium-dev-check from ttyu0.'
