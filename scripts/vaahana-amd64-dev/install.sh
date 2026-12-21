#!/bin/sh
# Run as root on a fresh sparse clone from the stock amd64 checkpoint.
set -eu
cd "$(dirname "$0")"
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
umask 022
test "$(id -u)" = 0
test "$(uname -m)" = amd64
test "$(uname -K)" = 1600031
test "$(sha256 -q /boot/kernel/kernel)" = 72f1d6a529502841d80998dbfda96ad994a3a6e03feeb9efff2d497c73576f7d
mount -p | awk '$1 == "/dev/gpt/rootfs" && $2 == "/" && $3 == "ufs" {ok=1} END {exit !ok}'
for b in bin/*; do
    deps=$(ldd "$b")
    case "$deps" in *"not found"*) echo "$deps" >&2; exit 1;; esac
done
install -d /usr/local/bin /usr/local/sbin /usr/local/etc/rc.d /usr/local/etc/atrium /usr/local/lib /usr/local/libexec/atrium /var/log/atrium /etc/atrium/services.d /usr/local/share/atrium /etc/atrium/publishers
sh ./secure-policy-path.sh
for b in bin/*; do install -m 0755 "$b" /usr/local/bin/; done
for f in rc.d/*; do install -m 0755 "$f" /usr/local/etc/rc.d/; done
install -m 0755 atrium-dev-check /usr/local/sbin/
install -m 0644 gate.sh /usr/local/libexec/atrium/
install -m 0755 desktop.sh /usr/local/libexec/atrium/
install -m 0644 policy/devfs.rules /usr/local/etc/atrium/
install -m 0644 policy/*.toml /etc/atrium/
atrium-jaild check-policy --policy /etc/atrium/jaild.policy.toml
sysrc -q devfs_rulesets="/etc/defaults/devfs.rules /etc/devfs.rules /usr/local/etc/atrium/devfs.rules" devfs_load_rulesets=NO
for module in nullfs unionfs tmpfs; do
    kldstat -q -m "$module" || kldload "$module"
    sysrc -q kld_list+="$module"
done
grep -Fqx 'kern.racct.enable="1"' /boot/loader.conf.local 2>/dev/null || echo 'kern.racct.enable="1"' >>/boot/loader.conf.local
grep -Fqx 'hw.dmar.enable="1"' /boot/loader.conf.local 2>/dev/null || echo 'hw.dmar.enable="1"' >>/boot/loader.conf.local
for name in atrium_jaild atrium_volumes atrium_portcullisd_bootstrap portcullisd atrium_dev_desktop; do sysrc -q "${name}_enable=YES"; done
sysrc -q portcullisd_socket=/atrium/sockets/portcullis/portcullis.sock
sh ./limen-service.sh bin/limend 41-atrium-limend.toml
for dir in fresco fresco-wm forum-capture forum-ctl forum-status display-settings notify audio-control media-control removable-media ostiarius-lock network-read network-wifi wifi-nearby vpn-read vpn-use bluetooth-control; do
    install -d -m 0755 "/atrium/sockets/$dir"
done
install -d /usr/local/share/fonts/ibm-plex
install -m 0644 fonts/ibm-plex/*.ttf fonts/phosphor/*.ttf /usr/local/share/fonts/ibm-plex/
install -m 0644 fonts/ibm-plex/OFL.txt /usr/local/share/fonts/ibm-plex/OFL.txt
install -m 0644 fonts/phosphor/LICENSE /usr/local/share/fonts/ibm-plex/Phosphor-LICENSE
build=$(mktemp -d /root/atrium-bundles.XXXXXXXX)
key=$build/developer.pem
(umask 077 && openssl ecparam -name prime256v1 -genkey -noout -out "$key")
trap 'rm -f "$key"' EXIT
openssl ec -in "$key" -pubout -out /etc/atrium/publishers/vaahana-development.pem
# Use the same signed, capability-free worker as the normal split compositor.
sh ./fresco-renderer-bundle.sh bin/fresco-renderer /usr/local/share/fonts "$key" /usr/local/bin/opifex
test "$(id -u _frescod)" = 65010
test "$(id -u _fresco-render)" = 65011
test "$(id -u _limen)" = 65022
install -d -o _frescod -g _frescod -m 0755 /atrium/sockets/fresco /atrium/sockets/fresco-wm /atrium/sockets/fresco-activation
for name in forum-wm forum-bar forum-dock; do
    bundle=$build/$name
    install -d "$bundle/bin"
    install -m 0755 "bin/$name" "$bundle/bin/"
    install -m 0644 "manifest/$name.toml" "$bundle/atrium.toml"
    opifex pack "$bundle" --sign "$key"
    opifex install "$bundle"
    portcullis policy grant "org.atrium.$name"
done
echo 'Installed. Boot this clone again and run /usr/local/sbin/atrium-dev-check on ttyu0.'
