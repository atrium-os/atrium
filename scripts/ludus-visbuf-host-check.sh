#!/bin/sh
# Host gate for Step 1.4 Visibility Buffer + Tile-Classified Compute Shading
# (`docs/design/native-graphics-compute-stack.md` §4.2, §6 Step 1.4, §8 D3 & D8).
#
# Verifies on the host (zero wgpu, zero Vulkan, no VM required):
#   1. `atrium-rdna4-cmd` GFX10.3 & GFX12 indirect draw/dispatch unit tests
#   2. `atrium-shader-compile` 58-entry AOT suite (`SystemShaderId(49..=58)`, 0 register spills
#      on `gfx1036` & `gfx12`) + release builds of executor & compiler + cooked AOT archive
#   3. `atrium-gpu-native-proto` `CAP_VISBUF` & `Opcode::SetVisbuf` wire/fuzz/validator tests
#   4. `atrium-gpu-native-executor` VisBuf PM4 emission (`gfx1036` & `gfx12`) + E2E forward-vs-VisBuf
#      parity across all 3 tile classes (bare, plain, finish) & trailing forward draws
#   5. `ludus-render` VisBuf forward parity & `ludus-worker --visbuf` CLI validation
#   6. `bevy-atrium` Bevy PBR + cutout + translucent + multi-light VisBuf forward parity
#   7. Live `atrium-bevy-bench` A/B render (`--visbuf off` vs `--visbuf on`): verifies JSON
#      `"visbuf"` field, zero per-frame readback, and RGB PPM pixel parity
#   8. FreeBSD cross-checks (`x86_64` + `aarch64`), permissive-license audit across all 7 Step 1.4
#      crates, and `sh -n` syntax check

set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib/gate.sh"

TMPDIR_RUN=$(mktemp -d "${TMPDIR:-/tmp}/ludus-visbuf-gate.XXXXXX")
trap 'rm -rf "$TMPDIR_RUN"' EXIT

EXEC_BIN="$ROOT/atrium-gpu-native-executor/target/release/atrium-gpu-native-executor"
COMP_BIN="$ROOT/atrium-shader-compile/target/release/atrium-shader-compile"
AOT_PATH="$TMPDIR_RUN/ludus-gfx1036.aota"
SHADERS_DIR="$ROOT/ludus-render/shaders"

gate_begin ludus-visbuf-gate 8

run_check() {
    _label=$1
    shift
    if "$@"; then
        ok "$_label"
    else
        bad "$_label"
    fi
}

# 1. RDNA2/RDNA4 indirect draw & indirect dispatch packet tests
run_check "atrium-rdna4-cmd GFX10.3 & GFX12 indirect draw/dispatch tests" \
    sh -eu -c 'cd "$1/atrium-rdna4-cmd" && cargo test --locked' _ "$ROOT"

# 2. 58-entry AOT shader compiler suite (0 spills gfx1036 & gfx12) + release builds & AOT archive
run_check "atrium-shader-compile 58-entry AOT (0 spills) + release executor & archive" \
    sh -eu -c '
        cd "$1/atrium-shader-compile" && cargo test --release --locked && cargo build --locked --release
        cd "$1/atrium-gpu-native-executor" && cargo build --locked --release
        "$2" --aot-ludus --shaders "$3" --out "$4" --target gfx1036
    ' _ "$ROOT" "$COMP_BIN" "$SHADERS_DIR" "$AOT_PATH"

# 3. AGNP protocol CAP_VISBUF & Opcode::SetVisbuf tests
run_check "atrium-gpu-native-proto CAP_VISBUF & SetVisbuf wire/validator tests" \
    sh -eu -c 'cd "$1/atrium-gpu-native-proto" && cargo test --locked' _ "$ROOT"

# 4. Native executor VisBuf PM4 + E2E forward parity tests
run_check "atrium-gpu-native-executor VisBuf PM4 & E2E forward parity tests" \
    sh -eu -c 'cd "$1/atrium-gpu-native-executor" && cargo test --locked' _ "$ROOT"

# 5. ludus-render VisBuf forward parity & ludus-worker --visbuf CLI tests
run_check "ludus-render VisBuf forward parity & ludus-worker CLI validation" \
    sh -eu -c '
        cd "$1/ludus-render" && \
        cargo test --locked --lib && \
        cargo test --locked --bins && \
        LUDUS_NATIVE_GPU_EXEC="$2" \
        ATRIUM_SHADER_COMPILE_BIN="$3" \
        cargo test --locked --test native_backend visbuf_matches_forward_and_worker_cli_rejects_bogus
    ' _ "$ROOT" "$EXEC_BIN" "$COMP_BIN"

# 6. bevy-atrium Bevy PBR + cutout + translucent + lights VisBuf parity test
run_check "bevy-atrium Bevy PBR/cutout/translucent VisBuf forward parity" \
    sh -eu -c '
        cd "$1/bevy-atrium" && \
        LUDUS_NATIVE_GPU_EXEC="$2" \
        ATRIUM_SHADER_COMPILE_BIN="$3" \
        cargo test --locked --test retained_pipeline visbuf_matches_forward_on_bevy_pbr_cutout_translucent_and_lights
    ' _ "$ROOT" "$EXEC_BIN" "$COMP_BIN"

# 7. Live atrium-bevy-bench A/B smoke (--visbuf off vs --visbuf on) + PPM parity verification
run_bench_ab_check() {
    (
        cd "$ROOT/benchmarks/atrium-bevy-bench"
        LUDUS_NATIVE_GPU_EXEC="$EXEC_BIN" \
        ATRIUM_SHADER_COMPILE_BIN="$COMP_BIN" \
        LUDUS_NATIVE_GPU_AOT="$AOT_PATH" \
        LUDUS_SHADERS_DIR="$SHADERS_DIR" \
        cargo run --locked --release --no-default-features --features atrium-native -- \
            --preset low --extent 160x90 --frames 3 --warmup 1 --shadow-side 128 \
            --visbuf off \
            --json "$TMPDIR_RUN/fwd.json" --dump-ppm "$TMPDIR_RUN/fwd.ppm"

        LUDUS_NATIVE_GPU_EXEC="$EXEC_BIN" \
        ATRIUM_SHADER_COMPILE_BIN="$COMP_BIN" \
        LUDUS_NATIVE_GPU_AOT="$AOT_PATH" \
        LUDUS_SHADERS_DIR="$SHADERS_DIR" \
        cargo run --locked --release --no-default-features --features atrium-native -- \
            --preset low --extent 160x90 --frames 3 --warmup 1 --shadow-side 128 \
            --visbuf on \
            --json "$TMPDIR_RUN/visbuf.json" --dump-ppm "$TMPDIR_RUN/visbuf.ppm"
    )
    python3 - "$TMPDIR_RUN/fwd.json" "$TMPDIR_RUN/visbuf.json" \
        "$TMPDIR_RUN/fwd.ppm" "$TMPDIR_RUN/visbuf.ppm" <<'PYEOF'
import json, sys

fwd_rep = json.load(open(sys.argv[1], encoding="utf-8"))
vb_rep = json.load(open(sys.argv[2], encoding="utf-8"))

assert fwd_rep["visbuf"] is False, f"expected visbuf=false in forward report: {fwd_rep}"
assert vb_rep["visbuf"] is True, f"expected visbuf=true in visbuf report: {vb_rep}"
for tag, rep in (("fwd", fwd_rep), ("visbuf", vb_rep)):
    assert rep["backend"] == "atrium-native-agnp", f"{tag}: unexpected backend {rep}"
    assert rep["samples"] == 3, f"{tag}: expected 3 samples, got {rep['samples']}"
    assert rep["per_frame_readback"] is False, f"{tag}: unexpected per-frame readback"
    assert rep["cpu_parts_us"]["read"]["count"] == 0, f"{tag}: non-zero timed readbacks"

hdr = b"P6\n160 90\n255\n"
fwd_ppm = open(sys.argv[3], "rb").read()
vb_ppm = open(sys.argv[4], "rb").read()
assert fwd_ppm.startswith(hdr) and vb_ppm.startswith(hdr), "bad PPM header"
fp = fwd_ppm[len(hdr):]
vp = vb_ppm[len(hdr):]
assert len(fp) == 160 * 90 * 3 and len(vp) == 160 * 90 * 3, "bad PPM payload length"

max_diff = 0
gt1_pixels = 0
non_black = 0
colors = set()
total_pixels = 160 * 90
for i in range(0, len(fp), 3):
    r0, g0, b0 = fp[i], fp[i + 1], fp[i + 2]
    r1, g1, b1 = vp[i], vp[i + 1], vp[i + 2]
    colors.add((r1, g1, b1))
    if r1 | g1 | b1:
        non_black += 1
    d = max(abs(r0 - r1), abs(g0 - g1), abs(b0 - b1))
    if d > max_diff:
        max_diff = d
    if d > 1:
        gt1_pixels += 1

assert len(colors) > 25, f"visbuf PPM lacks shading diversity ({len(colors)} colors)"
assert non_black > total_pixels // 4, f"too few lit pixels in visbuf PPM: {non_black}"
assert max_diff <= 1 and gt1_pixels == 0, (
    f"forward vs visbuf PPM diverged beyond 1 LSB: "
    f"gt1_pixels={gt1_pixels}/{total_pixels}, max_diff={max_diff}"
)
print(
    f"ludus-visbuf-gate: A/B 160x90 PPM parity verified "
    f"(max_diff={max_diff}, gt1_pixels={gt1_pixels}/{total_pixels}, "
    f"colors={len(colors)}, lit={non_black})"
)
PYEOF
}

run_check "Live atrium-bevy-bench A/B (--visbuf off vs on) JSON & PPM parity" \
    run_bench_ab_check

# 8. FreeBSD cross-checks + permissive-license audit across all Step 1.4 crates + sh -n
run_check "FreeBSD cross-checks, licence-audit across Step 1.4 crates, & sh -n" \
    sh -eu -c '
        cd "$1/atrium-gpu-native-executor" && \
            cargo check --locked --target x86_64-unknown-freebsd
        cd "$1/ludus-render" && \
            cargo check --locked --target x86_64-unknown-freebsd && \
            cargo check --locked --target aarch64-unknown-freebsd
        cd "$1/bevy-atrium" && \
            cargo check --locked --target x86_64-unknown-freebsd && \
            cargo check --locked --target aarch64-unknown-freebsd
        cd "$1/benchmarks/atrium-bevy-bench" && \
            cargo check --locked --no-default-features --features atrium-native --target x86_64-unknown-freebsd && \
            cargo check --locked --no-default-features --features atrium-native --target aarch64-unknown-freebsd
        for d in atrium-rdna4-cmd atrium-shader-compile atrium-gpu-native-proto \
                 atrium-gpu-native-executor ludus-render bevy-atrium \
                 benchmarks/atrium-bevy-bench; do
            python3 "$1/scripts/licence-audit.py" "$1/$d"
        done
        sh -n "$1/scripts/ludus-visbuf-host-check.sh"
    ' _ "$ROOT"

gate_end
