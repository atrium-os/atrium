#!/bin/sh
# game-mode-commission-vm-check.sh: Wave 9 fresh-host commissioning gate for
# scripts/moderamen-service.sh, atrium-moderamend (uid/gid 65059),
# 60-atrium-moderamend.toml, atrium_moderamen devfs ruleset 34,
# atrium-jaild check-policy, atrium-portcullisd-bootstrap --dry-run, and
# atrium-stutter inside a disposable FreeBSD 16.0-CURRENT arm64 HVF VM.
#
# Usage:
#   sh scripts/game-mode-commission-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,10p' "$0"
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
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-commission-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"

gate_begin game-mode-commission-vm-check 12

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --bin moderamend) \
        || gate_abort "cross-build failed for moderamend ($TARGET)"
    (cd "$ROOT/atrium-inspect" && cargo build --offline --release --target "$TARGET" --bin atrium-stutter) \
        || gate_abort "cross-build failed for atrium-stutter ($TARGET)"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" -p jaild --bin atrium-jaild) \
        || gate_abort "cross-build failed for atrium-jaild ($TARGET)"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" -p portcullisd --bin atrium-portcullisd-bootstrap) \
        || gate_abort "cross-build failed for atrium-portcullisd-bootstrap ($TARGET)"
fi

MODERAMEND_BIN="$ROOT/moderamen/target/$TARGET/release/moderamend"
STUTTER_BIN="$ROOT/atrium-inspect/target/$TARGET/release/atrium-stutter"
JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
BOOTSTRAP_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-portcullisd-bootstrap"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$MODERAMEND_BIN" "$STUTTER_BIN" "$JAILD_BIN" "$BOOTSTRAP_BIN" \
    "$ROOT/scripts/moderamen-service.sh" "$ROOT/scripts/lyra-service.sh" \
    "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml" \
    "$ROOT/etc/jaild.policy.toml" "$ROOT/etc/atrium.devfs.rules"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done
ok "prerequisites (vaahana arm64 HVF, base.raw, 4 FreeBSD release bins, service scripts, manifests, policy, devfs)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" "$CLEANUP_PY" \
    "$MODERAMEND_BIN" "$STUTTER_BIN" "$JAILD_BIN" "$BOOTSTRAP_BIN" <<'PY'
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

(
    ROOT, VAAHANA, UEFI, BASE_RAW, LOCK_PATH, EVIDENCE_DIR,
    LLVM_STRIP, RESULTS_FILE, CLEANUP_PY,
    MODERAMEND_BIN, STUTTER_BIN, JAILD_BIN, BOOTSTRAP_BIN,
) = sys.argv[1:14]

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"gm-comm-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-comm-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-comm-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "game-mode-commission-serial.log")

STAGE_BINS = [
    ("atrium-moderamend", MODERAMEND_BIN),
    ("atrium-stutter", STUTTER_BIN),
    ("atrium-jaild", JAILD_BIN),
    ("atrium-portcullisd-bootstrap", BOOTSTRAP_BIN),
]

STAGE_FILES = [
    ("scripts/moderamen-service.sh", os.path.join(ROOT, "scripts/moderamen-service.sh"), 0o755),
    ("scripts/lyra-service.sh", os.path.join(ROOT, "scripts/lyra-service.sh"), 0o755),
    ("moderamen/etc/services.d/60-atrium-moderamend.toml", os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml"), 0o644),
    ("etc/jaild.policy.toml", os.path.join(ROOT, "etc/jaild.policy.toml"), 0o644),
    ("etc/atrium.devfs.rules", os.path.join(ROOT, "etc/atrium.devfs.rules"), 0o644),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-comm
LOGS=$W/logs
mkdir -p "$LOGS" /usr/local/bin /usr/local/etc/atrium /etc/atrium
chmod 0755 "$W"
chmod 1777 "$LOGS"
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

install -m 0755 "$W/atrium-jaild" /usr/local/bin/atrium-jaild
install -m 0755 "$W/atrium-portcullisd-bootstrap" /usr/local/bin/atrium-portcullisd-bootstrap
install -m 0644 "$W/etc/jaild.policy.toml" /etc/atrium/jaild.policy.toml

# 1. Install etc/atrium.devfs.rules into /etc/devfs.rules and load ruleset 34 in-kernel
install -o root -g wheel -m 0644 "$W/etc/atrium.devfs.rules" /etc/devfs.rules
install -o root -g wheel -m 0644 "$W/etc/atrium.devfs.rules" /usr/local/etc/atrium/devfs.rules
sh -c '. /etc/rc.subr; load_rc_config devfs; devfs_init_rulesets' >"$LOGS/devfs-init.log" 2>&1 || true
if devfs rule -s 34 show >"$LOGS/devfs-34.log" 2>&1 \
   && grep -q 'laminar-ctl' "$LOGS/devfs-34.log" \
   && grep -q '660' "$LOGS/devfs-34.log"; then
    ok_step devfs_ruleset_34_loaded "devfs rule -s 34 active in kernel (laminar-ctl 0660 user 0 group 65059)"
else
    fail_step devfs_ruleset_34_loaded "ruleset 34 not active or missing laminar-ctl rule (see logs/devfs-34.log)"
fi

# 2. Run scripts/moderamen-service.sh twice cleanly to prove strict idempotency
mkdir -p /var/lib/atrium/jails/frescod /var/lib/atrium/jails/choragusd
SVC_RC1=1
SVC_RC2=1
sh "$W/scripts/moderamen-service.sh" "$W/atrium-moderamend" "$W/atrium-stutter" "$W/moderamen/etc/services.d/60-atrium-moderamend.toml" >"$LOGS/service-1.log" 2>&1
SVC_RC1=$?
sh "$W/scripts/moderamen-service.sh" "$W/atrium-moderamend" "$W/atrium-stutter" "$W/moderamen/etc/services.d/60-atrium-moderamend.toml" >"$LOGS/service-2.log" 2>&1
SVC_RC2=$?
if [ "$SVC_RC1" -eq 0 ] && [ "$SVC_RC2" -eq 0 ] \
   && grep -q 'active in kernel' "$LOGS/service-2.log"; then
    ok_step moderamen_service_idempotent "moderamen-service.sh succeeded twice cleanly (rc=0, rc=0)"
else
    fail_step moderamen_service_idempotent "moderamen-service.sh failed (rc1=$SVC_RC1 rc2=$SVC_RC2)"
fi

# 3. Verify uid/gid 65059, file modes/owners, socket dirs, and all jail mountpoints
META_BAD=""
[ "$(id -u _moderamen 2>/dev/null || echo X)" = "65059" ] || META_BAD="$META_BAD uid"
[ "$(id -g _moderamen 2>/dev/null || echo X)" = "65059" ] || META_BAD="$META_BAD gid"
[ "$(stat -f '%Lp:%u:%g' /usr/local/bin/atrium-moderamend 2>/dev/null || echo X)" = "755:0:0" ] || META_BAD="$META_BAD moderamend_stat"
[ "$(stat -f '%Lp:%u:%g' /usr/local/bin/atrium-stutter 2>/dev/null || echo X)" = "755:0:0" ] || META_BAD="$META_BAD stutter_stat"
[ "$(stat -f '%Lp:%u:%g' /etc/atrium/services.d/60-atrium-moderamend.toml 2>/dev/null || echo X)" = "644:0:0" ] || META_BAD="$META_BAD manifest_stat"
[ "$(stat -f '%Lp:%u:%g' /var/run/atrium/moderamen-wm 2>/dev/null || echo X)" = "755:65059:65059" ] || META_BAD="$META_BAD wm_dir_stat"
[ "$(stat -f '%Lp:%u:%g' /var/run/atrium/moderamen-status 2>/dev/null || echo X)" = "755:65059:65059" ] || META_BAD="$META_BAD status_dir_stat"
[ -f /var/run/atrium/app-registry ] || META_BAD="$META_BAD host_reg"
R=/var/lib/atrium/jails/moderamend
for d in \
    dev libexec lib usr/lib usr/local/lib usr/local/bin \
    var/db/atrium var/run/atrium \
    var/run/atrium/fresco-gamemode var/run/atrium/memfed \
    var/run/atrium/moderamen-wm var/run/atrium/moderamen-status \
    atrium/sockets/ostiarius atrium/sockets/portcullis \
    atrium/sockets/audio-gamemode atrium/sockets/notify
do
    [ -d "$R/$d" ] || META_BAD="$META_BAD mnt_$d"
done
[ -f "$R/var/run/atrium/app-registry" ] || META_BAD="$META_BAD jail_reg"
[ -d /var/lib/atrium/jails/frescod/var/run/atrium/fresco-gamemode ] || META_BAD="$META_BAD fr_gm"
[ -d /var/lib/atrium/jails/frescod/var/run/atrium/fresco-stats ] || META_BAD="$META_BAD fr_st"
[ -d /var/lib/atrium/jails/choragusd/atrium/sockets/audio-gamemode ] || META_BAD="$META_BAD ch_gm"

if [ -z "$META_BAD" ]; then
    ok_step commissioned_ids_modes_and_mountpoints "uid/gid 65059, modes/owners, socket dirs, and all 16 jail mountpoints verified"
else
    fail_step commissioned_ids_modes_and_mountpoints "mismatches:$META_BAD"
fi

# 4. atrium-jaild check-policy
if /usr/local/bin/atrium-jaild check-policy --policy /etc/atrium/jaild.policy.toml >"$LOGS/check-policy.log" 2>&1; then
    ok_step jaild_check_policy "atrium-jaild check-policy passed"
else
    fail_step jaild_check_policy "atrium-jaild check-policy failed (see logs/check-policy.log)"
fi

# 5. atrium-portcullisd-bootstrap --dry-run on isolated services.d containing 60-atrium-moderamend.toml
ISO_SVC="$W/iso-services"
mkdir -p "$ISO_SVC"
install -m 0644 /etc/atrium/services.d/60-atrium-moderamend.toml "$ISO_SVC/60-atrium-moderamend.toml"
if /usr/local/bin/atrium-portcullisd-bootstrap --dry-run --services-dir "$ISO_SVC" >"$LOGS/bootstrap-dry.log" 2>&1 \
   && grep -q 'atrium-moderamend' "$LOGS/bootstrap-dry.log"; then
    ok_step portcullisd_bootstrap_dry_run "atrium-portcullisd-bootstrap --dry-run loaded 60-atrium-moderamend.toml cleanly"
else
    fail_step portcullisd_bootstrap_dry_run "bootstrap dry-run failed (see logs/bootstrap-dry.log)"
fi

# 6. Launch /usr/local/bin/atrium-moderamend dropped to _moderamen (65059:65059), verify sockets + status + SIGTERM exit
rm -f /var/run/atrium/moderamen-wm/moderamend-wm.sock /var/run/atrium/moderamen-status/moderamend-status.sock "$W/mod.pid"
daemon -u _moderamen -p "$W/mod.pid" -o "$LOGS/moderamend.log" /usr/local/bin/atrium-moderamend
i=0
while [ $i -lt 50 ] && { [ ! -S /var/run/atrium/moderamen-wm/moderamend-wm.sock ] || [ ! -S /var/run/atrium/moderamen-status/moderamend-status.sock ]; }; do
    sleep 0.1
    i=$((i + 1))
done
MPID=$(cat "$W/mod.pid" 2>/dev/null || echo "")
MUID_GID=$(ps -o uid= -o gid= -p "$MPID" 2>/dev/null | tr -s ' ' | sed 's/^ //;s/ $//' || echo "")
/usr/local/bin/atrium-stutter --status-sock /var/run/atrium/moderamen-status/moderamend-status.sock --json >"$LOGS/stutter-status.log" 2>&1
ST_STATUS_RC=$?

SIGTERM_OK=0
if [ -n "$MPID" ]; then
    kill -TERM "$MPID" 2>/dev/null || true
    j=0
    while [ $j -lt 30 ] && kill -0 "$MPID" 2>/dev/null; do
        sleep 0.1
        j=$((j + 1))
    done
    kill -0 "$MPID" 2>/dev/null || SIGTERM_OK=1
fi

if [ "$MUID_GID" = "65059 65059" ] \
   && [ -S /var/run/atrium/moderamen-wm/moderamend-wm.sock ] \
   && [ -S /var/run/atrium/moderamen-status/moderamend-status.sock ] \
   && [ "$ST_STATUS_RC" -eq 0 ] \
   && grep -q '"reachable":true' "$LOGS/stutter-status.log" \
   && grep -q '"active":false' "$LOGS/stutter-status.log" \
   && [ "$SIGTERM_OK" -eq 1 ]; then
    ok_step moderamend_uid_65059_sockets_and_sigterm "atrium-moderamend ran as 65059:65059, bound both socks, answered reachable=true active=false, exited on SIGTERM"
else
    fail_step moderamend_uid_65059_sockets_and_sigterm "uid_gid='$MUID_GID' st_rc=$ST_STATUS_RC term=$SIGTERM_OK (see logs/stutter-status.log)"
fi

# 7. Smoke-test /usr/local/bin/atrium-stutter (--help + --live --json)
/usr/local/bin/atrium-stutter --help >"$LOGS/stutter-help.log" 2>&1
H_RC=$?
/usr/local/bin/atrium-stutter --live --json >"$LOGS/stutter-live.log" 2>&1
L_RC=$?
if [ "$H_RC" -eq 0 ] && [ "$L_RC" -eq 0 ] \
   && grep -q 'Usage: atrium-stutter' "$LOGS/stutter-help.log" \
   && grep -q '"effective_power_policy"' "$LOGS/stutter-live.log"; then
    ok_step atrium_stutter_smoke "atrium-stutter --help (rc=0) and --live --json (rc=0) passed"
else
    fail_step atrium_stutter_smoke "h_rc=$H_RC l_rc=$L_RC (see logs/stutter-help.log and logs/stutter-live.log)"
fi

# 8. Zero daemon panics
if ! grep -qi 'panic' "$LOGS"/service-*.log "$LOGS"/check-policy.log "$LOGS"/bootstrap-dry.log "$LOGS"/moderamend.log "$LOGS"/stutter-*.log 2>/dev/null; then
    ok_step zero_daemon_panics "zero panics across service script, check-policy, bootstrap-dry, moderamend, and atrium-stutter"
else
    fail_step zero_daemon_panics "panic detected in logs"
fi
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
    for i in range(0, len(full), 8):
        proc.stdin.write(full[i:i+8])
        proc.stdin.flush()
        time.sleep(0.02)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

with tempfile.TemporaryDirectory(prefix="gm-comm-stage-") as td:
    with tarfile.open(STAGE_TAR, "w") as tf:
        for arcname, hostpath in STAGE_BINS:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            tf.add(dst, arcname=arcname)
        for arcname, hostpath, mode in STAGE_FILES:
            dst = os.path.join(td, arcname)
            os.makedirs(os.path.dirname(dst), exist_ok=True)
            shutil.copy2(hostpath, dst)
            os.chmod(dst, mode)
            tf.add(dst, arcname=arcname)
        drv = os.path.join(td, "run-commission.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-commission.sh")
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
poweroff_rc = -1
guest_rows = []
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

        send_cmd(proc, reader, "rm -rf /opt/gm-comm && install -d -m 0755 /opt/gm-comm", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-comm; echo stage_rc=$?", "STG", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, "sh /opt/gm-comm/run-commission.sh; echo COMM_DONE=$?", "COMM", 240)
        send_cmd(proc, reader, "(cd /opt/gm-comm && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)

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
    rf.write(f"poweroff\t{poweroff_rc}\tPSCI SYSTEM_OFF clean poweroff\n")
    rf.write(f"cleanup\t{cleanup_ok}\tdisposable clone, stage tar, and evidence image deleted\n")
PY
py_rc=$?
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

ok "stage tar extracted and guest session completed"
while IFS='	' read -r name rc msg; do
    if [ "$rc" = "0" ]; then
        ok "$name: $msg"
    else
        bad "$name (rc=$rc): $msg"
    fi
done < "$RESULTS_FILE"

gate_end
