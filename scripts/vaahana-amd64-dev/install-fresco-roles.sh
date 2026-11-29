#!/bin/sh
# Run on the separately cloned, private commissioned guest. Retain state/ as evidence.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
umask 077
case "${1:-}" in install|verify) mode=$1;; *) echo "usage: $0 install|verify" >&2; exit 2;; esac
test "$(id -u)" = 0
test "$(uname -m)" = amd64
test "$(sysctl -n security.jail.jailed)" = 0
test "$(cat /etc/atrium/vaahana-desktop-owner)" = atriumdev
cd "$(dirname "$0")"
kit=$(pwd -P)
case "$kit" in /root/*) ;; *) echo 'stage below private /root' >&2; exit 1;; esac
check_dir() {
    test -d "$1"
    test ! -L "$1"
    test "$(stat -f %u "$1")" = 0
    perm=$(stat -f %Lp "$1")
    test "$((0$perm & 022))" -eq 0
}
dir=$kit
private=0
while [ "$dir" != / ]; do
    check_dir "$dir"
    if [ "$((0$perm & 077))" -eq 0 ]; then private=1; fi
    dir=$(dirname "$dir")
done
test "$private" = 1
services=/etc/atrium/services.d
service=$services/40-atrium-frescod.toml
limen=$services/41-atrium-limend.toml
policy=/etc/atrium/jaild.policy.toml
jailroot=/var/lib/atrium/jails/frescod
log=/var/log/atrium/atrium-frescod.log
tools=/usr/local/bin
for dir in /usr/local "$tools" /etc/atrium "$services" "$jailroot"; do check_dir "$dir"; done
work=$(mktemp -d /root/atrium-role-check.XXXXXXXX)
probe_dir=
cleanup() {
    if [ -n "$probe_dir" ]; then rm -f "$probe_dir/probe"; rmdir "$probe_dir"; fi
    rm -rf "$work"
}
trap cleanup EXIT
for member in bin/fresco-3d-gate-host bin/atrium-portcullisd-bootstrap bin/portcullisd bin/frescod gate.sh install-fresco-roles.sh checkout-revision.txt; do
    test -f "$member"
    test ! -L "$member"
    digest=$(sha256 -q "$member")
    printf '%s  %s\n' "$digest" "$member"
done > "$work/receipt"
upgrade_limen=0
if [ -f bin/limend ]; then
    upgrade_limen=1
    for member in bin/limend bin/limen-roles-gate check-limen-roles.sh; do
        test -f "$member"
        test ! -L "$member"
        digest=$(sha256 -q "$member")
        printf '%s  %s\n' "$digest" "$member" >> "$work/receipt"
    done
fi
cmp "$work/receipt" SHA256SUMS
sysctl -b kern.boot_id > "$work/boot"
test "$(stat -f %z "$work/boot")" = 16
probe=$kit/bin/fresco-3d-gate-host
for f in "$service" "$policy" "$limen" "$tools/atrium-limend" "$tools/atrium-frescod" "$tools/frescod" "$tools/portcullisd" "$tools/atrium-portcullisd-bootstrap"; do
    test -f "$f"
    test ! -L "$f"
    test "$(stat -f %u "$f")" = 0
done
test -f "$log"
test ! -L "$log"
limen_receipt() {
    sha256 "$limen" "$tools/atrium-limend"
    jls -j atrium-limend path | awk '$1=="/var/lib/atrium/jails/limend" {n++} END {exit n!=1}'
    mount -p > "$work/mounts"
    awk '$1=="/etc/pwd.db" && $2=="/var/lib/atrium/jails/limend/etc/pwd.db" &&
        $3=="nullfs" && $4 ~ /(^|,)ro(,|$)/ {print; n++} END {exit n!=1}' "$work/mounts"
}
migrate() {
    "$probe" --activation-roles migrate "$1" "$2" "$work/services/40-atrium-frescod.toml" "$work/policy"
}
mkdir "$work/services"
if [ "$mode" = install ]; then
    # Reuse the original snapshot across retries, even after a partial install.
    if [ ! -d state ]; then
        mkdir "$work/state"
        cp "$service" "$work/state/service.orig"
        cp "$policy" "$work/state/policy.orig"
        cp "$work/receipt" "$work/state/kit.sha256"
        cp "$work/boot" "$work/state/installed-boot"
        if [ "$upgrade_limen" = 1 ]; then
            cp "$limen" "$work/state/limen.orig"
            sha256 "$limen" "$tools/atrium-limend" > "$work/state/limen.before"
        else
            limen_receipt > "$work/state/limen"
        fi
        sha256 "$tools/frescod" "$tools/atrium-frescod" "$tools/portcullisd" "$tools/atrium-portcullisd-bootstrap" > "$work/state/before.sha256"
        stat -f '%d:%i %z' "$log" > "$work/state/log-boundary"
        read -r inode size < "$work/state/log-boundary"
        head -c "$size" "$log" > "$work/prefix"
        sha256 -q "$work/prefix" > "$work/state/log-prefix.sha256"
        mv "$work/state" state
    fi
fi
check_dir state
test "$(stat -f %Lp state)" = 700
cmp state/kit.sha256 "$work/receipt"
test -f state/installed-boot
test ! -L state/installed-boot
test "$(stat -f %z state/installed-boot)" = 16
migrate state/service.orig state/policy.orig
new_limen=$work/services/41-atrium-limend.toml
if [ "$upgrade_limen" = 1 ]; then
    "$probe" --activation-roles migrate-limen state/limen.orig "$new_limen"
fi
if [ "$mode" = install ]; then
    cmp "$work/boot" state/installed-boot
    for pair in "service.orig $service $work/services/40-atrium-frescod.toml" "policy.orig $policy $work/policy"; do
        set -- $pair
        if ! cmp -s "state/$1" "$2"; then cmp "$2" "$3"; fi
    done
    atrium-jaild check-policy --policy "$work/policy"
    RUST_LOG=info bin/atrium-portcullisd-bootstrap --dry-run --services-dir "$work/services" > "$work/bootstrap.log" 2>&1
    awk '/name=atrium-frescod([[:space:]]|$)/ {n++} END {exit n!=1}' "$work/bootstrap.log"
    if [ "$upgrade_limen" = 1 ]; then
        if ! cmp -s state/limen.orig "$limen"; then cmp "$new_limen" "$limen"; fi
        awk '/name=atrium-limend([[:space:]]|$)/ {n++} END {exit n!=1}' "$work/bootstrap.log"
        install -S -o root -g wheel -m 0755 bin/limend "$tools/atrium-limend"
        install -S -o root -g wheel -m 0644 "$new_limen" "$limen"
    fi
    cp "$work/bootstrap.log" state/dry-run.log
    for name in atrium-portcullisd-bootstrap portcullisd frescod; do
        install -S -o root -g wheel -m 0755 "bin/$name" "$tools/$name"
    done
    install -S -o root -g wheel -m 0555 bin/frescod "$tools/atrium-frescod"
    install -S -o root -g wheel -m 0644 "$work/policy" "$policy"
    install -S -o root -g wheel -m 0644 "$work/services/40-atrium-frescod.toml" "$service"
    echo FRESCO_LAUNCHER_ROLES_INSTALLED
    exit 0
fi
. ./gate.sh
gate_begin fresco-launcher-roles 9
if cmp -s state/installed-boot "$work/boot"; then echo 'clean reboot required' >&2; exit 1; else test "$?" = 1; fi
ok "matched kit receipt and fresh kernel boot identity"
cmp "$work/policy" "$policy"
cmp "$work/services/40-atrium-frescod.toml" "$service"
for name in atrium-portcullisd-bootstrap portcullisd frescod; do cmp "bin/$name" "$tools/$name"; done
cmp bin/frescod "$tools/atrium-frescod"
ok "installed binaries and migrated service and jaild policy match the receipt"
if [ "$upgrade_limen" = 1 ]; then
    cmp "$new_limen" "$limen"
    cmp bin/limend "$tools/atrium-limend"
    limen_jid=$(jls -j atrium-limend jid)
    test "$limen_jid" -gt 0
    test "$(jls -j "$limen_jid" path)" = /var/lib/atrium/jails/limend
    mount -p > "$work/mounts"
    ok "Limen executable and reduced manifest match in the running service jail"
else
    limen_receipt > "$work/limen"
    cmp state/limen "$work/limen"
    ok "Limen manifest, executable and its read-only account database mount match"
fi
jid=$(jls -j atrium-frescod jid)
test "$jid" -gt 0
test "$(jls -j "$jid" path)" = "$jailroot"
# Never remove a mounted database or an unexpected file, including one
# reached via a symlink in the jail root.
remove_old_mountpoint() {
    rootdir=$1
    check_dir "$rootdir"
    awk -v j="$rootdir" '
      $2==j || $2==j"/etc" || $2 ~ ("^" j "/etc/(pwd.db|spwd.db|passwd|master.passwd)$") {bad=1}
      index($2,j"/")==1 && ($1=="/" || $1=="/etc" || $1 ~ /^\/etc\/(pwd\.db|spwd\.db|passwd|master\.passwd)$/) {bad=1}
      END {exit bad}' "$work/mounts"
    if [ -e "$rootdir/etc" ] || [ -L "$rootdir/etc" ]; then check_dir "$rootdir/etc"; fi
    old=$rootdir/etc/pwd.db
    if [ -e "$old" ] || [ -L "$old" ]; then
        test ! -L "$old"
        test -f "$old"
        test "$(stat -f '%u:%g:%Lp:%z:%l' "$old")" = 0:0:644:0:1
        rm "$old"
    fi
}
remove_old_mountpoint "$jailroot"
if [ "$upgrade_limen" = 1 ]; then remove_old_mountpoint /var/lib/atrium/jails/limend; fi
ok "service jail identities and live mount inventory"
# The canonical read-only /usr/local/bin mount already exists in this
# jail. Make the private gate probe reachable only during this verification.
probe_dir=$(mktemp -d "$tools/.fresco-role-probe.XXXXXXXX")
install -o root -g wheel -m 0555 "$probe" "$probe_dir/probe"
chmod 0711 "$probe_dir"
jexec "$jid" "$probe_dir/probe" --activation-roles namespace > state/namespace
test "$(wc -l < state/namespace)" -eq 4
if [ "$upgrade_limen" = 1 ]; then
    jexec "$limen_jid" "$probe_dir/probe" --activation-roles namespace > state/limen.namespace
    cmp state/namespace state/limen.namespace
fi
ok "all four account files absent in each migrated service jail"
ps -axo pid,jid,uid,ruid,ucomm > "$work/processes"
fuid=$(id -u _frescod)
pid=$(awk -v jid="$jid" -v uid="$fuid" '$2==jid && $3==uid && $4==uid && ($5=="atrium-frescod" || $5=="frescod") {p=$1; n++} END {if(n!=1) exit 1; print p}' "$work/processes")
live_binary() {
    procstat -b "$1" > "$work/executable"
    awk -v p="$1" -v path="$2" -v jail="${3:-}" '$1==p && ($NF==path || $NF==jail path) {print; n++} END {exit n!=1}' "$work/executable"
}
live_binary "$pid" "$tools/atrium-frescod" "$jailroot" > state/frescod.procstat
live_binary "$(cat /var/run/atrium/portcullisd-bootstrap.pid)" "$tools/atrium-portcullisd-bootstrap" > state/bootstrap.procstat
if [ "$upgrade_limen" = 1 ]; then
    limen_pid=$(awk -v jid="$limen_jid" -v uid="$(id -u _limen)" '$2==jid && $3==uid && $4==uid && $5=="atrium-limend" {p=$1; n++} END {if(n!=1) exit 1; print p}' "$work/processes")
    live_binary "$limen_pid" "$tools/atrium-limend" /var/lib/atrium/jails/limend > state/limen.procstat
fi
ok "live launcher and migrated service executable identities"
procstat -e "$pid" > "$work/environment"
awk '{for(i=1;i<=NF;i++) if ($i ~ /^FRESCOD_PEER_/) print $i; else if ($i ~ /^FRESCOD_(ACTIVATION_UIDS|SLOT_UIDS|FORUM_UID|FENESTRA_UIDS|SHEET_UIDS)=/) bad=1} END {exit bad}' "$work/environment" > "$work/roles"
sort "$work/roles" > state/live-roles
printf '%s\n' FRESCOD_PEER_SOURCE=launcher > "$work/expected"
"$probe" --activation-roles declarations > "$work/declarations"
: > "$work/accounts"
while read -r key account kind; do
    if uid=$(id -u "$account" 2>/dev/null); then
        if [ "$account" != root ]; then test "$uid" -gt 0; fi
        printf '%s=%s\n' "$key" "$uid" >> "$work/expected"
        printf '%s %s\n' "$account" "$uid" >> "$work/accounts"
    else
        test "$kind" = optional
        test "$account" != _fenestra
    fi
done < "$work/declarations"
sort "$work/expected" > "$work/roles"
cmp "$work/roles" state/live-roles
ok "kernel process environment matches resolved host accounts"
read -r inode size < state/log-boundary
if [ "$(stat -f '%d:%i' "$log")" = "$inode" ]; then
    test "$(stat -f %z "$log")" -ge "$size"
    head -c "$size" "$log" > "$work/prefix"
    test "$(sha256 -q "$work/prefix")" = "$(cat state/log-prefix.sha256)"
    tail -c "+$((size+1))" "$log" > "$work/current.log"
else
    cp "$log" "$work/current.log"
fi
awk -v pid="$pid" -v uid="$(id -u _limen)" '/activation tokens on/ && index($0,"binders: [" uid "]") && $NF==("pid=" pid) {print; n++} END {exit n!=1}' "$work/current.log" > state/current-binders
ok "latest service startup names exactly the resolved Limen binder"
printf 'atriumdev %s\n' "$(id -u atriumdev)" >> "$work/accounts"
: > state/purposes
while read -r account uid; do
    group=$(id -gn "$account")
    chroot -u "$account" -g "$group" -G "$group" / "$probe_dir/probe" --activation-roles consume "$account" "$uid" "$(id -g "$account")" >> state/purposes
done < "$work/accounts"
test "$(wc -l < state/purposes)" -eq "$(wc -l < "$work/accounts")"
ok "all present service identities and atriumdev received the exact purpose decisions"
gate_end
cat state/namespace state/live-roles state/current-binders state/purposes
echo "FRESCO_LAUNCHER_ROLES_BOOT_OK jid=$jid pid=$pid"
