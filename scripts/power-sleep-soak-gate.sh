#!/bin/sh
# power-sleep-soak-gate.sh: Phase 5 automated soak gate for Atrium's low-power
# and sleep/resume stack across host suites and a live Vaahana arm64 HVF VM
# (docs/spec/power-and-sleep.md §14).
#
# Modes:
#   sh scripts/power-sleep-soak-gate.sh --host-only
#       Run all 10 host-side verification suites (Tessera core ASan/UBSan,
#       moderamen, ostiarius, policy/manifests, aura-mlme, vinculum, frescod,
#       forum-bar, curia, licence audit) without booting a VM.
#   sh scripts/power-sleep-soak-gate.sh [--skip-build]
#       Run the 17-check live Vaahana arm64 HVF soak gate booting the freshly
#       cross-built ATRIUM-NODEBUG kernel + Phase 4 kmods (tessera_fs.ko,
#       atrium_zram.ko), applying a KLP live patch, measuring 3 idle-wakeup
#       windows, exercising live moderamend-power.sock IPC, running 3
#       suspend/resume bounce cycles via /usr/sbin/zzz (PSCI s2idle), reverting
#       + reaping the KLP patch, and running offline tessera-fsck.
#
# Environment overrides:
#   VAAHANA_BIN      default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI     default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW         default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   VAAHANA_LOCK     default: /private/tmp/vaahana-mac-heavy.lock
#   POWER_SOAK_OBJ   default: $HOME/atrium-vm/power-soak-obj
#   USER_SYSROOT     default: <repo>/sysroot
#   EVIDENCE_DIR     default: <repo>/scratch/power-sleep-soak
#   SOAK_CYCLES      default: 3
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

HOST_ONLY=0
SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --host-only) HOST_ONLY=1 ;;
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,28p' "$0"
            exit 0
            ;;
        *)
            echo "power-sleep-soak-gate: unknown argument: $1" >&2
            exit 2
            ;;
    esac
    shift
done

export CARGO_BUILD_BUILD_DIR="${CARGO_BUILD_BUILD_DIR:-/tmp/atrium-cargo-build}"
export GIT_CONFIG_GLOBAL="${GIT_CONFIG_GLOBAL:-/dev/null}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/power-sleep-soak}"

run_host_step() {
    name="$1"
    shift
    log="$EVIDENCE_DIR/host-${name}.log"
    mkdir -p "$EVIDENCE_DIR"
    if "$@" >"$log" 2>&1; then
        ok "$name"
    else
        bad "$name (see $log)"
    fi
}

if [ "$HOST_ONLY" -eq 1 ]; then
    gate_begin power-sleep-soak-host 10

    run_host_step core_host_tests sh "$ROOT/scripts/core-host-tests.sh"
    run_host_step moderamen_tests sh -c "cd '$ROOT/moderamen' && cargo test --offline"
    run_host_step ostiarius_tests sh -c "cd '$ROOT/portcullis' && cargo test --offline -p ostiarius"
    run_host_step policy_and_manifests sh -c \
        "cd '$ROOT/portcullis' && cargo test --offline -p jaild-policy && cargo test --offline -p portcullisd --lib -- system_services && cargo test --offline -p jaild --lib exec_accepts_every_gid_the_shipped_manifests_use"
    run_host_step aura_mlme_tests sh -c "cd '$ROOT/aura' && cargo test --offline -p aura-mlme"
    run_host_step vinculum_tests sh -c "cd '$ROOT/vinculum' && cargo test --offline -p vinculum-host -p vinculum-hci --lib"
    run_host_step frescod_game_mode_tests sh -c \
        "rm -f /tmp/frescod_gm_test_bin && rustc --edition 2021 --test '$ROOT/frescod/src/game_mode.rs' -o /tmp/frescod_gm_test_bin && /tmp/frescod_gm_test_bin && rm -f /tmp/frescod_gm_test_bin"
    run_host_step forum_bar_tests sh -c "cd '$ROOT/forum-bar' && cargo test --offline"
    run_host_step curia_tests sh -c "cd '$ROOT/curia' && cargo test --offline"
    run_host_step licence_audit python3 "$ROOT/scripts/licence-audit.py" --offline moderamen forum-bar curia

    gate_end
    exit $?
fi

RUST_TARGET="aarch64-unknown-freebsd"
VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
POWER_SOAK_OBJ="${POWER_SOAK_OBJ:-$HOME/atrium-vm/power-soak-obj}"
KOBJ="${KOBJ:-$POWER_SOAK_OBJ$ROOT/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG}"
KLP_SYSROOT="${KLP_SYSROOT:-$POWER_SOAK_OBJ$ROOT/freebsd-src/usr/src/arm64.aarch64/tmp}"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
SOAK_CYCLES="${SOAK_CYCLES:-3}"

KERNEL_BIN="$KOBJ/kernel"
KERNEL_FULL="$KOBJ/kernel.full"
VERS_C="$KOBJ/vers.c"
TESSERA_KO="$POWER_SOAK_OBJ/kmods/tessera_fs.ko"
[ -f "$TESSERA_KO" ] || TESSERA_KO="$ROOT/atrium-tessera/kmod/tessera_fs.ko"
ZRAM_KO="$POWER_SOAK_OBJ/kmods/atrium_zram.ko"
[ -f "$ZRAM_KO" ] || ZRAM_KO="$ROOT/atrium-zram/atrium_zram.ko"

ATRIUM_KLP_BIN="$ROOT/atrium-klp/target/release/atrium-klp"
KLPCTL_BIN="$ROOT/atrium-klp/target/$RUST_TARGET/release/klpctl"
MODERAMEND_BIN="$ROOT/moderamen/target/$RUST_TARGET/release/moderamend"
OSTIARIUS_BIN="$ROOT/portcullis/target/$RUST_TARGET/release/ostiarius"
JAILD_BIN="$ROOT/portcullis/target/$RUST_TARGET/release/atrium-jaild"
MKFS_TESSERA_BIN="$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera"
FSCK_TESSERA_BIN="$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck"

# 17 checks:
#   1 prerequisites_and_stage
#   2 host_load_recorded
#   3 kernel_nextboot_and_ident
#   4 kernel_power_sysctls
#   5 policy_and_devfs_guest
#   6 kmods_load
#   7 tessera_mount_and_seed
#   8 klp_apply_positive_control
#   9 idle_wakeup_3windows
#  10 moderamend_live_power_ipc
#  11 suspend_bounce_cycle_1
#  12 suspend_bounce_cycle_2
#  13 suspend_bounce_cycle_3
#  14 klp_revert_and_reaper
#  15 tessera_unmount_and_fsck_scrub
#  16 zero_kernel_and_daemon_panics
#  17 poweroff_and_cleanup
gate_begin power-sleep-soak-vm 17

mkdir -p "$EVIDENCE_DIR"
WORK_DIR="$EVIDENCE_DIR/work"
rm -rf "$WORK_DIR" "$EVIDENCE_DIR/logs" "$EVIDENCE_DIR/results.tsv"
mkdir -p "$WORK_DIR"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --bin atrium-klp \
        && cargo build --offline --release --target "$RUST_TARGET" --bin klpctl) \
        || gate_abort "build failed for atrium-klp / klpctl"
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$RUST_TARGET" --bin moderamend) \
        || gate_abort "cross-build failed for moderamend"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$RUST_TARGET" -p ostiarius --bin ostiarius \
        && cargo build --offline --release --target "$RUST_TARGET" -p jaild --bin atrium-jaild) \
        || gate_abort "cross-build failed for ostiarius / atrium-jaild"
    TESSERA_CROSS_SYSROOT="$USER_SYSROOT" sh "$ROOT/scripts/cross-build-core.sh" \
        || gate_abort "cross-build failed for libtessera_core.a"
    (cd "$ROOT/atrium-tessera/rs" && TESSERA_CORE_LIB="$ROOT/atrium-tessera/core" \
        cargo build --offline --release --target "$RUST_TARGET" -p tessera-tools --bin mkfs-tessera --bin tessera-fsck) \
        || gate_abort "cross-build failed for tessera-tools"
fi

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$CLEANUP_PY" "$CLANG" "$LLVM_STRIP" \
    "$KERNEL_BIN" "$KERNEL_FULL" "$TESSERA_KO" "$ZRAM_KO" \
    "$ATRIUM_KLP_BIN" "$KLPCTL_BIN" "$MODERAMEND_BIN" "$OSTIARIUS_BIN" \
    "$JAILD_BIN" "$MKFS_TESSERA_BIN" "$FSCK_TESSERA_BIN" \
    "$USER_SYSROOT/usr/lib/Scrt1.o" "$KLP_SYSROOT/usr/bin" \
    "$ROOT/etc/jaild.policy.toml" "$ROOT/etc/atrium.devfs.rules" \
    "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml" \
    "$ROOT/portcullis/ostiarius/etc/services.d/45-atrium-ostiarius.toml"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done

EXPECTED_IDENT="ATRIUM-NODEBUG"
if [ -f "$VERS_C" ]; then
    BUILD_TS=$(sed -n 's/^#define VERSTR "\([^\\"]*\)\\n.*/\1/p' "$VERS_C" | head -n 1)
    [ -n "$BUILD_TS" ] && EXPECTED_IDENT="$BUILD_TS"
fi

cat > "$WORK_DIR/power_ipc_probe.c" <<'EOF'
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static const char *SOCK_PATH = "/var/run/atrium/moderamen-power/moderamend-power.sock";

static int connect_power(void) {
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) {
        perror("socket");
        return -1;
    }
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    if (strlen(SOCK_PATH) >= sizeof(addr.sun_path)) {
        fprintf(stderr, "socket path too long\n");
        close(fd);
        return -1;
    }
    strcpy(addr.sun_path, SOCK_PATH);
    if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        perror("connect");
        close(fd);
        return -1;
    }
    return fd;
}

static int write_all(int fd, const void *buf, size_t len) {
    const uint8_t *p = (const uint8_t *)buf;
    size_t off = 0;
    while (off < len) {
        ssize_t n = write(fd, p + off, len - off);
        if (n <= 0) return -1;
        off += (size_t)n;
    }
    return 0;
}

static int read_all(int fd, void *buf, size_t len) {
    uint8_t *p = (uint8_t *)buf;
    size_t off = 0;
    while (off < len) {
        ssize_t n = read(fd, p + off, len - off);
        if (n <= 0) return -1;
        off += (size_t)n;
    }
    return 0;
}

static int rpc(int fd, const char *req, char *resp, size_t resp_cap) {
    uint32_t rlen = (uint32_t)strlen(req);
    uint8_t hdr[4];
    hdr[0] = (uint8_t)(rlen & 0xffU);
    hdr[1] = (uint8_t)((rlen >> 8) & 0xffU);
    hdr[2] = (uint8_t)((rlen >> 16) & 0xffU);
    hdr[3] = (uint8_t)((rlen >> 24) & 0xffU);
    if (write_all(fd, hdr, 4) != 0 || write_all(fd, req, rlen) != 0) {
        fprintf(stderr, "rpc write failed for %s\n", req);
        return -1;
    }
    if (read_all(fd, hdr, 4) != 0) {
        fprintf(stderr, "rpc read hdr failed for %s\n", req);
        return -1;
    }
    uint32_t len = (uint32_t)hdr[0]
        | ((uint32_t)hdr[1] << 8)
        | ((uint32_t)hdr[2] << 16)
        | ((uint32_t)hdr[3] << 24);
    if (len == 0 || len >= resp_cap) {
        fprintf(stderr, "rpc reply size out of bounds: %u\n", len);
        return -1;
    }
    if (read_all(fd, resp, len) != 0) {
        fprintf(stderr, "rpc read body failed\n");
        return -1;
    }
    resp[len] = '\0';
    return 0;
}

static int expect_substr(const char *label, const char *resp, const char *needle) {
    if (strstr(resp, needle) == NULL) {
        fprintf(stderr, "FAIL %s: expected '%s' in '%s'\n", label, needle, resp);
        return -1;
    }
    return 0;
}

int main(void) {
    char buf[16384];
    int fd1 = connect_power();
    if (fd1 < 0) return 1;

    if (rpc(fd1, "{\"op\":\"query_power\"}", buf, sizeof(buf)) != 0) return 1;
    if (expect_substr("initial_status", buf, "\"kind\":\"status\"") != 0) return 1;
    if (expect_substr("initial_inhibitors", buf, "\"active_inhibitors\":0") != 0) return 1;
    printf("initial=%s\n", buf);

    if (rpc(fd1, "{\"op\":\"set_posture\",\"mode\":{\"mode\":\"manual\",\"level\":0}}", buf, sizeof(buf)) != 0) return 1;
    if (expect_substr("set_posture_ok", buf, "\"kind\":\"ok\"") != 0) return 1;

    if (rpc(fd1, "{\"op\":\"query_power\"}", buf, sizeof(buf)) != 0) return 1;
    if (expect_substr("manual_posture", buf, "\"baseline_posture\":0") != 0) return 1;
    printf("manual=%s\n", buf);

    int fd2 = connect_power();
    if (fd2 < 0) return 1;
    if (rpc(fd2, "{\"op\":\"acquire_inhibit\",\"kind\":\"system_sleep\",\"ttl_ms\":60000,\"reason\":\"phase5-soak\"}", buf, sizeof(buf)) != 0) return 1;
    if (expect_substr("acquire_inhibit", buf, "\"kind\":\"inhibit_ok\"") != 0) return 1;
    printf("inhibit=%s\n", buf);

    if (rpc(fd1, "{\"op\":\"query_power\"}", buf, sizeof(buf)) != 0) return 1;
    if (expect_substr("inhibit_active", buf, "\"active_inhibitors\":1") != 0) return 1;
    if (expect_substr("sleep_inhibited", buf, "\"sleep_inhibited\":true") != 0) return 1;
    printf("while_held=%s\n", buf);

    close(fd2);
    usleep(200000);

    if (rpc(fd1, "{\"op\":\"query_power\"}", buf, sizeof(buf)) != 0) return 1;
    if (expect_substr("eof_released", buf, "\"active_inhibitors\":0") != 0) return 1;
    if (expect_substr("eof_not_inhibited", buf, "\"sleep_inhibited\":false") != 0) return 1;
    printf("after_eof=%s\n", buf);

    if (rpc(fd1, "{\"op\":\"set_posture\",\"mode\":{\"mode\":\"auto\"}}", buf, sizeof(buf)) != 0) return 1;
    if (expect_substr("restore_auto", buf, "\"kind\":\"ok\"") != 0) return 1;

    close(fd1);
    printf("power-ipc-probe PASS\n");
    return 0;
}
EOF

"$CLANG" --target=aarch64-unknown-freebsd16.0 --sysroot="$USER_SYSROOT" -fuse-ld=lld \
    -O2 -Wall -Werror "$WORK_DIR/power_ipc_probe.c" -o "$WORK_DIR/power-ipc-probe" \
    || gate_abort "failed compiling power-ipc-probe"

"$CLANG" --target=aarch64-unknown-freebsd16.0 --sysroot="$USER_SYSROOT" -fuse-ld=lld \
    -O2 -Wall -Werror -I"$ROOT/freebsd-src/usr/src/sys" \
    "$ROOT/freebsd-src/usr/src/usr.sbin/zzz/zzz.c" -o "$WORK_DIR/zzz" \
    || gate_abort "failed compiling zzz"

LOAD_BEFORE="$(uptime)"
RESULTS_FILE="$EVIDENCE_DIR/results.tsv"

py_rc=0
python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$KOBJ" "$KLP_SYSROOT" "$KERNEL_BIN" "$KERNEL_FULL" "$TESSERA_KO" "$ZRAM_KO" \
    "$ATRIUM_KLP_BIN" "$KLPCTL_BIN" "$MODERAMEND_BIN" "$OSTIARIUS_BIN" \
    "$JAILD_BIN" "$MKFS_TESSERA_BIN" "$FSCK_TESSERA_BIN" \
    "$CLANG" "$LLVM_STRIP" "$EVIDENCE_DIR" "$WORK_DIR" "$RESULTS_FILE" \
    "$CLEANUP_PY" "$EXPECTED_IDENT" "$SOAK_CYCLES" <<'PY' || py_rc=$?
import fcntl
import os
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
from pathlib import Path

(
    ROOT_S, VAAHANA, UEFI, BASE_RAW, LOCK_PATH,
    KOBJ_S, KLP_SYSROOT_S, KERNEL_BIN_S, KERNEL_FULL_S, TESSERA_KO_S, ZRAM_KO_S,
    ATRIUM_KLP, KLPCTL, MODERAMEND, OSTIARIUS,
    JAILD, MKFS_TESSERA, FSCK_TESSERA,
    CLANG, LLVM_STRIP, EVIDENCE_DIR_S, WORK_DIR_S, RESULTS_FILE_S,
    CLEANUP_PY, EXPECTED_IDENT, SOAK_CYCLES_S,
) = sys.argv[1:27]

ROOT = Path(ROOT_S)
SRC = ROOT / "freebsd-src/usr/src"
KOBJ = Path(KOBJ_S)
KLP_SYSROOT = Path(KLP_SYSROOT_S)
EVIDENCE_DIR = Path(EVIDENCE_DIR_S)
WORK = Path(WORK_DIR_S)
RESULTS_FILE = Path(RESULTS_FILE_S)
SOAK_CYCLES = int(SOAK_CYCLES_S)

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"power-soak-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"power-soak-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"power-soak-stage-{PID}.tar")
SERIAL_LOG = EVIDENCE_DIR / "power-soak-serial.log"

rows = []

def run_host(cmd, cwd=None):
    res = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True)
    if res.returncode != 0:
        raise RuntimeError(
            f"command failed (rc={res.returncode}): {' '.join(map(str, cmd))}\n"
            f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    return res

# 1. Build real KLP live-patch fixture patching kern_mib.c -> " power_soak_v1"
kern_base_dir = WORK / "klp_base"
kern_patch_dir = WORK / "klp_patch"
kern_base_dir.mkdir(parents=True, exist_ok=True)
kern_patch_dir.mkdir(parents=True, exist_ok=True)

kmib_orig = (SRC / "sys/kern/kern_mib.c").read_text()
old_kmib = """\tsupported_archs =
#ifdef COMPAT_FREEBSD32
\t    compat_freebsd_32bit ? MACHINE_ARCH " " MACHINE_ARCH32 :
#endif
\t    MACHINE_ARCH;"""
new_kmib = """\tsupported_archs =
#ifdef COMPAT_FREEBSD32
\t    compat_freebsd_32bit ? MACHINE_ARCH " " MACHINE_ARCH32 :
#endif
\t    MACHINE_ARCH " power_soak_v1";"""
if old_kmib not in kmib_orig:
    raise RuntimeError("expected supported_archs stanza not found in kern_mib.c")

(kern_base_dir / "kern_mib.c").write_text(kmib_orig)
(kern_patch_dir / "kern_mib.c").write_text(kmib_orig.replace(old_kmib, new_kmib, 1))

kern_flags = [
    CLANG, "-target", "aarch64-unknown-freebsd16.0",
    f"--sysroot={KLP_SYSROOT}", f"-B{KLP_SYSROOT}/usr/bin",
    "-c", "-O2", "-pipe", "-fno-strict-aliasing", "-g", "-nostdinc",
    f"-I{KOBJ}", f"-I{SRC}/sys", f"-I{SRC}/sys/contrib/ck/include",
    f"-I{SRC}/sys/contrib/libfdt", f"-I{SRC}/sys/contrib/device-tree/include",
    "-D_KERNEL", "-DHAVE_KERNEL_OPTION_HEADERS", "-include", f"{KOBJ}/opt_global.h",
    "-fno-common", '-DLINUX_DTS_VERSION="7.1"',
    "-mstack-protector-guard=sysreg", "-mstack-protector-guard-reg=sp_el0",
    "-mstack-protector-guard-offset=0", "-fno-omit-frame-pointer",
    "-mno-omit-leaf-frame-pointer",
    f"-fdebug-prefix-map=./machine={SRC}/sys/arm64/include",
    "-mgeneral-regs-only", "-ffixed-x18", "-mbranch-protection=standard",
    "-mno-outline-atomics", "-ffreestanding", "-fwrapv", "-fstack-protector-strong",
    "-ftrivial-auto-var-init=zero", "-DKERN_INIT_ALL", "-gdwarf-4",
    "-ffunction-sections", "-fdata-sections", "-fpatchable-function-entry=2,0",
    "-Wall", "-Wstrict-prototypes", "-Wmissing-prototypes", "-Wpointer-arith",
    "-Wcast-qual", "-Wundef", "-Wno-pointer-sign", "-D__printf__=__freebsd_kprintf__",
    "-Wmissing-include-dirs", "-fdiagnostics-show-option", "-Wno-unknown-pragmas",
    "-Wswitch", "-Wno-error=tautological-compare", "-Wno-error=empty-body",
    "-Wno-error=parentheses-equality", "-Wno-error=unused-function",
    "-Wno-error=pointer-sign", "-Wno-error=shift-negative-value",
    "-Wno-address-of-packed-member", "-Wno-format-zero-length", "-std=gnu17", "-Werror",
]
run_host(
    kern_flags + [f"-ffile-prefix-map={kern_base_dir}=ksrc", str(kern_base_dir / "kern_mib.c"), "-o", str(kern_base_dir / "kern_mib.o")],
    cwd=KOBJ,
)
run_host(
    kern_flags + [f"-ffile-prefix-map={kern_patch_dir}=ksrc", str(kern_patch_dir / "kern_mib.c"), "-o", str(kern_patch_dir / "kern_mib.o")],
    cwd=KOBJ,
)

klp_ko = WORK / "power_soak_v1.klp.ko"
dummy_sig = WORK / "dummy.sig"
run_host([
    ATRIUM_KLP, "build",
    "--base-dir", str(kern_base_dir),
    "--patched-dir", str(kern_patch_dir),
    "--target-elf", KERNEL_FULL_S,
    "--target-name", "kernel",
    "--name", "kern-mib-power-soak-v1",
    "--output", str(klp_ko),
])
dummy_sig.write_bytes(b"\0" * 64)

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/power-soak
LOGS=$W/logs
SOAK_CYCLES="$1"
mkdir -p "$LOGS" /usr/local/bin /usr/local/etc/atrium \
    /etc/atrium/services.d /etc/atrium/session.d /var/run/atrium \
    /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status \
    /var/run/atrium/moderamen-power \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis
chmod 0755 "$W" /var/run/atrium /atrium /atrium/sockets
chmod 1777 "$LOGS"
cd "$W"

: > "$W/results.tsv"
ok_step()   { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

install -m 0755 "$W/atrium-moderamend" /usr/local/bin/atrium-moderamend
install -m 0755 "$W/ostiarius"         /usr/local/bin/atrium-ostiarius
install -m 0755 "$W/atrium-jaild"      /usr/local/bin/atrium-jaild
install -m 0755 "$W/klpctl"            /sbin/klpctl
install -m 0755 "$W/mkfs-tessera"      /usr/local/bin/mkfs-tessera
install -m 0755 "$W/tessera-fsck"      /usr/local/bin/tessera-fsck
install -m 0755 "$W/power-ipc-probe"   /usr/local/bin/power-ipc-probe
install -m 0755 "$W/zzz"               /usr/local/bin/zzz
install -m 0644 "$W/jaild.policy.toml" /etc/atrium/jaild.policy.toml
install -m 0644 "$W/atrium.devfs.rules" /usr/local/etc/atrium/devfs.rules
install -m 0644 "$W/60-atrium-moderamend.toml" /etc/atrium/services.d/60-atrium-moderamend.toml
install -m 0644 "$W/45-atrium-ostiarius.toml" /etc/atrium/services.d/45-atrium-ostiarius.toml

# Check 4: kernel_power_sysctls
SUP_STYPE="$(sysctl -n kern.power.supported_stype 2>/dev/null || true)"
sysctl_ok=1
for name in \
    kern.power.supported_stype \
    debug.psci.suspend_bounce \
    kern.psci.suspend_count \
    machdep.psci_idle \
    machdep.psci_idle_entries \
    kern.klp.suspend_count \
    kern.klp.retired_count \
    kern.klp.retired_reaped \
    kern.sched.power_policy \
    kern.sched.energy_cap_mw
do
    if ! sysctl -n "$name" >/dev/null 2>&1; then
        echo "missing sysctl: $name" >> "$LOGS/sysctls.log"
        sysctl_ok=0
    fi
done
if [ "$sysctl_ok" -eq 1 ] && printf '%s\n' "$SUP_STYPE" | grep -q 'suspend_to_idle'; then
    ok_step kernel_power_sysctls "supported_stype=$SUP_STYPE; all Phase 1-5 kernel sysctls present"
else
    fail_step kernel_power_sysctls "missing sysctl or suspend_to_idle (supported_stype=$SUP_STYPE)"
fi

# Check 5: policy_and_devfs_guest
if /usr/local/bin/atrium-jaild check-policy --policy /etc/atrium/jaild.policy.toml >"$LOGS/check-policy.log" 2>&1 \
   && grep -q 'atrium_moderamen=34' /usr/local/etc/atrium/devfs.rules \
   && grep -q 'atrium_ostiarius=35' /usr/local/etc/atrium/devfs.rules \
   && grep -q "add path 'power'" /usr/local/etc/atrium/devfs.rules; then
    ok_step policy_and_devfs_guest "jaild policy valid + devfs ruleset 34 & 35 (incl. /dev/power) installed"
else
    fail_step policy_and_devfs_guest "policy or devfs validation failed"
fi

# Check 6: kmods_load
KMOD_OK=1
kldunload tessera_fs 2>/dev/null || true
kldunload atrium_zram 2>/dev/null || true
if ! kldload "$W/tessera_fs.ko" >"$LOGS/kldload.log" 2>&1; then
    KMOD_OK=0
fi
if ! kldload "$W/atrium_zram.ko" >>"$LOGS/kldload.log" 2>&1; then
    KMOD_OK=0
fi
if [ "$KMOD_OK" -eq 1 ] \
   && sysctl -n kern.tessera.suspend_count >/dev/null 2>&1 \
   && sysctl -n kern.tessera.suspend_cas_purges >/dev/null 2>&1 \
   && sysctl -n kern.zram.suspends >/dev/null 2>&1; then
    ok_step kmods_load "tessera_fs.ko + atrium_zram.ko loaded; suspend counters live"
else
    fail_step kmods_load "kmod load or suspend sysctl check failed (see logs/kldload.log)"
fi

# Check 7: tessera_mount_and_seed
T_IMG="/var/tmp/soak.tessera.img"
T_MNT="/mnt/tessera-soak"
T_SHA="$LOGS/tessera.sha256"
MD_UNIT=""
T_MOUNTED=0
rm -f "$T_IMG" "$T_SHA"
mkdir -p "$T_MNT"
if /usr/local/bin/mkfs-tessera --create -s 32 "$T_IMG" >"$LOGS/mkfs-tessera.log" 2>&1 \
   && MD_UNIT="$(mdconfig -a -t vnode -f "$T_IMG" 2>>"$LOGS/mkfs-tessera.log")" \
   && mount -t tessera "/dev/$MD_UNIT" "$T_MNT" >>"$LOGS/mkfs-tessera.log" 2>&1; then
    T_MOUNTED=1
    printf 'phase5-soak-seed-payload-2026-12-17\n' > "$T_MNT/seed.dat"
    dd if=/dev/zero bs=4096 count=8 2>/dev/null | tr '\0' 'S' >> "$T_MNT/seed.dat"
    sync
    cat "$T_MNT/seed.dat" >/dev/null
    SEED_HASH="$(sha256 -q "$T_MNT/seed.dat")"
    printf '%s  seed.dat\n' "$SEED_HASH" > "$T_SHA"
    ok_step tessera_mount_and_seed "32 MiB Tessera image mounted on /dev/$MD_UNIT; seed.dat sha256=$SEED_HASH"
else
    fail_step tessera_mount_and_seed "mkfs/mdconfig/mount failed (see logs/mkfs-tessera.log)"
fi

# Check 8: klp_apply_positive_control
KLP_APPLIED=0
ARCHS_PRE="$(sysctl -n kern.supported_archs 2>/dev/null || true)"
sysctl kern.klp.require_sig=0 >"$LOGS/klp.log" 2>&1 || true
if /sbin/klpctl apply "$W/power_soak_v1.klp.ko" "$W/dummy.sig" --timeout-ms 5000 >>"$LOGS/klp.log" 2>&1; then
    ARCHS_POST="$(sysctl -n kern.supported_archs 2>/dev/null || true)"
    if printf '%s\n' "$ARCHS_POST" | grep -q 'power_soak_v1'; then
        KLP_APPLIED=1
        ok_step klp_apply_positive_control "kern.supported_archs '$ARCHS_PRE' -> '$ARCHS_POST'"
    else
        fail_step klp_apply_positive_control "klpctl apply succeeded but power_soak_v1 absent in '$ARCHS_POST'"
    fi
else
    fail_step klp_apply_positive_control "klpctl apply failed (see logs/klp.log)"
fi

# Check 9: idle_wakeup_3windows
sum_vmstat_i() {
    vmstat -i | awk '
        $1 == "Total" { total = $2 }
        NR > 1 && $1 != "Total" && $(NF-1) ~ /^[0-9]+$/ { acc += $(NF-1) }
        END { print (total != "" ? total : acc) }
    '
}
: > "$LOGS/idle-wakeups.log"
WAKE_OK=1
w=1
WAKE_SUMMARY=""
while [ "$w" -le 3 ]; do
    t0="$(sum_vmstat_i)"
    sleep 3
    t1="$(sum_vmstat_i)"
    if [ -n "$t0" ] && [ -n "$t1" ] && [ "$t1" -ge "$t0" ] 2>/dev/null; then
        delta=$((t1 - t0))
        rate=$((delta / 3))
        printf 'window=%d t0=%s t1=%s delta_3s=%d approx_rate_hz=%d\n' "$w" "$t0" "$t1" "$delta" "$rate" >> "$LOGS/idle-wakeups.log"
        WAKE_SUMMARY="${WAKE_SUMMARY}w${w}=${rate}/s "
    else
        printf 'window=%d INVALID t0=%s t1=%s\n' "$w" "$t0" "$t1" >> "$LOGS/idle-wakeups.log"
        WAKE_OK=0
    fi
    w=$((w + 1))
done
if [ "$WAKE_OK" -eq 1 ]; then
    ok_step idle_wakeup_3windows "3x3s vmstat -i windows: $WAKE_SUMMARY"
else
    fail_step idle_wakeup_3windows "vmstat -i counter read failed (see logs/idle-wakeups.log)"
fi

# Check 10: moderamend_live_power_ipc
pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
pw usershow _moderamen >/dev/null 2>&1 || pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin
chown _moderamen:_moderamen /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status /var/run/atrium/moderamen-power
chmod 0755 /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status /var/run/atrium/moderamen-power
printf '50001 alice org.atrium.forum-wm session\n' > /var/run/atrium/app-registry
printf 'alice\n' > /atrium/sockets/ostiarius/active-session
chmod 0644 /var/run/atrium/app-registry /atrium/sockets/ostiarius/active-session
rm -f /atrium/sockets/ostiarius/session-locked \
    /var/run/atrium/moderamen-wm/moderamend-wm.sock \
    /var/run/atrium/moderamen-status/moderamend-status.sock \
    /var/run/atrium/moderamen-power/moderamend-power.sock

su -m _moderamen -c '/usr/local/bin/atrium-moderamend' >"$LOGS/moderamend.log" 2>&1 &
MOD_PID=$!
i=0
while [ "$i" -lt 60 ] && [ ! -S /var/run/atrium/moderamen-power/moderamend-power.sock ]; do
    sleep 0.1
    i=$((i + 1))
done
if /usr/local/bin/power-ipc-probe >"$LOGS/power-ipc-probe.log" 2>&1; then
    ok_step moderamend_live_power_ipc "moderamend (_moderamen uid 65059) live posture + inhibitor acquire/EOF release PASS"
else
    fail_step moderamend_live_power_ipc "power-ipc-probe failed (see logs/power-ipc-probe.log)"
fi

# Checks 11..13: suspend_bounce_cycle_1..3
sysctl debug.psci.suspend_bounce=1 >"$LOGS/suspend-cycles.log" 2>&1 || true
printf 'cycle\tpsci_before\tpsci_after\tklp_before\tklp_after\ttessera_before\ttessera_after\tpurges_before\tpurges_after\tzram_before\tzram_after\n' >> "$LOGS/suspend-cycles.log"

c=1
while [ "$c" -le "$SOAK_CYCLES" ]; do
    STEP_NAME="suspend_bounce_cycle_${c}"
    if [ "$T_MOUNTED" -eq 1 ]; then
        printf 'cycle-%d-payload-soak\n' "$c" > "$T_MNT/cycle_${c}.dat"
        sync
        cat "$T_MNT/cycle_${c}.dat" >/dev/null
        cat "$T_MNT/seed.dat" >/dev/null
        CHASH="$(sha256 -q "$T_MNT/cycle_${c}.dat")"
        printf '%s  cycle_%d.dat\n' "$CHASH" "$c" >> "$T_SHA"
    fi

    P0="$(sysctl -n kern.psci.suspend_count 2>/dev/null || echo 0)"
    K0="$(sysctl -n kern.klp.suspend_count 2>/dev/null || echo 0)"
    T0="$(sysctl -n kern.tessera.suspend_count 2>/dev/null || echo 0)"
    C0="$(sysctl -n kern.tessera.suspend_cas_purges 2>/dev/null || echo 0)"
    Z0="$(sysctl -n kern.zram.suspends 2>/dev/null || echo 0)"

    if ! /usr/local/bin/zzz >>"$LOGS/suspend-cycles.log" 2>&1; then
        fail_step "$STEP_NAME" "/usr/local/bin/zzz failed"
        c=$((c + 1))
        continue
    fi

    # power_pm_suspend dispatches asynchronously via taskqueue_thread; bounded wait <= 30s
    t=0
    P1="$P0"
    while [ "$t" -lt 300 ]; do
        P1="$(sysctl -n kern.psci.suspend_count 2>/dev/null || echo 0)"
        if [ "$P1" -gt "$P0" ] 2>/dev/null; then
            break
        fi
        sleep 0.1
        t=$((t + 1))
    done

    K1="$(sysctl -n kern.klp.suspend_count 2>/dev/null || echo 0)"
    T1="$(sysctl -n kern.tessera.suspend_count 2>/dev/null || echo 0)"
    C1="$(sysctl -n kern.tessera.suspend_cas_purges 2>/dev/null || echo 0)"
    Z1="$(sysctl -n kern.zram.suspends 2>/dev/null || echo 0)"
    printf '%d\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
        "$c" "$P0" "$P1" "$K0" "$K1" "$T0" "$T1" "$C0" "$C1" "$Z0" "$Z1" >> "$LOGS/suspend-cycles.log"

    SHA_OK=1
    if [ "$T_MOUNTED" -eq 1 ]; then
        while read -r exp_sum fname; do
            got_sum="$(sha256 -q "$T_MNT/$fname" 2>/dev/null || echo ERR)"
            if [ "$got_sum" != "$exp_sum" ]; then
                SHA_OK=0
            fi
        done < "$T_SHA"
    else
        SHA_OK=0
    fi
    KLP_STILL_ON=0
    if sysctl -n kern.supported_archs 2>/dev/null | grep -q 'power_soak_v1'; then
        KLP_STILL_ON=1
    fi

    if [ "$((P1 - P0))" -eq 1 ] \
       && [ "$((K1 - K0))" -eq 1 ] \
       && [ "$((T1 - T0))" -ge 1 ] \
       && [ "$((C1 - C0))" -ge 1 ] \
       && [ "$((Z1 - Z0))" -eq 1 ] \
       && [ "$KLP_STILL_ON" -eq 1 ] \
       && [ "$SHA_OK" -eq 1 ]; then
        ok_step "$STEP_NAME" "psci +1 ($P1), klp +1 ($K1), tessera +$((T1-T0)) ($T1), purges +$((C1-C0)) ($C1), zram +1 ($Z1), KLP active, sha256 intact"
    else
        fail_step "$STEP_NAME" "counter/integrity mismatch: psci=$P0->$P1 klp=$K0->$K1 tessera=$T0->$T1 purges=$C0->$C1 zram=$Z0->$Z1 klp_on=$KLP_STILL_ON sha_ok=$SHA_OK"
    fi
    c=$((c + 1))
done

# Post-suspend IPC liveness sanity before stopping moderamend
/usr/local/bin/power-ipc-probe >"$LOGS/power-ipc-probe-post-suspend.log" 2>&1 || true
kill "$MOD_PID" 2>/dev/null || true
wait "$MOD_PID" 2>/dev/null || true

# Check 14: klp_revert_and_reaper
if [ "$KLP_APPLIED" -eq 1 ]; then
    if /sbin/klpctl revert kern-mib-power-soak-v1 --timeout-ms 5000 >>"$LOGS/klp.log" 2>&1; then
        ARCHS_REV="$(sysctl -n kern.supported_archs 2>/dev/null || true)"
        w_r=0
        RC_RET="$(sysctl -n kern.klp.retired_count 2>/dev/null || echo 1)"
        RC_REAP="$(sysctl -n kern.klp.retired_reaped 2>/dev/null || echo 0)"
        RC_ACT="$(sysctl -n kern.klp.active_count 2>/dev/null || echo 1)"
        RC_TOK="$(sysctl -n kern.klp.transitions_ok 2>/dev/null || echo 0)"
        while [ "$w_r" -lt 150 ]; do
            RC_RET="$(sysctl -n kern.klp.retired_count 2>/dev/null || echo 1)"
            RC_REAP="$(sysctl -n kern.klp.retired_reaped 2>/dev/null || echo 0)"
            if [ "$RC_RET" -eq 0 ]; then
                break
            fi
            sleep 0.1
            w_r=$((w_r + 1))
        done
        if ! printf '%s\n' "$ARCHS_REV" | grep -q 'power_soak_v1' \
           && [ "$RC_ACT" -eq 0 ] && [ "$RC_TOK" -ge 2 ] && [ "$RC_RET" -eq 0 ]; then
            ok_step klp_revert_and_reaper "reverted; active=$RC_ACT transitions_ok=$RC_TOK retired_count=$RC_RET retired_reaped=$RC_REAP archs='$ARCHS_REV'"
        else
            fail_step klp_revert_and_reaper "reaper/revert incomplete (active=$RC_ACT transitions_ok=$RC_TOK retired=$RC_RET reaped=$RC_REAP archs='$ARCHS_REV')"
        fi
    else
        fail_step klp_revert_and_reaper "klpctl revert failed (see logs/klp.log)"
    fi
else
    fail_step klp_revert_and_reaper "skipped because initial klp apply failed"
fi

# Check 15: tessera_unmount_and_fsck_scrub
UMOUNT_OK=0
if [ "$T_MOUNTED" -eq 1 ]; then
    if umount "$T_MNT" >>"$LOGS/fsck-tessera.log" 2>&1 && mdconfig -d -u "$MD_UNIT" >>"$LOGS/fsck-tessera.log" 2>&1; then
        UMOUNT_OK=1
    fi
else
    UMOUNT_OK=1
fi
if [ "$UMOUNT_OK" -eq 1 ] \
   && /usr/local/bin/tessera-fsck "$T_IMG" >"$LOGS/fsck-tessera.log" 2>&1 \
   && grep -q 'CLEAN' "$LOGS/fsck-tessera.log"; then
    ok_step tessera_unmount_and_fsck_scrub "unmounted cleanly; tessera-fsck reported CLEAN"
else
    fail_step tessera_unmount_and_fsck_scrub "umount or tessera-fsck failed (see logs/fsck-tessera.log)"
fi
kldunload atrium_zram 2>/dev/null || true
kldunload tessera_fs 2>/dev/null || true

# Check 16: zero_kernel_and_daemon_panics
dmesg >"$LOGS/dmesg.log" 2>&1 || true
if ! grep -qiE 'panic:|fatal trap|KASSERT|spin lock.*held too long' "$LOGS/dmesg.log" 2>/dev/null \
   && ! grep -qi 'panic' "$LOGS/moderamend.log" "$LOGS/power-ipc-probe.log" 2>/dev/null; then
    ok_step zero_kernel_and_daemon_panics "zero kernel panics/KASSERTs/fatal traps or daemon panics"
else
    fail_step zero_kernel_and_daemon_panics "panic or KASSERT detected in logs"
fi
'''

STAGE_BINS = [
    ("atrium-moderamend", MODERAMEND),
    ("ostiarius", OSTIARIUS),
    ("atrium-jaild", JAILD),
    ("klpctl", KLPCTL),
    ("mkfs-tessera", MKFS_TESSERA),
    ("tessera-fsck", FSCK_TESSERA),
    ("power-ipc-probe", str(WORK / "power-ipc-probe")),
    ("zzz", str(WORK / "zzz")),
]
STAGE_FILES = [
    ("power_soak_v1.klp.ko", str(klp_ko)),
    ("dummy.sig", str(dummy_sig)),
    ("tessera_fs.ko", TESSERA_KO_S),
    ("atrium_zram.ko", ZRAM_KO_S),
    ("jaild.policy.toml", str(ROOT / "etc/jaild.policy.toml")),
    ("atrium.devfs.rules", str(ROOT / "etc/atrium.devfs.rules")),
    ("60-atrium-moderamend.toml", str(ROOT / "moderamen/etc/services.d/60-atrium-moderamend.toml")),
    ("45-atrium-ostiarius.toml", str(ROOT / "portcullis/ostiarius/etc/services.d/45-atrium-ostiarius.toml")),
]

try:
    with tempfile.TemporaryDirectory(prefix="power-soak-stage-") as td:
        with tarfile.open(STAGE_TAR, "w") as tf:
            kdst = os.path.join(td, "kernel")
            shutil.copy2(KERNEL_BIN_S, kdst)
            run_host([LLVM_STRIP, "--strip-debug", kdst])
            tf.add(kdst, arcname="kernel")
            for arcname, hostpath in STAGE_BINS:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                run_host([LLVM_STRIP, "--strip-debug", dst])
                tf.add(dst, arcname=arcname)
            for arcname, hostpath in STAGE_FILES:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                if arcname.endswith(".ko") and not arcname.endswith(".klp.ko"):
                    run_host([LLVM_STRIP, "--strip-debug", dst])
                tf.add(dst, arcname=arcname)
            drv = os.path.join(td, "run-soak.sh")
            with open(drv, "w") as f:
                f.write(GUEST_DRIVER)
            os.chmod(drv, 0o755)
            tf.add(drv, arcname="run-soak.sh")
    sz = os.path.getsize(STAGE_TAR)
    pad = (4096 - (sz % 4096)) % 4096
    if pad:
        with open(STAGE_TAR, "ab") as f:
            f.write(b"\0" * pad)
    rows.append(("prerequisites_and_stage", 0, f"built power_soak_v1.klp.ko + packed stage tar ({os.path.getsize(STAGE_TAR)} bytes)"))
except Exception as e:
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    raise

with open(EVIDENCE_RAW, "wb") as f:
    f.truncate(32 * 1024 * 1024)

class SerialReader:
    def __init__(self, proc, logf):
        self.proc = proc
        self.logf = logf
        self.buf = bytearray()
        self.cond = threading.Condition()
        self.eof = False
        threading.Thread(target=self._run, daemon=True).start()

    def _run(self):
        fd = self.proc.stdout.fileno()
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                with self.cond:
                    self.eof = True
                    self.cond.notify_all()
                return
            self.logf.write(chunk)
            self.logf.flush()
            with self.cond:
                self.buf.extend(chunk)
                self.cond.notify_all()

    def wait_for(self, pattern, timeout_s, start_pos=0):
        rx = re.compile(pattern)
        deadline = time.monotonic() + timeout_s
        with self.cond:
            while True:
                m = rx.search(self.buf, start_pos)
                if m:
                    return bytes(self.buf[start_pos:m.end()]), m.end()
                if self.eof:
                    raise RuntimeError(f"vaahana EOF waiting for {pattern!r}")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError(f"timeout ({timeout_s}s) waiting for {pattern!r}")
                self.cond.wait(timeout=min(rem, 1.0))

    def pos(self):
        with self.cond:
            return len(self.buf)

def send_cmd(proc, reader, cmd, marker, timeout_s=300):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 8):
        proc.stdin.write(full[i:i+8])
        proc.stdin.flush()
        time.sleep(0.02)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
poweroff_rc = -1
try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    cmd = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4",
        "--disk", RUN_RAW, "--disk", STAGE_TAR, "--disk", EVIDENCE_RAW,
    ]
    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        send_cmd(proc, reader, "rm -rf /opt/power-soak && install -d -m 0755 /opt/power-soak", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/power-soak; echo stage_rc=$?", "STG", 180)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")

        nb = send_cmd(
            proc, reader,
            "mkdir -p /boot/kernel.power-soak && "
            "cp /opt/power-soak/kernel /boot/kernel.power-soak/kernel && "
            "chmod 555 /boot/kernel.power-soak/kernel && "
            "(grep -q '^kern.sched.name=' /boot/loader.conf || printf 'kern.sched.name=\"Laminar\"\\n' >> /boot/loader.conf) && "
            "nextboot -k kernel.power-soak && echo NEXTBOOT_OK",
            "NB", 120,
        )
        if "NEXTBOOT_OK" not in nb:
            rows.append(("kernel_nextboot_and_ident", 1, f"nextboot setup failed: {nb.strip()}"))
        else:
            p_reb = reader.pos()
            proc.stdin.write(b"shutdown -r now\r")
            proc.stdin.flush()
            _, p2 = reader.wait_for(rb"login:", 300, start_pos=p_reb)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(rb"root@.*#", 60, start_pos=p2)
            kver = send_cmd(proc, reader, "sysctl -n kern.version kern.sched.name", "KV", 60)
            if EXPECTED_IDENT in kver and "Laminar" in kver:
                rows.append(("kernel_nextboot_and_ident", 0, f"booted ATRIUM-NODEBUG+Laminar ({EXPECTED_IDENT})"))
                send_cmd(proc, reader, f"sh /opt/power-soak/run-soak.sh {SOAK_CYCLES}; echo SOAK_DONE=$?", "SOAK", 600)
                send_cmd(proc, reader, "(cd /opt/power-soak && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)
            else:
                rows.append(("kernel_nextboot_and_ident", 1, f"unexpected booted kernel: {kver.strip()}"))

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)

    if os.path.getsize(EVIDENCE_RAW) > 0:
        with tarfile.open(EVIDENCE_RAW, "r:") as tf:
            tf.extractall(EVIDENCE_DIR)
    res_tsv = EVIDENCE_DIR / "results.tsv"
    if res_tsv.exists():
        for line in res_tsv.read_text().splitlines():
            parts = line.split("\t", 3)
            if len(parts) == 4 and parts[0] == "CHECK":
                rows.append((parts[1], int(parts[2]), parts[3]))
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    subprocess.run(["python3", CLEANUP_PY, VM_DIR, RUN_RAW_NAME, EVIDENCE_RAW_NAME], check=False)
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = 0 if (poweroff_rc == 0 and not any(os.path.exists(p) for p in (RUN_RAW, STAGE_TAR, EVIDENCE_RAW))) else 1
rows.append(("poweroff_and_cleanup", cleanup_ok, f"poweroff_rc={poweroff_rc}; disposable clone, stage tar, evidence disk removed"))

with open(RESULTS_FILE, "w") as rf:
    for name, rc, msg in rows:
        rf.write(f"{name}\t{rc}\t{msg}\n")
PY
py_rc=$?
LOAD_AFTER="$(uptime)"
{
    printf 'before: %s\n' "$LOAD_BEFORE"
    printf 'after:  %s\n' "$LOAD_AFTER"
} > "$EVIDENCE_DIR/host-load.txt"

[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

LOAD_BEFORE_CLEAN="$(printf '%s' "$LOAD_BEFORE" | tr -d '\n')"
LOAD_AFTER_CLEAN="$(printf '%s' "$LOAD_AFTER" | tr -d '\n')"

while IFS='	' read -r name rc msg; do
    if [ "$rc" = "0" ]; then
        ok "$name: $msg"
    else
        bad "$name (rc=$rc): $msg"
    fi
    if [ "$name" = "prerequisites_and_stage" ]; then
        ok "host_load_recorded: before=[$LOAD_BEFORE_CLEAN] after=[$LOAD_AFTER_CLEAN]"
    fi
done < "$RESULTS_FILE"

gate_end
