#!/bin/sh
# arca-tpm-vm-check.sh: disposable ARCH=amd64 TPM=1 Vaahana VM gate for Arca P2+P3+P4
# (`docs/spec/tpm-boot.md` §4, §8 P2-P4):
#   - devfs ruleset [atrium_arca=32] unhides /dev/tpm0 mode 0600 user 65020 (_arca)
#   - arcad migrates Tier N machine.key -> PolicyAuthorize-sealed machine.tpm + tpm.pin (0600)
#   - machine store persists across arcad restarts via /dev/tpm0
#   - P3: user store requires recovery key, binds root to TPM user.tpm (ARCAHDR3),
#         refuses wrong passcode, supports rewrap passcode change + recovery key recover
#   - P4: DBSC + BE=0 device-bound passkeys execute TPM2_Sign, persona secret rotation/destroy
#   - NV monotonic rollback counter rejects a rolled-back store header
#   - changed PCR 9 causes arcad to fail closed (machine store LOCKED)
#
# Usage:
#   sh scripts/arca-tpm-vm-check.sh
#
# Environment overrides:
#   BASE_RAW      default: $HOME/atrium-vm/vaahana-amd64/base.raw (fallback: $HOME/atrium-vm-amd64/vm.raw)
#   VM_SSH_PORT   default: 2233
#   VAAHANA_LOCK  default: /private/tmp/vaahana-mac-heavy.lock
#   EVIDENCE_DIR  default: <repo>/scratch/arca-tpm-evidence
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

gate_begin arca-tpm-vm-check 28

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

VM_SSH_PORT="${VM_SSH_PORT:-2233}"
KEY="$HOME/.ssh/fresco_bsd_ed25519"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/arca-tpm-evidence}"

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

# Check 2: Cross-build x86_64-unknown-freebsd arcad, arca-probe, and atrium-tpm on the host.
if (cd "$ROOT/arca/arcad" && cargo build --locked -q --release --target x86_64-unknown-freebsd --bin arcad --bin arca-probe) \
    && (cd "$ROOT/arca/atrium-tpm" && cargo build --locked -q --release --target x86_64-unknown-freebsd --bin atrium-tpm); then
    ok "cross-build x86_64-unknown-freebsd arcad, arca-probe, and atrium-tpm"
else
    gate_abort "x86_64-unknown-freebsd cross-build failed"
fi

ARCAD_BIN="$ROOT/arca/arcad/target/x86_64-unknown-freebsd/release/arcad"
PROBE_BIN="$ROOT/arca/arcad/target/x86_64-unknown-freebsd/release/arca-probe"
ATRIUM_TPM_BIN="$ROOT/arca/atrium-tpm/target/x86_64-unknown-freebsd/release/atrium-tpm"
[ -x "$ARCAD_BIN" ] && [ -x "$PROBE_BIN" ] && [ -x "$ATRIUM_TPM_BIN" ] || gate_abort "missing cross-built binaries"

mkdir -p "$HOME/atrium-vm" "$EVIDENCE_DIR"
RUN_DIR="$(mktemp -d "$HOME/atrium-vm/arca-tpm-gate.XXXXXX")" || gate_abort "mktemp failed"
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
    cp -f "$RUN_DIR"/*.txt "$EVIDENCE_DIR"/ 2>/dev/null || true
    rm -rf "$RUN_DIR"
    exit "$rc"
}
trap cleanup EXIT INT TERM

if [ "$HOST_OS" = Darwin ]; then
    cp -c "$BASE_RAW" "$RUN_DIR/vm.raw" || gate_abort "cp -c $BASE_RAW failed"
else
    cp --reflink=auto --sparse=always "$BASE_RAW" "$RUN_DIR/vm.raw" || gate_abort "clone $BASE_RAW failed"
fi

# Check 3: First boot via run-vm.sh ARCH=amd64 TPM=1 to prepare sshd and confirm /dev/tpm0.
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
            raise RuntimeError(f"/dev/tpm0 missing: {out}")

        for idx, line in enumerate([
            "sysrc sshd_enable=YES",
            "mkdir -p /root/.ssh && chmod 700 /root/.ssh",
            f"grep -Fqx '{pubkey}' /root/.ssh/authorized_keys 2>/dev/null || printf '%s\\n' '{pubkey}' >> /root/.ssh/authorized_keys; chmod 600 /root/.ssh/authorized_keys",
            "grep -q '^PermitRootLogin prohibit-password' /etc/ssh/sshd_config || printf '\\nPermitRootLogin prohibit-password\\nPubkeyAuthentication yes\\n' >> /etc/ssh/sshd_config",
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
    ok "run-vm.sh ARCH=amd64 TPM=1 serial prep (/dev/tpm0 present)"
else
    bad "run-vm.sh ARCH=amd64 TPM=1 serial prep failed (see $RUN_DIR/run-vm-pass.log)"
    gate_end
    exit 1
fi

rm -f "$RUN_DIR/vaahana.pid" "$RUN_DIR/ctl.sock"

# Check 4: Boot via cloud-vm.sh up with ARCH=amd64 TPM=1.
if ARCH=amd64 TPM=1 VMDIR="$RUN_DIR" VM_SSH_PORT="$VM_SSH_PORT" TPM_STATE_DIR="$TPM_STATE_DIR" \
    sh "$ROOT/scripts/cloud-vm.sh" up >"$RUN_DIR/cloud-up.log" 2>&1; then
    ok "cloud-vm.sh ARCH=amd64 TPM=1 up (ssh ready on port $VM_SSH_PORT)"
else
    bad "cloud-vm.sh ARCH=amd64 TPM=1 up failed (see $RUN_DIR/cloud-up.log)"
    gate_end
    exit 1
fi

# Check 5: Stage binaries + devfs.rules onto guest and verify SHA-256 hashes.
SSHOPT="-i $KEY -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=30"
g() { ssh $SSHOPT -p "$VM_SSH_PORT" root@localhost "$@"; }
put() { scp $SSHOPT -P "$VM_SSH_PORT" -q "$1" "root@localhost:$2"; }

g "mkdir -p /root/arca-tpm-test" >/dev/null 2>&1 || gate_abort "failed to create guest staging dir"
stage_ok=1
for f in "$ARCAD_BIN" "$PROBE_BIN" "$ATRIUM_TPM_BIN" "$ROOT/etc/atrium.devfs.rules"; do
    bn="$(basename "$f")"
    put "$f" "/root/arca-tpm-test/$bn" || { stage_ok=0; break; }
    lh="$(shasum -a 256 "$f" | awk '{print $1}')"
    gh="$(g "sha256 -q /root/arca-tpm-test/$bn" | tr -d '\r\n')"
    if [ "$lh" != "$gh" ]; then
        stage_ok=0
        break
    fi
done
if [ "$stage_ok" -eq 1 ]; then
    ok "staged arcad, arca-probe, atrium-tpm, atrium.devfs.rules with verified SHA-256"
else
    gate_abort "binary staging or SHA-256 check failed"
fi

# Check 6-11: Run live guest verification script over vssh.
GUEST_OUT="$RUN_DIR/guest-gate.txt"
if VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" 'sh -s' >"$GUEST_OUT" 2>&1 <<'GUEST_SCRIPT'
set -eu

# 1. Users + dirs for _arca (65020), _ostiarius (50093), and test services/peers.
pw usershow _arca >/dev/null 2>&1 || pw useradd _arca -u 65020 -d /nonexistent -s /usr/sbin/nologin
pw usershow _ostiarius >/dev/null 2>&1 || pw useradd _ostiarius -u 50093 -d /nonexistent -s /usr/sbin/nologin
pw usershow arcabt >/dev/null 2>&1 || pw useradd arcabt -u 50804 -d /nonexistent -s /usr/sbin/nologin
pw usershow arcasig >/dev/null 2>&1 || pw useradd arcasig -u 50805 -d /nonexistent -s /usr/sbin/nologin
pw usershow arcavol >/dev/null 2>&1 || pw useradd arcavol -u 50806 -d /nonexistent -s /usr/sbin/nologin
pw usershow arcabroker >/dev/null 2>&1 || pw useradd arcabroker -u 50807 -d /nonexistent -s /usr/sbin/nologin
pw usershow arcawork >/dev/null 2>&1 || pw useradd arcawork -u 50808 -d /nonexistent -s /usr/sbin/nologin
pw usershow arcasb >/dev/null 2>&1 || pw useradd arcasb -u 50809 -d /nonexistent -s /usr/sbin/nologin

mkdir -p /usr/local/bin
install -m 755 /root/arca-tpm-test/arcad /usr/local/bin/atrium-arcad-test
install -m 755 /root/arca-tpm-test/arca-probe /usr/local/bin/arca-probe-test
install -m 755 /root/arca-tpm-test/atrium-tpm /usr/local/bin/atrium-tpm-test

# 2. Load etc/atrium.devfs.rules and verify [atrium_arca=32] unhides tpm0 mode 0600 user 65020.
mkdir -p /usr/local/etc/atrium
cp /root/arca-tpm-test/atrium.devfs.rules /usr/local/etc/atrium/devfs.rules
if ! grep -q '/usr/local/etc/atrium/devfs.rules' /etc/rc.conf 2>/dev/null; then
    sysrc devfs_rulesets+=" /usr/local/etc/atrium/devfs.rules" >/dev/null 2>&1 || true
fi
sh -c '. /etc/rc.subr; load_rc_config devfs; devfs_init_rulesets' >/dev/null 2>&1
RULES32="$(devfs rule -s 32 show)"
echo "RULESET32_START"
printf '%s\n' "$RULES32"
echo "RULESET32_END"
echo "$RULES32" | grep -q "path tpm0 unhide"
echo "$RULES32" | grep -qE "path tpm0 (user (_arca|65020) mode 600|mode 0?600 user (_arca|65020))"

GUEST_TMP="$(mktemp -d /tmp/arca-tpm-gate.XXXXXX)"
chmod 711 "$GUEST_TMP"
DEVFS_DIR="$GUEST_TMP/devfs"
P5_DIR="$GUEST_TMP/p5"
P6_DIR="$GUEST_TMP/p6"
P6_SB_DIR="$GUEST_TMP/p6/sb"
SNAP_DIR="$GUEST_TMP/snap"
LOG_DIR="$GUEST_TMP/logs"
RUN_DIR_GUEST="$GUEST_TMP/run"
mkdir -p "$DEVFS_DIR" "$P5_DIR" "$P6_DIR" "$P6_SB_DIR" "$SNAP_DIR" "$LOG_DIR" "$RUN_DIR_GUEST"
chown _arca:_arca "$P5_DIR" "$LOG_DIR" "$RUN_DIR_GUEST"
chown arcasb:_arca "$P6_SB_DIR"
chmod 755 "$P6_DIR"
chmod 700 "$P5_DIR" "$P6_SB_DIR" "$SNAP_DIR" "$LOG_DIR" "$RUN_DIR_GUEST"

umount "$DEVFS_DIR" 2>/dev/null || true
mount -t devfs devfs "$DEVFS_DIR"
devfs -m "$DEVFS_DIR" rule -s 32 applyset
TPM_MODE="$(stat -f '%Lp:%u' "$DEVFS_DIR/tpm0")"
echo "DEVFS_TPM0=$TPM_MODE"
[ "$TPM_MODE" = "600:65020" ]
echo "GATE_DEVFS=ok"

# Prepare isolated arcad state & socket dirs owned by _arca (65020).
STATE_DIR=/var/db/arca-tpm-gate
STATE_DIR_P5=/var/db/arca-tpm-gate-p5
SOCK_DIR="$GUEST_TMP/sock"
rm -rf "$STATE_DIR" "$STATE_DIR_P5" "$SOCK_DIR"
mkdir -p "$STATE_DIR" "$STATE_DIR_P5" "$SOCK_DIR"
chown _arca:_arca "$STATE_DIR" "$STATE_DIR_P5" "$SOCK_DIR"
chmod 700 "$STATE_DIR" "$STATE_DIR_P5"
chmod 755 "$SOCK_DIR"
SOCK="$SOCK_DIR/arcad.sock"
REG="$GUEST_TMP/registry"
PID_FILE="$RUN_DIR_GUEST/arcad.pid"
PUB_BROKER="1111111111111111111111111111111111111111111111111111111111111111"
PUB_WORK="2222222222222222222222222222222222222222222222222222222222222222"
printf '50807 alice org.atrium.navigator %s\n50808 alice org.example.workapp %s persona=work\n' "$PUB_BROKER" "$PUB_WORK" > "$REG"

start_arcad() {
    tpm_path="$1"
    log_file="$2"
    state_d="${3:-$STATE_DIR}"
    extra_env="${4:-}"
    rm -f "$SOCK"
    su -m _arca -c "ARCA_DIR='$state_d' ARCA_SOCKET='$SOCK' ARCA_APP_REGISTRY='$REG' ARCA_SIGILLUM_SOCKET=none ARCA_VESTIBULUM_UID=50093 ARCA_SERVICES='vinculumd=50804,sigillumd=50805,atrium-volumes=50806,atrium-secureboot=50809' ARCA_WEB_BROKER='org.atrium.navigator $PUB_BROKER' ARCA_TPM_PATH='$tpm_path' $extra_env /usr/local/bin/atrium-arcad-test >'$log_file' 2>&1 & echo \$! > '$PID_FILE'"
    i=0
    while [ "$i" -lt 40 ] && [ ! -S "$SOCK" ]; do
        sleep 0.25
        i=$((i + 1))
    done
    [ -S "$SOCK" ]
}

stop_arcad() {
    if [ -f "$PID_FILE" ]; then
        apid="$(cat "$PID_FILE")"
        kill "$apid" 2>/dev/null || true
        j=0
        while [ "$j" -lt 40 ] && kill -0 "$apid" 2>/dev/null; do
            sleep 0.2
            j=$((j + 1))
        done
        kill -KILL "$apid" 2>/dev/null || true
        rm -f "$PID_FILE"
    fi
    rm -f "$SOCK"
}

cleanup_guest() {
    stop_arcad || true
    umount "$DEVFS_DIR" 2>/dev/null || true
    rm -rf "$GUEST_TMP" "$STATE_DIR" "$STATE_DIR_P5"
}
trap cleanup_guest EXIT

# 3. Tier N boot first (ARCA_TPM_PATH=none) -> creates machine.key and stores bond-tier-n.
start_arcad none "$LOG_DIR/arcad-tier-n.log"
test -f "$STATE_DIR/machine.key"
test ! -e "$STATE_DIR/machine.tpm"
BID1="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' store-bond bond-tier-n-01" | sed -n 's/^status=0 body=//p')"
[ "${#BID1}" -eq 32 ]
stop_arcad
echo "GATE_TIER_N_SEED=ok"

# 4. First TPM boot using ruleset-32 tpm0 as _arca:
# migrates machine.key -> machine.tpm + tpm.pin (0600), removes machine.key, releases BID1, stores BID2.
start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-tpm-migrate.log"
test ! -e "$STATE_DIR/machine.key"
test -f "$STATE_DIR/machine.tpm"
test -f "$STATE_DIR/tpm.pin"
[ "$(stat -f '%Lp' "$STATE_DIR/machine.tpm")" = "600" ]
[ "$(stat -f '%Lp' "$STATE_DIR/tpm.pin")" = "600" ]
REL1="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' release '$BID1'")"
echo "REL1=$REL1"
EXP1="status=0 body=$(printf '0e000000'; printf 'bond-tier-n-01' | od -An -tx1 | tr -d ' \n')"
[ "$REL1" = "$EXP1" ]
BID2="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' store-bond bond-tpm-seal-02" | sed -n 's/^status=0 body=//p')"
[ "${#BID2}" -eq 32 ]
# P3.1: TPM-enrolled user store MUST refuse creation without recovery key (status 15 = RECOVERY_REQUIRED).
REC_HEX="a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1"
UNL_NOREC="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' unlock alice vm-passcode")"
echo "UNL_NOREC=$UNL_NOREC"
[ "$UNL_NOREC" = "error Refused(15)" ]
# Create user alice with recovery key -> user.tpm (0600) + ARCAHDR3 header.
UNL1="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' unlock-tpm alice vm-passcode '$REC_HEX'")"
echo "UNL1=$UNL1"
[ "$UNL1" = "unlocked Created" ]
test -f "$STATE_DIR/users/alice/user.tpm"
[ "$(stat -f '%Lp' "$STATE_DIR/users/alice/user.tpm")" = "600" ]
dd if="$STATE_DIR/users/alice/header" bs=8 count=1 2>/dev/null | grep -qx 'ARCAHDR3'
LCK1="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' lock alice")"
echo "LCK1=$LCK1"
[ "$LCK1" = "status=0 body=" ]
# Wrong passcode surfaces WRONG_ROOT (9) cleanly.
UNL_BAD="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' unlock-tpm alice wrong-pass '$REC_HEX'")"
echo "UNL_BAD=$UNL_BAD"
[ "$UNL_BAD" = "error Refused(9)" ]
UNL1B="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' unlock-tpm alice vm-passcode '$REC_HEX'")"
echo "UNL1B=$UNL1B"
[ "$UNL1B" = "unlocked Existing" ]
echo "GATE_P3_RECOVERY_REQ=ok"

# P3.2: Passcode change (rewrap) invalidates old passcode, recovery key recover resets passcode.
RWR="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' rewrap alice vm-passcode vm-passcode-v2")"
echo "RWR=$RWR"
[ "$RWR" = "rewrapped" ]
su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' lock alice" >/dev/null
UNL_OLD="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' unlock-tpm alice vm-passcode '$REC_HEX'")"
echo "UNL_OLD=$UNL_OLD"
[ "$UNL_OLD" = "error Refused(9)" ]
UNL_V2="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' unlock-tpm alice vm-passcode-v2 '$REC_HEX'")"
echo "UNL_V2=$UNL_V2"
[ "$UNL_V2" = "unlocked Existing" ]
su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' lock alice" >/dev/null
# Recover with recovery key sets passcode to vm-passcode-rec and unlocks.
RECOV="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' recover alice '$REC_HEX' vm-passcode-rec")"
echo "RECOV=$RECOV"
[ "$RECOV" = "recovered" ]
cp -p "$STATE_DIR/users/alice/header" "$SNAP_DIR/alice.header.snap"
su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' lock alice" >/dev/null
stop_arcad
echo "GATE_P3_REWRAP=ok"
echo "GATE_MIGRATE=ok"

# 5. Restart arcad with /dev/tpm0 (via ruleset-32 node): unseals PolicyAuthorize machine.tpm and releases BID1+BID2.
start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-tpm-reopen.log"
REL1_REOPEN="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' release '$BID1'")"
REL2_REOPEN="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' release '$BID2'")"
EXP2="status=0 body=$(printf '10000000'; printf 'bond-tpm-seal-02' | od -An -tx1 | tr -d ' \n')"
[ "$REL1_REOPEN" = "$EXP1" ]
[ "$REL2_REOPEN" = "$EXP2" ]
UNL2="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' unlock-tpm alice vm-passcode-rec '$REC_HEX'")"
echo "UNL2=$UNL2"
[ "$UNL2" = "unlocked Existing" ]
echo "GATE_REOPEN=ok"

# P4.1: TPM-resident DBSC P-256 create / pubkey / sign / delete via web broker uid 50807.
DBSC_CR="$(su -m arcabroker -c "/usr/local/bin/arca-probe-test '$SOCK' dbsc-create auth.example.com:443 def sess1")"
echo "DBSC_CR=$DBSC_CR"
DBSC_HEX="$(printf '%s' "$DBSC_CR" | sed -n 's/^status=0 body=//p')"
[ "${#DBSC_HEX}" -eq 162 ]
DBSC_ID="$(printf '%s' "$DBSC_HEX" | cut -c1-32)"
DBSC_PK="$(printf '%s' "$DBSC_HEX" | cut -c33-162)"
DBSC_PK2="$(su -m arcabroker -c "/usr/local/bin/arca-probe-test '$SOCK' dbsc-pubkey auth.example.com:443 def '$DBSC_ID'" | sed -n 's/^status=0 body=//p')"
[ "$DBSC_PK" = "$DBSC_PK2" ]
DBSC_SIG="$(su -m arcabroker -c "/usr/local/bin/arca-probe-test '$SOCK' dbsc-sign auth.example.com:443 def '$DBSC_ID' 6368616c6c656e6765" | sed -n 's/^status=0 body=//p')"
[ -n "$DBSC_SIG" ]
DBSC_DEL="$(su -m arcabroker -c "/usr/local/bin/arca-probe-test '$SOCK' dbsc-delete auth.example.com:443 def '$DBSC_ID'")"
[ "$DBSC_DEL" = "status=0 body=" ]
DBSC_GONE="$(su -m arcabroker -c "/usr/local/bin/arca-probe-test '$SOCK' dbsc-sign auth.example.com:443 def '$DBSC_ID' 6368616c6c656e6765")"
[ "$DBSC_GONE" != "status=0 body=" ]
# Keep one active DBSC key so web persona has the only persona .tpm blob before P4.3 rotation check.
DBSC_CR2="$(su -m arcabroker -c "/usr/local/bin/arca-probe-test '$SOCK' dbsc-create auth.example.com:443 def sess2" | sed -n 's/^status=0 body=//p')"
DBSC_ID2="$(printf '%s' "$DBSC_CR2" | cut -c1-32)"
echo "GATE_P4_DBSC=ok"

# P4.3a: Persona wrapping-secret rotation on "web" while it is the sole .tpm file.
WEB_TPM_FILE="$(find "$STATE_DIR/users/alice/personas" -name '*.tpm' | head -n1)"
test -n "$WEB_TPM_FILE"
WEB_SHA1="$(sha256 -q "$WEB_TPM_FILE")"
ROT_RES="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' rotate-persona alice web")"
echo "ROT_RES=$ROT_RES"
[ "$ROT_RES" = "rotated" ]
WEB_SHA2="$(sha256 -q "$WEB_TPM_FILE")"
[ "$WEB_SHA1" != "$WEB_SHA2" ]
# DBSC key in web persona still signs cleanly after rotation!
DBSC_SIG2="$(su -m arcabroker -c "/usr/local/bin/arca-probe-test '$SOCK' dbsc-sign auth.example.com:443 def '$DBSC_ID2' 616263" | sed -n 's/^status=0 body=//p')"
[ -n "$DBSC_SIG2" ]

# P4.2: Device-bound passkey (sigillumd uid 50805) with BE=0 + TPM2_Sign.
PK_CR="$(su -m arcasig -c "/usr/local/bin/arca-probe-test '$SOCK' passkey-create-hw alice bank.example.com 01020304 alice@bank AliceHW")"
echo "PK_CR=$PK_CR"
PK_HEX="$(printf '%s' "$PK_CR" | sed -n 's/^status=0 body=//p')"
[ -n "$PK_HEX" ]
PK_ID="$(printf '%s' "$PK_HEX" | cut -c1-32)"
PK_AS="$(su -m arcasig -c "/usr/local/bin/arca-probe-test '$SOCK' passkey-assert alice bank.example.com '$PK_ID' aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")"
PK_AS_HEX="$(printf '%s' "$PK_AS" | sed -n 's/^status=0 body=//p')"
[ -n "$PK_AS_HEX" ]
FLAGS_HEX="$(printf '%s' "$PK_AS_HEX" | cut -c73-74)"
[ "$((0x$FLAGS_HEX & 8))" -eq 0 ]
echo "GATE_P4_PASSKEY=ok"

# P4.3b: Store an item in workapp's persona (uid 50808), then destroy its persona via atrium-volumes (uid 50806).
WRK_PERSONA="$(/usr/local/bin/arca-probe-test - persona "$PUB_WORK" org.example.workapp)"
WRK_ST="$(su -m arcawork -c "/usr/local/bin/arca-probe-test '$SOCK' store-for vpn.example.com:443 work-secret")"
case "$WRK_ST" in status=0\ body=*) ;; *) echo "work store-for failed: $WRK_ST"; exit 1 ;; esac
DES_RES="$(su -m arcavol -c "/usr/local/bin/arca-probe-test '$SOCK' persona-destroy alice '$WRK_PERSONA'")"
echo "DES_RES=$DES_RES"
[ "$DES_RES" = "status=0 body=01000000" ]
WRK_AFTER="$(su -m arcawork -c "/usr/local/bin/arca-probe-test '$SOCK' list-for vpn.example.com:443")"
[ "$WRK_AFTER" = "status=0 body=00000000" ]
# Old v2 passcode rejected (WRONG_ROOT=9, attempt #3 on maxAuthFail=3), triggering TPM DA lockout (14).
su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' lock alice" >/dev/null
UNL_V2_AFTER="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' unlock-tpm alice vm-passcode-v2 '$REC_HEX'")"
echo "UNL_V2_AFTER=$UNL_V2_AFTER"
[ "$UNL_V2_AFTER" = "error Refused(9)" ]
UNL_DA="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' unlock-tpm alice vm-passcode-rec '$REC_HEX'")"
echo "UNL_DA=$UNL_DA"
[ "$UNL_DA" = "error Refused(14)" ]
stop_arcad
echo "GATE_P4_CRYPTO_ERASE=ok"

# 6. NV rollback check: restore old alice header snapshot and verify unlock is refused.
cp -p "$SNAP_DIR/alice.header.snap" "$STATE_DIR/users/alice/header"
chown _arca:_arca "$STATE_DIR/users/alice/header"
start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-tpm-rollback.log"
UNL_RB="$(su -m _ostiarius -c "/usr/local/bin/arca-probe-test '$SOCK' unlock-tpm alice vm-passcode-rec '$REC_HEX'")"
echo "UNL_RB=$UNL_RB"
case "$UNL_RB" in
    error\ Refused*) ;;
    *) echo "unexpected rollback unlock result: $UNL_RB"; exit 1 ;;
esac
stop_arcad
rm -f "$SNAP_DIR/alice.header.snap"
echo "GATE_ROLLBACK=ok"

# 7. P5A: Boot manifest + root.toml "boot" role + PCR 4/9 PolicyAuthorize end-to-end.
P5_OUT="$(/usr/local/bin/arca-probe-test - boot-p5-prepare "$P5_DIR" /dev/tpm0 16.0-CURRENT-atrium-p5 /boot/kernel/kernel)"
echo "$P5_OUT"
PCR9_DIGEST="$(printf '%s\n' "$P5_OUT" | sed -n 's/^PCR9_DIGEST=//p')"
[ "${#PCR9_DIGEST}" -eq 64 ]
chown _arca:_arca "$P5_DIR"/*
chmod 600 "$P5_DIR"/*
/usr/local/bin/arca-probe-test - pcr-extend /dev/tpm0 9 "$PCR9_DIGEST"

P5_ENV="ARCA_ROOT_TOML='$P5_DIR/root.toml' ARCA_BOOT_MANIFEST='$P5_DIR/boot.manifest' ARCA_BOOT_MANIFEST_SIG='$P5_DIR/boot.manifest.sig' ARCA_BOOT_POLICY='$P5_DIR/boot.policy'"
start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-p5-seal.log" "$STATE_DIR_P5" "$P5_ENV"
test -f "$STATE_DIR_P5/machine.tpm"
BID_P5="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' store-bond bond-p5-boot-01" | sed -n 's/^status=0 body=//p')"
[ "${#BID_P5}" -eq 32 ]
stop_arcad
echo "GATE_P5_BOOT_SEAL=ok"

start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-p5-reopen.log" "$STATE_DIR_P5" "$P5_ENV"
REL_P5="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' release '$BID_P5'")"
echo "REL_P5=$REL_P5"
EXP_P5="status=0 body=$(printf '0f000000'; printf 'bond-p5-boot-01' | od -An -tx1 | tr -d ' \n')"
[ "$REL_P5" = "$EXP_P5" ]
stop_arcad
echo "GATE_P5_BOOT_REOPEN=ok"

# P5A negative: boot manifest signed by platform key (wrong role) fails closed.
P5_BAD_ROLE="ARCA_ROOT_TOML='$P5_DIR/root.toml' ARCA_BOOT_MANIFEST='$P5_DIR/boot.manifest' ARCA_BOOT_MANIFEST_SIG='$P5_DIR/boot.manifest.bad_role.sig' ARCA_BOOT_POLICY='$P5_DIR/boot.policy'"
start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-p5-bad-role.log" "$STATE_DIR_P5" "$P5_BAD_ROLE"
REL_BAD_ROLE="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' release '$BID_P5'")"
echo "REL_BAD_ROLE=$REL_BAD_ROLE"
[ "$REL_BAD_ROLE" = "status=2 body=" ]
stop_arcad
cat "$LOG_DIR/arcad-p5-bad-role.log"
grep -q "not signed by a trusted boot key" "$LOG_DIR/arcad-p5-bad-role.log"
echo "GATE_P5_BAD_ROLE_REFUSED=ok"

# P5A negative: boot manifest carrying forbidden tunable (boot_single) fails closed.
P5_BAD_TUN="ARCA_ROOT_TOML='$P5_DIR/root.toml' ARCA_BOOT_MANIFEST='$P5_DIR/boot.manifest.bad_tunable' ARCA_BOOT_MANIFEST_SIG='$P5_DIR/boot.manifest.bad_tunable.sig' ARCA_BOOT_POLICY='$P5_DIR/boot.policy'"
start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-p5-bad-tunable.log" "$STATE_DIR_P5" "$P5_BAD_TUN"
REL_BAD_TUN="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' release '$BID_P5'")"
echo "REL_BAD_TUN=$REL_BAD_TUN"
[ "$REL_BAD_TUN" = "status=2 body=" ]
stop_arcad
cat "$LOG_DIR/arcad-p5-bad-tunable.log"
grep -q "invalid or forbidden tunable" "$LOG_DIR/arcad-p5-bad-tunable.log"
echo "GATE_P5_BAD_TUNABLE_REFUSED=ok"

# P5A negative: boot policy signed by platform key (wrong role) fails closed.
P5_BAD_POL="ARCA_ROOT_TOML='$P5_DIR/root.toml' ARCA_BOOT_MANIFEST='$P5_DIR/boot.manifest' ARCA_BOOT_MANIFEST_SIG='$P5_DIR/boot.manifest.sig' ARCA_BOOT_POLICY='$P5_DIR/boot.policy.bad_role'"
start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-p5-bad-policy.log" "$STATE_DIR_P5" "$P5_BAD_POL"
REL_BAD_POL="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' release '$BID_P5'")"
echo "REL_BAD_POL=$REL_BAD_POL"
[ "$REL_BAD_POL" = "status=2 body=" ]
stop_arcad
cat "$LOG_DIR/arcad-p5-bad-policy.log"
grep -q "boot policy key is not an authorized boot key" "$LOG_DIR/arcad-p5-bad-policy.log"
echo "GATE_P5_BAD_POLICY_REFUSED=ok"

# 7b. P6A: Secure Boot variable bundles, Microsoft CA preservation refusal/pass, PE Authenticode,
# and fail-closed machine Platform Key (PK) archival/signing in arcad machine store.
P6_PREP="$(/usr/local/bin/arca-probe-test - sb-p6-prepare "$P6_DIR")"
echo "$P6_PREP"
[ "$P6_PREP" = "SB_P6_PREPARE=ok" ]

# Production sb-inspect-esl MUST fail closed on Atrium-only db missing Microsoft CAs.
if /usr/local/bin/atrium-tpm-test sb-inspect-esl "$P6_DIR/db.atrium_only.esl" >"$LOG_DIR/p6-bad-db.log" 2>&1; then
    echo "ERROR: sb-inspect-esl accepted Atrium-only db without Microsoft CAs"
    exit 1
fi
grep -q "Microsoft" "$LOG_DIR/p6-bad-db.log"
/usr/local/bin/atrium-tpm-test sb-inspect-auth PK "$P6_DIR/pk.auth"
/usr/local/bin/atrium-tpm-test sb-inspect-auth KEK "$P6_DIR/kek.auth" "$P6_DIR/pk.cer"
echo "GATE_P6_SB_BUNDLES_MS_CA=ok"

PE_DIG="$(/usr/local/bin/atrium-tpm-test sb-pe-digest "$P6_DIR/loader.efi")"
echo "PE_DIG=$PE_DIG"
[ "${#PE_DIG}" -eq 64 ]
/usr/local/bin/atrium-tpm-test sb-pe-verify "$P6_DIR/loader.efi" "$P6_DIR/boot.cer"
if /usr/local/bin/atrium-tpm-test sb-pe-verify "$P6_DIR/loader.efi.tampered" "$P6_DIR/boot.cer" >/dev/null 2>&1; then
    echo "ERROR: sb-pe-verify accepted tampered PE image"
    exit 1
fi
if /usr/local/bin/atrium-tpm-test sb-pe-verify "$P6_DIR/loader.efi" "$P6_DIR/kek.cer" >/dev/null 2>&1; then
    echo "ERROR: sb-pe-verify accepted wrong signing certificate"
    exit 1
fi
echo "GATE_P6_PE_AUTHENTICODE=ok"

# Machine PK archival, persistence across restart, Shape::Key non-releasability, and PK signing.
start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-p6-pk-mint.log" "$STATE_DIR_P5" "$P5_ENV"
PK_UNAUTH="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' sb-pk-mint 0 Unauthorized")"
[ "$PK_UNAUTH" = "status=1 body=" ]
PK_MINT="$(su -m arcasb -c "/usr/local/bin/arca-probe-test '$SOCK' sb-pk-mint 0 'Atrium VM PK'")"
echo "PK_MINT_STATUS=$(printf '%s' "$PK_MINT" | cut -d' ' -f1)"
PK_MINT_HEX="$(printf '%s' "$PK_MINT" | sed -n 's/^status=0 body=//p')"
[ -n "$PK_MINT_HEX" ]
PK_ID="$(printf '%s' "$PK_MINT_HEX" | cut -c1-32)"
PK_REL="$(su -m arcasb -c "/usr/local/bin/arca-probe-test '$SOCK' release '$PK_ID'")"
echo "PK_REL=$PK_REL"
[ "$PK_REL" = "status=11 body=" ]
stop_arcad

# Reopen arcad with P5 trust -> PK reloads from machine.tpm-sealed machine store and signs KEK.
start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-p6-pk-reload.log" "$STATE_DIR_P5" "$P5_ENV"
PK_INFO="$(su -m arcasb -c "/usr/local/bin/arca-probe-test '$SOCK' sb-pk-info-cert '$P6_SB_DIR/archived-pk.cer'")"
echo "PK_INFO=$PK_INFO"
printf '%s\n' "$PK_INFO" | grep -q "^status=0 id=$PK_ID "
PK_SIGN_KEK="$(su -m arcasb -c "/usr/local/bin/arca-probe-test '$SOCK' sb-pk-sign KEK '$P6_DIR/kek.esl' '$P6_SB_DIR/pk-signed-kek.auth'")"
case "$PK_SIGN_KEK" in status=0\ body=*) ;; *) echo "sb-pk-sign KEK failed: $PK_SIGN_KEK"; exit 1 ;; esac
/usr/local/bin/atrium-tpm-test sb-inspect-auth KEK "$P6_SB_DIR/pk-signed-kek.auth" "$P6_SB_DIR/archived-pk.cer"
# Signing Atrium-only db missing Microsoft CAs MUST fail closed.
PK_SIGN_BAD_DB="$(su -m arcasb -c "/usr/local/bin/arca-probe-test '$SOCK' sb-pk-sign db '$P6_DIR/db.atrium_only.esl'")"
echo "PK_SIGN_BAD_DB=$PK_SIGN_BAD_DB"
[ "$PK_SIGN_BAD_DB" = "status=1 body=" ]
test ! -e "$STATE_DIR_P5/machine.key"
stop_arcad
echo "GATE_P6_MACHINE_PK_SEAL=ok"

# 8. Extend PCR 9 on /dev/tpm0 (simulating an altered kernel/manifest).
/usr/local/bin/arca-probe-test - pcr-extend /dev/tpm0 9 abababababababababababababababababababababababababababababababab
echo "GATE_PCR_EXTEND=ok"

# 9. Restart arcad after PCR 9 change: both P2 and P5 machine stores MUST fail closed (LOCKED),
# including P5 without ARCA_BOOT_MANIFEST to prove the TPM-sealed blob's PolicyPCR rejects directly.
start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-tpm-pcr-fail.log"
REL_FAIL="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' release '$BID1'")"
echo "REL_FAIL=$REL_FAIL"
[ "$REL_FAIL" = "status=2 body=" ]
test -f "$STATE_DIR/machine.tpm"
cat "$LOG_DIR/arcad-tpm-pcr-fail.log"
grep -q "TPM command refused: TPM_RC(0x000001c4" "$LOG_DIR/arcad-tpm-pcr-fail.log"
stop_arcad

start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-p5-pcr-fail.log" "$STATE_DIR_P5" "$P5_ENV"
REL_P5_FAIL="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' release '$BID_P5'")"
echo "REL_P5_FAIL=$REL_P5_FAIL"
[ "$REL_P5_FAIL" = "status=2 body=" ]
cat "$LOG_DIR/arcad-p5-pcr-fail.log"
grep -q "live PCR 9 does not match signed Atrium boot manifest" "$LOG_DIR/arcad-p5-pcr-fail.log"
stop_arcad

start_arcad "$DEVFS_DIR/tpm0" "$LOG_DIR/arcad-p5-tpm-pcr-fail.log" "$STATE_DIR_P5"
REL_P5_TPM_FAIL="$(su -m arcabt -c "/usr/local/bin/arca-probe-test '$SOCK' release '$BID_P5'")"
echo "REL_P5_TPM_FAIL=$REL_P5_TPM_FAIL"
[ "$REL_P5_TPM_FAIL" = "status=2 body=" ]
PK_FAIL_INFO="$(su -m arcasb -c "/usr/local/bin/arca-probe-test '$SOCK' sb-pk-info")"
echo "PK_FAIL_INFO=$PK_FAIL_INFO"
[ "$PK_FAIL_INFO" = "status=2 body=" ]
PK_FAIL_SIGN="$(su -m arcasb -c "/usr/local/bin/arca-probe-test '$SOCK' sb-pk-sign KEK '$P6_DIR/kek.esl'")"
echo "PK_FAIL_SIGN=$PK_FAIL_SIGN"
[ "$PK_FAIL_SIGN" = "status=2 body=" ]
cat "$LOG_DIR/arcad-p5-tpm-pcr-fail.log"
grep -q "TPM command refused: TPM_RC(0x000001c4" "$LOG_DIR/arcad-p5-tpm-pcr-fail.log"
echo "GATE_PCR_FAIL_CLOSED=ok"
echo "GATE_P6_PK_FAIL_CLOSED=ok"
GUEST_SCRIPT
then
    sed 's/^/    /' "$GUEST_OUT"
    for marker in \
        "GATE_DEVFS=ok" \
        "GATE_TIER_N_SEED=ok" \
        "GATE_P3_RECOVERY_REQ=ok" \
        "GATE_P3_REWRAP=ok" \
        "GATE_MIGRATE=ok" \
        "GATE_REOPEN=ok" \
        "GATE_P4_DBSC=ok" \
        "GATE_P4_PASSKEY=ok" \
        "GATE_P4_CRYPTO_ERASE=ok" \
        "GATE_ROLLBACK=ok" \
        "GATE_P5_BOOT_SEAL=ok" \
        "GATE_P5_BOOT_REOPEN=ok" \
        "GATE_P5_BAD_ROLE_REFUSED=ok" \
        "GATE_P5_BAD_TUNABLE_REFUSED=ok" \
        "GATE_P5_BAD_POLICY_REFUSED=ok" \
        "GATE_P6_SB_BUNDLES_MS_CA=ok" \
        "GATE_P6_PE_AUTHENTICODE=ok" \
        "GATE_P6_MACHINE_PK_SEAL=ok" \
        "GATE_PCR_EXTEND=ok" \
        "GATE_PCR_FAIL_CLOSED=ok" \
        "GATE_P6_PK_FAIL_CLOSED=ok"
    do
        if grep -qx "$marker" "$GUEST_OUT"; then
            ok "guest $marker"
        else
            bad "guest missing $marker"
        fi
    done
else
    sed 's/^/    /' "$GUEST_OUT" || true
    bad "guest TPM Arca verification script failed"
    gate_end
    exit 1
fi

# Check 12: Clean shutdown via vshutdown (fallback to cloud-vm.sh down if refused).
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

# Check 13: Clean up temporary .raw disk via disposable-vm-cleanup.py.
if python3 "$ROOT/scripts/disposable-vm-cleanup.py" "$RUN_DIR" vm.raw >"$RUN_DIR/cleanup.log" 2>&1 \
    && [ ! -e "$RUN_DIR/vm.raw" ]; then
    sed 's/^/    /' "$RUN_DIR/cleanup.log"
    ok "disposable raw disk cleaned up via disposable-vm-cleanup.py"
else
    sed 's/^/    /' "$RUN_DIR/cleanup.log" || true
    bad "disposable-vm-cleanup.py failed to remove $RUN_DIR/vm.raw"
fi

gate_end
