#!/bin/sh
# Smoke-build and smoke-run all TCB fuzz targets (portcullis, aqueduct,
# atrium-ksig, atrium-liveupd).
#
# Usage:
#   sh scripts/tcb-fuzz-smoke.sh
#   FUZZ_SECS=10 sh scripts/tcb-fuzz-smoke.sh

set -u

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
REPO_ROOT=$(cd "$SCRIPT_DIR/.." && pwd)

. "$SCRIPT_DIR/lib/gate.sh"

FUZZ_SECS=${FUZZ_SECS:-5}
WORK_TMP="${TMPDIR:-/tmp}/tcb-fuzz-smoke"
TARGET_BASE="${CARGO_TARGET_DIR:-/tmp/atrium-fuzz-targets}"

# Root .cargo/config.toml sets build.build-dir to {cargo-cache-home}/atrium-build
# and unstable.build-std = ["std", "panic_abort"], which breaks host fuzzers.
export CARGO_BUILD_BUILD_DIR="${CARGO_BUILD_BUILD_DIR:-/tmp/atrium-build-fuzz}"
export CARGO_UNSTABLE_BUILD_STD=""
export CARGO_NET_OFFLINE="${CARGO_NET_OFFLINE:-true}"

gate_begin tcb-fuzz-smoke 16

if ! command -v cargo >/dev/null 2>&1; then
    gate_abort "cargo not found in PATH"
fi
if ! cargo +nightly fuzz --version >/dev/null 2>&1; then
    gate_abort "cargo +nightly fuzz not available"
fi

mkdir -p "$WORK_TMP" "$TARGET_BASE" "$CARGO_BUILD_BUILD_DIR"

run_target() {
    crate_rel=$1
    target=$2
    fuzz_dir="$REPO_ROOT/$crate_rel/fuzz"
    target_dir="$TARGET_BASE/$crate_rel"
    corpus_dir="$WORK_TMP/corpus/$crate_rel/$target"
    artifact_dir="$WORK_TMP/artifacts/$crate_rel/$target"
    log_file="$WORK_TMP/$crate_rel-$target.log"

    mkdir -p "$target_dir" "$corpus_dir" "$artifact_dir" "$(dirname "$log_file")"

    if cargo +nightly fuzz build \
        --fuzz-dir "$fuzz_dir" \
        --target-dir "$target_dir" \
        "$target" >"$log_file" 2>&1; then
        ok "build $crate_rel/$target"
    else
        bad "build $crate_rel/$target (see $log_file)"
        tail -n 30 "$log_file" || true
        bad "run $crate_rel/$target (skipped after build failure)"
        return
    fi

    if cargo +nightly fuzz run \
        --fuzz-dir "$fuzz_dir" \
        --target-dir "$target_dir" \
        "$target" \
        "$corpus_dir" \
        -- -max_total_time="$FUZZ_SECS" -artifact_prefix="$artifact_dir/" >>"$log_file" 2>&1; then
        ok "run $crate_rel/$target (${FUZZ_SECS}s)"
    else
        bad "run $crate_rel/$target (see $log_file)"
        tail -n 30 "$log_file" || true
    fi
}

run_target portcullis manifest
run_target portcullis ipc_request
run_target portcullis jaild_protocol
run_target aqueduct envelope
run_target aqueduct cas_upload
run_target atrium-ksig envelope
run_target atrium-liveupd boot_manifest
run_target atrium-gpu-native-proto wire_stateful

gate_end
