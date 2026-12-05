#!/bin/sh
# bootless-userspace-kmod-vm-check.sh: Swarm 2 End-to-End Vaahana Arm64 HVF VM gate
# for userspace zero-drop service reload (`atrium-portcullisd-bootstrap` + `atrium-jaild`
# + `atrium-liveupd reload-service`), live signed kmod hot-swap (`atrium-liveupd swap-kmod`),
# and orchestrator + Curia read-only status integration.
#
# Usage:
#   sh scripts/bootless-userspace-kmod-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN     default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI    default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW        default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   KLP_OBJ_ROOT    default: $HOME/atrium-vm/klp-obj
#   USER_SYSROOT    default: <repo>/sysroot
#   VAAHANA_LOCK    default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR    default: <repo>/scratch/bootless-update-w2-gate/userspace-kmod
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,18p' "$0"
            exit 0
            ;;
        *)
            printf 'bootless-userspace-kmod-vm-check: unknown argument: %s\n' "$1" >&2
            exit 2
            ;;
    esac
    shift
done

RUST_TARGET="aarch64-unknown-freebsd"
VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
if [ ! -x "$VAAHANA_BIN" ]; then
    VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
fi
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
KLP_OBJ_ROOT="${KLP_OBJ_ROOT:-$HOME/atrium-vm/klp-obj}"
KLP_KERNEL_OBJ="${KLP_KERNEL_OBJ:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG}"
KLP_SYSROOT="${KLP_SYSROOT:-$KLP_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/tmp}"
USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot}"

ATRIUM_KLP_BIN="${ATRIUM_KLP_BIN:-$ROOT/atrium-klp/target/release/atrium-klp}"
KLPCTL_BIN="${KLPCTL_BIN:-$ROOT/atrium-klp/target/$RUST_TARGET/release/klpctl}"
LIVEUPD_BIN="${LIVEUPD_BIN:-$ROOT/atrium-liveupd/target/$RUST_TARGET/release/atrium-liveupd}"
BOOTSTRAP_BIN="${BOOTSTRAP_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/atrium-portcullisd-bootstrap}"
JAILD_BIN="${JAILD_BIN:-$ROOT/portcullis/target/$RUST_TARGET/release/atrium-jaild}"
CURIA_BIN="${CURIA_BIN:-$ROOT/curia/target/$RUST_TARGET/release/curia}"
KSIG_RUST_A="${KSIG_RUST_A:-$ROOT/atrium-ksig/target/aarch64-unknown-none-softfloat/release/libatrium_ksig.a}"

CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLD="${LLD:-/opt/homebrew/opt/lld/bin/ld.lld}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/bootless-update-w2-gate/userspace-kmod}"

KERNEL_BIN="$KLP_KERNEL_OBJ/kernel"
NULLFS_KO="$KLP_KERNEL_OBJ/modules/Users/girivs/src/bsd/freebsd-src/usr/src/sys/modules/nullfs/nullfs.ko"

# 16 checks total:
#   1 prereqs
#   + 1 host fixtures & cross-builds (atrium_ksig.ko, fresco.ko v1/v2 + kmod sigs, C helpers, curia probe/test)
#   + 1 boot KLP kernel + atrium_ksig.ko
#   + 3 zero-drop jailed service reload (start + v1, v1->v2 with 0 ECONNREFUSED, v3 broken->rollback to v2 with 0 ECONNREFUSED)
#   + 5 live signed kmod hot-swap (load v1, neg missing sig, neg garbage sig, neg wrong key, pos swap v1->v2)
#   + 3 orchestrator + Curia status integration (status --json + file perms, curia-liveupd-probe, curia lib unit tests)
#   + 1 PSCI poweroff + 1 disposable cleanup
gate_begin bootless-userspace-kmod-vm-check 16

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$KERNEL_BIN" ] || gate_abort "ATRIUM-NODEBUG kernel missing: $KERNEL_BIN"
[ -f "$NULLFS_KO" ] || gate_abort "ATRIUM-NODEBUG nullfs.ko missing: $NULLFS_KO"
[ -f "$USER_SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$USER_SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $USER_SYSROOT"
[ -x "$CLANG" ] && [ -x "$LLD" ] && [ -x "$LLVM_STRIP" ] \
    || gate_abort "clang/ld.lld/llvm-strip missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] || gate_abort "disposable-vm-cleanup.py missing"
[ -f "$ROOT/etc/jaild.policy.toml" ] || gate_abort "etc/jaild.policy.toml missing"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --bin atrium-klp) \
        || gate_abort "host build atrium-klp failed"
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --target "$RUST_TARGET" --bin klpctl) \
        || gate_abort "cross-build klpctl ($RUST_TARGET) failed"
    (cd "$ROOT/atrium-liveupd" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-liveupd) \
        || gate_abort "cross-build atrium-liveupd ($RUST_TARGET) failed"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$RUST_TARGET" \
        -p portcullisd --bin atrium-portcullisd-bootstrap -p jaild --bin atrium-jaild) \
        || gate_abort "cross-build portcullisd-bootstrap & jaild ($RUST_TARGET) failed"
    (cd "$ROOT/atrium-ksig" && cargo build --offline --release --target aarch64-unknown-none-softfloat -Z build-std=core) \
        || gate_abort "cross-build libatrium_ksig.a failed"
    (cd "$ROOT/curia" && cargo build --offline --release --target "$RUST_TARGET" --bin curia) \
        || gate_abort "cross-build curia ($RUST_TARGET) failed"
fi

[ -x "$ATRIUM_KLP_BIN" ] || gate_abort "atrium-klp binary missing: $ATRIUM_KLP_BIN"
[ -x "$KLPCTL_BIN" ] || gate_abort "klpctl binary missing: $KLPCTL_BIN"
[ -x "$LIVEUPD_BIN" ] || gate_abort "atrium-liveupd binary missing: $LIVEUPD_BIN"
[ -x "$BOOTSTRAP_BIN" ] || gate_abort "atrium-portcullisd-bootstrap missing: $BOOTSTRAP_BIN"
[ -x "$JAILD_BIN" ] || gate_abort "atrium-jaild missing: $JAILD_BIN"
[ -x "$CURIA_BIN" ] || gate_abort "curia binary missing: $CURIA_BIN"
[ -f "$KSIG_RUST_A" ] || gate_abort "libatrium_ksig.a missing: $KSIG_RUST_A"
ok "prerequisites (arm64 HVF, vaahana, uefi, base.raw, klp-obj, liveupd, bootstrap, jaild, curia, ksig, clang)"

WORK_DIR="$EVIDENCE_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$EVIDENCE_DIR" "$WORK_DIR"

RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="liveupd-arm64-gate-run-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/liveupd-arm64-gate-stage-${RUN_ID}.tar"

cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" "$RUN_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$KLP_KERNEL_OBJ" "$NULLFS_KO" "$KLP_SYSROOT" "$USER_SYSROOT" \
    "$ATRIUM_KLP_BIN" "$KLPCTL_BIN" "$LIVEUPD_BIN" "$BOOTSTRAP_BIN" "$JAILD_BIN" "$CURIA_BIN" "$KSIG_RUST_A" \
    "$CLANG" "$LLD" "$LLVM_STRIP" "$EVIDENCE_DIR" "$WORK_DIR" "$RESULTS_FILE" \
    "$VM_DIR" "$RUN_RAW_NAME" "$STAGE_TAR" <<'PY' || py_rc=$?
import base64
import fcntl
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import threading
import time
from pathlib import Path

(
    ROOT_S, VAAHANA, UEFI, BASE_RAW, LOCK_PATH,
    KLP_KERNEL_OBJ_S, NULLFS_KO_S, KLP_SYSROOT, USER_SYSROOT,
    ATRIUM_KLP, KLPCTL, LIVEUPD, BOOTSTRAP, JAILD, CURIA, KSIG_RUST_A,
    CLANG, LLD, LLVM_STRIP, EVIDENCE_DIR_S, WORK_DIR_S, RESULTS_FILE_S,
    VM_DIR_S, RUN_RAW_NAME, STAGE_TAR_S,
) = sys.argv[1:26]

ROOT = Path(ROOT_S)
SRC = ROOT / "freebsd-src/usr/src"
KOBJ = Path(KLP_KERNEL_OBJ_S)
KERNEL_BIN = KOBJ / "kernel"
NULLFS_KO = Path(NULLFS_KO_S)
EVIDENCE_DIR = Path(EVIDENCE_DIR_S)
WORK = Path(WORK_DIR_S)
RESULTS_FILE = Path(RESULTS_FILE_S)
VM_DIR = Path(VM_DIR_S)
RUN_RAW = VM_DIR / RUN_RAW_NAME
STAGE_TAR = Path(STAGE_TAR_S)
SERIAL_LOG = EVIDENCE_DIR / "vaahana-liveupd-arm64-serial.log"

rows = []


def add_row(name, rc, summary):
    rows.append((name, rc, summary))


def run_host(cmd, cwd=None, check=True):
    res = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True)
    if check and res.returncode != 0:
        raise RuntimeError(
            f"command failed (rc={res.returncode}): {' '.join(map(str, cmd))}\n"
            f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    return res


# ---------------------------------------------------------------------------
# 1. Keys, kmods (atrium_ksig.ko + fresco.ko v1/v2), C reload svc/client, curia probe/test
# ---------------------------------------------------------------------------
keys_dir = WORK / "keys"
keys_dir.mkdir(parents=True)
boot_priv = keys_dir / "boot_priv.pem"
boot_pub = keys_dir / "boot_pub.pem"
wrong_priv = keys_dir / "wrong_priv.pem"
wrong_pub = keys_dir / "wrong_pub.pem"

run_host(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", str(boot_priv)])
run_host(["openssl", "pkey", "-in", str(boot_priv), "-pubout", "-out", str(boot_pub)])
run_host(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", str(wrong_priv)])
run_host(["openssl", "pkey", "-in", str(wrong_priv), "-pubout", "-out", str(wrong_pub)])

spki_der = subprocess.check_output(["openssl", "pkey", "-pubin", "-in", str(boot_pub), "-outform", "DER"])
boot_key_id = hashlib.sha256(spki_der).hexdigest()
uncomp_der = subprocess.check_output(
    ["openssl", "ec", "-pubin", "-in", str(boot_pub), "-conv_form", "uncompressed", "-outform", "DER"],
    stderr=subprocess.DEVNULL,
)
sec1_uncomp = uncomp_der[-65:]
assert len(sec1_uncomp) == 65 and sec1_uncomp[0] == 0x04
boot_keys_tunable = f"{boot_key_id}:{sec1_uncomp.hex()}"
(WORK / "boot_keys_tunable.txt").write_text(boot_keys_tunable + "\n")

kmod_cflags = [
    CLANG, "-target", "aarch64-unknown-freebsd16.0",
    f"--sysroot={KLP_SYSROOT}", f"-B{KLP_SYSROOT}/usr/bin",
    "-c", "-O2", "-pipe", "-fno-common", "-fno-strict-aliasing", "-g", "-gdwarf-4", "-nostdinc",
    f"-I{KOBJ}", f"-I{SRC}/sys", f"-I{SRC}/sys/contrib/ck/include",
    "-D_KERNEL", "-DKLD_MODULE", "-DHAVE_KERNEL_OPTION_HEADERS",
    "-include", f"{KOBJ}/opt_global.h",
    "-mstack-protector-guard=sysreg", "-mstack-protector-guard-reg=sp_el0",
    "-mstack-protector-guard-offset=0", "-fno-omit-frame-pointer", "-mno-omit-leaf-frame-pointer",
    "-fPIC", "-ffixed-x18", "-mbranch-protection=standard", "-mno-outline-atomics",
    "-ffreestanding", "-fwrapv", "-fstack-protector-strong",
    "-fpatchable-function-entry=2,0", "-std=gnu17", "-Werror", "-Wno-unused-parameter", "-Wno-unused-function",
]

# Build arm64 atrium_ksig.ko inside WORK
ksig_build = WORK / "ksig_build"
ksig_build.mkdir(parents=True)
run_host([
    LLD, "-m", "aarch64elf", "-r", "--gc-sections",
    "--undefined=atrium_ksig_set_boot_keys",
    "--undefined=atrium_ksig_boot_key_count",
    "--undefined=atrium_ksig_workspace_size",
    "--undefined=atrium_ksig_workspace_align",
    "--undefined=atrium_ksig_verify_klp_ws",
    "--undefined=atrium_ksig_verify_klp",
    "-o", str(ksig_build / "atrium_ksig_rust.o"), str(KSIG_RUST_A),
])
run_host(
    kmod_cflags + [f"-I{ROOT}/atrium-ksig/include", "-Wframe-larger-than=1024",
                   str(ROOT / "atrium-ksig/kmod/atrium_ksig_kmod.c"), "-o", str(ksig_build / "atrium_ksig_kmod.o")],
    cwd=KOBJ,
)
run_host([LLD, "-m", "aarch64elf", "--build-id=sha1", "--no-relax", "-warn-common", "-r",
          "-o", str(ksig_build / "atrium_ksig.kld"), str(ksig_build / "atrium_ksig_rust.o"), str(ksig_build / "atrium_ksig_kmod.o")])
run_host([LLD, "-m", "aarch64elf", "-Bshareable", "-znotext", "-znorelro", "--build-id=sha1", "--no-relax", "-warn-common",
          "-o", str(ksig_build / "atrium_ksig.ko"), str(ksig_build / "atrium_ksig.kld")])

# Build arm64 fresco.ko v1 and v2 (loads/unloads cleanly in Vaahana arm64 VM without extra PCI hardware)
kmod_stage = WORK / "kmods"
kmod_stage.mkdir(parents=True)
fresco_orig = (ROOT / "fresco-kmod/fresco.c").read_text()


def build_fresco_kmod(ver: int, out_ko: Path):
    bd = WORK / f"fresco_v{ver}"
    bd.mkdir(parents=True)
    src = fresco_orig + (
        f'\n#include <sys/sysctl.h>\n'
        f'static int fresco_gate_ver = {ver};\n'
        f'SYSCTL_NODE(_kern, OID_AUTO, fresco_gate, CTLFLAG_RD | CTLFLAG_MPSAFE, 0, "fresco_gate");\n'
        f'SYSCTL_INT(_kern_fresco_gate, OID_AUTO, version, CTLFLAG_RD, &fresco_gate_ver, 0, "version");\n'
    )
    (bd / "fresco.c").write_text(src)
    run_host(kmod_cflags + [f"-I{ROOT}/fresco-kmod", str(bd / "fresco.c"), "-o", str(bd / "fresco.o")], cwd=KOBJ)
    run_host([LLD, "-m", "aarch64elf", "--build-id=sha1", "--no-relax", "-warn-common", "-r",
              "-o", str(bd / "fresco.kld"), str(bd / "fresco.o")])
    run_host([LLD, "-m", "aarch64elf", "-Bshareable", "-znotext", "-znorelro", "--build-id=sha1", "--no-relax", "-warn-common",
              "-o", str(out_ko), str(bd / "fresco.kld")])


fresco_v1 = kmod_stage / "fresco_v1.ko"
fresco_v2 = kmod_stage / "fresco_v2.ko"
fresco_v2_unsigned = kmod_stage / "fresco_v2_unsigned.ko"
build_fresco_kmod(1, fresco_v1)
build_fresco_kmod(2, fresco_v2)
shutil.copy2(fresco_v2, fresco_v2_unsigned)

run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(fresco_v1),
    "--target-elf", str(fresco_v1),
    "--target-name", "fresco.ko",
    "--key", str(boot_priv),
    "--epoch", "1",
    "--kind", "kmod",
    "--output", str(kmod_stage / "fresco_v1.sig"),
])
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(fresco_v2),
    "--target-elf", str(fresco_v2),
    "--target-name", "fresco.ko",
    "--key", str(boot_priv),
    "--epoch", "2",
    "--kind", "kmod",
    "--output", str(kmod_stage / "fresco_v2.sig"),
])
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(fresco_v2),
    "--target-elf", str(fresco_v2),
    "--target-name", "fresco.ko",
    "--key", str(wrong_priv),
    "--epoch", "2",
    "--kind", "kmod",
    "--output", str(kmod_stage / "fresco_v2_wrongkey.sig"),
])
(kmod_stage / "fresco_v2_garbage.sig").write_bytes(os.urandom(320))

# Build jailed reload test service (atrium-reload-svc) and continuous client (reload-client)
tools_dir = WORK / "tools"
tools_dir.mkdir(parents=True)

reload_svc_c = tools_dir / "atrium_reload_svc.c"
reload_svc_c.write_text(r"""
#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static volatile sig_atomic_t g_stop = 0;

static void on_term(int sig) {
    (void)sig;
    g_stop = 1;
}

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    const char *ver = argv[1];
    if (strcmp(ver, "fail") == 0) {
        /* Exit immediately before reporting READY to trigger automatic supervisor rollback. */
        return 1;
    }

    const char *nfds_s = getenv("ATRIUM_LISTEN_FDS");
    if (!nfds_s || atoi(nfds_s) < 1) {
        fprintf(stderr, "missing ATRIUM_LISTEN_FDS\n");
        return 3;
    }
    int listen_fd = 3;

    const char *rfd_s = getenv("ATRIUM_READY_FD");
    if (rfd_s && *rfd_s) {
        int rfd = atoi(rfd_s);
        const char *msg = "READY\n";
        (void)write(rfd, msg, strlen(msg));
        close(rfd);
    }

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = on_term;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGTERM, &sa, NULL);
    sigaction(SIGINT, &sa, NULL);

    char reply[64];
    int rlen = snprintf(reply, sizeof(reply), "%s\n", ver);

    while (!g_stop) {
        struct pollfd pfd;
        pfd.fd = listen_fd;
        pfd.events = POLLIN;
        pfd.revents = 0;
        int rc = poll(&pfd, 1, 100);
        if (rc < 0) {
            if (errno == EINTR) continue;
            break;
        }
        if (rc == 0) continue;
        if (pfd.revents & POLLIN) {
            int cfd = accept(listen_fd, NULL, NULL);
            if (cfd >= 0) {
                (void)write(cfd, reply, (size_t)rlen);
                close(cfd);
            }
        }
    }
    return 0;
}
""")
reload_svc_bin = tools_dir / "atrium-reload-svc"
run_host([
    CLANG, "--target=aarch64-unknown-freebsd16.0",
    f"--sysroot={USER_SYSROOT}", "-fuse-ld=lld", "-O2", "-Wall", "-Werror",
    str(reload_svc_c), "-o", str(reload_svc_bin),
])

reload_client_c = tools_dir / "reload_client.c"
reload_client_c.write_text(r"""
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/time.h>
#include <sys/un.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc != 4) return 2;
    const char *sock_path = argv[1];
    const char *stop_file = argv[2];
    const char *phase_file = argv[3];

    unsigned long long total = 0, ok_cnt = 0, econnrefused = 0, conn_err = 0, read_err = 0;
    unsigned long long v1 = 0, v2 = 0, v3 = 0, post_rb_v2 = 0, other = 0;

    while (access(stop_file, F_OK) != 0) {
        int s = socket(AF_UNIX, SOCK_STREAM, 0);
        if (s < 0) {
            conn_err++;
            usleep(2000);
            continue;
        }
        struct timeval tv = { .tv_sec = 2, .tv_usec = 0 };
        setsockopt(s, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv));
        struct sockaddr_un addr;
        memset(&addr, 0, sizeof(addr));
        addr.sun_family = AF_UNIX;
        if (strlen(sock_path) >= sizeof(addr.sun_path)) {
            close(s);
            return 3;
        }
        strcpy(addr.sun_path, sock_path);
        total++;
        if (connect(s, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
            if (errno == ECONNREFUSED) econnrefused++;
            else conn_err++;
            close(s);
            usleep(2000);
            continue;
        }
        char buf[64];
        ssize_t n = read(s, buf, sizeof(buf) - 1);
        close(s);
        if (n <= 0) {
            read_err++;
            usleep(2000);
            continue;
        }
        buf[n] = '\0';
        ok_cnt++;

        char phase[32] = "";
        FILE *pf = fopen(phase_file, "r");
        if (pf) {
            if (fgets(phase, sizeof(phase), pf)) {
                size_t l = strlen(phase);
                while (l > 0 && (phase[l - 1] == '\n' || phase[l - 1] == '\r')) phase[--l] = '\0';
            }
            fclose(pf);
        }

        if (strncmp(buf, "v1", 2) == 0) v1++;
        else if (strncmp(buf, "v2", 2) == 0) {
            v2++;
            if (strcmp(phase, "after_rollback") == 0) post_rb_v2++;
        } else if (strncmp(buf, "v3", 2) == 0) v3++;
        else other++;

        usleep(2000);
    }

    printf("total=%llu ok=%llu econnrefused=%llu conn_err=%llu read_err=%llu v1=%llu v2=%llu v3=%llu post_rb_v2=%llu other=%llu\n",
           total, ok_cnt, econnrefused, conn_err, read_err, v1, v2, v3, post_rb_v2, other);
    return (econnrefused == 0 && conn_err == 0 && ok_cnt > 0) ? 0 : 1;
}
""")
reload_client_bin = tools_dir / "reload-client"
run_host([
    CLANG, "--target=aarch64-unknown-freebsd16.0",
    f"--sysroot={USER_SYSROOT}", "-fuse-ld=lld", "-O2", "-Wall", "-Werror",
    str(reload_client_c), "-o", str(reload_client_bin),
])

# Build curia-liveupd-probe (real curia::app_updates::probe_live_update_status consumer)
probe_dir = WORK / "curia_probe"
(probe_dir / "src").mkdir(parents=True)
shutil.copy2(ROOT / "curia/Cargo.lock", probe_dir / "Cargo.lock")
(probe_dir / "Cargo.toml").write_text(f"""[package]
name = "curia-liveupd-probe"
version = "0.1.0"
edition = "2021"

[dependencies]
curia = {{ path = "{ROOT}/curia" }}
""")
(probe_dir / "src/main.rs").write_text("""use curia::app_updates::{is_boot_key_verified, probe_live_update_status, LiveUpdateState};

fn main() {
    match probe_live_update_status() {
        LiveUpdateState::Ready(st) => {
            let verified = is_boot_key_verified(&st);
            println!(
                "READY klp_enabled={} verifier_registered={} require_sig={} klp_active={} active_count={} min_epoch={} hotswapped_kmods={} reloaded_services={} boot_key_verified={}",
                st.klp_enabled,
                st.verifier_registered,
                st.require_sig,
                st.klp_active,
                st.active_count,
                st.min_epoch,
                st.hotswapped_kmods.len(),
                st.reloaded_services.len(),
                verified,
            );
        }
        LiveUpdateState::Degraded(why) => {
            eprintln!("DEGRADED: {why}");
            std::process::exit(2);
        }
        LiveUpdateState::Unavailable => {
            eprintln!("UNAVAILABLE");
            std::process::exit(3);
        }
    }
}
""")
run_host(["cargo", "build", "--offline", "--release", "--target", "aarch64-unknown-freebsd"], cwd=probe_dir)
curia_probe_bin = probe_dir / "target/aarch64-unknown-freebsd/release/curia-liveupd-probe"

# Build curia lib unittest binary for aarch64-unknown-freebsd and locate executable path
test_build = run_host([
    "cargo", "test", "--offline", "--no-run", "--lib", "--target", "aarch64-unknown-freebsd", "--release", "--message-format=json",
], cwd=ROOT / "curia")
curia_test_bin = None
for ln in test_build.stdout.splitlines():
    try:
        msg = json.loads(ln)
    except Exception:
        continue
    if msg.get("reason") == "compiler-artifact" and msg.get("target", {}).get("name") == "curia" and msg.get("executable"):
        curia_test_bin = Path(msg["executable"])
assert curia_test_bin is not None and curia_test_bin.is_file(), "failed to locate cross-built curia test binary"

add_row("host_fixtures", 0, "atrium_ksig.ko, fresco.ko v1/v2 (+kmod sigs), atrium-reload-svc, reload-client, curia-liveupd-probe, curia-tests built")

# ---------------------------------------------------------------------------
# 2. Pack STAGE_TAR
# ---------------------------------------------------------------------------
stage_files = [
    ("kernel", KERNEL_BIN, False),
    ("nullfs.ko", NULLFS_KO, False),
    ("atrium_ksig.ko", ksig_build / "atrium_ksig.ko", False),
    ("klpctl", Path(KLPCTL), True),
    ("atrium-liveupd", Path(LIVEUPD), True),
    ("atrium-portcullisd-bootstrap", Path(BOOTSTRAP), True),
    ("atrium-jaild", Path(JAILD), True),
    ("curia", Path(CURIA), True),
    ("curia-liveupd-probe", curia_probe_bin, True),
    ("curia-lib-tests", curia_test_bin, True),
    ("atrium-reload-svc", reload_svc_bin, True),
    ("reload-client", reload_client_bin, True),
    ("jaild.policy.toml", ROOT / "etc/jaild.policy.toml", False),
    ("boot_pub.pem", boot_pub, False),
    ("boot_keys_tunable.txt", WORK / "boot_keys_tunable.txt", False),
]
for p in sorted(kmod_stage.iterdir()):
    stage_files.append((p.name, p, False))

tmp_stage = WORK / "tar_stage"
tmp_stage.mkdir(parents=True)
with tarfile.open(STAGE_TAR, "w") as tf:
    for arcname, src_path, do_strip in stage_files:
        dst = tmp_stage / arcname
        shutil.copy2(src_path, dst)
        if do_strip:
            subprocess.run([LLVM_STRIP, "--strip-debug", str(dst)], check=True)
        tf.add(dst, arcname=arcname)
sz = STAGE_TAR.stat().st_size
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)


# ---------------------------------------------------------------------------
# 3. Boot disposable cloned Vaahana arm64 HVF VM & run guest gate
# ---------------------------------------------------------------------------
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


def send_cmd(proc, reader, cmd, marker, timeout_s=180):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i + 16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")


lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
poweroff_rc = -1
try:
    subprocess.run(["cp", "-c", BASE_RAW, str(RUN_RAW)], check=True)
    vmm_cmd = [VAAHANA, "run", "--kernel", UEFI, "--mem", "2G", "--smp", "4", "--disk", str(RUN_RAW), "--disk", str(STAGE_TAR)]
    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        prep_cmd = (
            "mkdir -p /var/tmp/w2 /boot/kernel.klp /boot/modules /usr/local/bin /etc/atrium /var/run/atrium && "
            "tar xf /dev/vtbd1 -C /var/tmp/w2 && "
            "cp /var/tmp/w2/kernel /var/tmp/w2/nullfs.ko /var/tmp/w2/atrium_ksig.ko /boot/kernel.klp/ && "
            "chmod 555 /boot/kernel.klp/kernel /boot/kernel.klp/nullfs.ko /boot/kernel.klp/atrium_ksig.ko && "
            "install -m 0755 /var/tmp/w2/klpctl /sbin/klpctl && "
            "install -m 0755 /var/tmp/w2/atrium-liveupd /usr/local/bin/atrium-liveupd && "
            "install -m 0755 /var/tmp/w2/atrium-portcullisd-bootstrap /usr/local/bin/atrium-portcullisd-bootstrap && "
            "install -m 0755 /var/tmp/w2/atrium-jaild /usr/local/bin/atrium-jaild && "
            "install -m 0755 /var/tmp/w2/atrium-reload-svc /usr/local/bin/atrium-reload-svc && "
            "install -m 0755 /var/tmp/w2/reload-client /usr/local/bin/reload-client && "
            "install -m 0755 /var/tmp/w2/curia /usr/local/bin/curia && "
            "install -m 0755 /var/tmp/w2/curia-liveupd-probe /usr/local/bin/curia-liveupd-probe && "
            "chmod 0755 /var/tmp/w2/curia-lib-tests && "
            "install -m 0644 /var/tmp/w2/jaild.policy.toml /etc/atrium/jaild.policy.toml && "
            "install -m 0644 /var/tmp/w2/boot_pub.pem /etc/atrium/boot-keys.pem && "
            "install -m 0555 /var/tmp/w2/fresco_v1.ko /boot/modules/fresco.ko && "
            "KVAL=$(cat /var/tmp/w2/boot_keys_tunable.txt) && "
            "printf 'module_path=\"/boot/kernel.klp;/boot/kernel;/boot/modules\"\\natrium_ksig_load=\"YES\"\\nkern.klp.boot_keys=\"%s\"\\n' \"$KVAL\" > /boot/loader.conf && "
            "nextboot -k kernel.klp && echo STAGE_OK"
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 120)
        if not re.search(r"^STAGE_OK\r?$", prep_out, re.M):
            raise RuntimeError(f"staging failed:\n{prep_out}")

        p_reb = reader.pos()
        proc.stdin.write(b"shutdown -r now\r")
        proc.stdin.flush()
        _, p2 = reader.wait_for(rb"login:", 240, start_pos=p_reb)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p2)

        guest_script = r"""#!/bin/sh
set -u
D=/var/tmp/w2
RES=$D/guest_results.tsv
rm -f "$RES"
rec() { printf '%s|%s|%s\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\n' "$1" "$2" "$3"; }

# 1. Boot verification
UMACH=$(uname -m)
KIDENT=$(uname -i)
KFILE=$(sysctl -n kern.bootfile)
EN=$(sysctl -n kern.klp.enabled 2>/dev/null || echo ERR)
RS=$(sysctl -n kern.klp.require_sig 2>/dev/null || echo ERR)
VR=$(sysctl -n kern.klp.verifier_registered 2>/dev/null || echo ERR)
KS=$(sysctl -n kern.atrium_ksig.registered 2>/dev/null || echo ERR)
if [ "$UMACH" = "arm64" ] && [ "$KIDENT" = "ATRIUM-NODEBUG" ] && echo "$KFILE" | grep -q "kernel.klp" && \
   [ "$EN" = "1" ] && [ "$RS" = "1" ] && [ "$VR" = "1" ] && [ "$KS" = "1" ]; then
    rec "boot_klp_kernel" 0 "uname -m=$UMACH uname -i=$KIDENT bootfile=$KFILE klp=1 require_sig=1 verifier=1"
else
    rec "boot_klp_kernel" 1 "m=$UMACH i=$KIDENT bf=$KFILE en=$EN rs=$RS vr=$VR ks=$KS"
fi

# 2. Zero-drop jailed service reload via real atrium-jaild + atrium-portcullisd-bootstrap + atrium-liveupd
kldstat -q -n nullfs || kldload /boot/kernel.klp/nullfs.ko
(pw groupshow _reloadtest >/dev/null 2>&1 || pw groupadd _reloadtest -g 1098)
(pw usershow _reloadtest >/dev/null 2>&1 || pw useradd _reloadtest -u 1098 -g _reloadtest -d /nonexistent -s /usr/sbin/nologin)
mkdir -p /var/lib/atrium/jails/atrium-smoke-reload /atrium/sockets/portcullis /var/run/atrium "$D/services.d"
chmod 0755 /var/lib/atrium /var/lib/atrium/jails /var/lib/atrium/jails/atrium-smoke-reload /atrium /atrium/sockets /atrium/sockets/portcullis /var/run/atrium

write_manifest() {
    ver_arg=$1
    cat > "$D/services.d/10-atrium-smoke-reload.toml.tmp" <<EOF
enabled       = true
name          = "atrium-smoke-reload"
path          = "/var/lib/atrium/jails/atrium-smoke-reload"
children_max  = 0
devfs_ruleset = 0

[[mounts]]
source = "/libexec"
dest   = "libexec"
kind   = "ro_nullfs"
[[mounts]]
source = "/lib"
dest   = "lib"
kind   = "ro_nullfs"
[[mounts]]
source = "/usr/lib"
dest   = "usr/lib"
kind   = "ro_nullfs"
[[mounts]]
source = "/usr/local/bin"
dest   = "usr/local/bin"
kind   = "ro_nullfs"
[[mounts]]
source = "/atrium/sockets/portcullis"
dest   = "atrium/sockets/portcullis"
kind   = "rw_nullfs"

[[sockets]]
path  = "/atrium/sockets/portcullis/reload-test.sock"
owner = 1098
group = 1098
mode  = "0660"

[ready]
notify       = true
timeout_secs = 5

[exec]
path = "/usr/local/bin/atrium-reload-svc"
argv = ["atrium-reload-svc", "$ver_arg"]
uid  = 1098
gid  = 1098

[supervision]
restart                       = "on_failure"
restart_after_secs            = 1
failure_budget_secs           = 25
min_lifetime_for_success_secs = 1
EOF
    mv "$D/services.d/10-atrium-smoke-reload.toml.tmp" "$D/services.d/10-atrium-smoke-reload.toml"
}

write_manifest "v1"

daemon -f -P "$D/jaild.pid" -o "$D/jaild.log" /usr/local/bin/atrium-jaild serve \
    --policy /etc/atrium/jaild.policy.toml \
    --socket /var/run/atrium/jaild.sock \
    --state /var/run/atrium/jaild.state.toml
i=0; while [ $i -lt 50 ] && [ ! -S /var/run/atrium/jaild.sock ]; do sleep 0.1; i=$((i + 1)); done

daemon -f -P "$D/bootstrap.pid" -o "$D/bootstrap.log" /usr/local/bin/atrium-portcullisd-bootstrap \
    --socket /var/run/atrium/jaild.sock \
    --volumes-socket "" \
    --services-dir "$D/services.d" \
    --admin-socket /var/run/atrium/portcullisd-supervisor.sock
i=0
while [ $i -lt 80 ] && { [ ! -S /var/run/atrium/portcullisd-supervisor.sock ] || [ ! -S /atrium/sockets/portcullis/reload-test.sock ]; }; do
    sleep 0.1; i=$((i + 1))
done

rm -f "$D/client_stop" "$D/client_phase" "$D/client.log"
printf 'v1\n' > "$D/client_phase"
/usr/local/bin/reload-client /atrium/sockets/portcullis/reload-test.sock "$D/client_stop" "$D/client_phase" > "$D/client.log" 2>&1 &
CPID=$!

sleep 1
JAIL_OK=$(jls -j atrium-smoke-reload name 2>/dev/null || echo "")
if [ -S /var/run/atrium/portcullisd-supervisor.sock ] && [ -S /atrium/sockets/portcullis/reload-test.sock ] && [ "$JAIL_OK" = "atrium-smoke-reload" ]; then
    rec "jaild_and_bootstrap_start" 0 "jaild + bootstrap running, atrium-smoke-reload jailed with supervisor-bound socket"
else
    rec "jaild_and_bootstrap_start" 1 "sup=$(ls -l /var/run/atrium/portcullisd-supervisor.sock 2>&1) sock=$(ls -l /atrium/sockets/portcullis/reload-test.sock 2>&1) jls=$JAIL_OK"
fi

# Zero-drop v1 -> v2 reload
write_manifest "v2"
REL_V2_OUT=$(/usr/local/bin/atrium-liveupd reload-service atrium-smoke-reload --timeout-ms 5000 2>&1)
REL_V2_RC=$?
sleep 1
if [ $REL_V2_RC -eq 0 ] && echo "$REL_V2_OUT" | grep -q "zero-drop"; then
    rec "service_reload_v1_to_v2" 0 "$REL_V2_OUT"
else
    rec "service_reload_v1_to_v2" 1 "rc=$REL_V2_RC out=$REL_V2_OUT"
fi

# Broken v3 automatic rollback to v2
write_manifest "fail"
REL_V3_OUT=$(/usr/local/bin/atrium-liveupd reload-service atrium-smoke-reload --timeout-ms 2000 2>&1)
REL_V3_RC=$?
printf 'after_rollback\n' > "$D/client_phase"
sleep 1

touch "$D/client_stop"
wait $CPID
CLI_RC=$?
CLI_LINE=$(cat "$D/client.log" | tr '\n' ' ')
ECONN_VAL=$(echo "$CLI_LINE" | sed -n 's/.*econnrefused=\([0-9]*\).*/\1/p')
V1_VAL=$(echo "$CLI_LINE" | sed -n 's/.*v1=\([0-9]*\).*/\1/p')
V2_VAL=$(echo "$CLI_LINE" | sed -n 's/.*v2=\([0-9]*\).*/\1/p')
V3_VAL=$(echo "$CLI_LINE" | sed -n 's/.*v3=\([0-9]*\).*/\1/p')
POST_RB_V2=$(echo "$CLI_LINE" | sed -n 's/.*post_rb_v2=\([0-9]*\).*/\1/p')

if [ $REL_V3_RC -ne 0 ] && echo "$REL_V3_OUT" | grep -qi "rolled back" && \
   [ $CLI_RC -eq 0 ] && [ "$ECONN_VAL" = "0" ] && \
   [ "${V1_VAL:-0}" -gt 0 ] && [ "${V2_VAL:-0}" -gt 0 ] && [ "${V3_VAL:-999}" = "0" ] && [ "${POST_RB_V2:-0}" -gt 0 ]; then
    rec "service_reload_v3_rollback" 0 "v3 rolled back to v2 cleanly; client: $CLI_LINE"
else
    rec "service_reload_v3_rollback" 1 "rel_v3_rc=$REL_V3_RC out=$REL_V3_OUT cli_rc=$CLI_RC client=$CLI_LINE"
fi

# Stop bootstrap + jaild cleanly after reload test
[ -f "$D/bootstrap.pid" ] && kill "$(cat "$D/bootstrap.pid")" 2>/dev/null || true
sleep 0.5
[ -f "$D/jaild.pid" ] && kill "$(cat "$D/jaild.pid")" 2>/dev/null || true

# 3. Live signed kmod hot-swap (fresco.ko v1 -> v2)
kldstat -q -n fresco && kldunload fresco || true
KL_OUT=$(kldload /boot/modules/fresco.ko 2>&1)
KL_RC=$?
FV1=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
if [ $KL_RC -eq 0 ] && kldstat -q -n fresco && [ "$FV1" = "1" ]; then
    rec "kmod_baseline_load" 0 "fresco.ko v1 loaded (kern.fresco_gate.version=$FV1)"
else
    rec "kmod_baseline_load" 1 "rc=$KL_RC fv1=$FV1 out=$KL_OUT"
fi

# Negative 1: unsigned .ko (missing .sig) refused before unload
NEG1_OUT=$(/usr/local/bin/atrium-liveupd swap-kmod fresco "$D/fresco_v2_unsigned.ko" "$D/missing.sig" --boot-key /etc/atrium/boot-keys.pem 2>&1)
NEG1_RC=$?
FV_N1=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
if [ $NEG1_RC -ne 0 ] && kldstat -q -n fresco && [ "$FV_N1" = "1" ]; then
    rec "kmod_neg_unsigned_missing_sig" 0 "refused before unload (version=$FV_N1): $NEG1_OUT"
else
    rec "kmod_neg_unsigned_missing_sig" 1 "rc=$NEG1_RC fv=$FV_N1 out=$NEG1_OUT"
fi

# Negative 2: unsigned .ko with garbage .sig refused before unload
NEG2_OUT=$(/usr/local/bin/atrium-liveupd swap-kmod fresco "$D/fresco_v2_unsigned.ko" "$D/fresco_v2_garbage.sig" --boot-key /etc/atrium/boot-keys.pem 2>&1)
NEG2_RC=$?
FV_N2=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
if [ $NEG2_RC -ne 0 ] && kldstat -q -n fresco && [ "$FV_N2" = "1" ]; then
    rec "kmod_neg_unsigned_bad_sig" 0 "refused before unload (version=$FV_N2): $NEG2_OUT"
else
    rec "kmod_neg_unsigned_bad_sig" 1 "rc=$NEG2_RC fv=$FV_N2 out=$NEG2_OUT"
fi

# Negative 3: wrong-key signed .ko refused before unload
NEG3_OUT=$(/usr/local/bin/atrium-liveupd swap-kmod fresco "$D/fresco_v2.ko" "$D/fresco_v2_wrongkey.sig" --boot-key /etc/atrium/boot-keys.pem 2>&1)
NEG3_RC=$?
FV_N3=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
if [ $NEG3_RC -ne 0 ] && kldstat -q -n fresco && [ "$FV_N3" = "1" ]; then
    rec "kmod_neg_wrong_key" 0 "refused before unload (version=$FV_N3): $NEG3_OUT"
else
    rec "kmod_neg_wrong_key" 1 "rc=$NEG3_RC fv=$FV_N3 out=$NEG3_OUT"
fi

# Positive: swap v1 -> signed v2
SWAP_OUT=$(/usr/local/bin/atrium-liveupd swap-kmod fresco "$D/fresco_v2.ko" "$D/fresco_v2.sig" --boot-key /etc/atrium/boot-keys.pem 2>&1)
SWAP_RC=$?
FV2=$(sysctl -n kern.fresco_gate.version 2>/dev/null || echo ERR)
if [ $SWAP_RC -eq 0 ] && kldstat -q -n fresco && [ "$FV2" = "2" ]; then
    rec "kmod_swap_v1_to_v2" 0 "hot-swapped fresco v1->v2 (kern.fresco_gate.version=$FV2): $SWAP_OUT"
else
    rec "kmod_swap_v1_to_v2" 1 "rc=$SWAP_RC fv2=$FV2 out=$SWAP_OUT"
fi

# 4. Orchestrator + Curia status integration
ST_JSON=$(/usr/local/bin/atrium-liveupd status --json 2>&1)
ST_RC=$?
M_DIR=$(stat -f '%OLp' /var/db/atrium/liveupd 2>/dev/null || echo ERR)
M_STAT=$(stat -f '%OLp' /var/db/atrium/liveupd/status.json 2>/dev/null || echo ERR)
M_PRIV=$(stat -f '%OLp' /var/db/atrium/liveupd/private 2>/dev/null || echo ERR)
M_STATE=$(stat -f '%OLp' /var/db/atrium/liveupd/private/state.json 2>/dev/null || echo ERR)
if [ $ST_RC -eq 0 ] && [ "$M_DIR" = "755" ] && [ "$M_STAT" = "644" ] && [ "$M_PRIV" = "700" ] && [ "$M_STATE" = "600" ] && \
   echo "$ST_JSON" | grep -q '"atrium-smoke-reload"' && echo "$ST_JSON" | grep -q '"fresco"'; then
    rec "liveupd_status_and_perms" 0 "dir=$M_DIR status.json=$M_STAT private=$M_PRIV state.json=$M_STATE; $ST_JSON"
else
    rec "liveupd_status_and_perms" 1 "rc=$ST_RC dir=$M_DIR stat=$M_STAT priv=$M_PRIV state=$M_STATE json=$ST_JSON"
fi

mkdir -p /atrium/sockets/liveupd
chmod 0755 /atrium/sockets/liveupd
daemon -f -P "$D/liveupd.pid" -o "$D/liveupd.log" /usr/local/bin/atrium-liveupd serve \
    --socket /atrium/sockets/liveupd/liveupd.sock \
    --snapshot /var/db/atrium/liveupd/status.json
i=0; while [ $i -lt 50 ] && [ ! -S /atrium/sockets/liveupd/liveupd.sock ]; do sleep 0.1; i=$((i + 1)); done

PROBE_OUT=$(/usr/local/bin/curia-liveupd-probe 2>&1)
PROBE_RC=$?
if [ $PROBE_RC -eq 0 ] && echo "$PROBE_OUT" | grep -q "READY " && \
   echo "$PROBE_OUT" | grep -q "hotswapped_kmods=1" && \
   echo "$PROBE_OUT" | grep -q "reloaded_services=1" && \
   echo "$PROBE_OUT" | grep -q "boot_key_verified=true"; then
    rec "curia_live_status_probe" 0 "$PROBE_OUT"
else
    rec "curia_live_status_probe" 1 "rc=$PROBE_RC out=$PROBE_OUT"
fi
[ -f "$D/liveupd.pid" ] && kill "$(cat "$D/liveupd.pid")" 2>/dev/null || true

CTEST_OUT=$("$D/curia-lib-tests" --test-threads=1 app_updates::tests 2>&1)
CTEST_RC=$?
CTEST_SUM=$(echo "$CTEST_OUT" | grep "test result:" | tail -n 1)
if [ $CTEST_RC -eq 0 ] && echo "$CTEST_SUM" | grep -q "0 failed"; then
    rec "curia_unit_tests_in_vm" 0 "$CTEST_SUM"
else
    rec "curia_unit_tests_in_vm" 1 "rc=$CTEST_RC out=$CTEST_OUT"
fi

/usr/local/bin/atrium-liveupd status --json > "$D/final_liveupd_status.json" 2>&1
cat /var/db/atrium/liveupd/status.json > "$D/snapshot_status.json" 2>&1
"""
        b64 = base64.b64encode(guest_script.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64}' | b64decode -r > /var/tmp/w2/run_gate.sh && chmod 755 /var/tmp/w2/run_gate.sh", "WRSCR", 60)
        guest_out = send_cmd(proc, reader, "sh /var/tmp/w2/run_gate.sh; echo GUEST_DONE=$?", "GRUN", 240)
        (EVIDENCE_DIR / "guest-run.log").write_text(guest_out)

        dump_out = send_cmd(proc, reader, "echo '---RESULTS_BEGIN---'; cat /var/tmp/w2/guest_results.tsv; echo '---RESULTS_END---'; echo '---FINAL_JSON---'; cat /var/tmp/w2/final_liveupd_status.json; echo '---BOOTSTRAP_LOG---'; tail -n 40 /var/tmp/w2/bootstrap.log; echo '---JAILD_LOG---'; tail -n 40 /var/tmp/w2/jaild.log", "GDUMP", 60)
        (EVIDENCE_DIR / "guest-summary.txt").write_text(dump_out)
        in_res = False
        for ln in dump_out.splitlines():
            s = ln.rstrip("\r")
            if s == "---RESULTS_BEGIN---":
                in_res = True
                continue
            if s == "---RESULTS_END---":
                in_res = False
                continue
            if in_res and "|" in s:
                parts = s.split("|", 2)
                if len(parts) == 3:
                    add_row(parts[0], int(parts[1]), parts[2])

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    subprocess.run(
        ["python3", str(ROOT / "scripts/disposable-vm-cleanup.py"), str(VM_DIR), RUN_RAW.name],
        check=False,
    )
    if STAGE_TAR.exists():
        STAGE_TAR.unlink()
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = 0 if (not RUN_RAW.exists() and not STAGE_TAR.exists()) else 1
add_row("psci_poweroff", poweroff_rc, "PSCI SYSTEM_OFF clean poweroff")
add_row("disposable_cleanup", cleanup_ok, "disposable-vm-cleanup.py removed RUN_RAW and stage tar cleaned")

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
PY
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "bootless-userspace-kmod gate runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
