#!/bin/sh
# installer-oobe-provision-vm-check.sh: Conditor Wave 11 Track 11B — First-Boot
# Account, Work Persona & Scratch Workspace Provisioning Gate on FreeBSD 16
# arm64 HVF Vaahana (docs/spec/conditor.md §6.2; docs/spec/homes.md;
# docs/spec/personas.md; AGENTS.md).
#
# Holds `/private/tmp/vaahana-mac-heavy.lock`, clones `base.raw` with `cp -c`,
# stages stripped cross-built `aarch64-unknown-freebsd` binaries (`atrium-oobe`,
# `arcad`, `arca-probe`) and `atrium-oobe/etc/rc.d/atrium-oobe` via a read-only
# VirtIO stage tar onto guest local disk (never execve off a host share),
# writes evidence logs into `scratch/conditor-oobe-provision-gate/`, and
# verifies in one arm64 HVF Vaahana VM boot:
#
#   1.  prerequisites
#   2.  host_stage_tar
#   3.  guest_provision_rejects_invalid_and_symlink
#   4.  guest_provision_account_work_and_scratch
#   5.  guest_verify_unix_user_and_home_modes
#   6.  guest_verify_work_persona_policy_and_scratch
#   7.  guest_provision_idempotent_rerun
#   8.  guest_ostiarius_oobe_seal_and_cleanup
#   9.  guest_poweroff
#   10. __cleanup__
#
# Usage:
#   sh scripts/installer-oobe-provision-vm-check.sh [--skip-build]
#
# Environment overrides:
#   VAAHANA_BIN       default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI      default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW          default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   SYSROOT           default: <repo>/sysroot
#   VAAHANA_LOCK      default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR      default: <repo>/scratch/conditor-oobe-provision-gate
#   LLVM_STRIP        default: /opt/homebrew/opt/llvm/bin/llvm-strip
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,35p' "$0"
            exit 0
            ;;
        *)
            printf 'installer-oobe-provision-vm-check: unknown argument: %s\n' "$1" >&2
            exit 2
            ;;
    esac
    shift
done

ARCH="aarch64"
RUST_TARGET="aarch64-unknown-freebsd"
SYSROOT="${SYSROOT:-$ROOT/sysroot}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
if [ ! -x "$VAAHANA_BIN" ]; then
    VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
fi
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/conditor-oobe-provision-gate}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
if [ ! -x "$LLVM_STRIP" ]; then
    LLVM_STRIP="$(command -v llvm-strip 2>/dev/null || true)"
fi
RC_OOBE_SRC="$ROOT/atrium-oobe/etc/rc.d/atrium-oobe"

# Exact 10 checks:
#   1.  prerequisites
#   2.  host_stage_tar
#   3.  guest_provision_rejects_invalid_and_symlink
#   4.  guest_provision_account_work_and_scratch
#   5.  guest_verify_unix_user_and_home_modes
#   6.  guest_verify_work_persona_policy_and_scratch
#   7.  guest_provision_idempotent_rerun
#   8.  guest_ostiarius_oobe_seal_and_cleanup
#   9.  guest_poweroff
#   10. __cleanup__
gate_begin installer-oobe-provision-vm-check 10

[ -n "$VAAHANA_BIN" ] && [ -x "$VAAHANA_BIN" ] \
    || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -n "$LLVM_STRIP" ] && [ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing"
[ -f "$ROOT/scripts/disposable-vm-cleanup.py" ] \
    || gate_abort "scripts/disposable-vm-cleanup.py missing"
[ -f "$RC_OOBE_SRC" ] || gate_abort "atrium-oobe/etc/rc.d/atrium-oobe missing"
command -v python3 >/dev/null 2>&1 || gate_abort "python3 missing"
ok "prerequisites ($ARCH, vaahana, uefi, base.raw, sysroot, llvm-strip, disposable-vm-cleanup.py, rc.d)"

mkdir -p "$EVIDENCE_DIR"

# Cross-builds reuse shared $CARGO_HOME/atrium-build via .cargo/config.toml.
if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/atrium-oobe" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin atrium-oobe) \
        || gate_abort "cross-build atrium-oobe ($RUST_TARGET)"
    (cd "$ROOT/arca/arcad" && cargo build --offline --release --target "$RUST_TARGET" \
        --bin arcad --bin arca-probe) \
        || gate_abort "cross-build arcad & arca-probe ($RUST_TARGET)"
fi

OOBE_BIN="$ROOT/atrium-oobe/target/$RUST_TARGET/release/atrium-oobe"
ARCAD_BIN="$ROOT/arca/arcad/target/$RUST_TARGET/release/arcad"
ARCA_PROBE_BIN="$ROOT/arca/arcad/target/$RUST_TARGET/release/arca-probe"

for req_bin in "$OOBE_BIN" "$ARCAD_BIN" "$ARCA_PROBE_BIN"; do
    [ -f "$req_bin" ] || gate_abort "missing cross-built binary: $req_bin (run without --skip-build)"
done

VM_DIR="$(cd "$(dirname "$BASE_RAW")" && pwd)"
RUN_ID="$$"
RUN_RAW_NAME="conditor-oobe-provision-root-${RUN_ID}.raw"
STAGE_TAR="$VM_DIR/conditor-oobe-provision-stage-${RUN_ID}.tar"
RESULTS_FILE="$EVIDENCE_DIR/installer-oobe-provision-results.tsv"
rm -f "$RESULTS_FILE"

# Belt-and-suspenders shell EXIT trap guaranteeing disposable disk & stage tar
# cleanup via scripts/disposable-vm-cleanup.py even on signal / abnormal exit.
cleanup_disposable() {
    python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$VM_DIR" \
        "$RUN_RAW_NAME" >/dev/null 2>&1 || true
    rm -f "$STAGE_TAR"
}
trap cleanup_disposable EXIT INT TERM

py_rc=0
python3 - \
    "$ROOT" \
    "$VAAHANA_BIN" \
    "$VAAHANA_UEFI" \
    "$BASE_RAW" \
    "$VAAHANA_LOCK" \
    "$EVIDENCE_DIR" \
    "$LLVM_STRIP" \
    "$VM_DIR" \
    "$RUN_RAW_NAME" \
    "$STAGE_TAR" \
    "$OOBE_BIN" \
    "$ARCAD_BIN" \
    "$ARCA_PROBE_BIN" \
    "$RC_OOBE_SRC" \
    "$RESULTS_FILE" <<'PY' || py_rc=$?
import base64
import fcntl
import os
import re
import shutil
import subprocess
import sys
import tempfile
import tarfile
import threading
import time

(
    ROOT,
    VAAHANA,
    UEFI,
    BASE_RAW,
    LOCK_PATH,
    EVIDENCE_DIR,
    LLVM_STRIP,
    VM_DIR,
    RUN_RAW_NAME,
    STAGE_TAR,
    OOBE_BIN,
    ARCAD_BIN,
    ARCA_PROBE_BIN,
    RC_OOBE_SRC,
    RESULTS_FILE,
) = sys.argv[1:16]

RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "oobe-provision-serial.log")

ROOT_PROMPT_RX = rb"(?:root@[^\r\n]*#|\r?\n# )"
CROCKFORD_6X5_RE = re.compile(r"^[0-9A-HJKMNP-TV-Z]{5}(-[0-9A-HJKMNP-TV-Z]{5}){5}$")

EXPECTED_CHECKS = (
    "host_stage_tar",
    "guest_provision_rejects_invalid_and_symlink",
    "guest_provision_account_work_and_scratch",
    "guest_verify_unix_user_and_home_modes",
    "guest_verify_work_persona_policy_and_scratch",
    "guest_provision_idempotent_rerun",
    "guest_ostiarius_oobe_seal_and_cleanup",
    "guest_poweroff",
)


def write_evidence(filename, text):
    with open(os.path.join(EVIDENCE_DIR, filename), "w") as lf:
        lf.write(text)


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


def poweroff_vm(proc, timeout_s=180):
    """Send `shutdown -p now` and wait for clean PSCI SYSTEM_OFF exit."""
    try:
        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        return proc.wait(timeout=timeout_s), "PSCI SYSTEM_OFF clean poweroff"
    except Exception as exc:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        return 1, f"poweroff failed: {exc}"


results = {}
active_proc = None

# 2. host_stage_tar: strip atrium-oobe, arcad, arca-probe and pack + rc.d/atrium-oobe.
try:
    with tempfile.TemporaryDirectory(prefix="conditor-oobe-provision-stage-") as td:
        bin_map = [
            ("atrium-oobe", OOBE_BIN),
            ("arcad", ARCAD_BIN),
            ("arca-probe", ARCA_PROBE_BIN),
        ]
        with tarfile.open(STAGE_TAR, "w") as tf:
            for arcname, hostpath in bin_map:
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
                os.chmod(dst, 0o755)
                tf.add(dst, arcname=arcname)

            rc_dst = os.path.join(td, "atrium-oobe.rc")
            shutil.copy2(RC_OOBE_SRC, rc_dst)
            os.chmod(rc_dst, 0o755)
            tf.add(rc_dst, arcname="etc/rc.d/atrium-oobe")

    sz = os.path.getsize(STAGE_TAR)
    pad = (4096 - (sz % 4096)) % 4096
    if pad:
        with open(STAGE_TAR, "ab") as f:
            f.write(b"\0" * pad)

    results["host_stage_tar"] = (
        0,
        f"stage_tar={os.path.getsize(STAGE_TAR)}B (3 stripped bins + etc/rc.d/atrium-oobe)",
    )
except Exception as exc:
    results["host_stage_tar"] = (1, str(exc))
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    raise

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)

    vm_cmd = [
        VAAHANA,
        "run",
        "--kernel",
        UEFI,
        "--mem",
        "4G",
        "--smp",
        "4",
        "--disk",
        RUN_RAW,
        "--disk",
        STAGE_TAR,
    ]

    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        active_proc = proc
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(ROOT_PROMPT_RX, 60, start_pos=p)

        GATE_DIR = "/root/conditor-oobe-provision-gate"
        OOBE_PENDING = "/var/db/atrium/oobe-pending.toml"
        OOBE_HANDOFF_DIR = "/var/db/atrium/oobe"
        OOBE_HANDOFF = f"{OOBE_HANDOFF_DIR}/oobe-pending.toml"

        # Stage binaries & rc.d script onto guest local disk (never execve off host share).
        prep_cmd = (
            f"rm -rf {GATE_DIR}; mkdir -m 0700 -p {GATE_DIR} && "
            f"tar xf /dev/vtbd1 -C {GATE_DIR} && "
            f"mkdir -p /usr/local/bin /usr/local/etc/rc.d /var/db/atrium && "
            f"cp {GATE_DIR}/atrium-oobe {GATE_DIR}/arcad {GATE_DIR}/arca-probe /usr/local/bin/ && "
            f"chmod 0755 /usr/local/bin/atrium-oobe /usr/local/bin/arcad /usr/local/bin/arca-probe && "
            f"cp {GATE_DIR}/etc/rc.d/atrium-oobe /usr/local/etc/rc.d/atrium-oobe && "
            f"chmod 0755 /usr/local/etc/rc.d/atrium-oobe && "
            f"(pw usershow _arca >/dev/null 2>&1 || pw useradd _arca -u 65020 -d /nonexistent -s /usr/sbin/nologin) && "
            f"(pw usershow _ostiarius >/dev/null 2>&1 || pw useradd _ostiarius -u 50093 -d /nonexistent -s /usr/sbin/nologin) && "
            f"osti_uid=$(id -u _ostiarius 2>/dev/null || echo 0) && "
            f"arca_uid=$(id -u _arca 2>/dev/null || echo 0) && "
            f"rm -rf {OOBE_PENDING} {OOBE_HANDOFF_DIR} /var/db/atrium/alice /home/alice && "
            f"(pw userdel alice >/dev/null 2>&1 || true) && "
            f"(pw groupdel files-alice >/dev/null 2>&1 || true) && "
            f"(pw groupdel files-alice-work >/dev/null 2>&1 || true) && "
            f"printf '\\nPREP_OK=1 OSTI_UID=%s ARCA_UID=%s\\n' \"$osti_uid\" \"$arca_uid\""
        )
        prep_out = send_cmd(proc, reader, prep_cmd, "PREP", 180)
        write_evidence("guest_prep.log", prep_out)
        m_prep = re.search(r"^PREP_OK=1 OSTI_UID=(\d+) ARCA_UID=(\d+)\r?$", prep_out, re.M)
        if not m_prep or m_prep.group(1) != "50093" or m_prep.group(2) != "65020":
            raise RuntimeError(f"guest preparation failed: {prep_out[-400:]}")

        # 3. guest_provision_rejects_invalid_and_symlink
        ROOT_OOBE_TOML = (
            "schema = 1\n"
            'username = "root"\n'
            'full_name = "Root User"\n'
            'hostname = "root-atrium"\n'
            'timezone = "UTC"\n'
            'keymap = "us"\n'
            "use_24h_clock = true\n"
            "enable_scratch_workspace = false\n"
            "gpu_trial_armed = false\n"
            'tpm_tier_detected = "N"\n'
        )
        ROOT_OOBE_B64 = base64.b64encode(ROOT_OOBE_TOML.encode()).decode()

        ALICE_OOBE_TOML = (
            "schema = 1\n"
            'username = "alice"\n'
            'full_name = "Alice Atrium"\n'
            'hostname = "alice-atrium"\n'
            'timezone = "UTC"\n'
            'keymap = "us"\n'
            "use_24h_clock = true\n"
            "enable_scratch_workspace = true\n"
            "gpu_trial_armed = false\n"
            'tpm_tier_detected = "N"\n'
            "\n"
            "[work_persona]\n"
            'name = "work"\n'
            'color_token = "amber"\n'
            "cross_persona_crossing = false\n"
        )
        ALICE_OOBE_B64 = base64.b64encode(ALICE_OOBE_TOML.encode()).decode()

        reject_cmd = (
            f"mkdir -p -m 0700 {GATE_DIR}/reject-test && "
            f"(umask 077 && printf '%s' '{ROOT_OOBE_B64}' | b64decode -r > {OOBE_PENDING} && "
            f"chown root:wheel {OOBE_PENDING} && chmod 0600 {OOBE_PENDING}) && "
            f"/usr/local/bin/atrium-oobe --provision-account > {GATE_DIR}/reject-root.log 2>&1; "
            f"root_rc=$?; cat {GATE_DIR}/reject-root.log; "
            f"root_pol=0; test -e /var/db/atrium/root/policy.toml && root_pol=1; "
            f"root_fgrp=0; pw groupshow files-root >/dev/null 2>&1 && root_fgrp=1; "
            f"rm -f {OOBE_PENDING}; "
            f"(umask 077 && printf '%s' '{ALICE_OOBE_B64}' | b64decode -r > {GATE_DIR}/reject-test/real.toml && "
            f"chmod 0600 {GATE_DIR}/reject-test/real.toml) && "
            f"ln -s {GATE_DIR}/reject-test/real.toml {OOBE_PENDING} && "
            f"/usr/local/bin/atrium-oobe --provision-account > {GATE_DIR}/reject-sym.log 2>&1; "
            f"sym_rc=$?; cat {GATE_DIR}/reject-sym.log; "
            f"rm -f {OOBE_PENDING}; "
            f"alice_u=0; id alice >/dev/null 2>&1 && alice_u=1; "
            f"alice_g=0; pw groupshow files-alice >/dev/null 2>&1 && alice_g=1; "
            f"alice_h=0; test -e /home/alice && alice_h=1; "
            f"alice_p=0; test -e /var/db/atrium/alice && alice_p=1; "
            f"printf '\\nREJECT_CHECK ROOT_RC=%s SYM_RC=%s ROOT_POL=%s ROOT_FGRP=%s ALICE_U=%s ALICE_G=%s ALICE_H=%s ALICE_P=%s\\n' "
            f"\"$root_rc\" \"$sym_rc\" \"$root_pol\" \"$root_fgrp\" \"$alice_u\" \"$alice_g\" \"$alice_h\" \"$alice_p\""
        )
        reject_out = send_cmd(proc, reader, reject_cmd, "REJECT", 90)
        write_evidence("guest_provision_rejects_invalid_and_symlink.log", reject_out)
        m_rej = re.search(
            r"^REJECT_CHECK ROOT_RC=(\d+) SYM_RC=(\d+) ROOT_POL=(\d+) ROOT_FGRP=(\d+) ALICE_U=(\d+) ALICE_G=(\d+) ALICE_H=(\d+) ALICE_P=(\d+)\r?$",
            reject_out,
            re.M,
        )
        rej_ok = bool(
            m_rej
            and m_rej.group(1) == "2"
            and m_rej.group(2) != "0"
            and m_rej.group(3) == "0"
            and m_rej.group(4) == "0"
            and m_rej.group(5) == "0"
            and m_rej.group(6) == "0"
            and m_rej.group(7) == "0"
            and m_rej.group(8) == "0"
        )
        results["guest_provision_rejects_invalid_and_symlink"] = (
            0 if rej_ok else 1,
            m_rej.group(0) if m_rej else f"reject check failed: {reject_out[-240:]}",
        )

        # 4. guest_provision_account_work_and_scratch
        prov_cmd = (
            f"(umask 077 && printf '%s' '{ALICE_OOBE_B64}' | b64decode -r > {OOBE_PENDING} && "
            f"chown root:wheel {OOBE_PENDING} && chmod 0600 {OOBE_PENDING}) && "
            f"/usr/local/bin/atrium-oobe --provision-account > {GATE_DIR}/provision.log 2>&1; "
            f"prov_rc=$?; cat {GATE_DIR}/provision.log; "
            f"printf '\\nPROV_RC=%s\\n' \"$prov_rc\""
        )
        prov_out = send_cmd(proc, reader, prov_cmd, "PROV", 90)
        write_evidence("guest_provision_account_work_and_scratch.log", prov_out)
        m_prov_rc = re.search(r"^PROV_RC=(\d+)\r?$", prov_out, re.M)
        m_prov_line = re.search(
            r"^oobe_provision=ok user=(\S+) uid=(\d+) files_group=(\S+) "
            r"work_persona=(\S+) work_colour=(\S+) scratch=(\d+) handoff=(\S+)\r?$",
            prov_out,
            re.M,
        )
        alice_uid = None
        prov_ok = bool(
            m_prov_rc
            and m_prov_rc.group(1) == "0"
            and m_prov_line
            and m_prov_line.group(1) == "alice"
            and m_prov_line.group(3) == "files-alice"
            and m_prov_line.group(4) == "work"
            and m_prov_line.group(5) == "orange"
            and m_prov_line.group(6) == "1"
            and m_prov_line.group(7) == OOBE_HANDOFF
        )
        if prov_ok and m_prov_line:
            alice_uid = m_prov_line.group(2)
        results["guest_provision_account_work_and_scratch"] = (
            0 if prov_ok else 1,
            m_prov_line.group(0) if prov_ok and m_prov_line else f"provision failed: {prov_out[-240:]}",
        )

        # 5. guest_verify_unix_user_and_home_modes
        if prov_ok and alice_uid:
            home_cmd = (
                f"id_uid=$(id -u alice 2>/dev/null || echo MISSING); "
                f"pw_pass=$(pw usershow alice 2>/dev/null | cut -d: -f2 || echo MISSING); "
                f"fgrp_ok=0; pw groupshow files-alice >/dev/null 2>&1 && fgrp_ok=1; "
                f"h_dir=0; test -d /home/alice && test ! -L /home/alice && h_dir=1; "
                f"h_mode=$(stat -f '%Lp' /home/alice 2>/dev/null || echo 0); "
                f"h_own=$(stat -f '%Su' /home/alice 2>/dev/null || echo MISSING); "
                f"a_dir=0; test -d /home/alice/.atrium && test ! -L /home/alice/.atrium && a_dir=1; "
                f"a_mode=$(stat -f '%Lp' /home/alice/.atrium 2>/dev/null || echo 0); "
                f"a_og=$(stat -f '%Su:%Sg' /home/alice/.atrium 2>/dev/null || echo MISSING); "
                f"folders_ok=1; bad_folder=''; "
                f"for d in Documents Downloads Pictures Music Videos; do "
                f"  p=\"/home/alice/$d\"; "
                f"  if [ ! -d \"$p\" ] || [ -L \"$p\" ]; then folders_ok=0; bad_folder=\"$d:type\"; break; fi; "
                f"  m=$(stat -f '%Mp%Lp' \"$p\" 2>/dev/null || echo 0); "
                f"  og=$(stat -f '%Su:%Sg' \"$p\" 2>/dev/null || echo MISSING); "
                f"  if [ \"$m\" != 2770 ] || [ \"$og\" != 'alice:files-alice' ]; then "
                f"    folders_ok=0; bad_folder=\"$d:$m:$og\"; break; "
                f"  fi; "
                f"done; "
                f"printf '\\nHOME_CHECK UID=%s PW_PASS=%s FGRP=%s H=%s:%s:%s ATRIUM=%s:%s:%s FOLDERS=%s BAD=%s\\n' "
                f"\"$id_uid\" \"$pw_pass\" \"$fgrp_ok\" \"$h_dir\" \"$h_mode\" \"$h_own\" "
                f"\"$a_dir\" \"$a_mode\" \"$a_og\" \"$folders_ok\" \"$bad_folder\""
            )
            home_out = send_cmd(proc, reader, home_cmd, "HOMECHK", 90)
            write_evidence("guest_verify_unix_user_and_home_modes.log", home_out)
            m_hc = re.search(
                r"^HOME_CHECK UID=(\S+) PW_PASS=(\S+) FGRP=(\d+) H=(\d+):(\d+):(\S+) "
                r"ATRIUM=(\d+):(\d+):(\S+) FOLDERS=(\d+) BAD=(\S*)\r?$",
                home_out,
                re.M,
            )
            hc_ok = bool(
                m_hc
                and m_hc.group(1) == alice_uid
                and m_hc.group(2) == "*"
                and m_hc.group(3) == "1"
                and m_hc.group(4) == "1"
                and m_hc.group(5) == "700"
                and m_hc.group(6) == "alice"
                and m_hc.group(7) == "1"
                and m_hc.group(8) == "755"
                and m_hc.group(9) == "root:wheel"
                and m_hc.group(10) == "1"
            )
            results["guest_verify_unix_user_and_home_modes"] = (
                0 if hc_ok else 1,
                m_hc.group(0) if m_hc else f"unix/home check failed: {home_out[-240:]}",
            )

            # 6. guest_verify_work_persona_policy_and_scratch
            work_cmd = (
                f"wgrp_ok=0; pw groupshow files-alice-work >/dev/null 2>&1 && wgrp_ok=1; "
                f"wfolders_ok=1; bad_wf=''; "
                f"for d in Documents Downloads Pictures Music Videos; do "
                f"  p=\"/home/alice/.atrium/personas/work/$d\"; "
                f"  if [ ! -d \"$p\" ] || [ -L \"$p\" ]; then wfolders_ok=0; bad_wf=\"$d:type\"; break; fi; "
                f"  m=$(stat -f '%Mp%Lp' \"$p\" 2>/dev/null || echo 0); "
                f"  og=$(stat -f '%Su:%Sg' \"$p\" 2>/dev/null || echo MISSING); "
                f"  if [ \"$m\" != 2770 ] || [ \"$og\" != 'alice:files-alice-work' ]; then "
                f"    wfolders_ok=0; bad_wf=\"$d:$m:$og\"; break; "
                f"  fi; "
                f"done; "
                f"pol=/var/db/atrium/alice/policy.toml; "
                f"pol_ok=0; "
                f"if [ -f \"$pol\" ] && [ ! -L \"$pol\" ] && "
                f"   grep -q '^\\[personas\\.work\\]$' \"$pol\" && "
                f"   grep -q '^colour = \"orange\"$' \"$pol\" && "
                f"   ! grep -q '\\[\\[crossings\\]\\]' \"$pol\"; then "
                f"  pol_ok=1; "
                f"fi; "
                f"sc=/home/alice/.atrium/workspaces/scratch; "
                f"sw_dir=0; test -d \"$sc/work\" && test ! -L \"$sc/work\" && sw_dir=1; "
                f"sw_m=$(stat -f '%Mp%Lp' \"$sc/work\" 2>/dev/null || echo 0); "
                f"ss_dir=0; test -d \"$sc/.state\" && test ! -L \"$sc/.state\" && ss_dir=1; "
                f"ss_m=$(stat -f '%Lp' \"$sc/.state\" 2>/dev/null || echo 0); "
                f"sr_dir=0; test -d \"$sc/.state/root\" && test ! -L \"$sc/.state/root\" && sr_dir=1; "
                f"sr_m=$(stat -f '%Lp' \"$sc/.state/root\" 2>/dev/null || echo 0); "
                f"wt=$sc/.state/workspace.toml; "
                f"wt_f=0; test -f \"$wt\" && test ! -L \"$wt\" && wt_f=1; "
                f"wt_m=$(stat -f '%Lp' \"$wt\" 2>/dev/null || echo 0); "
                f"wt_ok=0; "
                f"if [ \"$wt_f\" = 1 ] && "
                f"   grep -q '\"scratch\"' \"$wt\" && "
                f"   grep -q '\"personal\"' \"$wt\" && "
                f"   grep -q '\"outbound\"' \"$wt\"; then "
                f"  wt_ok=1; "
                f"fi; "
                f"cat \"$pol\" 2>/dev/null || true; "
                f"cat \"$wt\" 2>/dev/null || true; "
                f"printf '\\nWORK_CHECK WGRP=%s WF=%s:%s POL=%s SW=%s:%s SS=%s:%s SR=%s:%s WT=%s:%s:%s\\n' "
                f"\"$wgrp_ok\" \"$wfolders_ok\" \"$bad_wf\" \"$pol_ok\" "
                f"\"$sw_dir\" \"$sw_m\" \"$ss_dir\" \"$ss_m\" \"$sr_dir\" \"$sr_m\" \"$wt_f\" \"$wt_m\" \"$wt_ok\""
            )
            work_out = send_cmd(proc, reader, work_cmd, "WORKCHK", 90)
            write_evidence("guest_verify_work_persona_policy_and_scratch.log", work_out)
            m_wk = re.search(
                r"^WORK_CHECK WGRP=(\d+) WF=(\d+):(\S*) POL=(\d+) SW=(\d+):(\d+) "
                r"SS=(\d+):(\d+) SR=(\d+):(\d+) WT=(\d+):(\d+):(\d+)\r?$",
                work_out,
                re.M,
            )
            wk_ok = bool(
                m_wk
                and m_wk.group(1) == "1"
                and m_wk.group(2) == "1"
                and m_wk.group(4) == "1"
                and m_wk.group(5) == "1"
                and m_wk.group(6) == "2770"
                and m_wk.group(7) == "1"
                and m_wk.group(8) == "700"
                and m_wk.group(9) == "1"
                and m_wk.group(10) == "755"
                and m_wk.group(11) == "1"
                and m_wk.group(12) == "600"
                and m_wk.group(13) == "1"
            )
            results["guest_verify_work_persona_policy_and_scratch"] = (
                0 if wk_ok else 1,
                m_wk.group(0) if m_wk else f"work/policy/scratch check failed: {work_out[-240:]}",
            )

            # 7. guest_provision_idempotent_rerun
            idem_cmd = (
                f"pend_gone=0; test ! -e {OOBE_PENDING} && test ! -L {OOBE_PENDING} && pend_gone=1; "
                f"ho_f=0; test -f {OOBE_HANDOFF} && test ! -L {OOBE_HANDOFF} && ho_f=1; "
                f"ho_m=$(stat -f '%Lp' {OOBE_HANDOFF} 2>/dev/null || echo 0); "
                f"ho_og=$(stat -f '%Su:%Sg' {OOBE_HANDOFF} 2>/dev/null || echo MISSING); "
                f"/usr/local/bin/atrium-oobe --provision-account > {GATE_DIR}/rerun.log 2>&1; "
                f"rr_rc=$?; cat {GATE_DIR}/rerun.log; "
                f"rr_ok=0; grep -q '^oobe_provision=ok user=alice ' {GATE_DIR}/rerun.log && rr_ok=1; "
                f"sysrc oobe_pending=YES >/dev/null 2>&1 || true; "
                f"service atrium-oobe onestart > {GATE_DIR}/rc-onestart.log 2>&1; "
                f"rc_rc=$?; cat {GATE_DIR}/rc-onestart.log; "
                f"rc_ok=0; grep -q '^oobe_provision=ok user=alice ' {GATE_DIR}/rc-onestart.log && rc_ok=1; "
                f"uid_after=$(id -u alice 2>/dev/null || echo MISSING); "
                f"intact=0; "
                f"if [ -d /home/alice/Documents ] && "
                f"   [ -d /home/alice/.atrium/personas/work/Documents ] && "
                f"   [ -f /var/db/atrium/alice/policy.toml ] && "
                f"   [ -f /home/alice/.atrium/workspaces/scratch/.state/workspace.toml ]; then "
                f"  intact=1; "
                f"fi; "
                f"printf '\\nIDEM_CHECK PEND_GONE=%s HO=%s:%s:%s RR=%s:%s RC=%s:%s UID=%s INTACT=%s\\n' "
                f"\"$pend_gone\" \"$ho_f\" \"$ho_m\" \"$ho_og\" \"$rr_rc\" \"$rr_ok\" \"$rc_rc\" \"$rc_ok\" \"$uid_after\" \"$intact\""
            )
            idem_out = send_cmd(proc, reader, idem_cmd, "IDEM", 90)
            write_evidence("guest_provision_idempotent_rerun.log", idem_out)
            m_id = re.search(
                r"^IDEM_CHECK PEND_GONE=(\d+) HO=(\d+):(\d+):(\S+) RR=(\d+):(\d+) RC=(\d+):(\d+) UID=(\S+) INTACT=(\d+)\r?$",
                idem_out,
                re.M,
            )
            id_ok = bool(
                m_id
                and m_id.group(1) == "1"
                and m_id.group(2) == "1"
                and m_id.group(3) == "600"
                and m_id.group(4) == "_ostiarius:_ostiarius"
                and m_id.group(5) == "0"
                and m_id.group(6) == "1"
                and m_id.group(7) == "0"
                and m_id.group(8) == "1"
                and m_id.group(9) == alice_uid
                and m_id.group(10) == "1"
            )
            results["guest_provision_idempotent_rerun"] = (
                0 if id_ok else 1,
                m_id.group(0) if m_id else f"idempotent rerun failed: {idem_out[-240:]}",
            )

            # 8. guest_ostiarius_oobe_seal_and_cleanup
            ARCA_BASE = "/var/run/conditor-oobe-prov-arca"
            ARCA_STATE = "/var/db/conditor-oobe-prov-arca"
            ARCA_SOCK_DIR = f"{ARCA_BASE}/sock"
            ARCA_SOCK = f"{ARCA_SOCK_DIR}/arcad.sock"
            ARCA_LOG = f"{ARCA_BASE}/logs/arcad.log"
            ARCA_PID = f"{ARCA_BASE}/run/arcad.pid"
            ARCA_REG = f"{ARCA_BASE}/registry"
            OSTI_WORK = f"{ARCA_BASE}/osti"
            PASS_ALICE = "Alice-TierN-Provision-2026!"

            seal_cmd = (
                f"rm -rf {ARCA_BASE} {ARCA_STATE} && "
                f"mkdir -p {ARCA_SOCK_DIR} {ARCA_BASE}/logs {ARCA_BASE}/run {OSTI_WORK} {ARCA_STATE} && "
                f"chmod 0711 {ARCA_BASE} && chmod 0755 {ARCA_SOCK_DIR} && "
                f"chown _arca:_arca {ARCA_STATE} {ARCA_SOCK_DIR} {ARCA_BASE}/logs {ARCA_BASE}/run && "
                f"chmod 0700 {ARCA_STATE} {ARCA_BASE}/logs {ARCA_BASE}/run && "
                f"chown _ostiarius:_ostiarius {OSTI_WORK} && chmod 0700 {OSTI_WORK} && "
                f": > {ARCA_REG} && chmod 0644 {ARCA_REG} && "
                f"SHELL=/bin/sh su -m _arca -c \"ARCA_DIR='{ARCA_STATE}' ARCA_SOCKET='{ARCA_SOCK}' "
                f"ARCA_APP_REGISTRY='{ARCA_REG}' ARCA_SIGILLUM_SOCKET=none ARCA_VESTIBULUM_UID=50093 "
                f"ARCA_TPM_PATH=none /usr/local/bin/arcad >'{ARCA_LOG}' 2>&1 & echo \\$! > '{ARCA_PID}'\"; "
                f"i=0; while [ $i -lt 40 ] && [ ! -S {ARCA_SOCK} ]; do sleep 0.25; i=$((i+1)); done; "
                f"sock_ok=0; test -S {ARCA_SOCK} && sock_ok=1; "
                f"(umask 077 && printf '%s\\n' '{PASS_ALICE}' > {OSTI_WORK}/pass.txt && "
                f"chown _ostiarius:_ostiarius {OSTI_WORK}/pass.txt && chmod 0600 {OSTI_WORK}/pass.txt) && "
                f"rm -f {OSTI_WORK}/recovery.txt && "
                f"SHELL=/bin/sh su -m _ostiarius -c \"ARCA_SOCKET='{ARCA_SOCK}' /usr/local/bin/atrium-oobe --first-boot-cli "
                f"--oobe-file '{OOBE_HANDOFF}' --passcode-file '{OSTI_WORK}/pass.txt' "
                f"--recovery-out '{OSTI_WORK}/recovery.txt'\" > {GATE_DIR}/osti-seal.log 2>&1; "
                f"seal_rc=$?; cat {GATE_DIR}/osti-seal.log; "
                f"rec_mode=$(stat -f '%Lp' {OSTI_WORK}/recovery.txt 2>/dev/null || echo 0); "
                f"rec_val=$(tr -d '\\r\\n' < {OSTI_WORK}/recovery.txt 2>/dev/null || echo MISSING); "
                f"pend_abs=0; test ! -e {OOBE_PENDING} && test ! -L {OOBE_PENDING} && pend_abs=1; "
                f"ho_abs=0; test ! -e {OOBE_HANDOFF} && test ! -L {OOBE_HANDOFF} && ho_abs=1; "
                f"lck=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' lock alice\"); "
                f"unl=$(SHELL=/bin/sh su -m _ostiarius -c \"/usr/local/bin/arca-probe '{ARCA_SOCK}' unlock alice '{PASS_ALICE}'\"); "
                f"if [ -f {ARCA_PID} ]; then kill \"$(cat {ARCA_PID})\" 2>/dev/null || true; sleep 1; fi; "
                f"pkill -x arcad 2>/dev/null || true; "
                f"cat {ARCA_LOG} 2>/dev/null || true; "
                f"printf '\\nOSTI_SEAL SOCK=%s RC=%s REC_MODE=%s REC_CODE=%s PEND_ABS=%s HO_ABS=%s LCK=[%s] UNL=[%s]\\n' "
                f"\"$sock_ok\" \"$seal_rc\" \"$rec_mode\" \"$rec_val\" \"$pend_abs\" \"$ho_abs\" \"$lck\" \"$unl\""
            )
            seal_out = send_cmd(proc, reader, seal_cmd, "OSTISEAL", 120)
            write_evidence("guest_ostiarius_oobe_seal_and_cleanup.log", seal_out)
            m_os = re.search(
                r"^OSTI_SEAL SOCK=(\d+) RC=(\d+) REC_MODE=(\d+) REC_CODE=(\S+) "
                r"PEND_ABS=(\d+) HO_ABS=(\d+) LCK=\[([^\]]*)\] UNL=\[([^\]]*)\]\r?$",
                seal_out,
                re.M,
            )
            os_ok = bool(
                m_os
                and m_os.group(1) == "1"
                and m_os.group(2) == "0"
                and m_os.group(3) == "600"
                and CROCKFORD_6X5_RE.match(m_os.group(4)) is not None
                and m_os.group(5) == "1"
                and m_os.group(6) == "1"
                and m_os.group(7) == "status=0 body="
                and m_os.group(8) == "unlocked Existing"
            )
            results["guest_ostiarius_oobe_seal_and_cleanup"] = (
                0 if os_ok else 1,
                m_os.group(0) if m_os else f"ostiarius seal & cleanup failed: {seal_out[-240:]}",
            )
        else:
            why = "skipped because guest_provision_account_work_and_scratch failed"
            results["guest_verify_unix_user_and_home_modes"] = (1, why)
            results["guest_verify_work_persona_policy_and_scratch"] = (1, why)
            results["guest_provision_idempotent_rerun"] = (1, why)
            results["guest_ostiarius_oobe_seal_and_cleanup"] = (1, why)

        # 9. guest_poweroff: clean PSCI SYSTEM_OFF poweroff.
        po_rc, po_note = poweroff_vm(proc, timeout_s=180)
        active_proc = None
        results["guest_poweroff"] = (0 if po_rc == 0 else 1, po_note)
except Exception as exc:
    err_note = f"runner exception: {exc}"
    for key in EXPECTED_CHECKS:
        if key not in results:
            results[key] = (1, err_note)
finally:
    if active_proc is not None and active_proc.poll() is None:
        active_proc.kill()
        active_proc.wait()
    subprocess.run(
        [
            "python3",
            os.path.join(ROOT, "scripts", "disposable-vm-cleanup.py"),
            VM_DIR,
            RUN_RAW_NAME,
        ],
        check=False,
    )
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = 0 if (not os.path.exists(RUN_RAW) and not os.path.exists(STAGE_TAR)) else 1

with open(RESULTS_FILE, "w") as rf:
    for name in EXPECTED_CHECKS:
        rc, summary = results.get(name, (1, "missing check result"))
        safe_summary = re.sub(r"[\t\r\n]+", " ", str(summary)).strip()
        rf.write(f"{name}\t{rc}\t{safe_summary}\n")
    rf.write(
        f"__cleanup__\t{cleanup_ok}\tall disposable .raw disks (root) & stage tar removed\n"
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
