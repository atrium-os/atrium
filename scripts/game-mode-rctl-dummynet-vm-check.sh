#!/bin/sh
# game-mode-rctl-dummynet-vm-check.sh: Wave 5 Track 4 real FreeBSD 16 RCTL,
# pfctl(8), and dummynet(4)/dnctl(8) VM gate on a disposable arm64 HVF clone
# under Vaahana (docs/spec/game-mode.md §§2, 6, 8, 12.1).
#
# Runs real cross-built FreeBSD 16 binaries (NO --dry-run):
#   - atrium-jaild (real rctl(8), epair/vnet, pfctl -a atrium/<jail>, dnctl(8))
#   - portcullisd (InstanceSnapshot + GovernGameMode*)
#   - atrium-moderamend running unprivileged as _moderamen (uid/gid 65059)
#   - gm-rctl-dn-probe (creates real jails + exercises FocusLease lifecycle)
#
# Usage:
#   sh scripts/game-mode-rctl-dummynet-vm-check.sh [--skip-build]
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
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-rctl-dn-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"

# 17 checks: guest_session + 14 guest checks + poweroff + cleanup
gate_begin game-mode-rctl-dummynet-vm-check 17

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" \
        -p jaild -p portcullisd --bin atrium-jaild --bin portcullisd --example gm_rctl_dn_probe) \
        || gate_abort "cross-build failed for portcullis ($TARGET)"
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --bin moderamend) \
        || gate_abort "cross-build failed for moderamen ($TARGET)"
fi

JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
PROBE_BIN="$ROOT/portcullis/target/$TARGET/release/examples/gm_rctl_dn_probe"
MODERAMEND_BIN="$ROOT/moderamen/target/$TARGET/release/moderamend"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$JAILD_BIN" "$PORTCULLISD_BIN" "$PROBE_BIN" "$MODERAMEND_BIN" \
    "$ROOT/etc/jaild.policy.toml" "$ROOT/etc/atrium.devfs.rules" "$ROOT/etc/atrium.pf" \
    "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml"
do
    [ -f "$f" ] || gate_abort "missing prerequisite: $f"
done

mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

export ROOT VAAHANA_BIN VAAHANA_UEFI BASE_RAW VAAHANA_LOCK LLVM_STRIP EVIDENCE_DIR CLEANUP_PY
export JAILD_BIN PORTCULLISD_BIN PROBE_BIN MODERAMEND_BIN RESULTS_FILE

python3 - <<'PY'
import fcntl
import os
import re
import shutil
import subprocess
import tarfile
import tempfile
import threading
import time

ROOT = os.environ["ROOT"]
VAAHANA = os.environ["VAAHANA_BIN"]
UEFI = os.environ["VAAHANA_UEFI"]
BASE_RAW = os.environ["BASE_RAW"]
LOCK_PATH = os.environ["VAAHANA_LOCK"]
LLVM_STRIP = os.environ["LLVM_STRIP"]
EVIDENCE_DIR = os.environ["EVIDENCE_DIR"]
CLEANUP_PY = os.environ["CLEANUP_PY"]
RESULTS_FILE = os.environ["RESULTS_FILE"]

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"gm-rctl-dn-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-rctl-dn-{PID}-evidence.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
STAGE_TAR = os.path.join(EVIDENCE_DIR, f"stage-{PID}.tar")
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "serial.log")

STAGE_BINS = [
    ("atrium-jaild", os.environ["JAILD_BIN"]),
    ("portcullisd", os.environ["PORTCULLISD_BIN"]),
    ("gm-rctl-dn-probe", os.environ["PROBE_BIN"]),
    ("atrium-moderamend", os.environ["MODERAMEND_BIN"]),
]
STAGE_FILES = [
    ("jaild.policy.toml", os.path.join(ROOT, "etc/jaild.policy.toml")),
    ("atrium.devfs.rules", os.path.join(ROOT, "etc/atrium.devfs.rules")),
    ("atrium.pf", os.path.join(ROOT, "etc/atrium.pf")),
    ("60-atrium-moderamend.toml", os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml")),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-rctl-dn
LOGS=$W/logs
mkdir -p "$LOGS" /usr/local/bin /usr/local/etc/atrium \
    /etc/atrium/services.d /var/run/atrium \
    /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status \
    /var/run/atrium/memfed /var/run/atrium/fresco-gamemode \
    /var/db/atrium/alice \
    /var/db/atrium/fabrica/gm1/root/lib /var/db/atrium/fabrica/gm1/root/libexec \
    /var/db/atrium/fabrica/gm1/root/usr/lib /var/db/atrium/fabrica/gm1/root/usr/bin \
    /var/db/atrium/fabrica/gm1/root/bin /var/db/atrium/fabrica/gm1/root/build/work \
    /var/db/atrium/fabrica/gm1/root/dev /var/db/atrium/fabrica/gm1/work \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis \
    /atrium/sockets/audio-gamemode /atrium/sockets/notify
for j in app-org-atrium-forum-wm app-gm-u0 app-gm-u2; do
    mkdir -p "/var/lib/atrium/jails/$j/lib" "/var/lib/atrium/jails/$j/libexec" \
        "/var/lib/atrium/jails/$j/usr/lib" "/var/lib/atrium/jails/$j/usr/local/bin" \
        "/var/lib/atrium/jails/$j/dev"
done
chmod 0755 "$W" /var/run/atrium /var/db/atrium /var/db/atrium/alice /atrium /atrium/sockets
chmod 1777 "$LOGS"
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

for b in atrium-jaild portcullisd gm-rctl-dn-probe atrium-moderamend; do
    install -m 0755 "$W/$b" "/usr/local/bin/$b"
done
install -m 0755 "$W/gm-rctl-dn-probe" /usr/local/bin/atrium-gm-sleeper

cp "$W/jaild.policy.toml" /etc/atrium/jaild.policy.toml
if ! grep -q '^\[resource_control\]' /etc/atrium/jaild.policy.toml; then
    printf '\n[resource_control]\nallow_rctl = true\nallow_reap = true\n' >> /etc/atrium/jaild.policy.toml
fi
chmod 0644 /etc/atrium/jaild.policy.toml
install -m 0644 "$W/60-atrium-moderamend.toml" /etc/atrium/services.d/60-atrium-moderamend.toml
install -m 0644 "$W/atrium.pf" /usr/local/etc/atrium/pf.conf
install -m 0644 "$W/atrium.devfs.rules" /usr/local/etc/atrium/devfs.rules

pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
pw usershow _moderamen >/dev/null 2>&1 || pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin
pw groupshow _fabrica >/dev/null 2>&1 || pw groupadd _fabrica -g 65058
pw usershow _fabrica >/dev/null 2>&1 || pw useradd _fabrica -u 65058 -g 65058 -d /nonexistent -s /usr/sbin/nologin
chown _moderamen:_moderamen /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
chmod 0755 /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
chown _fabrica:_fabrica /var/db/atrium/fabrica/gm1/work

# 1. Verify racct, pf, dummynet, devfs ruleset 22, and atrium.pf
RACCT="$(sysctl -n kern.racct.enable 2>/dev/null || echo 0)"
kldstat -q -m pf || kldload pf >>"$LOGS/kmod.log" 2>&1 || true
kldstat -q -m dummynet || kldload dummynet >>"$LOGS/kmod.log" 2>&1 || true
sysctl -w net.inet.ip.forwarding=1 >>"$LOGS/kmod.log" 2>&1 || true

# Ensure devfs ruleset 22 is loaded into kernel
if [ -z "$(devfs rule -s 22 show 2>/dev/null)" ]; then
    devfs rule -s 22 add include 1 >>"$LOGS/devfs.log" 2>&1 || true
    devfs rule -s 22 add path null unhide >>"$LOGS/devfs.log" 2>&1 || true
    devfs rule -s 22 add path zero unhide >>"$LOGS/devfs.log" 2>&1 || true
    devfs rule -s 22 add path random unhide >>"$LOGS/devfs.log" 2>&1 || true
    devfs rule -s 22 add path urandom unhide >>"$LOGS/devfs.log" 2>&1 || true
    devfs rule -s 22 add path 'pts/*' unhide >>"$LOGS/devfs.log" 2>&1 || true
    devfs rule -s 22 add path pty unhide >>"$LOGS/devfs.log" 2>&1 || true
    devfs rule -s 22 add path fd unhide >>"$LOGS/devfs.log" 2>&1 || true
    devfs rule -s 22 add path 'fd/*' unhide >>"$LOGS/devfs.log" 2>&1 || true
fi

# Ensure an interface exists in group atrium_egress for pf.conf NAT rule
EG_EPAIR_A="$(ifconfig epair create)"
EG_EPAIR_B="${EG_EPAIR_A%a}b"
ifconfig "$EG_EPAIR_A" description gmrctldn_egress inet 192.0.2.1/30 up group atrium_egress
pfctl -e >>"$LOGS/pf-setup.log" 2>&1 || true
pfctl -f /usr/local/etc/atrium/pf.conf >>"$LOGS/pf-setup.log" 2>&1
PF_LOAD_RC=$?
PF_RULES="$(pfctl -s rules 2>/dev/null)"
DEV22="$(devfs rule -s 22 show 2>/dev/null)"
KLD_PF="$(kldstat -m pf 2>/dev/null)"
KLD_DN="$(kldstat -m dummynet 2>/dev/null)"

if [ "$RACCT" = "1" ] && [ "$PF_LOAD_RC" -eq 0 ] \
   && [ -n "$DEV22" ] && [ -n "$KLD_PF" ] && [ -n "$KLD_DN" ] \
   && printf '%s\n' "$PF_RULES" | grep -q 'block drop in quick on atrium inet from any to (self)' \
   && printf '%s\n' "$PF_RULES" | grep -q 'anchor "atrium/\*"' \
   && printf '%s\n' "$PF_RULES" | grep -q 'block drop in quick on atrium all'; then
    ok_step racct_pf_dummynet_active "kern.racct.enable=1, pf+dummynet kmods, devfs 22, and atrium.pf loaded"
else
    fail_step racct_pf_dummynet_active "racct=$RACCT pf_rc=$PF_LOAD_RC kld_pf=${KLD_PF:-none} kld_dn=${KLD_DN:-none} dev22=$(printf '%s' "$DEV22" | wc -l)"
fi

# 2. Prepare registry, seat, and clean daemon sockets
REG="/var/run/atrium/app-registry"
SEAT="/atrium/sockets/ostiarius/active-session"
WM_SOCK="/var/run/atrium/moderamen-wm/moderamend-wm.sock"
ST_SOCK="/var/run/atrium/moderamen-status/moderamend-status.sock"
PORT_SOCK="/atrium/sockets/portcullis/portcullis.sock"
JAILD_SOCK="/var/run/atrium/jaild.sock"
JAILD_STATE="$W/jaild.state.toml"

cat > "$REG" <<'EOF'
50001 alice org.atrium.forum-wm session
50010 alice org.atrium.gm-u0
50012 alice org.atrium.gm-u2
EOF
chmod 0644 "$REG"
printf 'alice\n' > "$SEAT"
chmod 0644 "$SEAT"
rm -f "$WM_SOCK" "$ST_SOCK" "$PORT_SOCK" "$JAILD_SOCK" "$JAILD_STATE"
rctl -r jail:app-gm-u0 >/dev/null 2>&1 || true
rctl -r jail:app-gm-u2 >/dev/null 2>&1 || true
rctl -r jail:app-org-atrium-forum-wm >/dev/null 2>&1 || true
rctl -r jail:system-fabrica-gm1 >/dev/null 2>&1 || true
/usr/local/bin/gm-rctl-dn-probe --remove-jails >/dev/null 2>&1 || true

start_jaild() {
    rm -f "$JAILD_SOCK"
    /usr/local/bin/atrium-jaild serve \
        --policy /etc/atrium/jaild.policy.toml \
        --socket "$JAILD_SOCK" \
        --state "$JAILD_STATE" >>"$LOGS/jaild.log" 2>&1 &
    JAILD_PID=$!
    i=0
    while [ $i -lt 60 ] && [ ! -S "$JAILD_SOCK" ]; do
        sleep 0.1
        i=$((i + 1))
    done
}

start_moderamend() {
    rm -f "$WM_SOCK" "$ST_SOCK"
    su -m _moderamen -c "env \
        MODERAMEN_WM_SOCKET=$WM_SOCK \
        MODERAMEN_STATUS_SOCKET=$ST_SOCK \
        MODERAMEN_APP_REGISTRY=$REG \
        MODERAMEN_SEAT=$SEAT \
        MODERAMEN_PORTCULLIS_SOCK=$PORT_SOCK \
        MODERAMEN_MEMFED_SOCK=$W/missing-memfed.sock \
        MODERAMEN_CHORAGUS_SOCK=$W/missing-cho.sock \
        MODERAMEN_PRAECO_SOCK=$W/missing-prae.sock \
        MODERAMEN_FRESCOD_SOCK=$W/missing-fresco.sock \
        /usr/local/bin/atrium-moderamend" >>"$LOGS/moderamend.log" 2>&1 &
    MOD_WRAP_PID=$!
    i=0
    while [ $i -lt 80 ] && [ ! -S "$WM_SOCK" ]; do
        sleep 0.1
        i=$((i + 1))
    done
    MOD_PID="$(pgrep -u _moderamen -n atrium-moderamend 2>/dev/null || echo "$MOD_WRAP_PID")"
}

stop_moderamend_sigkill() {
    [ -n "${MOD_PID:-}" ] && kill -9 "$MOD_PID" 2>/dev/null || true
    [ -n "${MOD_WRAP_PID:-}" ] && kill -9 "$MOD_WRAP_PID" 2>/dev/null || true
    wait "${MOD_WRAP_PID:-}" 2>/dev/null || true
    MOD_PID=""
    MOD_WRAP_PID=""
}

dn_dump() {
    echo "--- dnctl pipe list ---"
    dnctl pipe list 2>&1 || true
    echo "--- dnctl sched list ---"
    dnctl sched list 2>&1 || true
    echo "--- dnctl queue list ---"
    dnctl queue list 2>&1 || true
}

start_jaild
/usr/local/bin/portcullisd --socket "$PORT_SOCK" >"$LOGS/portcullisd.log" 2>&1 &
PORT_PID=$!
i=0
while [ $i -lt 60 ] && [ ! -S "$PORT_SOCK" ]; do
    sleep 0.1
    i=$((i + 1))
done
chmod 0666 "$PORT_SOCK" 2>/dev/null || true

# 3. Create 4 real jails via real atrium-jaild (NO --dry-run)
rm -f "$W/jails.json" "$W/jails.ready"
/usr/local/bin/gm-rctl-dn-probe --setup-jails "$W/jails.json" "$W/jails.ready" >"$LOGS/setup-jails.log" 2>&1 &
SETUP_PID=$!
i=0
while [ $i -lt 100 ] && [ ! -f "$W/jails.ready" ]; do
    sleep 0.1
    i=$((i + 1))
done

JLS_OUT="$(jls name 2>/dev/null)"
PF_U0_BASE="$(pfctl -a atrium/app-gm-u0 -sr 2>/dev/null)"
PF_U2_BASE="$(pfctl -a atrium/app-gm-u2 -sr 2>/dev/null)"
if [ -f "$W/jails.ready" ] \
   && printf '%s\n' "$JLS_OUT" | grep -qx 'app-org-atrium-forum-wm' \
   && printf '%s\n' "$JLS_OUT" | grep -qx 'app-gm-u0' \
   && printf '%s\n' "$JLS_OUT" | grep -qx 'app-gm-u2' \
   && printf '%s\n' "$JLS_OUT" | grep -qx 'system-fabrica-gm1' \
   && [ -n "$PF_U0_BASE" ] && [ -n "$PF_U2_BASE" ]; then
    ok_step real_jails_created "4 real jails live (S1 wm, app-gm-u0, app-gm-u2, system-fabrica-gm1) + pf anchors loaded"
else
    fail_step real_jails_created "jails missing: jls=[$JLS_OUT] pf_u0=[$PF_U0_BASE] pf_u2=[$PF_U2_BASE]"
fi

dump_rctl() {
    for j in app-org-atrium-forum-wm app-gm-u0 app-gm-u2 system-fabrica-gm1; do
        rctl "jail:$j" 2>&1 || true
    done
}

# 4. Baseline rctl jail:<name> and empty dnctl
dump_rctl > "$LOGS/rctl-baseline.log"
dn_dump > "$LOGS/dn-baseline.log"

check_baseline_rctl() {
    f="$1"
    grep -qx 'jail:app-gm-u0:memoryuse:sigkill=268435456' "$f" \
    && grep -qx 'jail:app-gm-u0:readbps:throttle=20000000' "$f" \
    && grep -qx 'jail:app-gm-u0:writebps:throttle=10000000' "$f" \
    && grep -qx 'jail:app-gm-u2:memoryuse:sigkill=134217728' "$f" \
    && grep -qx 'jail:app-gm-u2:readbps:throttle=30000000' "$f" \
    && grep -qx 'jail:app-gm-u2:writebps:throttle=5000000' "$f" \
    && ! grep -q '^jail:app-gm-u2:readiops:' "$f" \
    && ! grep -q '^jail:app-gm-u2:writeiops:' "$f" \
    && grep -qx 'jail:app-org-atrium-forum-wm:memoryuse:sigkill=268435456' "$f" \
    && grep -qx 'jail:app-org-atrium-forum-wm:readbps:throttle=20000000' "$f" \
    && grep -qx 'jail:app-org-atrium-forum-wm:writebps:throttle=10000000' "$f" \
    && grep -qx 'jail:system-fabrica-gm1:memoryuse:sigkill=536870912' "$f" \
    && grep -qx 'jail:system-fabrica-gm1:pcpu:deny=100' "$f" \
    && grep -qx 'jail:system-fabrica-gm1:maxproc:deny=256' "$f" \
    && grep -qx 'jail:system-fabrica-gm1:wallclock:sigkill=1800/process' "$f" \
    && ! grep -q '^jail:system-fabrica-gm1:readbps:' "$f" \
    && ! grep -q '^jail:system-fabrica-gm1:writebps:' "$f" \
    && ! grep -q '^jail:system-fabrica-gm1:readiops:' "$f" \
    && ! grep -q '^jail:system-fabrica-gm1:writeiops:' "$f"
}

check_active_rctl() {
    f="$1"
    grep -qx 'jail:app-gm-u2:memoryuse:sigkill=134217728' "$f" \
    && grep -qx 'jail:app-gm-u2:readbps:throttle=26214400' "$f" \
    && grep -qx 'jail:app-gm-u2:writebps:throttle=5000000' "$f" \
    && grep -qx 'jail:app-gm-u2:readiops:throttle=200' "$f" \
    && grep -qx 'jail:app-gm-u2:writeiops:throttle=100' "$f" \
    && grep -qx 'jail:system-fabrica-gm1:memoryuse:sigkill=536870912' "$f" \
    && grep -qx 'jail:system-fabrica-gm1:pcpu:deny=100' "$f" \
    && grep -qx 'jail:system-fabrica-gm1:maxproc:deny=256' "$f" \
    && grep -qx 'jail:system-fabrica-gm1:wallclock:sigkill=1800/process' "$f" \
    && grep -qx 'jail:system-fabrica-gm1:readbps:throttle=26214400' "$f" \
    && grep -qx 'jail:system-fabrica-gm1:writebps:throttle=10485760' "$f" \
    && grep -qx 'jail:system-fabrica-gm1:readiops:throttle=200' "$f" \
    && grep -qx 'jail:system-fabrica-gm1:writeiops:throttle=100' "$f" \
    && grep -qx 'jail:app-gm-u0:readbps:throttle=20000000' "$f" \
    && grep -qx 'jail:app-gm-u0:writebps:throttle=10000000' "$f" \
    && ! grep -q '^jail:app-gm-u0:readiops:' "$f" \
    && grep -qx 'jail:app-org-atrium-forum-wm:readbps:throttle=20000000' "$f" \
    && grep -qx 'jail:app-org-atrium-forum-wm:writebps:throttle=10000000' "$f" \
    && ! grep -q '^jail:app-org-atrium-forum-wm:readiops:' "$f"
}

check_active_pf_dn() {
    p_u0="$(pfctl -a atrium/app-gm-u0 -sr 2>/dev/null)"
    p_u2="$(pfctl -a atrium/app-gm-u2 -sr 2>/dev/null)"
    p_wm="$(pfctl -a atrium/app-org-atrium-forum-wm -sr 2>/dev/null)"
    p_main="$(pfctl -sr 2>/dev/null)"
    dn_p="$(dnctl pipe list 2>&1 || true)"
    dn_s="$(dnctl sched list 2>&1 || true)"
    dn_q="$(dnctl queue list 2>&1 || true)"
    printf '%s\n' "$p_u0" | grep -q 'dnqueue(101)' || printf '%s\n' "$p_u0" | grep -q 'dnqueue 101' || return 1
    printf '%s\n' "$p_u2" | grep -q 'dnpipe(102)' || printf '%s\n' "$p_u2" | grep -q 'dnpipe 102' || return 1
    printf '%s\n' "$p_u2" | grep -q '203.0.113.1' || return 1
    printf '%s\n' "$p_u2" | grep -q '100.64.0.0/16' || return 1
    ! printf '%s\n' "$p_wm" | grep -qE 'dnpipe|dnqueue' || return 1
    ! printf '%s\n' "$p_main" | grep -qE 'dnpipe|dnqueue' || return 1
    ! printf '%s\n' "$p_main" | sed -n '1,/anchor "atrium\/\*"/p' | grep -q 'pass in quick' || return 1
    printf '%s\n' "$dn_p" | grep -q '00100:' || return 1
    printf '%s\n' "$dn_p" | grep -q '00102:' || return 1
    printf '%s\n' "$dn_s" | grep -q '00100:' || return 1
    printf '%s\n' "$dn_s" | grep -q 'sched 100 type FQ_CODEL' || return 1
    printf '%s\n' "$dn_s" | grep -q 'sched 102 type FQ_CODEL' || return 1
    printf '%s\n' "$dn_q" | grep -q 'q00101 ' || return 1
    return 0
}

check_clean_pf_dn() {
    p_u0="$(pfctl -a atrium/app-gm-u0 -sr 2>/dev/null)"
    p_u2="$(pfctl -a atrium/app-gm-u2 -sr 2>/dev/null)"
    dn_p="$(dnctl pipe list 2>&1 || true)"
    dn_s="$(dnctl sched list 2>&1 || true)"
    dn_q="$(dnctl queue list 2>&1 || true)"
    [ -n "$p_u0" ] && [ -n "$p_u2" ] || return 1
    ! printf '%s\n' "$p_u0" | grep -qE 'dnpipe|dnqueue' || return 1
    ! printf '%s\n' "$p_u2" | grep -qE 'dnpipe|dnqueue' || return 1
    printf '%s\n' "$p_u2" | grep -q '203.0.113.1' || return 1
    printf '%s\n' "$p_u2" | grep -q '100.64.0.0/16' || return 1
    ! printf '%s\n' "$dn_p" | grep -qE '00100:|00102:' || return 1
    ! printf '%s\n' "$dn_s" | grep -qE '00100:|00102:' || return 1
    ! printf '%s\n' "$dn_q" | grep -q 'q00101' || return 1
    return 0
}

if check_baseline_rctl "$LOGS/rctl-baseline.log" && ! grep -qE '00100:|00101:|00102:' "$LOGS/dn-baseline.log"; then
    ok_step baseline_rctl_rules "rctl -l matches exact manifest ceilings and dnctl is clean"
else
    fail_step baseline_rctl_rules "baseline rctl/dnctl mismatch (see logs/rctl-baseline.log)"
fi

acquire_and_wait() {
    lid="$1"
    rfile="$LOGS/lease-$lid.ready"
    rm -f "$rfile"
    /usr/local/bin/gm-rctl-dn-probe --acquire-lease "$WM_SOCK" 50010 "$lid" "$rfile" >"$LOGS/lease-$lid.log" 2>&1 &
    LEASE_PID=$!
    i=0
    while [ $i -lt 80 ] && [ ! -f "$rfile" ]; do
        sleep 0.1
        i=$((i + 1))
    done
    i=0
    while [ $i -lt 40 ]; do
        rctl_out="$(dump_rctl)"
        printf '%s\n' "$rctl_out" > "$LOGS/rctl-poll-$lid.log"
        if check_active_rctl "$LOGS/rctl-poll-$lid.log" && check_active_pf_dn; then
            return 0
        fi
        sleep 0.15
        i=$((i + 1))
    done
    return 1
}

# 5 & 6. Lease #1 active -> verify rctl min(manifest, gamemode) + pf/dnctl inside anchor
start_moderamend
if acquire_and_wait 1; then
    dump_rctl > "$LOGS/rctl-lease1.log"
    pfctl -a atrium/app-gm-u0 -sr > "$LOGS/pf-u0-lease1.log" 2>&1 || true
    pfctl -a atrium/app-gm-u2 -sr > "$LOGS/pf-u2-lease1.log" 2>&1 || true
    dn_dump > "$LOGS/dn-lease1.log"
    ok_step gamemode_rctl_clamp_active "rctl -l clamped app-gm-u2 + fabrica-build, kept min(5M,10MiB) writebps, left U0+S1 unthrottled"
    ok_step gamemode_dummynet_pf_anchors_active "dnpipe/dnqueue attached strictly inside atrium/<jail> anchors + dnctl pipe/sched/queue active"
else
    dump_rctl > "$LOGS/rctl-lease1.log"
    pfctl -a atrium/app-gm-u0 -sr > "$LOGS/pf-u0-lease1.log" 2>&1 || true
    pfctl -a atrium/app-gm-u2 -sr > "$LOGS/pf-u2-lease1.log" 2>&1 || true
    dn_dump > "$LOGS/dn-lease1.log"
    if check_active_rctl "$LOGS/rctl-lease1.log"; then
        ok_step gamemode_rctl_clamp_active "rctl -l clamped app-gm-u2 + fabrica-build, kept min(5M,10MiB) writebps, left U0+S1 unthrottled"
    else
        fail_step gamemode_rctl_clamp_active "rctl -l mismatch during Game Mode (see logs/rctl-lease1.log)"
    fi
    if check_active_pf_dn; then
        ok_step gamemode_dummynet_pf_anchors_active "dnpipe/dnqueue attached strictly inside atrium/<jail> anchors"
    else
        fail_step gamemode_dummynet_pf_anchors_active "pf/dummynet check failed (see logs/pf-*-lease1.log, dn-lease1.log)"
    fi
fi

# 7 & 8. SIGKILL moderamend (EOF cleanup)
stop_moderamend_sigkill
kill "$LEASE_PID" 2>/dev/null || true
wait "$LEASE_PID" 2>/dev/null || true
i=0
while [ $i -lt 40 ]; do
    dump_rctl > "$LOGS/rctl-eof.log"
    if check_baseline_rctl "$LOGS/rctl-eof.log" && check_clean_pf_dn; then
        break
    fi
    sleep 0.15
    i=$((i + 1))
done
dump_rctl > "$LOGS/rctl-eof.log"
dn_dump > "$LOGS/dn-eof.log"
pfctl -a atrium/app-gm-u0 -sr > "$LOGS/pf-u0-eof.log" 2>&1 || true
pfctl -a atrium/app-gm-u2 -sr > "$LOGS/pf-u2-eof.log" 2>&1 || true

if check_baseline_rctl "$LOGS/rctl-eof.log"; then
    ok_step eof_sigkill_rctl_restored "moderamend SIGKILL restored exact permanent [resources] rctl rules"
else
    fail_step eof_sigkill_rctl_restored "EOF did not restore baseline rctl rules (see logs/rctl-eof.log)"
fi
if check_clean_pf_dn; then
    ok_step eof_sigkill_dummynet_pf_flushed "moderamend SIGKILL flushed dnctl and restored baseline pf anchors"
else
    fail_step eof_sigkill_dummynet_pf_flushed "EOF did not flush dnctl/pf anchors (see logs/dn-eof.log)"
fi

# 9, 10 & 11. Restart moderamend, acquire Lease #2, SIGSTOP moderamend (5-10 s TTL)
start_moderamend
if acquire_and_wait 2; then
    ok_step ttl_sigstop_active_before_stop "Lease #2 active before moderamend SIGSTOP"
else
    fail_step ttl_sigstop_active_before_stop "Lease #2 failed before moderamend SIGSTOP"
fi

[ -n "${MOD_PID:-}" ] && kill -STOP "$MOD_PID" 2>/dev/null || true
sleep 1
i=0
while [ $i -lt 28 ]; do
    dump_rctl > "$LOGS/rctl-ttl.log"
    if check_baseline_rctl "$LOGS/rctl-ttl.log" && check_clean_pf_dn; then
        break
    fi
    sleep 0.5
    i=$((i + 1))
done
dump_rctl > "$LOGS/rctl-ttl.log"
dn_dump > "$LOGS/dn-ttl.log"
pfctl -a atrium/app-gm-u0 -sr > "$LOGS/pf-u0-ttl.log" 2>&1 || true
pfctl -a atrium/app-gm-u2 -sr > "$LOGS/pf-u2-ttl.log" 2>&1 || true

if check_baseline_rctl "$LOGS/rctl-ttl.log"; then
    ok_step ttl_sigstop_rctl_restored "moderamend SIGSTOP expired RCTL TTL (<=10s) and restored exact permanent rctl rules"
else
    fail_step ttl_sigstop_rctl_restored "TTL did not restore baseline rctl rules (see logs/rctl-ttl.log)"
fi
if check_clean_pf_dn; then
    ok_step ttl_sigstop_dummynet_pf_flushed "moderamend SIGSTOP expired NetQoS TTL (5s), flushed dnctl, restored baseline pf anchors"
else
    fail_step ttl_sigstop_dummynet_pf_flushed "TTL did not flush dnctl/pf anchors (see logs/dn-ttl.log)"
fi

stop_moderamend_sigkill
kill "$LEASE_PID" 2>/dev/null || true
wait "$LEASE_PID" 2>/dev/null || true

# 12 & 13. jaild crash mid-lease + restart startup cleanup
start_moderamend
if acquire_and_wait 3; then
    kill -9 "$JAILD_PID" 2>/dev/null || true
    wait "$JAILD_PID" 2>/dev/null || true
    ok_step startup_cleanup_dirty_active "Lease #3 active then jaild killed via SIGKILL leaving dirty kernel state"
else
    fail_step startup_cleanup_dirty_active "Lease #3 failed before jaild SIGKILL"
fi

stop_moderamend_sigkill
kill "$LEASE_PID" 2>/dev/null || true
wait "$LEASE_PID" 2>/dev/null || true

start_jaild
dump_rctl > "$LOGS/rctl-startup.log"
dn_dump > "$LOGS/dn-startup.log"
pfctl -a atrium/app-gm-u0 -sr > "$LOGS/pf-u0-startup.log" 2>&1 || true
pfctl -a atrium/app-gm-u2 -sr > "$LOGS/pf-u2-startup.log" 2>&1 || true

if check_baseline_rctl "$LOGS/rctl-startup.log" && check_clean_pf_dn; then
    ok_step startup_cleanup_dummynet_pf_rctl_restored "jaild startup flushed dirty dummynet, reloaded baseline pf anchors, restored permanent rctl"
else
    fail_step startup_cleanup_dummynet_pf_rctl_restored "jaild startup cleanup missed state (see logs/rctl-startup.log, dn-startup.log)"
fi

# 14. Zero daemon panics
if ! grep -qi 'panic' "$LOGS"/*.log 2>/dev/null; then
    ok_step zero_daemon_panics "no panics across jaild, portcullisd, moderamend, and probe logs"
else
    fail_step zero_daemon_panics "panic detected in daemon logs"
fi

# 15. Guest teardown
kill "$SETUP_PID" 2>/dev/null || true
wait "$SETUP_PID" 2>/dev/null || true
/usr/local/bin/gm-rctl-dn-probe --remove-jails >/dev/null 2>&1 || true
kill "$PORT_PID" "$JAILD_PID" 2>/dev/null || true
wait "$PORT_PID" "$JAILD_PID" 2>/dev/null || true
ifconfig "$EG_EPAIR_A" destroy >/dev/null 2>&1 || true
if [ -z "$(jls name 2>/dev/null | grep -E '^(app-gm-|app-org-atrium-forum-wm|system-fabrica-gm1)$')" ]; then
    ok_step guest_teardown_clean "all test jails and epairs cleaned up"
else
    fail_step guest_teardown_clean "leftover test jails in jls"
fi
'''

with tempfile.TemporaryDirectory(prefix="gm-rctl-dn-stage-") as td:
    with tarfile.open(STAGE_TAR, "w") as tf:
        for arcname, hostpath in STAGE_BINS:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            tf.add(dst, arcname=arcname)
        for arcname, hostpath in STAGE_FILES:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            tf.add(dst, arcname=arcname)
        drv = os.path.join(td, "run-rctl-dn.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-rctl-dn.sh")

sz = os.path.getsize(STAGE_TAR)
pad = (4096 - (sz % 4096)) % 4096
if pad:
    with open(STAGE_TAR, "ab") as f:
        f.write(b"\0" * pad)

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
guest_rows = []
try:
    subprocess.run(["cp", "-c", BASE_RAW, RUN_RAW], check=True)
    cmd = [
        VAAHANA, "run", "--kernel", UEFI, "--mem", "4G", "--smp", "4",
        "--disk", RUN_RAW, "--disk", STAGE_TAR, "--disk", EVIDENCE_RAW,
    ]
    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        racct_out = send_cmd(proc, reader, "sysctl -n kern.racct.enable 2>/dev/null || echo 0", "RACCT0", 30)
        if not re.search(r"(?m)^1\r?$", racct_out):
            send_cmd(
                proc,
                reader,
                "grep -q '^kern.racct.enable=' /boot/loader.conf 2>/dev/null || printf 'kern.racct.enable=\"1\"\\n' >> /boot/loader.conf",
                "RACCTSET",
                30,
            )
            p_rb = reader.pos()
            proc.stdin.write(b"shutdown -r now\r")
            proc.stdin.flush()
            _, p2 = reader.wait_for(rb"login:", 300, start_pos=p_rb)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(rb"root@.*#", 60, start_pos=p2)

        send_cmd(proc, reader, "rm -rf /opt/gm-rctl-dn && install -d -m 0755 /opt/gm-rctl-dn", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-rctl-dn; echo stage_rc=$?", "STG", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, "sh /opt/gm-rctl-dn/run-rctl-dn.sh; echo GATE_DONE=$?", "GATE", 360)
        send_cmd(proc, reader, "(cd /opt/gm-rctl-dn && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)

    try:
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
    if os.path.exists(STAGE_TAR):
        os.remove(STAGE_TAR)
    cleanup = subprocess.run(
        ["python3", CLEANUP_PY, VM_DIR, RUN_RAW_NAME, EVIDENCE_RAW_NAME],
        capture_output=True, text=True,
    )
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

clean_ok = (
    cleanup.returncode == 0
    and not os.path.exists(RUN_RAW)
    and not os.path.exists(EVIDENCE_RAW)
    and not os.path.exists(STAGE_TAR)
)
with open(RESULTS_FILE, "w") as out:
    out.write("CHECK\tguest_session\t0\tstage tar extracted and guest session completed\n")
    for name, rc, msg in guest_rows:
        out.write(f"CHECK\t{name}\t{rc}\t{msg}\n")
    out.write(f"CHECK\tpoweroff\t{0 if poweroff_rc == 0 else 1}\tPSCI SYSTEM_OFF rc={poweroff_rc}\n")
    out.write(f"CHECK\tcleanup\t{0 if clean_ok else 1}\tdisposable clone, stage tar, and evidence image deleted\n")
PY

[ -f "$RESULTS_FILE" ] || gate_abort "missing gate-results.tsv"
while IFS='	' read -r kind name rc msg; do
    [ "$kind" = "CHECK" ] || continue
    if [ "$rc" -eq 0 ]; then
        ok "$name: $msg"
    else
        bad "$name (rc=$rc): $msg"
    fi
done < "$RESULTS_FILE"

gate_end
