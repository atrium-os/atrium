# Shared POSIX sh helpers for the Atrium Stage 1 opaque-box E2E test suite.
# Sourced by scripts/stage1-e2e/run.sh and tier{1..4}_*.sh.
#
# Strict POSIX sh (compatible with Ubuntu dash and FreeBSD /bin/sh).
# Never export RUSTFLAGS globally; pass CROSS_RUSTFLAGS per command in a subshell.

if [ -n "${E2E_ROOT:-}" ]; then
    E2E_ROOT=$(cd "$E2E_ROOT" && pwd)
    if [ -z "${E2E_DIR:-}" ]; then
        E2E_DIR="$E2E_ROOT/scripts/stage1-e2e"
    fi
elif [ -n "${E2E_DIR:-}" ]; then
    E2E_DIR=$(cd "$E2E_DIR" && pwd)
    E2E_ROOT=$(cd "$E2E_DIR/../.." && pwd)
else
    E2E_LIB_DIR=$(cd "$(dirname "$0")" && pwd)
    case "$E2E_LIB_DIR" in
        */scripts/stage1-e2e)
            E2E_DIR=$E2E_LIB_DIR
            E2E_ROOT=$(cd "$E2E_DIR/../.." && pwd)
            ;;
        */scripts/stage1-e2e/lib)
            E2E_DIR=$(cd "$E2E_LIB_DIR/.." && pwd)
            E2E_ROOT=$(cd "$E2E_DIR/../.." && pwd)
            ;;
        *)
            if [ -d "$PWD/scripts/stage1-e2e" ]; then
                E2E_ROOT=$PWD
                E2E_DIR="$E2E_ROOT/scripts/stage1-e2e"
            else
                E2E_DIR=$E2E_LIB_DIR
                E2E_ROOT=$(cd "$E2E_DIR/../.." && pwd)
            fi
            ;;
    esac
fi

E2E_VK_ICD="${E2E_VK_ICD:-/usr/share/vulkan/icd.d/lvp_icd.json}"
E2E_AMD64_SYSROOT="${ATRIUM_AMD64_SYSROOT:-$HOME/atrium-vm-amd64/sysroot}"
E2E_ARM64_SYSROOT="${ATRIUM_ARM64_SYSROOT:-$HOME/atrium-vm/sysroot}"
E2E_VERBOSE="${STAGE1_E2E_VERBOSE:-0}"
E2E_CARGO_TIMEOUT="${STAGE1_E2E_CARGO_TIMEOUT:-300}"
E2E_CROSS_TIMEOUT="${STAGE1_E2E_CROSS_TIMEOUT:-420}"
E2E_PROBE_TIMEOUT="${STAGE1_E2E_PROBE_TIMEOUT:-15}"
E2E_LICENCE_TIMEOUT="${STAGE1_E2E_LICENCE_TIMEOUT:-600}"

E2E_WORK=""
E2E_LOG_DIR=""
E2E_PIDS=""

# Construct the forbidden scene-probe redirect regex without embedding the
# literal pattern anywhere in scripts/stage1-e2e/.
E2E_SCENE_PROBE_PAT='>''"[^"]*scene-''probe"'

e2e_log() {
    if [ "${E2E_VERBOSE:-0}" = "1" ]; then
        printf '[stage1-e2e] %s\n' "$*" >&2
    fi
}

e2e_init_work() {
    E2E_WORK=$(mktemp -d "${TMPDIR:-/tmp}/stage1-e2e.XXXXXX")
    if [ -n "${STAGE1_E2E_EVIDENCE:-}" ]; then
        mkdir -p "$STAGE1_E2E_EVIDENCE"
        E2E_LOG_DIR=$STAGE1_E2E_EVIDENCE
    else
        E2E_LOG_DIR="$E2E_WORK/logs"
        mkdir -p "$E2E_LOG_DIR"
    fi
}

e2e_register_pid() {
    if [ -n "${1:-}" ]; then
        E2E_PIDS="$E2E_PIDS $1"
    fi
}

e2e_cleanup() {
    if [ -n "${E2E_PIDS:-}" ]; then
        for _pid in $E2E_PIDS; do
            if kill -0 "$_pid" 2>/dev/null; then
                kill -TERM "$_pid" 2>/dev/null || true
            fi
        done
        sleep 0.2 2>/dev/null || true
        for _pid in $E2E_PIDS; do
            if kill -0 "$_pid" 2>/dev/null; then
                kill -KILL "$_pid" 2>/dev/null || true
            fi
        done
        E2E_PIDS=""
    fi
    if [ -n "${E2E_WORK:-}" ] && [ -d "$E2E_WORK" ]; then
        rm -rf "$E2E_WORK"
    fi
}

e2e_tier_finish() {
    _rc=$?
    e2e_cleanup
    if [ "${ended:-0}" -eq 0 ]; then
        printf '  FAIL %s: exited unexpectedly before gate_end (rc=%d)\n' "${GATE_NAME:-stage1-e2e}" "$_rc" >&2
        if [ "$_rc" -eq 0 ]; then
            exit 1
        fi
    fi
    exit "$_rc"
}

e2e_setup_tier_trap() {
    ended=0
    e2e_init_work
    trap 'e2e_tier_finish' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
}

# Bounded command execution using GNU timeout.
e2e_timeout() {
    _secs=$1
    shift
    timeout -k 5 "$_secs" "$@"
}

# Resolve relative path under $E2E_ROOT unless already absolute.
e2e_abs_path() {
    case "$1" in
        /*) printf '%s\n' "$1" ;;
        *)  printf '%s/%s\n' "$E2E_ROOT" "$1" ;;
    esac
}

e2e_require_crate() {
    _p=$(e2e_abs_path "$1")
    if [ ! -f "$_p/Cargo.toml" ]; then
        printf 'missing crate Cargo.toml: %s\n' "$_p/Cargo.toml" >&2
        return 1
    fi
    return 0
}

e2e_require_file() {
    _p=$(e2e_abs_path "$1")
    if [ ! -f "$_p" ]; then
        printf 'missing file: %s\n' "$_p" >&2
        return 1
    fi
    return 0
}

e2e_require_bin() {
    _p=$(e2e_abs_path "$1")
    if [ ! -x "$_p" ]; then
        printf 'missing or non-executable binary: %s\n' "$_p" >&2
        return 1
    fi
    return 0
}

e2e_require_lavapipe() {
    if [ ! -f "$E2E_VK_ICD" ]; then
        printf 'missing Lavapipe Vulkan ICD: %s\n' "$E2E_VK_ICD" >&2
        return 1
    fi
    return 0
}

# Locate compiled host binary (release preferred, debug fallback).
e2e_find_bin() {
    _crate=$(e2e_abs_path "$1")
    _name=$2
    if [ -x "$_crate/target/release/$_name" ]; then
        printf '%s\n' "$_crate/target/release/$_name"
        return 0
    fi
    if [ -x "$_crate/target/debug/$_name" ]; then
        printf '%s\n' "$_crate/target/debug/$_name"
        return 0
    fi
    return 1
}

# Build host binary/crate in a subshell with bounded timeout.
e2e_cargo_build_host() {
    _crate=$1
    _log=$2
    shift 2
    e2e_require_crate "$_crate" >"$_log" 2>&1 || return 1
    _abs=$(e2e_abs_path "$_crate")
    e2e_log "cargo build ($_crate): $*"
    if (cd "$_abs" && VK_ICD_FILENAMES="$E2E_VK_ICD" e2e_timeout "$E2E_CARGO_TIMEOUT" cargo build "$@") >"$_log" 2>&1; then
        return 0
    fi
    return 1
}

# Run cargo test in a crate with Lavapipe pinned and bounded timeout.
e2e_cargo_test() {
    _crate=$1
    _log=$2
    shift 2
    e2e_require_crate "$_crate" >"$_log" 2>&1 || return 1
    _abs=$(e2e_abs_path "$_crate")
    e2e_log "cargo test ($_crate): $*"
    if (cd "$_abs" && VK_ICD_FILENAMES="$E2E_VK_ICD" e2e_timeout "$E2E_CARGO_TIMEOUT" cargo test "$@") >"$_log" 2>&1; then
        return 0
    fi
    return 1
}

# Reconcile cargo test output: fail if missing/empty, fatal signal/failure
# markers appear, any started test binary lacks a matching 'test result:' line
# (anti-SIGKILL / anti-truncation), per-binary counts disagree, any test failed,
# or total passed < min_passed.
e2e_assert_cargo_ran() {
    _log=$1
    _min=${2:-1}
    if [ ! -s "$_log" ]; then
        printf 'cargo test log missing or empty: %s\n' "$_log" >&2
        return 1
    fi
    python3 - "$_log" "$_min" <<'PYEOF'
import re
import sys

log_path = sys.argv[1]
min_passed = int(sys.argv[2])
if min_passed < 1:
    sys.stderr.write(f"invalid min_passed={min_passed} (must be >= 1)\n")
    sys.exit(1)

with open(log_path, "r", encoding="utf-8", errors="replace") as f:
    text = f.read()

# Case-sensitive fatal signal / Cargo abort markers (avoids false positives on
# lowercase Rust test names such as `test handles_sigkill ... ok`).
fatal_re = re.compile(
    r"(?:\bSIGKILL\b|\bSIGSEGV\b|\bSIGABRT\b|\bSIGBUS\b|"
    r"signal:\s*\d+|"
    r"process didn't exit successfully|"
    r"^error:\s+test failed\b)",
    re.MULTILINE,
)
fatal_hit = fatal_re.search(text)
if fatal_hit:
    sys.stderr.write(
        f"cargo test log contains fatal failure marker ({fatal_hit.group(0)!r}) in {log_path}\n"
    )
    sys.exit(1)

running_re = re.compile(r"^running (\d+) tests?$", re.MULTILINE)
result_re = re.compile(
    r"^test result:\s+(ok|FAILED)\.\s+(\d+)\s+passed;\s+(\d+)\s+failed;\s+(\d+)\s+ignored"
    r"(?:;\s+(\d+)\s+measured)?",
    re.MULTILINE,
)

running_counts = [int(n) for n in running_re.findall(text)]
matches = result_re.findall(text)

if not matches:
    sys.stderr.write(f"no 'test result:' summary found in {log_path}\n")
    sys.exit(1)

if len(running_counts) != len(matches):
    sys.stderr.write(
        f"incomplete cargo test run in {log_path}: {len(running_counts)} "
        f"'running N test(s)' headers vs {len(matches)} 'test result:' summaries\n"
    )
    sys.exit(1)

total_passed = 0
total_failed = 0
any_failed = False
for idx, (expected_n, m) in enumerate(zip(running_counts, matches)):
    status, passed_s, failed_s, ignored_s, measured_s = m
    passed = int(passed_s)
    failed = int(failed_s)
    ignored = int(ignored_s)
    measured = int(measured_s) if measured_s else 0
    total_passed += passed
    total_failed += failed
    if status != "ok" or failed > 0:
        any_failed = True
    if passed + failed + ignored + measured != expected_n:
        sys.stderr.write(
            f"cargo test count mismatch in binary #{idx + 1} of {log_path}: "
            f"running {expected_n} != {passed}+{failed}+{ignored}+{measured}\n"
        )
        sys.exit(1)

if any_failed or total_failed > 0:
    sys.stderr.write(f"cargo test had failures: passed={total_passed} failed={total_failed}\n")
    sys.exit(1)

if total_passed < min_passed:
    sys.stderr.write(f"cargo test ran too few tests: passed={total_passed} < min={min_passed}\n")
    sys.exit(1)

sys.exit(0)
PYEOF
}

# Reconcile specific expected test names in a cargo test log.
# Stops immediately on FAILED, ignored (with or without reason), or the start of
# another test line / summary line so a skipped or truncated test cannot borrow
# a subsequent test's "ok".
e2e_assert_cargo_test_names() {
    _log=$1
    _names=$2
    if [ ! -s "$_log" ]; then
        printf 'cargo test log missing or empty: %s\n' "$_log" >&2
        return 1
    fi
    _want=0
    _got=0
    for _name in $_names; do
        _want=$((_want + 1))
        if awk -v name="$_name" '
            {
                is_target = (index($0, "test " name " ...") || index($0, "::" name " ..."))
                if (is_target) {
                    open = 1
                } else if (open && (/^test / || /^test result:/)) {
                    exit
                }
            }
            open && /(^|\.\.\. )ignored(,|$)/ { exit }
            open && /(^|\.\.\. )FAILED$/ { exit }
            open && /(^|\.\.\. )ok$/ { found = 1; exit }
            END { exit !found }' "$_log"; then
            _got=$((_got + 1))
        else
            printf 'expected test did not pass: %s\n' "$_name" >&2
        fi
    done
    [ "$_want" -gt 0 ] && [ "$_want" -eq "$_got" ]
}

# Build a crate for FreeBSD amd64 or arm64 in an isolated subshell.
# Never exports RUSTFLAGS globally.
e2e_cross_build() {
    _arch=$1
    _crate=$2
    _log=$3
    shift 3
    e2e_require_crate "$_crate" >"$_log" 2>&1 || return 1
    case "$_arch" in
        amd64)
            _target="x86_64-unknown-freebsd"
            _sysroot="$E2E_AMD64_SYSROOT"
            ;;
        arm64)
            _target="aarch64-unknown-freebsd"
            _sysroot="$E2E_ARM64_SYSROOT"
            ;;
        *)
            printf 'unsupported cross-build arch: %s\n' "$_arch" >"$_log"
            return 1
            ;;
    esac
    if [ ! -f "$_sysroot/usr/lib/Scrt1.o" ]; then
        printf 'missing FreeBSD sysroot CRT: %s/usr/lib/Scrt1.o\n' "$_sysroot" >"$_log"
        return 1
    fi
    _abs=$(e2e_abs_path "$_crate")
    e2e_log "cross-build ($_arch -> $_target) $_crate"
    (
        S="$_sysroot"
        CROSS_RUSTFLAGS="-C link-arg=--sysroot=$S -C link-arg=-L$S/lib -C link-arg=-L$S/usr/lib -C link-arg=--dynamic-linker=/libexec/ld-elf.so.1 -C link-arg=$S/usr/lib/Scrt1.o -C link-arg=$S/usr/lib/crti.o -C link-arg=$S/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$S/usr/lib/crtendS.o -C link-arg=$S/usr/lib/crtn.o"
        cd "$_abs" && RUSTFLAGS="$CROSS_RUSTFLAGS" e2e_timeout "$E2E_CROSS_TIMEOUT" cargo build --release --target "$_target" "$@"
    ) >"$_log" 2>&1
}

# Verify a cross-linked FreeBSD 16.0 PIE ELF binary via file(1).
e2e_verify_freebsd_elf() {
    _bin=$(e2e_abs_path "$1")
    _arch_pat=$2
    if [ ! -f "$_bin" ]; then
        printf 'missing ELF artifact: %s\n' "$_bin" >&2
        return 1
    fi
    _info=$(file -b "$_bin" 2>&1) || return 1
    case "$_info" in
        *"ELF 64-bit LSB"*"(FreeBSD)"*"interpreter /libexec/ld-elf.so.1"*"for FreeBSD 16.0"*)
            ;;
        *)
            printf 'ELF header mismatch for %s: %s\n' "$_bin" "$_info" >&2
            return 1
            ;;
    esac
    case "$_info" in
        *"$_arch_pat"*)
            return 0
            ;;
        *)
            printf 'ELF arch mismatch (expected %s) for %s: %s\n' "$_arch_pat" "$_bin" "$_info" >&2
            return 1
            ;;
    esac
}

# Verify a cross-built FreeBSD .rlib artifact exists, is non-empty, is a valid ar
# archive, and contains a FreeBSD ELF64 relocatable object matching the target arch.
# Supports both standard target/<target>/release/ layouts and Cargo's shared
# build-dir layout (.cargo/config.toml: build-dir = "{cargo-cache-home}/atrium-build").
e2e_verify_freebsd_rlib() {
    _crate=$(e2e_abs_path "$1")
    _target=$2
    _lib=$3
    python3 - "$_crate" "$_target" "$_lib" <<'PYEOF'
import glob
import json
import os
import subprocess
import sys

crate_dir = sys.argv[1]
target = sys.argv[2]
lib_name = sys.argv[3]

arch_map = {
    "x86_64-unknown-freebsd": "x86-64",
    "aarch64-unknown-freebsd": "ARM aarch64",
}
if target not in arch_map:
    sys.stderr.write(f"unsupported FreeBSD target triple: {target}\n")
    sys.exit(1)
expected_arch = arch_map[target]

manifest = os.path.join(crate_dir, "Cargo.toml")
if not os.path.isfile(manifest):
    sys.stderr.write(f"missing crate Cargo.toml: {manifest}\n")
    sys.exit(1)

cargo_home = os.environ.get("CARGO_HOME") or os.path.expanduser("~/.cargo")
target_dir = os.path.join(crate_dir, "target")
build_dirs = []
pkg_names = []

proc = subprocess.run(
    ["cargo", "metadata", "--format-version", "1", "--no-deps"],
    cwd=crate_dir,
    capture_output=True,
    text=True,
    timeout=30,
)
if proc.returncode == 0:
    try:
        meta = json.loads(proc.stdout)
        if meta.get("target_directory"):
            target_dir = meta["target_directory"]
        if meta.get("build_directory"):
            build_dirs.append(meta["build_directory"])
        real_manifest = os.path.realpath(manifest)
        for pkg in meta.get("packages", []):
            if os.path.realpath(pkg.get("manifest_path", "")) == real_manifest:
                if pkg.get("name"):
                    pkg_names.append(pkg["name"])
                break
    except ValueError:
        pass

for extra_bd in (
    os.environ.get("CARGO_BUILD_BUILD_DIR"),
    os.path.join(cargo_home, "atrium-build"),
):
    if extra_bd and extra_bd not in build_dirs:
        build_dirs.append(extra_bd)

base_pkg = os.path.basename(crate_dir.rstrip(os.sep))
for candidate_pkg in (base_pkg, base_pkg.replace("_", "-"), lib_name.replace("_", "-")):
    if candidate_pkg and candidate_pkg not in pkg_names:
        pkg_names.append(candidate_pkg)

patterns = [
    os.path.join(target_dir, target, "release", f"lib{lib_name}.rlib"),
    os.path.join(target_dir, target, "release", "deps", f"lib{lib_name}-*.rlib"),
]
for bd in build_dirs:
    for pn in pkg_names:
        patterns.append(
            os.path.join(bd, target, "release", "build", pn, "*", "out", f"lib{lib_name}-*.rlib")
        )
    patterns.append(os.path.join(bd, target, "release", "deps", f"lib{lib_name}-*.rlib"))

candidates = []
seen = set()
for pat in patterns:
    for path in glob.glob(pat):
        if path in seen:
            continue
        seen.add(path)
        try:
            st = os.stat(path)
            if os.path.isfile(path) and st.st_size > 0:
                candidates.append((st.st_mtime, path))
        except OSError:
            pass

if not candidates:
    sys.stderr.write(
        f"missing FreeBSD rlib for {lib_name} ({target}) in {target_dir} or {build_dirs}\n"
    )
    sys.exit(1)

candidates.sort(key=lambda item: item[0], reverse=True)
rlib_path = candidates[0][1]

f_rlib = subprocess.run(["file", "-b", rlib_path], capture_output=True, text=True, timeout=10)
if f_rlib.returncode != 0 or "ar archive" not in f_rlib.stdout:
    sys.stderr.write(f"invalid rlib archive {rlib_path}: {f_rlib.stdout.strip()}\n")
    sys.exit(1)

ar_list = subprocess.run(["ar", "t", rlib_path], capture_output=True, text=True, timeout=10)
if ar_list.returncode != 0:
    sys.stderr.write(f"ar t failed on {rlib_path}: {ar_list.stderr.strip()}\n")
    sys.exit(1)

objs = [line.strip() for line in ar_list.stdout.splitlines() if line.strip().endswith(".o")]
if not objs:
    sys.stderr.write(f"rlib contains no .o object members: {rlib_path}\n")
    sys.exit(1)

ar_extract = subprocess.run(["ar", "p", rlib_path, objs[0]], capture_output=True, timeout=10)
if ar_extract.returncode != 0 or not ar_extract.stdout:
    sys.stderr.write(f"ar p failed for {objs[0]} in {rlib_path}\n")
    sys.exit(1)

f_obj = subprocess.run(["file", "-b", "-"], input=ar_extract.stdout, capture_output=True, timeout=10)
obj_desc = f_obj.stdout.decode("utf-8", errors="replace").strip()
if (
    f_obj.returncode != 0
    or "ELF 64-bit LSB relocatable" not in obj_desc
    or "(FreeBSD)" not in obj_desc
    or expected_arch not in obj_desc
):
    sys.stderr.write(
        f"rlib object arch/OS mismatch for {rlib_path} ({objs[0]}): "
        f"expected FreeBSD {expected_arch}, got: {obj_desc}\n"
    )
    sys.exit(1)

sys.exit(0)
PYEOF
}

# Walk the FULL resolved transitive dependency graph via cargo metadata and fail
# if any comma-separated forbidden crate name appears.
e2e_check_forbidden_deps() {
    _crate=$1
    _forbidden=$2
    _target_arg=${3:-}
    e2e_require_crate "$_crate" || return 1
    _manifest="$(e2e_abs_path "$_crate")/Cargo.toml"
    python3 - "$_manifest" "$_forbidden" "$_target_arg" <<'PYEOF'
import collections
import json
import subprocess
import sys

manifest = sys.argv[1]
forbidden = {x.strip() for x in sys.argv[2].split(",") if x.strip()}
target_arg = sys.argv[3].strip()

cmd = ["cargo", "metadata", "--manifest-path", manifest, "--format-version", "1"]
if target_arg:
    cmd.extend(["--filter-platform", target_arg])

proc = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
if proc.returncode != 0:
    sys.stderr.write(f"cargo metadata failed for {manifest}: {proc.stderr.strip()}\n")
    sys.exit(1)

meta = json.loads(proc.stdout)
pkg_by_id = {p["id"]: p for p in meta.get("packages", [])}
resolve = meta.get("resolve") or {}
nodes_by_id = {n["id"]: n for n in resolve.get("nodes", [])}

root_id = resolve.get("root")
if not root_id:
    for p in meta.get("packages", []):
        if p.get("manifest_path") == manifest:
            root_id = p["id"]
            break
if not root_id or root_id not in nodes_by_id:
    sys.stderr.write(f"could not resolve root package for {manifest}\n")
    sys.exit(1)

visited = set()
queue = collections.deque([root_id])
found_names = set()
while queue:
    nid = queue.popleft()
    if nid in visited:
        continue
    visited.add(nid)
    pkg = pkg_by_id.get(nid)
    if pkg:
        found_names.add(pkg["name"])
    node = nodes_by_id.get(nid, {})
    for dep_id in node.get("dependencies", []):
        if dep_id not in visited:
            queue.append(dep_id)

hits = sorted(found_names & forbidden)
if hits:
    sys.stderr.write(f"forbidden transitive dependencies in {manifest}: {', '.join(hits)}\n")
    sys.exit(1)
sys.exit(0)
PYEOF
}

# Verify direct normal dependencies of a crate are a subset of comma-separated allowed crates.
e2e_check_direct_deps_subset() {
    _crate=$1
    _allowed=$2
    e2e_require_crate "$_crate" || return 1
    _manifest="$(e2e_abs_path "$_crate")/Cargo.toml"
    python3 - "$_manifest" "$_allowed" <<'PYEOF'
import json
import subprocess
import sys

manifest = sys.argv[1]
allowed = {x.strip() for x in sys.argv[2].split(",") if x.strip()}

proc = subprocess.run(
    ["cargo", "metadata", "--manifest-path", manifest, "--format-version", "1", "--no-deps"],
    capture_output=True, text=True, timeout=60,
)
if proc.returncode != 0:
    sys.stderr.write(f"cargo metadata --no-deps failed for {manifest}: {proc.stderr.strip()}\n")
    sys.exit(1)

meta = json.loads(proc.stdout)
pkgs = [p for p in meta.get("packages", []) if p.get("manifest_path") == manifest]
if not pkgs:
    pkgs = meta.get("packages", [])[:1]
if not pkgs:
    sys.stderr.write(f"no package found in {manifest}\n")
    sys.exit(1)

direct_normal = {
    d["name"] for d in pkgs[0].get("dependencies", [])
    if d.get("kind") is None
}
unexpected = sorted(direct_normal - allowed)
if unexpected:
    sys.stderr.write(f"unexpected direct normal dependencies in {manifest}: {', '.join(unexpected)}\n")
    sys.exit(1)
sys.exit(0)
PYEOF
}

# Run scripts/licence-audit.py and assert exit 0, "0 failing, 0 not checked",
# every directory contains Cargo.lock, and lockfiles >= max(1, expected_count).
e2e_audit_licences() {
    _log=$1
    _expect_locks=$2
    shift 2
    for _dir in "$@"; do
        _abs=$(e2e_abs_path "$_dir")
        if [ ! -f "$_abs/Cargo.lock" ]; then
            printf 'missing Cargo.lock in %s\n' "$_dir" >"$_log"
            return 1
        fi
    done
    if ! e2e_timeout "$E2E_LICENCE_TIMEOUT" python3 "$E2E_ROOT/scripts/licence-audit.py" "$@" >"$_log" 2>&1; then
        return 1
    fi
    python3 - "$_log" "$_expect_locks" <<'PYEOF'
import re
import sys

with open(sys.argv[1], "r", encoding="utf-8", errors="replace") as f:
    out = f.read()
expect = max(1, int(sys.argv[2]))
m = re.search(r"licence-audit:\s+(\d+)\s+lockfiles,\s+\d+\s+crate versions,\s+(\d+)\s+failing,\s+(\d+)\s+not checked", out)
if not m:
    sys.stderr.write(f"missing licence-audit summary line in {sys.argv[1]}\n")
    sys.exit(1)
locks, failing, unchecked = int(m.group(1)), int(m.group(2)), int(m.group(3))
if failing != 0 or unchecked != 0 or locks < expect:
    sys.stderr.write(f"licence-audit mismatch: locks={locks} (expect>={expect}) failing={failing} unchecked={unchecked}\n")
    sys.exit(1)
sys.exit(0)
PYEOF
}

# Verify a child gate.sh script printed a valid "<name>: <K> ok, 0 failed" line
# with K >= max(1, min_ok), zero failing gate summary lines anywhere in log, and
# zero gate.sh under-count diagnostics.
# For a concrete gate_name, requires exact uniqueness (len == 1).
# Pass "*" as gate_name to allow >= 1 anonymous gate summary lines (all 0 failed).
e2e_verify_gate_output() {
    _log=$1
    _gate_name=$2
    _min_ok=$3
    if [ ! -s "$_log" ]; then
        printf 'gate output log missing or empty: %s\n' "$_log" >&2
        return 1
    fi
    python3 - "$_log" "$_gate_name" "$_min_ok" <<'PYEOF'
import re
import sys

with open(sys.argv[1], "r", encoding="utf-8", errors="replace") as f:
    out = f.read()
name = sys.argv[2]
min_ok = max(1, int(sys.argv[3]))

if re.search(r"only \d+ of \d+ checks ran|no checks ran", out):
    sys.stderr.write(f"gate under-count diagnostic detected in {sys.argv[1]}\n")
    sys.exit(1)

any_gate_re = re.compile(
    r"^([^\s:][^:\n]*):\s+(\d+)\s+ok,\s+(\d+)\s+failed\s*$", re.MULTILINE
)
all_summaries = any_gate_re.findall(out)
for g_name, g_ok, g_fail in all_summaries:
    if int(g_fail) != 0:
        sys.stderr.write(
            f"failing gate summary found in {sys.argv[1]}: {g_name}: {g_ok} ok, {g_fail} failed\n"
        )
        sys.exit(1)

if name == "*":
    matches = [(g_name, int(ok_s), int(fail_s)) for g_name, ok_s, fail_s in all_summaries]
    if len(matches) < 1:
        sys.stderr.write(f"expected >= 1 gate summary line in {sys.argv[1]}, found 0\n")
        sys.exit(1)
    for g_name, g_ok, g_fail in matches:
        if g_ok < 1 or g_fail != 0:
            sys.stderr.write(
                f"wildcard gate summary invalid in {sys.argv[1]}: {g_name}: {g_ok} ok, {g_fail} failed\n"
            )
            sys.exit(1)
    ok_n, fail_n = matches[-1][1], matches[-1][2]
else:
    pat = re.compile(
        r"^" + re.escape(name) + r":\s+(\d+)\s+ok,\s+(\d+)\s+failed\s*$", re.MULTILINE
    )
    matches = pat.findall(out)
    if len(matches) != 1:
        sys.stderr.write(
            f"expected exactly 1 gate summary line for {name} in {sys.argv[1]}, found {len(matches)}\n"
        )
        sys.exit(1)
    ok_n, fail_n = int(matches[0][0]), int(matches[0][1])

if fail_n != 0 or ok_n < min_ok:
    sys.stderr.write(
        f"gate {name} failed verification: {ok_n} ok (min {min_ok}), {fail_n} failed\n"
    )
    sys.exit(1)
sys.exit(0)
PYEOF
}

# Run a command under e2e_timeout with stdin=/dev/null, capturing stdout+stderr
# to <_log>, and succeed ONLY when the command rejects cleanly:
#   - 1 <= rc <= 123 (rejects rc=0, timeout=124, timeout/exec/ENOENT=125..127,
#     and all fatal signals >= 128 including SIGABRT=134, SIGKILL=137, SIGSEGV=139)
#   - zero panic / backtrace / OOM / fatal runtime crash markers in output.
# Usage: e2e_expect_clean_reject <timeout_secs> <log_path> <cmd> [args...]
e2e_expect_clean_reject() {
    _ecr_secs=$1
    _ecr_log=$2
    shift 2
    _ecr_rc=0
    e2e_timeout "$_ecr_secs" "$@" >"$_ecr_log" 2>&1 </dev/null || _ecr_rc=$?
    if [ "$_ecr_rc" -lt 1 ] || [ "$_ecr_rc" -gt 123 ]; then
        printf 'FAIL: expected clean rejection (rc in 1..123, no timeout/signal/exec-error), got rc=%d\n' "$_ecr_rc" >>"$_ecr_log"
        printf 'e2e_expect_clean_reject: bad rc=%d (log=%s)\n' "$_ecr_rc" "$_ecr_log" >&2
        return 1
    fi
    if grep -Eq 'panicked at|RUST_BACKTRACE|fatal runtime error|memory allocation of [0-9]+ bytes failed|stack overflow|Segmentation fault|Bus error|Aborted \(core dumped\)' "$_ecr_log"; then
        printf 'FAIL: command rejected with panic/OOM/crash marker (rc=%d)\n' "$_ecr_rc" >>"$_ecr_log"
        printf 'e2e_expect_clean_reject: panic/OOM/crash marker detected (rc=%d, log=%s)\n' "$_ecr_rc" "$_ecr_log" >&2
        return 1
    fi
    return 0
}

# Invoke scripts/ludus-stage1-native-gate.sh in its supported host-mode form
# without assuming an uncontracted CLI flag name.
# Usage: e2e_run_native_gate_host <script_path> <timeout_secs> <log_file> <vk_icd>
e2e_run_native_gate_host() {
    _ng_script=$1
    _ng_timeout=$2
    _ng_log=$3
    _ng_icd=$4
    if grep -qE -- '(^|[^A-Za-z0-9_-])--host([^A-Za-z0-9_-]|$)' "$_ng_script"; then
        VK_ICD_FILENAMES="$_ng_icd" e2e_timeout "$_ng_timeout" sh "$_ng_script" --host >"$_ng_log" 2>&1 </dev/null
    elif grep -qE -- '(^|[^A-Za-z0-9_-])--dry-run([^A-Za-z0-9_-]|$)' "$_ng_script"; then
        VK_ICD_FILENAMES="$_ng_icd" e2e_timeout "$_ng_timeout" sh "$_ng_script" --dry-run >"$_ng_log" 2>&1 </dev/null
    elif grep -qE -- 'MODE=host|HOST_ONLY=' "$_ng_script"; then
        MODE=host HOST_ONLY=1 VK_ICD_FILENAMES="$_ng_icd" e2e_timeout "$_ng_timeout" sh "$_ng_script" >"$_ng_log" 2>&1 </dev/null
    else
        VK_ICD_FILENAMES="$_ng_icd" e2e_timeout "$_ng_timeout" sh "$_ng_script" >"$_ng_log" 2>&1 </dev/null
    fi
}

# Probe live ludus-worker backend selection over a closed AF_UNIX socketpair.
# Modes:
#   default — --backend omitted, backend env vars unset; MUST boot Lavapipe/Vulkan cleanly
#   vulkan  — --backend vulkan; MUST boot Lavapipe/Vulkan cleanly
#   native  — --backend native; MUST accept CLI flag (no rc=2 / CLI usage error, no hang/panic/signal)
# Usage: e2e_probe_ludus_worker_backend <bin> <shaders_dir> <vk_icd> <mode> <log_file>
e2e_probe_ludus_worker_backend() {
    _w_bin=$1
    _w_shaders=$2
    _w_icd=$3
    _w_mode=$4
    _w_log=$5
    python3 - "$_w_bin" "$_w_shaders" "$_w_icd" "$_w_mode" >"$_w_log" 2>&1 <<'PYEOF'
import os
import socket
import subprocess
import sys

bin_path, shaders_dir, vk_icd, mode = sys.argv[1:5]
env = os.environ.copy()
for k in ("LUDUS_BACKEND", "ATRIUM_LUDUS_BACKEND", "LUDUS_RENDER_BACKEND"):
    env.pop(k, None)
env["VK_ICD_FILENAMES"] = vk_icd

cmd = [
    bin_path,
    "--token", "4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e",
    "--generation", "1",
    "--scene-limit", "65536",
    "--extent", "64x64",
    "--shadow-side", "64",
    "--shaders", shaders_dir,
]
if mode in ("vulkan", "native"):
    cmd.extend(["--backend", mode])

s_app, s_wk = socket.socketpair(socket.AF_UNIX, socket.SOCK_STREAM)
try:
    s_app.close()  # clean EOF after worker initializes device & logs adapter
    try:
        proc = subprocess.run(
            cmd, stdin=s_wk, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            env=env, timeout=15,
        )
    except subprocess.TimeoutExpired:
        sys.stderr.write(f"worker {mode} timed out after 15s\n")
        sys.exit(1)
finally:
    s_wk.close()

err = proc.stderr.decode("utf-8", errors="replace")
out = proc.stdout.decode("utf-8", errors="replace")
sys.stdout.write(out)
sys.stderr.write(err)

if proc.returncode < 0 or proc.returncode >= 124:
    sys.stderr.write(f"worker terminated abnormally: rc={proc.returncode}\n")
    sys.exit(1)
if "panicked at" in err or "fatal runtime error" in err:
    sys.stderr.write("worker panicked\n")
    sys.exit(1)

low = err.lower()
if mode in ("default", "vulkan"):
    if proc.returncode != 0:
        sys.stderr.write(f"worker {mode} exited non-zero: rc={proc.returncode}\n")
        sys.exit(1)
    if "ludus-worker: adapter:" not in low or ("llvmpipe" not in low and "lavapipe" not in low):
        sys.stderr.write(f"worker {mode} did not initialize Lavapipe/Vulkan adapter\n")
        sys.exit(1)
    if "atrium-gpu-native" in low:
        sys.stderr.write(f"worker {mode} unexpectedly selected native backend\n")
        sys.exit(1)
elif mode == "native":
    if proc.returncode == 2:
        sys.stderr.write("worker exited 2 (CLI usage error) on --backend native\n")
        sys.exit(1)
    for bad in ("invalid argument", "unknown flag", "unknown option", "unexpected argument", "bad --backend", "usage:"):
        if bad in low:
            sys.stderr.write(f"worker rejected --backend native as CLI error: {bad}\n")
            sys.exit(1)
else:
    sys.stderr.write(f"unsupported worker probe mode: {mode}\n")
    sys.exit(1)
sys.exit(0)
PYEOF
}

# Record a single gate check result cleanly without aborting under set -e.
e2e_record() {
    _id=$1
    _desc=$2
    _rc=$3
    _detail=${4:-}
    if [ "$_rc" -eq 0 ]; then
        ok "$_id: $_desc"
    elif [ -n "$_detail" ]; then
        bad "$_id: $_desc ($_detail)"
    else
        bad "$_id: $_desc"
    fi
}

# Summarize first error line of a log file for concise failure diagnostics.
# Prints nothing (empty string) when the log is missing or empty so callers can
# chain fallbacks with `[ -n "$_hint" ] || _hint=$(e2e_log_hint "$prev_log")`.
e2e_log_hint() {
    _log=$1
    if [ ! -s "$_log" ]; then
        return 0
    fi
    _line=$(grep -m 1 -E 'FAIL|error(\[|:)|panicked|missing|forbidden|mismatch|not found' "$_log" 2>/dev/null || true)
    if [ -z "$_line" ]; then
        _line=$(awk 'NF { line = $0 } END { print line }' "$_log" 2>/dev/null || true)
    fi
    printf '%s' "$_line" | tr '\n\r' '  ' | cut -c 1-140
}
