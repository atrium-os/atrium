#!/bin/sh
# Set the Vulkan loader/ICD environment to select the host device.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
gate_begin fresco-extension-host 3
out=${1:?usage: fresco-extension-host-check.sh NEW_EVIDENCE_DIR}
mkdir -m 700 "$out" || gate_abort "fresh evidence directory required"
python3 "$root/bundles/retained-colour/build.py" "$out/colour.f3x" || gate_abort "shader compilation or SPIR-V validation failed"
ok "compiled and validated both stages"
crate="$root/fresco-3d"
cargo build --locked --release --manifest-path "$crate/Cargo.toml" --features vulkan-extension --bin fresco-3d-renderer || gate_abort "build failed"
ok "built Vulkan worker"
if [ -n "${FRESCO_VULKAN_LIB_DIR:-}" ]; then
    export DYLD_FALLBACK_LIBRARY_PATH="$FRESCO_VULKAN_LIB_DIR"
fi
python3 "$crate/fixtures/extension/check.py" "${CARGO_TARGET_DIR:-$crate/target}/release/fresco-3d-renderer" "$out/colour.f3x" "$out/workers" || gate_abort "worker or oracle failed"
ok "checked device completions, full images, refusals and warm bytes"
gate_end
