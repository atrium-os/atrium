#!/bin/sh
# The stock development image gives wheel write permission on its UFS root.
# Portcullis validates policy.toml and every directory up to this root.
set -eu
test "$(id -u)" = 0
test "$(sha256 -q /boot/kernel/kernel)" = 72f1d6a529502841d80998dbfda96ad994a3a6e03feeb9efff2d497c73576f7d
mount -p | awk '$1=="/dev/gpt/rootfs" && $2=="/" && $3=="ufs" {seen=1} END {exit !seen}'
for path in / /etc /etc/atrium; do
    test -d "$path" && test ! -L "$path" && test "$(stat -f %u "$path")" = 0 || { echo "Unexpected policy ancestor: $path" >&2; exit 1; }
    stat -f '%Su %Sp %N' "$path"
    chmod go-w "$path"
done
