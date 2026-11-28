#!/bin/sh
# Run in a commissioned, disposable Atrium amd64 guest. Fixture programs in
# the private kit were built on the host. No GPU or device node is required.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
kit=${1:?usage: physical-scene-gate.sh ABSOLUTE_KIT_DIRECTORY}
case "$kit" in /*) ;; *) exit 2;; esac
cd "$kit"
# Recompute the complete manifest from fixed paths before loading kit helpers.
# Exact comparison rejects missing, duplicate, reordered and unlisted entries.
manifest=$(mktemp /root/atrium-physical-manifest.XXXXXXXX)
trap 'rm -f "$manifest"' EXIT
for member in bin/fresco-3d-gate-app bin/fresco-3d-gate-host bin/fresco-3d-gate-verify \
              bin/fresco-3d-renderer gate.sh physical-scene-gate.sh checkout-revision.txt; do
    digest=$(sha256 -q "$member")
    printf '%s  %s\n' "$digest" "$member" >> "$manifest"
done
if [ -d viewport ]; then
    for member in viewport/install-portcullis.sh viewport/SHA256SUMS; do
        digest=$(sha256 -q "$member")
        printf '%s  %s\n' "$digest" "$member" >> "$manifest"
    done
fi
cmp "$manifest" SHA256SUMS
rm -f "$manifest"
trap - EXIT
. ./gate.sh
readonly gate_mode=${2:-headless}
case "$gate_mode" in
    headless) gate_begin physical-scene-jails 11;;
    viewport) gate_begin physical-scene-viewport 13;;
    *) gate_abort "expected headless or viewport";;
esac
test "$(id -u)" = 0
test "$(cat /etc/atrium/vaahana-desktop-owner)" = atriumdev
test "$(sysctl -n kern.racct.enable)" = 1
test "$(id -u _frescod)" = 65010
test "$(id -u _fresco-render)" = 65011
for name in fresco-3d-gate-host fresco-3d-gate-app fresco-3d-gate-verify fresco-3d-renderer; do
    test -x "bin/$name"
    file "bin/$name" | grep -E 'ELF 64-bit LSB.*x86-64.*FreeBSD' >/dev/null
done
ok "commissioned guest, RACCT and four amd64 entries present"
ok "package digests verified"
output=$(mktemp -d /root/atrium-physical-scene.XXXXXXXX)
echo "PHYSICAL_SCENE_EVIDENCE=$output"
mkdir -m 700 "$output/install"
kernel=$(sha256 -q /boot/kernel/kernel)
{ uname -a; freebsd-version -u; sysctl kern.osreldate; echo "kernel=$kernel"; cat SHA256SUMS; } > "$output/platform.txt"

# The enrolled publisher and worker policy live only on this disposable guest.
# Keep the development key under root; sign and verify all three distinct app
# IDs with Opifex's signed content-index + runtime-closure installation.
work=$(mktemp -d /root/atrium-physical-install.XXXXXXXX)
trap 'rm -rf "$work"' EXIT
umask 022
private_key=/root/atrium-physical-gate-publisher.pem
publisher=/etc/atrium/publishers/atrium-physical-gate.pem
# A dangling symlink fails -e and must be rejected before any install.
test ! -L "$private_key" || gate_abort "private key symlink"
test ! -L "$publisher" || gate_abort "publisher symlink"
test ! -L /etc/atrium/publishers
test -d /etc/atrium/publishers
test "$(stat -f '%u' /etc/atrium/publishers)" = 0
publisher_mode=$(stat -f '%Lp' /etc/atrium/publishers)
test "$((0$publisher_mode & 022))" -eq 0
if [ ! -e "$private_key" ]; then
    test ! -e "$publisher" || gate_abort "publisher has no matching private key"
    (umask 077 && openssl ecparam -name prime256v1 -genkey -noout -out "$work/publisher.key")
    install -m 0600 -o root -g wheel "$work/publisher.key" "$private_key"
fi
test -f "$private_key" || gate_abort "private key must be a regular file"
test "$(stat -f '%u:%g:%Lp' "$private_key")" = 0:0:600 || gate_abort "private key owner/mode"
openssl ec -in "$private_key" -pubout -out "$work/public.pem"
if [ ! -e "$publisher" ]; then
    install -m 0644 -o root -g wheel "$work/public.pem" "$publisher"
fi
test -f "$publisher" || gate_abort "publisher must be a regular file"
test "$(stat -f '%u:%g:%Lp' "$publisher")" = 0:0:644 || gate_abort "publisher owner/mode"
cmp "$publisher" "$work/public.pem"
ok "restricted signer and matching root-owned public key"

worker=org.atrium.fresco.path-worker
app_a=org.atrium.fresco.path-a
app_b=org.atrium.fresco.path-b
if [ "$gate_mode" = viewport ]; then
    sh ./viewport/install-portcullis.sh verify
    app_a=org.atrium.fresco.window-a
    app_b=org.atrium.fresco.window-b
    binder_dir=/usr/local/libexec/atrium
    test ! -L "$binder_dir"
    test -d "$binder_dir"
    test "$(stat -f '%u' "$binder_dir")" = 0
    dir_mode=$(stat -f '%Lp' "$binder_dir")
    test "$((0$dir_mode & 022))" -eq 0
    binder_group=$(id -gn _limen)
    install -S -o root -g "$binder_group" -m 0750 bin/fresco-3d-gate-host "$binder_dir/physical-view-bind"
    cmp bin/fresco-3d-gate-host "$binder_dir/physical-view-bind"
    ok "restricted slot binder installed for existing Limen authority"
fi
bundle() {
    id=$1 entry=$2 binary=$3
    tree=$work/$id
    install -d -m 0755 "$tree/bin"
    install -m 0755 "$kit/bin/$binary" "$tree/bin/$entry"
    case "$entry" in
        app-a|window-a) printf 'a\n' > "$tree/state-a";;
        app-b|window-b) printf 'b\n' > "$tree/state-b";;
    esac
    if [ "$id" = "$worker" ]; then
        install -d -m 0755 "$tree/tmp"
        # Run the trusted export reader in the worker's own namespace.
        install -m 0555 /bin/cat "$tree/bin/cat"
    fi
    cat > "$tree/atrium.toml" <<MANIFEST
[app]
id = "$id"
name = "Fresco physical scene gate $entry"
version = "1"
entry = "bin/$entry"

[resources]
memory = "128M"
cpu = 100
MANIFEST
    case "$entry" in
        window-a|window-b) printf '\n[capabilities]\ngraphics = "fresco-socket"\n' >> "$tree/atrium.toml";;
    esac
    # Exercise the actual jail-config translator, including socket reachability.
    portcullis launch --dry-run "$tree" > "$output/install/$id-jail-config.txt"
    case "$entry" in
        window-a|window-b)
            awk '/^ +src: / { sources++ }
                 /^ +src: "\/atrium\/sockets\/fresco",$/ { fresco++ }
                 /^ +"ro",$/ { ro++ }
                 /^ +devfs_actions: \[\],$/ { no_devices++ }
                 END { exit !(sources == 1 && fresco == 1 && ro == 1 && no_devices == 1) }' \
                "$output/install/$id-jail-config.txt";;
    esac
    opifex pack "$tree" --sign "$private_key" > "$output/install/$id-pack.txt" 2>&1
    opifex install "$tree" > "$output/install/$id-install.txt" 2>&1
    installed=/var/lib/atrium/apps/$id
    test -s "$installed/content.index"
    cmp "$installed/bin/$entry" "$kit/bin/$binary"
    sha256 "$installed/atrium.toml" "$installed/content.index" "$installed/bin/$entry" >> "$output/installed-sha256.txt"
}
if [ "$gate_mode" = viewport ]; then parent=window; else parent=app; fi
bundle "$app_a" "$parent-a" fresco-3d-gate-app
bundle "$app_b" "$parent-b" fresco-3d-gate-app
bundle "$worker" fresco-3d-renderer fresco-3d-renderer

ok "signed apps and worker installed with matched entries"
policy=/etc/atrium/policy.toml
test ! -L "$policy" || gate_abort "system policy symlink"
test -f "$policy" || gate_abort "system policy must be a regular file"
test "$(stat -f '%u:%g:%Lp' "$policy")" = 0:0:644 || gate_abort "system policy owner/mode"
prior=$(bin/fresco-3d-gate-host --worker-policy "$policy") || gate_abort "unexpected existing worker policy"
if [ "$prior" = absent ]; then
    cp "$policy" "$work/policy"
    cat >> "$work/policy" <<POLICY

[workers."$worker"]
callers = ["_frescod"]
run_as = "_fresco-render"
concurrent = 2
POLICY
    test "$(bin/fresco-3d-gate-host --worker-policy "$work/policy")" = exact
    install -S -o root -g wheel -m 0644 "$work/policy" "$policy"
fi
test "$(bin/fresco-3d-gate-host --worker-policy "$policy")" = exact || gate_abort "worker authorization"
ok "single authorized worker caller, service UID, and concurrency cap"
group=$(id -gn atriumdev)
for app in "$app_a" "$app_b"; do
    /usr/sbin/chroot -u atriumdev -g "$group" -G "$group" / /usr/bin/env -i \
        HOME=/home/atriumdev USER=atriumdev LOGNAME=atriumdev PATH=/usr/local/bin:/usr/bin:/bin \
        /usr/local/bin/portcullis policy grant "$app" </dev/null
done
jls jid name path > "$output/jails-before.txt"
ps -axo jid,uid,ruid,ucomm > "$output/processes-before.txt"
awk '$1+0 > 0 && ($4=="forum-wm" || $4=="forum-bar" || $4=="forum-dock") {live=1}
     $4=="fresco-3d-renderer" {physical=1}
     END {exit !(live && !physical)}' "$output/processes-before.txt"
ok "2D Forum observed with zero 3D workers before launch"
rc=0
if [ "$gate_mode" = viewport ]; then
    bin/fresco-3d-gate-host --viewport "$output/run" || rc=$?
else
    bin/fresco-3d-gate-host "$output/run" || rc=$?
fi
jls jid name path > "$output/jails-after.txt"
ps -axo jid,uid,ruid,ucomm > "$output/processes-after.txt"
awk '$4=="fresco-3d-renderer" {exit 1}' "$output/processes-after.txt"
test "$rc" = 0 || gate_abort "two-app supervisor failed; see $output/run"
ok "four distinct live jails and owner grants verified"
for role in a b; do
    set -- "$output/run"/p????????"$role".log
    if [ "$#" = 1 ] && grep -Fqx "APP_PRIVATE_NAMESPACE_OK $role" "$1"; then
        ok "signed app $role saw only its own private namespace after both first frames"
    else
        bad "missing signed app $role private namespace evidence"
    fi
done
grep -Fqx 'jails_removed=4' "$output/run/cleanup.txt"
grep -Fqx 'scene_bytes_in_use=0' "$output/run/cleanup.txt"
ok "four jails and their mounts gone, logical grants released"
bin/fresco-3d-gate-verify "$output/run/worker-a" "$output/run/worker-b" "$output/comparison" > "$output/verification.txt"
cat "$output/verification.txt"
grep -Fqx PHYSICAL_3D_GATE_OK "$output/verification.txt"
ok "six linear frames, camera-only traffic, isolation and refusal independently verified"
if [ "$gate_mode" = viewport ]; then
    grep -Fqx 'fixture_surfaces_released=1' "$output/run/cleanup.txt"
    test -s "$output/run/viewport-owners.tsv"
    grep -Fqx 'foreign_child_refused_before_bind=1' "$output/run/attachment-control.txt"
    test -f "$output/run/before-captured"
    test -f "$output/run/after-captured"
    ok "owner-bound viewports captured before and after the viewer click"
fi
gate_end
