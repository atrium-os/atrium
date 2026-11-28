#!/bin/sh
# Add Write to a commissioned daily seat using the installed Officina worker.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
cd "$(dirname "$0")"
test "$(id -u)" = 0
test "$(cat /etc/atrium/vaahana-desktop-owner)" = atriumdev
test "$(sha256 -q /boot/kernel/kernel)" = 72f1d6a529502841d80998dbfda96ad994a3a6e03feeb9efff2d497c73576f7d
converter=/var/lib/atrium/apps/org.atrium.sheets/bin/officina-convert
test "$(sha256 -q atrium-write)" = "$(awk '$2=="atrium-write" {print $1}' SHA256-BINARIES)"
test "$(sha256 -q "$converter")" = "$(awk '$2=="officina-convert" {print $1}' SHA256-BINARIES)"
deps=$(ldd ./atrium-write)
case "$deps" in *"not found"*) echo "$deps" >&2; exit 1;; esac
dest=/var/lib/atrium/apps/org.atrium.write
if [ -d "$dest" ]; then
    cmp atrium-write "$dest/bin/atrium-write"
    cmp "$converter" "$dest/bin/officina-convert"
    test -s "$dest/content.index"
else
    work=$(mktemp -d /root/atrium-write-build.XXXXXXXX)
    trap 'rm -rf "$work"' EXIT
    install -d "$work/app/bin"
    install -m 0755 atrium-write "$converter" "$work/app/bin/"
    install -m 0644 atrium.toml "$work/app/"
    (umask 077 && openssl ecparam -name prime256v1 -genkey -noout -out "$work/key")
    openssl ec -in "$work/key" -pubout -out "$work/public.pem"
    opifex pack "$work/app" --sign "$work/key"
    install -S -m 0644 "$work/public.pem" /etc/atrium/publishers/vaahana-write.pem
    opifex install "$work/app"
fi
su -l atriumdev -c '/usr/local/bin/portcullis policy grant org.atrium.write'
