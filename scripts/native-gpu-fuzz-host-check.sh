#!/bin/sh
# Host Fuzzing Gate — Native GPU Protocol, Executor (CPU + PM4), and Broker
# (Code Review 1 Finding #4 / Open Point C).
#
# Runs with a fresh random 64-bit seed on every invocation (unless
# `ATRIUM_FUZZ_SEED` is explicitly provided for reproducing a prior run),
# prints the seed prominently, and executes a substantial number of hostile
# multi-message sessions against both `CpuBackend` and `Pm4HostBackend`.
#
# Usage:
#   sh scripts/native-gpu-fuzz-host-check.sh
#   ATRIUM_FUZZ_SEED=0x1234 EXECUTOR_FUZZ_ITERS=5000 PROTO_FUZZ_ITERS=500000 sh scripts/native-gpu-fuzz-host-check.sh
#   FUZZ_SECS=20 sh scripts/native-gpu-fuzz-host-check.sh

set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib/gate.sh"

# Generate a fresh 64-bit seed when none was provided by the caller.
if [ -z "${ATRIUM_FUZZ_SEED:-}" ]; then
    ATRIUM_FUZZ_SEED=$(python3 -c 'import secrets; print(f"0x{secrets.randbits(64):016x}")')
fi
EXECUTOR_FUZZ_ITERS="${EXECUTOR_FUZZ_ITERS:-2000}"
PROTO_FUZZ_ITERS="${PROTO_FUZZ_ITERS:-200000}"
FUZZ_SECS="${FUZZ_SECS:-15}"
export ATRIUM_FUZZ_SEED

printf 'native-gpu-fuzz: ATRIUM_FUZZ_SEED=%s EXECUTOR_FUZZ_ITERS=%s PROTO_FUZZ_ITERS=%s FUZZ_SECS=%s\n' \
    "$ATRIUM_FUZZ_SEED" "$EXECUTOR_FUZZ_ITERS" "$PROTO_FUZZ_ITERS" "$FUZZ_SECS"

gate_begin native-gpu-fuzz-host 4

run_check() {
    _label=$1
    shift
    if "$@"; then
        ok "$_label"
    else
        bad "$_label"
    fi
}

# 1. Host stateful multi-message wire fuzz against BOTH CpuBackend and Pm4HostBackend
run_check "executor stateful wire fuzz (CpuBackend + Pm4HostBackend, seed=$ATRIUM_FUZZ_SEED, iters=$EXECUTOR_FUZZ_ITERS)" \
    sh -eu -c "
        cd '$ROOT/atrium-gpu-native-executor'
        ATRIUM_FUZZ_ITERS='$EXECUTOR_FUZZ_ITERS' cargo test --release --test executor_e2e \
            stateful_multi_message_wire_fuzz_both_cpu_and_pm4_gpu_backends \
            -- --exact --nocapture
    "

# 2. Protocol adversarial/fuzz wire suite in release mode (200k mutations with fresh seed)
run_check "atrium-gpu-native-proto adversarial fuzz_wire suite (release, seed=$ATRIUM_FUZZ_SEED, mutations=$PROTO_FUZZ_ITERS)" \
    sh -eu -c "
        cd '$ROOT/atrium-gpu-native-proto'
        ATRIUM_FUZZ_ITERS='$PROTO_FUZZ_ITERS' cargo test --release --test fuzz_wire --quiet
    "

# 3. gpu-brokerd wire/framing fuzz tests in release mode
run_check "gpu-brokerd hostile wire fuzz tests (release)" \
    sh -eu -c "
        cd '$ROOT/gpu-brokerd'
        cargo test --release --quiet
    "

# 4. cargo-fuzz wire_stateful target: run when cargo-fuzz is installed, or
#    explicitly verify cargo-fuzz manifest & target presence if unavailable.
if cargo +nightly fuzz --version >/dev/null 2>&1; then
    run_check "cargo-fuzz wire_stateful (${FUZZ_SECS}s)" \
        sh -eu -c "
            WORK_TMP=\"\${TMPDIR:-/tmp}/native-gpu-fuzz\"
            TARGET_DIR=\"\${CARGO_TARGET_DIR:-/tmp/atrium-fuzz-targets}/atrium-gpu-native-proto\"
            CORPUS=\"\$WORK_TMP/corpus/wire_stateful\"
            ARTIFACTS=\"\$WORK_TMP/artifacts/wire_stateful\"
            mkdir -p \"\$TARGET_DIR\" \"\$CORPUS\" \"\$ARTIFACTS\"
            export CARGO_BUILD_BUILD_DIR=\"\${CARGO_BUILD_BUILD_DIR:-/tmp/atrium-build-fuzz}\"
            export CARGO_UNSTABLE_BUILD_STD=\"\"
            cargo +nightly fuzz run \
                --fuzz-dir '$ROOT/atrium-gpu-native-proto/fuzz' \
                --target-dir \"\$TARGET_DIR\" \
                wire_stateful \
                \"\$CORPUS\" \
                -- -max_total_time='$FUZZ_SECS' -artifact_prefix=\"\$ARTIFACTS/\"
        "
else
    run_check "cargo-fuzz wire_stateful target present (cargo-fuzz not installed on this host; run scripts/tcb-fuzz-smoke.sh on a cargo-fuzz host)" \
        sh -eu -c "
            test -f '$ROOT/atrium-gpu-native-proto/fuzz/Cargo.toml'
            test -f '$ROOT/atrium-gpu-native-proto/fuzz/fuzz_targets/wire_stateful.rs'
            grep -q 'fuzz_target!' '$ROOT/atrium-gpu-native-proto/fuzz/fuzz_targets/wire_stateful.rs'
            grep -q 'wire_stateful' '$ROOT/scripts/tcb-fuzz-smoke.sh'
        "
fi

gate_end
