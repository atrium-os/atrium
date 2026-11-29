#!/bin/sh
# Checked Aqueduct session with GIR as the device-side image oracle.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"
checks=4
if [ -n "${GPUSIM_RDNA4_RUNNER:-}" ]; then checks=5; fi
gate_begin fresco-native-executor "$checks"
out=${1:?usage: fresco-native-executor-host-check.sh NEW_EVIDENCE_DIR}
mkdir -m 700 "$out" || gate_abort "fresh evidence directory required"
out=$(cd "$out" && pwd)
export FRESCO_RENDERER_RECEIPTS="$out/signed" FRESCO_NATIVE_RECEIPTS="$out"
mkdir -m 700 "$FRESCO_RENDERER_RECEIPTS"
export FRESCO_TEST_PUBLIC="$out/colour.f3x"
python3 "$root/bundles/retained-colour/build.py" "$FRESCO_TEST_PUBLIC" &&
    ln "$FRESCO_TEST_PUBLIC" "$FRESCO_RENDERER_RECEIPTS/swizzle.f3x" &&
    python3 "$root/bundles/retained-colour/build.py" --commercial-fixture "$FRESCO_RENDERER_RECEIPTS/preserve.f3x" || gate_abort "shader compilation failed"
ok "built both immutable colour bundles"
cargo test --locked --manifest-path "$root/portcullis/Cargo.toml" -p opifex --test daemon --no-run --message-format=json > "$out/opifex-build.json" || gate_abort "Opifex fixture build failed"
FRESCO_OPIFEX_TEST=$(python3 - "$out/opifex-build.json" <<'PY_TEST'
import json, sys
with open(sys.argv[1]) as stream:
    paths = [msg["executable"] for line in stream if (msg := json.loads(line)).get("target", {}).get("name") == "daemon" and msg.get("executable")]
if len(paths) != 1: raise SystemExit("expected one Opifex fixture executable")
print(paths[0])
PY_TEST
) || gate_abort "missing Opifex test executable"
export FRESCO_OPIFEX_TEST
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
cargo test --release --locked --manifest-path "$root/aqueduct-gpu-host/Cargo.toml" --lib tier3_rdna4 -- --include-ignored --nocapture --test-threads=1 > "$out/native.log" 2>&1 || gate_abort "native compiler, admission or image oracle failed"
test -s "$out/session-frames.txt" || gate_abort "public loader test skipped"
ok "checked F6 admission and public worker images through the Atrium loader path"
test -s "$out/signed/session-frames.txt" || gate_abort "missing signed session receipts"
ok "checked signed public, shared and title-private workers across withdrawal and collection"
if [ -n "${GPUSIM_RDNA4_RUNNER:-}" ]; then
    python3 - "$out" "$GPUSIM_RDNA4_RUNNER" <<'PY_SIM' || gate_abort "native simulator replay failed"
from pathlib import Path
import subprocess, sys
out = Path(sys.argv[1])
jobs = sorted(out.glob("session-*/frame-*/job.txt"))
signed = sorted((out / "signed").glob("session-*/frame-*/job.txt"))
if (len(jobs), len(signed)) != (5, 8):
    raise SystemExit("expected five public and eight signed-title frames")
jobs.extend(signed)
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
    ok "executed thirteen F6 command streams with matching scene buffers and completion words on gpusim"
fi
gate_end
