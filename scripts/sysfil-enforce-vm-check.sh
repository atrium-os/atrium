#!/bin/sh
# sysfil-enforce-vm-check.sh: verify per-jail sysfil enforcement (mode=2) for
# promoted [sysfil_class_modes] profiles in a disposable FreeBSD 16 arm64 VM
# under Vaahana HVF (docs/spec/jail-sysfil.md).
#
# Usage:
#   sh scripts/sysfil-enforce-vm-check.sh
#
# Environment overrides:
#   VAAHANA_BIN     default: $HOME/src/vaahana/target/release/vaahana
#   VAAHANA_UEFI    default: $HOME/src/vaahana/guest/uefi/vaahana-uefi.fd
#   BASE_RAW        default: $HOME/atrium-vm/vaahana-arm64/base.raw
#   ATRIUM_KERNEL   default: $HOME/atrium-vm/a5-kern/kernel/kernel
#   SYSROOT         default: <repo>/sysroot
#   VM_SSH_PORT     default: 2232
#   VAAHANA_LOCK    default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR    default: <repo>/scratch/sysfil-enforce-evidence
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
. "$ROOT/scripts/lib/vaahana-env.sh"

VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}"
VAAHANA_UEFI="${VAAHANA_UEFI:-$(vaahana_resolve_uefi vaahana-uefi.fd)}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
ATRIUM_KERNEL="${ATRIUM_KERNEL:-$HOME/atrium-vm/a5-kern/kernel/kernel}"
SYSROOT="${SYSROOT:-$ROOT/sysroot}"
VM_SSH_PORT="${VM_SSH_PORT:-2232}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/sysfil-enforce-evidence}"
CLANG="${CLANG:-/opt/homebrew/opt/llvm/bin/clang}"
LD_LLD="${LD_LLD:-/opt/homebrew/bin/ld.lld}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
POL="$ROOT/etc/jaild.policy.toml"
CLASSES="app calendar-store develop device fenestrad fuse-server networked renderer share-server terminal usb-driver"

# 30 checks:
#   1  prerequisites
#   2  cross-build (sysfil-enforce-test + sysfil-probe)
#   3  security.jail.param.sysfil.mode present
#   4-25  11 promoted classes * (probe mode=2 & denied=0, positive+negative enforce & seen.*)
#   26 immutability (jail -m cannot change sysfil.mode)
#   27 inherit-and-narrow (child jail cannot loosen mode=2 to 1)
#   28 policy default enforce mode (base resolves to sysfil.mode=2)
#   29 clean PSCI SYSTEM_OFF poweroff
#   30 disposable vm.raw cleanup via disposable-vm-cleanup.py
gate_begin sysfil-enforce 30

[ -x "$VAAHANA_BIN" ] || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI" ] || gate_abort "VAAHANA_UEFI missing: $VAAHANA_UEFI"
[ -f "$BASE_RAW" ] || gate_abort "BASE_RAW missing: $BASE_RAW"
[ -f "$SYSROOT/usr/lib/Scrt1.o" ] && [ -f "$SYSROOT/libexec/ld-elf.so.1" ] \
    || gate_abort "sysroot incomplete in $SYSROOT"
[ -x "$CLANG" ] || gate_abort "clang missing: $CLANG"
[ -x "$LD_LLD" ] || gate_abort "ld.lld missing: $LD_LLD"
[ -x "$LLVM_STRIP" ] || gate_abort "llvm-strip missing: $LLVM_STRIP"
[ -f "$POL" ] || gate_abort "policy missing: $POL"
ok "prerequisites (arm64, vaahana, uefi, base.raw, sysroot, clang, ld.lld, policy)"

mkdir -p "$EVIDENCE_DIR"

TEST_BIN="$EVIDENCE_DIR/sysfil-enforce-test"
"$CLANG" --target=aarch64-unknown-freebsd16.0 --sysroot="$SYSROOT" \
    -fuse-ld="$LD_LLD" -O2 -Wall -Werror \
    -o "$TEST_BIN" "$ROOT/scripts/sysfil/sysfil-enforce-test.c" \
    || gate_abort "cross-build sysfil-enforce-test.c"
(cd "$ROOT/scripts/sysfil/sysfil-probe" && cargo build -q --release --target aarch64-unknown-freebsd) \
    || gate_abort "cross-build sysfil-probe"
PROBE_BIN="$ROOT/scripts/sysfil/sysfil-probe/target/aarch64-unknown-freebsd/release/sysfil-probe"
[ -x "$PROBE_BIN" ] || gate_abort "sysfil-probe binary missing after build: $PROBE_BIN"
ok "cross-build sysfil-enforce-test and sysfil-probe (aarch64-unknown-freebsd)"

# Resolve every class using resolve-profile.py with NO mode override so the
# test directly proves [sysfil] mode=2 and [sysfil_class_modes] enforce
# mode=2 across all 11 classes and the base profile.
PARAMS_FILE="$EVIDENCE_DIR/resolved-params.sh"
: > "$PARAMS_FILE"
for cls in $CLASSES base; do
    p=$(python3 -I "$ROOT/scripts/sysfil/resolve-profile.py" "$POL" "$cls") \
        || gate_abort "resolve-profile.py failed for $cls"
    var=$(printf '%s' "$cls" | tr '-' '_')
    printf "PARAMS_%s='%s'\n" "$var" "$p" >> "$PARAMS_FILE"
done

RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$ATRIUM_KERNEL" \
    "$VM_SSH_PORT" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$LLVM_STRIP" \
    "$TEST_BIN" "$PROBE_BIN" "$PARAMS_FILE" "$RESULTS_FILE" "$CLASSES" <<'PY'
import fcntl
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

(ROOT, VAAHANA, UEFI, BASE_RAW, ATRIUM_KERNEL,
 VM_SSH_PORT, LOCK_PATH, EVIDENCE_DIR, LLVM_STRIP,
 TEST_BIN, PROBE_BIN, PARAMS_FILE, RESULTS_FILE, CLASSES_STR) = sys.argv[1:15]
CLASSES = CLASSES_STR.split()

VMDIR = os.path.join(os.path.expanduser("~/atrium-vm"), f"sysfil-enforce-{os.getpid()}")
os.makedirs(VMDIR, exist_ok=True)
RUN_RAW = os.path.join(VMDIR, "vm.raw")
STAGE_TAR = os.path.join(VMDIR, "stage.tar")
CTL_SOCK = os.path.join(VMDIR, "ctl.sock")
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "sysfil-enforce-serial.log")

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

def send_cmd(proc, reader, cmd, marker, timeout_s=120):
    p0 = reader.pos()
    full = f"{cmd}; printf '\\n__%s__\\n' {marker}\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i+16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

has_atrium_kernel = os.path.isfile(ATRIUM_KERNEL)
try:
    with tempfile.TemporaryDirectory(prefix="sysfil-stage-") as td:
        with tarfile.open(STAGE_TAR, "w") as tf:
            for arcname, hostpath, strip in (
                ("sysfil-enforce-test", TEST_BIN, True),
                ("sysfil-probe", PROBE_BIN, True),
                ("resolved-params.sh", PARAMS_FILE, False),
            ):
                dst = os.path.join(td, arcname)
                shutil.copy2(hostpath, dst)
                if strip:
                    subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
                tf.add(dst, arcname=arcname)
            if has_atrium_kernel:
                tf.add(ATRIUM_KERNEL, arcname="atrium-kernel/kernel")
    sz = os.path.getsize(STAGE_TAR)
    pad = (4096 - (sz % 4096)) % 4096
    if pad:
        with open(STAGE_TAR, "ab") as f:
            f.write(b"\0" * pad)
except Exception:
    for p_rm in (STAGE_TAR,):
        if os.path.exists(p_rm):
            os.unlink(p_rm)
    shutil.rmtree(VMDIR, ignore_errors=True)
    raise

rows = []
poweroff_rc = -1
cleanup_rc = 1
proc = None
lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    vmm_cmd = [
        VAAHANA, "run",
        "--kernel", UEFI,
        "--smp", "4",
        "--mem", "2G",
        "--disk", RUN_RAW,
        "--disk", STAGE_TAR,
        "--hostfwd", f"{VM_SSH_PORT}:22",
        "--control", CTL_SOCK,
    ]
    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 240)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        boot_info = send_cmd(proc, reader, "uname -a; M=$(sysctl -n security.jail.param.sysfil.mode 2>&1); printf 'SYSFIL_VAL=%s\\n' \"$M\"", "K0", 60)
        sysfil_ready = bool(re.search(r"^SYSFIL_VAL=\d+\r?$", boot_info, re.M))
        if not sysfil_ready:
            base_uname = next((ln.strip() for ln in boot_info.splitlines() if ln.startswith("FreeBSD ")), "unknown")
            if has_atrium_kernel:
                prep = send_cmd(
                    proc, reader,
                    "mkdir -p /boot/kernel.atrium /var/tmp/sysfil-test && "
                    "tar xf /dev/vtbd1 -C /var/tmp/sysfil-test && "
                    "mv /var/tmp/sysfil-test/atrium-kernel/kernel /boot/kernel.atrium/kernel && "
                    "chmod 555 /boot/kernel.atrium/kernel && "
                    "nextboot -k kernel.atrium && printf 'NB_%s\\n' OK",
                    "KPREP", 120,
                )
                if not re.search(r"^NB_OK\r?$", prep, re.M):
                    rows.append(("sysfil_sysctl", 1, f"base.raw ({base_uname}) lacked sysfil.mode and staging {ATRIUM_KERNEL} failed"))
                else:
                    p_reb = reader.pos()
                    proc.stdin.write(b"shutdown -r now\r")
                    proc.stdin.flush()
                    _, p2 = reader.wait_for(rb"login:", 240, start_pos=p_reb)
                    proc.stdin.write(b"root\r")
                    proc.stdin.flush()
                    reader.wait_for(rb"root@.*#", 60, start_pos=p2)
                    k2 = send_cmd(proc, reader, "uname -a; M=$(sysctl -n security.jail.param.sysfil.mode 2>&1); printf 'SYSFIL_VAL=%s\\n' \"$M\"", "K1", 60)
                    k2_uname = next((ln.strip() for ln in k2.splitlines() if ln.startswith("FreeBSD ")), "unknown")
                    m_val = re.search(r"^SYSFIL_VAL=(\d+)\r?$", k2, re.M)
                    if m_val:
                        sysfil_ready = True
                        rows.append(("sysfil_sysctl", 0, f"base.raw lacked sysfil ({base_uname}); booted {ATRIUM_KERNEL} ({k2_uname}), security.jail.param.sysfil.mode={m_val.group(1)}"))
                    else:
                        rows.append(("sysfil_sysctl", 1, f"rebooted {ATRIUM_KERNEL} ({k2_uname}) still lacks security.jail.param.sysfil.mode"))
            else:
                rows.append(("sysfil_sysctl", 1, f"base.raw ({base_uname}) lacks security.jail.param.sysfil.mode and no ATRIUM_KERNEL found at {ATRIUM_KERNEL}"))
        else:
            k0_uname = next((ln.strip() for ln in boot_info.splitlines() if ln.startswith("FreeBSD ")), "unknown")
            send_cmd(proc, reader, "mkdir -p /var/tmp/sysfil-test && tar xf /dev/vtbd1 -C /var/tmp/sysfil-test", "STAGE", 120)
            rows.append(("sysfil_sysctl", 0, f"native kernel ({k0_uname}) has security.jail.param.sysfil.mode"))

        if sysfil_ready:
            send_cmd(proc, reader, "chmod 755 /var/tmp/sysfil-test /var/tmp/sysfil-test/sysfil-enforce-test /var/tmp/sysfil-test/sysfil-probe", "CHMOD", 30)
            for cls in CLASSES:
                var = cls.replace("-", "_")
                j = f"sf_{var}"
                net_args = "ip4=inherit ip6=inherit" if cls in ("networked", "share-server", "terminal", "develop") else ""
                probe_cmd = (
                    f". /var/tmp/sysfil-test/resolved-params.sh && "
                    f"eval \"P=\\$PARAMS_{var}\" && "
                    f"jail -r {j} >/dev/null 2>&1 || true; "
                    f"jail -c name={j} path=/ persist {net_args} $P >/dev/null && "
                    f"M=$(jls -j {j} -h sysfil.mode | tail -1) && "
                    f"jexec -U nobody {j} /var/tmp/sysfil-test/sysfil-probe && "
                    f"D=$(jls -j {j} -h sysfil.denied | tail -1) && "
                    f"echo \"PROBE_RES mode=$M denied=$D\"; "
                    f"jail -r {j} >/dev/null 2>&1 || true"
                )
                p_out = send_cmd(proc, reader, probe_cmd, f"PR_{var}", 60)
                with open(os.path.join(EVIDENCE_DIR, f"class-{cls}-probe.log"), "w") as f:
                    f.write(p_out)
                if "sysfil-probe ok" in p_out and "PROBE_RES mode=2 denied=0" in p_out:
                    rows.append((f"class_{cls}_probe", 0, "mode=2, sysfil-probe ok, sysfil.denied=0"))
                else:
                    rows.append((f"class_{cls}_probe", 1, p_out.strip().replace("\r", "").replace("\n", " | ")[-240:]))

                enf_cmd = (
                    f". /var/tmp/sysfil-test/resolved-params.sh && "
                    f"eval \"P=\\$PARAMS_{var}\" && "
                    f"jail -r {j} >/dev/null 2>&1 || true; "
                    f"jail -c name={j} path=/ persist {net_args} $P >/dev/null && "
                    f"jexec -U nobody {j} /var/tmp/sysfil-test/sysfil-enforce-test {cls}; RC=$?; "
                    f"D=$(jls -j {j} -h sysfil.denied | tail -1); "
                    f"SS=$(jls -j {j} -h sysfil.seen.syscalls | tail -1); "
                    f"SI=$(jls -j {j} -h sysfil.seen.ioctls | tail -1); "
                    f"SO=$(jls -j {j} -h sysfil.seen.sockopts | tail -1); "
                    f"SF=$(jls -j {j} -h sysfil.seen.families | tail -1); "
                    f"echo \"ENF_RES rc=$RC denied=$D sys=$SS ioctl=$SI sockopt=$SO fam=$SF\"; "
                    f"jail -r {j} >/dev/null 2>&1 || true"
                )
                e_out = send_cmd(proc, reader, enf_cmd, f"ENF_{var}", 60)
                with open(os.path.join(EVIDENCE_DIR, f"class-{cls}-enforce.log"), "w") as f:
                    f.write(e_out)
                m = re.search(r"ENF_RES rc=(\d+) denied=(\d+) sys=([^\r\n]*) ioctl=([^\r\n]*) sockopt=([^\r\n]*) fam=([^\r\n]*)", e_out)
                if m and int(m.group(1)) == 0 and int(m.group(2)) > 0 \
                   and "kqueuex" in m.group(3) \
                   and "0x80306664" in m.group(4) \
                   and "0xffff:4096" in m.group(5) \
                   and "route" in m.group(6):
                    rows.append((f"class_{cls}_enforce", 0, f"denied={m.group(2)} seen_sys={m.group(3)} seen_fam={m.group(6)}"))
                else:
                    rows.append((f"class_{cls}_enforce", 1, e_out.strip().replace("\r", "").replace("\n", " | ")[-280:]))

            # Immutability: jail -m cannot alter sysfil.mode on a running jail.
            imm_cmd = (
                "jail -r sf_imm >/dev/null 2>&1 || true; "
                "jail -c name=sf_imm path=/ persist sysfil.mode=2 sysfil.families=unix >/dev/null && "
                "jail -m name=sf_imm sysfil.mode=1 2>&1; MRC=$?; "
                "M=$(jls -j sf_imm -h sysfil.mode | tail -1); "
                "jail -r sf_imm >/dev/null 2>&1 || true; "
                "echo \"IMM_RES mrc=$MRC mode=$M\""
            )
            imm_out = send_cmd(proc, reader, imm_cmd, "IMM", 30)
            m = re.search(r"IMM_RES mrc=(\d+) mode=(\d+)", imm_out)
            if m and int(m.group(1)) != 0 and m.group(2) == "2":
                rows.append(("immutability_jail_update_refused", 0, "jail -m sysfil.mode=1 refused, mode stays 2"))
            else:
                rows.append(("immutability_jail_update_refused", 1, imm_out.strip().replace("\r", "").replace("\n", " | ")))

            # Inherit-and-narrow: a child jail inside a mode=2 jail cannot loosen to mode=1.
            inh_cmd = (
                ". /var/tmp/sysfil-test/resolved-params.sh && "
                "eval \"P=\\$PARAMS_terminal\" && "
                "SY=$(printf '%s' \"$P\" | tr ' ' '\\n' | sed -n 's/^sysfil.syscalls=//p') && "
                "jail -r sf_par >/dev/null 2>&1 || true; "
                "jail -c name=sf_par path=/ persist children.max=1 sysfil.mode=2 sysfil.syscalls=\"${SY},jail_set,jail_get,jail_remove,jail_attach\" >/dev/null && "
                "jexec sf_par jail -c name=ch path=/ persist sysfil.mode=1 >/dev/null && "
                "CM=$(jls -j sf_par.ch -h sysfil.mode | tail -1); "
                "jail -r sf_par.ch >/dev/null 2>&1 || true; "
                "jail -r sf_par >/dev/null 2>&1 || true; "
                "echo \"INH_RES mode=$CM\""
            )
            inh_out = send_cmd(proc, reader, inh_cmd, "INH", 30)
            m = re.search(r"INH_RES mode=(\d+)", inh_out)
            if m and m.group(1) == "2":
                rows.append(("inherit_and_narrow", 0, "child asked mode=1, kernel enforced mode=2"))
            else:
                rows.append(("inherit_and_narrow", 1, inh_out.strip().replace("\r", "").replace("\n", " | ")))

            # Policy default mode=2: `base` (with no [sysfil_class_modes] entry)
            # resolves to enforcing mode (`mode=2`) via [sysfil] mode=2.
            base_cmd = (
                ". /var/tmp/sysfil-test/resolved-params.sh && "
                "jail -r sf_base >/dev/null 2>&1 || true; "
                "jail -c name=sf_base path=/ persist $PARAMS_base >/dev/null && "
                "M=$(jls -j sf_base -h sysfil.mode | tail -1) && "
                "jexec -U nobody sf_base /var/tmp/sysfil-test/sysfil-probe && "
                "D=$(jls -j sf_base -h sysfil.denied | tail -1) && "
                "echo \"BASE_RES mode=$M denied=$D\"; "
                "jail -r sf_base >/dev/null 2>&1 || true"
            )
            base_out = send_cmd(proc, reader, base_cmd, "BASE", 60)
            if "sysfil-probe ok" in base_out and "BASE_RES mode=2 denied=0" in base_out:
                rows.append(("policy_default_enforce_mode", 0, "base mode=2, sysfil-probe ok, sysfil.denied=0"))
            else:
                rows.append(("policy_default_enforce_mode", 1, base_out.strip().replace("\r", "").replace("\n", " | ")))

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)
        rows.append(("clean_poweroff", 0 if poweroff_rc == 0 else 1, f"PSCI SYSTEM_OFF rc={poweroff_rc}"))
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    if os.path.exists(CTL_SOCK):
        os.unlink(CTL_SOCK)
    cl = subprocess.run(["python3", os.path.join(ROOT, "scripts/disposable-vm-cleanup.py"), VMDIR, "vm.raw"],
                        capture_output=True, text=True)
    if cl.stdout.strip():
        print(cl.stdout.strip())
    if cl.stderr.strip():
        print(cl.stderr.strip(), file=sys.stderr)
    cleanup_rc = 0 if (cl.returncode == 0 and not os.path.exists(RUN_RAW)) else 1
    if os.path.isdir(VMDIR) and not os.listdir(VMDIR):
        os.rmdir(VMDIR)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

rows.append(("disposable_cleanup", cleanup_rc, "vm.raw removed via disposable-vm-cleanup.py"))
with open(RESULTS_FILE, "w") as rf:
    for name, rc, detail in rows:
        rf.write(f"{name}\t{rc}\t{detail}\n")
PY
py_rc=$?
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

while IFS='	' read -r name rc detail; do
    if [ "$rc" = "0" ]; then
        ok "$name ($detail)"
    else
        bad "$name ($detail)"
    fi
done < "$RESULTS_FILE"

gate_end
