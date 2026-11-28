#!/bin/sh
# Run as root inside the commissioned disposable guest.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
cd "$(dirname "$0")"
mode=${1:-control}
case "$mode" in control|native) ;; *) echo 'usage: sh install.sh [control|native]' >&2; exit 2;; esac
test "$(id -u)" = 0
test "$(cat /etc/atrium/vaahana-desktop-owner)" = atriumdev
test "$(sha256 -q /boot/kernel/kernel)" = 72f1d6a529502841d80998dbfda96ad994a3a6e03feeb9efff2d497c73576f7d
test "$(sysctl -n kern.racct.enable)" = 1
while read -r digest path; do
    test "$(sha256 -q "$path")" = "$digest" || { echo "digest mismatch $path" >&2; exit 1; }
done < SHA256SUMS

for entry in _aqueduct-gpu:65014 _aqueduct-gpu-app:65015; do
    name=${entry%:*}
    uid=${entry#*:}
    id "$name" >/dev/null 2>&1 || pw useradd "$name" -u "$uid" -d /nonexistent -s /usr/sbin/nologin
    test "$(id -u "$name")" = "$uid"
    test "$(id -g "$name")" = "$uid"
done
install -d -m 0755 -o _aqueduct-gpu -g _aqueduct-gpu /atrium/sockets/aqueduct-gpu
install -d -m 0755 /usr/local/libexec/atrium
install -S -m 0755 bin/aqueduct-gpu-host /usr/local/libexec/atrium/vulkan-gate-broker

work=$(mktemp -d /root/atrium-vulkan-install.XXXXXXXX)
trap 'rm -rf "$work"' EXIT
# A separate local publisher lets Opifex verify both the file index and manifest.
key=/root/atrium-vulkan-gate-signing.pem
pub=/etc/atrium/publishers/vaahana-vulkan-gate.pem
if [ ! -e "$key" ]; then
    test ! -e "$pub"
    (umask 077 && openssl ecparam -name prime256v1 -genkey -noout -out "$work/key")
    install -m 0600 "$work/key" "$key"
fi
test ! -L "$key" && test "$(stat -f '%u:%Lp' "$key")" = 0:600
openssl ec -in "$key" -pubout -out "$work/public.pem"
if [ -e "$pub" ]; then cmp "$pub" "$work/public.pem"; else install -m 0644 "$work/public.pem" "$pub"; fi

app=org.atrium.vulkan.roundtrip
worker=org.atrium.aqueduct.gpu
# Opifex installs these signed app trees for unprivileged jail users.
umask 022
install_bundle() {
    opifex pack "$work/$1" --sign "$key"
    opifex install "$work/$1"
    test -s "/var/lib/atrium/apps/$1/content.index"
}
install_client() {
    application=$1
    program=$2
    manifest=$3
    install -d "$work/$application/bin" "$work/$application/lib" "$work/$application/usr/share/vulkan/icd.d"
    install -m 0755 "bin/$program" "$work/$application/bin/"
    install -m 0644 lib/libvulkan.so.1 lib/libatrium_vk_icd.so "$work/$application/lib/"
    install -m 0644 atrium_icd.json "$work/$application/usr/share/vulkan/icd.d/"
    install -m 0644 "$manifest" "$work/$application/atrium.toml"
    install_bundle "$application"
    sh ./as-atriumdev.sh /usr/local/bin/portcullis policy grant "$application" </dev/null
}
install_client "$app" loader_compute_roundtrip app.toml
if [ -f triangle.toml ]; then install_client org.atrium.vulkan.triangle loader_graphics_clear triangle.toml; fi
if [ -f vertex-color.toml ]; then install_client org.atrium.vulkan.vertex-color loader_graphics_vertex_color vertex-color.toml; fi
install -d "$work/$worker/bin"
install -m 0755 bin/aqueduct-gpu-host "$work/$worker/bin/aqueduct-gpu-worker"
install -m 0755 bin/atrium-spv-compile "$work/$worker/bin/"
install -m 0644 worker.toml "$work/$worker/atrium.toml"
install_bundle "$worker"
p=/etc/atrium/policy.toml
test -f "$p" && test ! -L "$p" && test "$(stat -f '%u:%Lp' "$p")" = 0:644
add_worker_rule() {
    if ! grep -Fqx "[workers.\"$1\"]" "$p"; then
        cp "$p" "$work/policy"
        cat >> "$work/policy" <<RULE

[workers."$1"]
callers = ["_aqueduct-gpu"]
run_as = "_aqueduct-gpu-app"
concurrent = 64
RULE
        install -S -m 0644 -o root -g wheel "$work/policy" "$p"
    fi
}
add_worker_rule "$worker"
if [ "$mode" = native ]; then
    native=org.atrium.aqueduct.gpu-rdna4
    install -d "$work/$native/bin"
    install -m 0755 bin/aqueduct-gpu-host "$work/$native/bin/aqueduct-gpu-rdna4-worker"
    install -m 0644 native.toml "$work/$native/atrium.toml"
    install_bundle "$native"
    add_worker_rule "$native"
    portcullis policy grant --system "$native"
fi
# The image must authorize the manifest's memory cap and the executor account.
for path in "$app/bin/loader_compute_roundtrip" "$app/lib/libvulkan.so.1" "$app/lib/libatrium_vk_icd.so" "$worker/bin/aqueduct-gpu-worker" "$worker/bin/atrium-spv-compile"; do
    file "/var/lib/atrium/apps/$path"
    sha256 "/var/lib/atrium/apps/$path"
done
