#!/bin/sh
# tpm-iommu-vm-check.sh: disposable ARCH=amd64 Vaahana VM gate for TPM=1
# (--tpm-state), /dev/tpm0 TPM2_GetCapability, and hw.dmar.enable / IOMMU probe.
#
# Usage:
#   sh scripts/tpm-iommu-vm-check.sh
#
# Environment overrides:
#   BASE_RAW      default: $HOME/atrium-vm/vaahana-amd64/base.raw (fallback: $HOME/atrium-vm-amd64/vm.raw)
#   VM_SSH_PORT   default: 2231
#   VAAHANA_LOCK  default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR  default: <repo>/scratch/tpm-iommu-evidence
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

HOST_OS="$(uname -s)"
if [ "$HOST_OS" = Darwin ] && [ "${_VAAHANA_LOCKED:-0}" != 1 ]; then
    exec python3 - "$0" "${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}" "$@" <<'PY'
import fcntl, os, sys
lock_fd = os.open(sys.argv[2], os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
os.set_inheritable(lock_fd, True)
os.environ["_VAAHANA_LOCKED"] = "1"
os.execvp("sh", ["sh", sys.argv[1], *sys.argv[3:]])
PY
fi

gate_begin tpm-iommu-vm-check 9

VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN="$HOME/girivs82/vaahana/target/release/vaahana"
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"

VAAHANA_UEFI_X86="${VAAHANA_UEFI_X86:-$HOME/src/vaahana/guest/uefi/vaahana-uefi-x86.fd}"
[ -f "$VAAHANA_UEFI_X86" ] || VAAHANA_UEFI_X86="$HOME/girivs82/vaahana/guest/uefi/vaahana-uefi-x86.fd"

BASE_RAW="${BASE_RAW:-}"
if [ -z "$BASE_RAW" ]; then
    if [ -f "$HOME/atrium-vm/vaahana-amd64/base.raw" ]; then
        BASE_RAW="$HOME/atrium-vm/vaahana-amd64/base.raw"
    elif [ -f "$HOME/atrium-vm-amd64/vm.raw" ]; then
        BASE_RAW="$HOME/atrium-vm-amd64/vm.raw"
    fi
fi

VM_SSH_PORT="${VM_SSH_PORT:-2231}"
KEY="$HOME/.ssh/fresco_bsd_ed25519"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/tpm-iommu-evidence}"

[ -x "$VAAHANA_BIN" ] || gate_abort "VAAHANA_BIN missing or not executable: $VAAHANA_BIN"
[ -f "$VAAHANA_UEFI_X86" ] || gate_abort "VAAHANA_UEFI_X86 missing: $VAAHANA_UEFI_X86"
[ -n "$BASE_RAW" ] && [ -f "$BASE_RAW" ] || gate_abort "missing amd64 base raw image"
command -v python3 >/dev/null 2>&1 || gate_abort "missing python3"
[ -f "$KEY" ] || ssh-keygen -q -t ed25519 -N '' -f "$KEY"

python3 - "$VM_SSH_PORT" <<'PY' || gate_abort "VM_SSH_PORT=$VM_SSH_PORT is invalid or already in use"
import socket, sys
port = int(sys.argv[1])
if not 1024 <= port <= 65535 or port == 2222:
    sys.exit(1)
with socket.socket() as sock:
    sock.bind(("127.0.0.1", port))
PY

ok "prerequisites (amd64, base=$BASE_RAW, ssh_port=$VM_SSH_PORT)"

mkdir -p "$HOME/atrium-vm" "$EVIDENCE_DIR"
RUN_DIR="$(mktemp -d "$HOME/atrium-vm/tpm-iommu-gate.XXXXXX")" || gate_abort "mktemp failed"
TPM_STATE_DIR="$RUN_DIR/tpm-state"
export VMDIR="$RUN_DIR" VM_SSH_PORT TPM_STATE_DIR

cleanup() {
    rc=$?
    if [ -f "$RUN_DIR/vaahana.pid" ]; then
        vpid="$(cat "$RUN_DIR/vaahana.pid" 2>/dev/null || true)"
        if [ -n "$vpid" ] && kill -0 "$vpid" 2>/dev/null; then
            kill "$vpid" 2>/dev/null || true
            sleep 2
            kill -KILL "$vpid" 2>/dev/null || true
        fi
    fi
    if [ -f "$RUN_DIR/vm.raw" ]; then
        python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$RUN_DIR" vm.raw >/dev/null 2>&1 || rm -f "$RUN_DIR/vm.raw"
    fi
    cp -f "$RUN_DIR"/*.log "$EVIDENCE_DIR"/ 2>/dev/null || true
    rm -rf "$RUN_DIR"
    exit "$rc"
}
trap cleanup EXIT INT TERM

# Check 2 & 3: aarch64 TPM=1 must fail loudly (never silently ignored).
err_run="$(ARCH=aarch64 TPM=1 VMDIR="$RUN_DIR" sh "$ROOT/scripts/run-vm.sh" 2>&1 || true)"
case "$err_run" in
    *"does not yet expose --tpm-state"*) ok "run-vm.sh ARCH=aarch64 TPM=1 fails loudly" ;;
    *) bad "run-vm.sh ARCH=aarch64 TPM=1 unexpected output: $err_run" ;;
esac

if [ "$HOST_OS" = Darwin ]; then
    cp -c "$BASE_RAW" "$RUN_DIR/vm.raw" || gate_abort "cp -c $BASE_RAW failed"
else
    cp --reflink=auto --sparse=always "$BASE_RAW" "$RUN_DIR/vm.raw" || gate_abort "clone $BASE_RAW failed"
fi

err_cloud="$(ARCH=aarch64 TPM=1 VMDIR="$RUN_DIR" sh "$ROOT/scripts/cloud-vm.sh" up 2>&1 || true)"
case "$err_cloud" in
    *"does not yet expose --tpm-state"*) ok "cloud-vm.sh ARCH=aarch64 TPM=1 fails loudly" ;;
    *) bad "cloud-vm.sh ARCH=aarch64 TPM=1 unexpected output: $err_cloud" ;;
esac

# Check 4: Boot via run-vm.sh with ARCH=amd64 TPM=1, verify 0700 tpm-state and
# /dev/tpm0 on serial, ensure sshd + vssh key + hw.dmar.enable="1" in loader.conf,
# and shut down cleanly so the next boot exercises cloud-vm.sh up + vssh + vshutdown.
PUBKEY="$(cut -d' ' -f1,2 "$KEY.pub")"
if python3 - "$ROOT" "$RUN_DIR" "$VM_SSH_PORT" "$PUBKEY" <<'PY'
import os, re, subprocess, sys, threading, time

root, run_dir, ssh_port, pubkey = sys.argv[1:5]
log_path = os.path.join(run_dir, "run-vm-pass.log")

class Reader:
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

    def wait_for(self, pat, timeout_s=300, start=0):
        rx = re.compile(pat)
        deadline = time.monotonic() + timeout_s
        with self.cond:
            while True:
                m = rx.search(self.buf, start)
                if m:
                    return bytes(self.buf[start:m.end()]), m.end()
                if self.eof:
                    raise RuntimeError(f"vaahana EOF waiting for {pat!r}")
                rem = deadline - time.monotonic()
                if rem <= 0:
                    raise TimeoutError(f"timeout waiting for {pat!r}")
                self.cond.wait(timeout=min(rem, 1.0))

    def pos(self):
        with self.cond:
            return len(self.buf)

def send_cmd(proc, r, line, tag, timeout_s=120):
    p0 = r.pos()
    full = f"{line}; printf '\\n__{tag}__\\n'\r".encode()
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i + 16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = r.wait_for(rb"\n__" + tag.encode() + rb"__\r?\n", timeout_s, start=p0)
    return out.decode(errors="replace")

env = os.environ.copy()
env["ARCH"] = "amd64"
env["TPM"] = "1"
env["VMDIR"] = run_dir
env["VM_SSH_PORT"] = ssh_port
env["TPM_STATE_DIR"] = os.path.join(run_dir, "tpm-state")

with open(log_path, "wb") as logf:
    proc = subprocess.Popen(
        ["sh", os.path.join(root, "scripts", "run-vm.sh")],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        env=env,
    )
    try:
        r = Reader(proc, logf)
        _, p = r.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        r.wait_for(rb"root@.*#", 60, start=p)

        out = send_cmd(proc, r, "test -c /dev/tpm0 && echo TPM0_PRESENT", "TPM0", 30)
        if "TPM0_PRESENT" not in out:
            raise RuntimeError(f"/dev/tpm0 missing on run-vm.sh pass: {out}")

        for idx, line in enumerate([
            "sysrc sshd_enable=YES",
            "mkdir -p /root/.ssh && chmod 700 /root/.ssh",
            f"grep -Fqx '{pubkey}' /root/.ssh/authorized_keys 2>/dev/null || printf '%s\\n' '{pubkey}' >> /root/.ssh/authorized_keys; chmod 600 /root/.ssh/authorized_keys",
            "grep -q '^PermitRootLogin prohibit-password' /etc/ssh/sshd_config || printf '\\nPermitRootLogin prohibit-password\\nPubkeyAuthentication yes\\n' >> /etc/ssh/sshd_config",
            "grep -q '^hw.dmar.enable=' /boot/loader.conf 2>/dev/null || echo 'hw.dmar.enable=\"1\"' >> /boot/loader.conf",
            "service sshd keygen",
        ]):
            send_cmd(proc, r, line, f"PREP{idx}", 120)

        proc.stdin.write(b"sync; shutdown -p now\r")
        proc.stdin.flush()
        rc = proc.wait(timeout=180)
        if rc != 0:
            raise RuntimeError(f"run-vm.sh exited with {rc}")
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
PY
then
    tpm_mode="$(stat -f %Lp "$TPM_STATE_DIR" 2>/dev/null || stat -c %a "$TPM_STATE_DIR" 2>/dev/null || echo unknown)"
    check "run-vm.sh ARCH=amd64 TPM=1 (tpm-state mode 700, /dev/tpm0)" 700 "$tpm_mode"
else
    bad "run-vm.sh ARCH=amd64 TPM=1 boot/prep failed (see $RUN_DIR/run-vm-pass.log)"
    gate_end
    exit 1
fi

rm -f "$RUN_DIR/vaahana.pid" "$RUN_DIR/ctl.sock"

# Check 5: Boot via cloud-vm.sh up with ARCH=amd64 TPM=1.
if ARCH=amd64 TPM=1 VMDIR="$RUN_DIR" VM_SSH_PORT="$VM_SSH_PORT" TPM_STATE_DIR="$TPM_STATE_DIR" \
    sh "$ROOT/scripts/cloud-vm.sh" up >"$RUN_DIR/cloud-up.log" 2>&1; then
    ok "cloud-vm.sh ARCH=amd64 TPM=1 up (ssh ready on port $VM_SSH_PORT)"
else
    bad "cloud-vm.sh ARCH=amd64 TPM=1 up failed (see $RUN_DIR/cloud-up.log)"
    gate_end
    exit 1
fi

# Check 6: Probe /dev/tpm0 from inside the guest using a raw TPM2_GetCapability command.
TPM_PROBE_OUT="$RUN_DIR/tpm-probe.txt"
if VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" 'sh -s' >"$TPM_PROBE_OUT" 2>&1 <<'GUEST_TPM'
set -eu
test -c /dev/tpm0
ls -la /dev/tpm0
cat > /tmp/tpm_getcap.c <<'EOF'
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static uint32_t be32(const uint8_t *p) {
    return ((uint32_t)p[0] << 24) | ((uint32_t)p[1] << 16) |
           ((uint32_t)p[2] << 8) | (uint32_t)p[3];
}
static uint16_t be16(const uint8_t *p) {
    return ((uint16_t)p[0] << 8) | (uint16_t)p[1];
}

int main(void) {
    /* TPM2_GetCapability(TPM_CAP_TPM_PROPERTIES, PT_FIXED=0x100, count=16) */
    static const uint8_t cmd[22] = {
        0x80, 0x01,             /* tag: TPM2_ST_NO_SESSIONS */
        0x00, 0x00, 0x00, 0x16, /* commandSize: 22 */
        0x00, 0x00, 0x01, 0x7a, /* commandCode: TPM2_CC_GetCapability */
        0x00, 0x00, 0x00, 0x06, /* capability: TPM2_CAP_TPM_PROPERTIES */
        0x00, 0x00, 0x01, 0x00, /* property: TPM2_PT_FIXED */
        0x00, 0x00, 0x00, 0x10, /* propertyCount: 16 */
    };
    uint8_t rsp[4096];
    int fd = open("/dev/tpm0", O_RDWR);
    if (fd < 0) {
        fprintf(stderr, "open(/dev/tpm0): %s\n", strerror(errno));
        return 1;
    }
    ssize_t w = write(fd, cmd, sizeof(cmd));
    if (w != (ssize_t)sizeof(cmd)) {
        fprintf(stderr, "write(/dev/tpm0): %zd (%s)\n", w, strerror(errno));
        close(fd);
        return 1;
    }
    ssize_t n = read(fd, rsp, sizeof(rsp));
    close(fd);
    if (n < 19) {
        fprintf(stderr, "short TPM response: %zd\n", n);
        return 1;
    }
    uint16_t tag = be16(rsp);
    uint32_t size = be32(rsp + 2);
    uint32_t rc = be32(rsp + 6);
    uint8_t more = rsp[10];
    uint32_t cap = be32(rsp + 11);
    uint32_t count = be32(rsp + 15);
    printf("tpm2_resp tag=0x%04x size=%u read=%zd rc=0x%08x more=%u cap=0x%08x count=%u\n",
           tag, size, n, rc, more, cap, count);
    if (tag != 0x8001 || rc != 0 || size != (uint32_t)n || cap != 6 || count == 0) {
        return 2;
    }
    for (uint32_t i = 0; i < count; i++) {
        size_t off = 19 + (size_t)i * 8;
        if (off + 8 > (size_t)n) {
            fprintf(stderr, "truncated property %u\n", i);
            return 3;
        }
        uint32_t prop = be32(rsp + off);
        uint32_t val = be32(rsp + off + 4);
        printf("  pt[0x%04x]=0x%08x\n", prop, val);
    }
    return 0;
}
EOF
cc -O2 -Wall -Wextra -Werror -o /tmp/tpm_getcap /tmp/tpm_getcap.c
/tmp/tpm_getcap
rm -f /tmp/tpm_getcap /tmp/tpm_getcap.c
GUEST_TPM
then
    sed 's/^/    /' "$TPM_PROBE_OUT"
    if grep -q 'rc=0x00000000' "$TPM_PROBE_OUT" && grep -q 'pt\[0x0100\]=' "$TPM_PROBE_OUT"; then
        ok "guest /dev/tpm0 responds to TPM2_GetCapability (rc=0x00000000)"
    else
        bad "guest /dev/tpm0 TPM2_GetCapability response invalid"
    fi
else
    sed 's/^/    /' "$TPM_PROBE_OUT" || true
    bad "guest /dev/tpm0 probe failed"
fi

# Check 7: Probe hw.dmar.enable and DMAR ACPI/sysctl state in the guest.
IOMMU_PROBE_OUT="$RUN_DIR/iommu-probe.txt"
if VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" 'sh -s' >"$IOMMU_PROBE_OUT" 2>&1 <<'GUEST_IOMMU'
set -eu
echo "loader.conf:"
cat /boot/loader.conf
echo "kenv hw.dmar.enable=$(kenv -q hw.dmar.enable || echo unset)"
echo "kern.conftxt (IOMMU/TPM):"
sysctl -n kern.conftxt | grep -E '^(options[[:space:]]+IOMMU|options[[:space:]]+RANDOM_ENABLE_TPM|device[[:space:]]+tpm)' || true
echo "sysctl hw.iommu:"
sysctl hw.iommu || true
echo "sysctl hw.dmar:"
sysctl hw.dmar 2>&1 || true
echo "acpidump signatures:"
acpidump -t | grep -E 'Signature=|DMAR|TPM2' || true
echo "dmesg (tpm|dmar|iommu):"
dmesg | grep -iE 'tpm|dmar|iommu' || true
GUEST_IOMMU
then
    sed 's/^/    /' "$IOMMU_PROBE_OUT"
    dmar_val="$(awk -F= '/^kenv hw\.dmar\.enable=/{print $2}' "$IOMMU_PROBE_OUT" | tr -d '\r')"
    check "guest kenv hw.dmar.enable and IOMMU/DMAR probe" "1" "$dmar_val"
else
    sed 's/^/    /' "$IOMMU_PROBE_OUT" || true
    bad "guest hw.dmar.enable / IOMMU probe failed"
fi

# Check 8: Clean shutdown via vshutdown (fallback to control/cloud-vm.sh down only if refused).
if VMDIR="$RUN_DIR" VM_SSH_PORT="$VM_SSH_PORT" sh "$ROOT/scripts/vshutdown" >"$RUN_DIR/vshutdown.log" 2>&1; then
    sed 's/^/    /' "$RUN_DIR/vshutdown.log"
    ok "clean shutdown via vshutdown"
else
    sed 's/^/    /' "$RUN_DIR/vshutdown.log" || true
    if VMDIR="$RUN_DIR" VM_SSH_PORT="$VM_SSH_PORT" sh "$ROOT/scripts/cloud-vm.sh" down >"$RUN_DIR/cloud-down.log" 2>&1; then
        sed 's/^/    /' "$RUN_DIR/cloud-down.log"
        ok "clean shutdown via cloud-vm.sh down"
    else
        bad "VM shutdown failed"
    fi
fi

# Check 9: Clean up temporary .raw disk via disposable-vm-cleanup.py.
if python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$RUN_DIR" vm.raw >"$RUN_DIR/cleanup.log" 2>&1 \
    && [ ! -e "$RUN_DIR/vm.raw" ]; then
    sed 's/^/    /' "$RUN_DIR/cleanup.log"
    ok "disposable raw disk cleaned up via disposable-vm-cleanup.py"
else
    sed 's/^/    /' "$RUN_DIR/cleanup.log" || true
    bad "disposable-vm-cleanup.py failed to remove $RUN_DIR/vm.raw"
fi

gate_end
