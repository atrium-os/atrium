#!/bin/sh
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
gate_begin fresco-device-owner 2
out=${1:?usage: fresco-device-owner-host-check.sh NEW_EVIDENCE_DIR}
mkdir -m 700 "$out" || gate_abort "fresh evidence directory required"
out=$(cd "$out" && pwd)
export FRESCO_TEST_PUBLIC="$out/colour.f3x"
python3 "$root/bundles/retained-colour/build.py" "$FRESCO_TEST_PUBLIC" || gate_abort "shader compilation failed"
ok "compiled and validated pinned public package"
if [ -n "${FRESCO_VULKAN_LIB_DIR:-}" ]; then export DYLD_FALLBACK_LIBRARY_PATH="$FRESCO_VULKAN_LIB_DIR"; fi
cargo test --locked --release --manifest-path "$root/fresco-3d/Cargo.toml" --features vulkan-extension --test physical_device -- --ignored --nocapture > "$out/device.log" 2>&1 || gate_abort "device-owner regression failed"
grep -q '1 passed; 0 failed' "$out/device.log" || gate_abort "missing device test"
ok "observed pending fence, exact memory denial, sibling output and replacement"
gate_end
