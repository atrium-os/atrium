#!/bin/sh
# Run as root on the commissioned guest. Native mode requires the native
# bundle and the F6 hardware service before the broker is started.
set -eu
PATH=/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
export PATH
cd "$(dirname "$0")"
. ./gate.sh
mode=${1:?usage: sh verify.sh control|native}
case "$mode" in
    control) worker=org.atrium.aqueduct.gpu; entry=aqueduct-gpu-worker ;;
    native) worker=org.atrium.aqueduct.gpu-rdna4; entry=aqueduct-gpu-rdna4-worker ;;
    *) exit 2 ;;
esac
gate_begin "vaahana-vulkan-$mode" 9
test "$(id -u)" = 0
sock=/atrium/sockets/aqueduct-gpu/aqueduct-gpu.sock
test ! -e "$sock" || gate_abort "existing broker socket $sock"
run=$(mktemp -d "/root/atrium-vulkan-$mode.XXXXXXXX")
echo "evidence $run"
app=/var/lib/atrium/apps/org.atrium.vulkan.roundtrip
executor=/var/lib/atrium/apps/$worker/bin/$entry
verify_product() {
    cmp -s "$1" "$2" || gate_abort "installed product differs from the package: $2"
    sha256 "$2" >> "$run/installed-sha256"
}
verify_product bin/loader_compute_roundtrip "$app/bin/loader_compute_roundtrip"
verify_product lib/libvulkan.so.1 "$app/lib/libvulkan.so.1"
verify_product lib/libatrium_vk_icd.so "$app/lib/libatrium_vk_icd.so"
verify_product bin/aqueduct-gpu-host "$executor"
verify_product bin/aqueduct-gpu-host /usr/local/libexec/atrium/vulkan-gate-broker
if [ "$mode" = control ]; then verify_product bin/atrium-spv-compile "/var/lib/atrium/apps/$worker/bin/atrium-spv-compile"; fi
sha256 "$app/atrium.toml" "$app/content.index" "/var/lib/atrium/apps/$worker/atrium.toml" "/var/lib/atrium/apps/$worker/content.index" >> "$run/installed-sha256"
cat "$run/installed-sha256"
ok 'installed Vulkan app, libraries and execution binaries match this package'
chroot -u _aqueduct-gpu -g _aqueduct-gpu -G _aqueduct-gpu / /usr/bin/env -i PATH="$PATH" AQUEDUCT_GPU_WORKER_APP="$worker" /usr/local/libexec/atrium/vulkan-gate-broker --transport broker --socket "$sock" >"$run/broker" 2>&1 &
broker=$!
cleanup() {
    kill "$broker" 2>/dev/null || true
    wait "$broker" 2>/dev/null || true
    if [ -n "${own_socket:-}" ] && [ -S "$sock" ] && [ "$(stat -f %i "$sock")" = "$own_socket" ]; then rm -f "$sock"; fi
}
trap cleanup EXIT
i=0
until [ -S "$sock" ] && grep -Fq 'broker: listening on ' "$run/broker"; do
    i=$((i + 1))
    if [ "$i" -ge 30 ] || ! kill -0 "$broker" 2>/dev/null; then cat "$run/broker"; gate_abort 'broker start'; fi
    sleep 1
done
own_socket=$(stat -f %i "$sock")
check 'broker uid' 65014 "$(ps -p "$broker" -o uid | awk 'NR==2 {print $1}')"
if timeout 90 sh ./as-atriumdev.sh /usr/local/bin/portcullis launch org.atrium.vulkan.roundtrip </dev/null >"$run/client" 2>&1; then ok 'jailed client exited successfully'; else bad 'client exit'; fi
cat "$run/client" "$run/broker"
contains() { if grep -Fq "$1" "$2"; then ok "$1"; else bad "$1"; fi; }
contains 'seed buffer (1 slots) with 0xdeadbeef -> OK' "$run/client"
contains 'ssbo[0] after dispatch+invalidate -> 0x0000002a (want 0x0000002a)' "$run/client"
contains 'PASS: full compute round-trip through the Khronos loader' "$run/client"
contains "broker: workers are $worker jails from portcullisd" "$run/broker"
if grep -Eq 'broker: uid [1-9][0-9]* -> worker gpu[0-9]+ \(jail\)' "$run/broker"; then ok 'per-client executor jail'; else bad 'no executor jail'; fi
if [ "$mode" = control ]; then
    contains 'tier-2 backend selected;' "$run/broker"
else
    if grep -Eq 'rdna4: completed F6 compute fence=[1-9][0-9]* dispatches=1$' "$run/broker"; then ok 'native F6 fence'; else bad 'missing native F6 fence'; fi
fi
gate_end
