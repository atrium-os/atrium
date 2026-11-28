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
workload=${2:-compute}
case "$workload" in
    compute) id=org.atrium.vulkan.roundtrip; program=loader_compute_roundtrip ;;
    triangle) id=org.atrium.vulkan.triangle; program=loader_graphics_clear ;;
    vertex-color) id=org.atrium.vulkan.vertex-color; program=loader_graphics_vertex_color ;;
    *) echo 'usage: sh verify.sh control|native [compute|triangle|vertex-color] [control-evidence]' >&2; exit 2 ;;
esac
checks=9
if [ "$workload" != compute ] && [ "$mode" = native ]; then
    control=${3:?native triangle needs the matching guest control evidence directory}
    test -f "$control/$workload-control.ok"
    checks=12
    if [ "$workload" = vertex-color ]; then checks=13; fi
fi
gate_name=vaahana-vulkan-$mode
if [ "$workload" != compute ]; then gate_name=$gate_name-$workload; fi
gate_begin "$gate_name" "$checks"
test "$(id -u)" = 0
sock=/atrium/sockets/aqueduct-gpu/aqueduct-gpu.sock
test ! -e "$sock" || gate_abort "existing broker socket $sock"
run=$(mktemp -d "/root/atrium-vulkan-$mode.XXXXXXXX")
echo "evidence $run"
app=/var/lib/atrium/apps/$id
executor=/var/lib/atrium/apps/$worker/bin/$entry
verify_product() {
    cmp -s "$1" "$2" || gate_abort "installed product differs from the package: $2"
    sha256 "$2" >> "$run/installed-sha256"
}
verify_product "bin/$program" "$app/bin/$program"
verify_product lib/libvulkan.so.1 "$app/lib/libvulkan.so.1"
verify_product lib/libatrium_vk_icd.so "$app/lib/libatrium_vk_icd.so"
verify_product bin/aqueduct-gpu-host "$executor"
verify_product bin/aqueduct-gpu-host /usr/local/libexec/atrium/vulkan-gate-broker
if [ "$workload" != compute ]; then
    verify_product service/frescod /usr/local/bin/atrium-frescod
    verify_product service/frescod /usr/local/bin/frescod
fi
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
if [ "$workload" != compute ] && [ "$mode" = native ]; then
    test "$(sysctl -n dev.atrium_gpu_amd.0.isolation.gfx_queues)" = 1 || gate_abort 'physical graphics queues are disabled'
    dmesg -a > "$run/kernel-before.log"
fi
if timeout 90 sh ./as-atriumdev.sh /usr/local/bin/portcullis launch "$id" </dev/null >"$run/client" 2>&1; then ok 'jailed client exited successfully'; else bad 'client exit'; fi
cat "$run/client" "$run/broker"
contains() { if grep -Fq "$1" "$2"; then ok "$1"; else bad "$1"; fi; }
if [ "$workload" = compute ]; then
    contains 'seed buffer (1 slots) with 0xdeadbeef -> OK' "$run/client"
    contains 'ssbo[0] after dispatch+invalidate -> 0x0000002a (want 0x0000002a)' "$run/client"
    contains 'PASS: full compute round-trip through the Khronos loader' "$run/client"
else
    contains 'readback buffer (256B) + 0xCD seed -> OK' "$run/client"
    if LC_ALL=C awk -v workload="$workload" -f triangle-readback.awk "$run/client" > "$run/rgba8.raw"; then
        ok 'all 64 RGBA pixels match the expected triangle and background'
    else
        bad 'incomplete or incorrect RGBA8 readback'
    fi
    check 'all 256 RGBA8 bytes match the Mac reference' "$(cat "$workload-rgba8.sha256")" "$(sha256 -q "$run/rgba8.raw")"
fi
contains "broker: workers are $worker jails from portcullisd" "$run/broker"
if grep -Eq 'broker: uid [1-9][0-9]* -> worker gpu[0-9]+ \(jail\)' "$run/broker"; then ok 'per-client executor jail'; else bad 'no executor jail'; fi
if [ "$mode" = control ]; then
    contains 'tier-2 backend selected;' "$run/broker"
elif [ "$workload" = compute ]; then
    if grep -Eq 'rdna4: completed F6 compute fence=[1-9][0-9]* dispatches=1$' "$run/broker"; then ok 'native F6 fence'; else bad 'missing native F6 fence'; fi
else
    if [ "$workload" = vertex-color ]; then contains 'rdna4: installed F6 vertex-color pipeline' "$run/broker"; fi
    contains 'handshake complete: client_kind=VulkanIcd, backend=amd:4609'  "$run/broker"
    if grep -Eq 'rdna4: completed F6 graphics fence=[1-9][0-9]* draws=1 target=8x8$' "$run/broker"; then
        ok 'worker acknowledged one completed 8x8 F6 draw'
    else
        bad 'missing completed F6 graphics fence'
    fi
    if cmp "$control/rgba8.raw" "$run/rgba8.raw"; then ok 'full native image matches guest CPU control'; else bad 'guest frame mismatch'; fi
    i=0
    while :; do
        dmesg -a > "$run/kernel-after.log"
        diff -u "$run/kernel-before.log" "$run/kernel-after.log" > "$run/kernel.diff" || test "$?" -eq 1
        sed -n '/^+[^+]/s/^+//p' "$run/kernel.diff" > "$run/kernel-new.log"
        if awk -f triangle-gfx.awk "$run/kernel-new.log"; then
            ok 'physical GFX queue submitted, completed its fence and closed without hangs'
            break
        fi
        i=$((i + 1))
        if [ "$i" -ge 10 ]; then cat "$run/kernel-new.log"; bad 'missing fresh physical GFX queue and fence evidence'; break; fi
        sleep 1
    done
fi
gate_end
if [ "$workload" != compute ] && [ "$mode" = control ]; then sha256 "$run/rgba8.raw" > "$run/$workload-control.ok"; fi
