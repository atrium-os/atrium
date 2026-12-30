#!/bin/sh
# Ludus renderer on Atrium's own Vulkan driver with its CPU backend
# (docs/spec/ludus.md §9.4a): starts aqueduct-gpu-host with the Tier 2
# backend on a private socket, points the Vulkan loader at atrium-vk-icd
# only, and runs the M1 and M2 gates against it, then ludus-render's tests
# again in parallel (several instances and devices on one host at once,
# each of which must keep its own objects). Needs no GPU. Timings are from a
# CPU rasterizer on this host and are not product numbers.
#
#   sh scripts/ludus-cpu-driver-check.sh
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
gate_begin ludus-cpu-driver 6
dir=$(mktemp -d "${TMPDIR:-/tmp}/ludus-cpu-driver.XXXXXX")
host_pid=
cleanup() {
    [ -n "$host_pid" ] && kill "$host_pid" 2>/dev/null || true
    rm -rf "$dir"
}
trap cleanup EXIT

for crate in aqueduct-gpu-host atrium-vk-icd atrium-spv-compile; do
    (cd "$root/$crate" && cargo build --locked --release 2>&1) >"$dir/build.log" || {
        tail -20 "$dir/build.log"
        gate_abort "$crate did not build"
    }
done
ok "host, driver and shader compiler built"

lib="$root/atrium-vk-icd/target/release/libatrium_vk_icd.so"
[ -f "$lib" ] || gate_abort "no $lib"
cat >"$dir/icd.json" <<EOF
{ "file_format_version": "1.0.1",
  "ICD": { "library_path": "$lib", "api_version": "1.3.0" } }
EOF

mkdir "$dir/cache"
RUST_LOG=${RUST_LOG:-warn} "$root/aqueduct-gpu-host/target/release/aqueduct-gpu-host" \
    --socket "$dir/sock" --backend tier2 --tier2 --cache-root "$dir/cache" \
    --compile-binary "$root/atrium-spv-compile/target/release/atrium-spv-compile" \
    >"$dir/host.log" 2>&1 &
host_pid=$!
i=0
while [ ! -S "$dir/sock" ]; do
    i=$((i + 1))
    [ "$i" -le 50 ] || { tail -20 "$dir/host.log"; gate_abort "host socket did not appear"; }
    sleep 0.1
done
ok "CPU backend listening"

# Only our driver is visible, so the adapter cannot fall back to another.
VK_ICD_FILENAMES="$dir/icd.json" VK_DRIVER_FILES="$dir/icd.json" \
ATRIUM_VK_ICD_SOCKET="$dir/sock" LUDUS_VK_DEVICE=atrium-vk-icd \
    sh "$root/scripts/ludus-m1-check.sh" >"$dir/m1.log" 2>&1 && m1=0 || m1=$?
sed 's/^/  | /' "$dir/m1.log"
check "the M1 gate passes on the CPU driver" 0 "$m1"
VK_ICD_FILENAMES="$dir/icd.json" VK_DRIVER_FILES="$dir/icd.json" \
ATRIUM_VK_ICD_SOCKET="$dir/sock" LUDUS_VK_DEVICE=atrium-vk-icd \
    sh "$root/scripts/ludus-m2-check.sh" >"$dir/m2.log" 2>&1 && m2=0 || m2=$?
sed 's/^/  | /' "$dir/m2.log"
check "the M2 gate passes on the CPU driver" 0 "$m2"
# The M2 gate builds the shipping stages alone; the probe's test needs its own.
PROBE=1 sh "$root/ludus-render/shaders/build.sh" || gate_abort "the probe's stages did not compile"
VK_ICD_FILENAMES="$dir/icd.json" VK_DRIVER_FILES="$dir/icd.json" \
ATRIUM_VK_ICD_SOCKET="$dir/sock" LUDUS_VK_DEVICE=atrium-vk-icd \
    sh -c "cd '$root/ludus-render' && cargo test --locked --release -- --test-threads=4" \
    >"$dir/parallel.log" 2>&1 && par=0 || par=$?
grep -E -A2 '^test |^test result|panicked at' "$dir/parallel.log" | sed 's/^/  | /'
check "ludus-render's tests pass four at a time on one host" 0 "$par"
adapter=$(sed -n 's/^  adapter: //p' "$dir/m1.log" | head -1)
case "$adapter" in
    atrium-vk-icd*) ok "frames came from $adapter" ;;
    *) bad "frames came from [${adapter:-unknown}], not atrium-vk-icd" ;;
esac
gate_end
