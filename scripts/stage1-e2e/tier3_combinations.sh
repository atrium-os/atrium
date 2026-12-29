#!/bin/sh
# Atrium Stage 1 E2E — Tier 3: Cross-Feature Pairwise Combinations
# 14 opaque-box pairwise integration checks (T3-01..T3-14).

set -eu

E2E_DIR=$(cd "$(dirname "$0")" && pwd)
E2E_ROOT=$(cd "$E2E_DIR/../.." && pwd)

. "$E2E_ROOT/scripts/lib/gate.sh"
. "$E2E_DIR/lib/common.sh"

e2e_setup_tier_trap
gate_begin stage1-e2e-tier3 14

# Helper to ensure host binaries are built when their crates exist.
ensure_host_bins() {
    _comp_bin=$(e2e_find_bin "atrium-shader-compile" "atrium-shader-compile" 2>/dev/null || true)
    if [ -z "$_comp_bin" ] && e2e_require_crate "atrium-shader-compile" 2>/dev/null; then
        e2e_cargo_build_host "atrium-shader-compile" "$E2E_LOG_DIR/t3-build-comp.log" --release || true
        _comp_bin=$(e2e_find_bin "atrium-shader-compile" "atrium-shader-compile" 2>/dev/null || true)
    fi
    _exec_bin=$(e2e_find_bin "atrium-gpu-native-executor" "atrium-gpu-native-executor" 2>/dev/null || true)
    if [ -z "$_exec_bin" ] && e2e_require_crate "atrium-gpu-native-executor" 2>/dev/null; then
        e2e_cargo_build_host "atrium-gpu-native-executor" "$E2E_LOG_DIR/t3-build-exec.log" --release || true
        _exec_bin=$(e2e_find_bin "atrium-gpu-native-executor" "atrium-gpu-native-executor" 2>/dev/null || true)
    fi
}
ensure_host_bins

# CHECK: T3-01
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t3-01-pre.log" -- --test-threads=1 prepass depth_prepass &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-01-pre.log" 1 &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t3-01-ts.log" -- --test-threads=1 timestamp gpu_parts &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-01-ts.log" 1; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-01-pre.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-01-ts.log")
fi
e2e_record "T3-01" "Depth Pre-Pass (F3) x GPU Timestamps (F2, F4) pass together under Lavapipe" "$_rc" "$_hint"

# CHECK: T3-02
_rc=0; _hint=""
_aota_1036="$E2E_WORK/t3-gfx1036.aota"
if [ -n "$_comp_bin" ] && [ -n "$_exec_bin" ] &&
   e2e_timeout 120 sh "$E2E_ROOT/ludus-render/shaders/build.sh" >"$E2E_LOG_DIR/t3-02-spv.log" 2>&1 &&
   e2e_timeout 180 "$_comp_bin" --aot-ludus --shaders "$E2E_ROOT/ludus-render/shaders" --out "$_aota_1036" --target gfx1036 >"$E2E_LOG_DIR/t3-02-aot.log" 2>&1 &&
   python3 "$E2E_DIR/lib/wire_probe.py" --verify-aota --file "$_aota_1036" >"$E2E_LOG_DIR/t3-02-ver.log" 2>&1 &&
   python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-aot --bin "$_exec_bin" --aot "$_aota_1036" --expect-fail 0 --timeout 5 >"$E2E_LOG_DIR/t3-02-load.log" 2>&1 &&
   [ -f "$E2E_ROOT/ludus-render/src/native.rs" ] &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t3-02-nat.log" -- --test-threads=1 native &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-02-nat.log" 1; then
    _rc=0
else
    _rc=1
    if [ -z "$_comp_bin" ] || [ -z "$_exec_bin" ]; then
        _hint="atrium-shader-compile or atrium-gpu-native-executor binary unavailable"
    else
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-02-nat.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-02-load.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-02-ver.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-02-aot.log")
    fi
fi
e2e_record "T3-02" "AOT Archive (F14) x Native Executor CPU Backend (F16) x NativeDevice (F17) end-to-end" "$_rc" "$_hint"

# CHECK: T3-03
_rc=0; _hint=""
_t303_files=0
_t303_stage_ref=0
: >"$E2E_LOG_DIR/t3-03-nat.log"
if [ -n "$_comp_bin" ] && [ -n "$_exec_bin" ] && [ -f "$E2E_ROOT/ludus-render/src/native.rs" ]; then
    for _tf in "$E2E_ROOT/ludus-render/tests"/native_*.rs; do
        if [ -f "$_tf" ]; then
            _t303_files=$((_t303_files + 1))
            if grep -qiE 'toon|stage_asset|STAGE_ASSET|shader-compile|custom_stage|custom_shader' "$_tf"; then
                _t303_stage_ref=1
            fi
            _stem=$(basename "$_tf" .rs)
            if ! e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t3-03-${_stem}.log" --test "$_stem" -- --test-threads=1; then
                [ -f "$E2E_LOG_DIR/t3-03-${_stem}.log" ] && cat "$E2E_LOG_DIR/t3-03-${_stem}.log" >>"$E2E_LOG_DIR/t3-03-nat.log"
                _rc=1
            else
                [ -f "$E2E_LOG_DIR/t3-03-${_stem}.log" ] && cat "$E2E_LOG_DIR/t3-03-${_stem}.log" >>"$E2E_LOG_DIR/t3-03-nat.log"
            fi
        fi
    done
    if [ "$_t303_files" -gt 0 ] && [ "$_rc" -eq 0 ] &&
       [ "$_t303_stage_ref" -eq 1 ] &&
       e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-03-nat.log" 1 &&
       grep -q 'atrium-shader-compile' "$E2E_ROOT/ludus-render/src/native.rs" &&
       grep -qE -- '--stdio|STAGE_ASSET' "$E2E_ROOT/ludus-render/src/native.rs"; then
        _rc=0
    else
        _rc=1
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-03-nat.log")
        [ "$_t303_files" -gt 0 ] || _hint="no ludus-render/tests/native_*.rs integration tests found"
        [ "$_t303_stage_ref" -eq 1 ] || _hint="native_*.rs tests do not cover custom STAGE_ASSET/toon compiler path"
        [ -n "$_hint" ] || _hint="native.rs missing atrium-shader-compile/--stdio/STAGE_ASSET routing"
    fi
else
    _rc=1; _hint="missing compiler/executor binary or ludus-render/src/native.rs"
fi
e2e_record "T3-03" "AOT System Shaders (F14) x Custom STAGE_ASSET Compiler Jail (F13) x Native Executor (F15–F17)" "$_rc" "$_hint"

# CHECK: T3-04
_rc=0; _hint=""
if e2e_require_crate "atrium-shader-cache" 2>"$E2E_LOG_DIR/t3-04-a.log" &&
   e2e_cargo_test "atrium-shader-cache" "$E2E_LOG_DIR/t3-04-a.log" &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-04-a.log" 5 &&
   e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t3-04-b.log" --lib -- cache_dir client_cache app_scope canonical_app open_client_cache &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-04-b.log" 1 &&
   e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t3-04-c.log" --lib -- tier3_rdna4::isa_cache &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-04-c.log" 4; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-04-c.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-04-b.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-04-a.log")
fi
e2e_record "T3-04" "Persistent Shader Cache Cold->Warm (F6, F8) x Multi-App Broker Scoping (F7)" "$_rc" "$_hint"

# CHECK: T3-05
_rc=0; _hint=""
if e2e_require_crate "atrium-shader-cache" 2>"$E2E_LOG_DIR/t3-05-a.log" &&
   e2e_cargo_test "atrium-shader-cache" "$E2E_LOG_DIR/t3-05-a.log" -- corrupt symlink truncat reject &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-05-a.log" 2 &&
   e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t3-05-b.log" --lib -- tier3_rdna4::isa_cache &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-05-b.log" 4; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-05-b.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-05-a.log")
fi
e2e_record "T3-05" "Persistent Shader Cache (F6) x Corrupt/Symlink Tampering Recovery (F6, F8)" "$_rc" "$_hint"

# CHECK: T3-06
_rc=0; _hint=""
if e2e_require_crate "atrium-gpu-native-proto" 2>"$E2E_LOG_DIR/t3-06-fuzz.log" &&
   [ -f "$E2E_ROOT/atrium-gpu-native-proto/tests/fuzz_wire.rs" ] &&
   e2e_cargo_test "atrium-gpu-native-proto" "$E2E_LOG_DIR/t3-06-fuzz.log" --release --test fuzz_wire &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-06-fuzz.log" 1 &&
   [ -n "$_exec_bin" ] &&
   python3 "$E2E_DIR/lib/wire_probe.py" --campaign executor-hostile --bin "$_exec_bin" --timeout 5 >"$E2E_LOG_DIR/t3-06-live.log" 2>&1; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-06-live.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-06-fuzz.log")
    [ -n "$_exec_bin" ] || _hint="atrium-gpu-native-executor binary unavailable"
fi
e2e_record "T3-06" "Wire Protocol Fuzz Corpus (F12) x Live Native Executor Hostile Campaign (F15, F16)" "$_rc" "$_hint"

# CHECK: T3-07
_rc=0; _hint=""
_t307_native_files=0
: >"$E2E_LOG_DIR/t3-07-nat.log"
for _tf in "$E2E_ROOT/ludus-render/tests"/native_*.rs; do
    if [ -f "$_tf" ]; then
        _t307_native_files=$((_t307_native_files + 1))
        _stem=$(basename "$_tf" .rs)
        if ! e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t3-07-${_stem}.log" --test "$_stem" -- --test-threads=1; then
            [ -f "$E2E_LOG_DIR/t3-07-${_stem}.log" ] && cat "$E2E_LOG_DIR/t3-07-${_stem}.log" >>"$E2E_LOG_DIR/t3-07-nat.log"
            _rc=1
        else
            [ -f "$E2E_LOG_DIR/t3-07-${_stem}.log" ] && cat "$E2E_LOG_DIR/t3-07-${_stem}.log" >>"$E2E_LOG_DIR/t3-07-nat.log"
        fi
    fi
done
if [ "$_t307_native_files" -gt 0 ] && [ "$_rc" -eq 0 ] &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-07-nat.log" 2 &&
   e2e_require_lavapipe &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t3-07-vk.log" --release --test reference -- --test-threads=1 every_fixture_scene_sees_what_the_reference_sees sunlit_scenes_match_the_reference_lighting_and_its_shadows &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-07-vk.log" 2; then
    _rc=0
else
    _rc=1
    if [ "$_t307_native_files" -eq 0 ]; then
        _hint="no ludus-render/tests/native_*.rs tests found"
    else
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-07-nat.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-07-vk.log")
    fi
fi
e2e_record "T3-07" "NativeDevice (--backend native) x Vulkan (--backend vulkan) CPU-oracle pixel parity" "$_rc" "$_hint"

# CHECK: T3-08
_rc=0; _hint=""
_t308_l_ok=1
: >"$E2E_LOG_DIR/t3-08-l.log"
if [ -f "$E2E_ROOT/ludus-render/src/native.rs" ]; then
    for _tf in "$E2E_ROOT/ludus-render/tests"/native_*.rs; do
        if [ -f "$_tf" ]; then
            _stem=$(basename "$_tf" .rs)
            if ! e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t3-08-${_stem}.log" --test "$_stem" -- --test-threads=1 prepass depth timing timestamp parts gpu_parts; then
                _t308_l_ok=0
            fi
            [ -f "$E2E_LOG_DIR/t3-08-${_stem}.log" ] && cat "$E2E_LOG_DIR/t3-08-${_stem}.log" >>"$E2E_LOG_DIR/t3-08-l.log"
        fi
    done
    if ! e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t3-08-lib.log" --lib -- --test-threads=1 native::prepass native::depth native::timing native::timestamp native::gpu_parts; then
        _t308_l_ok=0
    fi
    [ -f "$E2E_LOG_DIR/t3-08-lib.log" ] && cat "$E2E_LOG_DIR/t3-08-lib.log" >>"$E2E_LOG_DIR/t3-08-l.log"
else
    _t308_l_ok=0
fi
if [ "$_t308_l_ok" -eq 1 ] &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-08-l.log" 1 &&
   grep -q 'depth_prepass' "$E2E_ROOT/ludus-render/src/native.rs" &&
   grep -qE 'gpu_parts|gpu_timestamp_info' "$E2E_ROOT/ludus-render/src/native.rs" &&
   e2e_require_crate "atrium-gpu-native-executor" 2>"$E2E_LOG_DIR/t3-08-e.log" &&
   e2e_cargo_test "atrium-gpu-native-executor" "$E2E_LOG_DIR/t3-08-e.log" -- prepass depth timestamp timing gpu_parts &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-08-e.log" 1; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-08-l.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-08-e.log")
    [ -f "$E2E_ROOT/ludus-render/src/native.rs" ] || _hint="missing ludus-render/src/native.rs"
fi
e2e_record "T3-08" "NativeDevice (F17) x Depth Pre-Pass (F1, F3) x Native Timestamps (F2, F15)" "$_rc" "$_hint"

# CHECK: T3-09
_rc=0; _hint=""
if e2e_audit_licences "$E2E_LOG_DIR/t3-09-lic.log" 7 \
    atrium-shader-cache \
    atrium-gpu-native-proto \
    atrium-shader-compile \
    atrium-gpu-native-executor \
    ludus-render \
    aqueduct-gpu-host \
    portcullis &&
   e2e_cross_build amd64 "atrium-gpu-native-executor" "$E2E_LOG_DIR/t3-09-amd64.log" &&
   e2e_verify_freebsd_elf "atrium-gpu-native-executor/target/x86_64-unknown-freebsd/release/atrium-gpu-native-executor" "x86-64" &&
   e2e_cross_build arm64 "atrium-gpu-native-executor" "$E2E_LOG_DIR/t3-09-arm64.log" &&
   e2e_verify_freebsd_elf "atrium-gpu-native-executor/target/aarch64-unknown-freebsd/release/atrium-gpu-native-executor" "ARM aarch64" &&
   e2e_cross_build amd64 "atrium-shader-compile" "$E2E_LOG_DIR/t3-09-c-amd64.log" &&
   e2e_verify_freebsd_elf "atrium-shader-compile/target/x86_64-unknown-freebsd/release/atrium-shader-compile" "x86-64" &&
   e2e_cross_build arm64 "atrium-shader-compile" "$E2E_LOG_DIR/t3-09-c-arm64.log" &&
   e2e_verify_freebsd_elf "atrium-shader-compile/target/aarch64-unknown-freebsd/release/atrium-shader-compile" "ARM aarch64"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-09-lic.log")
    [ -n "$_hint" ] || _hint="dual-arch FreeBSD cross-link or licence audit failed"
fi
e2e_record "T3-09" "Dual-Arch FreeBSD Cross-Link (x86_64 + aarch64) x Permissive Licence Audit (F21)" "$_rc" "$_hint"

# CHECK: T3-10
_rc=0; _hint=""
_t310_svc="$E2E_ROOT/aqueduct-gpu-host/etc/services.d/45-atrium-aqueduct-gpu.toml"
if [ -f "$E2E_ROOT/aqueduct-gpu-host/bundles/org.atrium.aqueduct.gpu-direct.toml" ] &&
   [ -f "$E2E_ROOT/aqueduct-gpu-host/bundles/org.atrium.aqueduct.gpu-native.toml" ] &&
   [ -f "$E2E_ROOT/aqueduct-gpu-host/bundles/org.atrium.shader-compile.toml" ] &&
   grep -q '\[sysfil\.profiles\.shader-compiler\]' "$E2E_ROOT/etc/jaild.policy.toml" &&
   grep -q '\[sysfil\.profiles\.gpu-device-executor\]' "$E2E_ROOT/etc/jaild.policy.toml" &&
   [ -f "$_t310_svc" ] &&
   [ "$(grep -c -E 'AQUEDUCT_|worker-device' "$_t310_svc" || true)" -eq 0 ] &&
   e2e_cargo_test "portcullis/portcullis-toml" "$E2E_LOG_DIR/t3-10-toml.log" &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-10-toml.log" 1 &&
   e2e_cargo_test "portcullis/portcullis-policy" "$E2E_LOG_DIR/t3-10-pol.log" &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-10-pol.log" 1 &&
   e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t3-10-brk.log" --test broker &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-10-brk.log" 1; then
    _rc=0
else
    _rc=1; _hint="policy/bundle/broker coexistence check failed (see $E2E_LOG_DIR/t3-10-*.log)"
fi
e2e_record "T3-10" "jaild.policy.toml x portcullis-toml/policy x 3 bundle manifests x 45-atrium-aqueduct-gpu.toml x broker" "$_rc" "$_hint"

# CHECK: T3-11
_rc=0; _hint=""
_a1036="$E2E_WORK/t311-gfx1036.aota"
_a12="$E2E_WORK/t311-gfx12.aota"
if [ -n "$_comp_bin" ] &&
   e2e_timeout 180 "$_comp_bin" --aot-ludus --shaders "$E2E_ROOT/ludus-render/shaders" --out "$_a1036" --target gfx1036 >"$E2E_LOG_DIR/t3-11-1036.log" 2>&1 &&
   e2e_timeout 180 "$_comp_bin" --aot-ludus --shaders "$E2E_ROOT/ludus-render/shaders" --out "$_a12" --target gfx12 >"$E2E_LOG_DIR/t3-11-12.log" 2>&1 &&
   python3 "$E2E_DIR/lib/wire_probe.py" --verify-aota --file "$_a1036" --compare-distinct "$_a12" >"$E2E_LOG_DIR/t3-11-ver.log" 2>&1 &&
   e2e_cargo_test "atrium-gpu-native-proto" "$E2E_LOG_DIR/t3-11-proto.log" -- aot abi gfx10 descriptor_table roundtrip &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-11-proto.log" 1; then
    _rc=0
else
    _rc=1
    if [ -z "$_comp_bin" ]; then
        _hint="atrium-shader-compile binary unavailable"
    else
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-11-proto.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-11-ver.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-11-1036.log")
        [ -n "$_hint" ] || _hint="gfx1036.aota and gfx12.aota verification/distinctness failed"
    fi
fi
e2e_record "T3-11" "Dual-Target AOT (Gfx1036 + Gfx12, distinct archives) x abi.gfx10 & descriptor_table roundtrip" "$_rc" "$_hint"

# CHECK: T3-12
_rc=0; _hint=""
if [ -n "$_exec_bin" ] &&
   python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-with-fd4 --bin "$_exec_bin" --cache-dir "$E2E_WORK/t312-cache" --timeout 5 >"$E2E_LOG_DIR/t3-12.log" 2>&1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-12.log")
    [ -n "$_exec_bin" ] || _hint="atrium-gpu-native-executor binary unavailable"
fi
e2e_record "T3-12" "Native Executor (--backend cpu) adopts 0700 cache dirfd (fd 4) & degrades cleanly without fd 4" "$_rc" "$_hint"

# CHECK: T3-13
_rc=0; _hint=""
if [ -n "$_comp_bin" ] &&
   python3 "$E2E_DIR/lib/wire_probe.py" --probe-sandbox-check --bin "$_comp_bin" --path /etc/hosts --timeout 5 >"$E2E_LOG_DIR/t3-13-sb.log" 2>&1 &&
   e2e_cargo_test "atrium-shader-compile" "$E2E_LOG_DIR/t3-13-t.log" --release &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-13-t.log" 3 &&
   e2e_cargo_test "atrium-shader-compile" "$E2E_LOG_DIR/t3-13-stdio.log" --release -- stdio compile_request roundtrip toon &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-13-stdio.log" 1 &&
   e2e_expect_clean_reject 5 "$E2E_LOG_DIR/t3-13-cli.log" "$_comp_bin" --stdio &&
   ! grep -qiE 'unknown (flag|option)|unrecognized|unexpected argument|usage:' "$E2E_LOG_DIR/t3-13-cli.log"; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-13-cli.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-13-stdio.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-13-sb.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-13-t.log")
    [ -n "$_comp_bin" ] || _hint="atrium-shader-compile binary unavailable"
fi
e2e_record "T3-13" "Compiler Jail Sandbox (--sandbox-check + --stdio) x Bounded Multi-Stage Compilation (F13)" "$_rc" "$_hint"

# CHECK: T3-14
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_cargo_test "ludus-cook" "$E2E_LOG_DIR/t3-14-cook.log" &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-14-cook.log" 1 &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t3-14-wk.log" --test worker -- --test-threads=1 &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t3-14-wk.log" 1 &&
   [ -f "$E2E_ROOT/ludus-render/src/native.rs" ] &&
   e2e_cargo_build_host "ludus-render" "$E2E_LOG_DIR/t3-14-build.log" --release --bin ludus-worker &&
   _t314_wk=$(e2e_find_bin "ludus-render" "ludus-worker") &&
   e2e_probe_ludus_worker_backend "$_t314_wk" "$E2E_ROOT/ludus-render/shaders" "$E2E_VK_ICD" "vulkan" "$E2E_LOG_DIR/t3-14-vk.log" &&
   e2e_probe_ludus_worker_backend "$_t314_wk" "$E2E_ROOT/ludus-render/shaders" "$E2E_VK_ICD" "native" "$E2E_LOG_DIR/t3-14-nat.log"; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-14-nat.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-14-vk.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-14-wk.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t3-14-cook.log")
    [ -f "$E2E_ROOT/ludus-render/src/native.rs" ] || _hint="ludus-render/src/native.rs missing"
fi
e2e_record "T3-14" "Cooked Yard Bundle (ludus-cook) x live ludus-worker --backend vulkan & --backend native (F18)" "$_rc" "$_hint"

ended=1
gate_end
