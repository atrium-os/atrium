#!/bin/sh
# Commission only the fixed Atrium development seat. The next boot starts its bar.
set -eu
cd "$(dirname "$0")"
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
test "$(id -u)" = 0
test "$(cat /etc/atrium/vaahana-desktop-owner)" = atriumdev
test "$(uname -m):$(uname -K)" = amd64:1600031
test "$(sha256 -q /boot/kernel/kernel)" = 72f1d6a529502841d80998dbfda96ad994a3a6e03feeb9efff2d497c73576f7d
test "$(sha256 -q /usr/local/bin/forum-bar)" = "$(cat forum-bar.sha256)"
deps=$(ldd ./sesstest)
case "$deps" in *"not found"*) echo "$deps" >&2; exit 1;; esac
for manifest in 45-atrium-ostiarius.toml org.atrium.forum-bar.toml; do
    case "$manifest" in 45-*) dest=/etc/atrium/services.d;; *) dest=/etc/atrium/session.d;; esac
    if [ -e "$dest/$manifest" ]; then cmp "$manifest" "$dest/$manifest"; fi
done
# Refuse a conflicting live or persisted app identity before commissioning this principal.
for registry in /var/db/atrium/app-registry /var/run/atrium/app-registry; do
    if [ -e "$registry" ]; then awk '$1==50093 {found=1} END {exit found}' "$registry"; fi
done
if ! pw groupshow _ostiarius >/dev/null 2>&1; then pw groupadd _ostiarius -g 50093; fi
if ! id _ostiarius >/dev/null 2>&1; then pw useradd _ostiarius -u 50093 -g _ostiarius -d /nonexistent -s /usr/sbin/nologin -w no; fi
test "$(id -u _ostiarius):$(id -g _ostiarius)" = 50093:50093
work=$(mktemp -d /root/atrium-session-bar.XXXXXXXX)
trap 'rm -f "$work/policy" "$work/sockets"; rmdir "$work"' EXIT
# Permit only the individual, read-only client socket directories from the
# declared session manifest. The standard profile already permits the common libs.
sed -n 's|^source = "\(/atrium/sockets/[a-z-]*\)"$|\1|p' org.atrium.forum-bar.toml > "$work/sockets"
test -s "$work/sockets"
while IFS= read -r dir; do test -d "$dir"; done < "$work/sockets"
awk '
    NR==FNR {dirs[++n]=$0; next}
    /^\[/ {mounts=($0=="[mount_sources]"); paths=0}
    mounts && /^ro_paths = \[$/ {paths=1; arrays++}
    paths && /^\]/ {
        for (i=1; i<=n; i++) if (!seen[i]) print "    \"" dirs[i] "\","
        paths=0
    }
    paths {for (i=1; i<=n; i++) if (index($0,"\"" dirs[i] "\"")) seen[i]=1}
    {print}
    END {if(arrays!=1 || !n) exit 1}
' "$work/sockets" /etc/atrium/jaild.policy.toml > "$work/policy"
atrium-jaild check-policy --policy "$work/policy"
install -d -o root -g wheel -m 0755 /etc/atrium/session.d /usr/local/share/atrium/apps/org.atrium.forum-bar/bin /var/lib/atrium/jails/dev-session-forum-bar
install -S -o root -g wheel -m 0555 /usr/local/bin/forum-bar /usr/local/share/atrium/apps/org.atrium.forum-bar/bin/forum-bar
install -S -o root -g _ostiarius -m 0550 sesstest /usr/local/libexec/atrium/dev-session-client
install -S -m 0644 "$work/policy" /etc/atrium/jaild.policy.toml
install -S -m 0644 org.atrium.forum-bar.toml /etc/atrium/session.d/
install -S -m 0644 45-atrium-ostiarius.toml /etc/atrium/services.d/
install -S -m 0755 desktop.sh /usr/local/libexec/atrium/desktop.sh
install -S -m 0755 atrium-dev-check /usr/local/sbin/atrium-dev-check
