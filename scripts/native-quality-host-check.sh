#!/bin/sh
# Gate 3A — Stage 3A System Quality Control (Curia -> gpu-brokerd -> AGNP -> ludus-render)
# (`docs/design/native-graphics-compute-stack.md` §5).
#
# Verifies on the host (no VM required):
#   1. `atrium-gpu-native-proto` wire/fuzz/validator tests (`GetTargetBudget`, `SetRenderScale`)
#   2. `atrium-gpu-native-executor` host E2E tests (zero-reallocation DRS + Show upscale + hostile bounds)
#      and FreeBSD `x86_64` cross-check (`gpu_backend.rs` PM4 viewport + ABI v3 telemetry)
#   3. `gpu-brokerd` host tests (per-app `gpu-policy.toml` overrides + cap) and dual-arch FreeBSD checks
#   4. `ludus-render` `QualityController` unit tests + `native_backend` integration tests
#   5. `curia` host tests (Graphics Quality UI `<= 1` CTA check + atomic `gpu-policy.toml` persistence)
#   6. Static Curia <-> `gpu-brokerd` `gpu-policy.toml` token parity check
#   7. Permissive-license audit across all Stage 3A crates + `sh -n` syntax check

set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib/gate.sh"

gate_begin native-quality-gate-3a 7

run_check() {
    _label=$1
    shift
    if "$@"; then
        ok "$_label"
    else
        bad "$_label"
    fi
}

# 1. AGNP wire protocol + validator + fuzz suite
run_check "atrium-gpu-native-proto host wire & validator tests" \
    sh -eu -c "cd '$ROOT/atrium-gpu-native-proto' && cargo test --locked"

# 2. Native executor host E2E + FreeBSD x86_64 gpu_backend check
run_check "atrium-gpu-native-executor DRS E2E tests + FreeBSD x86_64 check" \
    sh -eu -c "cd '$ROOT/atrium-gpu-native-executor' && cargo test --locked && cargo check --locked --target x86_64-unknown-freebsd"

# 3. gpu-brokerd per-app gpu-policy.toml tests + dual-arch FreeBSD check
run_check "gpu-brokerd per-app gpu-policy tests + FreeBSD dual-arch check" \
    sh -eu -c "cd '$ROOT/gpu-brokerd' && cargo test --locked && cargo check --locked --target x86_64-unknown-freebsd && cargo check --locked --target aarch64-unknown-freebsd"

# 4. ludus-render QualityController unit tests, ludus-worker binary, & native_backend E2E tests
run_check "ludus-render QualityController, ludus-worker, & native_backend E2E tests" \
    sh -eu -c "cd '$ROOT/ludus-render' && cargo test --locked --lib && cargo test --locked --bins && LUDUS_NATIVE_GPU_EXEC='$ROOT/atrium-gpu-native-executor/target/debug/atrium-gpu-native-executor' cargo test --locked --test native_backend"

# 5. curia host tests (Game Mode Graphics Quality UI + atomic gpu-policy.toml persistence)
run_check "curia Graphics Quality UI & gpu-policy.toml persistence tests" \
    sh -eu -c "cd '$ROOT/curia' && cargo test --locked"

# 6. Static schema/token & 48-byte sealed-memfd parity across Curia, gpu-brokerd, proto, and executor
run_check "Curia <-> gpu-brokerd <-> executor policy & 48-byte sealed-memfd parity" \
    python3 - "$ROOT" <<'PYEOF'
import os, sys

root = sys.argv[1]
curia_src = open(os.path.join(root, "curia/src/game_mode.rs"), encoding="utf-8").read()
broker_pol = open(os.path.join(root, "gpu-brokerd/src/policy.rs"), encoding="utf-8").read()
broker_cache = open(os.path.join(root, "gpu-brokerd/src/cache.rs"), encoding="utf-8").read()
proto_shader = open(os.path.join(root, "atrium-gpu-native-proto/src/shader.rs"), encoding="utf-8").read()
exec_main = open(os.path.join(root, "atrium-gpu-native-executor/src/main.rs"), encoding="utf-8").read()

for tok in ("match_display", "60", "120", "battery"):
    quoted = f'"{tok}"'
    if quoted not in curia_src or quoted not in broker_pol:
        sys.exit(f"missing TargetSmoothness token {quoted} in Curia or gpu-brokerd")

for tok in ("fidelity", "balanced", "responsive", "fixed"):
    quoted = f'"{tok}"'
    if quoted not in curia_src or quoted not in broker_pol:
        sys.exit(f"missing QualityBias token {quoted} in Curia or gpu-brokerd")

if "gpu-policy.toml" not in curia_src or "gpu-policy.toml" not in broker_pol:
    sys.exit("gpu-policy.toml filename mismatch between Curia and gpu-brokerd")

if "pub const ATTESTATION_KEY_GEN_BUDGET_BYTES: usize = 48;" not in broker_cache:
    sys.exit("missing 48-byte ATTESTATION_KEY_GEN_BUDGET_BYTES in gpu-brokerd/src/cache.rs")
if "pub const ATTESTATION_KEY_GEN_BUDGET_BYTES: usize = ATTESTATION_KEY_GEN_BYTES + 8;" not in proto_shader:
    sys.exit("missing ATTESTATION_KEY_GEN_BUDGET_BYTES in atrium-gpu-native-proto/src/shader.rs")
if "ATTESTATION_KEY_GEN_BUDGET_BYTES" not in exec_main or "decode_sealed_tail" not in exec_main:
    sys.exit("missing 48-byte sealed TargetBudget parsing in atrium-gpu-native-executor/src/main.rs")
PYEOF

# 7. Permissive-license audit & shell syntax check
run_check "Stage 3A/3B permissive-license audit & shell syntax check" \
    sh -eu -c "
        for d in atrium-gpu-native-proto atrium-gpu-native-executor gpu-brokerd ludus-render curia; do
            python3 '$ROOT/scripts/licence-audit.py' '$ROOT'/\"\$d\"
        done
        sh -n '$ROOT/scripts/native-quality-host-check.sh'
    "

gate_end
