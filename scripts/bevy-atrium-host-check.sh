#!/bin/sh
# Host gate for `bevy-atrium` (Bevy 0.20 -> fresco-3d -> ludus-render -> AGNP native executor)
# and `benchmarks/atrium-bevy-bench --no-default-features --features atrium-native`.
#
# Verifies on the host (zero wgpu, zero Vulkan, no VM required):
#   1. Fresh release builds of `atrium-gpu-native-executor` & `atrium-shader-compile` + AOT archive
#   2. `bevy-atrium` unit + live native-executor PBR/cutout/lights/DRS E2E tests
#   3. `atrium-bevy-bench` unit tests under `atrium-native` and `atrium-core`
#   4. Live `atrium-bevy-bench` native render (`160x90`, 5 measured + 2 warmup frames) with
#      JSON report + PPM pixel verification (exact dimensions, non-black, multi-color shading)
#   5. Dual-arch FreeBSD (`x86_64` + `aarch64`) cross-check of `bevy-atrium` & `atrium-bevy-bench`
#   6. Permissive-license audit (`licence-audit.py`) across `bevy-atrium` & `atrium-bevy-bench`

set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib/gate.sh"

TMPDIR_RUN=$(mktemp -d "${TMPDIR:-/tmp}/bevy-atrium-gate.XXXXXX")
trap 'rm -rf "$TMPDIR_RUN"' EXIT

EXEC_BIN="$ROOT/atrium-gpu-native-executor/target/release/atrium-gpu-native-executor"
COMP_BIN="$ROOT/atrium-shader-compile/target/release/atrium-shader-compile"
AOT_PATH="$TMPDIR_RUN/ludus-gfx1036.aota"
SHADERS_DIR="$ROOT/ludus-render/shaders"

gate_begin bevy-atrium-gate 6

run_check() {
    _label=$1
    shift
    if "$@"; then
        ok "$_label"
    else
        bad "$_label"
    fi
}

# 1. Build fresh release executor + shader compiler and cook Ludus AOT archive
run_check "Build release native executor, shader compiler, and Ludus AOT archive" \
    sh -eu -c '
        cd "$1/atrium-gpu-native-executor" && cargo build --locked --release
        cd "$1/atrium-shader-compile" && cargo build --locked --release
        "$2" --aot-ludus --shaders "$3" --out "$4" --target gfx1036
    ' _ "$ROOT" "$COMP_BIN" "$SHADERS_DIR" "$AOT_PATH"

# 2. bevy-atrium unit + live native-executor E2E tests
run_check "bevy-atrium unit and live native-executor PBR/DRS E2E tests" \
    sh -eu -c '
        cd "$1/bevy-atrium" && \
        LUDUS_NATIVE_GPU_EXEC="$2" \
        ATRIUM_SHADER_COMPILE_BIN="$3" \
        cargo test --locked
    ' _ "$ROOT" "$EXEC_BIN" "$COMP_BIN"

# 3. atrium-bevy-bench unit tests under atrium-native and atrium-core
run_check "atrium-bevy-bench unit tests (atrium-native & atrium-core)" \
    sh -eu -c '
        cd "$1/benchmarks/atrium-bevy-bench" && \
        cargo test --locked --no-default-features --features atrium-native && \
        cargo test --locked --no-default-features --features atrium-core
    ' _ "$ROOT"

# 4. Live atrium-bevy-bench native render + JSON & PPM pixel verification
run_live_render_check() {
    (
        cd "$ROOT/benchmarks/atrium-bevy-bench"
        LUDUS_NATIVE_GPU_EXEC="$EXEC_BIN" \
        ATRIUM_SHADER_COMPILE_BIN="$COMP_BIN" \
        LUDUS_NATIVE_GPU_AOT="$AOT_PATH" \
        LUDUS_SHADERS_DIR="$SHADERS_DIR" \
        cargo run --locked --release --no-default-features --features atrium-native -- \
            --preset low --extent 160x90 --frames 5 --warmup 2 --shadow-side 128 \
            --json "$TMPDIR_RUN/report.json" --dump-ppm "$TMPDIR_RUN/frame.ppm"
    )
    python3 - "$TMPDIR_RUN/report.json" "$TMPDIR_RUN/frame.ppm" <<'PYEOF'
import json, sys

report = json.load(open(sys.argv[1], encoding="utf-8"))
assert report["backend"] == "atrium-native-agnp", f"unexpected backend: {report}"
assert "atrium-native" in report["adapter"], f"unexpected adapter: {report}"
assert report["extent"] == [160, 90], f"unexpected extent: {report}"
assert report["samples"] == 5, f"expected 5 measured samples, got {report['samples']}"
assert report["depth_prepass"] is True, f"expected depth_prepass=true: {report}"
assert report["per_frame_readback"] is False, f"expected readback-free timed frames: {report}"
assert report["cpu_parts_us"]["scene"]["count"] >= 5, f"missing scene timing parts: {report}"
assert report["cpu_parts_us"]["read"]["count"] == 0, f"unexpected per-frame readback during timed run: {report}"
assert report["scene"]["opaque_meshes"] > 0
assert report["scene"]["cutout_meshes"] > 0
assert report["scene"]["translucent_meshes"] > 0

ppm = open(sys.argv[2], "rb").read()
hdr = b"P6\n160 90\n255\n"
assert ppm.startswith(hdr), f"bad PPM header: {ppm[:32]!r}"
pixels = ppm[len(hdr):]
assert len(pixels) == 160 * 90 * 3, f"bad PPM payload length: {len(pixels)}"
colors = {(pixels[i], pixels[i + 1], pixels[i + 2]) for i in range(0, len(pixels), 3)}
assert len(colors) > 25, f"rendered PPM lacks shading diversity ({len(colors)} distinct RGB)"
non_black = sum(1 for i in range(0, len(pixels), 3) if pixels[i] | pixels[i + 1] | pixels[i + 2])
assert non_black > (160 * 90) // 4, f"too few lit pixels: {non_black}"
print(f"bevy-atrium-gate: PPM verified 160x90 ({len(colors)} distinct RGB colors, {non_black} lit pixels, readback_count=0, median={report['frame_us']['median']}us)")
PYEOF
}

run_check "Live atrium-bevy-bench native render (JSON metrics + PPM shading verification)" \
    run_live_render_check

# 5. FreeBSD dual-arch cross-checks (zero wgpu, zero winit, zero Vulkan)
run_check "bevy-atrium & atrium-bevy-bench FreeBSD x86_64 + aarch64 cross-checks" \
    sh -eu -c '
        cd "$1/bevy-atrium" && \
        cargo check --locked --target x86_64-unknown-freebsd && \
        cargo check --locked --target aarch64-unknown-freebsd
        cd "$1/benchmarks/atrium-bevy-bench" && \
        cargo check --locked --no-default-features --features atrium-native --target x86_64-unknown-freebsd && \
        cargo check --locked --no-default-features --features atrium-native --target aarch64-unknown-freebsd
    ' _ "$ROOT"

# 6. Permissive-license audit & shell syntax check
run_check "bevy-atrium & atrium-bevy-bench permissive-license audit & sh -n" \
    sh -eu -c '
        python3 "$1/scripts/licence-audit.py" "$1/bevy-atrium"
        python3 "$1/scripts/licence-audit.py" "$1/benchmarks/atrium-bevy-bench"
        sh -n "$1/scripts/bevy-atrium-host-check.sh"
    ' _ "$ROOT"

gate_end
