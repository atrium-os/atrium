#!/bin/sh
# GODOT is the Godot 4.6 stable executable. nc must support Unix streams (-U).
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
gate_begin fresco-godot-host 3
out=${1:?usage: fresco-godot-host-check.sh NEW_EVIDENCE_DIR}
crate="$root/fresco-3d"
cargo build --locked --release --manifest-path "$crate/Cargo.toml" --bin fresco-3d-renderer --bin fresco-3d-gate-verify || gate_abort "build failed"
ok "built physical worker and independent verifier"
bin=${CARGO_TARGET_DIR:-$crate/target}/release
python3 "$crate/fixtures/godot/run.py" "${GODOT:-godot}" "$bin/fresco-3d-renderer" "$out" || gate_abort "Godot or worker failed"
ok "two headless games completed six synchronized commits each"
"$bin/fresco-3d-gate-verify" --godot "$out/a" "$out/b" "$out/verify" || gate_abort "image or wire oracle failed"
ok "verified thirteen full frames, handles and captured bytes"
gate_end
