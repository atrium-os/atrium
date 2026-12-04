#!/bin/sh
# installer-amd64-vm-check.sh: end-to-end FreeBSD 16 amd64 NVMe offline,
# swtpm TPM 2.0 OOBE & Legacy BIOS layout Vaahana VM gate for Conditor
# (Atrium OS Installer & First-Boot OOBE — docs/spec/conditor.md §5–§8,
# AGENTS.md).
#
# Holds `/private/tmp/vaahana-mac-heavy.lock`, clones `base.raw` with `cp -c`,
# creates disposable sparse 6 GiB `nvme` and `bios` target disks plus a
# private `tpm-state` directory, stages stripped cross-built
# `x86_64-unknown-freebsd` binaries, unstripped `tessera_fs.ko`, rc.d script,
# and `atrium.devfs.rules` via a read-only VirtIO stage tar onto guest local
# disk (never execve off a host share), launches `vaahana x86-sys` with
# `--net --net-restrict` (proving 100% offline install), `--tpm-state`, and
# `--nvme`, and verifies:
#   Suite 1: amd64 boot, `/dev/tpm0` (`atrium-tpm probe`), PCIe NVMe `nda0`,
#            `tessera_fs.ko` load, `conditord` (`0660 root:_installer`),
#            `--probe --json` (UEFI + TPM Tier M), `--list-disks --json`
#            (live root `vtbd0` blocked, `nda0` & `vtbd2` Empty 6 GiB),
#            and live-root install hard-block;
#   Suite 2: 100% offline Guided Erase UEFI install onto NVMe `nda0` under
#            `--net-restrict`, GPT >= 512 MiB ESP + `atrium-<8hex>` root +
#            offline `tessera-fsck`, mounted Tessera root (`0755` `/`, no
#            plain disk swap, `dumpdev="NO"`, `atrium_zram_enable="YES"`,
#            `hardware.toml`, `oobe-pending.toml` with `tpm_tier_detected = "M"`),
#            and atomic ESP `\EFI\atrium\loader.efi` + `\EFI\BOOT\BOOTX64.EFI`;
#   Suite 3: Legacy BIOS+GPT (`set_active_pmbr: true`, 512 KiB `freebsd-boot`,
#            512 MiB UFS `/boot` with `loader.conf`, `atrium-<8hex>` Tessera
#            root + `tessera-fsck`, non-zero PMBR + `gptboot` bootcode) and
#            Legacy BIOS+MBR (active `0xa5` `freebsd` slice `s1`, BSD `s1a`
#            512 MiB UFS `/boot` with `loader.conf`, `s1d` Tessera root +
#            `tessera-fsck`, non-zero MBR + BSD bootcode) on `target-bios.raw`;
#   Suite 4: First-Boot OOBE real TPM 2.0 vault sealing & 6x5 Crockford
#            recovery via `arcad` (`[atrium_arca=32]` devfs `/dev/tpm0`) +
#            `atrium-oobe --first-boot-cli` (consuming `oobe-pending.toml`
#            extracted from `nda0`) + `arca-probe` unlock/reject +
#            `atrium-oobe --recover-cli` (old passcode rejected, new passcode
#            unlocks);
#   Suite 5: Clean ACPI S5 poweroff (`shutdown -p now`) and removal of ALL
#            disposable `.raw` disks via `scripts/disposable-vm-cleanup.py`,
#            stage tar, and `tpm-state` directory on EXIT.
#
# Usage:
#   sh scripts/installer-amd64-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN      default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI_X86 default: $HOME/src/vaahana/target/atrium-measured-boot/measured.fd
#                    fallback: $HOME/src/vaahana/guest/uefi/vaahana-uefi-x86.fd
#   BASE_RAW         default: $HOME/atrium-vm/vaahana-amd64/base.raw
#   SYSROOT          default: <repo>/sysroot-amd64
#   TESSERA_KMOD     default: <repo>/scratch/hostkey-tessera-amd64-20261128/matched-mod/tessera_fs.ko
#   TESSERA_CORE_LIB default: <repo>/atrium-tessera/core/build-cross-rs-amd64
#   VAAHANA_LOCK     default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR     default: <repo>/scratch/conditor-amd64-vm-gate
#   LLVM_STRIP       default: /opt/homebrew/opt/llvm/bin/llvm-strip
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,55p' "$0"
            exit 0
            ;;
        *)
            printf 'installer-amd64-vm-check: unknown argument: %s\n' "$1" >&2
            exit 2
            ;;
    esac
    shift
done

ARCH="amd64"
RUST_TARGET="x86_64-unknown-freebsd"
SYSROOT="${SYSROOT:-$ROOT/sysroot-amd64}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-amd64/base.raw}"
VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
if [ ! -x "$VAAHANA_BIN" ]; then
    VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
fi
if [ -z "${VAAHANA_UEFI_X86:-}" ]; then
    if [ -f "$HOME/src/vaahana/target/atrium-measured-boot/measured.fd" ]; then
        VAAHANA_UEFI_X86="$HOME/src/vaahana/target/atrium-measured-boot/measured.fd"
    else
        VAAHANA_UEFI_X86="$HOME/src/vaahana/guest/uefi/vaahana-uefi-x86.fd"
    fi
fi
TESSERA_KMOD="${TESSERA_KMOD:-$ROOT/scratch/hostkey-tessera-amd64-20261128/matched-mod/tessera_fs.ko}"
TESSERA_CORE_LIB="${TESSERA_CORE_LIB:-$ROOT/atrium-tessera/core/build-cross-rs-amd64}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/conditor-amd64-vm-gate}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
if [ ! -x "$LLVM_STRIP" ]; then
    LLVM_STRIP="$(command -v llvm-strip 2>/dev/null || true)"
fi

# 21 checks total:
#   1 prereqs + 1 host fixtures & stage tar
#   + 5 Suite 1 (amd64 boot/tpm/nvme/tessera, conditord start, --probe, --list-disks, live-root hard-block)
#   + 4 Suite 2 (offline NVMe guided install, GPT+fsck, root contents + oobe handoff, atomic x64 ESP)
#   + 4 Suite 3 (BIOS+GPT install, BIOS+GPT layout/fsck/bootcode, BIOS+MBR install, BIOS+MBR layout/fsck/bootcode)
#   + 4 Suite 4 (arcad TPM devfs start, first-boot-cli TPM seal, arca-probe unlock/reject, recover-cli Crockford)
#   + 2 Suite 5 (ACPI S5 poweroff, disposable-vm-cleanup.py zero-leftover verification)
gate_begin installer-amd64-vm-check 21

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI_X86" ] || gate_abort "VAAHANA_UEFI_X86 missing: $VAAHANA_UEFI_X86"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -n "$LLVM_STRIP" ] && [ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing"
[ -f "$TESSERA_KMOD" ] || gate_abort "TESSERA_KMOD missing: $TESSERA_KMOD"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] || gate_abort "scripts/disposable-vm-cleanup.py missing"
[ -f "$ROOT/atrium-oobe/etc/rc.d/atrium-gpu-trial" ] \
    || gate_abort "atrium-oobe/etc/rc.d/atrium-gpu-trial missing"
[ -f "$ROOT/etc/atrium.devfs.rules" ] || gate_abort "etc/atrium.devfs.rules missing"
command -v python3 >/dev/null 2>&1 || gate_abort "python3 missing"
if [ "$SKIP_BUILD" -eq 0 ]; then
    [ -f "$TESSERA_CORE_LIB/libtessera_core.a" ] \
        || gate_abort "TESSERA_CORE_LIB/libtessera_core.a missing: $TESSERA_CORE_LIB"
fi
ok "prerequisites ($ARCH, vaahana, uefi-x86, base.raw, sysroot-amd64, tessera_fs.ko, llvm-strip, devfs.rules)"

mkdir -p "$EVIDENCE_DIR"

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/conditor" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin conditord --bin atrium-install-tui) \
        || gate_abort "cross-build conditor ($RUST_TARGET)"
    (cd "$ROOT/atrium-oobe" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin atrium-oobe) \
        || gate_abort "cross-build atrium-oobe ($RUST_TARGET)"
    (cd "$ROOT/arca/arcad" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin arcad --bin arca-probe) \
        || gate_abort "cross-build arcad & arca-probe ($RUST_TARGET)"
    (cd "$ROOT/arca/atrium-tpm" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin atrium-tpm) \
        || gate_abort "cross-build atrium-tpm ($RUST_TARGET)"
    (cd "$ROOT/atrium-tessera/rs" && TESSERA_CORE_LIB="$TESSERA_CORE_LIB" \
        cargo build --offline --release --target "$RUST_TARGET" \
        -p tessera-tools --bin mkfs-tessera --bin tessera-fsck) \
        || gate_abort "cross-build mkfs-tessera & tessera-fsck ($RUST_TARGET)"
fi

CONDITORD_BIN="$ROOT/conditor/target/$RUST_TARGET/release/conditord"
INSTALL_TUI_BIN="$ROOT/conditor/target/$RUST_TARGET/release/atrium-install-tui"
OOBE_BIN="$ROOT/atrium-oobe/target/$RUST_TARGET/release/atrium-oobe"
ARCAD_BIN="$ROOT/arca/arcad/target/$RUST_TARGET/release/arcad"
ARCA_PROBE_BIN="$ROOT/arca/arcad/target/$RUST_TARGET/release/arca-probe"
ATRIUM_TPM_BIN="$ROOT/arca/atrium-tpm/target/$RUST_TARGET/release/atrium-tpm"
MKFS_TESSERA_BIN="$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/mkfs-tessera"
TESSERA_FSCK_BIN="$ROOT/atrium-tessera/rs/target/$RUST_TARGET/release/tessera-fsck"

for req_bin in \
    "$CONDITORD_BIN" \
    "$INSTALL_TUI_BIN" \
    "$OOBE_BIN" \
    "$ARCAD_BIN" \
    "$ARCA_PROBE_BIN" \
    "$ATRIUM_TPM_BIN" \
    "$MKFS_TESSERA_BIN" \
    "$TESSERA_FSCK_BIN"
do
    [ -f "$req_bin" ] || gate_abort "missing cross-built binary: $req_bin (run without --skip-build)"
done

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="conditor-amd64-root-${RUN_ID}.raw"
NVME_RAW_NAME="conditor-amd64-nvme-${RUN_ID}.raw"
BIOS_RAW_NAME="conditor-amd64-bios-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/conditor-amd64-stage-${RUN_ID}.tar"
TPM_STATE_DIR="$VM_DIR/tpm-state-${RUN_ID}"
RESULTS_FILE="$EVIDENCE_DIR/installer-amd64-gate-results.tsv"
rm -f "$RESULTS_FILE"

# Belt-and-suspenders shell EXIT trap guaranteeing disposable disk, stage tar,
# and tpm-state cleanup via scripts/disposable-vm-cleanup.py on signal or error.
cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" \
        "$RUN_RAW_NAME" "$NVME_RAW_NAME" "$BIOS_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
    rm -rf "$TPM_STATE_DIR"
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - \
    "$ROOT" \
    "$VAAHANA_BIN" \
    "$VAAHANA_UEFI_X86" \
    "$BASE_RAW" \
    "$VAAHANA_LOCK" \
    "$EVIDENCE_DIR" \
    "$LLVM_STRIP" \
    "$VM_DIR" \
    "$RUN_RAW_NAME" \
    "$NVME_RAW_NAME" \
    "$BIOS_RAW_NAME" \
    "$STAGE_TAR" \
    "$TPM_STATE_DIR" \
    "$CONDITORD_BIN" \
    "$INSTALL_TUI_BIN" \
    "$OOBE_BIN" \
    "$ARCAD_BIN" \
    "$ARCA_PROBE_BIN" \
    "$ATRIUM_TPM_BIN" \
    "$MKFS_TESSERA_BIN" \
    "$TESSERA_FSCK_BIN" \
    "$TESSERA_KMOD" \
    "$RESULTS_FILE" <<'PY' || py_rc=$?
import base64
import fcntl
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

(
    ROOT,
    VAAHANA,
    UEFI_X86,
    BASE_RAW,
    LOCK_PATH,
    EVIDENCE_DIR,
    LLVM_STRIP,
    VM_DIR,
    RUN_RAW_NAME,
    NVME_RAW_NAME,
    BIOS_RAW_NAME,
    STAGE_TAR,
    TPM_STATE_DIR,
    CONDITORD_BIN,
    INSTALL_TUI_BIN,
    OOBE_BIN,
    ARCAD_BIN,
    ARCA_PROBE_BIN,
    ATRIUM_TPM_BIN,
    MKFS_TESSERA_BIN,
    TESSERA_FSCK_BIN,
    TESSERA_KMOD,
    RESULTS_FILE,
) = sys.argv[1:24]

RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
NVME_RAW = os.path.join(VM_DIR, NVME_RAW_NAME)
BIOS_RAW = os.path.join(VM_DIR, BIOS_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "conditor-amd64-vm-serial.log")

GIB = 1024 * 1024 * 1024
MIB = 1024 * 1024
KIB = 1024
DISK_SIZE_BYTES = 6 * GIB  # >= 512 MiB ESP/boot + >= 4 GiB MIN_ROOT_BYTES + headroom

CROCKFORD_6X5_RE = re.compile(r"^[0-9A-HJKMNP-TV-Z]{5}(-[0-9A-HJKMNP-TV-Z]{5}){5}$")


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
                    return bytes(self.buf[start_pos : m.end()]), m.end()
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
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i : i + 16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")


def extract_json_block(text, begin_tok, end_tok):
    m = re.search(
        r"^" + re.escape(begin_tok) + r"\r?\n(.*?)\r?\n^" + re.escape(end_tok) + r"\r?$",
        text,
        re.S | re.M,
    )
    if not m:
        return None
    raw = m.group(1).replace("\r", "").strip()
    return json.loads(raw)


def write_evidence(name, content):
    with open(os.path.join(EVIDENCE_DIR, name), "w") as lf:
        lf.write(content)


rows = []
proc = None
poweroff_rc = -1

# Stage stripped x86_64-unknown-freebsd binaries, unstripped tessera_fs.ko,
# rc.d script, and atrium.devfs.rules into a VirtIO stage tar on the host.
try:
    with tempfile.TemporaryDirectory(prefix="conditor-amd64-stage-") as td:
        bin_map = [
            ("conditord", CONDITORD_BIN),
            ("atrium-install-tui", INSTALL_TUI_BIN),
            ("atrium-oobe", OOBE_BIN),
            ("arcad", ARCAD_BIN),
            ("arca-probe", ARCA_PROBE_BIN),
            ("atrium-tpm", ATRIUM_TPM_BIN),
            ("mkfs-tessera", MKFS_TESSERA_BIN),
            ("tessera-fsck", TESSERA_FSCK_BIN),
        ]
        with tarfile.open(STAGE_TAR, "w") as tf:
            for arcname, hostpath in bin_map:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
                os.chmod(dst, 0o755)
                tf.add(dst, arcname=arcname)

            # NEVER strip kernel modules (.ko).
            tf.add(TESSERA_KMOD, arcname="tessera_fs.ko")
            tf.add(
                os.path.join(ROOT, "atrium-oobe/etc/rc.d/atrium-gpu-trial"),
                arcname="etc/rc.d/atrium-gpu-trial",
            )
            tf.add(
                os.path.join(ROOT, "etc/atrium.devfs.rules"),
                arcname="etc/atrium.devfs.rules",
            )

    sz = os.path.getsize(STAGE_TAR)
    pad = (4096 - (sz % 4096)) % 4096
    if pad:
        with open(STAGE_TAR, "ab") as f:
            f.write(b"\0" * pad)

    # Create disposable 6 GiB sparse blank NVMe & BIOS target disks + private TPM state dir.
    with open(NVME_RAW, "wb") as f:
        f.truncate(DISK_SIZE_BYTES)
    with open(BIOS_RAW, "wb") as f:
        f.truncate(DISK_SIZE_BYTES)
    os.makedirs(TPM_STATE_DIR, mode=0o700, exist_ok=True)
    os.chmod(TPM_STATE_DIR, 0o700)

    rows.append((
        "host_fixtures_and_stage_tar",
        0,
        f"nvme=6GiB sparse, bios=6GiB sparse, tpm_state=0700, stage_tar={os.path.getsize(STAGE_TAR)}B",
    ))
except Exception as exc:
    rows.append(("host_fixtures_and_stage_tar", 1, str(exc)))
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    shutil.rmtree(TPM_STATE_DIR, ignore_errors=True)
    for dname in (NVME_RAW_NAME, BIOS_RAW_NAME):
        if os.path.exists(os.path.join(VM_DIR, dname)):
            subprocess.run(
                ["python3", os.path.join(ROOT, "scripts/disposable-vm-cleanup.py"), VM_DIR, dname],
                check=False,
            )
    raise

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
try:
    if platform.system() == "Darwin":
        subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    else:
        subprocess.run(["cp", "--reflink=auto", "--sparse=always", BASE_RAW, RUN_RAW], check=True)

    vmm_cmd = [VAAHANA, "x86-sys"]
    if platform.system() == "Linux" and platform.machine() == "x86_64":
        vmm_cmd += ["--accel", os.environ.get("VAAHANA_ACCEL", "auto")]
    vmm_cmd += [
        "--firmware",
        UEFI_X86,
        "--pci",
        "--smp",
        "4",
        "--mem",
        "4G",
        "--serial",
        "stdio",
        "--net",
        "--net-restrict",
        "--tpm-state",
        TPM_STATE_DIR,
        "--disk",
        RUN_RAW,
        "--disk",
        f"{STAGE_TAR},ro",
        "--disk",
        BIOS_RAW,
        "--nvme",
        NVME_RAW,
    ]

    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(
            vmm_cmd,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
        )
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 90, start_pos=p)

        GATE_DIR = "/root/conditor-amd64-gate"
        RUN_DIR = f"{GATE_DIR}/run"
        PAYLOAD_DIR = f"{GATE_DIR}/payload"
        SOCK = "/atrium/sockets/installer/conditord.sock"
        MARKER = "/etc/atrium/live-media.marker"
        OOBE_EXTRACTED = f"{RUN_DIR}/oobe-pending-from-nda0.toml"

        # ── Suite 1: Guest staging, amd64 boot, /dev/tpm0, NVMe nda0, tessera_fs.ko ──
        prep_cmd = (
            f"rm -rf {GATE_DIR}; mkdir -m 0700 -p {GATE_DIR} {RUN_DIR} {PAYLOAD_DIR} "
            f"{GATE_DIR}/mnt-target {GATE_DIR}/mnt-esp {GATE_DIR}/mnt-boot && "
            f"tar xf /dev/vtbd1 -C {GATE_DIR} && "
            f"mkdir -p /usr/local/bin /etc/atrium /atrium/sockets/installer && "
            f"install -m 0755 {GATE_DIR}/mkfs-tessera /usr/local/bin/mkfs-tessera && "
            f"install -m 0755 {GATE_DIR}/tessera-fsck /usr/local/bin/tessera-fsck && "
            f"install -m 0755 {GATE_DIR}/atrium-oobe /usr/local/bin/atrium-oobe && "
            f"install -m 0755 {GATE_DIR}/arcad /usr/local/bin/arcad && "
            f"install -m 0755 {GATE_DIR}/arca-probe /usr/local/bin/arca-probe && "
            f"install -m 0755 {GATE_DIR}/atrium-tpm /usr/local/bin/atrium-tpm && "
            f"pw groupshow _installer >/dev/null 2>&1 || pw groupadd _installer; "
            f"pw usershow _installer >/dev/null 2>&1 || pw useradd _installer -g _installer -d /nonexistent -s /usr/sbin/nologin; "
            f"printf 'mode=live-installer\\narch=amd64\\n' > {MARKER} && cp {MARKER} /etc/atrium/live-media && "
            f"if [ ! -f /boot/loader.efi ]; then "
            f"  for cand in /boot/loader_lua.efi /boot/boot1.efi; do "
            f"    if [ -f \"$cand\" ]; then cp \"$cand\" /boot/loader.efi; break; fi; "
            f"  done; "
            f"fi; "
            f"mkdir -m 0755 -p {RUN_DIR}/ptree/boot/kernel {RUN_DIR}/ptree/etc/atrium "
            f"{RUN_DIR}/ptree/etc/rc.d {RUN_DIR}/ptree/usr/local/bin {RUN_DIR}/ptree/var/db/atrium && "
            f"ko=$(ls /boot/kernel/*.ko 2>/dev/null | head -1); "
            f"if [ -n \"$ko\" ]; then cp \"$ko\" {RUN_DIR}/ptree/boot/kernel/; fi; "
            f"printf 'conditor-amd64-gate-payload-v1\\n' > {RUN_DIR}/ptree/etc/atrium/release-marker && "
            f"cp {GATE_DIR}/etc/rc.d/atrium-gpu-trial {RUN_DIR}/ptree/etc/rc.d/atrium-gpu-trial && "
            f"cp {GATE_DIR}/atrium-oobe {RUN_DIR}/ptree/usr/local/bin/atrium-oobe && "
            f"tar -cf {PAYLOAD_DIR}/base-test.tar -C {RUN_DIR}/ptree . && "
            f"psha=$(sha256 -q {PAYLOAD_DIR}/base-test.tar) && "
            f"printf '%s  base-test.tar\\n' \"$psha\" > {PAYLOAD_DIR}/MANIFEST.sha256 && "
            f"kldstat -q -n tessera_fs || kldload {GATE_DIR}/tessera_fs.ko || kldload tessera_fs || true; "
            f"arch_val=$(uname -m); "
            f"tpm_dev=0; test -c /dev/tpm0 && tpm_dev=1; "
            f"/usr/local/bin/atrium-tpm probe > {RUN_DIR}/tpm-probe.txt 2>&1; tpm_probe_rc=$?; "
            f"cat {RUN_DIR}/tpm-probe.txt; "
            f"nvme_dev=0; test -c /dev/nda0 && nvme_dev=1; "
            f"tess_ok=0; kldstat -q -n tessera_fs && tess_ok=1; "
            f"lsha=$(sha256 -q /boot/loader.efi 2>/dev/null || echo MISSING); "
            f"printf '\\nBOOT_CHK ARCH=%s TPM_DEV=%s TPM_PROBE_RC=%s NVME_DEV=%s TESSERA=%s LOADER_SHA=%s\\n' "
            f"\"$arch_val\" \"$tpm_dev\" \"$tpm_probe_rc\" \"$nvme_dev\" \"$tess_ok\" \"$lsha\""
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 240)
        write_evidence("guest_prep_and_boot.log", prep_out)
        m_boot = re.search(
            r"^BOOT_CHK ARCH=(\S+) TPM_DEV=(\d+) TPM_PROBE_RC=(\d+) NVME_DEV=(\d+) TESSERA=(\d+) LOADER_SHA=([0-9a-fA-F]+)\r?$",
            prep_out,
            re.M,
        )
        guest_loader_sha = m_boot.group(6).lower() if m_boot else ""
        boot_ok = bool(
            m_boot
            and m_boot.group(1) == "amd64"
            and m_boot.group(2) == "1"
            and m_boot.group(3) == "0"
            and m_boot.group(4) == "1"
            and m_boot.group(5) == "1"
            and len(guest_loader_sha) == 64
        )
        rows.append((
            "guest_amd64_boot_tpm_nvme_tessera",
            0 if boot_ok else 1,
            m_boot.group(0) if m_boot else f"amd64 boot/tpm/nvme/tessera prep failed: {prep_out[-240:]}",
        ))

        # ── Suite 1: conditord startup + socket permissions + --status ──
        start_cmd = (
            f"daemon -f -o {RUN_DIR}/conditord.log {GATE_DIR}/conditord "
            f"--socket {SOCK} --live-marker {MARKER} </dev/null; "
            f"i=0; while [ $i -lt 30 ] && [ ! -S {SOCK} ]; do sleep 1; i=$((i+1)); done; "
            f"if [ ! -S {SOCK} ]; then printf '\\nCONDITORD_OK=0\\n'; cat {RUN_DIR}/conditord.log; else "
            f"  smode=$(stat -f %Lp {SOCK}); sgrp=$(stat -f %Sg {SOCK}); "
            f"  {GATE_DIR}/atrium-install-tui --socket {SOCK} --status > {RUN_DIR}/status.txt 2>&1; "
            f"  src=$?; printf '\\nCONDITORD_OK=1 MODE=%s GRP=%s STATUS_RC=%s\\n' \"$smode\" \"$sgrp\" \"$src\"; "
            f"  cat {RUN_DIR}/status.txt; "
            f"fi"
        )
        start_out = send_cmd(proc, reader, start_cmd, "CONDITORD", 90)
        write_evidence("guest_conditord_start.log", start_out)
        m_cd = re.search(r"^CONDITORD_OK=1 MODE=(\d+) GRP=(\S+) STATUS_RC=0\r?$", start_out, re.M)
        cd_ok = bool(m_cd and m_cd.group(1) == "660" and m_cd.group(2) == "_installer")
        rows.append((
            "guest_conditord_start",
            0 if cd_ok else 1,
            m_cd.group(0) if m_cd else f"conditord start/socket check failed: {start_out[-200:]}",
        ))

        # ── Suite 1: atrium-install-tui --probe --json (amd64/x86_64, UEFI, TPM Tier M) ──
        probe_cmd = (
            f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --probe > {RUN_DIR}/probe.txt 2>&1; "
            f"ptrc=$?; printf '\\nPROBE_TXT_RC=%s\\n' \"$ptrc\"; cat {RUN_DIR}/probe.txt; "
            f"printf '\\n__PROBE_JSON_BEGIN__\\n'; "
            f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --probe --json; "
            f"prc=$?; printf '\\n__PROBE_JSON_END__\\nPROBE_JSON_RC=%s\\n' \"$prc\""
        )
        probe_out = send_cmd(proc, reader, probe_cmd, "PROBE", 90)
        write_evidence("guest_tui_probe.log", probe_out)
        probe_ok = False
        probe_note = "probe JSON parse failed"
        try:
            m_prc = re.search(r"^PROBE_JSON_RC=(\d+)\r?$", probe_out, re.M)
            hw = extract_json_block(probe_out, "__PROBE_JSON_BEGIN__", "__PROBE_JSON_END__")
            arch_got = hw.get("arch") if isinstance(hw, dict) else None
            fw = hw.get("firmware", {}) if isinstance(hw, dict) else {}
            tpm = hw.get("tpm", {}) if isinstance(hw, dict) else {}
            if (
                m_prc
                and m_prc.group(1) == "0"
                and isinstance(hw, dict)
                and arch_got in ("x86_64", "amd64")
                and fw.get("boot_method") == "Uefi"
                and tpm.get("present") is True
                and tpm.get("tier") == "M"
                and int(hw.get("cpu_cores", 0)) >= 1
                and int(hw.get("ram_bytes", 0)) > 0
            ):
                probe_ok = True
                probe_note = (
                    f"arch={arch_got} UEFI tpm.present=true tpm.tier=M "
                    f"iface={tpm.get('interface')} cpu={hw.get('cpu_cores')}c "
                    f"ram={int(hw.get('ram_bytes', 0)) // MIB}MiB"
                )
            else:
                probe_note = f"unexpected probe payload: arch={arch_got} fw={fw} tpm={tpm}"
        except Exception as exc:
            probe_note = f"probe JSON error: {exc}"
        rows.append(("guest_tui_probe_amd64_tpm", 0 if probe_ok else 1, probe_note))

        # ── Suite 1: --list-disks --json (live vtbd0 blocked, nda0 & vtbd2 Empty 6 GiB) ──
        disks_cmd = (
            f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --list-disks > {RUN_DIR}/disks.txt 2>&1; "
            f"cat {RUN_DIR}/disks.txt; "
            f"printf '\\n__DISKS_JSON_BEGIN__\\n'; "
            f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --list-disks --json; "
            f"drc=$?; printf '\\n__DISKS_JSON_END__\\nDISKS_JSON_RC=%s\\n' \"$drc\""
        )
        disks_out = send_cmd(proc, reader, disks_cmd, "DISKS", 90)
        write_evidence("guest_list_disks.log", disks_out)

        live_dev = None
        live_reason = None
        nvme_dev = None
        bios_dev = None
        disks_ok = False
        disks_note = "failed to parse --list-disks --json"
        try:
            m_drc = re.search(r"^DISKS_JSON_RC=(\d+)\r?$", disks_out, re.M)
            dlist = extract_json_block(disks_out, "__DISKS_JSON_BEGIN__", "__DISKS_JSON_END__")
            for d in dlist.get("disks", []):
                ident = d.get("identity", {})
                dev = ident.get("dev_node", "")
                size_b = int(ident.get("size_bytes", 0))
                reason = d.get("blocked_reason")
                tkind = d.get("table_kind")
                if reason is not None:
                    if reason == "LiveMedia" or (isinstance(reason, dict) and "ActiveMount" in reason):
                        if live_dev is None or dev == "vtbd0":
                            live_dev = dev
                            live_reason = reason
                elif tkind == "Empty" and size_b == DISK_SIZE_BYTES:
                    if dev == "nda0":
                        nvme_dev = dev
                    elif dev == "vtbd2" or (bios_dev is None and dev.startswith("vtbd")):
                        bios_dev = dev

            if m_drc and m_drc.group(1) == "0" and live_dev and nvme_dev == "nda0" and bios_dev:
                disks_ok = True
                disks_note = (
                    f"live={live_dev} (blocked={live_reason}), "
                    f"nvme={nvme_dev} (Empty 6GiB), bios={bios_dev} (Empty 6GiB)"
                )
            else:
                disks_note = f"missing expected disks: live={live_dev} nvme={nvme_dev} bios={bios_dev}"
        except Exception as exc:
            disks_note = f"list-disks parse error: {exc}"
        rows.append(("guest_list_disks_nvme_and_bios", 0 if disks_ok else 1, disks_note))

        # ── Suite 1: Live-root install hard-block (rc=1) ──
        block_dev = live_dev or "vtbd0"
        live_plan = json.dumps({
            "target_disk": block_dev,
            "strategy": {"mode": "guided-uefi"},
            "username": "atrium",
            "full_name": "Atrium AMD64 Gate",
            "hostname": "atrium-amd64-gate",
            "timezone": "UTC",
            "keymap": "us",
            "payload_source": PAYLOAD_DIR,
            "confirmation_phrase": f"ERASE {block_dev}",
        })
        live_b64 = base64.b64encode(live_plan.encode()).decode()
        block_cmd = (
            f"printf '%s' '{live_b64}' | b64decode -r > {RUN_DIR}/plan-live.json && "
            f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --unattended {RUN_DIR}/plan-live.json "
            f"> {RUN_DIR}/block-live.log 2>&1; brc=$?; printf '\\nBLOCK_RC=%s\\n' \"$brc\"; cat {RUN_DIR}/block-live.log"
        )
        block_out = send_cmd(proc, reader, block_cmd, "BLOCKLIVE", 60)
        write_evidence("guest_live_disk_hard_block.log", block_out)
        m_blk = re.search(r"^BLOCK_RC=(\d+)\r?$", block_out, re.M)
        blk_ok = bool(
            m_blk
            and m_blk.group(1) == "1"
            and re.search(r"blocked|LiveMedia|ActiveMount", block_out, re.I)
        )
        rows.append((
            "guest_live_disk_hard_block",
            0 if blk_ok else 1,
            f"target={block_dev} refused (rc={m_blk.group(1) if m_blk else '?'})",
        ))

        # ── Suite 2: 100% Offline NVMe nda0 Guided Erase Install (--net-restrict) ──
        oobe_extracted = False
        if nvme_dev:
            nvme_plan = json.dumps({
                "target_disk": nvme_dev,
                "strategy": {"mode": "guided-uefi"},
                "username": "atrium",
                "full_name": "Atrium AMD64 Gate",
                "hostname": "atrium-amd64-gate",
                "timezone": "UTC",
                "keymap": "us",
                "enable_gpu_trial": True,
                "payload_source": PAYLOAD_DIR,
                "confirmation_phrase": f"ERASE {nvme_dev}",
            })
            nvme_b64 = base64.b64encode(nvme_plan.encode()).decode()
            nvme_cmd = (
                f"printf '%s' '{nvme_b64}' | b64decode -r > {RUN_DIR}/plan-nvme.json && "
                f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --unattended {RUN_DIR}/plan-nvme.json "
                f"> {RUN_DIR}/nvme-install.log 2>&1; nrc=$?; printf '\\nNVME_RC=%s\\n' \"$nrc\"; cat {RUN_DIR}/nvme-install.log"
            )
            nvme_out = send_cmd(proc, reader, nvme_cmd, "NVMEINST", 360)
            write_evidence("guest_nvme_offline_install.log", nvme_out)
            m_nv = re.search(r"^NVME_RC=(\d+)\r?$", nvme_out, re.M)
            nv_ok = bool(m_nv and m_nv.group(1) == "0" and "100%" in nvme_out)
            rows.append((
                "guest_nvme_offline_guided_install",
                0 if nv_ok else 1,
                f"target={nvme_dev} (--net-restrict offline) rc={m_nv.group(1) if m_nv else '?'}",
            ))

            # Verify GPT (>= 512 MiB ESP + atrium-<8hex> root) + offline tessera-fsck.
            fsck_cmd = (
                f"gpart show -l {nvme_dev}; "
                f"esp_bytes=$(diskinfo /dev/{nvme_dev}p1 2>/dev/null | awk '{{print $3}}' || echo 0); "
                f"lbl=$(gpart list {nvme_dev} | awk '/^[[:space:]]*label:/ {{print $2}}' | grep -E '^atrium-[0-9a-f]{{8}}$' | head -1); "
                f"/usr/local/bin/tessera-fsck /dev/{nvme_dev}p2 > {RUN_DIR}/fsck-nvme.log 2>&1; "
                f"frc=$?; cat {RUN_DIR}/fsck-nvme.log; "
                f"printf '\\nNVME_GPT ESP_BYTES=%s ROOT_LBL=%s FSCK_RC=%s\\n' \"${{esp_bytes:-0}}\" \"${{lbl:-NONE}}\" \"$frc\""
            )
            fsck_out = send_cmd(proc, reader, fsck_cmd, "NVMEFSCK", 120)
            write_evidence("guest_nvme_gpt_fsck.log", fsck_out)
            m_fs = re.search(
                r"^NVME_GPT ESP_BYTES=(\d+) ROOT_LBL=(atrium-[0-9a-f]{8}) FSCK_RC=(\d+)\r?$",
                fsck_out,
                re.M,
            )
            fs_ok = bool(m_fs and int(m_fs.group(1)) >= 512 * MIB and m_fs.group(3) == "0")
            rows.append((
                "guest_nvme_gpt_and_fsck",
                0 if fs_ok else 1,
                m_fs.group(0) if m_fs else "NVMe GPT/fsck verification failed",
            ))

            # Verify mounted Tessera root contents & copy oobe-pending.toml out for Suite 4.
            root_chk_cmd = (
                f"rm -f {OOBE_EXTRACTED}; "
                f"mount -t tessera -o ro /dev/{nvme_dev}p2 {GATE_DIR}/mnt-target && ("
                f"  rmode=$(stat -f %Lp {GATE_DIR}/mnt-target); "
                f"  fstab_tess=$(grep -c 'tessera' {GATE_DIR}/mnt-target/etc/fstab || true); "
                f"  fstab_swap=$(grep -Ev '^#' {GATE_DIR}/mnt-target/etc/fstab | grep -cw 'swap' || true); "
                f"  rc_dump=$(grep -c '^dumpdev=\"NO\"$' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                f"  rc_zram=$(grep -c '^atrium_zram_enable=\"YES\"$' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                f"  rc_gpu=$(grep -c '^atrium_gpu_trial_enable=\"YES\"$' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                f"  rc_cond=$(grep -c 'conditord' {GATE_DIR}/mnt-target/etc/rc.conf || true); "
                f"  hw_safe=$(grep -c 'safe_driver = \"atrium_bootfb\"' {GATE_DIR}/mnt-target/etc/atrium/hardware.toml || true); "
                f"  hw_tpm=$(grep -c 'tpm_tier_detected = \"M\"' {GATE_DIR}/mnt-target/etc/atrium/hardware.toml || true); "
                f"  oo_mode=$(stat -f %Lp {GATE_DIR}/mnt-target/var/db/atrium/oobe-pending.toml 2>/dev/null || echo 0); "
                f"  oo_tpm=$(grep -c '^tpm_tier_detected = \"M\"$' {GATE_DIR}/mnt-target/var/db/atrium/oobe-pending.toml || true); "
                f"  oo_usr=$(grep -c '^username = \"atrium\"$' {GATE_DIR}/mnt-target/var/db/atrium/oobe-pending.toml || true); "
                f"  pay_ok=$(grep -c 'conditor-amd64-gate-payload-v1' {GATE_DIR}/mnt-target/etc/atrium/release-marker || true); "
                f"  oo_cp=0; cp {GATE_DIR}/mnt-target/var/db/atrium/oobe-pending.toml {OOBE_EXTRACTED} && chmod 0600 {OOBE_EXTRACTED} && oo_cp=1; "
                f"  printf '\\nNVME_ROOT mode=%s ft=%s fs=%s rd=%s rz=%s rg=%s rc=%s hws=%s hwt=%s oom=%s oot=%s oou=%s pay=%s oocp=%s\\n' "
                f"    \"$rmode\" \"$fstab_tess\" \"$fstab_swap\" \"$rc_dump\" \"$rc_zram\" \"$rc_gpu\" \"$rc_cond\" "
                f"    \"$hw_safe\" \"$hw_tpm\" \"$oo_mode\" \"$oo_tpm\" \"$oo_usr\" \"$pay_ok\" \"$oo_cp\""
                f"); umount {GATE_DIR}/mnt-target || true"
            )
            rchk_out = send_cmd(proc, reader, root_chk_cmd, "NVMEROOT", 90)
            write_evidence("guest_nvme_root_contents.log", rchk_out)
            m_rc = re.search(
                r"^NVME_ROOT mode=(\d+) ft=(\d+) fs=(\d+) rd=(\d+) rz=(\d+) rg=(\d+) rc=(\d+) "
                r"hws=(\d+) hwt=(\d+) oom=(\d+) oot=(\d+) oou=(\d+) pay=(\d+) oocp=(\d+)\r?$",
                rchk_out,
                re.M,
            )
            rchk_ok = bool(
                m_rc
                and m_rc.group(1) == "755"
                and int(m_rc.group(2)) >= 1
                and m_rc.group(3) == "0"
                and m_rc.group(4) == "1"
                and m_rc.group(5) == "1"
                and m_rc.group(6) == "1"
                and m_rc.group(7) == "0"
                and m_rc.group(8) == "1"
                and m_rc.group(9) == "1"
                and m_rc.group(10) == "600"
                and m_rc.group(11) == "1"
                and m_rc.group(12) == "1"
                and m_rc.group(13) == "1"
                and m_rc.group(14) == "1"
            )
            oobe_extracted = bool(m_rc and m_rc.group(14) == "1")
            rows.append((
                "guest_nvme_root_contents_and_oobe_handoff",
                0 if rchk_ok else 1,
                m_rc.group(0) if m_rc else "NVMe Tessera root verification failed",
            ))

            # Verify atomic ESP staging (\EFI\atrium\loader.efi + \EFI\BOOT\BOOTX64.EFI, TMPS=0).
            esp_chk_cmd = (
                f"mount -t msdosfs -o ro /dev/{nvme_dev}p1 {GATE_DIR}/mnt-esp && ("
                f"  asha=$(sha256 -q {GATE_DIR}/mnt-esp/EFI/atrium/loader.efi 2>/dev/null || echo MISSING); "
                f"  fsha=$(sha256 -q {GATE_DIR}/mnt-esp/EFI/BOOT/BOOTX64.EFI 2>/dev/null || echo MISSING); "
                f"  tmps=$(find {GATE_DIR}/mnt-esp -name '*.tmp' | wc -l | tr -d ' '); "
                f"  printf '\\nNVME_ESP ATRIUM=%s FALLBACK=%s TMPS=%s\\n' \"$asha\" \"$fsha\" \"$tmps\""
                f"); umount {GATE_DIR}/mnt-esp || true"
            )
            esp_out = send_cmd(proc, reader, esp_chk_cmd, "NVMEESP", 60)
            write_evidence("guest_nvme_esp.log", esp_out)
            m_esp = re.search(
                r"^NVME_ESP ATRIUM=([0-9a-fA-F]+) FALLBACK=([0-9a-fA-F]+) TMPS=(\d+)\r?$",
                esp_out,
                re.M,
            )
            esp_ok = bool(
                m_esp
                and m_esp.group(1).lower() == guest_loader_sha
                and m_esp.group(2).lower() == guest_loader_sha
                and m_esp.group(3) == "0"
            )
            rows.append((
                "guest_nvme_esp_atomic_x64",
                0 if esp_ok else 1,
                m_esp.group(0) if m_esp else "NVMe x64 ESP atomic staging check failed",
            ))
        else:
            for lbl in (
                "guest_nvme_offline_guided_install",
                "guest_nvme_gpt_and_fsck",
                "guest_nvme_root_contents_and_oobe_handoff",
                "guest_nvme_esp_atomic_x64",
            ):
                rows.append((lbl, 1, "skipped because NVMe nda0 target disk was not detected"))

        # ── Suite 3: Legacy BIOS+GPT & BIOS+MBR On-Disk Layout Verification on target-bios.raw ──
        if bios_dev:
            # 3A: Legacy BIOS + GPT with set_active_pmbr=true
            bios_gpt_plan = json.dumps({
                "target_disk": bios_dev,
                "strategy": {"mode": "guided-bios-gpt", "set_active_pmbr": True},
                "username": "atrium",
                "full_name": "Atrium BIOS GPT",
                "hostname": "atrium-bios-gpt",
                "timezone": "UTC",
                "keymap": "us",
                "enable_gpu_trial": True,
                "payload_source": PAYLOAD_DIR,
                "confirmation_phrase": f"ERASE {bios_dev}",
            })
            bgpt_b64 = base64.b64encode(bios_gpt_plan.encode()).decode()
            bgpt_cmd = (
                f"printf '%s' '{bgpt_b64}' | b64decode -r > {RUN_DIR}/plan-bios-gpt.json && "
                f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --unattended {RUN_DIR}/plan-bios-gpt.json "
                f"> {RUN_DIR}/bios-gpt-install.log 2>&1; grc=$?; printf '\\nBIOS_GPT_RC=%s\\n' \"$grc\"; cat {RUN_DIR}/bios-gpt-install.log"
            )
            bgpt_out = send_cmd(proc, reader, bgpt_cmd, "BIOSGPT", 360)
            write_evidence("guest_bios_gpt_install.log", bgpt_out)
            m_bg = re.search(r"^BIOS_GPT_RC=(\d+)\r?$", bgpt_out, re.M)
            bg_ok = bool(m_bg and m_bg.group(1) == "0" and "100%" in bgpt_out)
            rows.append((
                "guest_bios_gpt_install",
                0 if bg_ok else 1,
                f"target={bios_dev} guided-bios-gpt rc={m_bg.group(1) if m_bg else '?'}",
            ))

            bgpt_chk_cmd = (
                f"gpart show -l {bios_dev}; gpart show {bios_dev}; "
                f"p1_type=$(gpart list {bios_dev} | awk '/Name: {bios_dev}p1$/{{f=1}} f&&/^[[:space:]]*type:/{{print $2; exit}}'); "
                f"p1_bytes=$(diskinfo /dev/{bios_dev}p1 2>/dev/null | awk '{{print $3}}' || echo 0); "
                f"p2_type=$(gpart list {bios_dev} | awk '/Name: {bios_dev}p2$/{{f=1}} f&&/^[[:space:]]*type:/{{print $2; exit}}'); "
                f"p2_bytes=$(diskinfo /dev/{bios_dev}p2 2>/dev/null | awk '{{print $3}}' || echo 0); "
                f"lbl=$(gpart list {bios_dev} | awk '/^[[:space:]]*label:/ {{print $2}}' | grep -E '^atrium-[0-9a-f]{{8}}$' | head -1); "
                f"/usr/local/bin/tessera-fsck /dev/{bios_dev}p3 > {RUN_DIR}/fsck-bios-gpt.log 2>&1; "
                f"frc=$?; cat {RUN_DIR}/fsck-bios-gpt.log; "
                f"lc_ok=0; "
                f"if mount -t ufs -o ro /dev/{bios_dev}p2 {GATE_DIR}/mnt-boot; then "
                f"  cat {GATE_DIR}/mnt-boot/loader.conf 2>/dev/null || true; "
                f"  grep -Fq \"vfs.root.mountfrom=\\\"tessera:/dev/gpt/$lbl\\\"\" {GATE_DIR}/mnt-boot/loader.conf 2>/dev/null && lc_ok=1; "
                f"  umount {GATE_DIR}/mnt-boot || true; "
                f"fi; "
                f"pmbr_nz=$(dd if=/dev/{bios_dev} bs=512 count=1 2>/dev/null | dd bs=440 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n0' | wc -c | tr -d ' '); "
                f"gptboot_nz=$(dd if=/dev/{bios_dev}p1 bs=4096 count=2 2>/dev/null | od -An -tx1 | tr -d ' \\n0' | wc -c | tr -d ' '); "
                f"pmbr_act=$(dd if=/dev/{bios_dev} bs=512 count=1 2>/dev/null | dd bs=1 skip=446 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n'); "
                f"printf '\\nBIOS_GPT_CHK p1t=%s p1b=%s p2t=%s p2b=%s lbl=%s fsck=%s lc=%s pmbr_nz=%s gptboot_nz=%s pmbr_act=%s\\n' "
                f"\"${{p1_type:-NONE}}\" \"${{p1_bytes:-0}}\" \"${{p2_type:-NONE}}\" \"${{p2_bytes:-0}}\" \"${{lbl:-NONE}}\" \"$frc\" \"$lc_ok\" \"${{pmbr_nz:-0}}\" \"${{gptboot_nz:-0}}\" \"${{pmbr_act:-00}}\""
            )
            bgpt_chk_out = send_cmd(proc, reader, bgpt_chk_cmd, "BIOSGPTCHK", 120)
            write_evidence("guest_bios_gpt_layout.log", bgpt_chk_out)
            m_bgc = re.search(
                r"^BIOS_GPT_CHK p1t=(\S+) p1b=(\d+) p2t=(\S+) p2b=(\d+) lbl=(atrium-[0-9a-f]{8}) "
                r"fsck=(\d+) lc=(\d+) pmbr_nz=(\d+) gptboot_nz=(\d+) pmbr_act=([0-9a-fA-F]+)\r?$",
                bgpt_chk_out,
                re.M,
            )
            bgc_ok = bool(
                m_bgc
                and m_bgc.group(1) == "freebsd-boot"
                and int(m_bgc.group(2)) == 512 * KIB
                and m_bgc.group(3) == "freebsd-ufs"
                and int(m_bgc.group(4)) >= 512 * MIB
                and m_bgc.group(6) == "0"
                and m_bgc.group(7) == "1"
                and int(m_bgc.group(8)) > 0
                and int(m_bgc.group(9)) > 0
            )
            rows.append((
                "guest_bios_gpt_layout_fsck_bootcode",
                0 if bgc_ok else 1,
                m_bgc.group(0) if m_bgc else "BIOS+GPT on-disk layout/fsck/bootcode check failed",
            ))

            # 3B: Legacy BIOS + MBR on the same target-bios.raw
            bios_mbr_plan = json.dumps({
                "target_disk": bios_dev,
                "strategy": {"mode": "guided-bios-mbr"},
                "username": "atrium",
                "full_name": "Atrium BIOS MBR",
                "hostname": "atrium-bios-mbr",
                "timezone": "UTC",
                "keymap": "us",
                "enable_gpu_trial": True,
                "payload_source": PAYLOAD_DIR,
                "confirmation_phrase": f"ERASE {bios_dev}",
            })
            bmbr_b64 = base64.b64encode(bios_mbr_plan.encode()).decode()
            bmbr_cmd = (
                f"printf '%s' '{bmbr_b64}' | b64decode -r > {RUN_DIR}/plan-bios-mbr.json && "
                f"{GATE_DIR}/atrium-install-tui --socket {SOCK} --unattended {RUN_DIR}/plan-bios-mbr.json "
                f"> {RUN_DIR}/bios-mbr-install.log 2>&1; mrc=$?; printf '\\nBIOS_MBR_RC=%s\\n' \"$mrc\"; cat {RUN_DIR}/bios-mbr-install.log"
            )
            bmbr_out = send_cmd(proc, reader, bmbr_cmd, "BIOSMBR", 360)
            write_evidence("guest_bios_mbr_install.log", bmbr_out)
            m_bm = re.search(r"^BIOS_MBR_RC=(\d+)\r?$", bmbr_out, re.M)
            bm_ok = bool(m_bm and m_bm.group(1) == "0" and "100%" in bmbr_out)
            rows.append((
                "guest_bios_mbr_install",
                0 if bm_ok else 1,
                f"target={bios_dev} guided-bios-mbr rc={m_bm.group(1) if m_bm else '?'}",
            ))

            bmbr_chk_cmd = (
                f"gpart show {bios_dev}; gpart show {bios_dev}s1; "
                f"mbr_scheme=$(gpart list {bios_dev} | awk '/^[[:space:]]*scheme:/{{print $2; exit}}'); "
                f"s1_active=$(gpart show {bios_dev} | grep -Ec 'freebsd[[:space:]]+\\[active\\]' || true); "
                f"mbr_flag=$(dd if=/dev/{bios_dev} bs=512 count=1 2>/dev/null | dd bs=1 skip=446 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n'); "
                f"mbr_type=$(dd if=/dev/{bios_dev} bs=512 count=1 2>/dev/null | dd bs=1 skip=450 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n'); "
                f"bsd_scheme=$(gpart list {bios_dev}s1 | awk '/^[[:space:]]*scheme:/{{print $2; exit}}'); "
                f"s1a_bytes=$(diskinfo /dev/{bios_dev}s1a 2>/dev/null | awk '{{print $3}}' || echo 0); "
                f"/usr/local/bin/tessera-fsck /dev/{bios_dev}s1d > {RUN_DIR}/fsck-bios-mbr.log 2>&1; "
                f"frc=$?; cat {RUN_DIR}/fsck-bios-mbr.log; "
                f"lc_ok=0; "
                f"if mount -t ufs -o ro /dev/{bios_dev}s1a {GATE_DIR}/mnt-boot; then "
                f"  cat {GATE_DIR}/mnt-boot/loader.conf 2>/dev/null || true; "
                f"  grep -Fq 'vfs.root.mountfrom=\"tessera:/dev/{bios_dev}s1d\"' {GATE_DIR}/mnt-boot/loader.conf 2>/dev/null && lc_ok=1; "
                f"  umount {GATE_DIR}/mnt-boot || true; "
                f"fi; "
                f"mbr_nz=$(dd if=/dev/{bios_dev} bs=512 count=1 2>/dev/null | dd bs=440 count=1 2>/dev/null | od -An -tx1 | tr -d ' \\n0' | wc -c | tr -d ' '); "
                f"bsd_nz=$(dd if=/dev/{bios_dev}s1 bs=4096 count=2 2>/dev/null | od -An -tx1 | tr -d ' \\n0' | wc -c | tr -d ' '); "
                f"printf '\\nBIOS_MBR_CHK scheme=%s s1act=%s flag=%s type=%s bsd=%s s1ab=%s fsck=%s lc=%s mbr_nz=%s bsd_nz=%s\\n' "
                f"\"${{mbr_scheme:-NONE}}\" \"${{s1_active:-0}}\" \"${{mbr_flag:-00}}\" \"${{mbr_type:-00}}\" \"${{bsd_scheme:-NONE}}\" \"${{s1a_bytes:-0}}\" \"$frc\" \"$lc_ok\" \"${{mbr_nz:-0}}\" \"${{bsd_nz:-0}}\""
            )
            bmbr_chk_out = send_cmd(proc, reader, bmbr_chk_cmd, "BIOSMBRCHK", 120)
            write_evidence("guest_bios_mbr_layout.log", bmbr_chk_out)
            m_bmc = re.search(
                r"^BIOS_MBR_CHK scheme=(\S+) s1act=(\d+) flag=([0-9a-fA-F]+) type=([0-9a-fA-F]+) "
                r"bsd=(\S+) s1ab=(\d+) fsck=(\d+) lc=(\d+) mbr_nz=(\d+) bsd_nz=(\d+)\r?$",
                bmbr_chk_out,
                re.M,
            )
            bmc_ok = bool(
                m_bmc
                and m_bmc.group(1) == "MBR"
                and (int(m_bmc.group(2)) >= 1 or m_bmc.group(3).lower() == "80")
                and m_bmc.group(4).lower() == "a5"
                and m_bmc.group(5) == "BSD"
                and int(m_bmc.group(6)) >= 512 * MIB
                and m_bmc.group(7) == "0"
                and m_bmc.group(8) == "1"
                and int(m_bmc.group(9)) > 0
                and int(m_bmc.group(10)) > 0
            )
            rows.append((
                "guest_bios_mbr_layout_fsck_bootcode",
                0 if bmc_ok else 1,
                m_bmc.group(0) if m_bmc else "BIOS+MBR on-disk layout/fsck/bootcode check failed",
            ))
        else:
            for lbl in (
                "guest_bios_gpt_install",
                "guest_bios_gpt_layout_fsck_bootcode",
                "guest_bios_mbr_install",
                "guest_bios_mbr_layout_fsck_bootcode",
            ):
                rows.append((lbl, 1, "skipped because BIOS target disk (vtbd2) was not detected"))

        # Stop conditord cleanly once disk installation checks finish.
        send_cmd(proc, reader, "pkill -x conditord 2>/dev/null || true", "STOPCD", 15)

        # ── Suite 4: First-Boot OOBE Real TPM 2.0 Vault Sealing & 6x5 Crockford Recovery ──
        # Follow scripts/arca-tpm-vm-check.sh's proven devfs ruleset-32 + _arca/_ostiarius setup.
        ARCA_TMP = "/tmp/conditor-oobe-arca"
        ARCA_STATE = "/var/db/conditor-oobe-arca"
        ARCA_DEVFS = f"{ARCA_TMP}/devfs"
        ARCA_SOCK_DIR = f"{ARCA_TMP}/sock"
        ARCA_SOCK = f"{ARCA_SOCK_DIR}/arcad.sock"
        ARCA_LOG = f"{ARCA_TMP}/logs/arcad.log"
        ARCA_PID = f"{ARCA_TMP}/run/arcad.pid"
        ARCA_REG = f"{ARCA_TMP}/registry"
        OOBE_WORK = f"{ARCA_TMP}/oobe"
        PASS1 = "Atrium-Passcode-One-2026"
        PASS2 = "Atrium-Recovered-Two-2026"
        WRONG_PASS = "Wrong-Passcode-9999"

        arca_setup_cmd = (
            f"pw usershow _arca >/dev/null 2>&1 || pw useradd _arca -u 65020 -d /nonexistent -s /usr/sbin/nologin; "
            f"pw usershow _ostiarius >/dev/null 2>&1 || pw useradd _ostiarius -u 50093 -d /nonexistent -s /usr/sbin/nologin; "
            f"mkdir -p /usr/local/etc/atrium && "
            f"cp {GATE_DIR}/etc/atrium.devfs.rules /usr/local/etc/atrium/devfs.rules && "
            f"if ! grep -q '/usr/local/etc/atrium/devfs.rules' /etc/rc.conf 2>/dev/null; then "
            f"  sysrc devfs_rulesets+=' /usr/local/etc/atrium/devfs.rules' >/dev/null 2>&1 || true; "
            f"fi; "
            f"sh -c '. /etc/rc.subr; load_rc_config devfs; devfs_init_rulesets' >/dev/null 2>&1; "
            f"umount {ARCA_DEVFS} 2>/dev/null || true; "
            f"rm -rf {ARCA_TMP} {ARCA_STATE}; "
            f"mkdir -p {ARCA_DEVFS} {ARCA_SOCK_DIR} {ARCA_TMP}/logs {ARCA_TMP}/run {OOBE_WORK} {ARCA_STATE}; "
            f"chmod 0711 {ARCA_TMP}; chmod 0755 {ARCA_DEVFS} {ARCA_SOCK_DIR}; "
            f"chown _arca:_arca {ARCA_STATE} {ARCA_SOCK_DIR} {ARCA_TMP}/logs {ARCA_TMP}/run; "
            f"chmod 0700 {ARCA_STATE} {ARCA_TMP}/logs {ARCA_TMP}/run; "
            f"chown _ostiarius:_ostiarius {OOBE_WORK}; chmod 0700 {OOBE_WORK}; "
            f": > {ARCA_REG}; chmod 0644 {ARCA_REG}; "
            f"mount -t devfs devfs {ARCA_DEVFS} && devfs -m {ARCA_DEVFS} rule -s 32 applyset && "
            f"tpm_mode=$(stat -f '%Lp:%u' {ARCA_DEVFS}/tpm0 2>/dev/null || echo MISSING); "
            f"SHELL=/bin/sh su -m _arca -c \"ARCA_DIR='{ARCA_STATE}' ARCA_SOCKET='{ARCA_SOCK}' "
            f"ARCA_APP_REGISTRY='{ARCA_REG}' ARCA_SIGILLUM_SOCKET=none ARCA_VESTIBULUM_UID=50093 "
            f"ARCA_TPM_PATH='{ARCA_DEVFS}/tpm0' /usr/local/bin/arcad >'{ARCA_LOG}' 2>&1 & echo \\$! > '{ARCA_PID}'\"; "
            f"i=0; while [ $i -lt 40 ] && [ ! -S {ARCA_SOCK} ]; do sleep 0.25; i=$((i+1)); done; "
            f"sock_ok=0; test -S {ARCA_SOCK} && sock_ok=1; "
            f"mtpm=0; test -f {ARCA_STATE}/machine.tpm && mtpm=$(stat -f '%Lp' {ARCA_STATE}/machine.tpm); "
            f"tpin=0; test -f {ARCA_STATE}/tpm.pin && tpin=$(stat -f '%Lp' {ARCA_STATE}/tpm.pin); "
            f"mkey=0; test -e {ARCA_STATE}/machine.key && mkey=1; "
            f"cat {ARCA_LOG} 2>/dev/null || true; "
            f"printf '\\nARCA_START TPM_MODE=%s SOCK=%s MTPM=%s TPIN=%s MKEY=%s\\n' \"$tpm_mode\" \"$sock_ok\" \"$mtpm\" \"$tpin\" \"$mkey\""
        )
        arca_start_out = send_cmd(proc, reader, arca_setup_cmd, "ARCASTART", 90)
        write_evidence("guest_oobe_arcad_start.log", arca_start_out)
        m_as = re.search(
            r"^ARCA_START TPM_MODE=(\S+) SOCK=(\d+) MTPM=(\d+) TPIN=(\d+) MKEY=(\d+)\r?$",
            arca_start_out,
            re.M,
        )
        arca_ok = bool(
            m_as
            and m_as.group(1) == "600:65020"
            and m_as.group(2) == "1"
            and m_as.group(3) == "600"
            and m_as.group(4) == "600"
            and m_as.group(5) == "0"
        )
        rows.append((
            "guest_oobe_arcad_tpm_start",
            0 if arca_ok else 1,
            m_as.group(0) if m_as else f"arcad TPM startup failed: {arca_start_out[-240:]}",
        ))

        if arca_ok and oobe_extracted:
            # 4a: First-Boot OOBE CLI seals vault to TPM 2.0 & emits 0600 6x5 Crockford recovery code.
            seal_cmd = (
                f"cp {OOBE_EXTRACTED} {OOBE_WORK}/oobe-pending.toml && "
                f"printf '%s\\n' '{PASS1}' > {OOBE_WORK}/pass1.txt && "
                f"printf '%s\\n' '{PASS2}' > {OOBE_WORK}/pass2.txt && "
                f"chown _ostiarius:_ostiarius {OOBE_WORK}/oobe-pending.toml {OOBE_WORK}/pass1.txt {OOBE_WORK}/pass2.txt && "
                f"chmod 0600 {OOBE_WORK}/oobe-pending.toml {OOBE_WORK}/pass1.txt {OOBE_WORK}/pass2.txt && "
                f"rm -f {OOBE_WORK}/recovery.txt && "
                f"SHELL=/bin/sh su -m _ostiarius -c \"ARCA_SOCKET='{ARCA_SOCK}' /usr/local/bin/atrium-oobe --first-boot-cli "
                f"--oobe-file '{OOBE_WORK}/oobe-pending.toml' --passcode-file '{OOBE_WORK}/pass1.txt' "
                f"--recovery-out '{OOBE_WORK}/recovery.txt'\" > {RUN_DIR}/oobe-first-boot.log 2>&1; "
                f"fb_rc=$?; cat {RUN_DIR}/oobe-first-boot.log; "
                f"rec_mode=$(stat -f '%Lp' {OOBE_WORK}/recovery.txt 2>/dev/null || echo 0); "
                f"rec_val=$(tr -d '\\r\\n' < {OOBE_WORK}/recovery.txt 2>/dev/null || echo MISSING); "
                f"oobe_left=0; test -e {OOBE_WORK}/oobe-pending.toml && oobe_left=1; "
                f"utpm=$(stat -f '%Lp' {ARCA_STATE}/users/atrium/user.tpm 2>/dev/null || echo 0); "
                f"uhdr=$(dd if={ARCA_STATE}/users/atrium/header bs=8 count=1 2>/dev/null | tr -cd 'A-Z0-9' || echo MISSING); "
                f"printf '\\nOOBE_SEAL RC=%s REC_MODE=%s REC_CODE=%s OOBE_LEFT=%s UTPM=%s UHDR=%s\\n' "
                f"\"$fb_rc\" \"$rec_mode\" \"$rec_val\" \"$oobe_left\" \"$utpm\" \"$uhdr\""
            )
            seal_out = send_cmd(proc, reader, seal_cmd, "OOBESEAL", 120)
            write_evidence("guest_oobe_first_boot_seal.log", seal_out)
            m_seal = re.search(
                r"^OOBE_SEAL RC=(\d+) REC_MODE=(\d+) REC_CODE=(\S+) OOBE_LEFT=(\d+) UTPM=(\d+) UHDR=(\S+)\r?$",
                seal_out,
                re.M,
            )
            seal_ok = bool(
                m_seal
                and m_seal.group(1) == "0"
                and m_seal.group(2) == "600"
                and CROCKFORD_6X5_RE.match(m_seal.group(3)) is not None
                and m_seal.group(4) == "0"
                and m_seal.group(5) == "600"
                and m_seal.group(6) == "ARCAHDR3"
            )
            # Redact the recovery code from summary logs while keeping format proof.
            seal_summary = (
                f"rc=0 rec_mode=600 crockford_6x5=valid oobe_removed=1 user.tpm=600 hdr=ARCAHDR3"
                if seal_ok
                else f"first-boot-cli seal failed: {m_seal.group(0) if m_seal else seal_out[-200:]}"
            )
            rows.append(("guest_oobe_first_boot_cli_tpm_seal", 0 if seal_ok else 1, seal_summary))

            if seal_ok:
                # 4b: arca-probe locks, rejects wrong passcode (Refused(9)), unlocks with pass1.
                probe_arca_cmd = (
                    f"lck=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' lock atrium\"); "
                    f"bad=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' unlock atrium '{WRONG_PASS}'\"); "
                    f"ok1=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' unlock atrium '{PASS1}'\"); "
                    f"lck2=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' lock atrium\"); "
                    f"printf '\\nARCA_PROBE LCK=[%s] BAD=[%s] OK1=[%s] LCK2=[%s]\\n' \"$lck\" \"$bad\" \"$ok1\" \"$lck2\""
                )
                probe_arca_out = send_cmd(proc, reader, probe_arca_cmd, "ARCAPROBE", 90)
                write_evidence("guest_oobe_arca_probe.log", probe_arca_out)
                m_ap = re.search(
                    r"^ARCA_PROBE LCK=\[([^\]]*)\] BAD=\[([^\]]*)\] OK1=\[([^\]]*)\] LCK2=\[([^\]]*)\]\r?$",
                    probe_arca_out,
                    re.M,
                )
                ap_ok = bool(
                    m_ap
                    and m_ap.group(1) == "status=0 body="
                    and m_ap.group(2) == "error Refused(9)"
                    and m_ap.group(3) == "unlocked Existing"
                    and m_ap.group(4) == "status=0 body="
                )
                rows.append((
                    "guest_oobe_arca_probe_unlock_and_reject",
                    0 if ap_ok else 1,
                    m_ap.group(0) if m_ap else f"arca-probe unlock/reject failed: {probe_arca_out[-200:]}",
                ))

                # 4c: atrium-oobe --recover-cli resets passcode to pass2; pass1 rejected, pass2 unlocks!
                rec_cmd = (
                    f"SHELL=/bin/sh su -m _ostiarius -c \"ARCA_SOCKET='{ARCA_SOCK}' /usr/local/bin/atrium-oobe --recover-cli "
                    f"--user atrium --recovery-file '{OOBE_WORK}/recovery.txt' "
                    f"--new-passcode-file '{OOBE_WORK}/pass2.txt'\" > {RUN_DIR}/oobe-recover.log 2>&1; "
                    f"rec_rc=$?; cat {RUN_DIR}/oobe-recover.log; "
                    f"rec_ok_line=$(grep -c '^RECOVER_OK user=atrium$' {RUN_DIR}/oobe-recover.log || true); "
                    f"lck=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' lock atrium\"); "
                    f"old=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' unlock atrium '{PASS1}'\"); "
                    f"new=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' unlock atrium '{PASS2}'\"); "
                    f"printf '\\nOOBE_RECOVER RC=%s LINE=%s LCK=[%s] OLD=[%s] NEW=[%s]\\n' "
                    f"\"$rec_rc\" \"$rec_ok_line\" \"$lck\" \"$old\" \"$new\""
                )
                rec_out = send_cmd(proc, reader, rec_cmd, "OOBERECOVER", 120)
                write_evidence("guest_oobe_recover_cli.log", rec_out)
                m_rec = re.search(
                    r"^OOBE_RECOVER RC=(\d+) LINE=(\d+) LCK=\[([^\]]*)\] OLD=\[([^\]]*)\] NEW=\[([^\]]*)\]\r?$",
                    rec_out,
                    re.M,
                )
                rec_ok = bool(
                    m_rec
                    and m_rec.group(1) == "0"
                    and m_rec.group(2) == "1"
                    and m_rec.group(3) == "status=0 body="
                    and m_rec.group(4) == "error Refused(9)"
                    and m_rec.group(5) == "unlocked Existing"
                )
                rows.append((
                    "guest_oobe_recover_cli_crockford",
                    0 if rec_ok else 1,
                    m_rec.group(0) if m_rec else f"recover-cli verification failed: {rec_out[-200:]}",
                ))
            else:
                rows.append(("guest_oobe_arca_probe_unlock_and_reject", 1, "skipped because first-boot-cli sealing failed"))
                rows.append(("guest_oobe_recover_cli_crockford", 1, "skipped because first-boot-cli sealing failed"))
        else:
            why = "skipped because arcad TPM startup failed" if not arca_ok else "skipped because oobe-pending.toml was not extracted from nda0"
            for lbl in (
                "guest_oobe_first_boot_cli_tpm_seal",
                "guest_oobe_arca_probe_unlock_and_reject",
                "guest_oobe_recover_cli_crockford",
            ):
                rows.append((lbl, 1, why))

        # Stop arcad and unmount private devfs cleanly before ACPI S5 poweroff.
        teardown_cmd = (
            f"if [ -f {ARCA_PID} ]; then "
            f"  apid=$(cat {ARCA_PID}); kill \"$apid\" 2>/dev/null || true; sleep 1; "
            f"  kill -KILL \"$apid\" 2>/dev/null || true; "
            f"fi; "
            f"umount {ARCA_DEVFS} 2>/dev/null || true; "
            f"rm -rf {ARCA_TMP} {ARCA_STATE}"
        )
        send_cmd(proc, reader, teardown_cmd, "TEARDOWN", 30)

        # ── Suite 5: Clean ACPI S5 poweroff ──
        proc.stdin.write(b"sync; shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    subprocess.run(
        [
            "python3",
            os.path.join(ROOT, "scripts", "disposable-vm-cleanup.py"),
            VM_DIR,
            RUN_RAW_NAME,
            NVME_RAW_NAME,
            BIOS_RAW_NAME,
        ],
        check=False,
    )
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    shutil.rmtree(TPM_STATE_DIR, ignore_errors=True)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = 0 if (
    not os.path.exists(RUN_RAW)
    and not os.path.exists(NVME_RAW)
    and not os.path.exists(BIOS_RAW)
    and not os.path.exists(STAGE_TAR)
    and not os.path.exists(TPM_STATE_DIR)
) else 1

with open(RESULTS_FILE, "w") as rf:
    for name, rc, summary in rows:
        safe_summary = re.sub(r"[\t\r\n]+", " ", str(summary)).strip()
        rf.write(f"{name}\t{rc}\t{safe_summary}\n")
    rf.write(f"__poweroff__\t{poweroff_rc}\tACPI S5 clean poweroff\n")
    rf.write(
        f"__cleanup__\t{cleanup_ok}\t"
        f"all disposable .raw disks (root, nvme, bios), stage tar & tpm-state removed\n"
    )
PY

[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

while IFS='	' read -r name rc summary; do
    if [ "$rc" = "0" ]; then
        ok "$name ($summary)"
    else
        bad "$name (rc=$rc: $summary)"
    fi
done < "$RESULTS_FILE"

gate_end
