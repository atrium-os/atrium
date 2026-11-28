#!/bin/sh
# Patch the F6 service on the commissioned disposable guest from private staging.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
cd "$(dirname "$0")"
mode=${1:-install}
case "$mode" in install|verify-boot) ;; *) exit 2 ;; esac
test "$(id -u)" = 0
test "$(cat /etc/atrium/vaahana-desktop-owner)" = atriumdev
test "$(sha256 -q /boot/kernel/kernel)" = 72f1d6a529502841d80998dbfda96ad994a3a6e03feeb9efff2d497c73576f7d
service=/etc/atrium/services.d/40-atrium-frescod.toml
grep -Eq '^path[[:space:]]*=[[:space:]]*"/usr/local/bin/atrium-frescod"$' "$service"
grep -Fq '"/atrium/sockets/fresco-gpu/fresco-gpu.sock"' "$service"
while read -r expected name; do test "$(sha256 -q "$name")" = "$expected"; done < SHA256SUMS
old=3333549af78f650dd20974151c924ea82b91ba4fdb041835e78a8ba5bc09d351
# The compute-verified service is the base for the offscreen graphics update.
compute=656fd8564a34cd4276d4bd6adf93fe82e371000fcfa6ce5e42d162bfd4f7c2da
solid=66786bf861c92609eedd70c5d53b7cb47dc686ab3576a8b9658b60f811780799
new=$(sha256 -q frescod)
test "$new" != "$old"
src=/usr/local/bin/frescod
exe=/usr/local/bin/atrium-frescod
for dest in "$src" "$exe"; do
    test -f "$dest" && test ! -L "$dest"
    test "$(stat -f '%u:%g' "$dest")" = 0:0
    actual=$(sha256 -q "$dest")
    case "$actual" in "$old"|"$compute"|"$solid"|"$new") ;; *) echo "unexpected compositor $dest $actual" >&2; exit 1 ;; esac
    echo "$dest before $actual"
done
test "$(stat -f %Lp "$src")" = 755 && test "$(stat -f %Lp "$exe")" = 555
config_hashes() {
    sha256 "$service" /etc/atrium/session.d/org.atrium.forum-bar.toml /etc/atrium/policy.toml /etc/atrium/jaild.policy.toml
}
if [ "$mode" = verify-boot ]; then
    test -s boot-before.txt && test -s config-before.txt
    config_hashes > config-after.txt
    cmp config-before.txt config-after.txt
    test "$(sysctl -n kern.boottime)" != "$(cat boot-before.txt)"
    test "$(sha256 -q "$src")" = "$new" && test "$(sha256 -q "$exe")" = "$new"
    jid=$(jls -j atrium-frescod jid | awk 'NF == 1 && $1+0 > 0 {print $1}')
    test -n "$jid"
    pid=$(ps -axo jid,uid,pid,ucomm | awk -v j="$jid" '$1==j && $2==65010 && $4=="atrium-frescod" {print $3}')
    test -n "$pid"
    procstat -b "$pid"
    echo "FRESCOD_COMPLETION_BOOT_OK jid=$jid pid=$pid sha256=$new"
    exit 0
fi
deps=$(ldd ./frescod)
echo "$deps"
case "$deps" in *"not found"*) exit 1 ;; esac
sysctl -n kern.boottime > boot-before.txt
config_hashes > config-before.txt
# Both preimages were validated before replacement. An interrupted install
# may safely resume when either path already contains the new image.
if [ "$(sha256 -q "$src")" != "$new" ]; then install -S -m 0755 -o root -g wheel frescod "$src"; fi
if [ "$(sha256 -q "$exe")" != "$new" ]; then install -S -m 0555 -o root -g wheel frescod "$exe"; fi
test "$(sha256 -q "$src")" = "$new" && test "$(sha256 -q "$exe")" = "$new"
sha256 "$src" "$exe"
echo 'FRESCOD_COMPLETION_INSTALLED'
