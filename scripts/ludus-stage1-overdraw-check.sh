#!/bin/sh
# Stage 1 Track A (Step 1.1) overdraw and GPU hardware timestamp gate.
#
# Usage:
#   sh scripts/ludus-stage1-overdraw-check.sh
#       Host mode (default): runs Step 1.1 integration tests + end-to-end A/B
#       lit-yard runs on the host Vulkan ICD (auto-selects Lavapipe if unset).
#       Software Vulkan timings are diagnostic only, NOT silicon product numbers.
#
#   sh scripts/ludus-stage1-overdraw-check.sh --silicon [--runs N] [--extent WxH] [--frames N] [--prebuilt-dir DIR] [--evidence-dir DIR] [--allow-busy]
#       Silicon Gate 1.1 mode: enforces quiet host (load <= 1.0), >= 3 alternating
#       A/B runs per arm on a real hardware adapter, positive-control timestamp
#       calibration, and evaluates the >= 25% hidden-fragment share threshold for
#       Step 1.4. With --prebuilt-dir DIR, uses host-cross-built binaries/assets
#       from DIR without invoking cargo inside a VM.
#
#   sh scripts/ludus-stage1-overdraw-check.sh --analyze-logs DIR [--allow-software]
#       Offline analysis of captured arm-off-*.log and arm-on-*.log files.
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"

mode=host
runs=${RUNS:-}
extent=${EXTENT:-}
frames=${FRAMES:-}
prebuilt_dir=${LUDUS_PREBUILT_DIR:-}
evidence_dir=${LUDUS_EVIDENCE_DIR:-}
allow_busy=0
allow_software=0
analyze_dir=

while [ $# -gt 0 ]; do
    case "$1" in
        --silicon)
            mode=silicon
            shift
            ;;
        --analyze-logs)
            [ $# -ge 2 ] || { echo "missing DIR for --analyze-logs" >&2; exit 2; }
            mode=analyze
            analyze_dir=$2
            shift 2
            ;;
        --runs)
            [ $# -ge 2 ] || { echo "missing N for --runs" >&2; exit 2; }
            runs=$2
            shift 2
            ;;
        --extent)
            [ $# -ge 2 ] || { echo "missing WxH for --extent" >&2; exit 2; }
            extent=$2
            shift 2
            ;;
        --frames)
            [ $# -ge 2 ] || { echo "missing N for --frames" >&2; exit 2; }
            frames=$2
            shift 2
            ;;
        --prebuilt-dir)
            [ $# -ge 2 ] || { echo "missing DIR for --prebuilt-dir" >&2; exit 2; }
            prebuilt_dir=$2
            shift 2
            ;;
        --evidence-dir)
            [ $# -ge 2 ] || { echo "missing DIR for --evidence-dir" >&2; exit 2; }
            evidence_dir=$2
            shift 2
            ;;
        --allow-busy)
            allow_busy=1
            shift
            ;;
        --allow-software)
            allow_software=1
            shift
            ;;
        -h|--help)
            sed -n '2,20p' "$0"
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            exit 2
            ;;
    esac
done

check_uint() {
    case "$2" in
        ''|*[!0-9]*) echo "$1 must be a non-negative integer" >&2; exit 2 ;;
    esac
}

check_pos_uint() {
    check_uint "$1" "$2"
    if [ "$2" -lt 1 ]; then
        echo "$1 must be >= 1 (got $2)" >&2
        exit 2
    fi
}

check_extent() {
    val=$1
    case "$val" in
        *x*x*|''|x*|*x)
            echo "EXTENT must be <W>x<H> with positive integers (got '$val')" >&2
            exit 2
            ;;
        *x*)
            w=${val%x*}
            h=${val#*x}
            case "$w$h" in
                ''|*[!0-9]*)
                    echo "EXTENT must be <W>x<H> with positive integers (got '$val')" >&2
                    exit 2
                    ;;
            esac
            if [ -z "$w" ] || [ -z "$h" ] || [ "$w" -lt 1 ] || [ "$h" -lt 1 ]; then
                echo "EXTENT must be <W>x<H> with positive integers (got '$val')" >&2
                exit 2
            fi
            ;;
        *)
            echo "EXTENT must be <W>x<H> with positive integers (got '$val')" >&2
            exit 2
            ;;
    esac
}

# Embedded analyzer shared by host, --silicon, and --analyze-logs modes.
analyze_logs_py() {
    python3 - "$@" <<'PY'
import glob
import math
import os
import re
import statistics
import sys

mode = sys.argv[1]
log_dir = sys.argv[2]
allow_software = sys.argv[3] == "1"

RE_ADAPTER = re.compile(r"ludus-worker: adapter:\s*(.+)$")
RE_PREPASS = re.compile(r"ludus-worker: depth-prepass:\s*(on|off)\b")
RE_TS_META = re.compile(
    r"ludus-worker: gpu-timestamps valid_bits (\d+) period_ns ([0-9.eE+-]+) calibration_ratio ([0-9.eE+-]+|none)\b"
)
RE_CPU_PARTS = re.compile(
    r"ludus-worker: parts-us "
    r"shadow (\d+) median (\d+) p10 (\d+) p90 (\d+) "
    r"scene (\d+) median (\d+) p10 (\d+) p90 (\d+) "
    r"copy (\d+) median (\d+) p10 (\d+) p90 (\d+) "
    r"read (\d+) median (\d+) p10 (\d+) p90 (\d+)"
)
RE_GPU_PARTS = re.compile(
    r"ludus-worker: gpu-parts-us "
    r"shadow (\d+) median (\d+) p10 (\d+) p90 (\d+) "
    r"depth-prepass (\d+) median (\d+) p10 (\d+) p90 (\d+) "
    r"scene-colour (\d+) median (\d+) p10 (\d+) p90 (\d+) "
    r"show (\d+) median (\d+) p10 (\d+) p90 (\d+)"
)
SOFTWARE_TOKENS = ("llvmpipe", "lavapipe", "swiftshader", "softpipe", "(cpu:", "(cpu)")

def parse_float(text):
    try:
        v = float(text)
    except ValueError:
        return None
    return v if math.isfinite(v) else None

def parse_log(path):
    rec = {
        "path": path,
        "adapter": None,
        "prepass": None,
        "prepass_conflict": False,
        "valid_bits": None,
        "period_ns": None,
        "cal_ratio": None,
        "cpu": None,
        "cpu_bad": False,
        "gpu": None,
        "gpu_unavail": False,
        "gpu_bad": False,
    }
    with open(path, "r", encoding="utf-8", errors="replace") as f:
        for line in f:
            line = line.rstrip("\n")
            m = RE_ADAPTER.search(line)
            if m:
                rec["adapter"] = m.group(1).strip()
            m = RE_PREPASS.search(line)
            if m:
                val = m.group(1)
                if rec["prepass"] is not None and rec["prepass"] != val:
                    rec["prepass_conflict"] = True
                rec["prepass"] = val
            m = RE_TS_META.search(line)
            if m:
                rec["valid_bits"] = int(m.group(1))
                rec["period_ns"] = parse_float(m.group(2))
                rec["cal_ratio"] = None if m.group(3) == "none" else parse_float(m.group(3))
            if "ludus-worker: parts-us " in line:
                m = RE_CPU_PARTS.search(line)
                if m:
                    vals = [int(x) for x in m.groups()]
                    rec["cpu"] = {
                        "shadow": vals[0:4],
                        "scene": vals[4:8],
                        "copy": vals[8:12],
                        "read": vals[12:16],
                    }
                else:
                    rec["cpu_bad"] = True
            if "ludus-worker: gpu-parts-us" in line:
                if "ludus-worker: gpu-parts-us unavailable" in line:
                    rec["gpu_unavail"] = True
                else:
                    m = RE_GPU_PARTS.search(line)
                    if m:
                        vals = [int(x) for x in m.groups()]
                        rec["gpu"] = {
                            "shadow": vals[0:4],
                            "depth_prepass": vals[4:8],
                            "scene_colour": vals[8:12],
                            "show": vals[12:16],
                        }
                    else:
                        rec["gpu_bad"] = True
    return rec

off_paths = [p for p in sorted(glob.glob(os.path.join(log_dir, "arm-off-*.log"))) if os.path.isfile(p)]
on_paths = [p for p in sorted(glob.glob(os.path.join(log_dir, "arm-on-*.log"))) if os.path.isfile(p)]
off_recs = [parse_log(p) for p in off_paths]
on_recs = [parse_log(p) for p in on_paths]

if mode == "check-hw":
    all_recs = off_recs + on_recs
    if not all_recs:
        print("no logs found for adapter check", file=sys.stderr)
        sys.exit(1)
    adapters = set()
    for r in all_recs:
        raw = r["adapter"] or ""
        name = raw.lower()
        if not name:
            print(f"{r['path']}: missing adapter line", file=sys.stderr)
            sys.exit(1)
        if not allow_software and any(tok in name for tok in SOFTWARE_TOKENS):
            print(f"{r['path']}: software adapter rejected: {raw}", file=sys.stderr)
            sys.exit(1)
        adapters.add(raw)
    if len(adapters) != 1:
        listed = ", ".join(sorted(adapters))
        print(f"inconsistent adapters across runs: {listed}", file=sys.stderr)
        sys.exit(1)
    print(f"adapter={all_recs[0]['adapter']}")
    sys.exit(0)

if mode == "check-cal":
    all_recs = off_recs + on_recs
    if not all_recs:
        print("no logs found for calibration check", file=sys.stderr)
        sys.exit(1)
    ratios = []
    for r in all_recs:
        valid_bits = r["valid_bits"]
        period_ns = r["period_ns"]
        ratio = r["cal_ratio"]
        if valid_bits is None or valid_bits <= 0 or period_ns is None or period_ns <= 0.0:
            print(
                f"{r['path']}: invalid gpu-timestamps metadata (valid_bits={valid_bits}, period_ns={period_ns})",
                file=sys.stderr,
            )
            sys.exit(1)
        if ratio is None or not math.isfinite(ratio) or not (0.5 <= ratio <= 2.0):
            print(f"{r['path']}: calibration_ratio={ratio} outside [0.5, 2.0]", file=sys.stderr)
            sys.exit(1)
        ratios.append(ratio)
    print(f"calibration_ratio_median={statistics.median(ratios):.4f}")
    sys.exit(0)

# Report & verdict mode ("host" or "silicon")
if not off_recs or not on_recs:
    print("missing arm-off or arm-on logs", file=sys.stderr)
    sys.exit(1)

all_recs = off_recs + on_recs

# Enforce arm label integrity on every log (catches swapped or missing labels).
for expected, group in (("off", off_recs), ("on", on_recs)):
    for r in group:
        if r["prepass_conflict"] or r["prepass"] != expected:
            print(
                f"{r['path']}: expected depth-prepass: {expected}, got {r['prepass']!r}"
                + (" (conflicting lines)" if r["prepass_conflict"] else ""),
                file=sys.stderr,
            )
            sys.exit(1)

# Enforce valid CPU parts-us lines cleanly (never crash with StatisticsError/TypeError).
for r in all_recs:
    if r["cpu"] is None or r["cpu_bad"]:
        print(f"{r['path']}: missing or malformed parts-us line", file=sys.stderr)
        sys.exit(1)

adapter = off_recs[0]["adapter"] or "unknown"
have_gpu = all(r["gpu"] is not None and not r["gpu_unavail"] and not r["gpu_bad"] for r in all_recs)

if mode != "host":
    bad_gpu = [
        r["path"] for r in all_recs
        if r["gpu"] is None or r["gpu_unavail"] or r["gpu_bad"]
    ]
    if bad_gpu:
        print(
            "silicon/analyze mode requires valid gpu-parts-us in every log "
            f"(missing/unavailable/corrupt in: {', '.join(bad_gpu)})",
            file=sys.stderr,
        )
        sys.exit(1)
    for r in all_recs:
        if r["gpu"]["scene_colour"][0] <= 0:
            print(
                f"{r['path']}: gpu-parts-us scene-colour sample count must be > 0 (got {r['gpu']['scene_colour'][0]})",
                file=sys.stderr,
            )
            sys.exit(1)
    for r in off_recs:
        if r["gpu"]["depth_prepass"][0] != 0:
            print(
                f"{r['path']}: arm-off log must have depth-prepass sample count == 0 (got {r['gpu']['depth_prepass'][0]})",
                file=sys.stderr,
            )
            sys.exit(1)
    for r in on_recs:
        if r["gpu"]["depth_prepass"][0] <= 0:
            print(
                f"{r['path']}: arm-on log must have depth-prepass sample count > 0 (got {r['gpu']['depth_prepass'][0]})",
                file=sys.stderr,
            )
            sys.exit(1)

if have_gpu:
    scene_no_prepass = statistics.median(r["gpu"]["scene_colour"][1] for r in off_recs)
    depth_prepass_us = statistics.median(r["gpu"]["depth_prepass"][1] for r in on_recs)
    colour_with_prepass = statistics.median(r["gpu"]["scene_colour"][1] for r in on_recs)
    shadow_off_us = statistics.median(r["gpu"]["shadow"][1] for r in off_recs)
    show_off_us = statistics.median(r["gpu"]["show"][1] for r in off_recs)
    source = "GPU hardware timestamps (gpu-parts-us)"
else:
    scene_no_prepass = statistics.median(r["cpu"]["scene"][1] for r in off_recs)
    depth_prepass_us = 0.0
    colour_with_prepass = statistics.median(r["cpu"]["scene"][1] for r in on_recs)
    shadow_off_us = statistics.median(r["cpu"]["shadow"][1] for r in off_recs)
    show_off_us = 0.0
    source = "CPU wall-clock fallback (host diagnostic only; gpu-parts-us unavailable)"

cpu_scene_off = statistics.median(r["cpu"]["scene"][1] for r in off_recs)
cpu_scene_on = statistics.median(r["cpu"]["scene"][1] for r in on_recs)
cal_ratios = [r["cal_ratio"] for r in all_recs if r["cal_ratio"] is not None]
cal_med = statistics.median(cal_ratios) if cal_ratios else None

if mode != "host" and scene_no_prepass <= 0.0:
    print(f"degenerate scene_no_prepass <= 0 us ({scene_no_prepass})", file=sys.stderr)
    sys.exit(1)

net_scene_us = depth_prepass_us + colour_with_prepass
if scene_no_prepass > 0:
    hidden_share_pct = ((scene_no_prepass - colour_with_prepass) / scene_no_prepass) * 100.0
    net_speedup_pct = ((scene_no_prepass - net_scene_us) / scene_no_prepass) * 100.0
else:
    hidden_share_pct = 0.0
    net_speedup_pct = 0.0

if mode == "host":
    print("========================================================================")
    print("[HOST / SOFTWARE VULKAN — TIMINGS ARE DIAGNOSTIC ONLY, NOT SILICON")
    print(" PRODUCT NUMBERS; Step 1.4 unlock requires --silicon on quiet iGPU]")
    print("========================================================================")
else:
    print("========================================================================")
    print("Gate 1.1 Silicon Overdraw & Hardware Timestamp Summary")
    print("========================================================================")

print(f"Adapter                  : {adapter}")
print(f"Timing source            : {source}")
print(f"Runs per arm             : off={len(off_recs)}, on={len(on_recs)}")
if cal_med is not None:
    print(f"Calibration ratio median : {cal_med:.4f} (gpu_ns / cpu_monotonic_ns)")
print(f"Shadow GPU median        : {shadow_off_us:.1f} us")
print(f"Show GPU median          : {show_off_us:.1f} us")
print(f"Scene (no pre-pass)      : {scene_no_prepass:.1f} us (CPU median {cpu_scene_off:.1f} us)")
print(f"Depth pre-pass           : {depth_prepass_us:.1f} us")
print(f"Scene colour (w/prepass) : {colour_with_prepass:.1f} us (CPU median {cpu_scene_on:.1f} us)")
print(f"Net prepass+colour       : {net_scene_us:.1f} us (delta {net_speedup_pct:+.1f}%)")
if have_gpu:
    print(f"CPU-GPU scene overhead   : {cpu_scene_off - scene_no_prepass:+.1f} us (off), {cpu_scene_on - net_scene_us:+.1f} us (on)")
print(f"Hidden-fragment share    : {hidden_share_pct:.1f}%")

if mode == "host":
    print("Decision                 : DIAGNOSTIC ONLY (run --silicon on quiet iGPU)")
else:
    if net_scene_us < scene_no_prepass:
        print("Decision 1 (Depth pre-pass): ADOPT depth pre-pass (net faster)")
    else:
        print("Decision 1 (Depth pre-pass): KEEP SINGLE-PASS FORWARD (pre-pass not faster)")
    if hidden_share_pct >= 25.0:
        print("Decision 2 (Step 1.4 D3)   : STEP 1.4 UNLOCKED (hidden_fragment_share >= 25.0%)")
    else:
        print("Decision 2 (Step 1.4 D3)   : STEP 1.4 NOT UNLOCKED (hidden_fragment_share < 25.0% — stay on forward rendering)")
PY
}

if [ "$mode" = "analyze" ]; then
    [ -d "$analyze_dir" ] || { echo "directory not found: $analyze_dir" >&2; exit 2; }
    gate_begin ludus-stage1-overdraw-analyze 5
    off_count=$(find "$analyze_dir" -maxdepth 1 -type f -name 'arm-off-*.log' | wc -l | tr -d ' ')
    on_count=$(find "$analyze_dir" -maxdepth 1 -type f -name 'arm-on-*.log' | wc -l | tr -d ' ')
    if [ "$off_count" -ge 3 ]; then
        ok "at least 3 arm-off logs present ($off_count)"
    else
        bad "at least 3 arm-off logs present (found $off_count)"
    fi
    if [ "$on_count" -ge 3 ]; then
        ok "at least 3 arm-on logs present ($on_count)"
    else
        bad "at least 3 arm-on logs present (found $on_count)"
    fi
    if analyze_logs_py check-hw "$analyze_dir" "$allow_software"; then
        ok "adapter check passed"
    else
        bad "adapter check failed (missing, mixed, or software adapter)"
    fi
    if analyze_logs_py check-cal "$analyze_dir" "$allow_software"; then
        ok "positive-control GPU timestamp calibration ratio within [0.5, 2.0]"
    else
        bad "positive-control GPU timestamp calibration ratio outside [0.5, 2.0]"
    fi
    if analyze_logs_py silicon "$analyze_dir" "$allow_software"; then
        ok "overdraw share and Gate 1.1 verdict computed"
    else
        bad "failed to compute overdraw share"
    fi
    gate_end
    exit 0
fi

yard_bin="$root/ludus-yard/target/release/ludus-yard"
worker_bin="$root/ludus-render/target/release/ludus-worker"
shaders_dir="$root/ludus-render/shaders"
bundle_dir=
overdraw_test_bin=

write_yard_input() {
    work_dir=$1
    frames_n=$2
    if [ "$frames_n" -gt 12 ]; then
        printf '5 press right\n%s release right\n' $((frames_n - 5)) >"$work_dir/input"
    else
        printf '1 press right\n' >"$work_dir/input"
    fi
}

cook_and_build() {
    work_dir=$1
    frames_n=$2
    if [ -n "$prebuilt_dir" ]; then
        yard_bin="$prebuilt_dir/bin/ludus-yard"
        worker_bin="$prebuilt_dir/bin/ludus-worker"
        shaders_dir="$prebuilt_dir/shaders"
        bundle_dir="$prebuilt_dir/bundle-lit"
        overdraw_test_bin="$prebuilt_dir/bin/ludus-stage1-overdraw-test"
        [ -x "$yard_bin" ] || { echo "missing prebuilt ludus-yard: $yard_bin" >&2; return 1; }
        [ -x "$worker_bin" ] || { echo "missing prebuilt ludus-worker: $worker_bin" >&2; return 1; }
        [ -d "$shaders_dir" ] && [ -f "$shaders_dir/scene.vert.spv" ] || { echo "missing prebuilt shaders: $shaders_dir" >&2; return 1; }
        [ -d "$bundle_dir" ] && [ -f "$bundle_dir/scene.ludus" ] || { echo "missing prebuilt lit bundle: $bundle_dir" >&2; return 1; }
        [ -x "$overdraw_test_bin" ] || { echo "missing prebuilt stage1_overdraw test binary: $overdraw_test_bin" >&2; return 1; }
        write_yard_input "$work_dir" "$frames_n"
        return 0
    fi
    sh "$root/ludus-render/shaders/build.sh" || return 1
    for crate in ludus-cook ludus-render ludus-yard; do
        (cd "$root/$crate" && cargo build --locked --release 2>&1) >"$work_dir/build-$crate.log" || {
            grep -E '^error' -A8 "$work_dir/build-$crate.log" | head -30 >&2
            return 1
        }
    done
    mkdir -p "$work_dir/source"
    python3 "$root/ludus-cook/fixtures/make-yard.py" "$work_dir/source" --figure --fountain --toon --lit >/dev/null || return 1
    "$root/ludus-cook/target/release/ludus-cook" "$work_dir/source/yard.gltf" "$work_dir/bundle" >/dev/null || return 1
    bundle_dir="$work_dir/bundle"
    write_yard_input "$work_dir" "$frames_n"
}

run_yard_arm() {
    work_dir=$1
    arm_name=$2
    prepass_val=$3
    extent_val=$4
    frames_val=$5
    log_path=$6
    LUDUS_BACKEND=vulkan LUDUS_TIME_PARTS=1 LUDUS_DEPTH_PREPASS="$prepass_val" \
        "$yard_bin" \
        --bundle "$bundle_dir" \
        --worker "$worker_bin" \
        --shaders "$shaders_dir" \
        --frames "$frames_val" \
        --extent "$extent_val" \
        --input "$work_dir/input" >"$log_path.out" 2>"$log_path" || return 1
    grep -q "ludus-worker: depth-prepass: $arm_name" "$log_path" || return 1
    grep -q "ludus-worker: parts-us " "$log_path" || return 1
    if [ "$mode" = "silicon" ]; then
        grep -q "ludus-worker: gpu-parts-us shadow " "$log_path" || return 1
    else
        case "${LUDUS_VK_DEVICE:-}" in
            *atrium-vk-icd*|*cpu*)
                grep -q "ludus-worker: gpu-parts-us " "$log_path" || return 1
                ;;
            *)
                grep -q "ludus-worker: gpu-parts-us shadow " "$log_path" || return 1
                ;;
        esac
    fi
}

# Validate a caller-supplied or auto-selected VK_ICD_FILENAMES value before
# running builds or integration tests so invalid/unusable ICDs fail fast (<1s,
# rc=1, zero panics).
validate_vk_icd_env() {
    if [ -z "$VK_ICD_FILENAMES" ]; then
        gate_abort "FAIL: VK_ICD_FILENAMES is set but empty"
    fi
    if ! icd_msg=$(python3 - "$VK_ICD_FILENAMES" <<'PY'
import json
import os
import shutil
import subprocess
import sys

raw = sys.argv[1]
entries = [p for p in raw.split(":") if p]
if not entries:
    print("VK_ICD_FILENAMES is empty")
    sys.exit(1)

for p in entries:
    if not os.path.isfile(p):
        print(f"ICD manifest missing: {p}")
        sys.exit(1)
    try:
        with open(p, "r", encoding="utf-8") as fh:
            data = json.load(fh)
    except Exception as exc:
        print(f"ICD manifest unreadable or invalid JSON ({p}): {exc}")
        sys.exit(1)
    if not isinstance(data, dict):
        print(f"ICD manifest root must be a JSON object: {p}")
        sys.exit(1)
    icd = data.get("ICD")
    if not isinstance(icd, dict):
        print(f"ICD manifest missing ICD object: {p}")
        sys.exit(1)
    lib_path = icd.get("library_path")
    if not isinstance(lib_path, str) or not lib_path.strip():
        print(f"ICD manifest missing library_path: {p}")
        sys.exit(1)
    if "/" in lib_path:
        resolved = lib_path if os.path.isabs(lib_path) else os.path.normpath(os.path.join(os.path.dirname(p), lib_path))
        if not os.path.isfile(resolved):
            print(f"ICD library_path missing: {resolved}")
            sys.exit(1)

if shutil.which("vulkaninfo"):
    env = dict(os.environ)
    env["VK_ICD_FILENAMES"] = raw
    try:
        proc = subprocess.run(
            ["vulkaninfo", "--summary"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=15,
            env=env,
        )
    except (subprocess.TimeoutExpired, OSError) as exc:
        print(f"vulkaninfo --summary execution failed: {exc}")
        sys.exit(1)
    if proc.returncode != 0 or ("deviceName" not in proc.stdout and "GPU" not in proc.stdout):
        detail = (proc.stderr or proc.stdout).strip().splitlines()[:2]
        print(f"vulkaninfo --summary failed (rc={proc.returncode}): {' | '.join(detail)}")
        sys.exit(1)

print("ok")
PY
    ); then
        gate_abort "FAIL: invalid or unusable Vulkan ICD ($VK_ICD_FILENAMES): $icd_msg"
    fi
}

preflight_vk_icd() {
    if [ -z "${VK_ICD_FILENAMES+x}" ]; then
        if [ -f /usr/share/vulkan/icd.d/lvp_icd.json ]; then
            VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json
            export VK_ICD_FILENAMES
        else
            gate_abort "FAIL: no Vulkan ICD found (set VK_ICD_FILENAMES or install Lavapipe at /usr/share/vulkan/icd.d/lvp_icd.json)"
        fi
    fi
    validate_vk_icd_env
}

if [ "$mode" = "host" ]; then
    extent=${extent:-640x360}
    frames=${frames:-20}
    check_extent "$extent"
    check_pos_uint FRAMES "$frames"
    preflight_vk_icd
    gate_begin ludus-stage1-overdraw-host 11
    work=$(mktemp -d "${TMPDIR:-/tmp}/ludus-stage1-overdraw.XXXXXX")
    trap 'rm -rf "$work"' EXIT

    if sh "$root/ludus-render/shaders/build.sh"; then
        ok "shaders compiled"
    else
        bad "shaders compiled"
    fi

    test_log="$work/stage1-overdraw-tests.log"
    if (cd "$root/ludus-render" && cargo test --locked --release --test stage1_overdraw -- --nocapture --test-threads=1 2>&1) >"$test_log"; then
        ok "stage1_overdraw integration tests pass"
    else
        grep -E 'FAILED|panicked|^error' -A6 "$test_log" | head -30 >&2
        bad "stage1_overdraw integration tests pass"
    fi

    ran_one() {
        desc=$1
        tname=$2
        if awk -v name="$tname" '
            index($0, "test " name " ...") || index($0, "::" name " ...") { open = 1 }
            open && /(^| )ok$/ { found = 1; exit }
            open && /(^| )FAILED$/ { exit }
            END { exit !found }' "$test_log"
        then
            ok "$desc"
        else
            bad "$desc"
        fi
    }
    ran_one "reconcile: depth pre-pass A/B parity test ran ok" \
        "depth_prepass_matches_forward_across_all_surface_kinds"
    ran_one "reconcile: depth pre-pass pipeline validation test ran ok" \
        "depth_prepass_pipeline_validation_rejects_invalid_combinations"
    ran_one "reconcile: GPU timestamps + degradation test ran ok" \
        "gpu_timestamps_measure_each_pass_and_calibrate_or_degrade_cleanly"
    ran_one "reconcile: ludus-worker CLI/env depth-prepass & gpu-parts-us test ran ok" \
        "worker_cli_and_env_toggle_depth_prepass_and_log_gpu_parts"

    case "${LUDUS_VK_DEVICE:-}" in
        *atrium-vk-icd*|*cpu*)
            if grep -q 'stage1-gpu-timestamps: unavailable' "$test_log"; then
                ok "positive control: GPU timestamps degrade cleanly on CPU driver"
            else
                bad "positive control: expected stage1-gpu-timestamps: unavailable"
            fi
            ;;
        *)
            if grep -q 'stage1-gpu-timestamps: active ' "$test_log"; then
                ok "positive control: GPU timestamps active on host Vulkan adapter"
            else
                bad "positive control: GPU timestamps active on host Vulkan adapter"
            fi
            ;;
    esac

    if cook_and_build "$work" "$frames"; then
        ok "ludus-cook, ludus-render, and ludus-yard built and lit yard cooked"
    else
        bad "ludus-cook, ludus-render, and ludus-yard built and lit yard cooked"
    fi

    if run_yard_arm "$work" off 0 "$extent" "$frames" "$work/arm-off-1.log"; then
        ok "end-to-end lit yard arm A (depth-prepass off) ran and logged parts-us + gpu-parts-us"
    else
        tail -15 "$work/arm-off-1.log" >&2 || true
        bad "end-to-end lit yard arm A (depth-prepass off) ran and logged parts-us + gpu-parts-us"
    fi

    if run_yard_arm "$work" on 1 "$extent" "$frames" "$work/arm-on-1.log"; then
        ok "end-to-end lit yard arm B (depth-prepass on) ran and logged parts-us + gpu-parts-us"
    else
        tail -15 "$work/arm-on-1.log" >&2 || true
        bad "end-to-end lit yard arm B (depth-prepass on) ran and logged parts-us + gpu-parts-us"
    fi

    if analyze_logs_py host "$work" 1; then
        ok "host overdraw analyzer parsed both arms cleanly"
    else
        bad "host overdraw analyzer failed"
    fi
    gate_end
    exit 0
fi

# Silicon Gate 1.1 mode
runs=${runs:-3}
extent=${extent:-1920x1080}
frames=${frames:-600}
check_uint RUNS "$runs"
check_pos_uint FRAMES "$frames"
check_extent "$extent"
[ "$runs" -ge 3 ] || { echo "--silicon requires RUNS >= 3 (got $runs)" >&2; exit 2; }
if [ -n "$prebuilt_dir" ] && [ ! -d "$prebuilt_dir" ]; then
    echo "--prebuilt-dir does not exist: $prebuilt_dir" >&2
    exit 2
fi

gate_begin ludus-stage1-overdraw-silicon $((6 + 2 * runs))
keep_work=0
if [ -n "$evidence_dir" ]; then
    mkdir -p "$evidence_dir"
    work=$evidence_dir
    keep_work=1
else
    work=$(mktemp -d "${TMPDIR:-/tmp}/ludus-stage1-silicon.XXXXXX")
fi
vk_mux_pid=
cleanup_silicon_overdraw() {
    if [ -n "${vk_mux_pid:-}" ]; then
        kill "$vk_mux_pid" 2>/dev/null || true
        wait "$vk_mux_pid" 2>/dev/null || true
        vk_mux_pid=
    fi
    if [ "$keep_work" -eq 0 ]; then
        rm -rf "$work"
    fi
}
trap cleanup_silicon_overdraw EXIT INT TERM

# When --prebuilt-dir ships Atrium's Vulkan ICD + rdna4-direct executor + gpu-mint-exec
# and the caller did not configure VK_ICD_FILENAMES externally, stand up the serialized
# per-session GPU mint mux so each Vulkan run acquires and releases the iGPU cleanly.
if [ -n "$prebuilt_dir" ] && [ -z "${VK_ICD_FILENAMES+x}" ] \
    && [ -f "$prebuilt_dir/lib/libatrium_vk_icd.so" ] \
    && [ -x "$prebuilt_dir/bin/aqueduct-gpu-host" ] \
    && [ -x "$prebuilt_dir/bin/gpu-mint-exec" ] \
    && [ -x "$prebuilt_dir/bin/gpu-mint-mux" ]; then
    mkdir -p "$work/run" "$work/vk-cache"
    chmod 0700 "$work/run" "$work/vk-cache"
    vk_sock="$work/run/vk-gpu.sock"
    vk_ready="$work/run/vk-mux.ready"
    "$prebuilt_dir/bin/gpu-mint-mux" \
        --mint-exec "$prebuilt_dir/bin/gpu-mint-exec" \
        --vk-sock "$vk_sock" \
        --vk-exec "$prebuilt_dir/bin/aqueduct-gpu-host" \
        --vk-cache-dir "$work/vk-cache" \
        --log "$work/vk-mux.log" \
        --ready-file "$vk_ready" &
    vk_mux_pid=$!
    wait_i=0
    while [ ! -f "$vk_ready" ] && [ "$wait_i" -lt 200 ]; do
        kill -0 "$vk_mux_pid" 2>/dev/null || break
        sleep 0.05
        wait_i=$((wait_i + 1))
    done
    [ -S "$vk_sock" ] || gate_abort "prebuilt Atrium Vulkan ICD mux failed to start (see $work/vk-mux.log)"
    printf '{"file_format_version": "1.0.0", "ICD": {"library_path": "%s/lib/libatrium_vk_icd.so", "api_version": "1.3.0"}}\n' \
        "$prebuilt_dir" >"$work/run/atrium_icd.json"
    VK_ICD_FILENAMES="$work/run/atrium_icd.json"
    ATRIUM_VK_ICD_SOCKET="$vk_sock"
    export VK_ICD_FILENAMES ATRIUM_VK_ICD_SOCKET
fi
if [ -n "${VK_ICD_FILENAMES+x}" ]; then
    validate_vk_icd_env
fi

if [ "$allow_busy" -eq 1 ]; then
    ok "host quiet check bypassed via --allow-busy"
else
    load1=
    if [ -r /proc/loadavg ]; then
        load1=$(awk '{ print $1 }' /proc/loadavg)
    elif command -v sysctl >/dev/null 2>&1; then
        load1=$(sysctl -n vm.loadavg 2>/dev/null | awk '{ gsub(/[{}]/, ""); print $1 }')
    fi
    if [ -n "$load1" ] && awk -v l="$load1" 'BEGIN { exit !(l + 0 <= 1.0) }'; then
        ok "host load is quiet (1-min load $load1 <= 1.0)"
    else
        bad "host load is quiet (1-min load '${load1:-unknown}' > 1.0; use --allow-busy to override)"
    fi
fi

if cook_and_build "$work" "$frames"; then
    ok "shaders compiled, binaries built, and lit yard cooked"
else
    bad "shaders compiled, binaries built, and lit yard cooked"
fi

r=1
while [ "$r" -le "$runs" ]; do
    if run_yard_arm "$work" off 0 "$extent" "$frames" "$work/arm-off-$r.log"; then
        ok "silicon run $r arm A (depth-prepass off) completed"
    else
        tail -15 "$work/arm-off-$r.log" >&2 || true
        bad "silicon run $r arm A (depth-prepass off) completed"
    fi
    if run_yard_arm "$work" on 1 "$extent" "$frames" "$work/arm-on-$r.log"; then
        ok "silicon run $r arm B (depth-prepass on) completed"
    else
        tail -15 "$work/arm-on-$r.log" >&2 || true
        bad "silicon run $r arm B (depth-prepass on) completed"
    fi
    r=$((r + 1))
done

if analyze_logs_py check-hw "$work" 0; then
    ok "hardware adapter verified (single non-software adapter across all runs)"
else
    bad "hardware adapter verified (missing, mixed, or software adapter)"
fi

if analyze_logs_py check-cal "$work" 0; then
    ok "positive-control GPU timestamp calibration ratio within [0.5, 2.0]"
else
    bad "positive-control GPU timestamp calibration ratio outside [0.5, 2.0]"
fi

if [ -n "$prebuilt_dir" ]; then
    if LUDUS_SHADERS="$shaders_dir" "$overdraw_test_bin" \
        depth_prepass_matches_forward_across_all_surface_kinds --exact --test-threads=1 >"$work/parity.log" 2>&1 \
        && grep -q "test result: ok\. 1 passed; 0 failed" "$work/parity.log"; then
        ok "A/B depth pre-pass pixel parity check passed"
    else
        tail -20 "$work/parity.log" >&2 || true
        bad "A/B depth pre-pass pixel parity check passed"
    fi
else
    if (cd "$root/ludus-render" && cargo test --locked --release --test stage1_overdraw depth_prepass_matches_forward_across_all_surface_kinds -- --test-threads=1 >"$work/parity.log" 2>&1); then
        ok "A/B depth pre-pass pixel parity check passed"
    else
        tail -20 "$work/parity.log" >&2 || true
        bad "A/B depth pre-pass pixel parity check passed"
    fi
fi

if analyze_logs_py silicon "$work" 0; then
    ok "Gate 1.1 overdraw metrics computed across >= 3 alternating runs/arm"
else
    bad "Gate 1.1 overdraw metrics computed across >= 3 alternating runs/arm"
fi

gate_end
