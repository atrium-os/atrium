#!/bin/sh
# Gate V1 — Stage 2b (`atrium-gpu-abi-v3` & `atrium-gpu-fe`) Host Verification Gate
# (`docs/spec/atrium-gpu-abi-v3.md` §9 Gate V1).
#
# Verifies on the host (no VM required):
#   1. C11 `-std=c11 -Wall -Wextra -Wpadded -Werror` + `_Static_assert` checks on
#      `include/atrium/gpu_abi_v3.h`, `include/atrium/display_abi_v3.h`, and the
#      `atrium-gpu-amd/atrium_gpu_amd_abi.h` shim, plus ioctl command uniqueness
#   2. Static `kmod.rust.mk` invariants: zero `crate::` paths inside `atrium-gpu-fe/src/`
#      and clean `#![no_std]` `rustc --cfg atrium_kmod -D warnings` `#[path]` inclusion
#   3. `atrium-gpu-fe` host `MockHwBackend` unit & hostile-input fuzz suite (`cargo test --locked`)
#   4. Permissive-license audit (`python3 scripts/licence-audit.py atrium-gpu-fe`) = 0 failing
#   5. `atrium-gpu-fe` dual-arch FreeBSD cross-checks (`x86_64` + `aarch64`)
#   6. `atrium-gpu-rs` host tests + dual-arch FreeBSD `--lib` cross-checks
#   7. `gpu-brokerd` host tests (`SEC_FLOOR_REQUIRED` + live `ThermalTier`) + dual-arch FreeBSD checks
#   8. `atrium-gpu-native-executor` host tests + FreeBSD `x86_64` check (`CAP_CLOCK` / `CLOCK_CALIBRATE`)
#   9. `sh -n` syntax validation of Gate V1 and `scripts/stage1-e2e/tier2_boundaries.sh`

set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib/gate.sh"

gate_begin gpu-abi-v3-gate-v1 9

run_check() {
    _label=$1
    shift
    if "$@"; then
        ok "$_label"
    else
        bad "$_label"
    fi
}

# 1. C11 -Wpadded -Werror header compile, _Static_asserts, and ioctl uniqueness
run_check "C11 -Wpadded -Werror ABI v3 & Display 3.2 headers and ioctl uniqueness" \
    sh -eu -c "
        TMP=\$(mktemp -d /tmp/atrium-v1-abi.XXXXXX)
        trap 'rm -rf \"\$TMP\"' EXIT
        cat >\"\$TMP/v3_check.c\" <<'EOF'
#include <stddef.h>
#include <stdint.h>
#ifndef __FreeBSD__
#include <sys/ioctl.h>
#ifndef _IOC
#define _IOC(inout, group, num, len) ((unsigned long)((inout) | (((len) & 0x1fffUL) << 16) | ((group) << 8) | (num)))
#endif
#undef _IO
#undef _IOR
#undef _IOW
#undef _IOWR
#define _IO(g, n)        _IOC(0x20000000UL, (g), (n), 0)
#define _IOR(g, n, t)    _IOC(0x40000000UL, (g), (n), sizeof(t))
#define _IOW(g, n, t)    _IOC(0x80000000UL, (g), (n), sizeof(t))
#define _IOWR(g, n, t)   _IOC(0xc0000000UL, (g), (n), sizeof(t))
#endif
#include \"atrium-gpu-amd/atrium_gpu_amd_abi.h\"
#include \"include/atrium/display_abi_v3.h\"
_Static_assert(ATRIUM_GPU_ABI_MAJOR == 3u && ATRIUM_GPU_ABI_MINOR == 0u, \"GPU ABI 3.0\");
_Static_assert(ATRIUM_DISPLAY_ABI_MAJOR == 3u && ATRIUM_DISPLAY_ABI_MINOR == 2u, \"Display ABI 3.2\");
_Static_assert(ATRIUM_GPU_BIND_READ_ONLY == ATRIUM_GPU_BIND_READONLY, \"READ_ONLY alias\");
_Static_assert(sizeof(struct atrium_gpu_caps_query_v3) == 24, \"caps_query_v3\");
_Static_assert(sizeof(struct atrium_gpu_cap_hw_compute) == 32, \"cap_hw_compute\");
_Static_assert(sizeof(struct atrium_gpu_telemetry_v3) == 48, \"telemetry_v3\");
_Static_assert(sizeof(struct atrium_gpu_clock_calibrate) == 32, \"clock_calibrate\");
_Static_assert(sizeof(struct atrium_gpu_vcn_submit) == 120, \"vcn_submit\");
_Static_assert(sizeof(struct atrium_display_plane_info) == 40, \"plane_info\");
_Static_assert(sizeof(struct atrium_display_planes) == 32, \"display_planes\");
_Static_assert(sizeof(struct atrium_display_plane_commit) == 104, \"plane_commit\");
_Static_assert(sizeof(struct atrium_display_commit_planes) == 48, \"commit_planes\");
int main(void) { return 0; }
EOF
        cc -std=c11 -Wall -Wextra -Wpadded -Werror -I'$ROOT' \"\$TMP/v3_check.c\" -o \"\$TMP/v3_check\"
        SYSINC=\"\$HOME/atrium-vm-amd64/sysroot/usr/include\"
        if [ -d \"\$SYSINC\" ]; then
            cc -std=c11 -Wall -Wextra -Wpadded -Werror -D__FreeBSD__ -isystem \"\$SYSINC\" -I'$ROOT' -c \"\$TMP/v3_check.c\" -o \"\$TMP/v3_check_fbsd.o\"
        fi
        python3 - '$ROOT' <<'PYEOF'
import os, re, sys
root = sys.argv[1]
def scan(rel, expected_grp):
    seen = {}
    with open(os.path.join(root, rel)) as f:
        for ln, line in enumerate(f, 1):
            m = re.search(r'#define\s+(\w+)\s+_IO[WR]*\s*\(\s*\x27([A-Z])\x27\s*,\s*(\d+)', line)
            if m:
                name, grp, num = m.group(1), m.group(2), int(m.group(3))
                if grp != expected_grp:
                    sys.exit(f'{rel}:{ln}: unexpected ioctl group {grp}')
                if (grp, num) in seen:
                    sys.exit(f'{rel}:{ln}: duplicate ioctl {(grp, num)}: {seen[(grp, num)]} vs {name}')
                seen[(grp, num)] = name
    return seen
scan('include/atrium/gpu_abi_v3.h', 'A')
d2 = scan('include/atrium/display_abi_v2.h', 'D')
d3 = scan('include/atrium/display_abi_v3.h', 'D')
overlap = set(d2) & set(d3)
if overlap:
    sys.exit(f'Display v2/v3 ioctl collision: {overlap}')
PYEOF
    "

# 2. Static kmod.rust.mk compatibility: zero `crate::` paths + #![no_std] #[path] rustc compile
run_check "atrium-gpu-fe has zero crate:: paths and compiles under #![no_std] --cfg atrium_kmod" \
    sh -eu -c "
        python3 - '$ROOT/atrium-gpu-fe/src' <<'PYEOF'
import os, re, sys
src_dir = sys.argv[1]
for fn in sorted(os.listdir(src_dir)):
    if not fn.endswith('.rs'):
        continue
    p = os.path.join(src_dir, fn)
    clean = re.sub(r'//.*', '', open(p, encoding='utf-8').read())
    if re.search(r'\bcrate::', clean):
        sys.exit(f'forbidden crate:: path in {p}')
PYEOF
        TMP=\$(mktemp -d /tmp/atrium-v1-kmod.XXXXXX)
        trap 'rm -rf \"\$TMP\"' EXIT
        printf '#![no_std]\nextern crate alloc;\n#[path = \"%s/atrium-gpu-fe/src/lib.rs\"]\npub mod fe;\n' '$ROOT' > \"\$TMP/kmod_root.rs\"
        rustc --edition=2024 --crate-type=lib -D warnings --cfg atrium_kmod --check-cfg 'cfg(atrium_kmod)' \"\$TMP/kmod_root.rs\" -o \"\$TMP/libkmod_root.rlib\"
    "

# 3. atrium-gpu-fe host unit & hostile-input fuzz tests on MockHwBackend
run_check "atrium-gpu-fe MockHwBackend unit and adversarial fuzz tests pass" \
    sh -eu -c "cd '$ROOT/atrium-gpu-fe' && cargo test --locked --quiet"

# 4. Permissive-license audit for atrium-gpu-fe
run_check "atrium-gpu-fe passes licence-audit.py" \
    python3 "$ROOT/scripts/licence-audit.py" "$ROOT/atrium-gpu-fe"

# 5. atrium-gpu-fe dual-arch FreeBSD cross-checks
run_check "atrium-gpu-fe cross-checks for x86_64 and aarch64 FreeBSD" \
    sh -eu -c "
        cd '$ROOT/atrium-gpu-fe'
        cargo check --locked --quiet --target x86_64-unknown-freebsd
        cargo check --locked --quiet --target aarch64-unknown-freebsd
    "

# 6. atrium-gpu-rs tests + dual-arch FreeBSD lib cross-checks
run_check "atrium-gpu-rs ABI v3 tests and dual-arch FreeBSD lib checks pass" \
    sh -eu -c "
        cd '$ROOT/atrium-gpu-rs'
        cargo test --locked --quiet --lib
        cargo check --locked --quiet --target x86_64-unknown-freebsd --lib
        cargo check --locked --quiet --target aarch64-unknown-freebsd --lib
    "

# 7. gpu-brokerd tests + dual-arch FreeBSD cross-checks
run_check "gpu-brokerd SEC_FLOOR_REQUIRED + live ThermalTier tests and FreeBSD checks pass" \
    sh -eu -c "
        cd '$ROOT/gpu-brokerd'
        cargo test --locked --quiet
        cargo check --locked --quiet --target x86_64-unknown-freebsd
        cargo check --locked --quiet --target aarch64-unknown-freebsd
    "

# 8. atrium-gpu-native-executor tests + FreeBSD x86_64 check
run_check "atrium-gpu-native-executor tests and FreeBSD check pass" \
    sh -eu -c "
        cd '$ROOT/atrium-gpu-native-executor'
        cargo test --locked --quiet
        cargo check --locked --quiet --target x86_64-unknown-freebsd
    "

# 9. Shell syntax check on Gate V1 and tier2_boundaries.sh
run_check "Gate V1 and tier2_boundaries.sh pass sh -n" \
    sh -eu -c "
        sh -n '$ROOT/scripts/gpu-abi-v3-host-check.sh'
        sh -n '$ROOT/scripts/stage1-e2e/tier2_boundaries.sh'
    "

gate_end
