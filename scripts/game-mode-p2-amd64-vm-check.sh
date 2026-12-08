#!/bin/sh
# game-mode-p2-amd64-vm-check.sh: Phase 2 Atrium Game Mode x86-64 VM gate
# on a disposable FreeBSD 16.0-CURRENT amd64 clone under Vaahana (`x86-sys`)
# (docs/spec/game-mode.md §§12.1, 13).
#
# Installs the cross-built ATRIUM-NODEBUG amd64 kernel from
# ~/atrium-vm/laminar-p2-amd64-obj via nextboot, boots with
# kern.sched.name="Laminar", verifies uname/kern.version, and runs
# gm-p2-kernel-probe alongside real uid=65059 atrium-moderamend, portcullisd,
# atrium-jaild, memfed, choragusd, and praecod.
#
# Usage:
#   sh scripts/game-mode-p2-amd64-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,14p' "$0"
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            exit 2
            ;;
    esac
    shift
done

VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
VAAHANA_UEFI_X86="${VAAHANA_UEFI_X86:-$HOME/src/vaahana/guest/uefi/vaahana-uefi-x86.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-amd64/base.raw}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-p2-amd64-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="x86_64-unknown-freebsd"
OBJ_DIR="${OBJ_DIR:-$HOME/atrium-vm/laminar-p2-amd64-obj}"
KERNEL_BIN="${KERNEL_BIN:-$OBJ_DIR$ROOT/freebsd-src/usr/src/amd64.amd64/sys/ATRIUM-NODEBUG/kernel}"
VERS_C="${VERS_C:-$OBJ_DIR$ROOT/freebsd-src/usr/src/amd64.amd64/sys/ATRIUM-NODEBUG/vers.c}"

gate_begin game-mode-p2-amd64-vm-check 19

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --bin moderamend --example gm_p2_kernel_probe) \
        || gate_abort "cross-build failed for moderamen ($TARGET)"
    for crate in praeco choragus memfed; do
        (cd "$ROOT/$crate" && cargo build --offline --release --target "$TARGET") \
            || gate_abort "cross-build failed for $crate ($TARGET)"
    done
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" -p jaild -p portcullisd) \
        || gate_abort "cross-build failed for portcullis ($TARGET)"
fi

MODERAMEND_BIN="$ROOT/moderamen/target/$TARGET/release/moderamend"
GM_PROBE_BIN="$ROOT/moderamen/target/$TARGET/release/examples/gm_p2_kernel_probe"
JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
PRAECOD_BIN="$ROOT/praeco/target/$TARGET/release/praecod"
CHORAGUSD_BIN="$ROOT/choragus/target/$TARGET/release/choragusd"
MEMFED_BIN="$ROOT/memfed/target/$TARGET/release/memfed"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI_X86" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$KERNEL_BIN" "$MODERAMEND_BIN" "$GM_PROBE_BIN" "$JAILD_BIN" \
    "$PORTCULLISD_BIN" "$PRAECOD_BIN" "$CHORAGUSD_BIN" "$MEMFED_BIN" \
    "$ROOT/etc/jaild.policy.toml" "$ROOT/etc/atrium.devfs.rules" \
    "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done

EXPECTED_IDENT="ATRIUM-NODEBUG"
if [ -f "$VERS_C" ]; then
    BUILD_TS=$(sed -n 's/^#define VERSTR "\([^\\"]*\)\\n.*/\1/p' "$VERS_C" | head -n 1)
    [ -n "$BUILD_TS" ] && EXPECTED_IDENT="$BUILD_TS"
fi
ok "prerequisites (vaahana x86-sys, amd64 base.raw, ATRIUM-NODEBUG kernel [$EXPECTED_IDENT], 7 release bins)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI_X86" "$BASE_RAW" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" "$CLEANUP_PY" "$KERNEL_BIN" "$EXPECTED_IDENT" <<'PY'
import fcntl
import os
import platform
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time

(
    ROOT, VAAHANA, UEFI_X86, BASE_RAW, LOCK_PATH, EVIDENCE_DIR,
    LLVM_STRIP, RESULTS_FILE, CLEANUP_PY, KERNEL_BIN, EXPECTED_IDENT
) = sys.argv[1:12]

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"gm-p2-amd64-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-p2-amd64-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-p2-amd64-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
TARGET = "x86_64-unknown-freebsd"

STAGE_BINS = [
    ("atrium-moderamend", os.path.join(ROOT, f"moderamen/target/{TARGET}/release/moderamend")),
    ("gm-p2-kernel-probe", os.path.join(ROOT, f"moderamen/target/{TARGET}/release/examples/gm_p2_kernel_probe")),
    ("atrium-jaild", os.path.join(ROOT, f"portcullis/target/{TARGET}/release/atrium-jaild")),
    ("portcullisd", os.path.join(ROOT, f"portcullis/target/{TARGET}/release/portcullisd")),
    ("praecod", os.path.join(ROOT, f"praeco/target/{TARGET}/release/praecod")),
    ("choragusd", os.path.join(ROOT, f"choragus/target/{TARGET}/release/choragusd")),
    ("memfed", os.path.join(ROOT, f"memfed/target/{TARGET}/release/memfed")),
]

STAGE_FILES = [
    ("jaild.policy.toml", os.path.join(ROOT, "etc/jaild.policy.toml")),
    ("atrium.devfs.rules", os.path.join(ROOT, "etc/atrium.devfs.rules")),
    ("60-atrium-moderamend.toml", os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml")),
    ("50-atrium-memoryd.toml", os.path.join(ROOT, "memoryd/etc/services.d/50-atrium-memoryd.toml")),
    ("51-atrium-memfed.toml", os.path.join(ROOT, "memfed/etc/services.d/51-atrium-memfed.toml")),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-p2
LOGS=$W/logs
EXPECTED_IDENT="$1"
mkdir -p "$LOGS" /usr/local/bin /usr/local/etc/atrium \
    /etc/atrium/services.d /etc/atrium/session.d /var/run/atrium \
    /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status \
    /var/run/atrium/memfed /var/run/atrium/fresco-gamemode \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis \
    /atrium/sockets/audio-gamemode /atrium/sockets/notify
chmod 0755 "$W" /var/run/atrium /atrium /atrium/sockets
chmod 1777 "$LOGS"
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

install -m 0755 "$W/atrium-moderamend" /usr/local/bin/atrium-moderamend
install -m 0755 "$W/gm-p2-kernel-probe" /usr/local/bin/gm-p2-kernel-probe
install -m 0755 "$W/atrium-jaild" /usr/local/bin/atrium-jaild
install -m 0755 "$W/portcullisd" /usr/local/bin/portcullisd
install -m 0755 "$W/praecod" /usr/local/bin/praecod
install -m 0755 "$W/choragusd" /usr/local/bin/choragusd
install -m 0755 "$W/memfed" /usr/local/bin/memfed
install -m 0644 "$W/jaild.policy.toml" /etc/atrium/jaild.policy.toml
install -m 0644 "$W/atrium.devfs.rules" /usr/local/etc/atrium/devfs.rules
install -m 0644 "$W/60-atrium-moderamend.toml" /etc/atrium/services.d/60-atrium-moderamend.toml
install -m 0644 "$W/50-atrium-memoryd.toml" /etc/atrium/services.d/50-atrium-memoryd.toml
install -m 0644 "$W/51-atrium-memfed.toml" /etc/atrium/services.d/51-atrium-memfed.toml

pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
pw usershow _moderamen >/dev/null 2>&1 || pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin
chown _moderamen:_moderamen /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
chmod 0755 /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status

if /usr/local/bin/atrium-jaild check-policy --policy /etc/atrium/jaild.policy.toml >"$LOGS/check-policy.log" 2>&1 \
   && grep -q 'atrium_moderamen=34' /usr/local/etc/atrium/devfs.rules; then
    ok_step policy_and_devfs "jaild policy + _moderamen (65059) + devfs ruleset 34 valid"
else
    fail_step policy_and_devfs "check-policy or devfs ruleset 34 failed"
fi

REG="/var/run/atrium/app-registry"
SEAT="/atrium/sockets/ostiarius/active-session"
LOCK="/atrium/sockets/ostiarius/session-locked"
WM_SOCK="/var/run/atrium/moderamen-wm/moderamend-wm.sock"
ST_SOCK="/var/run/atrium/moderamen-status/moderamend-status.sock"
PORT_SOCK="/atrium/sockets/portcullis/portcullis.sock"
JAILD_SOCK="/var/run/atrium/jaild.sock"
JAILD_STATE="$W/jaild.state.toml"
MEM_SOCK="/var/run/atrium/memfed/memfed-ctl.sock"
CHO_SOCK="/atrium/sockets/audio-gamemode/audio-gamemode.sock"
PRAE_SOCK="/var/run/atrium/praecod.sock"

cat > "$REG" <<'EOF'
50001 alice org.atrium.forum-wm session
50002 alice org.atrium.forum-shelf session
50010 alice org.atrium.game
50012 alice org.atrium.navigator
EOF
chmod 0644 "$REG"
printf 'alice\n' > "$SEAT"
chmod 0644 "$SEAT"
rm -f "$LOCK" "$WM_SOCK" "$ST_SOCK" "$PORT_SOCK" "$JAILD_SOCK" "$MEM_SOCK" "$CHO_SOCK" "$PRAE_SOCK"

jail -r app-org-atrium-game 2>/dev/null || true
jail -r app-org-atrium-navigator 2>/dev/null || true
jail -c name=app-org-atrium-game path=/ persist
jail -c name=app-org-atrium-navigator path=/ persist
GAME_JID=$(jls -j app-org-atrium-game jid)
NAV_JID=$(jls -j app-org-atrium-navigator jid)

cat > "$JAILD_STATE" <<EOF
schema_version = 1
written_at_unix = 1700000000
next_jail_gen = 200

[[jails]]
name = "app-org-atrium-game"
jid = $GAME_JID
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-game"
uid = 50010
gid = 50010
jail_gen = 101
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 4096

[[jails]]
name = "app-org-atrium-navigator"
jid = $NAV_JID
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-navigator"
uid = 50012
gid = 50012
jail_gen = 104
is_build = false
persistent = true
filtered = false

[jails.rctl_ceilings]
memoryuse_mb = 2048
writebps = 50000000
EOF

/usr/local/bin/gm-p2-kernel-probe --child-lyra-stub "$W/lyra-stub.sock" >"$LOGS/lyra-stub.log" 2>&1 &
LYRA_PID=$!
i=0
while [ $i -lt 40 ] && [ ! -S "$W/lyra-stub.sock" ]; do
    sleep 0.05
    i=$((i + 1))
done
/usr/local/bin/atrium-jaild serve --policy /etc/atrium/jaild.policy.toml --socket "$JAILD_SOCK" --state "$JAILD_STATE" --dry-run >"$LOGS/jaild.log" 2>&1 &
JAILD_PID=$!
/usr/local/bin/portcullisd --socket "$PORT_SOCK" >"$LOGS/portcullisd.log" 2>&1 &
PORT_PID=$!
/usr/local/bin/memfed --ctl-sock "$MEM_SOCK" --interval 1 --budget-pct 70 app-org-atrium-game:5:512 app-org-atrium-navigator:3:256 >"$LOGS/memfed.log" 2>&1 &
MEM_PID=$!
/usr/local/bin/choragusd --daemon "$W/chor-app.sock" "$W/lyra-stub.sock" --gamemode "$CHO_SOCK" --moderamen-uid 65059 --app-registry "$REG" >"$LOGS/choragusd.log" 2>&1 &
CHO_PID=$!
env PRAECO_SOCKET="$PRAE_SOCK" PRAECO_APP_REGISTRY="$REG" PRAECO_SEAT="$SEAT" \
    PRAECO_MODERAMEN_UID=65059 PRAECO_SUBSCRIBERS=50002 PRAECO_SYSTEM_POSTERS=50003:0:System \
    /usr/local/bin/praecod >"$LOGS/praecod.log" 2>&1 &
PRAE_PID=$!

for sp in "$JAILD_SOCK" "$PORT_SOCK" "$MEM_SOCK" "$CHO_SOCK" "$PRAE_SOCK"; do
    i=0
    while [ $i -lt 60 ] && [ ! -S "$sp" ]; do
        sleep 0.1
        i=$((i + 1))
    done
done
chmod 0666 "$PORT_SOCK" "$MEM_SOCK" "$CHO_SOCK" "$PRAE_SOCK" 2>/dev/null || true

/usr/local/bin/gm-p2-kernel-probe "$W" "$EXPECTED_IDENT" >"$LOGS/probe.log" 2>&1
PROBE_RC=$?
if [ "$PROBE_RC" -eq 0 ] && [ -f "$W/probe.done" ]; then
    ok_step guest_probe_exit "gm-p2-kernel-probe completed cleanly on amd64 (rc=0)"
else
    fail_step guest_probe_exit "gm-p2-kernel-probe exited rc=$PROBE_RC (see logs/probe.log)"
fi

dmesg >"$LOGS/dmesg.log" 2>&1 || true
if ! grep -qiE 'panic:|fatal trap|KASSERT|spin lock.*held too long' "$LOGS/dmesg.log" 2>/dev/null \
   && awk '/lock order reversal/{flag=1} flag{buf=buf $0 "\n"; if (/^$/){if (buf ~ /laminar|pressure/) bad=1; buf=""; flag=0}} END{if (flag && buf ~ /laminar|pressure/) bad=1; exit (bad ? 1 : 0)}' "$LOGS/dmesg.log" 2>/dev/null; then
    ok_step zero_kernel_panics "zero kernel panics/KASSERTs/laminar-or-pressure LORs in amd64 dmesg"
else
    fail_step zero_kernel_panics "kernel panic, KASSERT, or LOR detected in amd64 dmesg"
fi

if ! grep -qi 'panic' "$LOGS"/jaild.log "$LOGS"/portcullisd.log "$LOGS"/memfed.log "$LOGS"/choragusd.log "$LOGS"/praecod.log "$LOGS"/moderamend.log "$LOGS"/probe.log 2>/dev/null; then
    ok_step zero_daemon_panics "no panics across moderamend/jaild/portcullisd/memfed/choragusd/praecod"
else
    fail_step zero_daemon_panics "panic detected in daemon logs"
fi

kill "$JAILD_PID" "$PORT_PID" "$MEM_PID" "$CHO_PID" "$PRAE_PID" "$LYRA_PID" 2>/dev/null || true
wait 2>/dev/null || true
'''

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
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i+16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

with tempfile.TemporaryDirectory(prefix="gm-p2-amd64-stage-") as td:
    with tarfile.open(STAGE_TAR, "w") as tf:
        kdst = os.path.join(td, "kernel")
        shutil.copy2(KERNEL_BIN, kdst)
        subprocess.run([LLVM_STRIP, "--strip-debug", kdst], check=True)
        tf.add(kdst, arcname="kernel")
        for arcname, hostpath in STAGE_BINS:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            tf.add(dst, arcname=arcname)
        for arcname, hostpath in STAGE_FILES:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            tf.add(dst, arcname=arcname)
        drv = os.path.join(td, "run-p2.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-p2.sh")
sz = os.path.getsize(STAGE_TAR)
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)

with open(EVIDENCE_RAW, "wb") as f:
    f.truncate(32 * 1024 * 1024)

lock_fd = os.open(LOCK_PATH, os.O_CREAT | os.O_RDWR, 0o666)
fcntl.flock(lock_fd, fcntl.LOCK_EX)
proc = None
poweroff_boot1 = -1
poweroff_boot2 = -1
guest_rows = []
try:
    if platform.system() == "Darwin":
        subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    else:
        subprocess.run(["cp", "--reflink=auto", "--sparse=always", BASE_RAW, RUN_RAW], check=True)

    vmm_cmd = [VAAHANA, "x86-sys"]
    if platform.system() == "Linux" and platform.machine() == "x86_64":
        vmm_cmd += ["--accel", os.environ.get("VAAHANA_ACCEL", "auto")]
    vmm_cmd += [
        "--firmware", UEFI_X86,
        "--pci",
        "--smp", "4",
        "--mem", "2G",
        "--serial", "stdio",
        "--net", "--net-restrict",
        "--disk", RUN_RAW,
        "--disk", f"{STAGE_TAR},ro",
        "--disk", EVIDENCE_RAW,
    ]

    # Boot 1: stage ATRIUM-NODEBUG amd64 kernel + binaries and set nextboot + kern.sched.name=Laminar
    with open(os.path.join(EVIDENCE_DIR, "serial-boot1.log"), "wb") as logf1:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1)
        _, p1 = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 90, start_pos=p1)

        send_cmd(proc, reader, "rm -rf /opt/gm-p2 && install -d -m 0755 /opt/gm-p2", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-p2; echo stage_rc=$?", "STG", 180)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")

        nb = send_cmd(
            proc, reader,
            "mkdir -p /boot/kernel.atrium && "
            "cp /opt/gm-p2/kernel /boot/kernel.atrium/kernel && "
            "chmod 555 /boot/kernel.atrium/kernel && "
            "touch /boot/loader.conf && "
            "sed -i '' '/^kern\\.sched\\.name=/d' /boot/loader.conf && "
            "printf 'kern.sched.name=\"Laminar\"\\n' >> /boot/loader.conf && "
            "nextboot -k kernel.atrium && echo NEXTBOOT_OK",
            "NB", 120,
        )
        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_boot1 = proc.wait(timeout=180)
        proc = None

    if "NEXTBOOT_OK" not in nb or poweroff_boot1 != 0:
        clean_nb = " ".join(nb.split())
        guest_rows.append(("amd64_kernel_install_and_boot", 1, f"boot1 prep failed (rc={poweroff_boot1}): {clean_nb}"))
    else:
        # Boot 2: run under booted ATRIUM-NODEBUG amd64 kernel with Laminar active
        with open(os.path.join(EVIDENCE_DIR, "serial-boot2.log"), "wb") as logf2:
            proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            reader = SerialReader(proc, logf2)
            _, p2 = reader.wait_for(rb"login:", 360)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(rb"root@.*#", 90, start_pos=p2)

            kver = send_cmd(proc, reader, "uname -m; uname -i; sysctl -n kern.version kern.sched.name", "KV", 60)
            if "amd64" in kver and "ATRIUM-NODEBUG" in kver and EXPECTED_IDENT in kver and "Laminar" in kver:
                guest_rows.append(("amd64_kernel_install_and_boot", 0, f"booted amd64 ATRIUM-NODEBUG+Laminar ({EXPECTED_IDENT})"))
                qident = shlex.quote(EXPECTED_IDENT)
                send_cmd(proc, reader, f"sh /opt/gm-p2/run-p2.sh {qident}; echo P2_DONE=$?", "P2", 480)
                send_cmd(proc, reader, "(cd /opt/gm-p2 && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)
            else:
                clean_kv = " ".join(kver.split())
                guest_rows.append(("amd64_kernel_install_and_boot", 1, f"unexpected amd64 kernel: {clean_kv}"))

            proc.stdin.write(b"shutdown -p now\r")
            proc.stdin.flush()
            poweroff_boot2 = proc.wait(timeout=180)
            proc = None

    try:
        if os.path.getsize(EVIDENCE_RAW) > 0:
            with tarfile.open(EVIDENCE_RAW, "r:") as tf:
                tf.extractall(EVIDENCE_DIR)
        res_tsv = os.path.join(EVIDENCE_DIR, "results.tsv")
        if os.path.exists(res_tsv):
            with open(res_tsv) as rf:
                for line in rf:
                    parts = line.rstrip("\n").split("\t", 3)
                    if len(parts) == 4 and parts[0] == "CHECK":
                        guest_rows.append((parts[1], int(parts[2]), parts[3]))
    except Exception as e:
        guest_rows.append(("evidence_extract", 1, str(e)))
finally:
    if proc is not None and proc.poll() is None:
        proc.kill()
        proc.wait()
    subprocess.run(
        ["python3", CLEANUP_PY, VM_DIR, RUN_RAW_NAME, EVIDENCE_RAW_NAME],
        check=False,
    )
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = 0 if not any(os.path.exists(p) for p in (RUN_RAW, STAGE_TAR, EVIDENCE_RAW)) else 1
with open(RESULTS_FILE, "w") as rf:
    for name, rc, msg in guest_rows:
        rf.write(f"{name}\t{rc}\t{msg}\n")
    rf.write(f"poweroff_boot1\t{poweroff_boot1}\tACPI S5 clean poweroff (stage boot)\n")
    rf.write(f"poweroff_boot2\t{poweroff_boot2}\tACPI S5 clean poweroff (ATRIUM-NODEBUG amd64 boot)\n")
    rf.write(f"cleanup\t{cleanup_ok}\tdisposable clone, stage tar, and evidence image deleted\n")
PY
py_rc=$?
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

ok "stage tar extracted, ATRIUM-NODEBUG amd64 booted, and guest session completed"
while IFS='	' read -r name rc msg; do
    if [ "$rc" = "0" ]; then
        ok "$name: $msg"
    else
        bad "$name (rc=$rc): $msg"
    fi
done < "$RESULTS_FILE"

gate_end
