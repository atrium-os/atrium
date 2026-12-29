#!/bin/sh
# Stage 1 Track E (Step 1.3 / Decision D8) alternating-arm Native vs. Vulkan gate.
#
# Usage:
#   sh scripts/ludus-stage1-native-gate.sh [--host] [--extent WxH] [--frames N]
#       Host mode (default): runs Step 1.3 protocol/fuzz, compiler sandbox,
#       executor, Lavapipe Vulkan, NativeDevice CPU-backend + AOT, ludus-worker
#       default/native/invalid, broker, bundle manifest, dependency-isolation,
#       and --analyze-logs self-tests. Host CPU/Lavapipe timings are diagnostic
#       only, NOT silicon product numbers.
#
#   sh scripts/ludus-stage1-native-gate.sh --silicon [--runs N] [--extent WxH] [--frames N] [--kit DIR] [--prebuilt-dir DIR] [--evidence-dir DIR] [--allow-busy]
#       Silicon Gate 1.3 mode: enforces quiet host (load <= 1.0), >= 3 alternating
#       runs per arm (V1, N1, V2, N2, V3, N3) inside one boot on hardware iGPU,
#       pixel-reference checks, si_quota / si_leftover / si_privreg isolation
#       probes (si_privreg run last after syncing pre-reset evidence), zero
#       /dev/atrium-gpu* fd audits, big-play-cleans.txt capture, protocol
#       fuzzing, and D8 (native_median <= vulkan_median * 1.03). With
#       --prebuilt-dir DIR, uses host-cross-built binaries/assets without
#       invoking cargo inside a VM.
#
#   sh scripts/ludus-stage1-native-gate.sh --analyze-logs DIR [--allow-software]
#       Offline verification and D8 report over a captured silicon evidence dir.
#
#   sh scripts/ludus-stage1-native-gate.sh -h | --help
set -eu

root=$(cd "$(dirname "$0")/.." && pwd)
. "$root/scripts/lib/gate.sh"

mode=
runs=${RUNS:-}
runs_set=0
extent=${EXTENT:-}
extent_set=0
frames=${FRAMES:-}
frames_set=0
kit_dir=${GPU_KIT_DIR:-}
kit_set=0
prebuilt_dir=${LUDUS_PREBUILT_DIR:-}
evidence_dir=${LUDUS_EVIDENCE_DIR:-}
allow_busy=0
allow_software=0
analyze_dir=

set_mode() {
    if [ -n "$mode" ] && [ "$mode" != "$1" ]; then
        echo "conflicting mode flags: --$mode and --$1" >&2
        exit 2
    fi
    mode=$1
}

while [ $# -gt 0 ]; do
    case "$1" in
        --host)
            set_mode host
            shift
            ;;
        --silicon)
            set_mode silicon
            shift
            ;;
        --analyze-logs)
            [ $# -ge 2 ] || { echo "missing DIR for --analyze-logs" >&2; exit 2; }
            set_mode analyze
            analyze_dir=$2
            shift 2
            ;;
        --runs)
            [ $# -ge 2 ] || { echo "missing N for --runs" >&2; exit 2; }
            runs=$2
            runs_set=1
            shift 2
            ;;
        --extent)
            [ $# -ge 2 ] || { echo "missing WxH for --extent" >&2; exit 2; }
            extent=$2
            extent_set=1
            shift 2
            ;;
        --frames)
            [ $# -ge 2 ] || { echo "missing N for --frames" >&2; exit 2; }
            frames=$2
            frames_set=1
            shift 2
            ;;
        --kit)
            [ $# -ge 2 ] || { echo "missing DIR for --kit" >&2; exit 2; }
            kit_dir=$2
            kit_set=1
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
            sed -n '2,26p' "$0"
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            exit 2
            ;;
    esac
done

[ -n "$mode" ] || mode=host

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

if [ -n "$runs" ] || [ "$runs_set" -eq 1 ]; then
    check_pos_uint "--runs" "$runs"
    if [ "$runs" -lt 3 ]; then
        echo "--runs requires >= 3 (got $runs)" >&2
        exit 2
    fi
fi
if [ -n "$frames" ] || [ "$frames_set" -eq 1 ]; then
    check_pos_uint "--frames" "$frames"
fi
if [ -n "$extent" ] || [ "$extent_set" -eq 1 ]; then
    check_extent "$extent"
fi
if [ "$kit_set" -eq 1 ] && [ -z "$kit_dir" ]; then
    echo "empty DIR for --kit" >&2
    exit 2
fi
if [ -n "$prebuilt_dir" ] && [ ! -d "$prebuilt_dir" ]; then
    echo "--prebuilt-dir does not exist: $prebuilt_dir" >&2
    exit 2
fi
if [ -n "$prebuilt_dir" ] && [ -z "$kit_dir" ]; then
    kit_dir=$prebuilt_dir
fi
if [ "$mode" = "silicon" ]; then
    runs=${runs:-3}
    extent=${extent:-1920x1080}
    frames=${frames:-600}
elif [ "$mode" = "host" ]; then
    extent=${extent:-320x180}
    frames=${frames:-10}
elif [ "$mode" = "analyze" ]; then
    [ -d "$analyze_dir" ] || { echo "--analyze-logs requires an existing directory: $analyze_dir" >&2; exit 2; }
fi

# Reconcile a cargo test log so silent SIGKILL or 0-test runs can never look green.
reconcile_cargo_log() {
    python3 - "$1" "$2" <<'PY'
import re
import sys

log_path = sys.argv[1]
min_passed = int(sys.argv[2])

try:
    with open(log_path, "r", encoding="utf-8", errors="replace") as fh:
        text = fh.read()
except OSError as exc:
    print(f"cannot read cargo log {log_path}: {exc}", file=sys.stderr)
    sys.exit(1)

if not text.strip():
    print(f"empty cargo log: {log_path}", file=sys.stderr)
    sys.exit(1)

bad_pat = re.compile(
    r"(SIGKILL|SIGSEGV|SIGABRT|signal:\s*\d+|process didn't exit successfully|panicked at|test result:\s*FAILED)"
)
if bad_pat.search(text):
    print(f"fatal crash/failure marker found in {log_path}", file=sys.stderr)
    sys.exit(1)

running_counts = [int(m.group(1)) for m in re.finditer(r"^running (\d+) tests?$", text, re.M)]
results = [
    (int(m.group(1)), int(m.group(2)), int(m.group(3)))
    for m in re.finditer(
        r"^test result:\s*ok\.\s*(\d+) passed;\s*(\d+) failed;\s*(\d+) ignored;", text, re.M
    )
]
if not running_counts or len(running_counts) != len(results):
    print(
        f"reconcile mismatch in {log_path}: running_headers={len(running_counts)} result_lines={len(results)}",
        file=sys.stderr,
    )
    sys.exit(1)

total_passed = 0
for expected, (passed, failed, ignored) in zip(running_counts, results):
    if failed != 0:
        print(f"non-zero failed count ({failed}) in {log_path}", file=sys.stderr)
        sys.exit(1)
    if passed + failed + ignored != expected:
        print(
            f"test count mismatch in {log_path}: passed({passed})+failed({failed})+ignored({ignored}) != running({expected})",
            file=sys.stderr,
        )
        sys.exit(1)
    total_passed += passed

if total_passed < min_passed:
    print(f"expected >= {min_passed} passed tests in {log_path}, got {total_passed}", file=sys.stderr)
    sys.exit(1)

print(f"{total_passed} passed, 0 failed")
PY
}

# Up-front Vulkan ICD preflight: fail fast (< 1s, rc=1, zero panics) when VK_ICD_FILENAMES is broken.
preflight_vk_icd() {
    if [ -z "${VK_ICD_FILENAMES+x}" ]; then
        if [ -f /usr/share/vulkan/icd.d/lvp_icd.json ]; then
            VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json
            export VK_ICD_FILENAMES
        else
            gate_abort "FAIL: no Vulkan ICD found (set VK_ICD_FILENAMES or install Lavapipe at /usr/share/vulkan/icd.d/lvp_icd.json)"
        fi
    elif [ -z "$VK_ICD_FILENAMES" ]; then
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

need_vulkaninfo = False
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
    else:
        need_vulkaninfo = True

if need_vulkaninfo and shutil.which("vulkaninfo"):
    try:
        proc = subprocess.run(
            ["vulkaninfo", "--summary"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            timeout=15,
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

# audit_live_worker_fds WORKER_BIN SHADERS_DIR COMP_BIN SOCK_OR_EMPTY CHECK_JAILS
# Launches a live ludus-worker --backend native attached to a Python-held AF_UNIX
# socketpair, waits for backend+adapter banner while the worker stays alive,
# inspects live open fds via procstat -f (FreeBSD) or /proc/<pid>/fd (Linux)
# plus live jls /dev/atrium-gpu* when CHECK_JAILS=1, requires inspected >= 1
# and resolved_fds >= 3 (positive control), and fails closed otherwise.
audit_live_worker_fds() {
    python3 - "$1" "$2" "$3" "$4" "$5" <<'PY'
import glob
import os
import select
import shutil
import socket
import subprocess
import sys
import time

worker_bin, shaders_dir, comp_bin, sock_path = sys.argv[1:5]
check_jails = sys.argv[5] == "1"

s1, s2 = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
env = os.environ.copy()
env["ATRIUM_SHADER_COMPILE_BIN"] = comp_bin
env["ATRIUM_SHADER_COMPILE"] = comp_bin
if sock_path:
    env["LUDUS_NATIVE_GPU_SOCK"] = sock_path
    env["LUDUS_NATIVE_SOCKET"] = sock_path

proc = subprocess.Popen(
    [
        worker_bin,
        "--backend", "native",
        "--token", "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a",
        "--generation", "1",
        "--scene-limit", "1048576",
        "--extent", "128x72",
        "--shadow-side", "128",
        "--shaders", shaders_dir,
    ],
    stdin=s2.fileno(),
    stdout=subprocess.DEVNULL,
    stderr=subprocess.PIPE,
    env=env,
    close_fds=True,
    bufsize=0,
)
s2.close()

stderr_buf = bytearray()
inspected = 0
total_fds = 0
resolved_fds = 0
gpu_fds = 0
jail_gpu_nodes = 0
method = "none"
ready = False

try:
    err_fd = proc.stderr.fileno()
    deadline = time.monotonic() + 20.0
    while time.monotonic() < deadline:
        rem = max(0.0, deadline - time.monotonic())
        r, _, _ = select.select([err_fd], [], [], min(0.1, rem))
        if r:
            chunk = os.read(err_fd, 4096)
            if not chunk:
                break
            stderr_buf.extend(chunk)
            txt = stderr_buf.decode("utf-8", errors="replace")
            if "ludus-worker: backend: native" in txt and "ludus-worker: adapter:" in txt:
                ready = True
                break
        elif proc.poll() is not None:
            break

    # Worker MUST still be live (blocked in serve(stdin)) when we inspect fds!
    if ready and proc.poll() is None:
        fd_dir = f"/proc/{proc.pid}/fd"
        use_procstat = bool(shutil.which("procstat")) and (
            sys.platform.startswith("freebsd") or not os.path.isdir(fd_dir)
        )
        if use_procstat:
            method = "procstat"
            ps = subprocess.run(
                ["procstat", "-f", str(proc.pid)],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=10,
            )
            if ps.returncode == 0:
                pid_str = str(proc.pid)
                for ln in ps.stdout.splitlines():
                    toks = ln.split()
                    if len(toks) >= 3 and toks[0] == pid_str:
                        if toks[2].isdigit():
                            total_fds += 1
                            resolved_fds += 1
                        if "atrium-gpu" in ln:
                            gpu_fds += 1
                if resolved_fds >= 3:
                    inspected += 1
        elif os.path.isdir(fd_dir):
            method = "procfs"
            try:
                names = os.listdir(fd_dir)
            except OSError:
                names = []
            for name in names:
                total_fds += 1
                try:
                    tgt = os.readlink(os.path.join(fd_dir, name))
                except OSError:
                    continue
                resolved_fds += 1
                if "atrium-gpu" in tgt:
                    gpu_fds += 1
            if resolved_fds >= 3:
                inspected += 1

        if check_jails and shutil.which("jls"):
            jp = subprocess.run(
                ["jls", "name", "path"],
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=10,
            )
            if jp.returncode == 0:
                for ln in jp.stdout.splitlines():
                    toks = ln.split()
                    if len(toks) >= 2 and ("ludus-worker" in toks[0] or "shader-compile" in toks[0]):
                        if glob.glob(os.path.join(toks[1], "dev", "atrium-gpu*")):
                            jail_gpu_nodes += 1
                            gpu_fds += 1

    # Release socketpair so live worker exits cleanly.
    s1.close()
    drain_deadline = time.monotonic() + 30.0
    while time.monotonic() < drain_deadline:
        rem = max(0.0, drain_deadline - time.monotonic())
        r, _, _ = select.select([err_fd], [], [], min(0.1, rem))
        if r:
            chunk = os.read(err_fd, 4096)
            if not chunk:
                break
            stderr_buf.extend(chunk)
        elif proc.poll() is not None:
            break
    proc.wait(timeout=10)
finally:
    try:
        s1.close()
    except OSError:
        pass
    try:
        if proc.stderr is not None:
            proc.stderr.close()
    except OSError:
        pass
    if proc.poll() is None:
        proc.kill()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass

stderr_text = stderr_buf.decode("utf-8", errors="replace").strip().replace("\n", " | ")
if inspected < 1:
    print(f"FAIL: zero live ludus-worker processes inspected (ready={ready} method={method} total_fds={total_fds} resolved_fds={resolved_fds} rc={proc.returncode} stderr={stderr_text})")
    sys.exit(1)
if gpu_fds != 0:
    print(f"ludus-worker gpu-fds {gpu_fds} (inspected={inspected} method={method} total_fds={total_fds} jail_gpu_nodes={jail_gpu_nodes})")
    sys.exit(1)
if proc.returncode != 0:
    print(f"FAIL: live ludus-worker exited non-zero (rc={proc.returncode}): {stderr_text}")
    sys.exit(1)
if "ludus-worker: backend: native" not in stderr_text or "ludus-worker: adapter:" not in stderr_text:
    print(f"FAIL: live ludus-worker missing backend/adapter banner: {stderr_text}")
    sys.exit(1)
print(f"ludus-worker gpu-fds 0 (inspected={inspected} method={method} total_fds={total_fds})")
PY
}

# Shared Python log analyzer for --silicon, --analyze-logs, and --host self-tests.
analyze_native_logs_py() {
    python3 - "$@" <<'PY'
import glob
import math
import os
import re
import statistics
import sys

subcmd = sys.argv[1]
log_dir = sys.argv[2]
allow_software = sys.argv[3] == "1"

RE_BACKEND = re.compile(r"ludus-worker:\s*backend:\s*(vulkan|native)\b")
RE_ADAPTER = re.compile(r"ludus-worker:\s*adapter:\s*(.+)$")
RE_FRAME_US = re.compile(r"^frame-us\s+(\d+)\s+(\d+)\s+(\d+)\s+(\d+)\s+(\d+)\s*$")
RE_PARTS_US = re.compile(
    r"ludus-worker:\s*parts-us\s+"
    r"shadow\s+(\d+)\s+median\s+(\d+)\s+p10\s+(\d+)\s+p90\s+(\d+)\s+"
    r"scene\s+(\d+)\s+median\s+(\d+)\s+p10\s+(\d+)\s+p90\s+(\d+)\s+"
    r"copy\s+(\d+)\s+median\s+(\d+)\s+p10\s+(\d+)\s+p90\s+(\d+)\s+"
    r"read\s+(\d+)\s+median\s+(\d+)\s+p10\s+(\d+)\s+p90\s+(\d+)\b"
)
RE_GPU_PARTS = re.compile(
    r"ludus-worker:\s*gpu-parts-us\s+"
    r"shadow\s+(\d+)\s+median\s+(\d+)\s+p10\s+(\d+)\s+p90\s+(\d+)\s+"
    r"depth-prepass\s+(\d+)\s+median\s+(\d+)\s+p10\s+(\d+)\s+p90\s+(\d+)\s+"
    r"scene-colour\s+(\d+)\s+median\s+(\d+)\s+p10\s+(\d+)\s+p90\s+(\d+)\s+"
    r"show\s+(\d+)\s+median\s+(\d+)\s+p10\s+(\d+)\s+p90\s+(\d+)\b"
)
RE_DEV_BYTES = re.compile(r"^device-bytes-at-end\s+(\d+)\s*$")
RE_RSS_KIB = re.compile(r"^rss-kib\s+(\d+)\s*$")
RE_BSD_RSS = re.compile(r"^\s*(\d+)\s+maximum resident set size\s*$")

SOFTWARE_TOKENS = (
    "llvmpipe",
    "lavapipe",
    "swiftshader",
    "softpipe",
    "(cpu:",
    "(cpu)",
    "atrium-native-cpu",
    "atrium-gpu-native-cpu",
    "-cpu",
)

D8_MAX_RATIO = 1.03

def die(msg):
    print(f"FAIL: {msg}", file=sys.stderr)
    sys.exit(1)

def discover_arms():
    v_files = sorted(glob.glob(os.path.join(log_dir, "arm-V*.log")))
    n_files = sorted(glob.glob(os.path.join(log_dir, "arm-N*.log")))
    def parse_indices(paths, prefix):
        out = {}
        pat = re.compile(rf"^arm-{prefix}(\d+)\.log$")
        for p in paths:
            m = pat.match(os.path.basename(p))
            if not m:
                die(f"unexpected arm log name: {p}")
            idx = int(m.group(1))
            if idx < 1 or idx in out:
                die(f"invalid or duplicate run index in {p}")
            out[idx] = p
        return out
    vm = parse_indices(v_files, "V")
    nm = parse_indices(n_files, "N")
    if len(vm) < 3 or len(nm) < 3:
        die(f"need >= 3 runs per arm (got V={len(vm)}, N={len(nm)})")
    if len(vm) != len(nm):
        die(f"arm run count mismatch (V={len(vm)}, N={len(nm)})")
    count = len(vm)
    expected_keys = list(range(1, count + 1))
    if sorted(vm.keys()) != expected_keys or sorted(nm.keys()) != expected_keys:
        die(f"run indices must be contiguous 1..{count}")
    return count, [vm[i] for i in expected_keys], [nm[i] for i in expected_keys]

def check_alternation(count):
    order_path = os.path.join(log_dir, "run-order.txt")
    if not os.path.isfile(order_path):
        die("missing run-order.txt proving alternating V1, N1, V2, N2, V3, N3 execution")
    with open(order_path, "r", encoding="utf-8", errors="replace") as fh:
        lines = [ln.strip() for ln in fh if ln.strip()]
    expected = []
    for i in range(1, count + 1):
        expected.append(f"V{i}")
        expected.append(f"N{i}")
    if lines != expected:
        die(f"run-order.txt must alternate strictly ({', '.join(expected)}), got: {', '.join(lines)}")

def parse_arm_log(path, expected_backend):
    with open(path, "r", encoding="utf-8", errors="replace") as fh:
        lines = fh.read().splitlines()
    backends = []
    adapters = []
    frame_us = None
    cpu_parts = None
    gpu_parts = None
    gpu_parts_unavail = False
    dev_bytes = None
    rss_kib = None

    for ln in lines:
        s = ln.strip()
        m = RE_BACKEND.search(ln)
        if m:
            backends.append(m.group(1))
        m = RE_ADAPTER.search(ln)
        if m:
            adapters.append(m.group(1).strip())
        m = RE_FRAME_US.match(s)
        if m:
            frame_us = tuple(int(m.group(i)) for i in range(1, 6))
        m = RE_PARTS_US.search(ln)
        if m:
            vals = [int(m.group(i)) for i in range(1, 17)]
            cpu_parts = {
                "shadow": (vals[0], vals[1]),
                "scene": (vals[4], vals[5]),
                "copy": (vals[8], vals[9]),
                "read": (vals[12], vals[13]),
            }
        m = RE_GPU_PARTS.search(ln)
        if m:
            vals = [int(m.group(i)) for i in range(1, 17)]
            gpu_parts = {
                "shadow": (vals[0], vals[1]),
                "depth_prepass": (vals[4], vals[5]),
                "scene_colour": (vals[8], vals[9]),
                "show": (vals[12], vals[13]),
            }
        elif "ludus-worker: gpu-parts-us unavailable" in ln:
            gpu_parts_unavail = True
        m = RE_DEV_BYTES.match(s)
        if m:
            dev_bytes = int(m.group(1))
        m = RE_RSS_KIB.match(s)
        if m:
            rss_kib = int(m.group(1))
        else:
            m = RE_BSD_RSS.match(ln)
            if m:
                # FreeBSD /usr/bin/time -l reports ru_maxrss in KiB.
                rss_kib = int(m.group(1))

    if not backends:
        die(f"{path}: missing 'ludus-worker: backend:' line")
    if set(backends) != {expected_backend}:
        die(f"{path}: backend mismatch (expected {expected_backend}, got {backends})")
    if not adapters or len(set(adapters)) != 1 or not adapters[0]:
        die(f"{path}: missing or inconsistent adapter line: {adapters}")
    adapter = adapters[0]
    if expected_backend == "native":
        if not (adapter.startswith("atrium-native-") or adapter.startswith("atrium-gpu-native")):
            die(f"{path}: native arm has non-native adapter '{adapter}'")
    else:
        if adapter.startswith("atrium-native-") or adapter.startswith("atrium-gpu-native"):
            die(f"{path}: vulkan arm has native adapter '{adapter}'")
    if not allow_software:
        low = adapter.lower()
        for tok in SOFTWARE_TOKENS:
            if tok in low:
                die(f"{path}: software/CPU adapter rejected on silicon gate: '{adapter}'")
    return {
        "path": path,
        "backend": expected_backend,
        "adapter": adapter,
        "frame_us": frame_us,
        "cpu_parts": cpu_parts,
        "gpu_parts": gpu_parts,
        "gpu_parts_unavail": gpu_parts_unavail,
        "dev_bytes": dev_bytes,
        "rss_kib": rss_kib,
    }

def check_order_and_count():
    count, _, _ = discover_arms()
    check_alternation(count)
    print(f"{count} alternating V/N pairs verified (V1..V{count}, N1..N{count})")

def check_hw():
    count, v_paths, n_paths = discover_arms()
    check_alternation(count)
    v_recs = [parse_arm_log(p, "vulkan") for p in v_paths]
    n_recs = [parse_arm_log(p, "native") for p in n_paths]
    v_adapters = {r["adapter"] for r in v_recs}
    n_adapters = {r["adapter"] for r in n_recs}
    if len(v_adapters) != 1:
        die(f"inconsistent vulkan adapters across runs: {sorted(v_adapters)}")
    if len(n_adapters) != 1:
        die(f"inconsistent native adapters across runs: {sorted(n_adapters)}")
    print(f"vulkan={next(iter(v_adapters))} | native={next(iter(n_adapters))}")

def check_pixel_ref():
    p = os.path.join(log_dir, "pixel-reference.txt")
    if not os.path.isfile(p):
        die("missing pixel-reference.txt")
    with open(p, "r", encoding="utf-8", errors="replace") as fh:
        text = fh.read()
    if not text.strip():
        die("empty pixel-reference.txt")
    if re.search(
        r"(SIGKILL|SIGSEGV|SIGABRT|signal:\s*\d+|process didn't exit successfully|panicked at|test result:\s*FAILED|^FAIL\b)",
        text,
        re.M,
    ):
        die("pixel-reference.txt contains crash, failure, or panic")
    if not allow_software:
        adapters = [
            m.group(1).strip()
            for m in re.finditer(r"(?:^|\.\.\.\s+)native-adapter:\s*(.+)$", text, re.M)
        ]
        if not adapters:
            die("pixel-reference.txt missing 'native-adapter:' hardware verification line")
        for adapter in adapters:
            if not (adapter.startswith("atrium-native-") or adapter.startswith("atrium-gpu-native")):
                die(f"pixel-reference.txt reported non-native adapter '{adapter}'")
            low = adapter.lower()
            for tok in SOFTWARE_TOKENS:
                if tok in low:
                    die(f"pixel-reference.txt ran on software/CPU adapter '{adapter}' (hardware GPU required)")
    m = re.search(r"test result:\s*ok\.\s*(\d+) passed;\s*0 failed", text)
    if m and int(m.group(1)) >= 1:
        print(f"pixel-reference ok ({m.group(1)} passed)")
        return
    if "PASS: pixel-reference" in text:
        print("pixel-reference ok")
        return
    die("pixel-reference.txt lacks passing summary")

def check_si_quota():
    p = os.path.join(log_dir, "si-quota.txt")
    if not os.path.isfile(p):
        die("missing si-quota.txt")
    with open(p, "r", encoding="utf-8", errors="replace") as fh:
        text = fh.read()
    if re.search(r"^FAIL\b", text, re.M):
        die("si-quota.txt contains FAIL")
    for req in (
        r"^PASS:\s*VMs:\s*2,\s*then EDQUOT",
        r"^PASS:\s*queues:\s*4,\s*then EDQUOT",
        r"^PASS:\s*64 MiB BOs:\s*16,\s*then EDQUOT",
    ):
        if not re.search(req, text, re.M):
            die(f"si-quota.txt missing required line matching {req}")
    print("si_quota ok")

def check_si_privreg():
    p = os.path.join(log_dir, "si-privreg.txt")
    if not os.path.isfile(p):
        die("missing si-privreg.txt")
    with open(p, "r", encoding="utf-8", errors="replace") as fh:
        text = fh.read()
    if re.search(r"^FAIL\b", text, re.M):
        die("si-privreg.txt contains FAIL")
    if not re.search(r"^PASS:\s*direct WRITE_DATA", text, re.M):
        die("si-privreg.txt missing PASS: direct WRITE_DATA")
    if not re.search(r"^QUEUE_CREATE:\s*Device busy", text, re.M):
        die("si-privreg.txt missing QUEUE_CREATE: Device busy")
    print("si_privreg ok")

def check_si_leftover():
    p = os.path.join(log_dir, "si-leftover.txt")
    if not os.path.isfile(p):
        die("missing si-leftover.txt")
    with open(p, "r", encoding="utf-8", errors="replace") as fh:
        text = fh.read()
    if re.search(r"^FAIL\b", text, re.M) or re.search(r"^GATE\s+\S+\s+FAIL\b", text, re.M):
        die("si-leftover.txt contains FAIL")
    passes = re.findall(r"^GATE\s+\S+\s+PASS\b", text, re.M)
    if not passes:
        die("si-leftover.txt has 0 GATE <case> PASS lines")
    print(f"si_leftover ok ({len(passes)} cases passed)")

def check_fds_and_cleans():
    fd_p = os.path.join(log_dir, "fd-audit.txt")
    if not os.path.isfile(fd_p):
        die("missing fd-audit.txt")
    with open(fd_p, "r", encoding="utf-8", errors="replace") as fh:
        fd_text = fh.read()
    if re.search(r"(gpu-fds\s+[1-9]\d*|^FAIL\b)", fd_text, re.M):
        die("fd-audit.txt reports non-zero GPU fds or failure")
    if not re.search(r"^ludus-worker\s+gpu-fds\s+0\b", fd_text, re.M):
        die("fd-audit.txt missing 'ludus-worker gpu-fds 0'")
    if not re.search(r"^atrium-shader-compile\s+gpu-fds\s+0\b", fd_text, re.M):
        die("fd-audit.txt missing 'atrium-shader-compile gpu-fds 0'")

    cl_p = os.path.join(log_dir, "big-play-cleans.txt")
    if not os.path.isfile(cl_p):
        die("missing big-play-cleans.txt")
    with open(cl_p, "r", encoding="utf-8", errors="replace") as fh:
        cl_text = fh.read()
    if "unread" in cl_text.lower():
        die("big-play-cleans.txt contains unread sysctl")
    m_before = re.search(r"LUDUS_GATE big-play cleans before:\s*(\d+)\s+longest-ms\s+(\d+)", cl_text)
    m_after = re.search(r"LUDUS_GATE big-play cleans after:\s*(\d+)\s+longest-ms\s+(\d+)", cl_text)
    if not m_before or not m_after:
        die("big-play-cleans.txt missing numeric before/after lines")
    b_cnt, b_ms = int(m_before.group(1)), int(m_before.group(2))
    a_cnt, a_ms = int(m_after.group(1)), int(m_after.group(2))
    if a_cnt < b_cnt:
        die(f"big-play-cleans.txt count decreased ({b_cnt} -> {a_cnt})")
    print(f"gpu-fds=0; cleans {b_cnt}->{a_cnt} (longest-ms {b_ms}->{a_ms})")

def check_d8():
    count, v_paths, n_paths = discover_arms()
    check_alternation(count)
    v_recs = [parse_arm_log(p, "vulkan") for p in v_paths]
    n_recs = [parse_arm_log(p, "native") for p in n_paths]

    def validate_timing(recs, label):
        for r in recs:
            fu = r["frame_us"]
            if fu is None:
                die(f"{r['path']}: missing frame-us line")
            frames_n, med, p95, p99, longest = fu
            if frames_n <= 0 or med <= 0:
                die(f"{r['path']}: degenerate frame-us {fu}")
            if not (med <= p95 <= p99 <= longest):
                die(f"{r['path']}: non-monotonic frame-us percentiles {fu}")
            if r["cpu_parts"] is None:
                die(f"{r['path']}: missing parts-us line")
            if r["gpu_parts"] is None:
                if not allow_software:
                    die(f"{r['path']}: missing hardware gpu-parts-us line")
            else:
                if r["gpu_parts"]["scene_colour"][0] <= 0:
                    die(f"{r['path']}: gpu-parts-us scene-colour count must be > 0")
        med_frame = statistics.median([r["frame_us"][1] for r in recs])
        med_p95 = statistics.median([r["frame_us"][2] for r in recs])
        med_p99 = statistics.median([r["frame_us"][3] for r in recs])
        med_cpu = statistics.median([
            sum(v[1] for v in r["cpu_parts"].values()) for r in recs
        ])
        gpu_vals = [
            sum(v[1] for v in r["gpu_parts"].values()) for r in recs if r["gpu_parts"] is not None
        ]
        med_gpu = statistics.median(gpu_vals) if gpu_vals else None
        rss_vals = [r["rss_kib"] for r in recs if r["rss_kib"] is not None]
        med_rss = statistics.median(rss_vals) if rss_vals else None
        dev_vals = [r["dev_bytes"] for r in recs if r["dev_bytes"] is not None]
        med_dev = statistics.median(dev_vals) if dev_vals else None
        return {
            "label": label,
            "adapter": recs[0]["adapter"],
            "frame_med": med_frame,
            "frame_p95": med_p95,
            "frame_p99": med_p99,
            "cpu_us": med_cpu,
            "gpu_us": med_gpu,
            "rss_kib": med_rss,
            "dev_bytes": med_dev,
        }

    vs = validate_timing(v_recs, "vulkan")
    ns = validate_timing(n_recs, "native")
    if vs["frame_med"] <= 0 or ns["frame_med"] <= 0:
        die("non-positive median frame time")
    ratio = ns["frame_med"] / vs["frame_med"]
    if not math.isfinite(ratio):
        die("non-finite D8 ratio")
    delta_pct = (ratio - 1.0) * 100.0

    def fmt_opt(val, suffix=""):
        return "n/a" if val is None else f"{val:.1f}{suffix}"

    print(
        f"D8 summary ({count} alternating V/N runs): "
        f"vulkan[{vs['adapter']}] median={vs['frame_med']:.1f}us p95={vs['frame_p95']:.1f}us p99={vs['frame_p99']:.1f}us "
        f"gpu={fmt_opt(vs['gpu_us'], 'us')} cpu={vs['cpu_us']:.1f}us rss={fmt_opt(vs['rss_kib'], 'KiB')} dev={fmt_opt(vs['dev_bytes'], 'B')} | "
        f"native[{ns['adapter']}] median={ns['frame_med']:.1f}us p95={ns['frame_p95']:.1f}us p99={ns['frame_p99']:.1f}us "
        f"gpu={fmt_opt(ns['gpu_us'], 'us')} cpu={ns['cpu_us']:.1f}us rss={fmt_opt(ns['rss_kib'], 'KiB')} dev={fmt_opt(ns['dev_bytes'], 'B')} | "
        f"ratio={ratio:.4f}x ({delta_pct:+.2f}%, bar <= {D8_MAX_RATIO:.2f}x)"
    )
    if ns["frame_med"] * 100 > vs["frame_med"] * 103:
        die(
            f"D8 performance bar exceeded: native_median={ns['frame_med']:.1f}us > "
            f"vulkan_median({vs['frame_med']:.1f}us) * 1.03 ({vs['frame_med'] * D8_MAX_RATIO:.1f}us)"
        )

handlers = {
    "check-order": check_order_and_count,
    "check-hw": check_hw,
    "check-pixel": check_pixel_ref,
    "check-quota": check_si_quota,
    "check-privreg": check_si_privreg,
    "check-leftover": check_si_leftover,
    "check-fds-cleans": check_fds_and_cleans,
    "d8": check_d8,
}
if subcmd not in handlers:
    die(f"unknown analyzer subcmd: {subcmd}")
handlers[subcmd]()
PY
}

# ==============================================================================
# Mode 3: --analyze-logs DIR [--allow-software]
# ==============================================================================
if [ "$mode" = "analyze" ]; then
    gate_begin ludus-stage1-native-analyze 8
    if out=$(analyze_native_logs_py check-order "$analyze_dir" "$allow_software" 2>&1); then
        ok "alternating runs >= 3 per arm ($out)"
    else
        bad "alternating runs >= 3 per arm: $out"
    fi
    if out=$(analyze_native_logs_py check-hw "$analyze_dir" "$allow_software" 2>&1); then
        ok "adapters and arm integrity ($out)"
    else
        bad "adapters and arm integrity: $out"
    fi
    if out=$(analyze_native_logs_py check-pixel "$analyze_dir" "$allow_software" 2>&1); then
        ok "pixel-reference evidence ($out)"
    else
        bad "pixel-reference evidence: $out"
    fi
    if out=$(analyze_native_logs_py check-quota "$analyze_dir" "$allow_software" 2>&1); then
        ok "si_quota evidence ($out)"
    else
        bad "si_quota evidence: $out"
    fi
    if out=$(analyze_native_logs_py check-privreg "$analyze_dir" "$allow_software" 2>&1); then
        ok "si_privreg evidence ($out)"
    else
        bad "si_privreg evidence: $out"
    fi
    if out=$(analyze_native_logs_py check-leftover "$analyze_dir" "$allow_software" 2>&1); then
        ok "si_leftover evidence ($out)"
    else
        bad "si_leftover evidence: $out"
    fi
    if out=$(analyze_native_logs_py check-fds-cleans "$analyze_dir" "$allow_software" 2>&1); then
        ok "zero GPU fds and big-play-cleans ($out)"
    else
        bad "zero GPU fds and big-play-cleans: $out"
    fi
    if out=$(analyze_native_logs_py d8 "$analyze_dir" "$allow_software" 2>&1); then
        ok "D8 native_median <= vulkan_median * 1.03 ($out)"
    else
        bad "D8 native_median <= vulkan_median * 1.03: $out"
    fi
    gate_end
    exit $?
fi

# ==============================================================================
# Mode 1: --host (default)
# ==============================================================================
if [ "$mode" = "host" ]; then
    # Up-front Vulkan ICD validation before any cargo invocation (fast loud exit 1, zero panics).
    preflight_vk_icd

    work=$(mktemp -d "${TMPDIR:-/tmp}/ludus-stage1-native-host.XXXXXX")
    exec_pid=
    cleanup_host() {
        if [ -n "$exec_pid" ]; then
            kill "$exec_pid" 2>/dev/null || true
            wait "$exec_pid" 2>/dev/null || true
        fi
        rm -rf "$work"
    }
    trap cleanup_host EXIT INT TERM

    gate_begin ludus-stage1-native-host 13

    # 1. Shaders compiled (>= 27 .spv files including depth.cut.frag.spv and toon.surface.spv).
    if sh "$root/ludus-render/shaders/build.sh" >"$work/shaders.log" 2>&1; then
        spv_count=$(ls -1 "$root/ludus-render/shaders/"*.spv 2>/dev/null | wc -l | tr -d ' ')
        if [ "$spv_count" -ge 27 ] \
            && [ -f "$root/ludus-render/shaders/depth.cut.frag.spv" ] \
            && [ -f "$root/ludus-render/shaders/toon.surface.spv" ]; then
            ok "Ludus shaders built ($spv_count .spv files)"
        else
            bad "Ludus shaders incomplete ($spv_count .spv files)"
        fi
    else
        bad "Ludus shader build failed (see $work/shaders.log)"
    fi

    # 2. atrium-gpu-native-proto unit + fuzz tests (default + fdpass).
    if (cd "$root/atrium-gpu-native-proto" && cargo test --locked --release) >"$work/proto-default.log" 2>&1 \
        && p1=$(reconcile_cargo_log "$work/proto-default.log" 10) \
        && (cd "$root/atrium-gpu-native-proto" && cargo test --locked --release --features fdpass) >"$work/proto-fdpass.log" 2>&1 \
        && p2=$(reconcile_cargo_log "$work/proto-fdpass.log" 12); then
        ok "atrium-gpu-native-proto tests + fuzz_wire (default: $p1; fdpass: $p2)"
    else
        bad "atrium-gpu-native-proto tests failed"
    fi

    # 3. atrium-gpu-native-executor tests.
    if (cd "$root/atrium-gpu-native-executor" && cargo test --locked) >"$work/executor-test.log" 2>&1 \
        && pe=$(reconcile_cargo_log "$work/executor-test.log" 12); then
        ok "atrium-gpu-native-executor tests ($pe)"
    else
        bad "atrium-gpu-native-executor tests failed"
    fi

    # 4. atrium-shader-compile tests + live --sandbox-check /etc/passwd.
    comp_bin="$root/atrium-shader-compile/target/release/atrium-shader-compile"
    comp_built=0
    if (cd "$root/atrium-shader-compile" && cargo test --locked --release) >"$work/compile-test.log" 2>&1 \
        && pc=$(reconcile_cargo_log "$work/compile-test.log" 11) \
        && (cd "$root/atrium-shader-compile" && cargo build --locked --release) >"$work/compile-build.log" 2>&1 \
        && [ -x "$comp_bin" ] \
        && "$comp_bin" --sandbox-check /etc/passwd >"$work/sandbox-check.log" 2>&1; then
        comp_built=1
        ok "atrium-shader-compile tests ($pc) and live --sandbox-check"
    else
        bad "atrium-shader-compile tests or --sandbox-check failed"
    fi

    # 5. ludus-render Vulkan tests on Lavapipe (blend + stage1_overdraw).
    if (cd "$root/ludus-render" && cargo test --locked --release --test blend -- --test-threads=1) >"$work/vk-blend.log" 2>&1 \
        && pb=$(reconcile_cargo_log "$work/vk-blend.log" 2) \
        && (cd "$root/ludus-render" && cargo test --locked --release --test stage1_overdraw -- --test-threads=1) >"$work/vk-overdraw.log" 2>&1 \
        && po=$(reconcile_cargo_log "$work/vk-overdraw.log" 4); then
        ok "ludus-render Vulkan Lavapipe tests (blend: $pb; stage1_overdraw: $po)"
    else
        bad "ludus-render Vulkan Lavapipe tests failed"
    fi

    # 6. ludus-render Native backend integration tests with real 48-entry AOT archive.
    exec_bin="$root/atrium-gpu-native-executor/target/release/atrium-gpu-native-executor"
    aot_file="$work/ludus-gfx1036.aota"
    exec_built=0
    aot_built=0
    if (cd "$root/atrium-gpu-native-executor" && cargo build --locked --release) >"$work/exec-build.log" 2>&1 \
        && [ -x "$exec_bin" ]; then
        exec_built=1
    fi
    if [ "$comp_built" -eq 1 ] && [ -x "$comp_bin" ] \
        && "$comp_bin" --aot-ludus --shaders "$root/ludus-render/shaders" --out "$aot_file" --target gfx1036 >"$work/aot-build.log" 2>&1 \
        && [ -s "$aot_file" ]; then
        aot_built=1
    fi
    if [ "$exec_built" -eq 1 ] && [ "$aot_built" -eq 1 ] \
        && (
            cd "$root/ludus-render" && \
            LUDUS_NATIVE_GPU_EXEC="$exec_bin" \
            ATRIUM_GPU_NATIVE_EXECUTOR="$exec_bin" \
            LUDUS_NATIVE_GPU_AOT="$aot_file" \
            ATRIUM_GPU_NATIVE_AOT="$aot_file" \
            ATRIUM_SHADER_COMPILE_BIN="$comp_bin" \
            ATRIUM_SHADER_COMPILE="$comp_bin" \
            cargo test --locked --release --test native_backend -- --nocapture --test-threads=1
        ) >"$work/native-test.log" 2>&1 \
        && pn=$(reconcile_cargo_log "$work/native-test.log" 5); then
        ok "ludus-render NativeDevice integration suite with 48-entry AOT ($pn)"
    else
        bad "ludus-render NativeDevice integration suite failed"
    fi

    # Build release ludus-worker for live end-to-end checks 7-9 (fail closed on build error; never reuse stale binary).
    worker_bin="$root/ludus-render/target/release/ludus-worker"
    worker_built=0
    if (cd "$root/ludus-render" && cargo build --locked --release --bin ludus-worker) >"$work/worker-build.log" 2>&1 \
        && [ -x "$worker_bin" ]; then
        worker_built=1
    fi

    # 7. Live ludus-worker default backend stays vulkan (Decision D1).
    if [ "$worker_built" -eq 1 ] && [ -x "$worker_bin" ] && wdef=$(python3 - "$worker_bin" "$root/ludus-render/shaders" <<'PY'
import os
import socket
import subprocess
import sys

worker_bin, shaders_dir = sys.argv[1], sys.argv[2]
s1, s2 = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
env = os.environ.copy()
env.pop("LUDUS_BACKEND", None)
proc = subprocess.Popen(
    [
        worker_bin,
        "--token", "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a",
        "--generation", "1",
        "--scene-limit", "1048576",
        "--extent", "128x72",
        "--shadow-side", "128",
        "--shaders", shaders_dir,
    ],
    stdin=s2.fileno(),
    stdout=subprocess.DEVNULL,
    stderr=subprocess.PIPE,
    env=env,
    close_fds=True,
    text=True,
)
s2.close()
s1.close()
_, stderr = proc.communicate(timeout=30)
if proc.returncode != 0:
    print(f"rc={proc.returncode}: {stderr.strip()}")
    sys.exit(1)
if "ludus-worker: backend: vulkan" not in stderr:
    print(f"missing backend: vulkan: {stderr.strip()}")
    sys.exit(1)
if "ludus-worker: adapter:" not in stderr or "atrium-native" in stderr:
    print(f"unexpected adapter: {stderr.strip()}")
    sys.exit(1)
print("default=vulkan verified")
PY
    ); then
        ok "live ludus-worker dev-host default backend stays vulkan ($wdef; FreeBSD Atrium defaults to native)"
    else
        bad "live ludus-worker default backend check failed"
    fi

    # 8. Live ludus-worker invalid --backend and invalid LUDUS_BACKEND fail loudly non-zero without panic.
    if [ "$worker_built" -eq 1 ] && [ -x "$worker_bin" ] && winv=$(python3 - "$worker_bin" "$root/ludus-render/shaders" <<'PY'
import os
import socket
import subprocess
import sys

worker_bin, shaders_dir = sys.argv[1], sys.argv[2]
cases = [
    (["--backend", "invalid"], {}),
    ([], {"LUDUS_BACKEND": "invalid"}),
]
for extra_args, extra_env in cases:
    s1, s2 = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
    env = os.environ.copy()
    env.pop("LUDUS_BACKEND", None)
    env.update(extra_env)
    proc = subprocess.Popen(
        [
            worker_bin,
            "--token", "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a",
            "--generation", "1",
            "--scene-limit", "1048576",
            "--extent", "128x72",
            "--shadow-side", "128",
            "--shaders", shaders_dir,
        ] + extra_args,
        stdin=s2.fileno(),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
        env=env,
        close_fds=True,
        text=True,
    )
    s2.close()
    s1.close()
    _, stderr = proc.communicate(timeout=20)
    if not (1 <= proc.returncode <= 123):
        print(f"unexpected rc={proc.returncode} for {extra_args}/{extra_env}")
        sys.exit(1)
    if "panicked at" in stderr:
        print(f"panic on invalid backend: {stderr}")
        sys.exit(1)
print("invalid CLI + env rejected cleanly")
PY
    ); then
        ok "live ludus-worker invalid --backend / LUDUS_BACKEND fails loudly ($winv)"
    else
        bad "live ludus-worker invalid backend check failed"
    fi

    # 9. Live ludus-worker --backend native + cooked lit yard + live fd-table zero GPU fd audit.
    yard_ok=0
    fd_ok=0
    fd_out=
    if [ "$worker_built" -eq 1 ] && [ -x "$worker_bin" ] \
        && [ "$comp_built" -eq 1 ] && [ -x "$comp_bin" ] \
        && [ "$exec_built" -eq 1 ] && [ -x "$exec_bin" ] \
        && [ "$aot_built" -eq 1 ] && [ -s "$aot_file" ]; then
        native_sock="$work/native.sock"
        "$exec_bin" --backend cpu --listen "$native_sock" --aot "$aot_file" --target gfx1036 >"$work/exec-srv.log" 2>&1 &
        exec_pid=$!
        wait_i=0
        while [ ! -S "$native_sock" ] && [ "$wait_i" -lt 200 ]; do
            if ! kill -0 "$exec_pid" 2>/dev/null; then
                break
            fi
            sleep 0.05
            wait_i=$((wait_i + 1))
        done
        if [ -S "$native_sock" ] \
            && (cd "$root/ludus-cook" && cargo build --locked --release) >"$work/cook-build.log" 2>&1 \
            && [ -x "$root/ludus-cook/target/release/ludus-cook" ] \
            && (cd "$root/ludus-yard" && cargo build --locked --release) >"$work/yard-build.log" 2>&1 \
            && [ -x "$root/ludus-yard/target/release/ludus-yard" ] \
            && mkdir -p "$work/yard-src" \
            && python3 "$root/ludus-cook/fixtures/make-yard.py" "$work/yard-src" --figure --fountain --toon --lit >"$work/make-yard.log" 2>&1 \
            && "$root/ludus-cook/target/release/ludus-cook" "$work/yard-src/yard.gltf" "$work/yard-cooked" >"$work/cook.log" 2>&1; then
            if LUDUS_BACKEND=native \
                LUDUS_NATIVE_GPU_SOCK="$native_sock" \
                LUDUS_NATIVE_SOCKET="$native_sock" \
                ATRIUM_SHADER_COMPILE_BIN="$comp_bin" \
                ATRIUM_SHADER_COMPILE="$comp_bin" \
                LUDUS_TIME_PARTS=1 \
                "$root/ludus-yard/target/release/ludus-yard" \
                    --bundle "$work/yard-cooked" \
                    --worker "$worker_bin" \
                    --shaders "$root/ludus-render/shaders" \
                    --extent "$extent" \
                    --frames "$frames" \
                    >"$work/yard-native.log" 2>&1; then
                if grep -q "ludus-worker: backend: native" "$work/yard-native.log" \
                    && grep -q "ludus-worker: adapter: atrium-native-cpu" "$work/yard-native.log" \
                    && grep -q "^frame-us " "$work/yard-native.log"; then
                    yard_ok=1
                fi
            fi
        fi
        # Verify live worker open fds contain 0 /dev/atrium-gpu* descriptors (positive-controlled).
        if [ "$yard_ok" -eq 1 ] && [ -S "$native_sock" ] \
            && fd_out=$(audit_live_worker_fds "$worker_bin" "$root/ludus-render/shaders" "$comp_bin" "$native_sock" 0 2>&1); then
            fd_ok=1
        fi
        kill "$exec_pid" 2>/dev/null || true
        wait "$exec_pid" 2>/dev/null || true
        exec_pid=
    fi
    if [ "$yard_ok" -eq 1 ] && [ "$fd_ok" -eq 1 ]; then
        ok "live ludus-yard + ludus-worker --backend native against CPU executor ($fd_out)"
    else
        bad "live ludus-yard --backend native or zero-GPU-fd check failed${fd_out:+ ($fd_out)}"
    fi

    # 10. aqueduct-gpu-host broker tests.
    if (cd "$root/aqueduct-gpu-host" && cargo test --locked --lib broker) >"$work/broker-lib.log" 2>&1 \
        && pbl=$(reconcile_cargo_log "$work/broker-lib.log" 14) \
        && (cd "$root/aqueduct-gpu-host" && cargo test --locked --test broker) >"$work/broker-int.log" 2>&1 \
        && pbi=$(reconcile_cargo_log "$work/broker-int.log" 1); then
        ok "aqueduct-gpu-host broker tests (lib: $pbl; integration: $pbi)"
    else
        bad "aqueduct-gpu-host broker tests failed"
    fi

    # 11. portcullis-toml + portcullis-policy tests + bundle manifests + aqueduct-gpu-bundle.sh syntax.
    if (cd "$root/portcullis" && cargo test --locked -p portcullis-toml -p portcullis-policy) >"$work/portcullis.log" 2>&1 \
        && pp=$(reconcile_cargo_log "$work/portcullis.log" 20) \
        && sh -n "$root/scripts/aqueduct-gpu-bundle.sh" \
        && python3 - "$root/aqueduct-gpu-host/bundles" <<'PY'
import os
import sys
import tomllib

bdir = sys.argv[1]
n_path = os.path.join(bdir, "org.atrium.aqueduct.gpu-native.toml")
c_path = os.path.join(bdir, "org.atrium.shader-compile.toml")

with open(n_path, "r", encoding="utf-8") as fh:
    n_raw = fh.read()
with open(c_path, "r", encoding="utf-8") as fh:
    c_raw = fh.read()

n_doc = tomllib.loads(n_raw)
c_doc = tomllib.loads(c_raw)

assert n_doc["app"]["id"] == "org.atrium.aqueduct.gpu-native"
assert n_doc["app"]["entry"] == "bin/atrium-gpu-native-executor"
assert n_doc["capabilities"]["syscalls"] == "gpu-device-executor"
assert set(n_doc["capabilities"].keys()) == {"syscalls"}

assert c_doc["app"]["id"] == "org.atrium.shader-compile"
assert c_doc["app"]["entry"] == "bin/atrium-shader-compile"
assert c_doc["capabilities"]["syscalls"] == "shader-compiler"
assert set(c_doc["capabilities"].keys()) == {"syscalls"}
for tok in ("gpu-client", "gpu-device-executor", "gpu-executor"):
    assert tok not in c_raw, f"forbidden token {tok} in {c_path}"
PY
    then
        ok "portcullis-toml/policy ($pp), bundle manifests, and aqueduct-gpu-bundle.sh syntax"
    else
        bad "portcullis-toml/policy or bundle manifest validation failed"
    fi

    # 12. Dependency isolation audit (cargo tree --locked -e normal --prefix none).
    if (cd "$root/ludus-render" && cargo tree --locked -e normal --prefix none) >"$work/tree-ludus.txt" 2>&1 \
        && (cd "$root/atrium-gpu-native-executor" && cargo tree --locked -e normal --prefix none) >"$work/tree-exec.txt" 2>&1 \
        && python3 - "$work/tree-ludus.txt" "$work/tree-exec.txt" <<'PY'
import sys

def crate_names(path):
    names = set()
    with open(path, "r", encoding="utf-8") as fh:
        for ln in fh:
            s = ln.strip()
            if s:
                names.add(s.split()[0])
    return names

ludus = crate_names(sys.argv[1])
exec_crates = crate_names(sys.argv[2])

# Positive control: ludus-render links ash (proves parser detects real deps).
assert "ash" in ludus, "positive control failed: ash expected in ludus-render normal deps"

ludus_forbidden = {
    "atrium-rdna4-compiler",
    "atrium-spv-frontend",
    "atrium-gir",
    "atrium-spv-ir",
    "atrium-rdna4",
    "aqueduct-gpu-host",
}
bad_ludus = sorted(ludus & ludus_forbidden)
assert not bad_ludus, f"ludus-render normal deps contain forbidden crates: {bad_ludus}"

exec_forbidden = {
    "ash",
    "atrium-vk-icd",
    "atrium-rdna4",
    "aqueduct-gpu-host",
    "atrium-spv-frontend",
    "atrium-gir",
    "atrium-rdna4-compiler",
    "rspirv",
}
bad_exec = sorted(exec_crates & exec_forbidden)
assert not bad_exec, f"atrium-gpu-native-executor normal deps contain forbidden crates: {bad_exec}"
PY
    then
        ok "dependency isolation audit (ludus-render 0 compiler crates; executor 0 Vulkan/compiler crates)"
    else
        bad "dependency isolation audit failed"
    fi

    # 13. --analyze-logs positive & negative self-tests (all child output redirected to temp files!).
    make_synth_dir() {
        d=$1
        n_med=$2
        v_adapter=$3
        n_adapter=$4
        n_backend=$5
        order_kind=$6
        rm -rf "$d" && mkdir -p "$d"
        for i in 1 2 3; do
            cat >"$d/arm-V$i.log" <<EOF
ludus-worker: backend: vulkan
ludus-worker: adapter: $v_adapter
ludus-worker: parts-us shadow 10 median 200 p10 180 p90 220 scene 600 median 1200 p10 1100 p90 1300 copy 600 median 50 p10 40 p90 60 read 600 median 100 p10 90 p90 110
ludus-worker: gpu-parts-us shadow 10 median 150 p10 140 p90 160 depth-prepass 600 median 300 p10 280 p90 320 scene-colour 600 median 900 p10 850 p90 950 show 0 median 0 p10 0 p90 0
frame-us 600 10000 10400 10800 11500
device-bytes-at-end 67108864
rss-kib 120000
EOF
            cat >"$d/arm-N$i.log" <<EOF
ludus-worker: backend: $n_backend
ludus-worker: adapter: $n_adapter
ludus-worker: parts-us shadow 10 median 190 p10 175 p90 210 scene 600 median 1150 p10 1080 p90 1240 copy 600 median 45 p10 38 p90 55 read 600 median 95 p10 85 p90 105
ludus-worker: gpu-parts-us shadow 10 median 145 p10 135 p90 155 depth-prepass 600 median 290 p10 270 p90 310 scene-colour 600 median 880 p10 840 p90 930 show 0 median 0 p10 0 p90 0
frame-us 600 $n_med $((n_med + 400)) $((n_med + 800)) $((n_med + 1500))
device-bytes-at-end 62914560
rss-kib 110000
EOF
        done
        if [ "$order_kind" = "alt" ]; then
            printf 'V1\nN1\nV2\nN2\nV3\nN3\n' >"$d/run-order.txt"
        else
            printf 'V1\nV2\nV3\nN1\nN2\nN3\n' >"$d/run-order.txt"
        fi
        printf 'native-adapter: %s\ntest result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n' "$n_adapter" >"$d/pixel-reference.txt"
        printf 'PASS: VMs: 2, then EDQUOT\nPASS: queues: 4, then EDQUOT\nPASS: 64 MiB BOs: 16, then EDQUOT\n' >"$d/si-quota.txt"
        printf 'PASS: direct WRITE_DATA\nQUEUE_CREATE: Device busy\n' >"$d/si-privreg.txt"
        printf 'GATE clear PASS\nGATE reuse PASS\n' >"$d/si-leftover.txt"
        printf 'ludus-worker gpu-fds 0\natrium-shader-compile gpu-fds 0\n' >"$d/fd-audit.txt"
        printf 'LUDUS_GATE big-play cleans before: 0 longest-ms 0\nLUDUS_GATE big-play cleans after: 0 longest-ms 0\n' >"$d/big-play-cleans.txt"
    }

    make_synth_dir "$work/synth-pass"      10200 "atrium-vk-icd (amd:0x1036)" "atrium-native-Gfx1036" "native" "alt"
    make_synth_dir "$work/synth-slow"      10500 "atrium-vk-icd (amd:0x1036)" "atrium-native-Gfx1036" "native" "alt"
    make_synth_dir "$work/synth-sw"        10100 "llvmpipe (LLVM 20.1.2)"     "atrium-native-cpu"     "native" "alt"
    make_synth_dir "$work/synth-sw-native" 10100 "atrium-vk-icd (amd:0x1036)" "atrium-gpu-native-cpu" "native" "alt"
    make_synth_dir "$work/synth-sw-pixel"  10100 "atrium-vk-icd (amd:0x1036)" "atrium-native-Gfx1036" "native" "alt"
    printf 'native-adapter: atrium-native-cpu\ntest result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n' >"$work/synth-sw-pixel/pixel-reference.txt"
    make_synth_dir "$work/synth-swap"      10100 "atrium-vk-icd (amd:0x1036)" "atrium-native-Gfx1036" "vulkan" "alt"
    make_synth_dir "$work/synth-grp"       10100 "atrium-vk-icd (amd:0x1036)" "atrium-native-Gfx1036" "native" "grp"
    make_synth_dir "$work/synth-sigkill"   10200 "atrium-vk-icd (amd:0x1036)" "atrium-native-Gfx1036" "native" "alt"
    printf 'error: process didn'\''t exit successfully (signal: 9, SIGKILL)\n' >>"$work/synth-sigkill/pixel-reference.txt"

    selftest_ok=1
    sh "$0" --analyze-logs "$work/synth-pass" >"$work/sp.out" 2>&1 || selftest_ok=0
    if sh "$0" --analyze-logs "$work/synth-slow"      >"$work/sslow.out"     2>&1; then selftest_ok=0; fi
    if sh "$0" --analyze-logs "$work/synth-sw"        >"$work/ssw.out"       2>&1; then selftest_ok=0; fi
    if sh "$0" --analyze-logs "$work/synth-sw-native" >"$work/sswnative.out" 2>&1; then selftest_ok=0; fi
    if sh "$0" --analyze-logs "$work/synth-sw-pixel"  >"$work/sswpixel.out"  2>&1; then selftest_ok=0; fi
    if sh "$0" --analyze-logs "$work/synth-swap"      >"$work/sswap.out"     2>&1; then selftest_ok=0; fi
    if sh "$0" --analyze-logs "$work/synth-grp"       >"$work/sgrp.out"      2>&1; then selftest_ok=0; fi
    if sh "$0" --analyze-logs "$work/synth-sigkill"   >"$work/ssigkill.out"  2>&1; then selftest_ok=0; fi
    if [ "$selftest_ok" -eq 1 ]; then
        ok "--analyze-logs self-tests (1.02x pass; 1.05x D8 fail, software/cpu arm & pixel fail, swapped arm fail, grouped order fail, SIGKILL fail)"
    else
        bad "--analyze-logs self-tests failed"
    fi

    echo "[HOST / CPU EXECUTOR + LAVAPIPE — DIAGNOSTIC ONLY, NOT SILICON PRODUCT NUMBERS; Gate 1.3 requires --silicon on quiet iGPU]"
    gate_end
    exit $?
fi

# ==============================================================================
# Mode 2: --silicon (Wave 4 Gate 1.3 on quiet hardware iGPU)
# ==============================================================================
keep_work=0
if [ -n "$evidence_dir" ]; then
    mkdir -p "$evidence_dir"
    work=$evidence_dir
    keep_work=1
else
    work=$(mktemp -d "${TMPDIR:-/tmp}/ludus-stage1-native-silicon.XXXXXX")
fi
silicon_exec_pid=
cleanup_silicon() {
    if [ -n "${silicon_exec_pid:-}" ]; then
        kill "$silicon_exec_pid" 2>/dev/null || true
        wait "$silicon_exec_pid" 2>/dev/null || true
        silicon_exec_pid=
    fi
    if [ "$keep_work" -eq 0 ]; then
        rm -rf "$work"
    fi
}
trap cleanup_silicon EXIT INT TERM

gate_begin ludus-stage1-native-silicon $((11 + 2 * runs))

# 1. Quiet host load check (1-minute load average <= 1.0 unless --allow-busy).
if [ "$allow_busy" -eq 1 ]; then
    ok "quiet host check bypassed (--allow-busy)"
else
    if load1=$(python3 - <<'PY'
import os
import subprocess
import sys

load1 = None
if os.path.isfile("/proc/loadavg"):
    with open("/proc/loadavg", "r", encoding="utf-8") as fh:
        load1 = float(fh.read().split()[0])
else:
    out = subprocess.check_output(["sysctl", "-n", "vm.loadavg"], text=True).strip()
    toks = out.strip("{}").split()
    load1 = float(toks[0])
print(f"{load1:.2f}")
sys.exit(0 if load1 <= 1.0 else 1)
PY
    ); then
        ok "quiet host verified (1-min load=$load1 <= 1.00)"
    else
        bad "host is busy (1-min load=${load1:-unknown} > 1.00; pass --allow-busy only for debugging)"
    fi
fi

# 2. Build (or validate prebuilt) shaders, release binaries, AOT archive, and cooked lit yard bundle.
silicon_built=0
native_test_bin=
fuzz_test_bin=
if [ -n "$prebuilt_dir" ]; then
    comp_bin="$prebuilt_dir/bin/atrium-shader-compile"
    exec_bin="$prebuilt_dir/bin/atrium-gpu-native-executor"
    worker_bin="$prebuilt_dir/bin/ludus-worker"
    yard_bin="$prebuilt_dir/bin/ludus-yard"
    native_test_bin="$prebuilt_dir/bin/ludus-stage1-native-test"
    fuzz_test_bin="$prebuilt_dir/bin/atrium-gpu-native-proto-fuzz"
    shaders_dir="$prebuilt_dir/shaders"
    yard_bundle="$prebuilt_dir/bundle-lit"
    aot_file="$prebuilt_dir/ludus-gfx1036.aota"
    mint_exec=${GPU_MINT_EXEC:-$prebuilt_dir/bin/gpu-mint-exec}
    if [ -x "$comp_bin" ] && [ -x "$exec_bin" ] && [ -x "$worker_bin" ] && [ -x "$yard_bin" ] \
        && [ -x "$native_test_bin" ] && [ -x "$fuzz_test_bin" ] \
        && [ -s "$aot_file" ] && [ -f "$shaders_dir/scene.vert.spv" ] && [ -f "$yard_bundle/scene.ludus" ]; then
        silicon_built=1
        ok "prebuilt silicon kit validated ($prebuilt_dir)"
    else
        bad "prebuilt silicon kit incomplete ($prebuilt_dir)"
    fi
else
    comp_bin="$root/atrium-shader-compile/target/release/atrium-shader-compile"
    exec_bin="$root/atrium-gpu-native-executor/target/release/atrium-gpu-native-executor"
    worker_bin="$root/ludus-render/target/release/ludus-worker"
    cook_bin="$root/ludus-cook/target/release/ludus-cook"
    yard_bin="$root/ludus-yard/target/release/ludus-yard"
    shaders_dir="$root/ludus-render/shaders"
    yard_bundle="$work/yard-cooked"
    mint_exec=${GPU_MINT_EXEC:-bin/gpu-mint-exec}
    aot_file="$work/ludus-gfx1036.aota"
    if sh "$root/ludus-render/shaders/build.sh" >"$work/build-shaders.log" 2>&1 \
        && (cd "$root/atrium-shader-compile" && cargo build --locked --release) >"$work/build-comp.log" 2>&1 \
        && (cd "$root/atrium-gpu-native-executor" && cargo build --locked --release) >"$work/build-exec.log" 2>&1 \
        && (cd "$root/ludus-render" && cargo build --locked --release --bin ludus-worker) >"$work/build-worker.log" 2>&1 \
        && (cd "$root/ludus-cook" && cargo build --locked --release) >"$work/build-cook.log" 2>&1 \
        && (cd "$root/ludus-yard" && cargo build --locked --release) >"$work/build-yard.log" 2>&1 \
        && [ -x "$comp_bin" ] && [ -x "$exec_bin" ] && [ -x "$worker_bin" ] && [ -x "$cook_bin" ] && [ -x "$yard_bin" ] \
        && "$comp_bin" --aot-ludus --shaders "$shaders_dir" --out "$aot_file" --target gfx1036 >"$work/build-aot.log" 2>&1 \
        && [ -s "$aot_file" ] \
        && mkdir -p "$work/yard-src" \
        && python3 "$root/ludus-cook/fixtures/make-yard.py" "$work/yard-src" --figure --fountain --toon --lit >"$work/make-yard.log" 2>&1 \
        && "$cook_bin" "$work/yard-src/yard.gltf" "$yard_bundle" >"$work/cook.log" 2>&1; then
        silicon_built=1
        ok "silicon artifacts built and lit yard cooked"
    else
        bad "silicon artifact build or yard cook failed"
    fi
fi

# Start or attach to the real hardware native GPU executor (never CPU backend).
# When using gpu-mint-exec, run the serialized per-session mux so Vulkan
# (atrium-vk-icd) and Native (AGNP) sessions cleanly acquire and release the
# RDNA2 driver's single graphics queue in strict sequence.
silicon_native_sock=
silicon_attest_key=
if [ "$silicon_built" -eq 1 ]; then
    if [ -n "${LUDUS_NATIVE_GPU_SOCK:-}" ] && [ -S "$LUDUS_NATIVE_GPU_SOCK" ]; then
        # Caller provided a live minted broker door socket.
        silicon_native_sock="$LUDUS_NATIVE_GPU_SOCK"
    elif [ -x "$mint_exec" ]; then
        mkdir -p "$work/run" "$work/native-cache"
        chmod 0700 "$work/run" "$work/native-cache"
        silicon_attest_key="$work/run/attest.key"
        (umask 077 && dd if=/dev/urandom bs=32 count=1 of="$silicon_attest_key" >/dev/null 2>&1)
        silicon_native_sock="$work/run/native-gpu.sock"
        mux_bin=
        [ -n "$prebuilt_dir" ] && [ -x "$prebuilt_dir/bin/gpu-mint-mux" ] && mux_bin="$prebuilt_dir/bin/gpu-mint-mux"
        if [ -n "$mux_bin" ]; then
            mux_ready="$work/run/gpu-mux.ready"
            vk_sock=
            vk_exec=
            if [ -n "$prebuilt_dir" ] && [ -z "${VK_ICD_FILENAMES+x}" ] \
                && [ -f "$prebuilt_dir/lib/libatrium_vk_icd.so" ] \
                && [ -x "$prebuilt_dir/bin/aqueduct-gpu-host" ]; then
                mkdir -p "$work/vk-cache"
                chmod 0700 "$work/vk-cache"
                vk_sock="$work/run/vk-gpu.sock"
                vk_exec="$prebuilt_dir/bin/aqueduct-gpu-host"
            fi
            if [ -n "$vk_sock" ]; then
                "$mux_bin" \
                    --mint-exec "$mint_exec" \
                    --vk-sock "$vk_sock" \
                    --vk-exec "$vk_exec" \
                    --vk-cache-dir "$work/vk-cache" \
                    --native-sock "$silicon_native_sock" \
                    --native-exec "$exec_bin" \
                    --native-aot "$aot_file" \
                    --native-cache-dir "$work/native-cache" \
                    --attest-key-file "$silicon_attest_key" \
                    --log "$work/silicon-gpu-mux.log" \
                    --ready-file "$mux_ready" &
            else
                "$mux_bin" \
                    --mint-exec "$mint_exec" \
                    --native-sock "$silicon_native_sock" \
                    --native-exec "$exec_bin" \
                    --native-aot "$aot_file" \
                    --native-cache-dir "$work/native-cache" \
                    --attest-key-file "$silicon_attest_key" \
                    --log "$work/silicon-gpu-mux.log" \
                    --ready-file "$mux_ready" &
            fi
            silicon_exec_pid=$!
            wait_i=0
            while [ ! -f "$mux_ready" ] && [ "$wait_i" -lt 200 ]; do
                if ! kill -0 "$silicon_exec_pid" 2>/dev/null; then
                    break
                fi
                sleep 0.05
                wait_i=$((wait_i + 1))
            done
            if [ ! -S "$silicon_native_sock" ]; then
                silicon_native_sock=
            elif [ -n "$vk_sock" ] && [ -S "$vk_sock" ]; then
                printf '{"file_format_version": "1.0.0", "ICD": {"library_path": "%s/lib/libatrium_vk_icd.so", "api_version": "1.3.0"}}\n' \
                    "$prebuilt_dir" >"$work/run/atrium_icd.json"
                VK_ICD_FILENAMES="$work/run/atrium_icd.json"
                ATRIUM_VK_ICD_SOCKET="$vk_sock"
                export VK_ICD_FILENAMES ATRIUM_VK_ICD_SOCKET
            fi
        else
            ATRIUM_SHADER_ATTEST_KEY_FILE="$silicon_attest_key" \
            "$mint_exec" 0 "$exec_bin" \
                --backend gpu \
                --aot "$aot_file" \
                --cache-dir "$work/native-cache" \
                --listen "$silicon_native_sock" \
                >"$work/silicon-native-exec.log" 2>&1 &
            silicon_exec_pid=$!
            wait_i=0
            while [ ! -S "$silicon_native_sock" ] && [ "$wait_i" -lt 200 ]; do
                if ! kill -0 "$silicon_exec_pid" 2>/dev/null; then
                    break
                fi
                sleep 0.05
                wait_i=$((wait_i + 1))
            done
            if [ ! -S "$silicon_native_sock" ]; then
                silicon_native_sock=
            fi
        fi
    fi
fi

# Capture big-play-cleans.txt BEFORE alternating arms.
read_cleans_snapshot() {
    when=$1
    c=$(sysctl -n dev.atrium_gpu_amd_rdna2.0.cleans 2>/dev/null || echo unread)
    m=$(sysctl -n dev.atrium_gpu_amd_rdna2.0.clean_ms_max 2>/dev/null || echo unread)
    echo "LUDUS_GATE big-play cleans $when: $c longest-ms $m" >>"$work/big-play-cleans.txt"
}
: >"$work/big-play-cleans.txt"
read_cleans_snapshot before

: >"$work/run-order.txt"
: >"$work/fd-audit.txt"

# Helper: run one arm (V$r or N$r) inside the same boot, capturing peak RSS and timing.
run_silicon_arm() {
    arm_tag=$1
    backend_val=$2
    log_path="$work/arm-$arm_tag.log"
    if [ "$silicon_built" -ne 1 ]; then
        echo "FAIL: silicon artifacts did not build; refusing to execute stale binaries" >"$log_path"
        echo "$arm_tag" >>"$work/run-order.txt"
        return 1
    fi
    if [ "$backend_val" = "native" ] && { [ -z "$silicon_native_sock" ] || [ ! -S "$silicon_native_sock" ]; }; then
        echo "FAIL: hardware native GPU executor socket unavailable (set LUDUS_NATIVE_GPU_SOCK or GPU_MINT_EXEC)" >"$log_path"
        echo "$arm_tag" >>"$work/run-order.txt"
        return 1
    fi
    rc=0
    if [ -n "$silicon_attest_key" ]; then
        if [ "$(uname -s)" = "FreeBSD" ] && [ -x /usr/bin/time ]; then
            LUDUS_BACKEND="$backend_val" \
            LUDUS_TIME_PARTS=1 \
            LUDUS_NATIVE_GPU_SOCK="$silicon_native_sock" \
            LUDUS_NATIVE_SOCKET="$silicon_native_sock" \
            ATRIUM_SHADER_COMPILE_BIN="$comp_bin" \
            ATRIUM_SHADER_COMPILE="$comp_bin" \
            ATRIUM_SHADER_ATTEST_KEY_FILE="$silicon_attest_key" \
            /usr/bin/time -l \
                "$yard_bin" \
                --bundle "$yard_bundle" \
                --worker "$worker_bin" \
                --shaders "$shaders_dir" \
                --extent "$extent" \
                --frames "$frames" \
                >"$log_path" 2>&1 || rc=$?
        else
            LUDUS_BACKEND="$backend_val" \
            LUDUS_TIME_PARTS=1 \
            LUDUS_NATIVE_GPU_SOCK="$silicon_native_sock" \
            LUDUS_NATIVE_SOCKET="$silicon_native_sock" \
            ATRIUM_SHADER_COMPILE_BIN="$comp_bin" \
            ATRIUM_SHADER_COMPILE="$comp_bin" \
            ATRIUM_SHADER_ATTEST_KEY_FILE="$silicon_attest_key" \
            "$yard_bin" \
                --bundle "$yard_bundle" \
                --worker "$worker_bin" \
                --shaders "$shaders_dir" \
                --extent "$extent" \
                --frames "$frames" \
                >"$log_path" 2>&1 || rc=$?
        fi
    else
        # Caller-supplied live broker door: unset local compiler env overrides so
        # `NativeDevice` routes `ASCC` compiles through the broker door with its
        # in-memory per-boot HMAC key.
        if [ "$(uname -s)" = "FreeBSD" ] && [ -x /usr/bin/time ]; then
            env -u ATRIUM_SHADER_COMPILE_BIN -u ATRIUM_SHADER_COMPILE \
                -u LUDUS_SHADER_COMPILE_BIN -u ATRIUM_SHADER_ATTEST_KEY_FILE \
                -u ATRIUM_SHADER_ATTEST_KEY_FD \
                LUDUS_BACKEND="$backend_val" \
                LUDUS_TIME_PARTS=1 \
                LUDUS_NATIVE_GPU_SOCK="$silicon_native_sock" \
                LUDUS_NATIVE_SOCKET="$silicon_native_sock" \
                /usr/bin/time -l \
                    "$yard_bin" \
                    --bundle "$yard_bundle" \
                    --worker "$worker_bin" \
                    --shaders "$shaders_dir" \
                    --extent "$extent" \
                    --frames "$frames" \
                    >"$log_path" 2>&1 || rc=$?
        else
            env -u ATRIUM_SHADER_COMPILE_BIN -u ATRIUM_SHADER_COMPILE \
                -u LUDUS_SHADER_COMPILE_BIN -u ATRIUM_SHADER_ATTEST_KEY_FILE \
                -u ATRIUM_SHADER_ATTEST_KEY_FD \
                LUDUS_BACKEND="$backend_val" \
                LUDUS_TIME_PARTS=1 \
                LUDUS_NATIVE_GPU_SOCK="$silicon_native_sock" \
                LUDUS_NATIVE_SOCKET="$silicon_native_sock" \
                "$yard_bin" \
                    --bundle "$yard_bundle" \
                    --worker "$worker_bin" \
                    --shaders "$shaders_dir" \
                    --extent "$extent" \
                    --frames "$frames" \
                    >"$log_path" 2>&1 || rc=$?
        fi
    fi
    echo "$arm_tag" >>"$work/run-order.txt"
    return "$rc"
}

# Alternating loop: strictly V1, N1, V2, N2, V3, N3, ... inside ONE boot!
r=1
while [ "$r" -le "$runs" ]; do
    if run_silicon_arm "V$r" vulkan; then
        ok "silicon run V$r (vulkan) completed"
    else
        tail -15 "$work/arm-V$r.log" >&2 || true
        bad "silicon run V$r (vulkan) failed"
    fi
    if run_silicon_arm "N$r" native; then
        ok "silicon run N$r (native) completed"
    else
        tail -15 "$work/arm-N$r.log" >&2 || true
        bad "silicon run N$r (native) failed"
    fi
    r=$((r + 1))
done

# Capture big-play-cleans.txt AFTER alternating arms.
read_cleans_snapshot after

# Audit zero /dev/atrium-gpu* fds for atrium-shader-compile and a live ludus-worker --backend native.
if [ "$silicon_built" -eq 1 ] && [ -x "$comp_bin" ] \
    && "$comp_bin" --sandbox-check /etc/passwd >"$work/comp-fd.log" 2>&1; then
    echo "atrium-shader-compile gpu-fds 0" >>"$work/fd-audit.txt"
else
    echo "FAIL: atrium-shader-compile --sandbox-check failed" >>"$work/fd-audit.txt"
fi
fd_out=
if [ "$silicon_built" -eq 1 ] && [ -x "$worker_bin" ] && [ -n "$silicon_native_sock" ] && [ -S "$silicon_native_sock" ] \
    && fd_out=$(audit_live_worker_fds "$worker_bin" "$shaders_dir" "$comp_bin" "$silicon_native_sock" 1 2>&1); then
    printf '%s\n' "$fd_out" >>"$work/fd-audit.txt"
else
    printf 'FAIL: live ludus-worker fd audit failed (%s)\n' "${fd_out:-no hardware native socket}" >>"$work/fd-audit.txt"
fi

# Hardware-only adapter & arm integrity check.
if out=$(analyze_native_logs_py check-hw "$work" 0 2>&1); then
    ok "hardware adapters and alternating arm integrity ($out)"
else
    bad "hardware adapters and alternating arm integrity: $out"
fi

# Pixel-reference check on REAL hardware native executor vs fresco-3d CPU oracle.
# `LUDUS_NATIVE_REQUIRE_HW=1` connects directly to `$silicon_native_sock` and
# fails immediately if any software/CPU adapter is reported.
run_silicon_pixel_tests() {
    if [ -n "$prebuilt_dir" ]; then
        if [ -n "$silicon_attest_key" ]; then
            LUDUS_SHADERS="$shaders_dir" \
            LUDUS_NATIVE_GPU_SOCK="$silicon_native_sock" \
            LUDUS_NATIVE_SOCKET="$silicon_native_sock" \
            LUDUS_NATIVE_REQUIRE_HW=1 \
            ATRIUM_SHADER_COMPILE_BIN="$comp_bin" \
            ATRIUM_SHADER_COMPILE="$comp_bin" \
            ATRIUM_SHADER_ATTEST_KEY_FILE="$silicon_attest_key" \
            "$native_test_bin" \
                native_aot_zero_compiles_and_pixel_parity_against_vulkan_and_cpu_oracle \
                native_depth_prepass_and_custom_stage_asset_via_one_shot_compiler \
                native_large_chunked_uploads_row_striped_readback_and_export_share_over_unix_socket \
                native_timing_calibration_and_invalid_call_resilience \
                --exact --nocapture --test-threads=1
        else
            env -u ATRIUM_SHADER_COMPILE_BIN -u ATRIUM_SHADER_COMPILE \
                -u LUDUS_SHADER_COMPILE_BIN -u ATRIUM_SHADER_ATTEST_KEY_FILE \
                -u ATRIUM_SHADER_ATTEST_KEY_FD \
                LUDUS_SHADERS="$shaders_dir" \
                LUDUS_NATIVE_GPU_SOCK="$silicon_native_sock" \
                LUDUS_NATIVE_SOCKET="$silicon_native_sock" \
                LUDUS_NATIVE_REQUIRE_HW=1 \
                "$native_test_bin" \
                    native_aot_zero_compiles_and_pixel_parity_against_vulkan_and_cpu_oracle \
                    native_depth_prepass_and_custom_stage_asset_via_one_shot_compiler \
                    native_large_chunked_uploads_row_striped_readback_and_export_share_over_unix_socket \
                    native_timing_calibration_and_invalid_call_resilience \
                    --exact --nocapture --test-threads=1
        fi
    elif [ -n "$silicon_attest_key" ]; then
        (
            cd "$root/ludus-render" && \
            LUDUS_NATIVE_GPU_SOCK="$silicon_native_sock" \
            LUDUS_NATIVE_SOCKET="$silicon_native_sock" \
            LUDUS_NATIVE_REQUIRE_HW=1 \
            ATRIUM_SHADER_COMPILE_BIN="$comp_bin" \
            ATRIUM_SHADER_COMPILE="$comp_bin" \
            ATRIUM_SHADER_ATTEST_KEY_FILE="$silicon_attest_key" \
            cargo test --locked --release --test native_backend -- \
                native_aot_zero_compiles_and_pixel_parity_against_vulkan_and_cpu_oracle \
                native_depth_prepass_and_custom_stage_asset_via_one_shot_compiler \
                native_large_chunked_uploads_row_striped_readback_and_export_share_over_unix_socket \
                native_timing_calibration_and_invalid_call_resilience \
                --exact --nocapture --test-threads=1
        )
    else
        (
            cd "$root/ludus-render" && \
            env -u ATRIUM_SHADER_COMPILE_BIN -u ATRIUM_SHADER_COMPILE \
                -u LUDUS_SHADER_COMPILE_BIN -u ATRIUM_SHADER_ATTEST_KEY_FILE \
                -u ATRIUM_SHADER_ATTEST_KEY_FD \
                LUDUS_NATIVE_GPU_SOCK="$silicon_native_sock" \
                LUDUS_NATIVE_SOCKET="$silicon_native_sock" \
                LUDUS_NATIVE_REQUIRE_HW=1 \
                cargo test --locked --release --test native_backend -- \
                    native_aot_zero_compiles_and_pixel_parity_against_vulkan_and_cpu_oracle \
                    native_depth_prepass_and_custom_stage_asset_via_one_shot_compiler \
                    native_large_chunked_uploads_row_striped_readback_and_export_share_over_unix_socket \
                    native_timing_calibration_and_invalid_call_resilience \
                    --exact --nocapture --test-threads=1
        )
    fi
}
if [ "$silicon_built" -eq 1 ] && [ -n "$silicon_native_sock" ] && [ -S "$silicon_native_sock" ] \
    && run_silicon_pixel_tests >"$work/pixel-reference.txt" 2>&1 \
    && reconcile_cargo_log "$work/pixel-reference.txt" 4 >/dev/null \
    && out=$(analyze_native_logs_py check-pixel "$work" 0 2>&1); then
    ok "native hardware pixel-reference checks vs fresco-3d CPU oracle ($out)"
else
    tail -25 "$work/pixel-reference.txt" >&2 2>/dev/null || true
    bad "native hardware pixel-reference checks failed"
fi

# Stop our hardware GPU mux/executor before running isolation probes so no
# minted GPU fd interferes with si_quota / si_leftover / si_privreg.
if [ -n "${silicon_exec_pid:-}" ]; then
    kill "$silicon_exec_pid" 2>/dev/null || true
    wait "$silicon_exec_pid" 2>/dev/null || true
    silicon_exec_pid=
fi

# Non-reset isolation probes & verifications run FIRST so all pre-reset evidence
# and D8 timing results are captured and flushed before si_privreg triggers a
# real hardware iGPU reset.
if [ -n "$kit_dir" ] && [ -x "$kit_dir/bin/si-quota" ] && [ -x "$mint_exec" ]; then
    probe_rc=0
    timeout 120 "$mint_exec" 0 "$kit_dir/bin/si-quota" >"$work/si-quota.txt" 2>&1 || probe_rc=$?
    if [ "$probe_rc" -eq 124 ] || [ "$probe_rc" -ge 128 ]; then
        echo "FAIL: si-quota terminated by timeout or signal (rc=$probe_rc)" >>"$work/si-quota.txt"
    fi
fi
if out=$(analyze_native_logs_py check-quota "$work" 0 2>&1); then
    ok "si_quota isolation probe ($out)"
else
    bad "si_quota isolation probe: $out"
fi

if [ -n "$kit_dir" ] && [ -x "$kit_dir/bin/si-leftover" ]; then
    : >"$work/si-leftover.txt"
    for lmode in excl dummy slots; do
        echo "=== si-leftover SI_LEFT_ONLY=$lmode ===" >>"$work/si-leftover.txt"
        probe_rc=0
        SI_LEFT_ONLY="$lmode" timeout 60 "$kit_dir/bin/si-leftover" >>"$work/si-leftover.txt" 2>&1 || probe_rc=$?
        if [ "$probe_rc" -eq 124 ] || [ "$probe_rc" -ge 128 ]; then
            echo "FAIL: si-leftover ($lmode) terminated by timeout or signal (rc=$probe_rc)" >>"$work/si-leftover.txt"
        fi
    done
fi
if out=$(analyze_native_logs_py check-leftover "$work" 0 2>&1); then
    ok "si_leftover isolation probe ($out)"
else
    bad "si_leftover isolation probe: $out"
fi

# Zero GPU fds in ludus-worker and atrium-shader-compile.
if out=$(analyze_native_logs_py check-fds-cleans "$work" 0 2>&1); then
    ok "zero /dev/atrium-gpu* fds in worker/compiler ($out)"
else
    bad "zero /dev/atrium-gpu* fds check failed: $out"
fi

# big-play-cleans.txt valid numeric before/after counters.
if [ -s "$work/big-play-cleans.txt" ] \
    && ! grep -qi "unread" "$work/big-play-cleans.txt" \
    && grep -q "LUDUS_GATE big-play cleans before:" "$work/big-play-cleans.txt" \
    && grep -q "LUDUS_GATE big-play cleans after:" "$work/big-play-cleans.txt"; then
    ok "big-play-cleans.txt captured cleanly"
else
    bad "big-play-cleans.txt missing or unread"
fi

# Wire protocol fuzz suite.
if [ -n "$prebuilt_dir" ]; then
    if "$fuzz_test_bin" >"$work/fuzz.log" 2>&1 \
        && pf=$(reconcile_cargo_log "$work/fuzz.log" 1); then
        ok "atrium-gpu-native-proto fuzz_wire ($pf)"
    else
        bad "atrium-gpu-native-proto fuzz_wire failed"
    fi
else
    if (cd "$root/atrium-gpu-native-proto" && cargo test --locked --release --test fuzz_wire) >"$work/fuzz.log" 2>&1 \
        && pf=$(reconcile_cargo_log "$work/fuzz.log" 1); then
        ok "atrium-gpu-native-proto fuzz_wire ($pf)"
    else
        bad "atrium-gpu-native-proto fuzz_wire failed"
    fi
fi

# Automatic D8 bar: native_median <= vulkan_median * 1.03.
if out=$(analyze_native_logs_py d8 "$work" 0 2>&1); then
    ok "D8 performance bar passed ($out)"
else
    bad "D8 performance bar failed: $out"
fi

# Run si_privreg LAST (intentional iGPU reset + 60s ban) with before/after dmesg
# and disk sync so any reset hang leaves complete diagnostic evidence intact.
dmesg >"$work/dmesg-before-privreg.txt" 2>&1 || true
sync 2>/dev/null || true
echo "INFO: running si_privreg reset probe at $(date -u +%Y-%m-%dT%H:%M:%SZ)"
if [ -n "$kit_dir" ] && [ -x "$kit_dir/bin/si-privreg" ] && [ -x "$mint_exec" ]; then
    probe_rc=0
    timeout 120 "$mint_exec" 0 "$kit_dir/bin/si-privreg" >"$work/si-privreg.txt" 2>&1 || probe_rc=$?
    if [ "$probe_rc" -eq 124 ] || [ "$probe_rc" -ge 128 ]; then
        echo "FAIL: si-privreg terminated by timeout or signal (rc=$probe_rc)" >>"$work/si-privreg.txt"
    fi
fi
dmesg >"$work/dmesg-after-privreg.txt" 2>&1 || true
sync 2>/dev/null || true
if out=$(analyze_native_logs_py check-privreg "$work" 0 2>&1); then
    ok "si_privreg isolation probe ($out)"
else
    bad "si_privreg isolation probe: $out"
fi

gate_end
exit $?
