#!/bin/sh
# Atrium Stage 1 E2E — Tier 2: Boundary & Corner Cases (BVA + Scope F22–F26)
# 5 BVA areas x 6 checks (30) + 8 Scope Negative Boundaries (8) = 38 checks.

set -eu

E2E_DIR=$(cd "$(dirname "$0")" && pwd)
E2E_ROOT=$(cd "$E2E_DIR/../.." && pwd)

. "$E2E_ROOT/scripts/lib/gate.sh"
. "$E2E_DIR/lib/common.sh"

e2e_setup_tier_trap
gate_begin stage1-e2e-tier2 38

# ============================================================================
# Area A — Step 1.1 BVA: Timestamps & Depth Pre-Pass (F1–F4)
# ============================================================================

# CHECK: T2-A1
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t2-a1.log" -- --test-threads=1 timestamp gpu_parts valid_bits calibrate &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-a1.log" 1 &&
   grep -q 'timestamp_valid_bits' "$E2E_ROOT/ludus-render/src/vulkan.rs" &&
   grep -q 'fn gpu_parts' "$E2E_ROOT/ludus-render/src/device.rs" &&
   grep -q 'fn gpu_timestamp_info' "$E2E_ROOT/ludus-render/src/device.rs"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-a1.log")
    [ -n "$_hint" ] || _hint="timestamp_valid_bits degradation path or Device defaults missing"
fi
e2e_record "T2-A1" "timestamp_valid_bits == 0 degradation path returns None cleanly without panic/NaN" "$_rc" "$_hint"

# CHECK: T2-A2
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t2-a2.log" -- --test-threads=1 depth_only depth_equal invalid_pipeline pipeline_desc pipeline_validation invalid_combinations depth_prepass_pipeline &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-a2.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-a2.log")
fi
e2e_record "T2-A2" "invalid PipelineDesc combinations (depth_only+depth_equal, depth_equal+blend/show) rejected with Err" "$_rc" "$_hint"

# CHECK: T2-A3
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t2-a3.log" --test reference -- --test-threads=1 every_fixture_scene_sees_what_the_reference_sees &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-a3.log" 1 &&
   grep -q 'pub depth_prepass' "$E2E_ROOT/ludus-render/src/device.rs"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-a3.log")
    [ -n "$_hint" ] || _hint="Pass::depth_prepass missing or empty-prepass reference parity failed"
fi
e2e_record "T2-A3" "empty Pass::depth_prepass = &[] boundary preserves identical forward-pass output" "$_rc" "$_hint"

# CHECK: T2-A4
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t2-a4.log" -- --test-threads=1 depth_only depth_prepass prepass reverse_z &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-a4.log" 1 &&
   grep -q 'depth_only' "$E2E_ROOT/ludus-render/src/vulkan.rs" &&
   grep -q 'CompareOp::GREATER' "$E2E_ROOT/ludus-render/src/vulkan.rs"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-a4.log")
    [ -n "$_hint" ] || _hint="depth_only reverse-Z (CompareOp::GREATER) classification missing in vulkan.rs"
fi
e2e_record "T2-A4" "depth_only reverse-Z (GREATER, clear 0.0) never misclassified as shadow (LESS, clear 1.0)" "$_rc" "$_hint"

# CHECK: T2-A5
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t2-a5-blend.log" --test blend -- --test-threads=1 &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-a5-blend.log" 2 &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t2-a5-pre.log" -- --test-threads=1 prepass depth_prepass &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-a5-pre.log" 1 &&
   grep -q 'depth_prepass' "$E2E_ROOT/ludus-render/src/scene.rs" &&
   grep -q 'depth_equal' "$E2E_ROOT/ludus-render/src/scene.rs"; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-a5-pre.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-a5-blend.log")
    [ -n "$_hint" ] || _hint="depth_prepass/depth_equal missing in scene.rs or blended/prepass test failure"
fi
e2e_record "T2-A5" "blended-only / zero-opaque boundary renders cleanly alongside depth pre-pass with zero underflow" "$_rc" "$_hint"

# CHECK: T2-A6
_rc=0; _hint=""
_t2a6_wk=$(e2e_find_bin "ludus-render" "ludus-worker" 2>/dev/null || true)
if [ -z "$_t2a6_wk" ]; then
    e2e_cargo_build_host "ludus-render" "$E2E_LOG_DIR/t2-a6-build.log" --release --bin ludus-worker || true
    _t2a6_wk=$(e2e_find_bin "ludus-render" "ludus-worker" 2>/dev/null || true)
fi
if [ -n "$_t2a6_wk" ]; then
    if e2e_expect_clean_reject 10 "$E2E_LOG_DIR/t2-a6.log" "$_t2a6_wk" --unknown-flag-e2e; then
        _rc=0
    else
        _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-a6.log")
    fi
else
    _rc=1; _hint="ludus-worker binary unavailable"
fi
e2e_record "T2-A6" "ludus-worker rejects unknown CLI flags cleanly (1..123, no timeout/signal/panic)" "$_rc" "$_hint"

# ============================================================================
# Area B — Step 1.2 BVA: Shader Cache Hardening & Broker Scoping (F6–F8)
# ============================================================================

# CHECK: T2-B1
_rc=0; _hint=""
if e2e_require_crate "atrium-shader-cache" 2>"$E2E_LOG_DIR/t2-b1.log" &&
   e2e_cargo_test "atrium-shader-cache" "$E2E_LOG_DIR/t2-b1.log" -- symlink nofollow &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-b1.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-b1.log")
fi
e2e_record "T2-B1" "O_NOFOLLOW rejects symlink cache entry/dir attacks without reading or modifying target" "$_rc" "$_hint"

# CHECK: T2-B2
_rc=0; _hint=""
if e2e_require_crate "atrium-shader-cache" 2>"$E2E_LOG_DIR/t2-b2.log" &&
   e2e_cargo_test "atrium-shader-cache" "$E2E_LOG_DIR/t2-b2.log" -- corrupt truncat oversized max_entry empty reject &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-b2.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-b2.log")
fi
e2e_record "T2-B2" "truncated, 0-byte, corrupt, and >max_entry_bytes cache files rejected safely with rejects++" "$_rc" "$_hint"

# CHECK: T2-B3
_rc=0; _hint=""
if e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t2-b3.log" --lib -- tier3_rdna4::isa_cache &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-b3.log" 4 &&
   grep -q 'atrium-shader-cache' "$E2E_ROOT/aqueduct-gpu-host/Cargo.toml" &&
   grep -qE 'target_is_gfx10|gfx10' "$E2E_ROOT/aqueduct-gpu-host/src/tier3_rdna4/isa_cache.rs" &&
   grep -qE 'compiler_version|key_mismatch|expected_key|key' "$E2E_ROOT/aqueduct-gpu-host/src/tier3_rdna4/isa_cache.rs"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-b3.log")
    [ -n "$_hint" ] || _hint="tier3_rdna4::isa_cache tests (< 4) or key/version/gfx10 checks missing"
fi
e2e_record "T2-B3" "CachedRecord rejects embedded key mismatch, compiler_version bump, and target_is_gfx10 mismatch" "$_rc" "$_hint"

# CHECK: T2-B4
_rc=0; _hint=""
if e2e_require_crate "atrium-shader-cache" 2>"$E2E_LOG_DIR/t2-b4.log" &&
   e2e_cargo_test "atrium-shader-cache" "$E2E_LOG_DIR/t2-b4.log" -- adopt_dirfd world_writable permission non_dir mode &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-b4.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-b4.log")
fi
e2e_record "T2-B4" "adopt_dirfd rejects non-directory fd and world-writable 0777 directory (fails closed)" "$_rc" "$_hint"

# CHECK: T2-B5
_rc=0; _hint=""
if e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t2-b5.log" --lib -- cache_dir traversal app_scope canonical_app app_isolation open_client_cache client_cache &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-b5.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-b5.log")
fi
e2e_record "T2-B5" "broker rejects malicious app-scope tokens (../, /, NUL, empty) and isolates per-(uid, app)" "$_rc" "$_hint"

# CHECK: T2-B6
_rc=0; _hint=""
if e2e_require_crate "atrium-shader-cache" 2>"$E2E_LOG_DIR/t2-b6.log" &&
   [ -d "$E2E_ROOT/atrium-shader-cache/src" ] &&
   grep -rq --include='*.rs' '0o600' "$E2E_ROOT/atrium-shader-cache/src" &&
   grep -rq --include='*.rs' '0o700' "$E2E_ROOT/atrium-shader-cache/src" &&
   grep -rq --include='*.rs' 'O_NOFOLLOW' "$E2E_ROOT/atrium-shader-cache/src" &&
   grep -rq --include='*.rs' 'O_EXCL' "$E2E_ROOT/atrium-shader-cache/src"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-b6.log")
    [ -n "$_hint" ] || _hint="atrium-shader-cache/src missing 0o600/0o700/O_NOFOLLOW/O_EXCL hardening primitives"
fi
e2e_record "T2-B6" "atrium-shader-cache enforces 0o600 file / 0o700 dir modes with O_NOFOLLOW and O_EXCL" "$_rc" "$_hint"

# ============================================================================
# Area C — Step 1.3 BVA: Hostile Wire Framing & Compiler Jail (F9–F13)
# ============================================================================

_exec_bin=$(e2e_find_bin "atrium-gpu-native-executor" "atrium-gpu-native-executor" 2>/dev/null || true)
if [ -z "$_exec_bin" ] && e2e_require_crate "atrium-gpu-native-executor" 2>/dev/null; then
    e2e_cargo_build_host "atrium-gpu-native-executor" "$E2E_LOG_DIR/t2-build-exec.log" --release || true
    _exec_bin=$(e2e_find_bin "atrium-gpu-native-executor" "atrium-gpu-native-executor" 2>/dev/null || true)
fi

_comp_bin=$(e2e_find_bin "atrium-shader-compile" "atrium-shader-compile" 2>/dev/null || true)
if [ -z "$_comp_bin" ] && e2e_require_crate "atrium-shader-compile" 2>/dev/null; then
    e2e_cargo_build_host "atrium-shader-compile" "$E2E_LOG_DIR/t2-build-comp.log" --release || true
    _comp_bin=$(e2e_find_bin "atrium-shader-compile" "atrium-shader-compile" 2>/dev/null || true)
fi

# CHECK: T2-C1
_rc=0; _hint=""
if [ -n "$_exec_bin" ]; then
    for _case in bad_magic version_zero version_unsupported len_over_max len_u32_max; do
        if ! python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-hostile --bin "$_exec_bin" --case "$_case" --timeout 5 >"$E2E_LOG_DIR/t2-c1-${_case}.log" 2>&1; then
            _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-c1-${_case}.log")
            break
        fi
    done
else
    _rc=1; _hint="atrium-gpu-native-executor binary unavailable"
fi
e2e_record "T2-C1" "live executor cleanly rejects bad_magic, version_zero/unsupported, len_over_max (16MiB+1), len_u32_max" "$_rc" "$_hint"

# CHECK: T2-C2
_rc=0; _hint=""
if e2e_require_crate "atrium-gpu-native-proto" 2>"$E2E_LOG_DIR/t2-c2.log" &&
   e2e_cargo_test "atrium-gpu-native-proto" "$E2E_LOG_DIR/t2-c2.log" -- overflow handle destroy buffer_use poison session state_machine &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-c2.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-c2.log")
fi
e2e_record "T2-C2" "atrium-gpu-native-proto rejects integer overflows, unknown/destroyed handles, wrong BufferUse, poisoned sessions" "$_rc" "$_hint"

# CHECK: T2-C3
_rc=0; _hint=""
if [ -n "$_exec_bin" ] &&
   python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-hostile --bin "$_exec_bin" --case raw_spirv_frame --timeout 5 >"$E2E_LOG_DIR/t2-c3-a.log" 2>&1 &&
   python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-hostile --bin "$_exec_bin" --case raw_spirv_in_frame --timeout 5 >"$E2E_LOG_DIR/t2-c3-b.log" 2>&1; then
    _rc=0
else
    _rc=1
    if [ -z "$_exec_bin" ]; then
        _hint="atrium-gpu-native-executor binary unavailable"
    else
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-c3-a.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-c3-b.log")
    fi
fi
e2e_record "T2-C3" "live native executor refuses raw SPIR-V (0x07230203) frame and SPIR-V-in-AGNP payload cleanly" "$_rc" "$_hint"

# CHECK: T2-C4
_rc=0; _hint=""
if [ -n "$_comp_bin" ]; then
    for _case in empty_stdin random_garbage truncated_spirv oversized_payload bad_spirv_opcodes; do
        if ! python3 "$E2E_DIR/lib/wire_probe.py" --probe-compiler-hostile --bin "$_comp_bin" --case "$_case" --timeout 5 >"$E2E_LOG_DIR/t2-c4-${_case}.log" 2>&1; then
            _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-c4-${_case}.log")
            break
        fi
    done
else
    _rc=1; _hint="atrium-shader-compile binary unavailable"
fi
e2e_record "T2-C4" "atrium-shader-compile --stdio rejects all 5 hostile SPIR-V/stdin inputs with non-zero exit & 0 panics" "$_rc" "$_hint"

# CHECK: T2-C5
_rc=0; _hint=""
_sb_secret="$E2E_WORK/sandbox_canary.txt"
printf 'atrium-canary\n' >"$_sb_secret"
chmod 0600 "$_sb_secret"
if [ -n "$_comp_bin" ] &&
   [ -r /etc/passwd ] &&
   python3 "$E2E_DIR/lib/wire_probe.py" --probe-sandbox-check --bin "$_comp_bin" --path /etc/passwd --timeout 5 >"$E2E_LOG_DIR/t2-c5-a.log" 2>&1 &&
   python3 "$E2E_DIR/lib/wire_probe.py" --probe-sandbox-check --bin "$_comp_bin" --path "$_sb_secret" --timeout 5 >"$E2E_LOG_DIR/t2-c5-b.log" 2>&1; then
    _rc=0
else
    _rc=1
    if [ -z "$_comp_bin" ]; then
        _hint="atrium-shader-compile binary unavailable"
    else
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-c5-a.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-c5-b.log")
    fi
fi
e2e_record "T2-C5" "atrium-shader-compile --sandbox-check blocks /etc/passwd and 0600 tmp secret with 0 GPU fds" "$_rc" "$_hint"

# CHECK: T2-C6
_rc=0; _hint=""
if [ -n "$_comp_bin" ]; then
    if e2e_expect_clean_reject 10 "$E2E_LOG_DIR/t2-c6-t.log" "$_comp_bin" --aot-ludus --shaders "$E2E_ROOT/ludus-render/shaders" --out "$E2E_WORK/t2c6-bad.aota" --target invalid_gpu &&
       e2e_expect_clean_reject 10 "$E2E_LOG_DIR/t2-c6-d.log" "$_comp_bin" --aot-ludus --shaders "$E2E_WORK/nonexistent_shaders" --out "$E2E_WORK/t2c6-miss.aota" --target gfx1036 &&
       [ ! -e "$E2E_WORK/t2c6-bad.aota" ] && [ ! -e "$E2E_WORK/t2c6-miss.aota" ]; then
        _rc=0
    else
        _rc=1
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-c6-t.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-c6-d.log")
        [ -n "$_hint" ] || _hint="invalid --target or missing --shaders accepted or emitted partial archive"
    fi
else
    _rc=1; _hint="atrium-shader-compile binary unavailable"
fi
e2e_record "T2-C6" "atrium-shader-compile --aot-ludus rejects invalid --target and missing shader dir cleanly without partial output" "$_rc" "$_hint"

# ============================================================================
# Area D — Step 1.3 BVA: Manifests, AOTA Integrity, Truncation & W^X (F11, F14–F16)
# ============================================================================

# CHECK: T2-D1
_rc=0; _hint=""
if e2e_require_crate "atrium-gpu-native-proto" 2>"$E2E_LOG_DIR/t2-d1.log" &&
   e2e_cargo_test "atrium-gpu-native-proto" "$E2E_LOG_DIR/t2-d1.log" -- vgpr sgpr lds user_sgpr compiled_shader validate &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-d1.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-d1.log")
fi
e2e_record "T2-D1" "CompiledShader::validate rejects out-of-range VGPR/SGPR/LDS/user_sgprs boundaries" "$_rc" "$_hint"

# CHECK: T2-D2
_rc=0; _hint=""
if e2e_require_crate "atrium-gpu-native-proto" 2>"$E2E_LOG_DIR/t2-d2.log" &&
   e2e_cargo_test "atrium-gpu-native-proto" "$E2E_LOG_DIR/t2-d2.log" -- align digest sha256 empty_code max_binary code_len compiled_shader manifest &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-d2.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-d2.log")
fi
e2e_record "T2-D2" "CompiledShader::validate rejects empty, unaligned, oversized, and digest-mismatched code" "$_rc" "$_hint"

# CHECK: T2-D3
_rc=0; _hint=""
if [ -n "$_comp_bin" ] && [ -n "$_exec_bin" ]; then
    _good_aota="$E2E_WORK/t2d3-good.aota"
    if e2e_timeout 180 "$_comp_bin" --aot-ludus --shaders "$E2E_ROOT/ludus-render/shaders" --out "$_good_aota" --target gfx1036 >"$E2E_LOG_DIR/t2-d3-gen.log" 2>&1 &&
       python3 "$E2E_DIR/lib/wire_probe.py" --tamper-file --src "$_good_aota" --dst "$E2E_WORK/t2d3-magic.aota" --mode bad_magic >"$E2E_LOG_DIR/t2-d3-tamper.log" 2>&1 &&
       python3 "$E2E_DIR/lib/wire_probe.py" --tamper-file --src "$_good_aota" --dst "$E2E_WORK/t2d3-trunc.aota" --mode truncate >>"$E2E_LOG_DIR/t2-d3-tamper.log" 2>&1 &&
       python3 "$E2E_DIR/lib/wire_probe.py" --tamper-file --src "$_good_aota" --dst "$E2E_WORK/t2d3-flip.aota" --mode flip_byte >>"$E2E_LOG_DIR/t2-d3-tamper.log" 2>&1; then
        _v_bm=0; python3 "$E2E_DIR/lib/wire_probe.py" --verify-aota --file "$E2E_WORK/t2d3-magic.aota" >/dev/null 2>&1 || _v_bm=$?
        _v_tr=0; python3 "$E2E_DIR/lib/wire_probe.py" --verify-aota --file "$E2E_WORK/t2d3-trunc.aota" >/dev/null 2>&1 || _v_tr=$?
        if [ "$_v_bm" -ne 0 ] && [ "$_v_tr" -ne 0 ] &&
           python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-aot --bin "$_exec_bin" --aot "$E2E_WORK/t2d3-magic.aota" --expect-fail 1 --timeout 5 >"$E2E_LOG_DIR/t2-d3-m.log" 2>&1 &&
           python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-aot --bin "$_exec_bin" --aot "$E2E_WORK/t2d3-trunc.aota" --expect-fail 1 --timeout 5 >"$E2E_LOG_DIR/t2-d3-t.log" 2>&1 &&
           python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-aot --bin "$_exec_bin" --aot "$E2E_WORK/t2d3-flip.aota" --expect-fail 1 --timeout 5 >"$E2E_LOG_DIR/t2-d3-f.log" 2>&1; then
            _rc=0
        else
            _rc=1
            _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-d3-m.log")
            [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-d3-t.log")
            [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-d3-f.log")
            [ -n "$_hint" ] || _hint="executor or verify-aota accepted a corrupt AOTA archive"
        fi
    else
        _rc=1
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-d3-tamper.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-d3-gen.log")
    fi
else
    _rc=1; _hint="atrium-shader-compile or atrium-gpu-native-executor binary unavailable"
fi
e2e_record "T2-D3" "corrupt AOTA archives (bad_magic, truncate, 1-byte flip) rejected cleanly by live executor" "$_rc" "$_hint"

# CHECK: T2-D4
_rc=0; _hint=""
if [ -n "$_exec_bin" ]; then
    for _case in truncated_header truncated_payload rapid_eof unknown_opcode; do
        if ! python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-hostile --bin "$_exec_bin" --case "$_case" --timeout 3 >"$E2E_LOG_DIR/t2-d4-${_case}.log" 2>&1; then
            _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-d4-${_case}.log")
            break
        fi
    done
else
    _rc=1; _hint="atrium-gpu-native-executor binary unavailable"
fi
e2e_record "T2-D4" "live executor cleanly handles truncated_header, truncated_payload, rapid_eof, unknown_opcode within 3s" "$_rc" "$_hint"

# CHECK: T2-D5
_rc=0; _hint=""
if e2e_require_crate "atrium-gpu-native-executor" 2>"$E2E_LOG_DIR/t2-d5.log" &&
   e2e_require_crate "atrium-gpu-native-proto" 2>>"$E2E_LOG_DIR/t2-d5.log" &&
   python3 - "$E2E_ROOT/atrium-gpu-native-executor/src" "$E2E_ROOT/atrium-gpu-native-proto/src" >"$E2E_LOG_DIR/t2-d5.log" 2>&1 <<'PYEOF' &&
import os
import re
import sys

exec_src, proto_src = sys.argv[1], sys.argv[2]
for d in (exec_src, proto_src):
    if not os.path.isdir(d):
        sys.stderr.write(f"missing source dir: {d}\n")
        sys.exit(1)

def skip_rust_lit(src: str, i: int) -> int:
    n = len(src)
    c = src[i]
    if (c == "r" or (c in ("b", "c") and i + 1 < n and src[i + 1] == "r")) and (
        i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_")
    ):
        r_pos = i if c == "r" else i + 1
        j = r_pos + 1
        while j < n and src[j] == "#":
            j += 1
        if j < n and src[j] == '"':
            hashes = j - (r_pos + 1)
            end_seq = '"' + ("#" * hashes)
            k = src.find(end_seq, j + 1)
            return n if k < 0 else k + len(end_seq)
    if c == '"' or (
        c in ("b", "c")
        and i + 1 < n
        and src[i + 1] == '"'
        and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))
    ):
        j = (i + 1) if c == '"' else (i + 2)
        while j < n:
            if src[j] == "\\" and j + 1 < n:
                j += 2
            elif src[j] == '"':
                return j + 1
            else:
                j += 1
        return n
    q_pos = -1
    if c == "'":
        q_pos = i
    elif (
        c == "b"
        and i + 1 < n
        and src[i + 1] == "'"
        and (i == 0 or not (src[i - 1].isalnum() or src[i - 1] == "_"))
    ):
        q_pos = i + 1
    if q_pos >= 0 and q_pos + 2 < n:
        if src[q_pos + 1] == "\\":
            j = q_pos + 2
            if j < n:
                if src[j] == "x" and j + 3 < n and src[j + 3] == "'":
                    return j + 4
                if src[j] == "u" and j + 1 < n and src[j + 1] == "{":
                    k = src.find("}", j + 2)
                    if k != -1 and k + 1 < n and src[k + 1] == "'":
                        return k + 2
                if j + 1 < n and src[j + 1] == "'":
                    return j + 2
        elif src[q_pos + 1] not in ("'", "\n", "\r") and src[q_pos + 2] == "'":
            return q_pos + 3
    return -1

def strip_rust_comments_and_cfg_tests(src: str) -> str:
    n = len(src)
    out = []
    i = 0
    while i < n:
        c = src[i]
        if c == "/" and i + 1 < n and src[i + 1] == "/":
            i += 2
            while i < n and src[i] != "\n":
                i += 1
            continue
        if c == "/" and i + 1 < n and src[i + 1] == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    if src[i] == "\n":
                        out.append("\n")
                    i += 1
            out.append(" ")
            continue
        lit_end = skip_rust_lit(src, i)
        if lit_end > 0:
            out.append(src[i:lit_end])
            i = lit_end
            continue
        out.append(c)
        i += 1
    clean = "".join(out)

    pat = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
    res = []
    pos = 0
    while True:
        m = pat.search(clean, pos)
        if not m:
            res.append(clean[pos:])
            break
        res.append(clean[pos:m.start()])
        i = m.end()
        while i < len(clean):
            lit_end = skip_rust_lit(clean, i)
            if lit_end > 0:
                i = lit_end
                continue
            ch = clean[i]
            if ch == ";":
                i += 1
                break
            if ch == "{":
                depth = 1
                i += 1
                while i < len(clean) and depth > 0:
                    lit_end = skip_rust_lit(clean, i)
                    if lit_end > 0:
                        i = lit_end
                        continue
                    if clean[i] == "{":
                        depth += 1
                    elif clean[i] == "}":
                        depth -= 1
                    i += 1
                break
            i += 1
        pos = i
    return "".join(res)

wx_bad = re.compile(r"BIND_WRITE\s*\|\s*BIND_EXEC|BIND_EXEC\s*\|\s*BIND_WRITE")
unwrap_bad = re.compile(r"\.(?:unwrap|expect)\s*\(")
found_copy_from_shm = False

for label, base_dir, check_wx in (
    ("executor", exec_src, True),
    ("proto", proto_src, False),
):
    for dp, _dn, fn in os.walk(base_dir):
        for name in sorted(fn):
            if not name.endswith(".rs"):
                continue
            path = os.path.join(dp, name)
            text = open(path, "r", encoding="utf-8").read()
            prod = strip_rust_comments_and_cfg_tests(text)
            if check_wx and wx_bad.search(prod):
                sys.stderr.write(f"forbidden W+X GPU mapping found in {path}\n")
                sys.exit(1)
            if unwrap_bad.search(prod):
                sys.stderr.write(f"forbidden production .unwrap()/.expect() in {path}\n")
                sys.exit(1)
            if label == "proto" and re.search(r"\bpub\s+fn\s+copy_from_shm\b", prod):
                found_copy_from_shm = True

if not found_copy_from_shm:
    sys.stderr.write("missing pub fn copy_from_shm in atrium-gpu-native-proto/src\n")
    sys.exit(1)
sys.exit(0)
PYEOF
   e2e_cargo_test "atrium-gpu-native-proto" "$E2E_LOG_DIR/t2-d5-shm.log" -- copy_from_shm shm_copy shm &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-d5-shm.log" 1; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-d5.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-d5-shm.log")
fi
e2e_record "T2-D5" "executor+proto have 0 BIND_WRITE|BIND_EXEC, 0 production unwrap/expect, and tested copy_from_shm (F10)" "$_rc" "$_hint"

# CHECK: T2-D6
_rc=0; _hint=""
if [ -n "$_exec_bin" ]; then
    if e2e_expect_clean_reject 5 "$E2E_LOG_DIR/t2-d6-gpu.log" "$_exec_bin" --backend gpu --transport stdin &&
       python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-aot --bin "$_exec_bin" --aot "$E2E_WORK/does-not-exist.aota" --expect-fail 1 --timeout 5 >"$E2E_LOG_DIR/t2-d6-aot.log" 2>&1; then
        _rc=0
    else
        _rc=1
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-d6-gpu.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-d6-aot.log")
    fi
else
    _rc=1; _hint="atrium-gpu-native-executor binary unavailable"
fi
e2e_record "T2-D6" "executor --backend gpu without fd 3 and --aot <missing> fail cleanly (never fall back to cpu)" "$_rc" "$_hint"

# ============================================================================
# Area E — Integration, Policy & CLI BVA (F13, F15, F17–F19, F21)
# ============================================================================

# CHECK: T2-E1
_rc=0; _hint=""
_wk_bin=$(e2e_find_bin "ludus-render" "ludus-worker" 2>/dev/null || true)
if [ -z "$_wk_bin" ]; then
    e2e_cargo_build_host "ludus-render" "$E2E_LOG_DIR/t2-e1-build.log" --release --bin ludus-worker || true
    _wk_bin=$(e2e_find_bin "ludus-render" "ludus-worker" 2>/dev/null || true)
fi
if [ -n "$_wk_bin" ]; then
    if e2e_expect_clean_reject 10 "$E2E_LOG_DIR/t2-e1.log" "$_wk_bin" --backend invalid_xyz; then
        _rc=0
    else
        _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-e1.log")
    fi
else
    _rc=1; _hint="ludus-worker binary unavailable"
fi
e2e_record "T2-E1" "ludus-worker --backend invalid_xyz rejects cleanly (1..123, no panic/timeout/signal or silent fallback)" "$_rc" "$_hint"

# CHECK: T2-E2
_rc=0; _hint=""
if [ -f "$E2E_ROOT/ludus-render/src/native.rs" ] &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t2-e2.log" -- --test-threads=1 native &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-e2.log" 1 &&
   python3 - "$E2E_ROOT/ludus-render/src/native.rs" >"$E2E_LOG_DIR/t2-e2-src.log" 2>&1 <<'PYEOF'
import re
import sys

src = open(sys.argv[1], "r", encoding="utf-8").read()

def skip_rust_lit(s: str, i: int) -> int:
    n = len(s)
    c = s[i]
    if (c == "r" or (c in ("b", "c") and i + 1 < n and s[i + 1] == "r")) and (
        i == 0 or not (s[i - 1].isalnum() or s[i - 1] == "_")
    ):
        r_pos = i if c == "r" else i + 1
        j = r_pos + 1
        while j < n and s[j] == "#":
            j += 1
        if j < n and s[j] == '"':
            hashes = j - (r_pos + 1)
            end_seq = '"' + ("#" * hashes)
            k = s.find(end_seq, j + 1)
            return n if k < 0 else k + len(end_seq)
    if c == '"' or (
        c in ("b", "c")
        and i + 1 < n
        and s[i + 1] == '"'
        and (i == 0 or not (s[i - 1].isalnum() or s[i - 1] == "_"))
    ):
        j = (i + 1) if c == '"' else (i + 2)
        while j < n:
            if s[j] == "\\" and j + 1 < n:
                j += 2
            elif s[j] == '"':
                return j + 1
            else:
                j += 1
        return n
    q_pos = -1
    if c == "'":
        q_pos = i
    elif (
        c == "b"
        and i + 1 < n
        and s[i + 1] == "'"
        and (i == 0 or not (s[i - 1].isalnum() or s[i - 1] == "_"))
    ):
        q_pos = i + 1
    if q_pos >= 0 and q_pos + 2 < n:
        if s[q_pos + 1] == "\\":
            j = q_pos + 2
            if j < n:
                if s[j] == "x" and j + 3 < n and s[j + 3] == "'":
                    return j + 4
                if s[j] == "u" and j + 1 < n and s[j + 1] == "{":
                    k = s.find("}", j + 2)
                    if k != -1 and k + 1 < n and s[k + 1] == "'":
                        return k + 2
                if j + 1 < n and s[j + 1] == "'":
                    return j + 2
        elif s[q_pos + 1] not in ("'", "\n", "\r") and s[q_pos + 2] == "'":
            return q_pos + 3
    return -1

# Strip comments and #[cfg(test)] items using literal-aware scanning.
out = []
i, n = 0, len(src)
while i < n:
    c = src[i]
    if c == "/" and i + 1 < n and src[i + 1] == "/":
        i += 2
        while i < n and src[i] != "\n":
            i += 1
        continue
    if c == "/" and i + 1 < n and src[i + 1] == "*":
        d = 1; i += 2
        while i < n and d > 0:
            if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                d += 1; i += 2
            elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                d -= 1; i += 2
            else:
                if src[i] == "\n":
                    out.append("\n")
                i += 1
        out.append(" ")
        continue
    lit_end = skip_rust_lit(src, i)
    if lit_end > 0:
        out.append(src[i:lit_end]); i = lit_end
        continue
    out.append(c); i += 1
clean = "".join(out)

pat = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
res, pos = [], 0
while True:
    m = pat.search(clean, pos)
    if not m:
        res.append(clean[pos:]); break
    res.append(clean[pos:m.start()])
    i = m.end()
    while i < len(clean):
        lit_end = skip_rust_lit(clean, i)
        if lit_end > 0:
            i = lit_end
            continue
        if clean[i] == ";":
            i += 1; break
        if clean[i] == "{":
            d = 1; i += 1
            while i < len(clean) and d > 0:
                lit_end = skip_rust_lit(clean, i)
                if lit_end > 0:
                    i = lit_end
                    continue
                if clean[i] == "{": d += 1
                elif clean[i] == "}": d -= 1
                i += 1
            break
        i += 1
    pos = i
prod = "".join(res)

if re.search(r"\.(?:unwrap|expect)\s*\(", prod):
    sys.stderr.write("ludus-render/src/native.rs contains production .unwrap()/.expect()\n")
    sys.exit(1)
if not re.search(r"\b(?:Result|Err|Error)\b", prod):
    sys.stderr.write("ludus-render/src/native.rs missing Result/Err/Error propagation\n")
    sys.exit(1)
sys.exit(0)
PYEOF
then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-e2-src.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-e2.log")
    [ -f "$E2E_ROOT/ludus-render/src/native.rs" ] || _hint="missing ludus-render/src/native.rs"
fi
e2e_record "T2-E2" "NativeDevice tests pass & production native.rs handles executor EOF/disconnect via Result with 0 unwrap/expect" "$_rc" "$_hint"

# CHECK: T2-E3
_rc=0; _hint=""
mkdir -p "$E2E_WORK/t2e3_crate" "$E2E_WORK/t2e3_cache/atrium"
cat >"$E2E_WORK/t2e3_crate/Cargo.lock" <<'EOF'
version = 3

[[package]]
name = "gpl-fixture"
version = "0.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
EOF
printf '{"gpl-fixture 0.1.0": "GPL-3.0-only"}\n' >"$E2E_WORK/t2e3_cache/atrium/licences.json"
_lic_rc=0
XDG_CACHE_HOME="$E2E_WORK/t2e3_cache" python3 "$E2E_ROOT/scripts/licence-audit.py" --offline "$E2E_WORK/t2e3_crate" >"$E2E_LOG_DIR/t2-e3.log" 2>&1 || _lic_rc=$?
if [ "$_lic_rc" -eq 1 ] && grep -q 'FAIL gpl-fixture 0.1.0: GPL-3.0-only' "$E2E_LOG_DIR/t2-e3.log"; then
    _rc=0
else
    _rc=1; _hint="expected rc=1 + GPL-3.0-only FAIL, got rc=$_lic_rc"
fi
e2e_record "T2-E3" "hermetic offline licence-audit.py rejects synthetic GPL-3.0-only crate with exit 1" "$_rc" "$_hint"

# CHECK: T2-E4
_rc=0; _hint=""
if e2e_cargo_test "portcullis/portcullis-toml" "$E2E_LOG_DIR/t2-e4.log" -- shader_compiler shader_compile compiler_profile &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-e4.log" 1 &&
   grep -q 'shader-compiler' "$E2E_ROOT/portcullis/portcullis-toml/src/schema.rs" &&
   grep -q 'shader-compiler' "$E2E_ROOT/portcullis/portcullis-toml/src/validate.rs"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-e4.log")
    [ -n "$_hint" ] || _hint="shader-compiler validation tests or schema+validate wiring missing"
fi
e2e_record "T2-E4" "portcullis-toml shader-compiler policy validation tests pass and schema+validate enforce profile" "$_rc" "$_hint"

# CHECK: T2-E5
_rc=0; _hint=""
if [ -n "$_comp_bin" ] && [ -n "$_exec_bin" ]; then
    if e2e_expect_clean_reject 5 "$E2E_LOG_DIR/t2-e5-c.log" "$_comp_bin" --unknown-flag &&
       e2e_expect_clean_reject 5 "$E2E_LOG_DIR/t2-e5-e.log" "$_exec_bin" --unknown-flag; then
        _rc=0
    else
        _rc=1
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-e5-c.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-e5-e.log")
    fi
else
    _rc=1; _hint="atrium-shader-compile or atrium-gpu-native-executor binary unavailable"
fi
e2e_record "T2-E5" "atrium-shader-compile and atrium-gpu-native-executor reject --unknown-flag cleanly (1..123, 0 panics)" "$_rc" "$_hint"

# CHECK: T2-E6
_rc=0; _hint=""
if [ -f "$E2E_ROOT/aqueduct-gpu-host/src/broker.rs" ] &&
   python3 - "$E2E_ROOT/aqueduct-gpu-host/src/broker.rs" "$E2E_ROOT/aqueduct-gpu-host/tests/broker.rs" >"$E2E_LOG_DIR/t2-e6-src.log" 2>&1 <<'PYEOF' &&
import os
import re
import sys

broker_rs, broker_test = sys.argv[1], sys.argv[2]
raw = open(broker_rs, "r", encoding="utf-8").read()
# Strip // and /* */ comments.
out, i, n = [], 0, len(raw)
while i < n:
    c = raw[i]
    if c == "/" and i + 1 < n and raw[i + 1] == "/":
        i += 2
        while i < n and raw[i] != "\n":
            i += 1
        continue
    if c == "/" and i + 1 < n and raw[i + 1] == "*":
        d = 1; i += 2
        while i < n and d > 0:
            if raw[i] == "/" and i + 1 < n and raw[i + 1] == "*":
                d += 1; i += 2
            elif raw[i] == "*" and i + 1 < n and raw[i + 1] == "/":
                d -= 1; i += 2
            else:
                if raw[i] == "\n":
                    out.append("\n")
                i += 1
        out.append(" ")
        continue
    out.append(c); i += 1
clean = "".join(out)

for sym in ("org.atrium.aqueduct.gpu-native", "ISOLATING_FEATURES", "PROVEN_GPUS", "Came::Door"):
    if sym not in clean:
        sys.stderr.write(f"broker.rs missing required symbol: {sym}\n")
        sys.exit(1)

# Verify gpu-native is never dispatched on an unguarded Came::Shared arm.
if re.search(r"Came::Shared\s*=>[^}]*(?:gpu-native|NATIVE_DEVICE_WORKER_APP)", clean, re.DOTALL):
    sys.stderr.write("broker.rs appears to route gpu-native through Came::Shared bypass\n")
    sys.exit(1)

# Verify at least one test in broker.rs or tests/broker.rs covers gpu-native.
test_corpus = ""
if "#[cfg(test)]" in raw:
    test_corpus += raw.split("#[cfg(test)]", 1)[1]
if os.path.isfile(broker_test):
    test_corpus += "\n" + open(broker_test, "r", encoding="utf-8").read()
if not re.search(r"gpu-native|gpu_native|NATIVE_DEVICE_WORKER_APP", test_corpus):
    sys.stderr.write("broker tests do not reference gpu-native / NATIVE_DEVICE_WORKER_APP\n")
    sys.exit(1)
sys.exit(0)
PYEOF
   e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t2-e6-lib.log" --lib -- broker &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-e6-lib.log" 12 &&
   e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t2-e6.log" --test broker &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-e6.log" 1; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-e6-src.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-e6-lib.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-e6.log")
fi
e2e_record "T2-E6" "broker enforces identical ISOLATING_FEATURES (0xe0), PROVEN_GPUS, and Came::Door gates on gpu-native" "$_rc" "$_hint"

# ============================================================================
# Area F — Negative Scope Boundaries & Gotchas (F22–F26, Rules)
# ============================================================================

# CHECK: T2-F1
_rc=0; _hint=""
if [ -z "$_wk_bin" ]; then
    e2e_cargo_build_host "ludus-render" "$E2E_LOG_DIR/t2-f1-build.log" --release --bin ludus-worker || true
    _wk_bin=$(e2e_find_bin "ludus-render" "ludus-worker" 2>/dev/null || true)
fi
if [ -f "$E2E_ROOT/ludus-render/src/vulkan.rs" ] &&
   [ -n "$_wk_bin" ] &&
   e2e_require_lavapipe &&
   e2e_probe_ludus_worker_backend "$_wk_bin" "$E2E_ROOT/ludus-render/shaders" "$E2E_VK_ICD" "default" "$E2E_LOG_DIR/t2-f1-live.log" &&
   python3 - "$E2E_ROOT/ludus-render/src/bin/ludus-worker.rs" >"$E2E_LOG_DIR/t2-f1.log" 2>&1 <<'PYEOF'
import re
import sys

raw = open(sys.argv[1], "r", encoding="utf-8").read()

def skip_rust_lit(s: str, i: int) -> int:
    n = len(s)
    c = s[i]
    if (c == "r" or (c in ("b", "c") and i + 1 < n and s[i + 1] == "r")) and (
        i == 0 or not (s[i - 1].isalnum() or s[i - 1] == "_")
    ):
        r_pos = i if c == "r" else i + 1
        j = r_pos + 1
        while j < n and s[j] == "#":
            j += 1
        if j < n and s[j] == '"':
            hashes = j - (r_pos + 1)
            end_seq = '"' + ("#" * hashes)
            k = s.find(end_seq, j + 1)
            return n if k < 0 else k + len(end_seq)
    if c == '"' or (
        c in ("b", "c")
        and i + 1 < n
        and s[i + 1] == '"'
        and (i == 0 or not (s[i - 1].isalnum() or s[i - 1] == "_"))
    ):
        j = (i + 1) if c == '"' else (i + 2)
        while j < n:
            if s[j] == "\\" and j + 1 < n:
                j += 2
            elif s[j] == '"':
                return j + 1
            else:
                j += 1
        return n
    q_pos = -1
    if c == "'":
        q_pos = i
    elif (
        c == "b"
        and i + 1 < n
        and s[i + 1] == "'"
        and (i == 0 or not (s[i - 1].isalnum() or s[i - 1] == "_"))
    ):
        q_pos = i + 1
    if q_pos >= 0 and q_pos + 2 < n:
        if s[q_pos + 1] == "\\":
            j = q_pos + 2
            if j < n:
                if s[j] == "x" and j + 3 < n and s[j + 3] == "'":
                    return j + 4
                if s[j] == "u" and j + 1 < n and s[j + 1] == "{":
                    k = s.find("}", j + 2)
                    if k != -1 and k + 1 < n and s[k + 1] == "'":
                        return k + 2
                if j + 1 < n and s[j + 1] == "'":
                    return j + 2
        elif s[q_pos + 1] not in ("'", "\n", "\r") and s[q_pos + 2] == "'":
            return q_pos + 3
    return -1

# Strip // and /* */ comments while preserving strings, then strip #[cfg(test)] items.
out, i, n = [], 0, len(raw)
while i < n:
    c = raw[i]
    if c == "/" and i + 1 < n and raw[i + 1] == "/":
        i += 2
        while i < n and raw[i] != "\n":
            i += 1
        continue
    if c == "/" and i + 1 < n and raw[i + 1] == "*":
        d = 1; i += 2
        while i < n and d > 0:
            if raw[i] == "/" and i + 1 < n and raw[i + 1] == "*":
                d += 1; i += 2
            elif raw[i] == "*" and i + 1 < n and raw[i + 1] == "/":
                d -= 1; i += 2
            else:
                if raw[i] == "\n":
                    out.append("\n")
                i += 1
        out.append(" ")
        continue
    lit_end = skip_rust_lit(raw, i)
    if lit_end > 0:
        out.append(raw[i:lit_end]); i = lit_end
        continue
    out.append(c); i += 1
clean_no_comments = "".join(out)

pat = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")
res, pos = [], 0
while True:
    m = pat.search(clean_no_comments, pos)
    if not m:
        res.append(clean_no_comments[pos:]); break
    res.append(clean_no_comments[pos:m.start()])
    i = m.end()
    while i < len(clean_no_comments):
        lit_end = skip_rust_lit(clean_no_comments, i)
        if lit_end > 0:
            i = lit_end
            continue
        if clean_no_comments[i] == ";":
            i += 1; break
        if clean_no_comments[i] == "{":
            d = 1; i += 1
            while i < len(clean_no_comments) and d > 0:
                lit_end = skip_rust_lit(clean_no_comments, i)
                if lit_end > 0:
                    i = lit_end
                    continue
                if clean_no_comments[i] == "{": d += 1
                elif clean_no_comments[i] == "}": d -= 1
                i += 1
            break
        i += 1
    pos = i
clean_src = "".join(res)

bad_patterns = [
    r"let\s+(?:mut\s+)?\w*backend\w*[^=;]*=\s*(?:[A-Za-z0-9_:]*::)?Native\b",
    r"let\s+(?:mut\s+)?\w*backend\w*[^=;]*=\s*\"native\"",
    r"#\s*\[\s*default\s*\]\s*Native\b",
    r"impl\s+Default\s+for\s+[^{]*Backend[^{]*\{[^}]*::Native\b",
    r"unwrap_or(?:_else)?\s*\([^)]*(?:::Native\b|\"native\")",
    r"(?:const|static)\s+\w*DEFAULT\w*BACKEND\w*[^=;]*=\s*(?:\"native\"|[A-Za-z0-9_:]*::Native\b)",
]
for pat in bad_patterns:
    if re.search(pat, clean_src, re.DOTALL):
        sys.stderr.write(f"default backend appears flipped to Native ({pat})\n")
        sys.exit(1)
if "vulkan" not in clean_src.lower():
    sys.stderr.write("vulkan backend missing from ludus-worker.rs\n")
    sys.exit(1)
sys.exit(0)
PYEOF
then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-f1-live.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-f1.log")
    [ -n "$_wk_bin" ] || _hint="ludus-worker binary unavailable"
fi
e2e_record "T2-F1" "scope boundary F24: live default ludus-worker boots Lavapipe/Vulkan & static guard confirms NOT flipped to native" "$_rc" "$_hint"

# CHECK: T2-F2
_rc=0; _hint=""
_abi_diff=""
if ! git -C "$E2E_ROOT" rev-parse --verify --quiet "bc20457^{commit}" >/dev/null 2>&1; then
    _rc=1; _hint="base commit bc20457 not found in repo history (shallow clone?); refusing vacuous ABI v2 diff"
else
    for _p in atrium-gpu-rs/src/abi.rs atrium-gpu-amd atrium-kmod/atrium_gpu.h include/atrium/gpu_abi_v2.h; do
        if [ -e "$E2E_ROOT/$_p" ] || git -C "$E2E_ROOT" ls-files --error-unmatch "$_p" >/dev/null 2>&1; then
            _d=$(git -C "$E2E_ROOT" diff --name-only bc20457 -- "$_p") || { _rc=1; _hint="git diff failed for $_p"; break; }
            [ -z "$_d" ] || _abi_diff="$_abi_diff $_d"
            _u=$(git -C "$E2E_ROOT" ls-files --others --exclude-standard -- "$_p") || { _rc=1; _hint="git ls-files failed for $_p"; break; }
            [ -z "$_u" ] || _abi_diff="$_abi_diff $_u"
        fi
    done
    if [ "$_rc" -eq 0 ] && { [ -e "$E2E_ROOT/freebsd-src" ] || git -C "$E2E_ROOT" ls-files --error-unmatch freebsd-src >/dev/null 2>&1; }; then
        _d=$(git -C "$E2E_ROOT" diff --name-only bc20457 -- freebsd-src) || { _rc=1; _hint="git diff failed for freebsd-src"; }
        [ -z "$_d" ] || _abi_diff="$_abi_diff $_d"
        _u=$(git -C "$E2E_ROOT" ls-files --others --exclude-standard -- freebsd-src) || { _rc=1; _hint="git ls-files failed for freebsd-src"; }
        [ -z "$_u" ] || _abi_diff="$_abi_diff $_u"
    fi
    _v3_hits=$(find "$E2E_ROOT" -maxdepth 4 -name '*atrium-gpu-abi-v3*' ! -path '*/.git/*' ! -path '*/.agents/*' | wc -l | tr -d ' ')
    if [ "$_rc" -eq 0 ]; then
        if [ -z "$_abi_diff" ] && [ "$_v3_hits" -eq 0 ]; then
            _rc=0
        else
            _rc=1; _hint="ABI v2 diff/untracked=[$_abi_diff] abi_v3_files=$_v3_hits"
        fi
    fi
fi
e2e_record "T2-F2" "scope boundary F26: kernel GPU ABI v2 (incl. atrium_gpu.h & untracked files) untouched since bc20457" "$_rc" "$_hint"

# CHECK: T2-F3
_rc=0; _hint=""
_vis_hits=$(find "$E2E_ROOT/ludus-render" -maxdepth 4 \( -name '*vis_opaque*' -o -name '*vis_cutout*' -o -name '*visbuf*' -o -name '*visibility_buf*' -o -name '*tile_classify*' \) 2>/dev/null | wc -l | tr -d ' ')
if [ "$_vis_hits" -eq 0 ] &&
   python3 - "$E2E_ROOT/atrium-rdna4-cmd/src/graphics.rs" >"$E2E_LOG_DIR/t2-f3-body.log" 2>&1 <<'PYEOF' &&
import re
import sys

raw = open(sys.argv[1], "r", encoding="utf-8").read()

def skip_rust_lit(s: str, i: int) -> int:
    n = len(s)
    c = s[i]
    if (c == "r" or (c in ("b", "c") and i + 1 < n and s[i + 1] == "r")) and (
        i == 0 or not (s[i - 1].isalnum() or s[i - 1] == "_")
    ):
        r_pos = i if c == "r" else i + 1
        j = r_pos + 1
        while j < n and s[j] == "#":
            j += 1
        if j < n and s[j] == '"':
            hashes = j - (r_pos + 1)
            end_seq = '"' + ("#" * hashes)
            k = s.find(end_seq, j + 1)
            return n if k < 0 else k + len(end_seq)
    if c == '"' or (
        c in ("b", "c")
        and i + 1 < n
        and s[i + 1] == '"'
        and (i == 0 or not (s[i - 1].isalnum() or s[i - 1] == "_"))
    ):
        j = (i + 1) if c == '"' else (i + 2)
        while j < n:
            if s[j] == "\\" and j + 1 < n:
                j += 2
            elif s[j] == '"':
                return j + 1
            else:
                j += 1
        return n
    q_pos = -1
    if c == "'":
        q_pos = i
    elif (
        c == "b"
        and i + 1 < n
        and s[i + 1] == "'"
        and (i == 0 or not (s[i - 1].isalnum() or s[i - 1] == "_"))
    ):
        q_pos = i + 1
    if q_pos >= 0 and q_pos + 2 < n:
        if s[q_pos + 1] == "\\":
            j = q_pos + 2
            if j < n:
                if s[j] == "x" and j + 3 < n and s[j + 3] == "'":
                    return j + 4
                if s[j] == "u" and j + 1 < n and s[j + 1] == "{":
                    k = s.find("}", j + 2)
                    if k != -1 and k + 1 < n and s[k + 1] == "'":
                        return k + 2
                if j + 1 < n and s[j + 1] == "'":
                    return j + 2
        elif s[q_pos + 1] not in ("'", "\n", "\r") and s[q_pos + 2] == "'":
            return q_pos + 3
    return -1

# Strip // and /* */ comments AND blank string/char/byte literal contents (preserving newlines)
# so string literals like "self.gfx10_refuse(" or "}" cannot bypass the body check.
out, i, n = [], 0, len(raw)
while i < n:
    c = raw[i]
    if c == "/" and i + 1 < n and raw[i + 1] == "/":
        i += 2
        while i < n and raw[i] != "\n":
            i += 1
        continue
    if c == "/" and i + 1 < n and raw[i + 1] == "*":
        d = 1; i += 2
        while i < n and d > 0:
            if raw[i] == "/" and i + 1 < n and raw[i + 1] == "*":
                d += 1; i += 2
            elif raw[i] == "*" and i + 1 < n and raw[i + 1] == "/":
                d -= 1; i += 2
            else:
                if raw[i] == "\n":
                    out.append("\n")
                i += 1
        out.append(" ")
        continue
    lit_end = skip_rust_lit(raw, i)
    if lit_end > 0:
        for ch in raw[i:lit_end]:
            out.append("\n" if ch == "\n" else " ")
        i = lit_end
        continue
    out.append(c); i += 1
clean = "".join(out)

m = re.search(r"\bpub\s+fn\s+draw_indexed_indirect\s*\(", clean)
if not m:
    sys.exit("missing pub fn draw_indexed_indirect in atrium-rdna4-cmd/src/graphics.rs")
i = clean.find("{", m.end())
if i < 0:
    sys.exit("malformed draw_indexed_indirect body")
depth, j = 1, i + 1
while j < len(clean) and depth > 0:
    if clean[j] == "{":
        depth += 1
    elif clean[j] == "}":
        depth -= 1
    j += 1
body = clean[i:j]
if "self.gfx10_refuse(" not in body:
    sys.exit("draw_indexed_indirect no longer calls self.gfx10_refuse(")
sys.exit(0)
PYEOF
   e2e_cargo_test "atrium-rdna4-cmd" "$E2E_LOG_DIR/t2-f3.log" -- gfx10_refuses_what_it_cannot_draw_yet &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t2-f3.log" 1; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-f3-body.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-f3.log")
    [ "$_vis_hits" -eq 0 ] || _hint="Step 1.4 visibility buffer files found prematurely ($_vis_hits)"
fi
e2e_record "T2-F3" "scope boundary F25: Step 1.4 visibility buffer NOT started & draw_indexed_indirect calls self.gfx10_refuse(" "$_rc" "$_hint"

# CHECK: T2-F4
_rc=0; _hint=""
_s2_found=""
for _d in atrium-gpu-fe gpu-brokerd atrium-compute docs/spec/gpu-brokerd.md docs/spec/atrium-gpu-abi-v3.md docs/spec/atrium-compute.md docs/spec/gpu-multi-offload.md; do
    if [ -e "$E2E_ROOT/$_d" ]; then
        _s2_found="$_s2_found $_d"
    fi
done
if [ -z "$_s2_found" ]; then
    _rc=0
else
    _rc=1; _hint="premature Stage 2/3 artifacts exist:$_s2_found"
fi
e2e_record "T2-F4" "scope boundary F26: zero Stage 2/3 crates or specs (atrium-gpu-fe, gpu-brokerd, atrium-compute) exist" "$_rc" "$_hint"

# CHECK: T2-F5
_rc=0; _hint=""
_ov="$E2E_ROOT/scripts/ludus-stage1-overdraw-check.sh"
_ng="$E2E_ROOT/scripts/ludus-stage1-native-gate.sh"
if [ -f "$_ov" ] && [ -f "$_ng" ]; then
    _ov_ok=0
    if e2e_expect_clean_reject 30 "$E2E_LOG_DIR/t2-f5-ov.log" env VK_ICD_FILENAMES="/nonexistent/atrium-missing-icd.json" sh "$_ov" &&
       ! grep -qiE 'unknown (option|flag)|unrecognized|unexpected argument|usage:' "$E2E_LOG_DIR/t2-f5-ov.log" &&
       grep -qiE 'FAIL|ICD|Vulkan|adapter|device|missing|failed' "$E2E_LOG_DIR/t2-f5-ov.log"; then
        _ov_ok=1
    fi
    _ng_rc=0
    e2e_run_native_gate_host "$_ng" 30 "$E2E_LOG_DIR/t2-f5-ng.log" "/nonexistent/atrium-missing-icd.json" || _ng_rc=$?
    _ng_ok=0
    if [ "$_ng_rc" -ge 1 ] && [ "$_ng_rc" -le 123 ] && [ "$_ng_rc" -ne 2 ] &&
       ! grep -Eq 'panicked at|RUST_BACKTRACE|fatal runtime error|memory allocation of [0-9]+ bytes failed|stack overflow|Segmentation fault|Bus error|Aborted \(core dumped\)' "$E2E_LOG_DIR/t2-f5-ng.log" &&
       ! grep -qiE 'unknown (option|flag)|unrecognized|unexpected argument|usage:' "$E2E_LOG_DIR/t2-f5-ng.log" &&
       grep -qiE 'FAIL|ICD|Vulkan|adapter|device|missing|failed' "$E2E_LOG_DIR/t2-f5-ng.log"; then
        _ng_ok=1
    fi
    if [ "$_ov_ok" -eq 1 ] && [ "$_ng_ok" -eq 1 ]; then
        _rc=0
    else
        _rc=1; _hint="gate scripts did not fail cleanly on missing ICD (ov_ok=$_ov_ok ng_ok=$_ng_ok ng_rc=$_ng_rc)"
    fi
else
    _rc=1; _hint="missing scripts/ludus-stage1-overdraw-check.sh or scripts/ludus-stage1-native-gate.sh"
fi
e2e_record "T2-F5" "scope boundary F22–F24: Stage 1 gate scripts fail cleanly with ICD/Vulkan diagnostic (not rc=2/timeout/signal)" "$_rc" "$_hint"

# CHECK: T2-F6
_rc=0; _hint=""
if python3 - "$E2E_ROOT" >"$E2E_LOG_DIR/t2-f6.log" 2>&1 <<'PYEOF'
import os
import re
import subprocess
import sys

root = sys.argv[1]
p1 = subprocess.run(["git", "-C", root, "diff", "--name-only", "bc20457"], capture_output=True, text=True)
p2 = subprocess.run(["git", "-C", root, "ls-files", "--others", "--exclude-standard"], capture_output=True, text=True)
files = set(p1.stdout.splitlines()) | set(p2.stdout.splitlines())

code_exts = (".rs", ".c", ".h", ".toml", ".sh", ".py", ".glsl", ".vert", ".frag", ".comp", ".mk")
kfd_tok = "/dev/" + "kfd"
bad_tokens = ["linux" + "kpi", "lib" + "drm", "cuda_" + "runtime", "rocm_" + "smi", kfd_tok]
kfd_guard_re = re.compile(
    r'(?:starts_with|contains|ends_with)\s*\(\s*"' + re.escape(kfd_tok) + r'(?:[^"]*)?"\s*\)|'
    r'(?:==|!=)\s*"' + re.escape(kfd_tok) + r'(?:[^"]*)?"'
)
kfd_open_re = re.compile(
    r'\b(?:open|openat|open_raw|file::open|openoptions|fs::(?:read|write)|fopen|ioctl|import|use|include|dlopen|mod)\b'
)
violations = []
for rel in sorted(files):
    if not rel or rel.startswith(".agents/") or rel.startswith("scripts/stage1-e2e/"):
        continue
    base = os.path.basename(rel)
    if base != "Makefile" and not rel.endswith(code_exts):
        continue
    full = os.path.join(root, rel)
    if not os.path.isfile(full):
        continue
    try:
        lines = open(full, "r", encoding="utf-8", errors="ignore").read().splitlines()
    except OSError:
        continue
    for idx, line in enumerate(lines, 1):
        stripped = line.lstrip()
        if stripped.startswith(("//", "#", "/*", "*")):
            continue
        low = stripped.lower()
        for tok in bad_tokens:
            if tok in low:
                if tok == kfd_tok and kfd_guard_re.search(low) and not kfd_open_re.search(low):
                    continue
                violations.append(f"{rel}:{idx}:{tok}")
if violations:
    sys.stderr.write("forbidden non-Atrium shim references: " + ", ".join(violations[:10]) + "\n")
    sys.exit(1)
sys.exit(0)
PYEOF
then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t2-f6.log")
fi
e2e_record "T2-F6" "generic-to-Atrium hygiene: 0 forbidden non-Atrium kernel/runtime shims in Stage 1 code/manifests/scripts" "$_rc" "$_hint"

# CHECK: T2-F7
_rc=0; _hint=""
_sp_out=$(cd "$E2E_ROOT" && grep -c "$E2E_SCENE_PROBE_PAT" scripts/ludus*.sh scripts/cloud-vm.sh | grep -v ':0$' | tr '\n' ' ')
_bo=$(sed -n 's/^\[ "${PROBE:-\([01]\)}" = 1 \] || exit 0$/\1/p' "$E2E_ROOT/ludus-render/shaders/build.sh" | sed 's/0/off/; s/1/on/')
_got="${_sp_out}build:${_bo}"
if [ "$_got" = "scripts/ludus-jail-gate.sh:1 build:off" ]; then
    _rc=0
else
    _rc=1; _hint="expected [scripts/ludus-jail-gate.sh:1 build:off] got [$_got]"
fi
e2e_record "T2-F7" "Gotcha #1 invariant: only scripts/ludus-jail-gate.sh matches scene-probe redirect & build.sh is build:off" "$_rc" "$_hint"

# CHECK: T2-F8
_rc=0; _hint=""
_tracked_agents=$(git -C "$E2E_ROOT" ls-files .agents | wc -l | tr -d ' ')
if [ "$_tracked_agents" -eq 0 ]; then
    _rc=0
else
    _rc=1; _hint="found $_tracked_agents tracked files under .agents/"
fi
e2e_record "T2-F8" "metadata rule: zero .agents/ files tracked in git" "$_rc" "$_hint"

ended=1
gate_end
