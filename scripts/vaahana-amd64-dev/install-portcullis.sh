#!/bin/sh
# On a private commissioned FreeBSD guest copy. Verify the outer archive SHA
# before extraction. Install once, cleanly reboot the guest, then run verify.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
umask 077
mode=${1:-}
case "$mode" in install|verify) ;; *) echo "usage: $0 install|verify" >&2; exit 2;; esac
cd "$(dirname "$0")"
test "$(id -u)" = 0
test "$(uname -m)" = amd64
test "$(cat /etc/atrium/vaahana-desktop-owner)" = atriumdev
test "$(sysctl -n security.jail.jailed)" = 0
# The uploader extracts as root into a private directory, preventing an app
# from editing the checked kit or replacing the commissioning receipts.
stage=$(pwd -P)
case "$stage" in /root/*) ;; *) echo 'expected private staging below /root' >&2; exit 1;; esac
has_private=0
while [ "$stage" != / ]; do
    test "$(stat -f '%u' "$stage")" = 0
    perms=$(stat -f '%Lp' "$stage")
    test "$((0$perms & 022))" -eq 0
    if [ "$((0$perms & 077))" -eq 0 ]; then has_private=1; fi
    stage=$(dirname "$stage")
done
test "$has_private" = 1
for dest in /usr/local /usr/local/bin /etc/atrium; do
    test -d "$dest"
    test ! -L "$dest"
    test "$(stat -f '%u' "$dest")" = 0
    perms=$(stat -f '%Lp' "$dest")
    test "$((0$perms & 022))" -eq 0
done
tmp=$(mktemp -d /root/atrium-viewport-check.XXXXXXXX)
trap 'rm -rf "$tmp"' EXIT
policy=/etc/atrium/jaild.policy.toml
state=commission
sysctl -b kern.boot_id > "$tmp/boot-id"
test "$(stat -f %z "$tmp/boot-id")" = 16
for binary in opifex portcullis portcullisd; do
    test -f "bin/$binary"
    test ! -L "bin/$binary"
    digest=$(sha256 -q "bin/$binary")
    printf '%s  %s\n' "$digest" "bin/$binary" >> "$tmp/expected"
    installed=/usr/local/bin/$binary
    test -f "$installed"
    test ! -L "$installed"
    test "$(stat -f '%u:%g' "$installed")" = 0:0
done
cmp "$tmp/expected" SHA256SUMS
# Reconcile the nested executable hashes and installer itself with the
# top-level manifest from the externally digest-verified archive.
(cd .. && for member in bin/fresco-3d-gate-app bin/fresco-3d-gate-host bin/fresco-3d-gate-verify \
          bin/fresco-3d-renderer gate.sh physical-scene-gate.sh checkout-revision.txt \
          viewport/install-portcullis.sh viewport/SHA256SUMS; do
    digest=$(sha256 -q "$member") || exit 1
    printf '%s  %s\n' "$digest" "$member"
done) > "$tmp/kit-receipt"
cmp "$tmp/kit-receipt" ../SHA256SUMS
test -f "$policy"
test ! -L "$policy"
test "$(stat -f '%u:%g:%Lp' "$policy")" = 0:0:644

allow_client_socket() {
    # Keep the commissioned clone's local policy. The only permitted change
    # inserts a single exact directory into the existing multiline RO list.
    awk '
      { lines[NR]=$0 }
      /^[[:space:]]*\[/ { section=($0 ~ /^[[:space:]]*\[mount_sources\][[:space:]]*(#.*)?$/) }
      section && /^[[:space:]]*ro_paths[[:space:]]*=[[:space:]]*\[[[:space:]]*(#.*)?$/ {
        opens++; opening=NR; inside=1
      }
      inside && /^[[:space:]]*"\/atrium\/sockets\/fresco"[[:space:]]*,?[[:space:]]*(#.*)?$/ { present++ }
      inside && /^[[:space:]]*\][[:space:]]*(#.*)?$/ { inside=0; closed=1 }
      END {
        if (opens!=1 || !closed || inside || present>1) exit 1
        for (i=1;i<=NR;i++) {
          print lines[i]
          if (i==opening && !present) print "    \"/atrium/sockets/fresco\","
        }
      }' "$1"
}

if [ "$mode" = install ]; then
    allow_client_socket "$policy" > "$tmp/jaild.policy.toml"
    atrium-jaild check-policy --policy "$tmp/jaild.policy.toml"
    # ldd may drop privileges. Keep the temporary working directory and
    # image executable under those credentials, with /root still private.
    install -d -m 0755 "$tmp/ldd"
    for binary in opifex portcullis portcullisd; do
        file "bin/$binary" | grep -E 'ELF 64-bit LSB.*x86-64.*FreeBSD' >/dev/null
        install -m 0755 "bin/$binary" "$tmp/ldd/$binary"
        (cd "$tmp/ldd" && ldd "./$binary") > "$tmp/$binary.ldd"
        cat "$tmp/$binary.ldd"
        if grep -q 'not found' "$tmp/$binary.ldd"; then exit 1; fi
    done
    if [ ! -d "$state" ]; then mkdir -m 0700 "$state"; fi
    test ! -L "$state"
    test "$(stat -f '%u:%g:%Lp' "$state")" = 0:0:700
    # The package was extracted into a root-only staging tree.
    if [ ! -f "$state/previous-policy.toml" ]; then
        install -m 0600 "$policy" "$state/previous-policy.toml"
    fi
    allow_client_socket "$state/previous-policy.toml" > "$tmp/from-original"
    cmp "$tmp/from-original" "$tmp/jaild.policy.toml"
    if [ ! -f "$state/previous-sha256.txt" ]; then
        sha256 "$policy" /usr/local/bin/opifex /usr/local/bin/portcullis /usr/local/bin/portcullisd > "$state/previous-sha256.txt"
    fi
    for binary in opifex portcullis portcullisd; do
        install -S -o root -g wheel -m 0755 "bin/$binary" "/usr/local/bin/$binary"
        cmp "bin/$binary" "/usr/local/bin/$binary"
    done
    if ! cmp -s "$policy" "$tmp/jaild.policy.toml"; then
        install -S -o root -g wheel -m 0644 "$tmp/jaild.policy.toml" "$policy"
    fi
    cp "$tmp/kit-receipt" "$state/kit-receipt"
    sha256 -q "$policy" > "$state/policy.sha256"
    cp "$tmp/boot-id" "$state/installed-boot-id"
    echo 'VIEWPORT_PORTCULLIS_INSTALLED'
    exit 0
fi

test ! -L "$state"
test "$(stat -f '%u:%g:%Lp' "$state")" = 0:0:700
test -f "$state/installed-boot-id"
test ! -L "$state/installed-boot-id"
test "$(stat -f %z "$state/installed-boot-id")" = 16
if cmp -s "$tmp/boot-id" "$state/installed-boot-id"; then
    echo 'commissioning requires a new guest boot' >&2
    exit 1
else
    test "$?" -eq 1
fi
test "$(sha256 -q "$policy")" = "$(cat "$state/policy.sha256")"
cmp "$tmp/kit-receipt" "$state/kit-receipt"
allow_client_socket "$state/previous-policy.toml" > "$tmp/from-original"
cmp "$tmp/from-original" "$policy"
for binary in opifex portcullis portcullisd; do
    test "$(stat -f '%u:%g:%Lp' "/usr/local/bin/$binary")" = 0:0:755
    cmp "bin/$binary" "/usr/local/bin/$binary"
    sha256 "/usr/local/bin/$binary"
done
pid=$(ps -axo pid,jid,uid,ucomm | awk '$2==0 && $3==0 && $4=="portcullisd" {pid=$1; n++} END {if(n!=1) exit 1; print pid}')
procstat -b "$pid" > "$tmp/running"
cat "$tmp/running"
awk -v pid="$pid" '$1==pid && $NF=="/usr/local/bin/portcullisd" {found=1} END {exit !found}' "$tmp/running"
test -S /atrium/sockets/portcullis/portcullis.sock
test -S /var/run/atrium/jaild.sock
echo "VIEWPORT_PORTCULLIS_BOOT_OK pid=$pid"
