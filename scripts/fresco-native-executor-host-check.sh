#!/bin/sh
# Checked Aqueduct session with GIR as the device-side image oracle.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
checks=3
if [ -n "${GPUSIM_RDNA4_RUNNER:-}" ]; then checks=4; fi
gate_begin fresco-native-executor "$checks"
out=${1:?usage: fresco-native-executor-host-check.sh NEW_EVIDENCE_DIR}
mkdir -m 700 "$out" || gate_abort "fresh evidence directory required"
out=$(cd "$out" && pwd)
export FRESCO_TEST_PUBLIC="$out/colour.f3x" FRESCO_NATIVE_RECEIPTS="$out"
python3 "$root/bundles/retained-colour/build.py" "$FRESCO_TEST_PUBLIC" || gate_abort "public shader compilation failed"
ok "built pinned public bundle"
cargo build --release --locked --manifest-path "$root/atrium-vk-icd/Cargo.toml" &&
    cargo build --release --locked --manifest-path "$root/fresco-3d/Cargo.toml" --features vulkan-extension --bin fresco-3d-renderer || gate_abort "ICD or worker build failed"
case $(uname -s) in Darwin) suffix=dylib ;; *) suffix=so ;; esac
icd="${CARGO_TARGET_DIR:-$root/atrium-vk-icd/target}/release/libatrium_vk_icd.$suffix"
export FRESCO_RENDERER_WORKER="${CARGO_TARGET_DIR:-$root/fresco-3d/target}/release/fresco-3d-renderer"
export VK_DRIVER_FILES="$out/atrium-icd.json"
python3 - "$icd" "$VK_DRIVER_FILES" <<'PY'
import json, sys
from pathlib import Path
icd = Path(sys.argv[1]).resolve(strict=True)
Path(sys.argv[2]).write_text(json.dumps({
    "file_format_version": "1.0.0", "ICD": {"library_path":str(icd),"api_version":"1.3.0"}
}))
PY
ok "selected Atrium ICD and built the worker"
if [ -n "${FRESCO_VULKAN_LIB_DIR:-}" ]; then export DYLD_FALLBACK_LIBRARY_PATH="$FRESCO_VULKAN_LIB_DIR"; fi
cargo test --release --locked --manifest-path "$root/aqueduct-gpu-host/Cargo.toml" --lib tier3_rdna4 -- --include-ignored --nocapture > "$out/native.log" 2>&1 || gate_abort "native compiler, admission or image oracle failed"
grep -q 'public_worker_through_atrium_loader ... ok' "$out/native.log" || gate_abort "loader test skipped"
ok "checked F6 admission and public worker images through the Atrium loader path"
if [ -n "${GPUSIM_RDNA4_RUNNER:-}" ]; then
    python3 - "$out" "$GPUSIM_RDNA4_RUNNER" <<'PY_SIM' || gate_abort "native simulator replay failed"
from pathlib import Path
import subprocess, sys
jobs = sorted(Path(sys.argv[1]).glob("session-*/frame-*/job.txt"))
if len(jobs) != 5:
    raise SystemExit("expected five captured frames")
for job in jobs:
    root = job.parent
    with (root / "simulator.log").open("w") as log:
        subprocess.run([sys.argv[2], str(root)], stdout=log, stderr=subprocess.STDOUT,
                       timeout=180, check=True)
    result = dict(line.split("=", 1) for line in (root / "result.txt").read_text().splitlines())
    if (result.get("device"), result.get("status"), result.get("wait_status")) != ("gpusim-rdna4", "ok", "0"):
        raise SystemExit(f"{root}: missing simulated device completion")
    for name in ("scene", "fence"):
        expected = (root / (name + ".expect")).read_bytes()
        actual = (root / (name + ".out")).read_bytes()
        size = (len(expected) + 4095) // 4096 * 4096
        if not expected or len(actual) != size or not actual.startswith(expected) or any(actual[len(expected):]):
            raise SystemExit(f"{root}: {name} differs, including allocation padding")
PY_SIM
    ok "executed five F6 command streams with matching scene buffers and completion words on gpusim"
fi
gate_end
