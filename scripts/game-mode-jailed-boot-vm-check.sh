#!/bin/sh
# game-mode-jailed-boot-vm-check.sh: Wave 10 Track 2 live jailed-boot VM gate
# for atrium-moderamend under FreeBSD 16.0-CURRENT ATRIUM + Laminar kernel with
# real atrium-jaild, real portcullisd, real atrium-portcullisd-bootstrap (no
# --dry-run), devfs ruleset 34, and supervisor socket-inheritance auto-restart
# (docs/spec/game-mode.md §§2, 11, 12.1, 13).
#
# Usage:
#   sh scripts/game-mode-jailed-boot-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,9p' "$0"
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-jailed-boot-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"
OBJ_DIR="${OBJ_DIR:-$HOME/atrium-vm/laminar-p2-obj}"
KERNEL_BIN="${KERNEL_BIN:-$OBJ_DIR$ROOT/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM/kernel}"
VERS_C="${VERS_C:-$OBJ_DIR$ROOT/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM/vers.c}"
MOD_ROOT="${MOD_ROOT:-$OBJ_DIR$ROOT/freebsd-src/usr/src/arm64.aarch64/sys/ATRIUM/modules$ROOT/freebsd-src/usr/src/sys/modules}"
KMOD_NULLFS="$MOD_ROOT/nullfs/nullfs.ko"
KMOD_TMPFS="$MOD_ROOT/tmpfs/tmpfs.ko"
KMOD_PF="$MOD_ROOT/pf/pf.ko"
KMOD_PFLOG="$MOD_ROOT/pflog/pflog.ko"
KMOD_DUMMYNET="$MOD_ROOT/dummynet/dummynet.ko"
KMOD_EPAIR="$MOD_ROOT/if_epair/if_epair.ko"

gate_begin game-mode-jailed-boot-vm-check 17

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --bin moderamend) \
        || gate_abort "cross-build failed for moderamend ($TARGET)"
    (cd "$ROOT/atrium-inspect" && cargo build --offline --release --target "$TARGET" --bin atrium-stutter) \
        || gate_abort "cross-build failed for atrium-stutter ($TARGET)"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" \
        -p jaild --bin atrium-jaild --example gm_rctl_dn_probe) \
        || gate_abort "cross-build failed for jaild ($TARGET)"
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" \
        -p portcullisd --bin portcullisd --bin atrium-portcullisd-bootstrap) \
        || gate_abort "cross-build failed for portcullisd ($TARGET)"
fi

MODERAMEND_BIN="$ROOT/moderamen/target/$TARGET/release/moderamend"
STUTTER_BIN="$ROOT/atrium-inspect/target/$TARGET/release/atrium-stutter"
JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
PROBE_BIN="$ROOT/portcullis/target/$TARGET/release/examples/gm_rctl_dn_probe"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
BOOTSTRAP_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-portcullisd-bootstrap"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$KERNEL_BIN" "$KMOD_NULLFS" "$KMOD_TMPFS" "$KMOD_PF" "$KMOD_PFLOG" \
    "$KMOD_DUMMYNET" "$KMOD_EPAIR" \
    "$MODERAMEND_BIN" "$STUTTER_BIN" "$JAILD_BIN" \
    "$PROBE_BIN" "$PORTCULLISD_BIN" "$BOOTSTRAP_BIN" \
    "$ROOT/scripts/moderamen-service.sh" \
    "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml" \
    "$ROOT/etc/jaild.policy.toml" "$ROOT/etc/atrium.devfs.rules" "$ROOT/etc/atrium.pf"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done

EXPECTED_IDENT="ATRIUM"
if [ -f "$VERS_C" ]; then
    BUILD_TS=$(sed -n 's/^#define VERSTR "\([^\\"]*\)\\n.*/\1/p' "$VERS_C" | head -n 1)
    [ -n "$BUILD_TS" ] && EXPECTED_IDENT="$BUILD_TS"
fi
ok "prerequisites (vaahana arm64 HVF, base.raw, ATRIUM kernel [$EXPECTED_IDENT], 6 release bins, policy, devfs, service script)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" "$CLEANUP_PY" "$KERNEL_BIN" \
    "$EXPECTED_IDENT" "$MODERAMEND_BIN" "$STUTTER_BIN" "$JAILD_BIN" \
    "$PROBE_BIN" "$PORTCULLISD_BIN" "$BOOTSTRAP_BIN" \
    "$KMOD_NULLFS" "$KMOD_TMPFS" "$KMOD_PF" "$KMOD_PFLOG" \
    "$KMOD_DUMMYNET" "$KMOD_EPAIR" <<'PY'
import fcntl
import os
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
    ROOT, VAAHANA, UEFI, BASE_RAW, LOCK_PATH, EVIDENCE_DIR,
    LLVM_STRIP, RESULTS_FILE, CLEANUP_PY, KERNEL_BIN, EXPECTED_IDENT,
    MODERAMEND_BIN, STUTTER_BIN, JAILD_BIN, PROBE_BIN, PORTCULLISD_BIN, BOOTSTRAP_BIN,
    KMOD_NULLFS, KMOD_TMPFS, KMOD_PF, KMOD_PFLOG, KMOD_DUMMYNET, KMOD_EPAIR,
) = sys.argv[1:24]

KMOD_FILES = [
    ("kmods/nullfs.ko", KMOD_NULLFS),
    ("kmods/tmpfs.ko", KMOD_TMPFS),
    ("kmods/pf.ko", KMOD_PF),
    ("kmods/pflog.ko", KMOD_PFLOG),
    ("kmods/dummynet.ko", KMOD_DUMMYNET),
    ("kmods/if_epair.ko", KMOD_EPAIR),
]

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"gm-jboot-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-jboot-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-jboot-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "game-mode-jailed-boot-serial.log")

STAGE_BINS = [
    ("atrium-moderamend", MODERAMEND_BIN),
    ("atrium-stutter", STUTTER_BIN),
    ("atrium-jaild", JAILD_BIN),
    ("gm-rctl-dn-probe", PROBE_BIN),
    ("portcullisd", PORTCULLISD_BIN),
    ("atrium-portcullisd-bootstrap", BOOTSTRAP_BIN),
]

STAGE_FILES = [
    ("scripts/moderamen-service.sh", os.path.join(ROOT, "scripts/moderamen-service.sh"), 0o755),
    ("moderamen/etc/services.d/60-atrium-moderamend.toml", os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml"), 0o644),
    ("etc/jaild.policy.toml", os.path.join(ROOT, "etc/jaild.policy.toml"), 0o644),
    ("etc/atrium.devfs.rules", os.path.join(ROOT, "etc/atrium.devfs.rules"), 0o644),
    ("etc/atrium.pf", os.path.join(ROOT, "etc/atrium.pf"), 0o644),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-jboot
LOGS=$W/logs
EXPECTED_IDENT="$1"

mkdir -p "$LOGS" /usr/local/bin /usr/local/lib /usr/local/etc/atrium \
    /var/log/atrium /etc/atrium/services.d /var/run/atrium /var/db/atrium/alice \
    /var/db/atrium/fabrica/gm1/root/lib /var/db/atrium/fabrica/gm1/root/libexec \
    /var/db/atrium/fabrica/gm1/root/usr/lib /var/db/atrium/fabrica/gm1/root/usr/bin \
    /var/db/atrium/fabrica/gm1/root/bin /var/db/atrium/fabrica/gm1/root/build/work \
    /var/db/atrium/fabrica/gm1/root/dev /var/db/atrium/fabrica/gm1/work \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis \
    /atrium/sockets/audio-gamemode /atrium/sockets/notify
chmod 0755 "$W" /var/run/atrium /var/db/atrium /var/db/atrium/alice /atrium /atrium/sockets
chmod 1777 "$LOGS"
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

# Cleanup helper for child background processes on early or final exit
JAILD_PID=""
PORT_PID=""
SETUP_PID=""
BOOT_PID=""
LEASE_PID=""
EG_EPAIR_A=""
cleanup_guest() {
    [ -n "$LEASE_PID" ] && kill "$LEASE_PID" 2>/dev/null || true
    [ -n "$BOOT_PID" ] && kill -TERM "$BOOT_PID" 2>/dev/null || true
    i=0
    while [ -n "$BOOT_PID" ] && [ $i -lt 50 ] && kill -0 "$BOOT_PID" 2>/dev/null; do
        sleep 0.1
        i=$((i + 1))
    done
    [ -n "$BOOT_PID" ] && kill -9 "$BOOT_PID" 2>/dev/null || true
    [ -n "$SETUP_PID" ] && kill -TERM "$SETUP_PID" 2>/dev/null || true
    [ -n "$SETUP_PID" ] && wait "$SETUP_PID" 2>/dev/null || true
    /usr/local/bin/gm-rctl-dn-probe --remove-jails >/dev/null 2>&1 || true
    [ -n "$PORT_PID" ] && kill -TERM "$PORT_PID" 2>/dev/null || true
    [ -n "$JAILD_PID" ] && kill -TERM "$JAILD_PID" 2>/dev/null || true
    wait 2>/dev/null || true
    for leftover in atrium-moderamend app-org-atrium-forum-wm app-gm-u0 app-gm-u2 system-fabrica-gm1; do
        if jls -j "$leftover" jid >/dev/null 2>&1; then
            jail -r "$leftover" 2>/dev/null || true
        fi
    done
    for m in $(mount -p | awk '$2 ~ /^\/var\/lib\/atrium\/jails\/moderamend\// {print $2}' | sort -r); do
        umount -f "$m" 2>/dev/null || true
    done
    [ -n "$EG_EPAIR_A" ] && ifconfig "$EG_EPAIR_A" destroy >/dev/null 2>&1 || true
    rm -f /usr/local/bin/.gm-jail-sh
}
trap cleanup_guest EXIT

# Verify Boot 2 kernel identity, Laminar scheduler, racct, and /dev/laminar-ctl
KVER="$(sysctl -n kern.version 2>/dev/null || true)"
KSCHED="$(sysctl -n kern.sched.name 2>/dev/null || true)"
KRACCT="$(sysctl -n kern.racct.enable 2>/dev/null || echo 0)"
if printf '%s' "$KVER" | grep -qF "$EXPECTED_IDENT" \
   && [ "$KSCHED" = "Laminar" ] \
   && [ "$KRACCT" = "1" ] \
   && [ -e /dev/laminar-ctl ]; then
    ok_step kernel_laminar_racct_booted "ATRIUM [$EXPECTED_IDENT] + kern.sched.name=Laminar + kern.racct.enable=1 + /dev/laminar-ctl"
else
    fail_step kernel_laminar_racct_booted "ksched=$KSCHED racct=$KRACCT laminar=$(ls -l /dev/laminar-ctl 2>/dev/null || echo missing) kver=$(printf '%s' "$KVER" | tr '\n' ' ')"
fi

# Install release binaries
install -m 0755 "$W/atrium-jaild" /usr/local/bin/atrium-jaild
install -m 0755 "$W/portcullisd" /usr/local/bin/portcullisd
install -m 0755 "$W/atrium-portcullisd-bootstrap" /usr/local/bin/atrium-portcullisd-bootstrap
install -m 0755 "$W/gm-rctl-dn-probe" /usr/local/bin/gm-rctl-dn-probe
install -m 0755 "$W/gm-rctl-dn-probe" /usr/local/bin/atrium-gm-sleeper

cp "$W/etc/jaild.policy.toml" /etc/atrium/jaild.policy.toml
if ! grep -q '^\[resource_control\]' /etc/atrium/jaild.policy.toml; then
    printf '\n[resource_control]\nallow_rctl = true\nallow_reap = true\n' >> /etc/atrium/jaild.policy.toml
fi
chmod 0644 /etc/atrium/jaild.policy.toml
install -m 0644 "$W/etc/atrium.pf" /usr/local/etc/atrium/pf.conf

# Step (a): Install etc/atrium.devfs.rules -> /etc/devfs.rules, load rulesets, assert rule 34
install -o root -g wheel -m 0644 "$W/etc/atrium.devfs.rules" /etc/devfs.rules
install -o root -g wheel -m 0644 "$W/etc/atrium.devfs.rules" /usr/local/etc/atrium/devfs.rules
sh -c '. /etc/rc.subr; load_rc_config devfs; devfs_init_rulesets' >"$LOGS/devfs-init.log" 2>&1 || true

# Ensure ruleset 22 exists for child test jails as well
if [ -z "$(devfs rule -s 22 show 2>/dev/null)" ]; then
    devfs rule -s 22 add include 1 >>"$LOGS/devfs-init.log" 2>&1 || true
    for node in null zero random urandom 'pts/*' pty fd 'fd/*'; do
        devfs rule -s 22 add path "$node" unhide >>"$LOGS/devfs-init.log" 2>&1 || true
    done
fi

kldstat -q -m nullfs || kldload nullfs >>"$LOGS/kmod.log" 2>&1 || true
kldstat -q -m tmpfs || kldload tmpfs >>"$LOGS/kmod.log" 2>&1 || true
kldstat -q -m pf || kldload pf >>"$LOGS/kmod.log" 2>&1 || true
kldstat -q -m dummynet || kldload dummynet >>"$LOGS/kmod.log" 2>&1 || true
kldstat -q -m if_epair || kldload if_epair >>"$LOGS/kmod.log" 2>&1 || true
kldstat >>"$LOGS/kmod.log" 2>&1 || true
sysctl -w net.inet.ip.forwarding=1 >>"$LOGS/kmod.log" 2>&1 || true
EG_EPAIR_A="$(ifconfig epair create)"
ifconfig "$EG_EPAIR_A" description gmjboot_egress inet 192.0.2.1/30 up group atrium_egress >>"$LOGS/pf-setup.log" 2>&1 || true
pfctl -e >>"$LOGS/pf-setup.log" 2>&1 || true
pfctl -f /usr/local/etc/atrium/pf.conf >>"$LOGS/pf-setup.log" 2>&1 || true

/usr/local/bin/atrium-jaild check-policy --policy /etc/atrium/jaild.policy.toml >"$LOGS/check-policy.log" 2>&1
CP_RC=$?
devfs rule -s 34 show >"$LOGS/devfs-34.log" 2>&1
D34_RC=$?
if [ "$D34_RC" -eq 0 ] && [ "$CP_RC" -eq 0 ] \
   && grep -q 'laminar-ctl' "$LOGS/devfs-34.log" \
   && grep -q '660' "$LOGS/devfs-34.log" \
   && [ -n "$(devfs rule -s 22 show 2>/dev/null)" ]; then
    ok_step devfs_ruleset_34_active "devfs ruleset 34 (laminar-ctl 0660) + ruleset 22 + check-policy + pf/dummynet loaded"
else
    fail_step devfs_ruleset_34_active "d34_rc=$D34_RC cp_rc=$CP_RC (see logs/devfs-34.log, logs/check-policy.log)"
fi

# Step (b): Isolate /etc/atrium/services.d and run scripts/moderamen-service.sh cleanly
rm -f /etc/atrium/services.d/*.toml
mkdir -p /var/lib/atrium/jails/frescod /var/lib/atrium/jails/choragusd
sh "$W/scripts/moderamen-service.sh" \
    "$W/atrium-moderamend" "$W/atrium-stutter" \
    "$W/moderamen/etc/services.d/60-atrium-moderamend.toml" >"$LOGS/service.log" 2>&1
SVC_RC=$?
SVC_COUNT="$(find /etc/atrium/services.d -maxdepth 1 -name '*.toml' | wc -l | tr -d ' ')"
if [ "$SVC_RC" -eq 0 ] \
   && [ "$(id -u _moderamen 2>/dev/null || echo X)" = "65059" ] \
   && [ "$(id -g _moderamen 2>/dev/null || echo X)" = "65059" ] \
   && [ "$SVC_COUNT" = "1" ] \
   && [ -f /etc/atrium/services.d/60-atrium-moderamend.toml ] \
   && grep -q 'active in kernel' "$LOGS/service.log"; then
    ok_step moderamen_service_commissioned "moderamen-service.sh rc=0, _moderamen=65059:65059, isolated 60-atrium-moderamend.toml"
else
    fail_step moderamen_service_commissioned "svc_rc=$SVC_RC count=$SVC_COUNT (see logs/service.log)"
fi

# Step (c): Prepare app-registry, active seat, Curia game-mode.toml, child dirs,
# and start REAL atrium-jaild, portcullisd, child jails, and atrium-portcullisd-bootstrap.
REG="/var/run/atrium/app-registry"
SEAT="/atrium/sockets/ostiarius/active-session"
LOCK="/atrium/sockets/ostiarius/session-locked"
WM_SOCK="/var/run/atrium/moderamen-wm/moderamend-wm.sock"
ST_SOCK="/var/run/atrium/moderamen-status/moderamend-status.sock"
PORT_SOCK="/atrium/sockets/portcullis/portcullis.sock"
JAILD_SOCK="/var/run/atrium/jaild.sock"
JAILD_STATE="$W/jaild.state.toml"

# Write app-registry IN PLACE before portcullisd/bootstrap mount it into jail
cat > "$REG" <<'EOF'
50001 alice org.atrium.forum-wm session
50010 alice org.atrium.gm-u0
50012 alice org.atrium.gm-u2
EOF
chmod 0644 "$REG"
printf 'alice\n' > "$SEAT"
chmod 0644 "$SEAT"
rm -f "$LOCK" "$WM_SOCK" "$ST_SOCK" "$PORT_SOCK" "$JAILD_SOCK" "$JAILD_STATE"

cat > /var/db/atrium/alice/game-mode.toml <<'EOF'
[game_mode]
auto_activate = true
background_io_shaping = true
background_net_shaping = true
performance_hud = false
EOF
chmod 0644 /var/db/atrium/alice/game-mode.toml

pw groupshow _fabrica >/dev/null 2>&1 || pw groupadd _fabrica -g 65058
pw usershow _fabrica >/dev/null 2>&1 || pw useradd _fabrica -u 65058 -g 65058 -d /nonexistent -s /usr/sbin/nologin
chown _fabrica:_fabrica /var/db/atrium/fabrica/gm1/work

for j in app-org-atrium-forum-wm app-gm-u0 app-gm-u2; do
    mkdir -p "/var/lib/atrium/jails/$j/lib" "/var/lib/atrium/jails/$j/libexec" \
        "/var/lib/atrium/jails/$j/usr/lib" "/var/lib/atrium/jails/$j/usr/local/bin" \
        "/var/lib/atrium/jails/$j/dev"
done
rctl -r jail:app-gm-u0 >/dev/null 2>&1 || true
rctl -r jail:app-gm-u2 >/dev/null 2>&1 || true
rctl -r jail:app-org-atrium-forum-wm >/dev/null 2>&1 || true
rctl -r jail:system-fabrica-gm1 >/dev/null 2>&1 || true

/usr/local/bin/atrium-jaild serve \
    --policy /etc/atrium/jaild.policy.toml \
    --socket "$JAILD_SOCK" \
    --state "$JAILD_STATE" >"$LOGS/jaild.log" 2>&1 &
JAILD_PID=$!
i=0
while [ $i -lt 80 ] && [ ! -S "$JAILD_SOCK" ]; do
    sleep 0.1
    i=$((i + 1))
done

/usr/local/bin/portcullisd --socket "$PORT_SOCK" >"$LOGS/portcullisd.log" 2>&1 &
PORT_PID=$!
i=0
while [ $i -lt 80 ] && [ ! -S "$PORT_SOCK" ]; do
    sleep 0.1
    i=$((i + 1))
done
chmod 0666 "$PORT_SOCK" 2>/dev/null || true

rm -f "$W/jails.json" "$W/jails.ready"
/usr/local/bin/gm-rctl-dn-probe --setup-jails "$W/jails.json" "$W/jails.ready" >"$LOGS/setup-jails.log" 2>&1 &
SETUP_PID=$!
i=0
while [ $i -lt 100 ] && [ ! -f "$W/jails.ready" ]; do
    sleep 0.1
    i=$((i + 1))
done

# Start REAL atrium-portcullisd-bootstrap (NO --dry-run, NO --once!)
/usr/local/bin/atrium-portcullisd-bootstrap \
    --socket "$JAILD_SOCK" \
    --volumes-socket "" \
    --services-dir /etc/atrium/services.d \
    >"$LOGS/bootstrap.log" 2>&1 &
BOOT_PID=$!

# Wait for atrium-moderamend jail, process, and both pre-bound sockets
MOD_JID=""
PID1=""
i=0
while [ $i -lt 120 ]; do
    MOD_JID="$(jls -j atrium-moderamend jid 2>/dev/null || true)"
    if [ -n "$MOD_JID" ] && [ -S "$WM_SOCK" ] && [ -S "$ST_SOCK" ]; then
        PID1="$(pgrep -j "$MOD_JID" -n atrium-moderamend 2>/dev/null || true)"
        if [ -n "$PID1" ]; then
            break
        fi
    fi
    sleep 0.15
    i=$((i + 1))
done

JLS_NAMES="$(jls name 2>/dev/null || true)"
if [ -f "$W/jails.ready" ] \
   && printf '%s\n' "$JLS_NAMES" | grep -qx 'app-gm-u0' \
   && printf '%s\n' "$JLS_NAMES" | grep -qx 'app-gm-u2' \
   && printf '%s\n' "$JLS_NAMES" | grep -qx 'atrium-moderamend' \
   && [ -n "$MOD_JID" ] && [ -n "$PID1" ] \
   && kill -0 "$BOOT_PID" 2>/dev/null; then
    ok_step real_daemons_and_bootstrap_started "jaild + portcullisd + gm-u0/gm-u2 + bootstrap supervising atrium-moderamend (jid=$MOD_JID pid=$PID1)"
else
    fail_step real_daemons_and_bootstrap_started "jid=$MOD_JID pid=$PID1 jails=[$(printf '%s' "$JLS_NAMES" | tr '\n' ' ')] (see bootstrap.log/jaild.log)"
fi

# Step (d1): Verify jail parameters & UID/GID inside jail via jls + ps
JPARAMS="$(jls -j atrium-moderamend -n ip4 ip6 children.max devfs_ruleset 2>/dev/null | tr -s ' ' | sed 's/^ //;s/ $//' || true)"
MOD_UID_GID_JID="$(ps -o uid= -o gid= -o jid= -p "$PID1" 2>/dev/null | tr -s ' ' | sed 's/^ //;s/ $//' || true)"
if [ "$JPARAMS" = "ip4=disable ip6=disable children.max=0 devfs_ruleset=34" ] \
   && [ "$MOD_UID_GID_JID" = "65059 65059 $MOD_JID" ]; then
    ok_step jail_containment_and_ids "$JPARAMS; atrium-moderamend uid:gid:jid=$MOD_UID_GID_JID"
else
    fail_step jail_containment_and_ids "jparams='$JPARAMS' ps='$MOD_UID_GID_JID' expected_jid=$MOD_JID"
fi

# Step (d2): Verify /dev inside jail (laminar-ctl 0660 root:65059 visible; mem/kmem/pf/pci/dsp0 hidden)
# and ro_nullfs rejects writes inside the jail (EROFS).
install -m 0755 /bin/sh /usr/local/bin/.gm-jail-sh
JDEV_LIST="$(jexec atrium-moderamend /usr/local/bin/.gm-jail-sh -c 'echo /dev/*; [ -c /dev/laminar-ctl ] && echo LAMINAR_CDEV_OK' 2>&1 || true)"
LAMINAR_STAT="$(stat -f '%Lp:%u:%g' /var/lib/atrium/jails/moderamend/dev/laminar-ctl 2>/dev/null || echo missing)"
RO_BIN_ERR="$(jexec atrium-moderamend /usr/local/bin/.gm-jail-sh -c '(: > /usr/local/bin/.gm_ro_probe) 2>&1' || true)"
RO_DB_ERR="$(jexec atrium-moderamend /usr/local/bin/.gm-jail-sh -c '(: > /var/db/atrium/.gm_ro_probe) 2>&1' || true)"
RO_REG_ERR="$(jexec atrium-moderamend /usr/local/bin/.gm-jail-sh -c '(: >> /var/run/atrium/app-registry) 2>&1' || true)"
rm -f /usr/local/bin/.gm-jail-sh

DEV_BAD=""
printf '%s\n' "$JDEV_LIST" | grep -q '/dev/laminar-ctl' || DEV_BAD="$DEV_BAD no_laminar"
printf '%s\n' "$JDEV_LIST" | grep -q 'LAMINAR_CDEV_OK' || DEV_BAD="$DEV_BAD no_cdev"
[ "$LAMINAR_STAT" = "660:0:65059" ] || DEV_BAD="$DEV_BAD stat($LAMINAR_STAT)"
for hidden in /dev/mem /dev/kmem /dev/pf /dev/pci /dev/dsp0; do
    if printf '%s\n' "$JDEV_LIST" | grep -qwF "$hidden"; then
        DEV_BAD="$DEV_BAD exposed($hidden)"
    fi
done
RO_BAD=""
printf '%s\n' "$RO_BIN_ERR" | grep -qi 'Read-only file system' || RO_BAD="$RO_BAD bin($RO_BIN_ERR)"
printf '%s\n' "$RO_DB_ERR" | grep -qi 'Read-only file system' || RO_BAD="$RO_BAD db($RO_DB_ERR)"
printf '%s\n' "$RO_REG_ERR" | grep -qi 'Read-only file system' || RO_BAD="$RO_BAD reg($RO_REG_ERR)"

if [ -z "$DEV_BAD" ] && [ -z "$RO_BAD" ]; then
    ok_step jail_devfs_and_ro_nullfs "jailed /dev shows laminar-ctl ($LAMINAR_STAT) rw & hides mem/kmem/pf/pci/dsp0; ro_nullfs rejects writes (EROFS)"
else
    fail_step jail_devfs_and_ro_nullfs "dev_bad=[$DEV_BAD] ro_bad=[$RO_BAD] dev=[$JDEV_LIST]"
fi

# Step (e): Record initial pre-bound socket inodes and verify idle atrium-stutter status
WM_INO_1="$(stat -f '%i' "$WM_SOCK" 2>/dev/null || echo "")"
ST_INO_1="$(stat -f '%i' "$ST_SOCK" 2>/dev/null || echo "")"
sysctl kern.sched.power_policy=5 >/dev/null 2>&1 || true
BASE_POL="$(sysctl -n kern.sched.power_policy 2>/dev/null || echo X)"
BASE_EFF="$(sysctl -n kern.sched.effective_power_policy 2>/dev/null || echo X)"
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-idle.log" 2>&1
ST_IDLE_RC=$?
if [ -n "$WM_INO_1" ] && [ -n "$ST_INO_1" ] \
   && [ "$BASE_POL" = "5" ] && [ "$BASE_EFF" = "5" ] \
   && [ "$ST_IDLE_RC" -eq 0 ] \
   && grep -q '"reachable":true' "$LOGS/stutter-idle.log" \
   && grep -q '"active":false' "$LOGS/stutter-idle.log"; then
    ok_step prebound_sockets_and_idle_status "wm_ino=$WM_INO_1 st_ino=$ST_INO_1; stutter reachable=true active=false; policy=$BASE_POL effective=$BASE_EFF"
else
    fail_step prebound_sockets_and_idle_status "wm_ino=$WM_INO_1 st_ino=$ST_INO_1 pol=$BASE_POL eff=$BASE_EFF rc=$ST_IDLE_RC (see stutter-idle.log)"
fi

# Check baseline rctl ceiling on app-gm-u2 (gm-bg)
rctl jail:app-gm-u2 >"$LOGS/rctl-baseline-u2.log" 2>&1 || true

# Step (f): Acquire Game Mode lease as org.atrium.forum-wm (uid 50001) ->
# verify effective_power_policy elevates 5 -> 9 while power_policy stays 5,
# real transient rctl min(manifest, gamemode) clamps app-gm-u2, and
# atrium-stutter reports active=true.
rm -f "$LOGS/lease1.ready"
/usr/local/bin/gm-rctl-dn-probe --acquire-lease "$WM_SOCK" 50010 1 "$LOGS/lease1.ready" >"$LOGS/lease1.log" 2>&1 &
LEASE_PID=$!
i=0
while [ $i -lt 80 ] && [ ! -f "$LOGS/lease1.ready" ]; do
    sleep 0.1
    i=$((i + 1))
done

ACT_OK=0
ACT_POL=""
ACT_EFF=""
i=0
while [ $i -lt 50 ]; do
    ACT_POL="$(sysctl -n kern.sched.power_policy 2>/dev/null || echo X)"
    ACT_EFF="$(sysctl -n kern.sched.effective_power_policy 2>/dev/null || echo X)"
    rctl jail:app-gm-u2 >"$LOGS/rctl-active-u2.log" 2>&1 || true
    /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-active.log" 2>&1 || true
    if [ -f "$LOGS/lease1.ready" ] \
       && [ "$ACT_POL" = "5" ] && [ "$ACT_EFF" = "9" ] \
       && grep -qx 'jail:app-gm-u2:memoryuse:sigkill=134217728' "$LOGS/rctl-active-u2.log" \
       && grep -qx 'jail:app-gm-u2:readbps:throttle=26214400' "$LOGS/rctl-active-u2.log" \
       && grep -qx 'jail:app-gm-u2:writebps:throttle=5000000' "$LOGS/rctl-active-u2.log" \
       && grep -qx 'jail:app-gm-u2:readiops:throttle=200' "$LOGS/rctl-active-u2.log" \
       && grep -qx 'jail:app-gm-u2:writeiops:throttle=100' "$LOGS/rctl-active-u2.log" \
       && grep -q '"reachable":true' "$LOGS/stutter-active.log" \
       && grep -q '"active":true' "$LOGS/stutter-active.log"; then
        ACT_OK=1
        break
    fi
    sleep 0.15
    i=$((i + 1))
done

if [ "$ACT_OK" -eq 1 ]; then
    ok_step gamemode_lease_elevates_policy_and_rctl "power_policy=$ACT_POL effective_power_policy=$ACT_EFF; app-gm-u2 rctl clamped min(manifest,gamemode); stutter active=true"
else
    fail_step gamemode_lease_elevates_policy_and_rctl "pol=$ACT_POL eff=$ACT_EFF ready=$(cat "$LOGS/lease1.ready" 2>/dev/null || echo no) (see lease1.log, rctl-active-u2.log, stutter-active.log)"
fi

# Step (g1): kill -9 the jailed atrium-moderamend PID ->
# assert effective_power_policy reverts to 5 (cdevpriv dtor) & app-gm-u2 manifest rctl restores!
kill -9 "$PID1" 2>/dev/null || true
wait "$LEASE_PID" 2>/dev/null || true
LEASE_PID=""

REV_OK=0
REV_POL=""
REV_EFF=""
i=0
while [ $i -lt 50 ]; do
    REV_POL="$(sysctl -n kern.sched.power_policy 2>/dev/null || echo X)"
    REV_EFF="$(sysctl -n kern.sched.effective_power_policy 2>/dev/null || echo X)"
    rctl jail:app-gm-u2 >"$LOGS/rctl-reverted-u2.log" 2>&1 || true
    if [ "$REV_POL" = "5" ] && [ "$REV_EFF" = "5" ] \
       && grep -qx 'jail:app-gm-u2:memoryuse:sigkill=134217728' "$LOGS/rctl-reverted-u2.log" \
       && grep -qx 'jail:app-gm-u2:readbps:throttle=30000000' "$LOGS/rctl-reverted-u2.log" \
       && grep -qx 'jail:app-gm-u2:writebps:throttle=5000000' "$LOGS/rctl-reverted-u2.log" \
       && ! grep -q '^jail:app-gm-u2:readiops:' "$LOGS/rctl-reverted-u2.log" \
       && ! grep -q '^jail:app-gm-u2:writeiops:' "$LOGS/rctl-reverted-u2.log"; then
        REV_OK=1
        break
    fi
    sleep 0.15
    i=$((i + 1))
done

if [ "$REV_OK" -eq 1 ]; then
    ok_step sigkill_reverts_policy_and_rctl "SIGKILL on pid=$PID1 reverted effective_power_policy=$REV_EFF (power_policy=$REV_POL) & restored app-gm-u2 manifest rctl"
else
    fail_step sigkill_reverts_policy_and_rctl "pol=$REV_POL eff=$REV_EFF (see rctl-reverted-u2.log)"
fi

# Step (g2): Wait for atrium-portcullisd-bootstrap to auto-restart jailed
# atrium-moderamend with a NEW PID, verify BOTH socket inodes match 100%,
# and verify atrium-stutter reports reachable=true, active=false.
MOD_JID_2=""
PID2=""
RST_OK=0
WM_INO_2=""
ST_INO_2=""
i=0
while [ $i -lt 120 ]; do
    MOD_JID_2="$(jls -j atrium-moderamend jid 2>/dev/null || true)"
    if [ -n "$MOD_JID_2" ]; then
        CAND="$(pgrep -j "$MOD_JID_2" -n atrium-moderamend 2>/dev/null || true)"
        if [ -n "$CAND" ] && [ "$CAND" != "$PID1" ]; then
            /usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-restarted.log" 2>&1 || true
            if grep -q '"reachable":true' "$LOGS/stutter-restarted.log" \
               && grep -q '"active":false' "$LOGS/stutter-restarted.log"; then
                PID2="$CAND"
                WM_INO_2="$(stat -f '%i' "$WM_SOCK" 2>/dev/null || echo "")"
                ST_INO_2="$(stat -f '%i' "$ST_SOCK" 2>/dev/null || echo "")"
                RST_OK=1
                break
            fi
        fi
    fi
    sleep 0.15
    i=$((i + 1))
done

PID2_IDS="$(ps -o uid= -o gid= -o jid= -p "${PID2:-0}" 2>/dev/null | tr -s ' ' | sed 's/^ //;s/ $//' || true)"
if [ "$RST_OK" -eq 1 ] \
   && [ "$PID2" != "$PID1" ] \
   && [ "$WM_INO_2" = "$WM_INO_1" ] \
   && [ "$ST_INO_2" = "$ST_INO_1" ] \
   && [ "$PID2_IDS" = "65059 65059 $MOD_JID_2" ]; then
    ok_step bootstrap_restarts_with_identical_socket_inodes "restarted pid=$PID2 (was $PID1) jid=$MOD_JID_2 uid:gid:jid=($PID2_IDS); wm_ino=$WM_INO_2==$WM_INO_1 st_ino=$ST_INO_2==$ST_INO_1; active=false"
else
    fail_step bootstrap_restarts_with_identical_socket_inodes "rst=$RST_OK pid1=$PID1 pid2=$PID2 wm=($WM_INO_1->$WM_INO_2) st=($ST_INO_1->$ST_INO_2) ps=($PID2_IDS) (see bootstrap.log, stutter-restarted.log)"
fi

# Step (h1): Zero kernel panics / KASSERTs / Laminar WITNESS LORs in dmesg
dmesg >"$LOGS/dmesg.log" 2>&1 || true
if ! grep -qiE 'panic:|fatal trap|KASSERT|spin lock.*held too long' "$LOGS/dmesg.log" 2>/dev/null \
   && awk '/lock order reversal/{flag=1} flag{buf=buf $0 "\n"; if (/^$/){if (buf ~ /laminar|pressure/) bad=1; buf=""; flag=0}} END{if (flag && buf ~ /laminar|pressure/) bad=1; exit (bad ? 1 : 0)}' "$LOGS/dmesg.log" 2>/dev/null; then
    ok_step zero_kernel_panics_and_witness "zero kernel panics, KASSERTs, or laminar/pressure WITNESS LORs in dmesg"
else
    fail_step zero_kernel_panics_and_witness "kernel panic, KASSERT, or laminar/pressure WITNESS LOR detected in dmesg"
fi

# Step (h2): Zero daemon panics (including per-jail stdio logs under /var/log/atrium)
cp /var/log/atrium/*.log "$LOGS"/ 2>/dev/null || true
if ! grep -qi 'panic' "$LOGS"/*.log 2>/dev/null; then
    ok_step zero_daemon_panics "zero panics across jaild, portcullisd, bootstrap, probes, and atrium-stutter logs"
else
    fail_step zero_daemon_panics "panic detected in daemon/probe logs"
fi

# Step (h3): Clean guest teardown
cleanup_guest
trap - EXIT
LEFT_JAILS="$(jls name 2>/dev/null | grep -E '^(atrium-moderamend|app-gm-|app-org-atrium-forum-wm|system-fabrica-gm1)$' || true)"
if [ -z "$LEFT_JAILS" ]; then
    ok_step guest_teardown_clean "bootstrap, jails, mounts, and epair torn down cleanly"
else
    fail_step guest_teardown_clean "leftover jails: $LEFT_JAILS"
fi
'''

with tempfile.TemporaryDirectory(prefix="gm-jboot-stage-") as td:
    with tarfile.open(STAGE_TAR, "w") as tf:
        kdst = os.path.join(td, "kernel")
        shutil.copy2(KERNEL_BIN, kdst)
        subprocess.run([LLVM_STRIP, "--strip-debug", kdst], check=True)
        tf.add(kdst, arcname="kernel")
        for arcname, hostpath in KMOD_FILES:
            dst = os.path.join(td, os.path.basename(arcname))
            shutil.copy2(hostpath, dst)
            subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            tf.add(dst, arcname=arcname)
        for arcname, hostpath in STAGE_BINS:
            dst = os.path.join(td, arcname)
            shutil.copy2(hostpath, dst)
            subprocess.run([LLVM_STRIP, "--strip-debug", dst], check=True)
            tf.add(dst, arcname=arcname)
        for arcname, hostpath, mode in STAGE_FILES:
            dst = os.path.join(td, os.path.basename(arcname))
            shutil.copy2(hostpath, dst)
            os.chmod(dst, mode)
            tf.add(dst, arcname=arcname)
        drv = os.path.join(td, "run-jailed-boot.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-jailed-boot.sh")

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
boot_ok = False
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

        # Boot 1: extract stage tar, install ATRIUM kernel + enable Laminar + racct=1, nextboot, reboot
        send_cmd(proc, reader, "rm -rf /opt/gm-jboot && install -d -m 0755 /opt/gm-jboot", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-jboot; echo stage_rc=$?", "STG", 180)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")

        nb = send_cmd(
            proc, reader,
            "mkdir -p /boot/kernel.laminar && "
            "cp /opt/gm-jboot/kernel /boot/kernel.laminar/kernel && "
            "cp /opt/gm-jboot/kmods/*.ko /boot/kernel.laminar/ && "
            "chmod 555 /boot/kernel.laminar/kernel /boot/kernel.laminar/*.ko && "
            "kldxref /boot/kernel.laminar && "
            "(grep -q '^kern.sched.name=' /boot/loader.conf || printf 'kern.sched.name=\"Laminar\"\\n' >> /boot/loader.conf) && "
            "(grep -q '^kern.racct.enable=' /boot/loader.conf || printf 'kern.racct.enable=\"1\"\\n' >> /boot/loader.conf) && "
            "nextboot -k kernel.laminar && echo NEXTBOOT_OK",
            "NB", 120,
        )
        if "NEXTBOOT_OK" not in nb:
            raise RuntimeError(f"Boot 1 nextboot setup failed: {nb.strip()}")

        p_reb = reader.pos()
        proc.stdin.write(b"shutdown -r now\r")
        proc.stdin.flush()
        _, p2 = reader.wait_for(rb"login:", 300, start_pos=p_reb)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p2)
        boot_ok = True

        # Boot 2: run live production jailed-boot verification and pack evidence tar
        qident = shlex.quote(EXPECTED_IDENT)
        send_cmd(proc, reader, f"sh /opt/gm-jboot/run-jailed-boot.sh {qident}; echo JBOOT_DONE=$?", "JBOOT", 420)
        send_cmd(proc, reader, "(cd /opt/gm-jboot && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)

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
    cleanup = subprocess.run(
        ["python3", CLEANUP_PY, VM_DIR, RUN_RAW_NAME, EVIDENCE_RAW_NAME],
        capture_output=True, text=True,
    )
    if os.path.exists(STAGE_TAR):
        os.unlink(STAGE_TAR)
    fcntl.flock(lock_fd, fcntl.LOCK_UN)
    os.close(lock_fd)

cleanup_ok = (
    cleanup.returncode == 0
    and not os.path.exists(RUN_RAW)
    and not os.path.exists(EVIDENCE_RAW)
    and not os.path.exists(STAGE_TAR)
)
with open(RESULTS_FILE, "w") as rf:
    rf.write(f"stage_and_boot2\t{0 if boot_ok else 1}\tstage tar extracted, Boot 1 -> Boot 2 ATRIUM+Laminar reboot, guest checks finished\n")
    for name, rc, msg in guest_rows:
        rf.write(f"{name}\t{rc}\t{msg}\n")
    rf.write(f"poweroff\t{0 if poweroff_rc == 0 else 1}\tPSCI SYSTEM_OFF rc={poweroff_rc}\n")
    rf.write(f"cleanup\t{0 if cleanup_ok else 1}\tdisposable clone, stage tar, and evidence image deleted\n")
PY
py_rc=$?
[ "$py_rc" -eq 0 ] && [ -f "$RESULTS_FILE" ] || gate_abort "guest runner failed (rc=$py_rc)"

while IFS='	' read -r name rc msg; do
    if [ "$rc" = "0" ]; then
        ok "$name: $msg"
    else
        bad "$name (rc=$rc): $msg"
    fi
done < "$RESULTS_FILE"

gate_end
