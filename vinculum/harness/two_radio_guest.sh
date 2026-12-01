#!/bin/sh
# Provision a clean disposable guest for the two-radio Rootcanal listener
# handoff and rediscovery gate.
set -eu
[ "$(id -u)" = 0 ] && [ "$(pwd -P)" = /root/two-radio-check ] && [ -z "$(jls -q name)" ]
: "${B5_HCI_PORT_ALPHA:?guest loopback port forwarded to Rootcanal alpha}"
: "${B5_HCI_PORT_BETA:?guest loopback port forwarded to Rootcanal beta}"
for p in "$B5_HCI_PORT_ALPHA" "$B5_HCI_PORT_BETA"; do
    case "$p" in ''|*[!0-9]*) exit 2 ;; esac
    [ "$p" -gt 0 ] && [ "$p" -le 65535 ]
done
mkdir -m 700 services
for entry in _vinculum:65024 _vinculum-hci:65025; do
    n=${entry%:*}; u=${entry#*:}
    id "$n" >/dev/null 2>&1 || pw useradd "$n" -u "$u" -d /nonexistent -s /usr/sbin/nologin
    [ "$(id -u "$n")" = "$u" ]
done
install -m 0755 vinculumd /usr/local/bin/atrium-vinculumd
install -m 0755 vinculum-hci /usr/local/bin/atrium-vinculum-hci
install -m 0755 vinculum-ctl /usr/local/bin/vinculum-ctl
sed 's|"--arca", "/atrium/sockets/arca/arcad.sock"|"--keys", "/var/db/vinculum/keys", "--machine-key", "/var/db/vinculum/machine.key"|' \
    46-atrium-vinculumd.toml > services/46-atrium-vinculumd.toml
install -d -m 0755 -o _vinculum /atrium/sockets/bluetooth-control
install -d -m 0700 -o _vinculum /atrium/sockets/bluetooth-hid /var/db/vinculum
install -d -m 0750 -o root -g _vinculum /atrium/sockets/bluetooth-audio
install -d -m 0750 -o root -g _vinculum /atrium/sockets/vinculum-controllers
install -d /atrium/sockets/arca /var/lib/atrium/apps /var/run/atrium /var/log/atrium
: > /var/run/atrium/app-registry
root=$(awk -F'"' '/^path *=[^#]*\/var\/lib\/atrium\/jails/{print $2;exit}' services/46-atrium-vinculumd.toml)
[ -n "$root" ]
install -d "$root/dev"
awk -F'"' '/^dest *=/{print $2}' services/46-atrium-vinculumd.toml | while read -r dest; do
    case "$dest" in
        var/run/atrium/app-registry) install -d "$root/var/run/atrium"; touch "$root/$dest" ;;
        *) install -d "$root/$dest" ;;
    esac
done
kldload -n nullfs
socket=/var/run/atrium/two-radio-jaild.sock
daemon -o /root/two-radio-check/jaild.log /usr/local/bin/atrium-jaild serve --policy /root/two-radio-check/jaild.policy.toml --socket "$socket" --state /root/two-radio-check/jaild.state </dev/null >/dev/null 2>&1
for i in 1 2 3 4 5; do [ -S "$socket" ] && break; sleep 1; done
if [ ! -S "$socket" ]; then
    echo "two_radio_guest: jaild socket missing" >&2
    cat /root/two-radio-check/jaild.log >&2 || true
    exit 1
fi
chmod 0755 /root/two-radio-check/inherited_driver
daemon -p /root/two-radio-check/driver-0-3-0.pid -o /root/two-radio-check/driver-0-3-0.log \
    /root/two-radio-check/inherited_driver /atrium/sockets/vinculum-controllers/atrium-vinculum-hci-0-3-0.sock 65024 65025 65025 \
    /usr/local/bin/atrium-vinculum-hci --controller "tcp:127.0.0.1:$B5_HCI_PORT_ALPHA" --host-inherited /atrium/sockets/vinculum-controllers/atrium-vinculum-hci-0-3-0.sock --host-uid 65024 </dev/null >/dev/null 2>&1
daemon -p /root/two-radio-check/driver-0-4-0.pid -o /root/two-radio-check/driver-0-4-0.log \
    /root/two-radio-check/inherited_driver /atrium/sockets/vinculum-controllers/atrium-vinculum-hci-0-4-0.sock 65024 65025 65025 \
    /usr/local/bin/atrium-vinculum-hci --controller "tcp:127.0.0.1:$B5_HCI_PORT_BETA" --host-inherited /atrium/sockets/vinculum-controllers/atrium-vinculum-hci-0-4-0.sock --host-uid 65024 </dev/null >/dev/null 2>&1
for s in atrium-vinculum-hci-0-3-0.sock atrium-vinculum-hci-0-4-0.sock; do
    for i in 1 2 3 4 5; do [ -S "/atrium/sockets/vinculum-controllers/$s" ] && break; sleep 1; done
    if [ ! -S "/atrium/sockets/vinculum-controllers/$s" ]; then
        echo "two_radio_guest: missing controller socket $s" >&2
        cat /root/two-radio-check/driver-0-3-0.log /root/two-radio-check/driver-0-4-0.log >&2 || true
        exit 1
    fi
done
daemon -o /root/two-radio-check/services.log /usr/local/bin/atrium-portcullisd-bootstrap --volumes-socket '' --socket "$socket" --services-dir /root/two-radio-check/services </dev/null >/dev/null 2>&1
