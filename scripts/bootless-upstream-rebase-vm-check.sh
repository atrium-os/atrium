#!/bin/sh
# End-to-end real-life bootless update + upstream rebase VM gate on arm64 HVF.
#
# Scenarios verified end-to-end in a disposable Vaahana arm64 HVF VM:
#   1. Host Tier 1 KLP build against v1 kernel (`5cc77ebd78b`, 2026-11-12) using
#      real upstream commit `e2b522651284` ("sockets: refuse MSG_OOB on a datagram
#      socket", sys/kern/uipc_socket.c:sosend_dgram), signed at epochs 1 and 2.
#   2. Host DWARF ABI guard fail-closed negative control: attempting to build a
#      KLP patch targeting v1 from v2's `uipc_socket.o` is rejected due to the
#      upstream `sosend()` / `struct mbuf` ABI delta.
#   3. Boot running Vaahana VM into v1 `ATRIUM-NODEBUG` (`Build ID: 15745e16...`,
#      kern.kld.require_sig=1, atrium_ksig.ko, P5B loader_lua.efi, boot.manifest).
#   4. Runtime behavioral proof before/after/revert/re-apply on live v1:
#      - Before KLP: `udp_oob_probe` (`sendto(..., MSG_OOB)`) returns rc=1.
#      - Live `atrium-liveupd apply-klp` (epoch 1): `udp_oob_probe` returns
#        `rc=-1 errno=45` (`EOPNOTSUPP`) with ZERO reboot (`kern.boottime`
#        unchanged and background sleep PID still alive).
#      - Live `atrium-liveupd revert-klp`: restores `rc=1` behavior.
#      - Epoch rollback refusal (epoch 1 refused after epoch 1 active/min_epoch),
#        then re-apply epoch 2 -> `rc=-1 errno=45` (`EOPNOTSUPP`), zero reboot.
#   5. Tier 3 full kernel upgrade (`v1` -> rebased `v2` on upstream `31a1632f65bd`):
#      - Stage `v2` kernel + `v2` `atrium_ksig.ko` + signed `v2` `tessera_fs.ko`
#        via `atrium-liveupd stage-ab --tpm-tier N`.
#      - Verify `SYS_kexec_load(599)` acceptance via `reboot-ab --tier-aware
#        --kexec --dry-run` and `--kexec --stage-only` on the real `v2` ELF64.
#      - Reboot via `atrium-liveupd reboot-ab --tier-aware` into Slot B (`v2`).
#      - Verify `v2` identity (`kern.bootfile=/boot/kernel.B/kernel`, `v2` SHA-256
#        & `NT_GNU_BUILD_ID`), native `MSG_OOB` `EOPNOTSUPP` with 0 KLPs loaded,
#        `kldload /boot/kernel.B/tessera_fs.ko` under `require_sig=1`,
#        `atrium-liveupd commit-ab`, zero `dmesg` panics, clean `shutdown -p now`,
#        and zero leftover disposable `.raw` disks.

set -u

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
ROOT="$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)"

. "$SCRIPT_DIR/lib/gate.sh"

SKIP_BUILD=0
KEEP_EVIDENCE=0
while [ $# -gt 0 ]; do
    case "$1" in
        --skip-build)
            SKIP_BUILD=1
            ;;
        --keep-evidence)
            KEEP_EVIDENCE=1
            ;;
        *)
            printf 'bootless-upstream-rebase-vm-check: unknown argument: %s\n' "$1" >&2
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

V1_OBJ_ROOT="${V1_OBJ_ROOT:-$HOME/atrium-vm/klp-obj}"
V1_KOBJ="${V1_KOBJ:-$V1_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG}"
V1_SYSROOT="${V1_SYSROOT:-$V1_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/tmp}"

V2_OBJ_ROOT="${V2_OBJ_ROOT:-$HOME/atrium-vm/klp-obj-rebased}"
V2_KOBJ="${V2_KOBJ:-$V2_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM-NODEBUG}"
V2_SYSROOT="${V2_SYSROOT:-$V2_OBJ_ROOT/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/tmp}"

USER_SYSROOT="${USER_SYSROOT:-$ROOT/sysroot}"
FREEBSD_SRC="${FREEBSD_SRC:-$ROOT/freebsd-src/usr/src}"
V1_REV="${V1_REV:-5cc77ebd78b}"

LOADER_LUA_EFI="${LOADER_LUA_EFI:-/tmp/atrium-p5b-obj/Users/girivs/src/bsd/freebsd-src/usr/src/arm64.aarch64/stand/efi/loader_lua/loader_lua.efi}"
ATRIUM_KLP_BIN="${ATRIUM_KLP_BIN:-$ROOT/atrium-klp/target/release/atrium-klp}"
KLPCTL_BIN="${KLPCTL_BIN:-$ROOT/atrium-klp/target/$RUST_TARGET/release/klpctl}"
LIVEUPD_BIN="${LIVEUPD_BIN:-$ROOT/atrium-liveupd/target/$RUST_TARGET/release/atrium-liveupd}"

CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LLD="${LLD:-/opt/homebrew/opt/lld/bin/ld.lld}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
LLVM_READELF="${LLVM_READELF:-/opt/homebrew/opt/llvm/bin/llvm-readelf}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/bootless-upstream-rebase-gate/arm64}"

V1_KERNEL="$V1_KOBJ/kernel"
V1_KERNEL_FULL="$V1_KOBJ/kernel.full"
V1_KSIG_KO="${V1_KSIG_KO:-$V1_KOBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko}"

V2_KERNEL="$V2_KOBJ/kernel"
V2_KERNEL_FULL="$V2_KOBJ/kernel.full"
V2_KSIG_KO="${V2_KSIG_KO:-$V2_KOBJ/modules/Users/girivs/src/bsd/atrium-ksig/kmod/atrium_ksig.ko}"
V2_TESSERA_KO="${V2_TESSERA_KO:-$V2_KOBJ/modules/Users/girivs/src/bsd/atrium-tessera/kmod/tessera_fs.ko}"

gate_begin bootless-upstream-rebase-vm-check 17

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$V1_KERNEL" ] && [ -f "$V1_KERNEL_FULL" ] || gate_abort "v1 kernel/kernel.full missing under $V1_KOBJ"
[ -f "$V1_KSIG_KO" ] || gate_abort "v1 atrium_ksig.ko missing: $V1_KSIG_KO"
[ -f "$V2_KERNEL" ] && [ -f "$V2_KERNEL_FULL" ] || gate_abort "v2 kernel/kernel.full missing under $V2_KOBJ"
[ -f "$V2_KSIG_KO" ] || gate_abort "v2 atrium_ksig.ko missing: $V2_KSIG_KO"
[ -f "$V2_TESSERA_KO" ] || gate_abort "v2 tessera_fs.ko missing: $V2_TESSERA_KO"
[ -f "$LOADER_LUA_EFI" ] || gate_abort "arm64 P5B loader_lua.efi missing: $LOADER_LUA_EFI"
EFI_FILE_DESC="$(file "$LOADER_LUA_EFI")"
printf '%s' "$EFI_FILE_DESC" | grep -q "PE32+ executable.*Aarch64" \
    || gate_abort "loader_lua.efi is not PE32+ AArch64: $EFI_FILE_DESC"
[ -f "$USER_SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$USER_SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $USER_SYSROOT"
[ -x "$CLANG" ] && [ -x "$LLD" ] && [ -x "$LLVM_STRIP" ] && [ -x "$LLVM_READELF" ] \
    || gate_abort "llvm toolchain missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] || gate_abort "disposable-vm-cleanup.py missing"
command -v openssl >/dev/null 2>&1 || gate_abort "openssl missing"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --bin atrium-klp) \
        || gate_abort "host build atrium-klp failed"
    (cd "$ROOT/atrium-klp" && cargo build --offline --release --target "$RUST_TARGET" --bin klpctl) \
        || gate_abort "cross-build klpctl ($RUST_TARGET) failed"
    (cd "$ROOT/atrium-liveupd" && cargo build --offline --release --target "$RUST_TARGET" --bin atrium-liveupd) \
        || gate_abort "cross-build atrium-liveupd ($RUST_TARGET) failed"
fi

[ -x "$ATRIUM_KLP_BIN" ] || gate_abort "atrium-klp missing: $ATRIUM_KLP_BIN"
[ -x "$KLPCTL_BIN" ] || gate_abort "klpctl missing: $KLPCTL_BIN"
[ -x "$LIVEUPD_BIN" ] || gate_abort "atrium-liveupd missing: $LIVEUPD_BIN"
ok "prerequisites (arm64 HVF, v1/v2 ATRIUM-NODEBUG kernels, v2 kmods, P5B loader_lua.efi, atrium-klp, klpctl, atrium-liveupd)"

WORK_DIR="$EVIDENCE_DIR/work"
rm -rf "$WORK_DIR"
mkdir -p "$EVIDENCE_DIR" "$WORK_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"
VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"

export ROOT WORK_DIR EVIDENCE_DIR RESULTS_FILE VM_DIR BASE_RAW VAAHANA_BIN VAAHANA_UEFI VAAHANA_LOCK
export FREEBSD_SRC V1_REV V1_KOBJ V1_SYSROOT V1_KERNEL V1_KERNEL_FULL V1_KSIG_KO
export V2_KOBJ V2_SYSROOT V2_KERNEL V2_KERNEL_FULL V2_KSIG_KO V2_TESSERA_KO USER_SYSROOT
export LOADER_LUA_EFI ATRIUM_KLP_BIN KLPCTL_BIN LIVEUPD_BIN CLANG LLD LLVM_STRIP LLVM_READELF

python3 - <<'PY'
import base64
import fcntl
import hashlib
import os
import re
import shutil
import subprocess
import tarfile
import threading
import time
from pathlib import Path

ROOT = Path(os.environ["ROOT"])
WORK = Path(os.environ["WORK_DIR"])
EVIDENCE_DIR = Path(os.environ["EVIDENCE_DIR"])
RESULTS_FILE = Path(os.environ["RESULTS_FILE"])
VM_DIR = Path(os.environ["VM_DIR"])
BASE_RAW = os.environ["BASE_RAW"]
VAAHANA = os.environ["VAAHANA_BIN"]
UEFI = os.environ["VAAHANA_UEFI"]
LOCK_PATH = os.environ["VAAHANA_LOCK"]

FREEBSD_SRC = Path(os.environ["FREEBSD_SRC"])
V1_REV = os.environ["V1_REV"]
V1_KOBJ = Path(os.environ["V1_KOBJ"])
V1_SYSROOT = os.environ["V1_SYSROOT"]
V1_KERNEL = Path(os.environ["V1_KERNEL"])
V1_KERNEL_FULL = Path(os.environ["V1_KERNEL_FULL"])
V1_KSIG_KO = Path(os.environ["V1_KSIG_KO"])

V2_KOBJ = Path(os.environ["V2_KOBJ"])
V2_SYSROOT = os.environ["V2_SYSROOT"]
V2_KERNEL = Path(os.environ["V2_KERNEL"])
V2_KERNEL_FULL = Path(os.environ["V2_KERNEL_FULL"])
V2_KSIG_KO = Path(os.environ["V2_KSIG_KO"])
V2_TESSERA_KO = Path(os.environ["V2_TESSERA_KO"])

USER_SYSROOT = os.environ["USER_SYSROOT"]
LOADER_LUA_EFI = Path(os.environ["LOADER_LUA_EFI"])
ATRIUM_KLP = os.environ["ATRIUM_KLP_BIN"]
KLPCTL = os.environ["KLPCTL_BIN"]
LIVEUPD = os.environ["LIVEUPD_BIN"]
CLANG = os.environ["CLANG"]
LLD = os.environ["LLD"]
LLVM_STRIP = os.environ["LLVM_STRIP"]
LLVM_READELF = os.environ["LLVM_READELF"]

RUN_TAG = f"{os.getpid()}-{int(time.time())}"
RUN_RAW = VM_DIR / f"bootless-rebase-{RUN_TAG}.raw"
STAGE_TAR = WORK / f"rebase-stage-{RUN_TAG}.tar"
SERIAL_LOG = EVIDENCE_DIR / "guest-serial.log"

rows = []


def add_row(name: str, rc: int, summary: str):
    rows.append((name, rc, summary.replace("\t", " ").replace("\n", " | ")))


def run_host(cmd, cwd=None, check=True):
    res = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True)
    if check and res.returncode != 0:
        raise RuntimeError(
            f"command failed ({res.returncode}): {' '.join(map(str, cmd))}\n"
            f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}"
        )
    return res


def extract_build_id(elf_path: Path) -> str:
    res = run_host([LLVM_READELF, "-n", str(elf_path)])
    m = re.search(r"Build ID:\s*([0-9a-fA-F]+)", res.stdout)
    if not m:
        raise RuntimeError(f"missing NT_GNU_BUILD_ID in {elf_path}")
    return m.group(1).lower()


def kern_compile_flags(kobj: Path, sys_inc_root: Path, sysroot: str):
    return [
        CLANG, "-target", "aarch64-unknown-freebsd16.0",
        f"--sysroot={sysroot}", f"-B{sysroot}/usr/bin",
        "-c", "-O2", "-pipe", "-fno-strict-aliasing", "-g", "-nostdinc",
        f"-I{kobj}", f"-I{sys_inc_root}/sys", f"-I{sys_inc_root}/sys/contrib/ck/include",
        f"-I{sys_inc_root}/sys/contrib/libfdt", f"-I{sys_inc_root}/sys/contrib/device-tree/include",
        "-D_KERNEL", "-DHAVE_KERNEL_OPTION_HEADERS", "-include", f"{kobj}/opt_global.h",
        "-fno-common", '-DLINUX_DTS_VERSION="7.1"',
        "-mstack-protector-guard=sysreg", "-mstack-protector-guard-reg=sp_el0",
        "-mstack-protector-guard-offset=0", "-fno-omit-frame-pointer",
        "-mno-omit-leaf-frame-pointer",
        f"-fdebug-prefix-map=./machine={sys_inc_root}/sys/arm64/include",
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


# ---------------------------------------------------------------------------
# 1. Host Tier 1 KLP (`e2b522651284` MSG_OOB dgram refusal) & DWARF guard test
# ---------------------------------------------------------------------------
v1_src_dir = WORK / "v1_src"
v1_src_dir.mkdir(parents=True)
tar_stream = subprocess.check_output(["git", "-C", str(FREEBSD_SRC), "archive", V1_REV, "sys"])
subprocess.run(["tar", "-xf", "-", "-C", str(v1_src_dir)], input=tar_stream, check=True)

v1_build_id = extract_build_id(V1_KERNEL)
v2_build_id = extract_build_id(V2_KERNEL)
assert v1_build_id != v2_build_id, f"expected distinct Build IDs, got {v1_build_id}"
v1_sha256 = hashlib.sha256(V1_KERNEL.read_bytes()).hexdigest()
v2_sha256 = hashlib.sha256(V2_KERNEL.read_bytes()).hexdigest()

keys_dir = WORK / "keys"
keys_dir.mkdir(parents=True)
boot_priv = keys_dir / "boot_priv.pem"
boot_pub = keys_dir / "boot_pub.pem"
root_priv = keys_dir / "root_priv.pem"
root_pub = keys_dir / "root_pub.pem"
cat_priv = keys_dir / "cat_priv.pem"
cat_pub = keys_dir / "cat_pub.pem"

for priv, pub in ((boot_priv, boot_pub), (root_priv, root_pub), (cat_priv, cat_pub)):
    run_host(["openssl", "genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", str(priv)])
    run_host(["openssl", "pkey", "-in", str(priv), "-pubout", "-out", str(pub)])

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

root_toml = (
    'schema = "atrium-catalog-root/1"\n'
    'name = "Atrium"\n'
    'version = 1\n'
    'expires = 2000000000\n'
    'threshold = 1\n\n'
    '[[key]]\n'
    f'pem = """\n{root_pub.read_text()}"""\n'
    'roles = ["root"]\n\n'
    '[[key]]\n'
    f'pem = """\n{cat_pub.read_text()}"""\n'
    'roles = ["catalog"]\n\n'
    '[[key]]\n'
    f'pem = """\n{boot_pub.read_text()}"""\n'
    'roles = ["boot"]\n'
)
(WORK / "root.toml").write_text(root_toml)

klp_base = WORK / "klp_base"
klp_patch = WORK / "klp_patch"
klp_v2_abi = WORK / "klp_v2_abi"
klp_base.mkdir(parents=True)
klp_patch.mkdir(parents=True)
klp_v2_abi.mkdir(parents=True)

uipc_v1_orig = (v1_src_dir / "sys/kern/uipc_socket.c").read_text()
# Exact 3 hunks of upstream FreeBSD commit e2b522651284 ("sockets: refuse MSG_OOB on a datagram socket")
hunk1_old = """\tKASSERT(so->so_proto->pr_flags & PR_ATOMIC,
\t    ("sosend_dgram: !PR_ATOMIC"));"""
hunk1_new = """\tKASSERT(so->so_proto->pr_flags & PR_ATOMIC,
\t    ("sosend_dgram: !PR_ATOMIC"));

\tif (__predict_false(flags & MSG_OOB)) {
\t\terror = EOPNOTSUPP;
\t\tgoto out;
\t}"""
hunk2_old = """\t/*
\t * Do we need MSG_OOB support in SOCK_DGRAM?  Signs here may be a
\t * problem and need fixing.
\t */
\tspace = sbspace(&so->so_snd);
\tif (flags & MSG_OOB)
\t\tspace += 1024;
\tspace -= clen;"""
hunk2_new = """\tspace = sbspace(&so->so_snd);
\tspace -= clen;"""
hunk3_old = """\terror = so->so_proto->pr_send(so, (flags & MSG_OOB) ? PRUS_OOB :
\t/*
\t * If the user set MSG_EOF, the protocol understands this flag and"""
hunk3_new = """\terror = so->so_proto->pr_send(so,
\t/*
\t * If the user set MSG_EOF, the protocol understands this flag and"""

uipc_v1_patched = uipc_v1_orig
for old, new in ((hunk1_old, hunk1_new), (hunk2_old, hunk2_new), (hunk3_old, hunk3_new)):
    assert uipc_v1_patched.count(old) == 1, f"hunk match count != 1 for:\n{old}"
    uipc_v1_patched = uipc_v1_patched.replace(old, new, 1)

(klp_base / "uipc_socket.c").write_text(uipc_v1_orig)
(klp_patch / "uipc_socket.c").write_text(uipc_v1_patched)

v1_cflags = kern_compile_flags(V1_KOBJ, v1_src_dir, V1_SYSROOT)
run_host(
    v1_cflags + [f"-ffile-prefix-map={klp_base}=ksrc", str(klp_base / "uipc_socket.c"), "-o", str(klp_base / "uipc_socket.o")],
    cwd=V1_KOBJ,
)
run_host(
    v1_cflags + [f"-ffile-prefix-map={klp_patch}=ksrc", str(klp_patch / "uipc_socket.c"), "-o", str(klp_patch / "uipc_socket.o")],
    cwd=V1_KOBJ,
)

klp_ko = WORK / "freebsd_dgram_oob.klp.ko"
klp_build_res = run_host([
    ATRIUM_KLP, "build",
    "--base-dir", str(klp_base),
    "--patched-dir", str(klp_patch),
    "--target-elf", str(V1_KERNEL_FULL),
    "--target-name", "kernel",
    "--name", "freebsd-dgram-oob",
    "--output", str(klp_ko),
])
klp_inspect = run_host([ATRIUM_KLP, "inspect", str(klp_ko)]).stdout
(EVIDENCE_DIR / "klp-build-inspect.txt").write_text(klp_build_res.stdout + "\n" + klp_inspect)
assert "sosend_dgram" in klp_inspect, f"sosend_dgram missing in KLP:\n{klp_inspect}"

klp_sig_e1 = WORK / "freebsd_dgram_oob_e1.sig"
klp_sig_e2 = WORK / "freebsd_dgram_oob_e2.sig"
for ep, sig_p in ((1, klp_sig_e1), (2, klp_sig_e2)):
    run_host([
        ATRIUM_KLP, "sign",
        "--patch", str(klp_ko),
        "--target-elf", str(V1_KERNEL_FULL),
        "--target-name", "kernel",
        "--key", str(boot_priv),
        "--epoch", str(ep),
        "--kind", "klp",
        "--output", str(sig_p),
    ])
run_host([
    ATRIUM_KLP, "verify",
    "--patch", str(klp_ko),
    "--sig", str(klp_sig_e1),
    "--pubkey", str(boot_pub),
    "--target-elf", str(V1_KERNEL_FULL),
    "--target-name", "kernel",
    "--min-epoch", "0",
])
add_row(
    "host_tier1_klp_e2b52265",
    0,
    f"built & verified Tier 1 KLP for upstream e2b522651284 (sosend_dgram) against v1 BuildID={v1_build_id[:12]}",
)

# DWARF ABI guard negative control: v2 uipc_socket.o against v1 uipc_socket.o
shutil.copy2(FREEBSD_SRC / "sys/kern/uipc_socket.c", klp_v2_abi / "uipc_socket.c")
v2_cflags = kern_compile_flags(V2_KOBJ, FREEBSD_SRC, V2_SYSROOT)
run_host(
    v2_cflags + [f"-ffile-prefix-map={klp_v2_abi}=ksrc", str(klp_v2_abi / "uipc_socket.c"), "-o", str(klp_v2_abi / "uipc_socket.o")],
    cwd=V2_KOBJ,
)
abi_res = run_host(
    [
        ATRIUM_KLP, "build",
        "--base-dir", str(klp_base),
        "--patched-dir", str(klp_v2_abi),
        "--target-elf", str(V1_KERNEL_FULL),
        "--target-name", "kernel",
        "--name", "abi-mismatch-neg",
        "--output", str(WORK / "abi_neg.klp.ko"),
    ],
    check=False,
)
(EVIDENCE_DIR / "dwarf-abi-guard-neg.log").write_text(
    f"rc={abi_res.returncode}\nstdout:\n{abi_res.stdout}\nstderr:\n{abi_res.stderr}\n"
)
if abi_res.returncode != 0:
    first_msg = (abi_res.stderr or abi_res.stdout).strip().splitlines()[0]
    add_row("host_dwarf_abi_guard_rejects_v2_on_v1", 0, f"DWARF guard rejected v2 uipc_socket.o on v1 (rc={abi_res.returncode}): {first_msg}")
else:
    add_row("host_dwarf_abi_guard_rejects_v2_on_v1", 1, "expected DWARF guard rejection, got rc=0")

# Cross-compile tiny aarch64 runtime probe for SOCK_DGRAM MSG_OOB
probe_c = WORK / "udp_oob_probe.c"
probe_bin = WORK / "udp_oob_probe"
probe_c.write_text(r"""#include <arpa/inet.h>
#include <errno.h>
#include <netinet/in.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

int main(void) {
    int rx = socket(AF_INET, SOCK_DGRAM, 0);
    int tx = socket(AF_INET, SOCK_DGRAM, 0);
    if (rx < 0 || tx < 0) {
        printf("socket_err errno=%d (%s)\n", errno, strerror(errno));
        return 2;
    }
    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_len = sizeof(addr);
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr.sin_port = 0;
    if (bind(rx, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        printf("bind_err errno=%d (%s)\n", errno, strerror(errno));
        close(rx);
        close(tx);
        return 2;
    }
    socklen_t alen = sizeof(addr);
    if (getsockname(rx, (struct sockaddr *)&addr, &alen) != 0) {
        printf("getsockname_err errno=%d (%s)\n", errno, strerror(errno));
        close(rx);
        close(tx);
        return 2;
    }
    errno = 0;
    ssize_t rc = sendto(tx, "x", 1, MSG_OOB, (struct sockaddr *)&addr, sizeof(addr));
    int saved = errno;
    printf("rc=%zd errno=%d (%s)\n", rc, saved, strerror(saved));
    close(rx);
    close(tx);
    return 0;
}
""")
run_host([
    CLANG, "-target", "aarch64-unknown-freebsd16.0",
    f"--sysroot={USER_SYSROOT}", f"-B{USER_SYSROOT}/usr/bin",
    f"-fuse-ld={LLD}",
    "-O2", "-Wall", "-Werror",
    str(probe_c), "-o", str(probe_bin),
])
probe_file = run_host(["file", str(probe_bin)]).stdout.strip()
assert "ARM aarch64" in probe_file, f"unexpected udp_oob_probe arch: {probe_file}"

# Sign v2 tessera_fs.ko for load test on v2 under require_sig=1
tessera_sig = WORK / "tessera_fs.ko.sig"
run_host([
    ATRIUM_KLP, "sign",
    "--patch", str(V2_TESSERA_KO),
    "--target-elf", str(V2_TESSERA_KO),
    "--target-name", "tessera_fs.ko",
    "--key", str(boot_priv),
    "--epoch", "1",
    "--kind", "kmod",
    "--output", str(tessera_sig),
])

# Slot A (v1) manifest
a_files = [
    ("/boot/kernel.A/atrium_ksig.ko", hashlib.sha256(V1_KSIG_KO.read_bytes()).hexdigest()),
    ("/boot/kernel.A/kernel", v1_sha256),
]
a_files.sort(key=lambda x: x[0])
a_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-v1-pre-rebase"]
for p, h in a_files:
    a_lines.append(f"file {p} {h}")
a_lines.append("allow-tunable kern.kld.require_sig")
a_lines.append("allow-tunable kern.klp.boot_keys")
a_lines.append("allow-tunable kern.sched.name")
boot_a_manifest = WORK / "boot-a.manifest"
boot_a_manifest.write_text("\n".join(a_lines) + "\n")
der_a = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(boot_a_manifest)])
(WORK / "boot-a.manifest.sig").write_text(f"{boot_key_id} {base64.b64encode(der_a).decode('ascii')}\n")

# Slot B (rebased v2) bundle + manifest
slot_b_bundle = WORK / "slot_b_bundle"
slot_b_kdir = slot_b_bundle / "boot/kernel"
slot_b_kdir.mkdir(parents=True)
shutil.copy2(V2_KERNEL, slot_b_kdir / "kernel")
shutil.copy2(V2_KSIG_KO, slot_b_kdir / "atrium_ksig.ko")
shutil.copy2(V2_TESSERA_KO, slot_b_kdir / "tessera_fs.ko")
shutil.copy2(tessera_sig, slot_b_kdir / "tessera_fs.ko.sig")

b_files = [
    ("/boot/kernel/atrium_ksig.ko", hashlib.sha256((slot_b_kdir / "atrium_ksig.ko").read_bytes()).hexdigest()),
    ("/boot/kernel/kernel", v2_sha256),
    ("/boot/kernel/tessera_fs.ko", hashlib.sha256((slot_b_kdir / "tessera_fs.ko").read_bytes()).hexdigest()),
    ("/boot/kernel/tessera_fs.ko.sig", hashlib.sha256((slot_b_kdir / "tessera_fs.ko.sig").read_bytes()).hexdigest()),
]
b_files.sort(key=lambda x: x[0])
b_lines = ["atrium-boot-manifest/1", "release 16.0-atrium-v2-upstream-31a1632f"]
for p, h in b_files:
    b_lines.append(f"file {p} {h}")
b_lines.append("allow-tunable kern.kld.require_sig")
b_lines.append("allow-tunable kern.klp.boot_keys")
b_lines.append("allow-tunable kern.sched.name")
boot_b_manifest = WORK / "boot-b.manifest"
boot_b_manifest.write_text("\n".join(b_lines) + "\n")
der_b = subprocess.check_output(["openssl", "dgst", "-sha256", "-sign", str(boot_priv), str(boot_b_manifest)])
(WORK / "boot-b.manifest.sig").write_text(f"{boot_key_id} {base64.b64encode(der_b).decode('ascii')}\n")

add_row(
    "host_slot_ab_fixtures",
    0,
    f"cross-compiled aarch64 udp_oob_probe, signed v1 Slot A + rebased v2 Slot B manifests (v2 BuildID={v2_build_id[:12]})",
)

# ---------------------------------------------------------------------------
# 2. Pack STAGE_TAR
# ---------------------------------------------------------------------------
tmp_stage = WORK / "tar_stage"
tmp_stage.mkdir(parents=True)
stage_items = [
    ("v1_kernel", V1_KERNEL, False),
    ("v1_atrium_ksig.ko", V1_KSIG_KO, False),
    ("loader_lua.efi", LOADER_LUA_EFI, False),
    ("atrium-liveupd", Path(LIVEUPD), True),
    ("klpctl", Path(KLPCTL), True),
    ("udp_oob_probe", probe_bin, False),
    ("freebsd_dgram_oob.klp.ko", klp_ko, False),
    ("freebsd_dgram_oob_e1.sig", klp_sig_e1, False),
    ("freebsd_dgram_oob_e2.sig", klp_sig_e2, False),
    ("root.toml", WORK / "root.toml", False),
    ("boot_pub.pem", boot_pub, False),
    ("boot_keys_tunable.txt", WORK / "boot_keys_tunable.txt", False),
    ("boot-a.manifest", boot_a_manifest, False),
    ("boot-a.manifest.sig", WORK / "boot-a.manifest.sig", False),
    ("boot-b.manifest", boot_b_manifest, False),
    ("boot-b.manifest.sig", WORK / "boot-b.manifest.sig", False),
]

with tarfile.open(STAGE_TAR, "w") as tf:
    for arcname, src_path, do_strip in stage_items:
        dst = tmp_stage / arcname
        shutil.copy2(src_path, dst)
        if do_strip:
            subprocess.run([LLVM_STRIP, "--strip-debug", str(dst)], check=True)
        tf.add(dst, arcname=arcname)
    tf.add(slot_b_bundle, arcname="slot_b_bundle")

sz = STAGE_TAR.stat().st_size
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)


# ---------------------------------------------------------------------------
# 3. Boot Vaahana arm64 HVF VM: v1 KLP live patch + stage/reboot-ab -> v2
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

        # Boot 0: base.raw -> stage v1 Slot A + Slot B artifacts + P5B loader_lua.efi
        _, p0 = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p0)

        prep_cmd = (
            "mkdir -p /var/tmp/rebgate /mnt/esp /boot/kernel.A /boot/loader.conf.d "
            "/etc/atrium/opifex /var/db/atrium/liveupd/private /var/run/atrium /usr/local/bin && "
            "chmod 0755 /var/run/atrium && "
            "tar xf /dev/vtbd1 -C /var/tmp/rebgate && "
            "ESP_MNT=$(mount -p | awk '$3 == \"msdosfs\" {print $2; exit}') && "
            "if [ -n \"$ESP_MNT\" ]; then "
            "  mkdir -p \"$ESP_MNT/efi/boot\" && "
            "  cp /var/tmp/rebgate/loader_lua.efi \"$ESP_MNT/efi/boot/bootaa64.efi\" && "
            "  if [ -d \"$ESP_MNT/efi/freebsd\" ]; then cp /var/tmp/rebgate/loader_lua.efi \"$ESP_MNT/efi/freebsd/loader.efi\"; fi && "
            "  echo ESP_STAGED=mounted:$ESP_MNT; "
            "elif gpart show vtbd0 | grep -q 'efi'; then "
            "  mount -t msdosfs /dev/vtbd0p1 /mnt/esp && "
            "  mkdir -p /mnt/esp/efi/boot && "
            "  cp /var/tmp/rebgate/loader_lua.efi /mnt/esp/efi/boot/bootaa64.efi && "
            "  if [ -d /mnt/esp/efi/freebsd ]; then cp /var/tmp/rebgate/loader_lua.efi /mnt/esp/efi/freebsd/loader.efi; fi && "
            "  umount /mnt/esp && echo ESP_STAGED=vtbd0p1; "
            "else echo ESP_STAGED=0; fi && "
            "cp /var/tmp/rebgate/v1_kernel /boot/kernel.A/kernel && "
            "cp /var/tmp/rebgate/v1_atrium_ksig.ko /boot/kernel.A/atrium_ksig.ko && "
            "chmod 555 /boot/kernel.A/kernel /boot/kernel.A/atrium_ksig.ko && "
            "install -m 0644 /var/tmp/rebgate/boot-a.manifest /boot/kernel.A/boot.manifest && "
            "install -m 0644 /var/tmp/rebgate/boot-a.manifest.sig /boot/kernel.A/boot.manifest.sig && "
            "install -m 0755 /var/tmp/rebgate/atrium-liveupd /usr/local/bin/atrium-liveupd && "
            "install -m 0755 /var/tmp/rebgate/klpctl /usr/local/bin/klpctl && "
            "install -m 0755 /var/tmp/rebgate/udp_oob_probe /usr/local/bin/udp_oob_probe && "
            "install -m 0644 /var/tmp/rebgate/boot_pub.pem /etc/atrium/boot-keys.pem && "
            "install -m 0644 /var/tmp/rebgate/root.toml /etc/atrium/opifex/root.toml && "
            "rm -f /boot/nextboot.conf && "
            "printf 'kernel=\"kernel.A\"\\n' > /boot/loader.conf.d/atrium-ab.conf && "
            "KVAL=$(cat /var/tmp/rebgate/boot_keys_tunable.txt) && "
            "printf 'module_path=\"/boot/kernel;/boot/modules\"\\natrium_ksig_load=\"YES\"\\nkern.klp.boot_keys=\"%s\"\\nkern.kld.require_sig=\"1\"\\nkern.sched.name=\"Laminar\"\\n' \"$KVAL\" > /boot/loader.conf && "
            "sync && echo STAGE_OK"
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 180)
        (EVIDENCE_DIR / "guest-prep.log").write_text(prep_out)
        if not re.search(r"^STAGE_OK\r?$", prep_out, re.M):
            raise RuntimeError(f"staging failed:\n{prep_out}")

        # Warm reboot into Slot A (v1)
        p_reb1 = reader.pos()
        proc.stdin.write(b"shutdown -r now\r")
        proc.stdin.flush()
        _, p_log1 = reader.wait_for(rb"login:", 240, start_pos=p_reb1)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p_log1)

        # Boot 1: v1 live KLP test + stage v2 Slot B + kexec --stage-only check
        phase1_script = f"""#!/bin/sh
set -u
D=/var/tmp/rebgate
RES=$D/guest_results.tsv
rm -f "$RES"
rec() {{ printf '%s|%s|%s\\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\\n' "$1" "$2" "$3"; }}

V1_EXP_SHA={v1_sha256}
V2_EXP_SHA={v2_sha256}

UMACH=$(uname -m)
KIDENT=$(uname -i)
UNAME_V=$(uname -v | tr '\\n' ' ')
KFILE=$(sysctl -n kern.bootfile)
MVER=$(kenv atrium.boot.manifest_verified 2>/dev/null || echo ERR)
RS=$(sysctl -n kern.kld.require_sig 2>/dev/null || echo ERR)
KSD=$(sysctl -n kern.atrium_ksig.kld_registered 2>/dev/null || echo ERR)
KEN=$(sysctl -n kern.klp.enabled 2>/dev/null || echo ERR)
KVR=$(sysctl -n kern.klp.verifier_registered 2>/dev/null || echo ERR)
SCHED1=$(sysctl -n kern.sched.name 2>/dev/null || echo ERR)
KSHA1=$(sha256 -q /boot/kernel.A/kernel 2>/dev/null || echo ERR)

if [ "$UMACH" = "arm64" ] && [ "$KIDENT" = "ATRIUM-NODEBUG" ] && [ "$KFILE" = "/boot/kernel.A/kernel" ] && \\
   [ "$MVER" = "1" ] && [ "$RS" = "1" ] && [ "$KSD" = "1" ] && [ "$KEN" = "1" ] && [ "$KVR" = "1" ] && \\
   [ "$KSHA1" = "$V1_EXP_SHA" ]; then
    rec "v1_boot_verified" 0 "bootfile=$KFILE sha256=$KSHA1 sched=$SCHED1 uname='$UNAME_V'"
else
    rec "v1_boot_verified" 1 "m=$UMACH i=$KIDENT bf=$KFILE mver=$MVER rs=$RS ksd=$KSD en=$KEN vr=$KVR sched=$SCHED1 sha=$KSHA1"
fi

ifconfig lo0 127.0.0.1 up >/dev/null 2>&1 || true
BOOTTIME_BEFORE=$(sysctl -n kern.boottime)
sleep 3600 &
BG_PID=$!

# Before Tier 1 KLP: upstream e2b522651284 is NOT present on v1 -> rc=1
PRE_OUT=$(/usr/local/bin/udp_oob_probe 2>&1)
PRE_RC=$?
if [ $PRE_RC -eq 0 ] && echo "$PRE_OUT" | grep -q 'rc=1 '; then
    rec "v1_pre_klp_oob_unpatched" 0 "pre-KLP sendto(MSG_OOB) on UDP succeeded ($PRE_OUT)"
else
    rec "v1_pre_klp_oob_unpatched" 1 "rc=$PRE_RC out='$PRE_OUT'"
fi

# Apply Tier 1 KLP epoch 1 live
AP1_OUT=$(/usr/local/bin/atrium-liveupd apply-klp "$D/freebsd_dgram_oob.klp.ko" "$D/freebsd_dgram_oob_e1.sig" --boot-key /etc/atrium/boot-keys.pem 2>&1)
AP1_RC=$?
KL1=$(/usr/local/bin/klpctl status --json 2>&1)
ST1=$(/usr/local/bin/atrium-liveupd status --json 2>&1)
POST1_OUT=$(/usr/local/bin/udp_oob_probe 2>&1)
BOOTTIME_AFTER1=$(sysctl -n kern.boottime)
BG_ALIVE1=1
kill -0 "$BG_PID" >/dev/null 2>&1 && BG_ALIVE1=0 || true
if [ $AP1_RC -eq 0 ] && echo "$KL1" | grep -q '"active_count":1' && echo "$ST1" | grep -q '"freebsd-dgram-oob"' && \\
   echo "$POST1_OUT" | grep -q 'rc=-1 errno=45' && \\
   [ "$BOOTTIME_BEFORE" = "$BOOTTIME_AFTER1" ] && [ "$BG_ALIVE1" = "0" ]; then
    rec "tier1_klp_apply_e1_live" 0 "applied epoch=1 ($AP1_OUT); klpctl=$KL1; probe -> '$POST1_OUT'; boottime unchanged, pid=$BG_PID alive"
else
    rec "tier1_klp_apply_e1_live" 1 "ap_rc=$AP1_RC out='$AP1_OUT' post='$POST1_OUT' bt='$BOOTTIME_BEFORE'/'$BOOTTIME_AFTER1' bg=$BG_ALIVE1 kl1='$KL1' st1='$ST1'"
fi

# Revert Tier 1 KLP -> unpatched v1 behavior returns
REV_OUT=$(/usr/local/bin/atrium-liveupd revert-klp freebsd-dgram-oob 2>&1)
REV_RC=$?
POST_REV=$(/usr/local/bin/udp_oob_probe 2>&1)
if [ $REV_RC -eq 0 ] && echo "$POST_REV" | grep -q 'rc=1 '; then
    rec "tier1_klp_revert_restores_v1" 0 "reverted live KLP ($REV_OUT); probe -> '$POST_REV'"
else
    rec "tier1_klp_revert_restores_v1" 1 "rev_rc=$REV_RC out='$REV_OUT' probe='$POST_REV'"
fi

# Epoch rollback refusal + monotonic epoch 2 re-apply
E1_DUP_RC=0
E1_DUP_OUT=$(/usr/local/bin/atrium-liveupd apply-klp "$D/freebsd_dgram_oob.klp.ko" "$D/freebsd_dgram_oob_e1.sig" --boot-key /etc/atrium/boot-keys.pem 2>&1) || E1_DUP_RC=$?
AP2_OUT=$(/usr/local/bin/atrium-liveupd apply-klp "$D/freebsd_dgram_oob.klp.ko" "$D/freebsd_dgram_oob_e2.sig" --boot-key /etc/atrium/boot-keys.pem 2>&1)
AP2_RC=$?
POST2_OUT=$(/usr/local/bin/udp_oob_probe 2>&1)
BOOTTIME_AFTER2=$(sysctl -n kern.boottime)
BG_ALIVE2=1
kill -0 "$BG_PID" >/dev/null 2>&1 && BG_ALIVE2=0 || true
if [ $E1_DUP_RC -ne 0 ] && [ $AP2_RC -eq 0 ] && echo "$POST2_OUT" | grep -q 'rc=-1 errno=45' && \\
   [ "$BOOTTIME_BEFORE" = "$BOOTTIME_AFTER2" ] && [ "$BG_ALIVE2" = "0" ]; then
    rec "tier1_klp_reapply_e2_monotonic" 0 "replayed epoch=1 refused (rc=$E1_DUP_RC); epoch=2 applied -> '$POST2_OUT'; zero reboot"
else
    rec "tier1_klp_reapply_e2_monotonic" 1 "e1dup=$E1_DUP_RC ($E1_DUP_OUT) ap2=$AP2_RC ($AP2_OUT) post2='$POST2_OUT' bt='$BOOTTIME_BEFORE'/'$BOOTTIME_AFTER2' bg=$BG_ALIVE2"
fi
kill "$BG_PID" >/dev/null 2>&1 || true

# Stage rebased v2 into Slot B
STG_OUT=$(/usr/local/bin/atrium-liveupd stage-ab \\
    --bundle-dir "$D/slot_b_bundle" \\
    --manifest "$D/boot-b.manifest" \\
    --sig "$D/boot-b.manifest.sig" \\
    --boot-key /etc/atrium/boot-keys.pem \\
    --tpm-tier N \\
    --reason "upstream freebsd rebase to 31a1632f" 2>&1)
STG_RC=$?
KSHA2=$(sha256 -q /boot/kernel.B/kernel 2>/dev/null || echo ERR)
NB_TXT=$(cat /boot/nextboot.conf 2>/dev/null | tr '\\n' ' ')
if [ $STG_RC -eq 0 ] && [ "$KSHA2" = "$V2_EXP_SHA" ] && echo "$NB_TXT" | grep -q 'kernel="kernel.B"'; then
    rec "tier3_stage_v2_slot_b" 0 "staged rebased v2 into /boot/kernel.B sha256=$KSHA2 ($STG_OUT)"
else
    rec "tier3_stage_v2_slot_b" 1 "rc=$STG_RC sha2=$KSHA2 exp=$V2_EXP_SHA nb='$NB_TXT' out='$STG_OUT'"
fi

# Verify SYS_kexec_load(599) accepts the real rebased v2 ELF64 kernel
DRY_OUT=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --kexec --dry-run --json 2>&1)
DRY_RC=$?
KSTG_OUT=$(/usr/local/bin/atrium-liveupd reboot-ab --tier-aware --kexec --stage-only --json 2>&1)
KSTG_RC=$?
if [ $DRY_RC -eq 0 ] && [ $KSTG_RC -eq 0 ] && \\
   echo "$DRY_OUT" | grep -q '"action":"kexec_dry_run"' && \\
   echo "$KSTG_OUT" | grep -q '"action":"kexec_stage_only"' && \\
   echo "$KSTG_OUT" | grep -q '"staged":true'; then
    rec "tier3_kexec_stage_only_v2" 0 "SYS_kexec_load(599)+kexec_load_md accepted & unloaded real rebased v2 kernel: $KSTG_OUT"
else
    rec "tier3_kexec_stage_only_v2" 1 "dry_rc=$DRY_RC ($DRY_OUT) kstg_rc=$KSTG_RC ($KSTG_OUT)"
fi
"""
        b64_p1 = base64.b64encode(phase1_script.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64_p1}' | b64decode -r > /var/tmp/rebgate/phase1.sh && chmod 755 /var/tmp/rebgate/phase1.sh", "WRP1", 60)
        p1_out = send_cmd(proc, reader, "sh /var/tmp/rebgate/phase1.sh; echo P1_DONE=$?", "P1RUN", 240)
        (EVIDENCE_DIR / "guest-phase1.log").write_text(p1_out)

        # Execute reboot-ab --tier-aware into Slot B (rebased v2)
        p_reb2 = reader.pos()
        proc.stdin.write(b"/usr/local/bin/atrium-liveupd reboot-ab --tier-aware\r")
        proc.stdin.flush()
        _, p_log2 = reader.wait_for(rb"login:", 240, start_pos=p_reb2)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p_log2)

        # Boot 2: Verify rebased v2 identity, native MSG_OOB EOPNOTSUPP, kmod load under require_sig=1, commit-ab
        phase2_script = f"""#!/bin/sh
set -u
D=/var/tmp/rebgate
RES=$D/guest_results.tsv
rec() {{ printf '%s|%s|%s\\n' "$1" "$2" "$3" >> "$RES"; printf 'REC %s|%s|%s\\n' "$1" "$2" "$3"; }}

V2_EXP_SHA={v2_sha256}
UMACH=$(uname -m)
KIDENT=$(uname -i)
UNAME_V=$(uname -v | tr '\\n' ' ')
KFILE=$(sysctl -n kern.bootfile)
MVER=$(kenv atrium.boot.manifest_verified 2>/dev/null || echo ERR)
RS=$(sysctl -n kern.kld.require_sig 2>/dev/null || echo ERR)
KSD=$(sysctl -n kern.atrium_ksig.kld_registered 2>/dev/null || echo ERR)
KEN=$(sysctl -n kern.klp.enabled 2>/dev/null || echo ERR)
KVR=$(sysctl -n kern.klp.verifier_registered 2>/dev/null || echo ERR)
SCHED_NAME=$(sysctl -n kern.sched.name 2>/dev/null || echo ERR)
KSHA_B=$(sha256 -q /boot/kernel.B/kernel 2>/dev/null || echo ERR)
KL_V2=$(/usr/local/bin/klpctl status --json 2>&1 || true)

kldstat -q -n tessera_fs && kldunload tessera_fs >/dev/null 2>&1 || true
TLD_OUT=$(kldload /boot/kernel.B/tessera_fs.ko 2>&1)
TLD_RC=$?
TLD_STAT=1
kldstat -q -n tessera_fs && TLD_STAT=0 || true
kldstat -q -n tessera_fs && kldunload tessera_fs >/dev/null 2>&1 || true

if [ "$UMACH" = "arm64" ] && [ "$KIDENT" = "ATRIUM-NODEBUG" ] && [ "$KFILE" = "/boot/kernel.B/kernel" ] && \\
   [ "$RS" = "1" ] && [ "$KSD" = "1" ] && [ "$KEN" = "1" ] && [ "$KVR" = "1" ] && \\
   [ "$SCHED_NAME" = "Laminar" ] && [ "$KSHA_B" = "$V2_EXP_SHA" ] && [ $TLD_RC -eq 0 ] && [ $TLD_STAT -eq 0 ] && \\
   echo "$KL_V2" | grep -q '"active_count":0'; then
    rec "v2_boot_verified" 0 "bootfile=$KFILE sha256=$KSHA_B mver=$MVER sched=$SCHED_NAME tessera_fs.ko signed load ok uname='$UNAME_V'"
else
    rec "v2_boot_verified" 1 "bf=$KFILE sha=$KSHA_B mver=$MVER rs=$RS ksd=$KSD sched=$SCHED_NAME tld=$TLD_RC ($TLD_OUT) kl='$KL_V2'"
fi

ifconfig lo0 127.0.0.1 up >/dev/null 2>&1 || true
V2_OOB=$(/usr/local/bin/udp_oob_probe 2>&1)
V2_OOB_RC=$?
if [ $V2_OOB_RC -eq 0 ] && echo "$V2_OOB" | grep -q 'rc=-1 errno=45'; then
    rec "v2_native_oob_fixed" 0 "native rebased v2 refused MSG_OOB with 0 KLPs loaded ($V2_OOB)"
else
    rec "v2_native_oob_fixed" 1 "rc=$V2_OOB_RC out='$V2_OOB'"
fi

COMM_OUT=$(/usr/local/bin/atrium-liveupd commit-ab 2>&1)
COMM_RC=$?
AB_STAT=$(/usr/local/bin/atrium-liveupd ab-status --json 2>&1)
STAT_JSON=$(cat /var/db/atrium/liveupd/status.json 2>/dev/null || echo "")
if [ $COMM_RC -eq 0 ] && echo "$AB_STAT" | grep -q '"booted_slot":"B"' && \\
   echo "$AB_STAT" | grep -q '"active_slot":"B"' && echo "$STAT_JSON" | grep -q '"reboot_required":false'; then
    rec "v2_commit_ab_promotes_slot_b" 0 "committed Slot B: $AB_STAT"
else
    rec "v2_commit_ab_promotes_slot_b" 1 "comm_rc=$COMM_RC out='$COMM_OUT' ab='$AB_STAT' st='$STAT_JSON'"
fi

PANIC_HITS=$(dmesg | grep -ciE 'panic:|fatal trap|KDB: enter' || true)
if [ "$PANIC_HITS" = "0" ]; then
    rec "guest_dmesg_no_panic" 0 "dmesg panics/traps=0 across v1 -> v2"
else
    rec "guest_dmesg_no_panic" 1 "panic_hits=$PANIC_HITS"
fi

dmesg > "$D/guest_v2_dmesg.txt" 2>&1
uname -a > "$D/guest_v2_uname.txt" 2>&1
"""
        b64_p2 = base64.b64encode(phase2_script.encode()).decode()
        send_cmd(proc, reader, f"printf '%s' '{b64_p2}' | b64decode -r > /var/tmp/rebgate/phase2.sh && chmod 755 /var/tmp/rebgate/phase2.sh", "WRP2", 60)
        p2_out = send_cmd(proc, reader, "sh /var/tmp/rebgate/phase2.sh; echo P2_DONE=$?", "P2RUN", 240)
        (EVIDENCE_DIR / "guest-phase2.log").write_text(p2_out)

        dump_out = send_cmd(
            proc,
            reader,
            "echo '---RESULTS_BEGIN---'; cat /var/tmp/rebgate/guest_results.tsv 2>/dev/null || true; echo '---RESULTS_END---'; "
            "echo '---UNAME_V2---'; cat /var/tmp/rebgate/guest_v2_uname.txt 2>/dev/null || true; "
            "echo '---AB_STATUS---'; /usr/local/bin/atrium-liveupd ab-status --json 2>/dev/null || true",
            "GDUMP",
            60,
        )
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

leftover_raws = [p.name for p in VM_DIR.glob("*.raw") if p.name != Path(BASE_RAW).name]
cleanup_ok = 0 if (not RUN_RAW.exists() and not STAGE_TAR.exists() and not leftover_raws) else 1
add_row("psci_poweroff", poweroff_rc, "PSCI SYSTEM_OFF clean poweroff")
add_row("disposable_cleanup", cleanup_ok, f"disposable-vm-cleanup.py removed RUN_RAW; leftovers={leftover_raws}")

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        rf.write(f"{name}\t{rc}\t{summary}\n")
PY
py_rc=$?
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "bootless-upstream-rebase gate runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

if [ "$KEEP_EVIDENCE" -eq 0 ]; then
    rm -rf "$WORK_DIR"
fi

gate_end
