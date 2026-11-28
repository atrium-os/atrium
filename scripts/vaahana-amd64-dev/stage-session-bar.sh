#!/bin/sh
# Stage the fixed seat's root-controlled session component in a daily or repair package.
set -eu
W=$1
B=$2
P=$3
here=$(cd "$(dirname "$0")" && pwd)
file "$B/sesstest" | grep -q 'ELF 64-bit.*x86-64.*FreeBSD'
cp "$B/sesstest" "$here/install-session-bar.sh" "$P/"
shasum -a 256 "$B/forum-bar" | awk '{print $1}' > "$P/forum-bar.sha256"
# This development seat has a fixed owner and starts no interactive login UI.
sed 's/^enabled       = true$/enabled       = false/' "$W/portcullis/ostiarius/etc/services.d/45-atrium-ostiarius.toml" > "$P/45-atrium-ostiarius.toml"
grep -qx 'enabled       = false' "$P/45-atrium-ostiarius.toml"
# Only mount the client sockets for this component. In particular the WM,
# activation, login and Fenestra control sockets stay outside its jail.
sockets='fresco forum-ctl audio-control media-control removable-media ostiarius-lock network-read network-wifi wifi-nearby vpn-read vpn-use bluetooth-control portcullis'
awk -v sockets="$sockets" '
    /^path * = "\/var\/lib\/atrium\/jails\/org.atrium.forum-bar"$/ {
        print "path = \"/var/lib/atrium/jails/dev-session-forum-bar\""; roots++; next
    }
    /^source = "\/atrium\/sockets"$/ {
        n=split(sockets, items, " ")
        for (i=1; i<=n; i++) {
            if (i>1) print "[[mounts]]"
            print "source = \"/atrium/sockets/" items[i] "\""
            print "dest   = \"atrium/sockets/" items[i] "\""
            print "kind   = \"ro_nullfs\""
        }
        if (getline != 1 || $0!="dest   = \"atrium/sockets\"") exit 1
        if (getline != 1 || $0!="kind   = \"ro_nullfs\"") exit 1
        replacements++; next
    }
    {print}
    END {if (roots!=1 || replacements!=1) exit 1}
' "$W/portcullis/ostiarius/etc/session.d/org.atrium.forum-bar.toml" > "$P/org.atrium.forum-bar.toml"
