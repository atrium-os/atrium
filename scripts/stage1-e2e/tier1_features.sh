#!/bin/sh
# Atrium Stage 1 E2E — Tier 1: Feature Coverage (Category-Partition)
# 6 feature areas x 6 checks = 36 opaque-box checks covering F1–F21.

set -eu

E2E_DIR=$(cd "$(dirname "$0")" && pwd)
E2E_ROOT=$(cd "$E2E_DIR/../.." && pwd)

. "$E2E_ROOT/scripts/lib/gate.sh"
. "$E2E_DIR/lib/common.sh"

e2e_setup_tier_trap
gate_begin stage1-e2e-tier1 36

FORBIDDEN_EXEC_DEPS="ash,atrium-vk-icd,atrium-spv-frontend,atrium-gir,atrium-rdna4-compiler,atrium-rdna4,aqueduct-gpu-host"

# ============================================================================
# Area A — Step 1.1: GPU Timestamps & Depth Pre-Pass (F1–F5)
# ============================================================================

# CHECK: T1-A1
_rc=0; _hint=""
if e2e_timeout 120 sh "$E2E_ROOT/ludus-render/shaders/build.sh" >"$E2E_LOG_DIR/t1-a1-build.log" 2>&1 &&
   python3 "$E2E_DIR/lib/wire_probe.py" --check-spv-dir --dir "$E2E_ROOT/ludus-render/shaders" --expect-count 27 >"$E2E_LOG_DIR/t1-a1-check.log" 2>&1; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-a1-check.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-a1-build.log")
fi
e2e_record "T1-A1" "ludus-render/shaders/build.sh emits 27 valid LE SPIR-V files (26 system + toon.surface.spv)" "$_rc" "$_hint"

# CHECK: T1-A2
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t1-a2.log" --lib -- --test-threads=1 &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-a2.log" 1 &&
   grep -q 'pub depth_only' "$E2E_ROOT/ludus-render/src/device.rs" &&
   grep -q 'pub depth_equal' "$E2E_ROOT/ludus-render/src/device.rs" &&
   grep -q 'pub depth_prepass' "$E2E_ROOT/ludus-render/src/device.rs" &&
   grep -q 'pub struct GpuParts' "$E2E_ROOT/ludus-render/src/device.rs" &&
   grep -q 'pub struct GpuTimestampInfo' "$E2E_ROOT/ludus-render/src/device.rs" &&
   grep -q 'fn parts(&self)' "$E2E_ROOT/ludus-render/src/device.rs"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-a2.log")
    [ -n "$_hint" ] || _hint="missing Stage 1.1 Device trait extensions or unit test failure"
fi
e2e_record "T1-A2" "ludus-render --lib passes & Device exposes depth_only/depth_equal/depth_prepass/GpuParts/GpuTimestampInfo/parts" "$_rc" "$_hint"

# CHECK: T1-A3
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t1-a3.log" -- --test-threads=1 timestamp gpu_parts calibrate &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-a3.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-a3.log")
fi
e2e_record "T1-A3" "ludus-render GPU timestamp query & calibration tests pass under Lavapipe" "$_rc" "$_hint"

# CHECK: T1-A4
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t1-a4.log" -- --test-threads=1 prepass depth_prepass depth_only depth_equal &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-a4.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-a4.log")
fi
e2e_record "T1-A4" "ludus-render reverse-Z depth pre-pass A/B parity tests pass under Lavapipe" "$_rc" "$_hint"

# CHECK: T1-A5
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t1-a5-wk.log" --test worker -- --test-threads=1 &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-a5-wk.log" 1 &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t1-a5-gpu.log" -- --test-threads=1 gpu_parts timestamp &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-a5-gpu.log" 1 &&
   python3 - "$E2E_ROOT/ludus-render/src/bin/ludus-worker.rs" >"$E2E_LOG_DIR/t1-a5-src.log" 2>&1 <<'PYEOF'
import re
import sys

raw = open(sys.argv[1], "r", encoding="utf-8").read()
# Strip // and /* */ comments while preserving strings.
out = []
i, n = 0, len(raw)
while i < n:
    c = raw[i]
    if c == "/" and i + 1 < n and raw[i + 1] == "/":
        i += 2
        while i < n and raw[i] != "\n":
            i += 1
        continue
    if c == "/" and i + 1 < n and raw[i + 1] == "*":
        d = 1
        i += 2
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
    if c == '"':
        out.append(c); i += 1
        while i < n:
            ch = raw[i]; out.append(ch); i += 1
            if ch == "\\" and i < n:
                out.append(raw[i]); i += 1
            elif ch == '"':
                break
        continue
    out.append(c); i += 1
clean = "".join(out)

if "parts-us" not in clean:
    sys.exit("ludus-worker.rs missing parts-us diagnostic")
if "gpu_parts(" not in clean:
    sys.exit("ludus-worker.rs does not call gpu_parts()")
m = re.search(r'(?:eprintln|writeln|println)!\s*\([^;]*gpu-parts-us[^;]*\)', clean, re.DOTALL)
if not m:
    sys.exit("ludus-worker.rs does not emit gpu-parts-us via eprintln!/writeln!")
# Check 4 contracted pass fields (shadow, depth-prepass, scene-colour, show) near gpu-parts-us.
region = clean[max(0, m.start() - 600):min(len(clean), m.end() + 600)]
for label, pat in (
    ("shadow", r"\bshadow\b"),
    ("depth-prepass", r"depth[-_]prepass"),
    ("scene-colour", r"scene[-_]colou?r"),
    ("show", r"\bshow\b"),
):
    if not re.search(pat, region):
        sys.exit(f"gpu-parts-us formatting in ludus-worker.rs missing contracted field: {label}")
sys.exit(0)
PYEOF
then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-a5-src.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-a5-gpu.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-a5-wk.log")
fi
e2e_record "T1-A5" "ludus-render --test worker & gpu_parts tests pass & ludus-worker formats gpu-parts-us (4 fields) alongside parts-us" "$_rc" "$_hint"

# CHECK: T1-A6
_rc=0; _hint=""
_ov="$E2E_ROOT/scripts/ludus-stage1-overdraw-check.sh"
if [ -f "$_ov" ] &&
   sh -n "$_ov" 2>"$E2E_LOG_DIR/t1-a6.log" &&
   grep -q 'scripts/lib/gate\.sh' "$_ov" &&
   grep -q 'gate_begin' "$_ov" &&
   grep -q 'gate_end' "$_ov" &&
   e2e_require_lavapipe &&
   VK_ICD_FILENAMES="$E2E_VK_ICD" e2e_timeout 300 sh "$_ov" >"$E2E_LOG_DIR/t1-a6.log" 2>&1 &&
   e2e_verify_gate_output "$E2E_LOG_DIR/t1-a6.log" "*" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-a6.log")
    [ -f "$_ov" ] || _hint="missing scripts/ludus-stage1-overdraw-check.sh"
fi
e2e_record "T1-A6" "scripts/ludus-stage1-overdraw-check.sh passes sh -n, uses gate.sh, and passes host Lavapipe mode" "$_rc" "$_hint"

# ============================================================================
# Area B — Step 1.2: Persistent Executor-Owned Shader Cache (F6–F8)
# ============================================================================

# CHECK: T1-B1
_rc=0; _hint=""
if e2e_require_crate "atrium-shader-cache" 2>"$E2E_LOG_DIR/t1-b1.log" &&
   e2e_cargo_test "atrium-shader-cache" "$E2E_LOG_DIR/t1-b1.log" &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-b1.log" 5; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-b1.log")
fi
e2e_record "T1-B1" "atrium-shader-cache crate exists and passes >= 5 ByteDiskCache tests" "$_rc" "$_hint"

# CHECK: T1-B2
_rc=0; _hint=""
if e2e_require_crate "atrium-shader-cache" 2>"$E2E_LOG_DIR/t1-b2.log" &&
   e2e_check_forbidden_deps "atrium-shader-cache" "$FORBIDDEN_EXEC_DEPS" 2>>"$E2E_LOG_DIR/t1-b2.log" &&
   e2e_check_direct_deps_subset "atrium-shader-cache" "libc,sha2" 2>>"$E2E_LOG_DIR/t1-b2.log"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-b2.log")
fi
e2e_record "T1-B2" "atrium-shader-cache has 0 Vulkan/compiler transitive deps and direct deps subset of {libc, sha2}" "$_rc" "$_hint"

# CHECK: T1-B3
_rc=0; _hint=""
if e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t1-b3.log" --lib -- tier3_rdna4::isa_cache &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-b3.log" 4 &&
   grep -q 'atrium-shader-cache' "$E2E_ROOT/aqueduct-gpu-host/Cargo.toml"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-b3.log")
    [ -n "$_hint" ] || _hint="aqueduct-gpu-host tier3_rdna4::isa_cache tests (< 4) failed or atrium-shader-cache not wired"
fi
e2e_record "T1-B3" "aqueduct-gpu-host wires atrium-shader-cache and passes >= 4 tier3_rdna4::isa_cache tests" "$_rc" "$_hint"

# CHECK: T1-B4
_rc=0; _hint=""
if e2e_cargo_test "portcullis/portcullis-policy" "$E2E_LOG_DIR/t1-b4-policy.log" &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-b4-policy.log" 1 &&
   grep -q 'descriptors = 2' "$E2E_ROOT/scripts/aqueduct-gpu-bundle.sh" &&
   e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t1-b4-broker.log" --test broker &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-b4-broker.log" 1; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-b4-broker.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-b4-policy.log")
    [ -n "$_hint" ] || _hint="missing descriptors = 2 in aqueduct-gpu-bundle.sh or policy/broker failure"
fi
e2e_record "T1-B4" "portcullis-policy & broker tests pass and scripts/aqueduct-gpu-bundle.sh sets descriptors = 2" "$_rc" "$_hint"

# CHECK: T1-B5
_rc=0; _hint=""
_svc="$E2E_ROOT/aqueduct-gpu-host/etc/services.d/45-atrium-aqueduct-gpu.toml"
if [ -f "$_svc" ]; then
    _bad_cnt=$(grep -c -E 'AQUEDUCT_|worker-device' "$_svc" || true)
    if [ "$_bad_cnt" -eq 0 ]; then
        _rc=0
    else
        _rc=1; _hint="45-atrium-aqueduct-gpu.toml contains $_bad_cnt forbidden AQUEDUCT_/worker-device lines"
    fi
else
    _rc=1; _hint="missing 45-atrium-aqueduct-gpu.toml"
fi
e2e_record "T1-B5" "45-atrium-aqueduct-gpu.toml has 0 matches for AQUEDUCT_ or worker-device" "$_rc" "$_hint"

# CHECK: T1-B6
_rc=0; _hint=""
_jg="$E2E_ROOT/scripts/ludus-jail-gate.sh"
if [ -f "$_jg" ] &&
   sh -n "$_jg" 2>"$E2E_LOG_DIR/t1-b6.log" &&
   grep -q 'gate_begin ludus-jails' "$_jg" &&
   grep -qi -E 'shader.?cache|isa.?cache|warm.*cache|cache.*warm' "$_jg"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-b6.log")
    [ -n "$_hint" ] || _hint="scripts/ludus-jail-gate.sh missing shader cache cold/warm or isolation checks"
fi
e2e_record "T1-B6" "scripts/ludus-jail-gate.sh passes sh -n and includes shader cache cold/warm & isolation checks" "$_rc" "$_hint"

# ============================================================================
# Area C — Step 1.3 Foundation: Wire Proto, Fuzz, Compiler Jail & AOT (F9–F14)
# ============================================================================

# CHECK: T1-C1
_rc=0; _hint=""
if e2e_require_crate "atrium-gpu-native-proto" 2>"$E2E_LOG_DIR/t1-c1.log" &&
   e2e_cargo_test "atrium-gpu-native-proto" "$E2E_LOG_DIR/t1-c1.log" &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-c1.log" 5; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-c1.log")
fi
e2e_record "T1-C1" "atrium-gpu-native-proto crate exists and passes >= 5 wire/manifest/validator tests" "$_rc" "$_hint"

# CHECK: T1-C2
_rc=0; _hint=""
if e2e_require_crate "atrium-gpu-native-proto" 2>"$E2E_LOG_DIR/t1-c2.log" &&
   e2e_check_forbidden_deps "atrium-gpu-native-proto" "$FORBIDDEN_EXEC_DEPS" 2>>"$E2E_LOG_DIR/t1-c2.log"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-c2.log")
fi
e2e_record "T1-C2" "atrium-gpu-native-proto has 0 Vulkan and 0 compiler transitive dependencies" "$_rc" "$_hint"

# CHECK: T1-C3
_rc=0; _hint=""
if e2e_require_crate "atrium-gpu-native-proto" 2>"$E2E_LOG_DIR/t1-c3.log" &&
   [ -f "$E2E_ROOT/atrium-gpu-native-proto/tests/fuzz_wire.rs" ] &&
   e2e_cargo_test "atrium-gpu-native-proto" "$E2E_LOG_DIR/t1-c3.log" --release --test fuzz_wire -- --nocapture &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-c3.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-c3.log")
    [ -f "$E2E_ROOT/atrium-gpu-native-proto/tests/fuzz_wire.rs" ] || _hint="missing atrium-gpu-native-proto/tests/fuzz_wire.rs"
fi
e2e_record "T1-C3" "atrium-gpu-native-proto --release --test fuzz_wire runs deterministic hostile fuzz suite with 0 panics" "$_rc" "$_hint"

# CHECK: T1-C4
_rc=0; _hint=""
if e2e_require_crate "atrium-shader-compile" 2>"$E2E_LOG_DIR/t1-c4.log" &&
   e2e_cargo_test "atrium-shader-compile" "$E2E_LOG_DIR/t1-c4.log" &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-c4.log" 3 &&
   e2e_cargo_test "atrium-shader-compile" "$E2E_LOG_DIR/t1-c4-stdio.log" -- stdio compile_request roundtrip toon &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-c4-stdio.log" 1 &&
   e2e_cargo_build_host "atrium-shader-compile" "$E2E_LOG_DIR/t1-c4-build.log" --release &&
   _t1c4_bin=$(e2e_find_bin "atrium-shader-compile" "atrium-shader-compile") &&
   e2e_expect_clean_reject 5 "$E2E_LOG_DIR/t1-c4-cli.log" "$_t1c4_bin" --stdio &&
   ! grep -qiE 'unknown (flag|option)|unrecognized|unexpected argument|usage:' "$E2E_LOG_DIR/t1-c4-cli.log"; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-c4-cli.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-c4-stdio.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-c4-build.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-c4.log")
fi
e2e_record "T1-C4" "atrium-shader-compile passes >= 3 tests + positive --stdio compile tests and builds release binary accepting --stdio" "$_rc" "$_hint"

# CHECK: T1-C5
_rc=0; _hint=""
_comp_bin=$(e2e_find_bin "atrium-shader-compile" "atrium-shader-compile" 2>/dev/null || true)
if [ -n "$_comp_bin" ] &&
   e2e_timeout 180 "$_comp_bin" --aot-ludus --shaders "$E2E_ROOT/ludus-render/shaders" --out "$E2E_WORK/gfx1036.aota" --target gfx1036 >"$E2E_LOG_DIR/t1-c5-1036.log" 2>&1 &&
   e2e_timeout 180 "$_comp_bin" --aot-ludus --shaders "$E2E_ROOT/ludus-render/shaders" --out "$E2E_WORK/gfx12.aota" --target gfx12 >"$E2E_LOG_DIR/t1-c5-12.log" 2>&1 &&
   python3 "$E2E_DIR/lib/wire_probe.py" --verify-aota --file "$E2E_WORK/gfx1036.aota" --compare-distinct "$E2E_WORK/gfx12.aota" >"$E2E_LOG_DIR/t1-c5-ver.log" 2>&1; then
    _rc=0
else
    _rc=1
    if [ -z "$_comp_bin" ]; then
        _hint="atrium-shader-compile binary unavailable"
    else
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-c5-ver.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-c5-12.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-c5-1036.log")
    fi
fi
e2e_record "T1-C5" "atrium-shader-compile --aot-ludus emits valid byte-distinct AOTA archives for gfx1036 and gfx12" "$_rc" "$_hint"

# CHECK: T1-C6
_rc=0; _hint=""
if python3 - "$E2E_ROOT/etc/jaild.policy.toml" >"$E2E_LOG_DIR/t1-c6-pol.log" 2>&1 <<'PYEOF'
import sys

with open(sys.argv[1], "r", encoding="utf-8") as f:
    text = f.read()

header = "[sysfil.profiles.shader-compiler]"
idx = text.find(header)
if idx < 0:
    sys.stderr.write("missing [sysfil.profiles.shader-compiler] in etc/jaild.policy.toml\n")
    sys.exit(1)

rest = text[idx + len(header):]
nxt = rest.find("\n[")
section = rest if nxt < 0 else rest[:nxt]

for forbidden in ("gpu-client", "gpu-device-executor", "gpu-executor", "networked", "0xc01041"):
    if forbidden in section:
        sys.stderr.write(f"shader-compiler profile must not grant {forbidden}\n")
        sys.exit(1)
sys.exit(0)
PYEOF
then
    if e2e_cargo_test "portcullis/portcullis-toml" "$E2E_LOG_DIR/t1-c6-toml.log" &&
       e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-c6-toml.log" 1 &&
       grep -q 'shader-compiler' "$E2E_ROOT/portcullis/portcullis-toml/src/schema.rs" &&
       grep -q 'shader-compiler' "$E2E_ROOT/portcullis/portcullis-toml/src/validate.rs"; then
        _rc=0
    else
        _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-c6-toml.log")
        [ -n "$_hint" ] || _hint="shader-compiler missing in portcullis-toml schema.rs and/or validate.rs"
    fi
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-c6-pol.log")
fi
e2e_record "T1-C6" "[sysfil.profiles.shader-compiler] has 0 GPU/network grants and portcullis-toml schema+validate pass" "$_rc" "$_hint"

# ============================================================================
# Area D — Step 1.3 Minimal Native GPU Executor Jail (F15–F16)
# ============================================================================

# CHECK: T1-D1
_rc=0; _hint=""
if e2e_require_crate "atrium-gpu-native-executor" 2>"$E2E_LOG_DIR/t1-d1.log" &&
   e2e_cargo_test "atrium-gpu-native-executor" "$E2E_LOG_DIR/t1-d1.log" &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-d1.log" 5; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-d1.log")
fi
e2e_record "T1-D1" "atrium-gpu-native-executor crate exists and passes >= 5 wire/PM4/W^X/CPU-backend tests" "$_rc" "$_hint"

# CHECK: T1-D2
_rc=0; _hint=""
_pos_rc=0
e2e_check_forbidden_deps "ludus-render" "ash" >/dev/null 2>&1 || _pos_rc=$?
if [ "$_pos_rc" -ne 0 ] &&
   e2e_require_crate "atrium-gpu-native-executor" 2>"$E2E_LOG_DIR/t1-d2.log" &&
   e2e_check_forbidden_deps "atrium-gpu-native-executor" "$FORBIDDEN_EXEC_DEPS" 2>>"$E2E_LOG_DIR/t1-d2.log" &&
   e2e_check_forbidden_deps "atrium-gpu-native-executor" "$FORBIDDEN_EXEC_DEPS" "x86_64-unknown-freebsd" 2>>"$E2E_LOG_DIR/t1-d2.log" &&
   e2e_check_forbidden_deps "atrium-gpu-native-executor" "$FORBIDDEN_EXEC_DEPS" "aarch64-unknown-freebsd" 2>>"$E2E_LOG_DIR/t1-d2.log"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-d2.log")
    [ "$_pos_rc" -ne 0 ] || _hint="positive control failed (ash not detected in ludus-render)"
fi
e2e_record "T1-D2" "atrium-gpu-native-executor has 0 Vulkan/compiler transitive deps (host + FreeBSD amd64/arm64 + positive control)" "$_rc" "$_hint"

# CHECK: T1-D3
_rc=0; _hint=""
if e2e_require_crate "atrium-gpu-native-executor" 2>"$E2E_LOG_DIR/t1-d3.log" &&
   e2e_cargo_build_host "atrium-gpu-native-executor" "$E2E_LOG_DIR/t1-d3-build.log" --release &&
   _exec_bin=$(e2e_find_bin "atrium-gpu-native-executor" "atrium-gpu-native-executor") &&
   python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-hostile --bin "$_exec_bin" --case rapid_eof --timeout 5 >"$E2E_LOG_DIR/t1-d3.log" 2>&1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-d3.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-d3-build.log")
fi
e2e_record "T1-D3" "atrium-gpu-native-executor builds release binary & handles --backend cpu --transport stdin clean EOF" "$_rc" "$_hint"

# CHECK: T1-D4
_rc=0; _hint=""
_exec_bin=$(e2e_find_bin "atrium-gpu-native-executor" "atrium-gpu-native-executor" 2>/dev/null || true)
if [ -n "$_exec_bin" ] && [ -s "$E2E_WORK/gfx1036.aota" ] &&
   python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-aot --bin "$_exec_bin" --aot "$E2E_WORK/gfx1036.aota" --expect-fail 0 --timeout 5 >"$E2E_LOG_DIR/t1-d4.log" 2>&1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-d4.log")
    [ -n "$_exec_bin" ] || _hint="atrium-gpu-native-executor binary unavailable"
    [ -s "$E2E_WORK/gfx1036.aota" ] || _hint="gfx1036.aota archive not generated in T1-C5"
fi
e2e_record "T1-D4" "atrium-gpu-native-executor --backend cpu loads valid gfx1036.aota cleanly" "$_rc" "$_hint"

# CHECK: T1-D5
_rc=0; _hint=""
if e2e_require_crate "atrium-gpu-native-executor" 2>"$E2E_LOG_DIR/t1-d5.log" &&
   e2e_cargo_test "atrium-gpu-native-executor" "$E2E_LOG_DIR/t1-d5.log" -- timestamp timing gpu_parts &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-d5.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-d5.log")
fi
e2e_record "T1-D5" "atrium-gpu-native-executor passes SetTiming/GetTiming & write_timestamp tests" "$_rc" "$_hint"

# CHECK: T1-D6
_rc=0; _hint=""
if e2e_require_crate "atrium-gpu-native-executor" 2>"$E2E_LOG_DIR/t1-d6.log" &&
   e2e_cargo_test "atrium-gpu-native-executor" "$E2E_LOG_DIR/t1-d6.log" -- manifest validate wx exec_only alloc_exec &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-d6.log" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-d6.log")
fi
e2e_record "T1-D6" "atrium-gpu-native-executor passes manifest validation & GPU W^X tests" "$_rc" "$_hint"

# ============================================================================
# Area E — Step 1.3 Integration: NativeDevice, Broker & Gate Harness (F17–F20)
# ============================================================================

# CHECK: T1-E1
_rc=0; _hint=""
_native_tests=0
: >"$E2E_LOG_DIR/t1-e1.log"
for _tf in "$E2E_ROOT/ludus-render/tests"/native_*.rs; do
    if [ -f "$_tf" ]; then
        _native_tests=$((_native_tests + 1))
        _stem=$(basename "$_tf" .rs)
        if ! e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t1-e1-${_stem}.log" --test "$_stem" -- --test-threads=1; then
            [ -f "$E2E_LOG_DIR/t1-e1-${_stem}.log" ] && cat "$E2E_LOG_DIR/t1-e1-${_stem}.log" >>"$E2E_LOG_DIR/t1-e1.log"
            _rc=1
        else
            [ -f "$E2E_LOG_DIR/t1-e1-${_stem}.log" ] && cat "$E2E_LOG_DIR/t1-e1-${_stem}.log" >>"$E2E_LOG_DIR/t1-e1.log"
        fi
    fi
done
if [ "$_native_tests" -eq 0 ]; then
    _rc=1; _hint="no ludus-render/tests/native_*.rs integration test files found"
elif [ "$_rc" -eq 0 ] && e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-e1.log" 3; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-e1.log")
fi
e2e_record "T1-E1" "ludus-render native_*.rs integration tests pass (>= 3 tests covering NativeDevice/AOT/STAGE_ASSET)" "$_rc" "$_hint"

# CHECK: T1-E2
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_cargo_build_host "ludus-render" "$E2E_LOG_DIR/t1-e2-build.log" --release --bin ludus-worker &&
   _wk_bin=$(e2e_find_bin "ludus-render" "ludus-worker") &&
   e2e_probe_ludus_worker_backend "$_wk_bin" "$E2E_ROOT/ludus-render/shaders" "$E2E_VK_ICD" "vulkan" "$E2E_LOG_DIR/t1-e2-vk.log" &&
   e2e_probe_ludus_worker_backend "$_wk_bin" "$E2E_ROOT/ludus-render/shaders" "$E2E_VK_ICD" "native" "$E2E_LOG_DIR/t1-e2-nat.log"; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-e2-nat.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-e2-vk.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-e2-build.log")
fi
e2e_record "T1-E2" "live ludus-worker binary boots Lavapipe with --backend vulkan and accepts --backend native CLI switch" "$_rc" "$_hint"

# CHECK: T1-E3
_rc=0; _hint=""
if e2e_require_lavapipe &&
   VK_ICD_FILENAMES="$E2E_VK_ICD" e2e_timeout 900 sh "$E2E_ROOT/scripts/ludus-m1-check.sh" >"$E2E_LOG_DIR/t1-e3.log" 2>&1 &&
   e2e_verify_gate_output "$E2E_LOG_DIR/t1-e3.log" "ludus-m1" 31; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-e3.log")
fi
# Restore plain 27-shader state after ludus-m1-check.sh (which ran PROBE=1).
sh "$E2E_ROOT/ludus-render/shaders/build.sh" >/dev/null 2>&1 || true
e2e_record "T1-E3" "scripts/ludus-m1-check.sh passes all 31 checks under Lavapipe (vulkan intact)" "$_rc" "$_hint"

# CHECK: T1-E4
_rc=0; _hint=""
if e2e_require_lavapipe &&
   VK_ICD_FILENAMES="$E2E_VK_ICD" e2e_timeout 420 sh "$E2E_ROOT/scripts/ludus-m2-check.sh" >"$E2E_LOG_DIR/t1-e4.log" 2>&1 &&
   e2e_verify_gate_output "$E2E_LOG_DIR/t1-e4.log" "ludus-m2" 22; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-e4.log")
fi
e2e_record "T1-E4" "scripts/ludus-m2-check.sh passes all 22 checks under Lavapipe" "$_rc" "$_hint"

# CHECK: T1-E5
_rc=0; _hint=""
_bn="$E2E_ROOT/aqueduct-gpu-host/bundles/org.atrium.aqueduct.gpu-native.toml"
_bc="$E2E_ROOT/aqueduct-gpu-host/bundles/org.atrium.shader-compile.toml"
if [ -f "$_bn" ] && [ -f "$_bc" ] &&
   python3 - "$_bn" "$_bc" >"$E2E_LOG_DIR/t1-e5-toml.log" 2>&1 <<'PYEOF'
import sys
import tomllib

native_path, comp_path = sys.argv[1], sys.argv[2]
with open(native_path, "rb") as f:
    nat = tomllib.load(f)
with open(comp_path, "rb") as f:
    comp = tomllib.load(f)

if nat.get("app", {}).get("id") != "org.atrium.aqueduct.gpu-native":
    sys.exit("gpu-native manifest app.id mismatch")
nat_caps = nat.get("capabilities", {})
if nat_caps.get("syscalls") != "gpu-device-executor":
    sys.exit("gpu-native manifest missing syscalls = gpu-device-executor")
for bad_key in ("network", "graphics", "display", "gpu-client"):
    if bad_key in nat_caps:
        sys.exit(f"gpu-native manifest grants forbidden capability: {bad_key}")

if comp.get("app", {}).get("id") != "org.atrium.shader-compile":
    sys.exit("shader-compile manifest app.id mismatch")
comp_caps = comp.get("capabilities", {})
if comp_caps.get("syscalls") != "shader-compiler":
    sys.exit("shader-compile manifest missing syscalls = shader-compiler")
forbidden_keys = {"gpu", "gpu-client", "gpu-device-executor", "gpu-executor", "network", "networked", "graphics", "display", "filesystem"}
bad_found = sorted(set(comp_caps.keys()) & forbidden_keys)
if bad_found:
    sys.exit(f"shader-compile manifest grants forbidden capabilities: {bad_found}")
comp_raw = open(comp_path, "r", encoding="utf-8").read()
for tok in ("gpu-client", "gpu-device-executor", "gpu-executor"):
    if tok in comp_raw:
        sys.exit(f"shader-compile manifest references forbidden token: {tok}")
sys.exit(0)
PYEOF
then
    if grep -q 'org.atrium.aqueduct.gpu-native' "$E2E_ROOT/aqueduct-gpu-host/src/broker.rs" &&
       e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t1-e5.log" --test broker &&
       e2e_assert_cargo_ran "$E2E_LOG_DIR/t1-e5.log" 1; then
        _rc=0
    else
        _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-e5.log")
        [ -n "$_hint" ] || _hint="broker gpu-native minting check or tests failed"
    fi
else
    _rc=1
    if [ ! -f "$_bn" ] || [ ! -f "$_bc" ]; then
        _hint="missing org.atrium.aqueduct.gpu-native.toml or org.atrium.shader-compile.toml"
    else
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-e5-toml.log")
    fi
fi
e2e_record "T1-E5" "gpu-native & shader-compile manifests enforce strict capabilities (0 forbidden grants) & broker tests pass" "$_rc" "$_hint"

# CHECK: T1-E6
_rc=0; _hint=""
_ng="$E2E_ROOT/scripts/ludus-stage1-native-gate.sh"
if [ -f "$_ng" ] &&
   sh -n "$_ng" 2>"$E2E_LOG_DIR/t1-e6.log" &&
   grep -q 'scripts/lib/gate\.sh' "$_ng" &&
   grep -q 'gate_begin' "$_ng" &&
   grep -q 'gate_end' "$_ng" &&
   grep -q '1\.03' "$_ng" &&
   grep -q 'si_quota' "$_ng" &&
   grep -q 'si_privreg' "$_ng" &&
   grep -q 'si_leftover' "$_ng" &&
   grep -qE '(V1.*N1|V3.*N3|for .* in 1 2 3|V\$|N\$)' "$_ng" &&
   e2e_require_lavapipe &&
   e2e_run_native_gate_host "$_ng" 420 "$E2E_LOG_DIR/t1-e6.log" "$E2E_VK_ICD" &&
   e2e_verify_gate_output "$E2E_LOG_DIR/t1-e6.log" "*" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-e6.log")
    [ -f "$_ng" ] || _hint="missing scripts/ludus-stage1-native-gate.sh"
    [ -n "$_hint" ] || _hint="ludus-stage1-native-gate.sh missing gate.sh/si_quota/si_privreg/si_leftover/1.03/alternating-arms or host run failed"
fi
e2e_record "T1-E6" "scripts/ludus-stage1-native-gate.sh passes sh -n, covers si_quota/privreg/leftover + 1.03 + V1..N3, and passes host mode" "$_rc" "$_hint"

# ============================================================================
# Area F — Policy, Licensing, Dual-Arch Cross-Linking & Hygiene (F21)
# ============================================================================

# CHECK: T1-F1
_rc=0; _hint=""
if e2e_audit_licences "$E2E_LOG_DIR/t1-f1.log" 7 \
    atrium-shader-cache \
    atrium-gpu-native-proto \
    atrium-shader-compile \
    atrium-gpu-native-executor \
    ludus-render \
    aqueduct-gpu-host \
    portcullis; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-f1.log")
fi
e2e_record "T1-F1" "scripts/licence-audit.py reports 0 failing, 0 not checked across all 7 Stage 1 crate/workspace lockfiles" "$_rc" "$_hint"

# CHECK: T1-F2
_rc=0; _hint=""
if e2e_cross_build amd64 "atrium-shader-cache" "$E2E_LOG_DIR/t1-f2-cache.log" &&
   e2e_verify_freebsd_rlib "atrium-shader-cache" "x86_64-unknown-freebsd" "atrium_shader_cache" &&
   e2e_cross_build amd64 "atrium-gpu-native-proto" "$E2E_LOG_DIR/t1-f2-proto.log" &&
   e2e_verify_freebsd_rlib "atrium-gpu-native-proto" "x86_64-unknown-freebsd" "atrium_gpu_native_proto" &&
   e2e_cross_build amd64 "atrium-shader-compile" "$E2E_LOG_DIR/t1-f2-compile.log" &&
   e2e_verify_freebsd_elf "atrium-shader-compile/target/x86_64-unknown-freebsd/release/atrium-shader-compile" "x86-64" &&
   e2e_cross_build amd64 "atrium-gpu-native-executor" "$E2E_LOG_DIR/t1-f2-exec.log" &&
   e2e_verify_freebsd_elf "atrium-gpu-native-executor/target/x86_64-unknown-freebsd/release/atrium-gpu-native-executor" "x86-64" &&
   e2e_cross_build amd64 "ludus-render" "$E2E_LOG_DIR/t1-f2-ludus.log" --bin ludus-worker &&
   e2e_verify_freebsd_elf "ludus-render/target/x86_64-unknown-freebsd/release/ludus-worker" "x86-64" &&
   e2e_cross_build amd64 "aqueduct-gpu-host" "$E2E_LOG_DIR/t1-f2-host.log" --bin aqueduct-gpu-host &&
   e2e_verify_freebsd_elf "aqueduct-gpu-host/target/x86_64-unknown-freebsd/release/aqueduct-gpu-host" "x86-64"; then
    _rc=0
else
    _rc=1; _hint="x86_64-unknown-freebsd cross-build or ELF verification failed (see $E2E_LOG_DIR/t1-f2-*.log)"
fi
e2e_record "T1-F2" "all 6 Stage 1 crates cross-build cleanly for x86_64-unknown-freebsd (FreeBSD 16.0 x86-64 PIE ELFs/rlibs)" "$_rc" "$_hint"

# CHECK: T1-F3
_rc=0; _hint=""
if e2e_cross_build arm64 "atrium-shader-cache" "$E2E_LOG_DIR/t1-f3-cache.log" &&
   e2e_verify_freebsd_rlib "atrium-shader-cache" "aarch64-unknown-freebsd" "atrium_shader_cache" &&
   e2e_cross_build arm64 "atrium-gpu-native-proto" "$E2E_LOG_DIR/t1-f3-proto.log" &&
   e2e_verify_freebsd_rlib "atrium-gpu-native-proto" "aarch64-unknown-freebsd" "atrium_gpu_native_proto" &&
   e2e_cross_build arm64 "atrium-shader-compile" "$E2E_LOG_DIR/t1-f3-compile.log" &&
   e2e_verify_freebsd_elf "atrium-shader-compile/target/aarch64-unknown-freebsd/release/atrium-shader-compile" "ARM aarch64" &&
   e2e_cross_build arm64 "atrium-gpu-native-executor" "$E2E_LOG_DIR/t1-f3-exec.log" &&
   e2e_verify_freebsd_elf "atrium-gpu-native-executor/target/aarch64-unknown-freebsd/release/atrium-gpu-native-executor" "ARM aarch64" &&
   e2e_cross_build arm64 "ludus-render" "$E2E_LOG_DIR/t1-f3-ludus.log" --bin ludus-worker &&
   e2e_verify_freebsd_elf "ludus-render/target/aarch64-unknown-freebsd/release/ludus-worker" "ARM aarch64" &&
   e2e_cross_build arm64 "aqueduct-gpu-host" "$E2E_LOG_DIR/t1-f3-host.log" --bin aqueduct-gpu-host &&
   e2e_verify_freebsd_elf "aqueduct-gpu-host/target/aarch64-unknown-freebsd/release/aqueduct-gpu-host" "ARM aarch64"; then
    _rc=0
else
    _rc=1; _hint="aarch64-unknown-freebsd cross-build or ELF verification failed (see $E2E_LOG_DIR/t1-f3-*.log)"
fi
e2e_record "T1-F3" "all 6 Stage 1 crates cross-build cleanly for aarch64-unknown-freebsd (FreeBSD 16.0 ARM aarch64 PIE ELFs/rlibs)" "$_rc" "$_hint"

# CHECK: T1-F4
_rc=0; _hint=""
if python3 - "$E2E_ROOT" >"$E2E_LOG_DIR/t1-f4.log" 2>&1 <<'PYEOF'
import os
import sys
import tomllib

root = sys.argv[1]
crates = [
    "atrium-shader-cache",
    "atrium-gpu-native-proto",
    "atrium-shader-compile",
    "atrium-gpu-native-executor",
]
errs = []
for c in crates:
    toml = os.path.join(root, c, "Cargo.toml")
    if not os.path.isfile(toml):
        errs.append(f"missing {c}/Cargo.toml")
        continue
    try:
        with open(toml, "rb") as f:
            doc = tomllib.load(f)
    except Exception as exc:
        errs.append(f"{c}: failed to parse Cargo.toml ({exc})")
        continue
    pkg = doc.get("package") or {}
    if pkg.get("license") != "MIT OR Apache-2.0":
        errs.append(f"{c}: missing or wrong package.license (got {pkg.get('license')!r})")
    if pkg.get("publish") is not False:
        errs.append(f"{c}: missing or wrong package.publish (got {pkg.get('publish')!r})")
    if pkg.get("edition") != "2021":
        errs.append(f"{c}: missing or wrong package.edition (got {pkg.get('edition')!r})")
    entries = []
    for entry in ("src/lib.rs", "src/main.rs"):
        p = os.path.join(root, c, entry)
        if os.path.isfile(p):
            entries.append((entry, p))
    bin_dir = os.path.join(root, c, "src", "bin")
    if os.path.isdir(bin_dir):
        for fname in sorted(os.listdir(bin_dir)):
            if fname.endswith(".rs"):
                p = os.path.join(bin_dir, fname)
                if os.path.isfile(p):
                    entries.append((f"src/bin/{fname}", p))
    if not entries:
        errs.append(f"{c}: no src/lib.rs, src/main.rs, or src/bin/*.rs found")
    for label, p in entries:
        src = open(p, "r", encoding="utf-8").read()
        if "#![deny(clippy::undocumented_unsafe_blocks)]" not in src:
            errs.append(f"{c}/{label}: missing #![deny(clippy::undocumented_unsafe_blocks)]")

if errs:
    sys.stderr.write("; ".join(errs) + "\n")
    sys.exit(1)
PYEOF
then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t1-f4.log")
fi
e2e_record "T1-F4" "all 4 new Stage 1 crates declare edition=2021, MIT OR Apache-2.0, publish=false, and deny(undocumented_unsafe_blocks)" "$_rc" "$_hint"

# CHECK: T1-F5
_rc=0; _hint=""
_clippy_fail=""
for _c in atrium-shader-cache atrium-gpu-native-proto atrium-shader-compile atrium-gpu-native-executor; do
    if ! e2e_require_crate "$_c" 2>"$E2E_LOG_DIR/t1-f5-${_c}.log" ||
       ! (cd "$E2E_ROOT/$_c" && e2e_timeout "$E2E_CARGO_TIMEOUT" cargo clippy --all-targets) >"$E2E_LOG_DIR/t1-f5-${_c}.log" 2>&1; then
        _clippy_fail="$_clippy_fail $_c"
    fi
done
if [ -z "$_clippy_fail" ]; then
    _rc=0
else
    _rc=1; _hint="cargo clippy --all-targets failed for:$_clippy_fail"
fi
e2e_record "T1-F5" "cargo clippy --all-targets exits 0 on all 4 new Stage 1 crates" "$_rc" "$_hint"

# CHECK: T1-F6
_rc=0; _hint=""
if grep -q 'scripts/cross-link/rust-lld' "$E2E_ROOT/.cargo/config.toml" &&
   [ -f "$E2E_ROOT/scripts/ludus-stage1-overdraw-check.sh" ] &&
   grep -q 'scripts/lib/gate\.sh' "$E2E_ROOT/scripts/ludus-stage1-overdraw-check.sh" &&
   [ -f "$E2E_ROOT/scripts/ludus-stage1-native-gate.sh" ] &&
   grep -q 'scripts/lib/gate\.sh' "$E2E_ROOT/scripts/ludus-stage1-native-gate.sh"; then
    _rc=0
else
    _rc=1; _hint=".cargo/config.toml cross-link wrapper or Stage 1 gate script missing gate.sh"
fi
e2e_record "T1-F6" ".cargo/config.toml retains scripts/cross-link/rust-lld & all new gate scripts source gate.sh" "$_rc" "$_hint"

ended=1
gate_end
