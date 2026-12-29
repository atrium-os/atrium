#!/bin/sh
# Atrium Stage 1 E2E — Tier 4: Real-World Application Scenarios
# 12 realistic multi-feature end-to-end workloads (T4-01..T4-12).

set -eu

E2E_DIR=$(cd "$(dirname "$0")" && pwd)
E2E_ROOT=$(cd "$E2E_DIR/../.." && pwd)

. "$E2E_ROOT/scripts/lib/gate.sh"
. "$E2E_DIR/lib/common.sh"

e2e_setup_tier_trap
gate_begin stage1-e2e-tier4 12

FORBIDDEN_EXEC_DEPS="ash,atrium-vk-icd,atrium-spv-frontend,atrium-gir,atrium-rdna4-compiler,atrium-rdna4,aqueduct-gpu-host"

ensure_host_bins() {
    _comp_bin=$(e2e_find_bin "atrium-shader-compile" "atrium-shader-compile" 2>/dev/null || true)
    if [ -z "$_comp_bin" ] && e2e_require_crate "atrium-shader-compile" 2>/dev/null; then
        e2e_cargo_build_host "atrium-shader-compile" "$E2E_LOG_DIR/t4-build-comp.log" --release || true
        _comp_bin=$(e2e_find_bin "atrium-shader-compile" "atrium-shader-compile" 2>/dev/null || true)
    fi
    _exec_bin=$(e2e_find_bin "atrium-gpu-native-executor" "atrium-gpu-native-executor" 2>/dev/null || true)
    if [ -z "$_exec_bin" ] && e2e_require_crate "atrium-gpu-native-executor" 2>/dev/null; then
        e2e_cargo_build_host "atrium-gpu-native-executor" "$E2E_LOG_DIR/t4-build-exec.log" --release || true
        _exec_bin=$(e2e_find_bin "atrium-gpu-native-executor" "atrium-gpu-native-executor" 2>/dev/null || true)
    fi
}
ensure_host_bins

# CHECK: T4-01
_rc=0; _hint=""
if e2e_require_lavapipe &&
   e2e_timeout 120 sh "$E2E_ROOT/ludus-render/shaders/build.sh" >"$E2E_LOG_DIR/t4-01-spv.log" 2>&1 &&
   e2e_cargo_test "ludus-cook" "$E2E_LOG_DIR/t4-01-cook.log" &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t4-01-cook.log" 1 &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t4-01-pre.log" --release -- --test-threads=1 prepass depth_prepass &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t4-01-pre.log" 1 &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t4-01-ts.log" --release -- --test-threads=1 timestamp gpu_parts &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t4-01-ts.log" 1 &&
   e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t4-01-wk.log" --release --test worker -- --test-threads=1 &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t4-01-wk.log" 1 &&
   grep -q 'gpu-parts-us' "$E2E_ROOT/ludus-render/src/bin/ludus-worker.rs"; then
    _rc=0
else
    _rc=1
    for _lf in t4-01-pre.log t4-01-ts.log t4-01-wk.log t4-01-cook.log t4-01-spv.log; do
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/$_lf")
        [ -z "$_hint" ] || break
    done
fi
e2e_record "T4-01" "workload: Full Multi-Feature Ludus Yard (Vulkan + Depth Pre-Pass + GPU Timestamps + gpu-parts-us)" "$_rc" "$_hint"

# CHECK: T4-02
_rc=0; _hint=""
_t402_aota="$E2E_WORK/t402-gfx1036.aota"
_t402_files=0
: >"$E2E_LOG_DIR/t4-02-nat.log"
if [ -n "$_comp_bin" ] && [ -n "$_exec_bin" ] && [ -f "$E2E_ROOT/ludus-render/src/native.rs" ] &&
   e2e_timeout 180 "$_comp_bin" --aot-ludus --shaders "$E2E_ROOT/ludus-render/shaders" --out "$_t402_aota" --target gfx1036 >"$E2E_LOG_DIR/t4-02-aot.log" 2>&1 &&
   python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-aot --bin "$_exec_bin" --aot "$_t402_aota" --expect-fail 0 --timeout 5 >"$E2E_LOG_DIR/t4-02-load.log" 2>&1; then
    for _tf in "$E2E_ROOT/ludus-render/tests"/native_*.rs; do
        if [ -f "$_tf" ]; then
            _t402_files=$((_t402_files + 1))
            _stem=$(basename "$_tf" .rs)
            if ! e2e_cargo_test "ludus-render" "$E2E_LOG_DIR/t4-02-${_stem}.log" --test "$_stem" -- --test-threads=1; then
                [ -f "$E2E_LOG_DIR/t4-02-${_stem}.log" ] && cat "$E2E_LOG_DIR/t4-02-${_stem}.log" >>"$E2E_LOG_DIR/t4-02-nat.log"
                _rc=1
            else
                [ -f "$E2E_LOG_DIR/t4-02-${_stem}.log" ] && cat "$E2E_LOG_DIR/t4-02-${_stem}.log" >>"$E2E_LOG_DIR/t4-02-nat.log"
            fi
        fi
    done
    # Comment- & #[cfg(test)]-aware scanner: forbid direct /dev/atrium-gpu opens in NativeDevice or shader compiler.
    _dev_ok=0
    if python3 - "$E2E_ROOT/ludus-render/src/native.rs" "$E2E_ROOT/atrium-shader-compile/src" >"$E2E_LOG_DIR/t4-02-dev.log" 2>&1 <<'PYEOF'
import os
import re
import sys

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
            depth = 1; i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1; i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1; i += 2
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
            ch = clean[i]
            if ch == ";":
                i += 1; break
            if ch == "{":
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
    return "".join(res)

guard_re = re.compile(
    r'(?:starts_with|contains|ends_with)\s*\(\s*"/dev/atrium-gpu|'
    r'assert[a-z_]*!\s*\([^;]*?/dev/atrium-gpu|'
    r'(?:==|!=)\s*"/dev/atrium-gpu'
)
open_re = re.compile(
    r'(?:File::open|OpenOptions|libc::open|openat|fs::(?:read|write))[^;]*?/dev/atrium-gpu'
)

targets = []
for arg in sys.argv[1:]:
    if os.path.isfile(arg):
        targets.append(arg)
    elif os.path.isdir(arg):
        for dp, _dn, fn in os.walk(arg):
            for name in sorted(fn):
                if name.endswith(".rs"):
                    targets.append(os.path.join(dp, name))

for path in targets:
    raw = open(path, "r", encoding="utf-8").read()
    prod = strip_rust_comments_and_cfg_tests(raw)
    for line_no, line in enumerate(prod.splitlines(), 1):
        if "/dev/atrium-gpu" not in line:
            continue
        if open_re.search(line) or not guard_re.search(line):
            sys.stderr.write(f"forbidden /dev/atrium-gpu reference in {path}:{line_no}: {line.strip()}\n")
            sys.exit(1)
sys.exit(0)
PYEOF
    then
        _dev_ok=1
    fi
    if [ "$_t402_files" -eq 0 ]; then
        _rc=1; _hint="no ludus-render/tests/native_*.rs found"
    elif [ "$_rc" -eq 0 ] && e2e_assert_cargo_ran "$E2E_LOG_DIR/t4-02-nat.log" 3 && [ "$_dev_ok" -eq 1 ]; then
        _rc=0
    else
        _rc=1
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-02-dev.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-02-nat.log")
    fi
else
    _rc=1; _hint="native backend prerequisites missing (compiler/executor/native.rs)"
fi
e2e_record "T4-02" "workload: Full Multi-Feature Ludus Yard (Native Backend + AOT + Custom STAGE_ASSET + 0 GPU fds)" "$_rc" "$_hint"

# CHECK: T4-03
_rc=0; _hint=""
if e2e_require_crate "atrium-shader-cache" 2>"$E2E_LOG_DIR/t4-03-a.log" &&
   e2e_cargo_test "atrium-shader-cache" "$E2E_LOG_DIR/t4-03-a.log" &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t4-03-a.log" 5 &&
   e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t4-03-b.log" --lib -- cache_dir client_cache app_scope canonical_app open_client_cache &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t4-03-b.log" 1 &&
   e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t4-03-c.log" --lib -- tier3_rdna4::isa_cache &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t4-03-c.log" 4 &&
   e2e_cargo_test "aqueduct-gpu-host" "$E2E_LOG_DIR/t4-03-d.log" --test broker &&
   e2e_assert_cargo_ran "$E2E_LOG_DIR/t4-03-d.log" 1; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-03-d.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-03-c.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-03-b.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-03-a.log")
fi
e2e_record "T4-03" "workload: Cold->Warm Multi-Process Startup & Per-App Cache Isolation Lifecycle" "$_rc" "$_hint"

# CHECK: T4-04
_rc=0; _hint=""
if [ -n "$_exec_bin" ] &&
   python3 "$E2E_DIR/lib/wire_probe.py" --campaign executor-hostile --bin "$_exec_bin" --timeout 5 >"$E2E_LOG_DIR/t4-04.log" 2>&1 &&
   grep -q 'executor-hostile campaign: 12/12 passed' "$E2E_LOG_DIR/t4-04.log"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-04.log")
    [ -n "$_exec_bin" ] || _hint="atrium-gpu-native-executor binary unavailable"
fi
e2e_record "T4-04" "workload: Live Hostile-Worker Attack Campaign vs atrium-gpu-native-executor (12/12 clean rejections)" "$_rc" "$_hint"

# CHECK: T4-05
_rc=0; _hint=""
if [ -n "$_comp_bin" ] &&
   python3 "$E2E_DIR/lib/wire_probe.py" --campaign compiler-hostile --bin "$_comp_bin" --timeout 5 >"$E2E_LOG_DIR/t4-05.log" 2>&1 &&
   grep -q 'compiler-hostile campaign: 8/8 passed' "$E2E_LOG_DIR/t4-05.log"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-05.log")
    [ -n "$_comp_bin" ] || _hint="atrium-shader-compile binary unavailable"
fi
e2e_record "T4-05" "workload: Live Hostile-SPIR-V & Sandbox-Escape Campaign vs atrium-shader-compile (8/8 clean denials)" "$_rc" "$_hint"

# CHECK: T4-06
_rc=0; _hint=""
_t406_1036="$E2E_WORK/t406-gfx1036.aota"
_t406_12="$E2E_WORK/t406-gfx12.aota"
_t406_bad="$E2E_WORK/t406-tampered.aota"
if [ -n "$_comp_bin" ] && [ -n "$_exec_bin" ] &&
   e2e_timeout 120 sh "$E2E_ROOT/ludus-render/shaders/build.sh" >"$E2E_LOG_DIR/t4-06-spv.log" 2>&1 &&
   python3 "$E2E_DIR/lib/wire_probe.py" --check-spv-dir --dir "$E2E_ROOT/ludus-render/shaders" --expect-count 27 >"$E2E_LOG_DIR/t4-06-spvchk.log" 2>&1 &&
   e2e_timeout 180 "$_comp_bin" --aot-ludus --shaders "$E2E_ROOT/ludus-render/shaders" --out "$_t406_1036" --target gfx1036 >"$E2E_LOG_DIR/t4-06-1036.log" 2>&1 &&
   e2e_timeout 180 "$_comp_bin" --aot-ludus --shaders "$E2E_ROOT/ludus-render/shaders" --out "$_t406_12" --target gfx12 >"$E2E_LOG_DIR/t4-06-12.log" 2>&1 &&
   python3 "$E2E_DIR/lib/wire_probe.py" --verify-aota --file "$_t406_1036" --compare-distinct "$_t406_12" >"$E2E_LOG_DIR/t4-06-ver.log" 2>&1 &&
   python3 "$E2E_DIR/lib/wire_probe.py" --tamper-file --src "$_t406_1036" --dst "$_t406_bad" --mode flip_byte >/dev/null &&
   python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-aot --bin "$_exec_bin" --aot "$_t406_bad" --expect-fail 1 --timeout 5 >"$E2E_LOG_DIR/t4-06-rej.log" 2>&1 &&
   python3 "$E2E_DIR/lib/wire_probe.py" --probe-executor-aot --bin "$_exec_bin" --aot "$_t406_1036" --expect-fail 0 --timeout 5 >"$E2E_LOG_DIR/t4-06-ok.log" 2>&1; then
    _rc=0
else
    _rc=1
    if [ -z "$_comp_bin" ] || [ -z "$_exec_bin" ]; then
        _hint="atrium-shader-compile or atrium-gpu-native-executor binary unavailable"
    else
        _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-06-rej.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-06-ok.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-06-ver.log")
        [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-06-1036.log")
    fi
fi
e2e_record "T4-06" "workload: End-to-End GLSL->27 SPV->Dual-Target Distinct AOTA->Tamper Rejection->Live Executor Load" "$_rc" "$_hint"

# CHECK: T4-07
_rc=0; _hint=""
_ov="$E2E_ROOT/scripts/ludus-stage1-overdraw-check.sh"
if [ -f "$_ov" ] && e2e_require_lavapipe &&
   VK_ICD_FILENAMES="$E2E_VK_ICD" e2e_timeout 360 sh "$_ov" >"$E2E_LOG_DIR/t4-07.log" 2>&1 &&
   e2e_verify_gate_output "$E2E_LOG_DIR/t4-07.log" "*" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-07.log")
    [ -f "$_ov" ] || _hint="missing scripts/ludus-stage1-overdraw-check.sh"
fi
e2e_record "T4-07" "workload: Stage 1.1 Host Gate Run (scripts/ludus-stage1-overdraw-check.sh)" "$_rc" "$_hint"

# CHECK: T4-08
_rc=0; _hint=""
_ng="$E2E_ROOT/scripts/ludus-stage1-native-gate.sh"
if [ -f "$_ng" ] && e2e_require_lavapipe &&
   e2e_run_native_gate_host "$_ng" 420 "$E2E_LOG_DIR/t4-08.log" "$E2E_VK_ICD" &&
   e2e_verify_gate_output "$E2E_LOG_DIR/t4-08.log" "*" 1; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-08.log")
    [ -f "$_ng" ] || _hint="missing scripts/ludus-stage1-native-gate.sh"
fi
e2e_record "T4-08" "workload: Stage 1.3 Host Gate Run (scripts/ludus-stage1-native-gate.sh host mode)" "$_rc" "$_hint"

# CHECK: T4-09
_rc=0; _hint=""
if e2e_require_lavapipe &&
   VK_ICD_FILENAMES="$E2E_VK_ICD" e2e_timeout 900 sh "$E2E_ROOT/scripts/ludus-m1-check.sh" >"$E2E_LOG_DIR/t4-09-m1.log" 2>&1 &&
   e2e_verify_gate_output "$E2E_LOG_DIR/t4-09-m1.log" "ludus-m1" 31 &&
   VK_ICD_FILENAMES="$E2E_VK_ICD" e2e_timeout 420 sh "$E2E_ROOT/scripts/ludus-m2-check.sh" >"$E2E_LOG_DIR/t4-09-m2.log" 2>&1 &&
   e2e_verify_gate_output "$E2E_LOG_DIR/t4-09-m2.log" "ludus-m2" 22; then
    _rc=0
else
    _rc=1
    _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-09-m2.log")
    [ -n "$_hint" ] || _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-09-m1.log")
fi
# Restore plain 27-shader state (removes probe/ created by ludus-m1-check.sh).
sh "$E2E_ROOT/ludus-render/shaders/build.sh" >/dev/null 2>&1 || true
e2e_record "T4-09" "workload: Full Existing Ludus Regression Gates (ludus-m1-check.sh 31/31 + ludus-m2-check.sh 22/22)" "$_rc" "$_hint"

# CHECK: T4-10
_rc=0; _hint=""
if e2e_require_crate "atrium-shader-cache" 2>"$E2E_LOG_DIR/t4-10.log" &&
   e2e_require_crate "atrium-gpu-native-proto" 2>>"$E2E_LOG_DIR/t4-10.log" &&
   e2e_require_crate "atrium-shader-compile" 2>>"$E2E_LOG_DIR/t4-10.log" &&
   e2e_require_crate "atrium-gpu-native-executor" 2>>"$E2E_LOG_DIR/t4-10.log" &&
   e2e_check_forbidden_deps "atrium-shader-cache" "$FORBIDDEN_EXEC_DEPS" 2>>"$E2E_LOG_DIR/t4-10.log" &&
   e2e_check_forbidden_deps "atrium-gpu-native-proto" "$FORBIDDEN_EXEC_DEPS" 2>>"$E2E_LOG_DIR/t4-10.log" &&
   e2e_check_forbidden_deps "atrium-gpu-native-executor" "$FORBIDDEN_EXEC_DEPS" 2>>"$E2E_LOG_DIR/t4-10.log" &&
   grep -q '\[sysfil\.profiles\.shader-compiler\]' "$E2E_ROOT/etc/jaild.policy.toml" &&
   [ -f "$E2E_ROOT/aqueduct-gpu-host/bundles/org.atrium.aqueduct.gpu-native.toml" ] &&
   [ -f "$E2E_ROOT/aqueduct-gpu-host/bundles/org.atrium.shader-compile.toml" ] &&
   [ ! -e "$E2E_ROOT/atrium-gpu-fe" ] && [ ! -e "$E2E_ROOT/gpu-brokerd" ] && [ ! -e "$E2E_ROOT/atrium-compute" ] &&
   python3 - "$E2E_ROOT" >>"$E2E_LOG_DIR/t4-10.log" 2>&1 <<'PYEOF'
import os
import re
import sys

root = sys.argv[1]
crates = [
    "atrium-shader-cache",
    "atrium-gpu-native-proto",
    "atrium-shader-compile",
    "atrium-gpu-native-executor",
]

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

def strip_comments_and_strings_preserve_lines(src: str) -> str:
    """Replace // comments, /* */ comments, and string/char/byte literals with spaces (preserving newlines)."""
    n = len(src)
    out = []
    i = 0
    while i < n:
        c = src[i]
        if c == "/" and i + 1 < n and src[i + 1] == "/":
            out.append("  ")
            i += 2
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            continue
        if c == "/" and i + 1 < n and src[i + 1] == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1; out.append("  "); i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1; out.append("  "); i += 2
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue
        lit_end = skip_rust_lit(src, i)
        if lit_end > 0:
            for ch in src[i:lit_end]:
                out.append("\n" if ch == "\n" else " ")
            i = lit_end
            continue
        out.append(c)
        i += 1
    return "".join(out)

unsafe_re = re.compile(r"\bunsafe\s*(?:(?P<fn>(?:extern\s+)?fn\b)|(?P<other>\{|\bimpl\b|\bextern\b))")

for c in crates:
    src_dir = os.path.join(root, c, "src")
    if not os.path.isdir(src_dir):
        sys.stderr.write(f"missing {c}/src\n")
        sys.exit(1)
    for dp, _dn, fn in os.walk(src_dir):
        for name in sorted(fn):
            if not name.endswith(".rs"):
                continue
            p = os.path.join(dp, name)
            raw = open(p, "r", encoding="utf-8").read()
            orig_lines = raw.splitlines()
            masked = strip_comments_and_strings_preserve_lines(raw)
            for m in unsafe_re.finditer(masked):
                line_idx = masked.count("\n", 0, m.start())
                if m.group("fn"):
                    window = "\n".join(orig_lines[max(0, line_idx - 12):line_idx + 1])
                    if not re.search(r"SAFETY:|#\s*Safety\b", window):
                        sys.stderr.write(f"missing SAFETY: or # Safety doc near {p}:{line_idx + 1}\n")
                        sys.exit(1)
                else:
                    window = "\n".join(orig_lines[max(0, line_idx - 8):line_idx + 1])
                    if "SAFETY:" not in window:
                        sys.stderr.write(f"missing SAFETY: comment near {p}:{line_idx + 1}\n")
                        sys.exit(1)

# Verify docs/HANDOFF.md Wave 3 / F21-F25 update.
handoff_path = os.path.join(root, "docs", "HANDOFF.md")
if not os.path.isfile(handoff_path):
    sys.stderr.write("missing docs/HANDOFF.md\n")
    sys.exit(1)
handoff = open(handoff_path, "r", encoding="utf-8").read()
row = None
for line in handoff.splitlines():
    if line.startswith("| Native graphics & compute stack |"):
        row = line
        break
if not row:
    sys.stderr.write("missing 'Native graphics & compute stack' row in docs/HANDOFF.md\n")
    sys.exit(1)
if re.search(r"Launch\s+`?/teamwork`?\s+on", row):
    sys.stderr.write("docs/HANDOFF.md Native graphics row still has pre-Wave-1 placeholder\n")
    sys.exit(1)
for req in ("ludus-stage1-overdraw-check.sh", "ludus-jail-gate.sh", "ludus-stage1-native-gate.sh", "girivs-ubuntu"):
    if req not in row:
        sys.stderr.write(f"docs/HANDOFF.md Native graphics row missing required Wave 4 reference: {req}\n")
        sys.exit(1)
if "1.4" not in row and "25%" not in row:
    sys.stderr.write("docs/HANDOFF.md Native graphics row missing Wave 5 Step 1.4 conditional gate note\n")
    sys.exit(1)
for fab in (r"Wave 4\b[^|]*\b(passed|complete|green)\b", r"Gate 1\.3\b[^|]*\bpassed on (silicon|iGPU)\b"):
    if re.search(fab, row, re.IGNORECASE):
        sys.stderr.write(f"docs/HANDOFF.md Native graphics row claims fabricated Wave 4 silicon completion: {fab}\n")
        sys.exit(1)
sys.exit(0)
PYEOF
then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-10.log")
fi
e2e_record "T4-10" "workload: Full Track R Security, Dependency-Graph, Multiline SAFETY: Audit, Scope & HANDOFF.md Pipeline" "$_rc" "$_hint"

# CHECK: T4-11
_rc=0; _hint=""
if e2e_audit_licences "$E2E_LOG_DIR/t4-11-lic.log" 7 \
    atrium-shader-cache \
    atrium-gpu-native-proto \
    atrium-shader-compile \
    atrium-gpu-native-executor \
    ludus-render \
    aqueduct-gpu-host \
    portcullis &&
   e2e_cross_build amd64 "atrium-shader-cache" "$E2E_LOG_DIR/t4-11-a-cache.log" &&
   e2e_verify_freebsd_rlib "atrium-shader-cache" "x86_64-unknown-freebsd" "atrium_shader_cache" &&
   e2e_cross_build arm64 "atrium-shader-cache" "$E2E_LOG_DIR/t4-11-r-cache.log" &&
   e2e_verify_freebsd_rlib "atrium-shader-cache" "aarch64-unknown-freebsd" "atrium_shader_cache" &&
   e2e_cross_build amd64 "atrium-gpu-native-proto" "$E2E_LOG_DIR/t4-11-a-proto.log" &&
   e2e_verify_freebsd_rlib "atrium-gpu-native-proto" "x86_64-unknown-freebsd" "atrium_gpu_native_proto" &&
   e2e_cross_build arm64 "atrium-gpu-native-proto" "$E2E_LOG_DIR/t4-11-r-proto.log" &&
   e2e_verify_freebsd_rlib "atrium-gpu-native-proto" "aarch64-unknown-freebsd" "atrium_gpu_native_proto" &&
   e2e_cross_build amd64 "atrium-shader-compile" "$E2E_LOG_DIR/t4-11-a-comp.log" &&
   e2e_verify_freebsd_elf "atrium-shader-compile/target/x86_64-unknown-freebsd/release/atrium-shader-compile" "x86-64" &&
   e2e_cross_build arm64 "atrium-shader-compile" "$E2E_LOG_DIR/t4-11-r-comp.log" &&
   e2e_verify_freebsd_elf "atrium-shader-compile/target/aarch64-unknown-freebsd/release/atrium-shader-compile" "ARM aarch64" &&
   e2e_cross_build amd64 "atrium-gpu-native-executor" "$E2E_LOG_DIR/t4-11-a-exec.log" &&
   e2e_verify_freebsd_elf "atrium-gpu-native-executor/target/x86_64-unknown-freebsd/release/atrium-gpu-native-executor" "x86-64" &&
   e2e_cross_build arm64 "atrium-gpu-native-executor" "$E2E_LOG_DIR/t4-11-r-exec.log" &&
   e2e_verify_freebsd_elf "atrium-gpu-native-executor/target/aarch64-unknown-freebsd/release/atrium-gpu-native-executor" "ARM aarch64" &&
   e2e_cross_build amd64 "ludus-render" "$E2E_LOG_DIR/t4-11-a-ludus.log" --bin ludus-worker &&
   e2e_verify_freebsd_elf "ludus-render/target/x86_64-unknown-freebsd/release/ludus-worker" "x86-64" &&
   e2e_cross_build arm64 "ludus-render" "$E2E_LOG_DIR/t4-11-r-ludus.log" --bin ludus-worker &&
   e2e_verify_freebsd_elf "ludus-render/target/aarch64-unknown-freebsd/release/ludus-worker" "ARM aarch64" &&
   e2e_cross_build amd64 "aqueduct-gpu-host" "$E2E_LOG_DIR/t4-11-a-host.log" --bin aqueduct-gpu-host &&
   e2e_verify_freebsd_elf "aqueduct-gpu-host/target/x86_64-unknown-freebsd/release/aqueduct-gpu-host" "x86-64" &&
   e2e_cross_build arm64 "aqueduct-gpu-host" "$E2E_LOG_DIR/t4-11-r-host.log" --bin aqueduct-gpu-host &&
   e2e_verify_freebsd_elf "aqueduct-gpu-host/target/aarch64-unknown-freebsd/release/aqueduct-gpu-host" "ARM aarch64"; then
    _rc=0
else
    _rc=1; _hint=$(e2e_log_hint "$E2E_LOG_DIR/t4-11-lic.log")
    [ -n "$_hint" ] || _hint="dual-arch FreeBSD cross-build or licence audit failed"
fi
e2e_record "T4-11" "workload: Full Dual-Arch FreeBSD Release Packaging (12 builds) & Permissive Licence Compliance" "$_rc" "$_hint"

# CHECK: T4-12
_rc=0; _hint=""
_tracked_agents=$(git -C "$E2E_ROOT" ls-files .agents | wc -l | tr -d ' ')
_aota_in_repo=$(find "$E2E_ROOT" -maxdepth 4 -name '*.aota' ! -path '*/target/*' ! -path '*/.git/*' | wc -l | tr -d ' ')
_pyc_in_e2e=$(find "$E2E_DIR" -name '__pycache__' -o -name '*.pyc' | wc -l | tr -d ' ')
_probe_dir=0
[ -d "$E2E_ROOT/ludus-render/shaders/probe" ] && _probe_dir=1
if [ "$_tracked_agents" -eq 0 ] && [ "$_aota_in_repo" -eq 0 ] && [ "$_pyc_in_e2e" -eq 0 ] && [ "$_probe_dir" -eq 0 ]; then
    _rc=0
else
    _rc=1; _hint="tracked_agents=$_tracked_agents aota_in_repo=$_aota_in_repo pyc=$_pyc_in_e2e probe_dir=$_probe_dir"
fi
e2e_record "T4-12" "workload: Workspace Cleanliness & Zero-Pollution Verification (0 tracked .agents, 0 stray .aota/pyc/probe)" "$_rc" "$_hint"

ended=1
gate_end
