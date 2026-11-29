#!/bin/sh
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
gate_begin fresco-commercial-host 5
out=${1:?usage: fresco-commercial-host-check.sh NEW_EVIDENCE_DIR}
mkdir -m 700 "$out" || gate_abort "fresh evidence directory required"
out=$(cd "$out" && pwd)
build="$root/bundles/retained-colour/build.py"
python3 "$build" "$out/swizzle.f3x" && python3 "$build" --commercial-fixture "$out/preserve.f3x" || gate_abort "shader compilation failed"
ok "compiled both competing implementations"
crate="$root/fresco-3d"
cargo build --locked --release --manifest-path "$crate/Cargo.toml" --features vulkan-extension --bin fresco-3d-renderer || gate_abort "worker build failed"
ok "built the Vulkan worker"
export FRESCO_RENDERER_WORKER="${CARGO_TARGET_DIR:-$crate/target}/release/fresco-3d-renderer"
export FRESCO_RENDERER_RECEIPTS="$out"
tests() { cargo test --locked --manifest-path "$root/portcullis/Cargo.toml" -p opifex --test daemon "$@"; }
tests renderer_cases > "$out/authority.log" 2>&1 || gate_abort "revision or authority tests failed"
grep -q '6 passed; 0 failed' "$out/authority.log" || gate_abort "authority tests were skipped"
ok "checked signed release, project, withdrawal and retention rules"
tests renderer_cases::signed_titles_render_their_pinned_implementation -- --ignored --exact --nocapture > "$out/dispatch.log" 2>&1 || gate_abort "signed dispatch failed"
grep -q '1 passed; 0 failed' "$out/dispatch.log" || gate_abort "device test was skipped"
ok "verified public, title-private and shared signed releases on the device"
tests renderer_cases::signed_project_purpose_reaches_only_its_render_worker -- --ignored --exact --nocapture > "$out/projects.log" 2>&1 || gate_abort "signed project dispatch failed"
grep -q '1 passed; 0 failed' "$out/projects.log" || gate_abort "project device test was skipped"
ok "verified separate signed preview and development workers on the device"
gate_end
