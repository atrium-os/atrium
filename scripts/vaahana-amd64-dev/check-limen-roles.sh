#!/bin/sh
# Run after the viewport gate on the disposable commissioned guest.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
umask 077
cd "$(dirname "$0")"
kit=$(pwd -P)
case "$kit" in /root/*) ;; *) exit 1;; esac
test "$(id -u)" = 0
test "$(sysctl -n security.jail.jailed)" = 0
test "$(cat /etc/atrium/vaahana-desktop-owner)" = atriumdev
# This recomputes the externally verified archive's fixed member manifest
# and the two booted service manifests before using the fixture.
sh ./install-fresco-roles.sh verify
test -s state/limen.procstat
. ./gate.sh
gate_begin limen-provider-roles 8
out=$(mktemp -d /root/atrium-limen-providers.XXXXXXXX)
echo "LIMEN_PROVIDER_EVIDENCE=$out"
work=$(mktemp -d /root/atrium-limen-fixture.XXXXXXXX)
transient=$(mktemp -d /usr/local/bin/.limen-role-gate.XXXXXXXX)
policy=/etc/atrium/policy.toml
jobs=
restore_policy=0
restore_grant=0
cleanup() {
    for job in $jobs; do kill "$job" 2>/dev/null || :; done
    if [ "$restore_grant" = 1 ]; then as_dev /usr/local/bin/portcullis policy revoke "${prefix}parent" || exit 1; fi
    if [ "$restore_policy" = 1 ]; then
        if cmp -s "$work/policy.test" "$policy"; then
            install -S -o root -g wheel -m 0644 "$work/policy.orig" "$policy" || exit 1
        else
            echo 'worker policy changed during test; preserved evidence' >&2
            exit 1
        fi
    fi
    rm -f "$transient/identity-probe"
    rmdir "$transient"
    rm -rf "$work"
}
trap cleanup EXIT
sysctl -b kern.boot_id > "$out/boot-id"
cp state/limen.procstat state/limen.namespace state/namespace "$out"
key=/root/atrium-physical-gate-publisher.pem
test ! -L "$key"
test "$(stat -f '%u:%g:%Lp' "$key")" = 0:0:600
openssl ec -in "$key" -pubout -out "$work/pub"
cmp "$work/pub" /etc/atrium/publishers/atrium-physical-gate.pem
test ! -L "$policy"
test "$(stat -f '%u:%g:%Lp' "$policy")" = 0:0:644
cp "$policy" "$work/policy.orig"
cp "$policy" "$work/policy.test"
fixed_user=_limenfixture
missing_user=_limennosuch
if id "$missing_user" >/dev/null 2>&1; then gate_abort "negative account exists"; fi
# A fresh disposable identity, outside Portcullis' instance allocator.
fixed_uid=43001
if ! id "$fixed_user" >/dev/null 2>&1; then
    if pw usershow -u "$fixed_uid" >/dev/null 2>&1; then gate_abort "fixture uid occupied"; fi
    if pw groupshow -g "$fixed_uid" >/dev/null 2>&1; then gate_abort "fixture gid occupied"; fi
    pw groupadd "$fixed_user" -g "$fixed_uid"
    pw useradd "$fixed_user" -u "$fixed_uid" -g "$fixed_user" -d /nonexistent -s /usr/sbin/nologin -w no
fi
test "$(id -u "$fixed_user"):$(id -g "$fixed_user")" = "$fixed_uid:$fixed_uid"
prefix=org.atrium.limen.probe-
for lane in parent fixed instance direct missing; do
    app=$prefix$lane
    tree=$work/$app
    install -d -m 0755 "$tree" "$tree/bin"
    install -m 0755 bin/limen-roles-gate "$tree/bin/identity-$lane"
    cat > "$tree/atrium.toml" <<MANIFEST
[app]
id = "$app"
name = "Limen identity probe $lane"
version = "1"
entry = "bin/identity-$lane"
[resources]
memory = "128M"
cpu = 100
MANIFEST
    case "$lane" in
        parent) cat >> "$tree/atrium.toml" <<'MANIFEST'
[capabilities]
graphics = "fresco-socket"
embeds = ["editor-extension", "app-settings"]
MANIFEST
        ;;
        fixed|instance|missing) cat >> "$tree/atrium.toml" <<'MANIFEST'
[roles]
implements = ["editor-extension"]
[roles.editor-extension]
languages = ["*"]
MANIFEST
        ;;
    esac
    chmod 0644 "$tree/atrium.toml"
    (umask 022; opifex pack "$tree" --sign "$key"; opifex install "$tree") > "$out/$lane-install.log" 2>&1
    installed=/var/lib/atrium/apps/$app
    cmp "$installed/bin/identity-$lane" bin/limen-roles-gate
    sha256 "$installed/atrium.toml" "$installed/content.index" "$installed/bin/identity-$lane" >> "$out/installed.sha256"
done
for lane in fixed direct missing; do
    account=$fixed_user
    if [ "$lane" = missing ]; then account=$missing_user; fi
    cat >> "$work/policy.test" <<RULE

[workers."$prefix$lane"]
callers = ["_limen"]
run_as = "$account"
concurrent = 1
RULE
done
# Use the same typed, strictly parsed system-policy loader as Limen itself.
bin/limen-roles-gate validate-rules "$work/policy.test"
install -S -m 0644 -o root -g wheel "$work/policy.test" "$policy"
restore_policy=1
ok "five signed entries, confined fixed identity and exact worker rules"
group=$(id -gn atriumdev)
as_dev() {
    chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin "$@"
}
require_no_grant() {
    if as_dev /usr/local/bin/portcullis policy show "${prefix}parent" > "$work/grant-status" 2>&1; then
        gate_abort "preexisting grant for reserved fixture"
    fi
    grep -Fqx "no grant for ${prefix}parent" "$work/grant-status"
}
require_no_grant
as_dev /usr/local/bin/portcullis policy grant "${prefix}parent" </dev/null
restore_grant=1
jid=$(jls -j atrium-limend jid)
limen_uid=$(id -u _limen)
test "$limen_uid" -gt 0
# jexec -u resolves on the guest host before attachment. The tested caller
# checks its real/effective numeric uid from *inside* the original Limen jail.
chmod 0711 "$transient"
install -m 0555 bin/limen-roles-gate "$transient/identity-probe"
for f in parent direct; do mkfifo -m 0600 "$work/$f.fifo"; done
exec 3<> "$work/parent.fifo"
exec 4<> "$work/direct.fifo"
log=/var/log/atrium/atrium-limend.log
origin=$(stat -f '%d:%i' "$log")
start=$(stat -f %z "$log")
# The parent is a normal launch, registered to atriumdev. The CLI proxies
# stdin/stdout to the signed app. All observation waits are time-bounded.
timeout -k 2 85 chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin /usr/local/bin/portcullis launch "${prefix}parent" <&3 > "$out/parent.log" 2>&1 &
parent_job=$!
jobs=$parent_job
timeout -k 2 85 ktrace -i -t c -f "$out/direct.ktrace" jexec -u _limen "$jid" "$transient/identity-probe" direct "$limen_uid" "$fixed_uid" <&4 > "$out/direct.log" 2>&1 &
direct_job=$!
jobs="$jobs $direct_job"
timeout -k 2 55 sh -c 'until grep -Fqx LIVE_PARENT_READY "$1" && grep -q "^ATTACHED direct " "$2"; do sleep 1; done' sh "$out/parent.log" "$out/direct.log"
test "$(stat -f '%d:%i' "$log")" = "$origin"
tail -c "+$((start+1))" "$log" > "$out/limen.log"
ps -axo pid,jid,uid,ruid,ucomm > "$out/processes"
jls jid name path > "$out/jails"
for lane in fixed instance direct; do
    source=$out/parent.log
    if [ "$lane" = direct ]; then source=$out/direct.log; fi
    record=$(awk -v lane="$lane" '$1=="ATTACHED" && $2==lane && NF==6 {print $3,$4,$5,$6; n++} END {if(n!=1) exit 1}' "$source")
    set -- $record
    embed=$1 pid=$2 uid=$3 euid=$4
    test "$uid" = "$euid"
    test "$uid" -gt 0
    test "$uid" != "$limen_uid"
    jname=app-$(echo "$prefix$lane" | tr . -)--limen-$embed
    child_jid=$(awk -v n="$jname" '$2==n && $3=="/var/lib/atrium/jails/"n {print $1; count++} END{if(count!=1) exit 1}' "$out/jails")
    test "$child_jid" -gt 0
    awk -v p="$pid" -v j="$child_jid" -v u="$uid" -v entry="identity-$lane" '$1==p && $2==j && $3==u && $4==u && $5==entry {print; n++} END {exit n!=1}' "$out/processes" >> "$out/attested"
    if [ "$lane" = instance ]; then
        awk -v uid="$uid" -v id="${prefix}instance" '$1==uid && $2=="atriumdev" && $3==id {print;n++}END{exit n!=1}' /var/run/atrium/app-registry > "$out/instance-registry"
        test "$uid" != "$fixed_uid"
        parent_uid=$(awk '$5=="identity-parent"{print $3;n++}END{if(n!=1)exit 1}' "$out/processes")
        test "$uid" != "$parent_uid"
        test "$parent_uid" != "$(id -u atriumdev)"
        awk -v uid="$parent_uid" -v id="${prefix}parent" '$1==uid && $2=="atriumdev" && $3==id {print;n++}END{exit n!=1}' /var/run/atrium/app-registry > "$out/parent-registry"
    else
        test "$uid" = "$fixed_uid"
    fi
    if [ "$lane" != direct ]; then
        grep -F "provider ready embed=$embed app=$prefix$lane uid=$uid" "$out/limen.log" | grep -E "uid=$uid$" > "$out/$lane-authority"
    fi
    ok "$lane live PID and distinct jail run as exact ready UID $uid"
done
grep -F "launching ${prefix}missing " "$out/limen.log" | grep -F "$missing_user" > "$out/missing.reason"
if grep -F "app=${prefix}missing " "$out/limen.log"; then gate_abort "missing provider ready"; fi
if grep -F 'app-org-atrium-limen-probe-missing--' "$out/jails"; then gate_abort "missing provider jail"; fi
ok "running Limen refused the unknown account and denied this parent Curia's settings role"
printf Q >&3
printf Q >&4
wait "$parent_job"
wait "$direct_job"
jobs=
timeout -k 2 25 ktrace -i -t c -f "$out/denied.ktrace" jexec -u _limen "$jid" "$transient/identity-probe" missing "$limen_uid" "$fixed_uid" > "$out/denied.log" 2>&1
grep -F DIRECT_DENIED "$out/denied.log" | grep -F "$missing_user"
for arm in direct denied; do
    kdump -f "$out/$arm.ktrace" -t c > "$out/$arm.kdump"
    awk '$2=="identity-probe" && $3=="CALL" {print}' "$out/$arm.kdump" > "$out/$arm.calls"
    test -s "$out/$arm.calls"
done
grep 'sendmsg(' "$out/direct.calls" > "$out/fd-positive"
if grep 'sendmsg(' "$out/denied.calls"; then gate_abort "denied no-parent request passed descriptors"; fi
ok "same jailed launcher sent descriptors on success and sent none on missing-account refusal"
for attempt in $(jot 15); do
    jls jid name path > "$out/after"
    if ! grep -Eq 'app-org-atrium-limen-probe-|org_atrium_limen_probe-parent' "$out/after"; then break; fi
    sleep 1
done
if grep -E 'app-org-atrium-limen-probe-|org_atrium_limen_probe-parent' "$out/after"; then gate_abort "fixture jail survived release"; fi
cmp "$work/policy.test" "$policy"
install -S -m 0644 -o root -g wheel "$work/policy.orig" "$policy"
restore_policy=0
cmp "$work/policy.orig" "$policy"
as_dev /usr/local/bin/portcullis policy revoke "${prefix}parent"
restore_grant=0
require_no_grant
ok "provider jails reaped, fixture grant removed, original worker policy restored"
test -s state/limen.namespace
cmp state/limen.namespace state/namespace
ok "independent runtime checks cover both service namespaces"
gate_end
