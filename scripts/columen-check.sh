#!/bin/sh
# Check the Columen workspace (the microkernel research track): format,
# lints as errors, unit and random tests, and optionally the Kani proofs.
#
# Usage: sh scripts/columen-check.sh [--long] [--kani]
#   --long   run the random tests for many more steps
#   --kani   also run the bounded proofs (needs cargo-kani)
#
# Not part of the regular Atrium build or gates. Runs Cargo from a clean
# directory with --manifest-path so the tree's cross-compile settings
# (.cargo/config.toml: build-std, shared build-dir) do not apply.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

LONG=0
KANI=0
for arg in "$@"; do
    case "$arg" in
        --long) LONG=1 ;;
        --kani) KANI=1 ;;
        *) echo "usage: sh scripts/columen-check.sh [--long] [--kani]" >&2; exit 2 ;;
    esac
done

MANIFEST="$ROOT/columen/Cargo.toml"
[ -f "$MANIFEST" ] || gate_abort "no columen workspace at $MANIFEST"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/columen-check.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT INT TERM
export CARGO_TARGET_DIR="${COLUMEN_TARGET_DIR:-${TMPDIR:-/tmp}/columen-target}"
cd "$WORK"

EXPECT=6
[ "$KANI" = 1 ] && EXPECT=7
gate_begin columen-check "$EXPECT"

run() {
    name=$1
    shift
    if "$@" >"$WORK/out.log" 2>&1; then
        ok "$name"
    else
        tail -40 "$WORK/out.log"
        bad "$name"
    fi
}

run "format" cargo fmt --manifest-path "$MANIFEST" --all -- --check
run "lints as errors" cargo clippy --manifest-path "$MANIFEST" --workspace --all-targets -- -D warnings
run "docs build without warnings" env RUSTDOCFLAGS="-D warnings" \
    cargo doc --manifest-path "$MANIFEST" --workspace --no-deps

if [ "$LONG" = 1 ]; then
    COLUMEN_FUZZ_STEPS=${COLUMEN_FUZZ_STEPS:-100000}
    export COLUMEN_FUZZ_STEPS
fi
run "tests" cargo test --manifest-path "$MANIFEST" --workspace

# A green run can hide tests that never ran: count them.
passed=$(grep -E '^test result: ok\.' "$WORK/out.log" | awk '{s += $4} END {print s + 0}')
if [ "$passed" -ge 34 ]; then ok "$passed tests ran"; else bad "only $passed tests ran, expected at least 34"; fi

# The safety rules are lints in the workspace manifest; make sure nobody
# has switched them off for a crate.
if grep -rn --include=Cargo.toml -E 'unsafe_code|workspace *= *false' "$ROOT/columen" \
    | grep -v "^$MANIFEST:" >"$WORK/lint.log" 2>&1; then
    cat "$WORK/lint.log"
    bad "a crate overrides the workspace safety lints (allowed only for arch crates, with review)"
else
    ok "no crate overrides the safety lints"
fi

if [ "$KANI" = 1 ]; then
    if cargo kani --version >/dev/null 2>&1; then
        run "kani proofs" cargo kani --manifest-path "$MANIFEST" -p columen-model
    else
        bad "kani proofs: cargo-kani is not installed"
    fi
fi

gate_end
