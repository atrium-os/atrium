#!/bin/sh
# Gate B1 — Stage 2a (`gpu-brokerd`) Host Verification Gate
# (`docs/spec/gpu-brokerd.md` §9 Gate B1).
#
# Verifies on the host (no VM required):
#   1. `gpu-brokerd` unit, wire-fuzz, cache-isolation, and reactor E2E tests
#   2. Zero compiler (`naga`/`tint`/`spirv`/`glslang`/`llvm`), Vulkan (`ash`/
#      `vulkan`/`mesa`/`wgpu`), or renderer (`fresco`/`ludus`/`pergola`) deps
#      in `gpu-brokerd`'s resolved dependency tree
#   3. Permissive-license audit (`licence-audit.py gpu-brokerd`) = 0 failing
#   4. Kernel C ABI `_Static_assert` layout verification for `'A', 95` (32 B
#      preserved) and `'A', 97–99` (`24 B`, `24 B` + `56 B`, `40 B`)
#   5. Dual-arch FreeBSD cross-checks (`x86_64-unknown-freebsd` and
#      `aarch64-unknown-freebsd`) for `gpu-brokerd`
#   6. `atrium-gpu-rs` unit tests + FreeBSD check (`'A', 97–99` wrappers)
#   7. `portcullis-ipc`, `portcullis-doors`, and `portcullisd` (FreeBSD `--tests`
#      including `shipped_manifests` & watchdog)
#   8. `atrium-shader-compile`, `atrium-gpu-native-proto`, and
#      `atrium-gpu-native-executor` (`ERR_HMAC_GENERATION_STALE` = 5 & 40-byte key)
#   9. Cutover consumer crates (`frescod` broker_client, `moderamen`, `memfed`,
#      `memoryd`, `opifex`)
#  10. Policy/devfs invariants: `[atrium_display=23]` has no `atrium-gpu0` or
#      `atrium-gpu0sched`, `[atrium_gpu_broker=38]` exposes `atrium-gpu[0-9]*ctl`,
#      and `40-atrium-frescod.toml` has NO hard `after = ["atrium-gpu-broker"]`
#  11. `sh -n` syntax validation of all Gate B1–B5 scripts

set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib/gate.sh"

gate_begin gpu-brokerd-gate-b1 11

run_check() {
    _label=$1
    shift
    if "$@"; then
        ok "$_label"
    else
        bad "$_label"
    fi
}

# 1. gpu-brokerd host unit + fuzz + reactor E2E tests
run_check "gpu-brokerd host tests pass" \
    sh -eu -c "cd '$ROOT/gpu-brokerd' && cargo test --quiet"

# 2. Zero compiler/Vulkan/renderer crates in gpu-brokerd dependency tree
run_check "gpu-brokerd has zero compiler/Vulkan/renderer dependencies" \
    sh -eu -c "
        cd '$ROOT/gpu-brokerd'
        tree=\$(cargo tree --prefix none)
        if printf '%s\n' \"\$tree\" | grep -Eiq '(^|[[:space:]])(naga|tint|spirv|glslang|llvm|ash|vulkan|mesa|wgpu|fresco|ludus|pergola|cranelift)([[:space:]-]|$)'; then
            printf '%s\n' \"\$tree\" | grep -Ei '(^|[[:space:]])(naga|tint|spirv|glslang|llvm|ash|vulkan|mesa|wgpu|fresco|ludus|pergola|cranelift)([[:space:]-]|$)' >&2
            exit 1
        fi
    "

# 3. License audit (permissive only)
run_check "gpu-brokerd passes licence-audit.py" \
    python3 "$ROOT/scripts/licence-audit.py" "$ROOT/gpu-brokerd"

# 4. C ABI _Static_assert verification for 'A', 95 and 'A', 97-99
run_check "C ABI _Static_assert ('A', 95 preserved + 'A', 97-99) compiles cleanly" \
    sh -eu -c "
        TMP=\$(mktemp -d /tmp/atrium-b1-abi.XXXXXX)
        trap 'rm -rf \"\$TMP\"' EXIT
        cat >\"\$TMP/abi_check.c\" <<'EOF'
#include <stddef.h>
#include <stdint.h>
#include <sys/ioccom.h>
#include \"atrium_gpu_amd_abi.h\"
_Static_assert(sizeof(struct atrium_gpu_vram_evict) == 32, \"'A' 95 preserved\");
_Static_assert(sizeof(struct atrium_gpu_sched_jail) == 24, \"'A' 97 size\");
_Static_assert(sizeof(struct atrium_gpu_usage_entry) == 56, \"'A' 98 entry size\");
_Static_assert(sizeof(struct atrium_gpu_enum_usage) == 24, \"'A' 98 size\");
_Static_assert(sizeof(struct atrium_gpu_vram_evict_jail) == 40, \"'A' 99 size\");
_Static_assert(ATRIUM_GPU_CLIENT_COMPOSITOR == 0x8u, \"CLIENT_COMPOSITOR bit\");
int main(void) { return 0; }
EOF
        SYSINC=\"\$HOME/atrium-vm-amd64/sysroot/usr/include\"
        if [ -d \"\$SYSINC\" ]; then
            cc -std=c11 -Wall -Wextra -Werror -isystem \"\$SYSINC\" -I'$ROOT/atrium-gpu-amd' \"\$TMP/abi_check.c\" -o \"\$TMP/abi_check\"
        else
            cc -std=c11 -Wall -Wextra -Werror -I'$ROOT/atrium-gpu-amd' \"\$TMP/abi_check.c\" -o \"\$TMP/abi_check\"
        fi
    "

# 5. Dual-arch FreeBSD cross-check for gpu-brokerd
run_check "gpu-brokerd cross-checks for x86_64 and aarch64 FreeBSD" \
    sh -eu -c "
        cd '$ROOT/gpu-brokerd'
        cargo check --quiet --target x86_64-unknown-freebsd
        cargo check --quiet --target aarch64-unknown-freebsd
    "

# 6. atrium-gpu-rs tests + FreeBSD lib check
run_check "atrium-gpu-rs lib tests and FreeBSD check pass" \
    sh -eu -c "
        cd '$ROOT/atrium-gpu-rs'
        cargo test --locked --quiet --lib
        cargo check --locked --quiet --target x86_64-unknown-freebsd --lib
    "

# 7. portcullis-ipc, portcullis-doors, portcullisd
run_check "portcullis-ipc, portcullis-doors, and portcullisd tests/checks pass" \
    sh -eu -c "
        (cd '$ROOT/portcullis/portcullis-ipc' && cargo test --locked --quiet)
        (cd '$ROOT/portcullis/portcullis-doors' && cargo test --locked --quiet)
        (cd '$ROOT/portcullis/portcullisd' && cargo check --locked --quiet --target x86_64-unknown-freebsd --tests)
    "

# 8. Native protocol / shader-compile / executor crates (40-byte key + ERR_HMAC_GENERATION_STALE=5)
run_check "native proto, shader-compile, and executor tests pass" \
    sh -eu -c "
        (cd '$ROOT/atrium-shader-compile' && cargo test --locked --quiet)
        (cd '$ROOT/atrium-gpu-native-proto' && cargo test --locked --quiet)
        (cd '$ROOT/atrium-gpu-native-executor' && cargo test --locked --quiet)
    "

# 9. Cutover consumer crates (frescod, moderamen, memfed, memoryd, opifex)
run_check "frescod, moderamen, memfed, memoryd, and opifex cutover tests pass" \
    sh -eu -c "
        (cd '$ROOT/frescod' && cargo check --quiet --target x86_64-unknown-freebsd --bin frescod --tests)
        (cd '$ROOT/moderamen' && cargo check --locked --quiet --target x86_64-unknown-freebsd && cargo test --locked --quiet downstream::tests)
        (cd '$ROOT/memfed' && cargo check --locked --quiet --target x86_64-unknown-freebsd && cargo test --locked --quiet gpu_broker_budget)
        (cd '$ROOT/memoryd' && cargo check --locked --quiet --target x86_64-unknown-freebsd)
        (cd '$ROOT/portcullis/opifex' && cargo test --locked --quiet moderamen::tests)
    "

# 10. Static devfs / policy / boot-cycle (R2-H1) invariants
run_check "devfs strip, jaild leases, and R2-H1 no-hard-after invariant hold" \
    python3 - "$ROOT" <<'PYEOF'
import pathlib, re, sys

root = pathlib.Path(sys.argv[1])
devfs = (root / "etc/atrium.devfs.rules").read_text()
m_disp = re.search(r"\[atrium_display=23\](.*?)(?:\n\[|\Z)", devfs, re.S)
assert m_disp, "missing [atrium_display=23]"
disp = m_disp.group(1)
assert "atrium-gpu0" not in disp and "atrium-gpu0sched" not in disp, "raw GPU or gpu0sched leaked into ruleset 23"
assert "atrium-bootfb0" in disp, "atrium-bootfb0 missing from ruleset 23"

m_brk = re.search(r"\[atrium_gpu_broker=38\](.*?)(?:\n\[|\Z)", devfs, re.S)
assert m_brk and "atrium-gpu[0-9]*ctl" in m_brk.group(1), "ruleset 38 missing atrium-gpu[0-9]*ctl"

frescod = (root / "frescod/etc/services.d/40-atrium-frescod.toml").read_text()
assert not re.search(r'after\s*=\s*\[[^\]]*atrium-gpu-broker', frescod), "R2-H1 violation: hard after on atrium-gpu-broker in frescod manifest"

policy = (root / "etc/jaild.policy.toml").read_text()
assert "dev.atrium_gpu_amd.0.broker_lease" in policy, "missing broker_lease in jaild.policy.toml"
assert "dev.atrium_gpu_amd.0.compositor_lease" in policy, "missing compositor_lease in jaild.policy.toml"
PYEOF

# 11. Gate B1-B6 & fuzz shell script syntax check
run_check "Gate B1-B6 and fuzz shell scripts pass sh -n" \
    sh -eu -c "
        sh -n '$ROOT/scripts/gpu-brokerd-host-check.sh'
        sh -n '$ROOT/scripts/gpu-brokerd-boot-vm-check.sh'
        sh -n '$ROOT/scripts/gpu-brokerd-crash-vm-check.sh'
        sh -n '$ROOT/scripts/gpu-brokerd-federation-vm-check.sh'
        sh -n '$ROOT/scripts/gpu-brokerd-persona-cache-vm-check.sh'
        sh -n '$ROOT/scripts/native-gpu-fuzz-host-check.sh'
    "

gate_end
