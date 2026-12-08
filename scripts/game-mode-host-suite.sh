#!/bin/sh
# game-mode-host-suite.sh: Wave 7 Track 4 unified host test, syntax, licence,
# and AGENTS.md static audit suite for all Game Mode crates and VM scripts.
#
# Usage:
#   sh scripts/game-mode-host-suite.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

TMP_WORK="$(mktemp -d /tmp/game-mode-host-suite.XXXXXX)"
cleanup() {
    rm -rf "$TMP_WORK"
}
trap cleanup EXIT INT TERM

# Expected checks:
#   1  minimum VM script count guard (>= 10 scripts)
#   N  sh -n per discovered scripts/game-mode-*-vm-check.sh (>= 10)
#   18 host cargo test --offline runs
#   2  standalone rustc --edition 2021 --test runs (frescod game_mode + frame_stats)
#   1  licence-audit.py --offline across all 19 Game Mode crate lockfiles
#   1  static AGENTS.md SAFETY: / wire unwrap audit across Game Mode Rust files
VM_SCRIPTS=""
VM_COUNT=0
for s in "$ROOT"/scripts/game-mode-*-vm-check.sh; do
    [ -e "$s" ] || continue
    VM_SCRIPTS="$VM_SCRIPTS $s"
    VM_COUNT=$((VM_COUNT + 1))
done

MIN_VM_SCRIPTS=10
EXPECTED_VM_CHECKS="$VM_COUNT"
if [ "$EXPECTED_VM_CHECKS" -lt "$MIN_VM_SCRIPTS" ]; then
    EXPECTED_VM_CHECKS="$MIN_VM_SCRIPTS"
fi

gate_begin game-mode-host-suite $((1 + EXPECTED_VM_CHECKS + 18 + 2 + 1 + 1))

printf '==> Checking VM gate script syntax (%d discovered, min %d)\n' "$VM_COUNT" "$MIN_VM_SCRIPTS"
if [ "$VM_COUNT" -ge "$MIN_VM_SCRIPTS" ]; then
    ok "vm-scripts count $VM_COUNT >= $MIN_VM_SCRIPTS"
else
    bad "vm-scripts count $VM_COUNT < $MIN_VM_SCRIPTS"
fi

for s in $VM_SCRIPTS; do
    base="$(basename "$s")"
    if sh -n "$s"; then
        ok "sh -n $base"
    else
        bad "sh -n $base"
    fi
done

run_cargo_test() {
    label="$1"
    dir="$2"
    shift 2
    log="$TMP_WORK/$(printf '%s' "$label" | tr '/ ' '__').log"
    if python3 - "$ROOT/$dir" "$log" "$@" <<'PY'
import os, subprocess, sys
cwd, log_path, *args = sys.argv[1:]
env = os.environ.copy()
env["TMPDIR"] = "/tmp"
try:
    with open(log_path, "wb") as lf:
        p = subprocess.run(
            ["cargo", "test", "--offline", *args],
            cwd=cwd,
            env=env,
            stdout=lf,
            stderr=subprocess.STDOUT,
            timeout=180,
        )
    sys.exit(p.returncode)
except subprocess.TimeoutExpired:
    with open(log_path, "ab") as lf:
        lf.write(b"\nTIMEOUT after 180s running cargo test\n")
    sys.exit(124)
PY
    then
        summary="$(grep -E 'test result:' "$log" | awk '
            {
                for (i = 1; i <= NF; i++) {
                    if ($i == "passed;") p += $(i-1)
                    if ($i == "failed;") f += $(i-1)
                    if ($i == "ignored;") ign += $(i-1)
                }
            }
            END { printf "%d passed, %d failed, %d ignored", p+0, f+0, ign+0 }
        ')"
        ok "cargo test $label ($summary)"
    else
        bad "cargo test $label"
        tail -n 30 "$log" >&2
    fi
}

run_standalone_rustc_test() {
    label="$1"
    src="$2"
    bin="$TMP_WORK/$(printf '%s' "$label" | tr '/ ' '__')"
    log="$bin.log"
    if rustc --edition 2021 --test "$ROOT/$src" -o "$bin" >"$log" 2>&1 && "$bin" >>"$log" 2>&1; then
        summary="$(grep -E 'test result:' "$log" | tail -n 1 | sed 's/^test result: ok\. //')"
        ok "rustc --test $label ($summary)"
    else
        bad "rustc --test $label"
        tail -n 30 "$log" >&2
    fi
}

printf '==> Running host cargo test --offline across Game Mode crates\n'
run_cargo_test "moderamen" "moderamen"
run_cargo_test "atrium-inspect" "atrium-inspect"
run_cargo_test "atrium-gpu-amd/rs-host-tests" "atrium-gpu-amd/rs-host-tests"
run_cargo_test "atrium-gpu-rs(--lib --bin game_mode_contention)" "atrium-gpu-rs" --lib --bin game_mode_contention
run_cargo_test "memfed" "memfed"
run_cargo_test "memoryd" "memoryd"
run_cargo_test "praeco" "praeco"
# choragus/tests/e2e.rs requires FreeBSD/Linux anonymous shared memory (Ring::create_anon);
# live FreeBSD 16 choragusd E2E is gated in scripts/game-mode-av-shm-vm-check.sh.
if [ "$(uname -s)" = "Darwin" ]; then
    run_cargo_test "choragus(--lib)" "choragus" --lib
else
    run_cargo_test "choragus" "choragus"
fi
run_cargo_test "forum-wm" "forum-wm"
run_cargo_test "forum-bar" "forum-bar"
run_cargo_test "forum-shelf" "forum-shelf"
run_cargo_test "curia" "curia"
run_cargo_test "portcullis(-p jaild -p opifex -p portcullis-toml)" "portcullis" -p jaild -p opifex -p portcullis-toml
run_cargo_test "mail/atrium-mail" "mail/atrium-mail"
run_cargo_test "atrium-liveupd" "atrium-liveupd"
run_cargo_test "peregrinus/peregrinus-bridge" "peregrinus/peregrinus-bridge"
run_cargo_test "fresco-protocol" "fresco-protocol"
run_cargo_test "fresco-client" "fresco-client"

printf '==> Running standalone rustc --test checks\n'
run_standalone_rustc_test "frescod/src/game_mode.rs" "frescod/src/game_mode.rs"
run_standalone_rustc_test "frescod/src/frame_stats.rs" "frescod/src/frame_stats.rs"

printf '==> Running offline licence-audit across Game Mode crates\n'
LICENCE_LOG="$TMP_WORK/licence-audit.log"
if python3 "$ROOT/scripts/licence-audit.py" --offline \
    moderamen atrium-inspect atrium-gpu-amd/rs-host-tests atrium-gpu-rs \
    memfed memoryd praeco choragus forum-wm forum-bar forum-shelf \
    curia portcullis mail/atrium-mail atrium-liveupd \
    peregrinus/peregrinus-bridge fresco-protocol fresco-client frescod >"$LICENCE_LOG" 2>&1; then
    LICENCE_LINE="$(cat "$LICENCE_LOG" | tr '\n' ' ' | sed 's/ *$//')"
    ok "licence-audit ($LICENCE_LINE)"
else
    bad "licence-audit"
    cat "$LICENCE_LOG" >&2
fi

printf '==> Running static AGENTS.md SAFETY/wire-unwrap audit\n'
AUDIT_LOG="$TMP_WORK/static-audit.log"
if python3 - "$ROOT" >"$AUDIT_LOG" 2>&1 <<'PY'
import pathlib
import re
import sys

root = pathlib.Path(sys.argv[1])
targets = [
    "moderamen/src",
    "atrium-inspect/src",
    "memfed/src",
    "curia/src/game_mode.rs",
    "portcullis/opifex/src/moderamen.rs",
    "portcullis/jaild/src/rctl.rs",
    "portcullis/jaild/src/pf.rs",
    "portcullis/portcullis-toml/src",
    "atrium-liveupd/src/game_mode.rs",
    "atrium-gpu-amd/rs-host-tests/src",
    "frescod/src/game_mode.rs",
    "frescod/src/frame_stats.rs",
    "atrium-gpu-rs/src/bin/game_mode_contention.rs",
    "praeco/src",
    "choragus/src/gamemode.rs",
    "peregrinus/peregrinus-bridge/src",
]

safety_only_targets = [
    "choragus/src",
]

missing_safety = []
wire_unwraps = []
checked_files = 0

def scan_file(f, check_unwraps):
    global checked_files
    checked_files += 1
    rel = f.relative_to(root)
    lines = f.read_text(errors="replace").splitlines()
    test_line = len(lines) + 1
    for i, l in enumerate(lines, 1):
        if l.strip() == "#[cfg(test)]":
            test_line = i
            break
    is_test_module = f.name == "tests.rs"
    for i, l in enumerate(lines[: test_line - 1], 1):
        code = l.split("//")[0]
        if re.search(r"\bunsafe\s*\{", code) or re.search(r"\bunsafe\s+fn\b", code):
            win = "\n".join(lines[max(0, i - 7) : i])
            if "SAFETY:" not in win:
                missing_safety.append(f"{rel}:{i}: {l.strip()}")
        if check_unwraps and not is_test_module and re.search(r"\.(unwrap|expect)\s*\(", code):
            # Exclude Mutex::lock().unwrap(), Praeco's checked slice, and static section helpers.
            if (
                ".lock().unwrap()" in code
                or 'expect("in notification section")' in code
                or 'expect("in app section")' in code
                or 'expect("listed")' in code
                or (f.name == "lib.rs" and f.parent.parent.name == "praeco")
            ):
                continue
            wire_unwraps.append(f"{rel}:{i}: {l.strip()}")

seen = set()
for t in targets:
    p = root / t
    files = [p] if p.is_file() else sorted(p.rglob("*.rs"))
    for f in files:
        if f not in seen:
            seen.add(f)
            scan_file(f, True)

for t in safety_only_targets:
    p = root / t
    files = [p] if p.is_file() else sorted(p.rglob("*.rs"))
    for f in files:
        if f not in seen:
            seen.add(f)
            scan_file(f, False)

print(f"checked_files={checked_files} missing_safety={len(missing_safety)} wire_unwraps={len(wire_unwraps)}")
for item in missing_safety:
    print(f"MISSING_SAFETY: {item}")
for item in wire_unwraps:
    print(f"WIRE_UNWRAP: {item}")
if missing_safety or wire_unwraps:
    sys.exit(1)
PY
then
    AUDIT_LINE="$(head -n 1 "$AUDIT_LOG")"
    ok "static SAFETY/wire-unwrap audit ($AUDIT_LINE)"
else
    bad "static SAFETY/wire-unwrap audit"
    cat "$AUDIT_LOG" >&2
fi

gate_end
