#!/bin/sh
# Install on the commissioned guest before rebooting into the native gate.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
cd "$(dirname "$0")"
test "$(id -u)" = 0
test "$(cat /etc/atrium/vaahana-desktop-owner)" = atriumdev
test "$(sha256 -q /boot/kernel/kernel)" = 72f1d6a529502841d80998dbfda96ad994a3a6e03feeb9efff2d497c73576f7d
test "$(id -u _frescod):$(id -g _frescod)" = 65010:65010
while read -r digest file; do
    test "$(sha256 -q "$file")" = "$digest"
done < SHA256SUMS
policy=/etc/atrium/jaild.policy.toml
service=/etc/atrium/services.d/40-atrium-frescod.toml
for path in "$policy" "$service"; do
    test ! -L "$path" && test "$(stat -f '%u:%Lp' "$path")" = 0:644
done
work=$(mktemp -d /root/atrium-f6.XXXXXXXX)
trap 'rm -rf "$work"' EXIT
awk -f f6-policy.awk "$policy" > "$work/policy"
atrium-jaild check-policy --policy "$work/policy"
cp "$service" "$work/service"
if ! grep -Eq '^key[[:space:]]*=[[:space:]]*"FRESCOD_GPU_SOCK"' "$service"; then
    cat >> "$work/service" <<'EOF'

[[exec.env]]
key = "FRESCOD_GPU_SOCK"
value = "/atrium/sockets/fresco-gpu/fresco-gpu.sock"
EOF
else
    awk '/^key[[:space:]]*=[[:space:]]*"FRESCOD_GPU_SOCK"/ { n++; if (getline && $0 ~ /^value[[:space:]]*=[[:space:]]*"\/atrium\/sockets\/fresco-gpu\/fresco-gpu.sock"$/) good++ }
        END { exit !(n == 1 && good == 1) }' "$service"
fi
for bin in portcullis opifex portcullisd; do
    ldd "bin/$bin" > "$work/deps"
    if grep -Fq 'not found' "$work/deps"; then cat "$work/deps" >&2; exit 1; fi
done
install -d -m 0755 -o _frescod -g _frescod /atrium/sockets/fresco-gpu
for bin in portcullis opifex portcullisd; do
    install -S -m 0755 -o root -g wheel "bin/$bin" "/usr/local/bin/$bin"
done
install -S -m 0644 -o root -g wheel "$work/policy" "$policy"
install -S -m 0644 -o root -g wheel "$work/service" "$service"
