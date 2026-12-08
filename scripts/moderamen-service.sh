#!/bin/sh
# Commission Moderamen (Atrium Game Mode Focus Lease coordinator) as a jailed,
# strictly unprivileged host service (docs/spec/game-mode.md §§2, 11,
# moderamen/etc/services.d/60-atrium-moderamend.toml).
# Runs IN the FreeBSD host/guest, as root, idempotently:
#
#   sh moderamen-service.sh <moderamend binary> [atrium-stutter binary|-] [services.d manifest]
#
# Creates the _moderamen group/user (65059:65059, fail-closed on mismatch),
# provisions moderamen-owned socket directories without clobbering existing
# tighter modes on shared/partner directories, installs atrium-moderamend (and
# optionally atrium-stutter) plus 60-atrium-moderamend.toml, prepares all
# jail mountpoints under /var/lib/atrium/jails/moderamend (plus optional
# frescod/choragusd Game Mode dirs if those jail roots already exist), and
# checks in-kernel devfs ruleset 34 (atrium_moderamen).
set -eu

usage() {
    echo "usage: $0 <moderamend binary> [atrium-stutter binary|-] [services.d manifest]" >&2
    exit 2
}

[ "$#" -ge 1 ] && [ "$#" -le 3 ] || usage
HERE=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
BIN=$1
STUTTER=${2:-}
MANIFEST=${3:-$HERE/moderamen/etc/services.d/60-atrium-moderamend.toml}

[ -x "$BIN" ] || { echo "moderamen-service: $BIN is not executable" >&2; usage; }
[ -f "$MANIFEST" ] || { echo "moderamen-service: manifest not found: $MANIFEST" >&2; usage; }
if [ -n "$STUTTER" ] && [ "$STUTTER" != "-" ]; then
    [ -x "$STUTTER" ] || { echo "moderamen-service: $STUTTER is not executable" >&2; usage; }
fi

pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
id _moderamen >/dev/null 2>&1 || pw useradd _moderamen -u 65059 -g _moderamen \
    -d /nonexistent -s /usr/sbin/nologin -c "Moderamen Game Mode coordinator"
[ "$(id -u _moderamen)" = 65059 ] || { echo "moderamen-service: _moderamen is not uid 65059" >&2; exit 1; }
[ "$(id -g _moderamen)" = 65059 ] || { echo "moderamen-service: _moderamen is not gid 65059" >&2; exit 1; }

# Shared base directories: create only if absent so existing tighter modes stand.
for d in /var/run/atrium /var/db/atrium /atrium/sockets /etc/atrium/services.d /usr/local/bin; do
    [ -d "$d" ] || install -d -o root -g wheel -m 0755 "$d"
done
[ -e /var/run/atrium/app-registry ] || install -o root -g wheel -m 0644 /dev/null /var/run/atrium/app-registry

# Moderamen-owned socket directories: enforce exact ownership and mode.
install -d -o _moderamen -g _moderamen -m 0755 \
    /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status

# Partner socket/stats directories: create only if absent.
if [ ! -d /atrium/sockets/audio-gamemode ]; then
    if id _choragus >/dev/null 2>&1; then
        install -d -o _choragus -g _choragus -m 0755 /atrium/sockets/audio-gamemode
    else
        install -d -o root -g wheel -m 0755 /atrium/sockets/audio-gamemode
    fi
fi
for d in /var/run/atrium/fresco-gamemode /var/run/atrium/fresco-stats; do
    if [ ! -d "$d" ]; then
        if id _frescod >/dev/null 2>&1; then
            install -d -o _frescod -g _frescod -m 0755 "$d"
        else
            install -d -o root -g wheel -m 0755 "$d"
        fi
    fi
done
for d in /atrium/sockets/ostiarius /atrium/sockets/portcullis /atrium/sockets/notify /var/run/atrium/memfed; do
    [ -d "$d" ] || install -d -o root -g wheel -m 0755 "$d"
done

install -o root -g wheel -m 0755 "$BIN" /usr/local/bin/atrium-moderamend
if [ -n "$STUTTER" ] && [ "$STUTTER" != "-" ]; then
    install -o root -g wheel -m 0755 "$STUTTER" /usr/local/bin/atrium-stutter
fi
install -o root -g wheel -m 0644 "$MANIFEST" /etc/atrium/services.d/60-atrium-moderamend.toml

R=/var/lib/atrium/jails/moderamend
for d in \
    dev libexec lib usr/lib usr/local/lib usr/local/bin \
    var/db/atrium var/run/atrium \
    var/run/atrium/fresco-gamemode var/run/atrium/memfed \
    var/run/atrium/moderamen-wm var/run/atrium/moderamen-status \
    atrium/sockets/ostiarius atrium/sockets/portcullis \
    atrium/sockets/audio-gamemode atrium/sockets/notify
do
    [ -d "$R/$d" ] || install -d -o root -g wheel -m 0755 "$R/$d"
done
[ -e "$R/var/run/atrium/app-registry" ] || install -o root -g wheel -m 0644 /dev/null "$R/var/run/atrium/app-registry"

FR=/var/lib/atrium/jails/frescod
if [ -d "$FR" ]; then
    for d in var/run/atrium/fresco-gamemode var/run/atrium/fresco-stats; do
        [ -d "$FR/$d" ] || install -d -o root -g wheel -m 0755 "$FR/$d"
    done
fi
CH=/var/lib/atrium/jails/choragusd
if [ -d "$CH" ]; then
    [ -d "$CH/atrium/sockets/audio-gamemode" ] || install -d -o root -g wheel -m 0755 "$CH/atrium/sockets/audio-gamemode"
fi

if command -v devfs >/dev/null 2>&1 && devfs rule -s 34 show 2>/dev/null | grep -q 'laminar-ctl'; then
    echo "moderamen-service: devfs ruleset 34 (atrium_moderamen) active in kernel."
elif grep -q 'atrium_moderamen=34' /etc/devfs.rules /usr/local/etc/atrium/devfs.rules 2>/dev/null; then
    echo "moderamen-service: NOTICE ruleset 34 (atrium_moderamen) present on disk but not yet loaded in kernel (run devfs_init_rulesets / service devfs restart)." >&2
else
    echo "moderamen-service: NOTICE devfs ruleset 34 (atrium_moderamen) is not yet installed/loaded; install etc/atrium.devfs.rules into /etc/devfs.rules and restart devfs." >&2
fi

echo "moderamen-service: commissioned. Restart atrium-portcullisd-bootstrap (or run it) to start atrium-moderamend."
