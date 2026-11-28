#!/bin/sh
# Build and capture the 8x8 Vulkan readback through Atrium's Tier-2 CPU renderer on the Mac.
set -eu
repo=$(cd "$(dirname "$0")/../../.." && pwd)
out=${1:?new evidence directory}
workload=${2:-triangle}
case "$workload" in
    triangle) program=loader_graphics_clear ;;
    vertex-color) program=loader_graphics_vertex_color ;;
    vertex-color-bench) workload=vertex-color; program=loader_graphics_vertex_color_bench ;;
    *) echo 'expected triangle, vertex-color or vertex-color-bench' >&2; exit 2 ;;
esac
mkdir -p "$out"
out=$(cd "$out" && pwd)
for crate in aqueduct-gpu-host atrium-spv-compile; do
    (cd "$repo/$crate" && cargo build --offline --locked --bin "$crate")
done
(cd "$repo/atrium-vk-icd" && cargo build --offline --locked --lib --example "$program")
run=$(mktemp -d /tmp/atrium-triangle.XXXXXXXX)
socket=$run/gpu.sock
daemon=
cleanup() {
    if [ -n "$daemon" ]; then kill "$daemon" 2>/dev/null || true; wait "$daemon" 2>/dev/null || true; fi
    rm -rf "$run"
}
trap cleanup EXIT
icd=$repo/atrium-vk-icd/target/debug/libatrium_vk_icd.dylib
compiler=$repo/atrium-spv-compile/target/debug/atrium-spv-compile
client=$repo/atrium-vk-icd/target/debug/examples/$program
python3 -c 'import json,sys; json.dump({"file_format_version":"1.0.1","ICD":{"library_path":sys.argv[1],"api_version":"1.3.0"}},sys.stdout)' "$icd" > "$run/icd.json"
RUST_LOG=info "$repo/aqueduct-gpu-host/target/debug/aqueduct-gpu-host" --backend tier2 --tier2 --cache-root "$run/cache" --compile-binary "$compiler" --socket "$socket" > "$out/broker.log" 2>&1 &
daemon=$!
i=0
while [ ! -S "$socket" ]; do
    i=$((i + 1))
    if [ "$i" -ge 30 ] || ! kill -0 "$daemon" 2>/dev/null; then cat "$out/broker.log" >&2; exit 1; fi
    sleep 1
done
python3 - "$client" "$socket" "$run/icd.json" <<'PY' >"$out/client.log" 2>&1
import os, subprocess, sys
env = dict(os.environ, DYLD_LIBRARY_PATH="/opt/homebrew/opt/vulkan-loader/lib",
           ATRIUM_VK_ICD_SOCKET=sys.argv[2], VK_DRIVER_FILES=sys.argv[3])
subprocess.run([sys.argv[1]], env=env, timeout=90, check=True)
PY
cat "$out/client.log"
LC_ALL=C awk -v workload="$workload" -f "$repo/scripts/vaahana-amd64-dev/vulkan/triangle-readback.awk" "$out/client.log" > "$out/rgba8.raw"
want=$(cat "$repo/scripts/vaahana-amd64-dev/vulkan/$workload-rgba8.sha256")
test "$(shasum -a 256 "$out/rgba8.raw" | awk '{print $1}')" = "$want"
shasum -a 256 "$out/rgba8.raw" "$client" "$icd" "$compiler"
