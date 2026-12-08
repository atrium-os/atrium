#!/bin/sh
# game-mode-jailed-boot-amd64-vm-check.sh: Wave 13 Track 2 live x86-64 dual-jail
# production-boot VM gate under FreeBSD 16.0-CURRENT ATRIUM-NODEBUG + Laminar
# kernel (`vaahana x86-sys`), supervising BOTH atrium-moderamend (uid 65059,
# ruleset 34) and atrium-memfed (uid 50091, ruleset 20) via real atrium-jaild +
# portcullisd + atrium-portcullisd-bootstrap (no --dry-run)
# (docs/spec/game-mode.md §§2, 11, 12.1, 13).
#
# Usage:
#   sh scripts/game-mode-jailed-boot-amd64-vm-check.sh [--skip-build]
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

SKIP_BUILD=0
while [ "$#" -gt 0 ]; do
    case "$1" in
        --skip-build) SKIP_BUILD=1 ;;
        -h|--help)
            sed -n '2,11p' "$0"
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-jailed-boot-amd64-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="x86_64-unknown-freebsd"
OBJ_DIR="${OBJ_DIR:-$HOME/atrium-vm/laminar-p2-amd64-obj}"
KERNEL_BIN="${KERNEL_BIN:-$OBJ_DIR$ROOT/freebsd-src/usr/src/amd64.amd64/sys/ATRIUM-NODEBUG/kernel}"
VERS_C="${VERS_C:-$OBJ_DIR$ROOT/freebsd-src/usr/src/amd64.amd64/sys/ATRIUM-NODEBUG/vers.c}"
MOD_ROOT="${MOD_ROOT:-$OBJ_DIR$ROOT/freebsd-src/usr/src/amd64.amd64/sys/ATRIUM-NODEBUG/modules$ROOT/freebsd-src/usr/src/sys/modules}"
KMOD_NULLFS="$MOD_ROOT/nullfs/nullfs.ko"
KMOD_TMPFS="$MOD_ROOT/tmpfs/tmpfs.ko"
KMOD_PF="$MOD_ROOT/pf/pf.ko"
KMOD_PFLOG="$MOD_ROOT/pflog/pflog.ko"
KMOD_DUMMYNET="$MOD_ROOT/dummynet/dummynet.ko"
KMOD_EPAIR="$MOD_ROOT/if_epair/if_epair.ko"

gate_begin game-mode-jailed-boot-amd64-vm-check 16

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --bin moderamend) \
        || gate_abort "cross-build failed for moderamend ($TARGET)"
    (cd "$ROOT/memfed" && cargo build --offline --release --target "$TARGET" --bin memfed) \
        || gate_abort "cross-build failed for memfed ($TARGET)"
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
MEMFED_BIN="$ROOT/memfed/target/$TARGET/release/memfed"
STUTTER_BIN="$ROOT/atrium-inspect/target/$TARGET/release/atrium-stutter"
JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
PROBE_BIN="$ROOT/portcullis/target/$TARGET/release/examples/gm_rctl_dn_probe"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
BOOTSTRAP_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-portcullisd-bootstrap"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI_X86" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$KERNEL_BIN" "$KMOD_NULLFS" "$KMOD_TMPFS" "$KMOD_PF" "$KMOD_PFLOG" \
    "$KMOD_DUMMYNET" "$KMOD_EPAIR" \
    "$MODERAMEND_BIN" "$MEMFED_BIN" "$STUTTER_BIN" "$JAILD_BIN" \
    "$PROBE_BIN" "$PORTCULLISD_BIN" "$BOOTSTRAP_BIN" \
    "$ROOT/scripts/moderamen-service.sh" \
    "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml" \
    "$ROOT/memfed/etc/services.d/51-atrium-memfed.toml" \
    "$ROOT/etc/jaild.policy.toml" "$ROOT/etc/atrium.devfs.rules" "$ROOT/etc/atrium.pf"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done

EXPECTED_IDENT="ATRIUM-NODEBUG"
if [ -f "$VERS_C" ]; then
    BUILD_TS=$(sed -n 's/^#define VERSTR "\([^\\"]*\)\\n.*/\1/p' "$VERS_C" | head -n 1)
    [ -n "$BUILD_TS" ] && EXPECTED_IDENT="$BUILD_TS"
fi
ok "prerequisites (vaahana x86-sys, amd64 base.raw, ATRIUM-NODEBUG [$EXPECTED_IDENT], 6 kmods, 7 release bins)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI_X86" "$BASE_RAW" "$VAAHANA_LOCK" \
    "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" "$CLEANUP_PY" "$KERNEL_BIN" \
    "$EXPECTED_IDENT" "$MODERAMEND_BIN" "$MEMFED_BIN" "$STUTTER_BIN" "$JAILD_BIN" \
    "$PROBE_BIN" "$PORTCULLISD_BIN" "$BOOTSTRAP_BIN" \
    "$KMOD_NULLFS" "$KMOD_TMPFS" "$KMOD_PF" "$KMOD_PFLOG" \
    "$KMOD_DUMMYNET" "$KMOD_EPAIR" <<'PY'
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
    LLVM_STRIP, RESULTS_FILE, CLEANUP_PY, KERNEL_BIN, EXPECTED_IDENT,
    MODERAMEND_BIN, MEMFED_BIN, STUTTER_BIN, JAILD_BIN,
    PROBE_BIN, PORTCULLISD_BIN, BOOTSTRAP_BIN,
    KMOD_NULLFS, KMOD_TMPFS, KMOD_PF, KMOD_PFLOG, KMOD_DUMMYNET, KMOD_EPAIR,
) = sys.argv[1:25]

VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW_NAME = f"gm-jboot-amd64-run-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-jboot-amd64-out-{PID}.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
STAGE_TAR = os.path.join(VM_DIR, f"gm-jboot-amd64-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)

KMOD_FILES = [
    ("kmods/nullfs.ko", KMOD_NULLFS),
    ("kmods/tmpfs.ko", KMOD_TMPFS),
    ("kmods/pf.ko", KMOD_PF),
    ("kmods/pflog.ko", KMOD_PFLOG),
    ("kmods/dummynet.ko", KMOD_DUMMYNET),
    ("kmods/if_epair.ko", KMOD_EPAIR),
]

STAGE_BINS = [
    ("atrium-moderamend", MODERAMEND_BIN),
    ("atrium-memfed", MEMFED_BIN),
    ("atrium-stutter", STUTTER_BIN),
    ("atrium-jaild", JAILD_BIN),
    ("gm-rctl-dn-probe", PROBE_BIN),
    ("portcullisd", PORTCULLISD_BIN),
    ("atrium-portcullisd-bootstrap", BOOTSTRAP_BIN),
]

STAGE_FILES = [
    ("scripts/moderamen-service.sh", os.path.join(ROOT, "scripts/moderamen-service.sh"), 0o755),
    ("moderamen/etc/services.d/60-atrium-moderamend.toml", os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml"), 0o644),
    ("memfed/etc/services.d/51-atrium-memfed.toml", os.path.join(ROOT, "memfed/etc/services.d/51-atrium-memfed.toml"), 0o644),
    ("etc/jaild.policy.toml", os.path.join(ROOT, "etc/jaild.policy.toml"), 0o644),
    ("etc/atrium.devfs.rules", os.path.join(ROOT, "etc/atrium.devfs.rules"), 0o644),
    ("etc/atrium.pf", os.path.join(ROOT, "etc/atrium.pf"), 0o644),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-jboot-amd64
LOGS=$W/logs

mkdir -p "$LOGS" /usr/local/bin /usr/local/lib /usr/local/etc/atrium \
    /var/log/atrium /etc/atrium/services.d /var/run/atrium /var/db/atrium/alice \
    /var/db/atrium/fabrica/gm1/root/lib /var/db/atrium/fabrica/gm1/root/libexec \
    /var/db/atrium/fabrica/gm1/root/usr/lib /var/db/atrium/fabrica/gm1/root/usr/bin \
    /var/db/atrium/fabrica/gm1/root/bin /var/db/atrium/fabrica/gm1/root/build/work \
    /var/db/atrium/fabrica/gm1/root/dev /var/db/atrium/fabrica/gm1/work \
    /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status \
    /var/run/atrium/memfed /var/run/atrium/fresco-gamemode \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis \
    /atrium/sockets/audio-gamemode /atrium/sockets/notify
chmod 0755 "$W" /var/run/atrium /var/db/atrium /var/db/atrium/alice /atrium \
    /atrium/sockets /atrium/sockets/portcullis /atrium/sockets/ostiarius \
    /var/log/atrium /etc/atrium /etc/atrium/services.d
chmod 1777 "$LOGS"
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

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
    for leftover in atrium-moderamend atrium-memfed app-org-atrium-forum-wm app-gm-u0 app-gm-u2 system-fabrica-gm1; do
        if jls -j "$leftover" jid >/dev/null 2>&1; then
            jail -r "$leftover" 2>/dev/null || true
        fi
    done
    for m in $(mount -p | awk '$2 ~ /^\/var\/lib\/atrium\/jails\/(moderamend|memfed)\// {print $2}' | sort -r); do
        umount -f "$m" 2>/dev/null || true
    done
    [ -n "$EG_EPAIR_A" ] && ifconfig "$EG_EPAIR_A" destroy >/dev/null 2>&1 || true
    rm -f /usr/local/bin/.gm-jail-sh
}
trap cleanup_guest EXIT

# Install cross-built binaries + policy
install -m 0755 "$W/atrium-memfed" /usr/local/bin/atrium-memfed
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

# Step 1: Load devfs rulesets 20, 22, 34, kmods, PF/dummynet, and commission BOTH services
install -o root -g wheel -m 0644 "$W/etc/atrium.devfs.rules" /etc/devfs.rules
install -o root -g wheel -m 0644 "$W/etc/atrium.devfs.rules" /usr/local/etc/atrium/devfs.rules
sh -c '. /etc/rc.subr; load_rc_config devfs; devfs_init_rulesets' >"$LOGS/devfs-init.log" 2>&1 || true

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
ifconfig "$EG_EPAIR_A" description gmjboot_amd64_egress inet 192.0.2.1/30 up group atrium_egress >>"$LOGS/pf-setup.log" 2>&1 || true
pfctl -e >>"$LOGS/pf-setup.log" 2>&1 || true
pfctl -f /usr/local/etc/atrium/pf.conf >>"$LOGS/pf-setup.log" 2>&1 || true

rm -f /etc/atrium/services.d/*.toml
mkdir -p /var/lib/atrium/jails/frescod /var/lib/atrium/jails/choragusd
sh "$W/scripts/moderamen-service.sh" \
    "$W/atrium-moderamend" "$W/atrium-stutter" \
    "$W/moderamen/etc/services.d/60-atrium-moderamend.toml" >"$LOGS/service-moderamen.log" 2>&1
SVC_MOD_RC=$?

pw groupshow _memfed >/dev/null 2>&1 || pw groupadd _memfed -g 50091
pw usershow _memfed >/dev/null 2>&1 || pw useradd _memfed -u 50091 -g 50091 -d /nonexistent -s /usr/sbin/nologin
install -d -o _memfed -g _memfed -m 0755 /var/run/atrium/memfed
install -m 0644 "$W/memfed/etc/services.d/51-atrium-memfed.toml" /etc/atrium/services.d/51-atrium-memfed.toml
for mp in dev libexec lib usr/lib usr/local/lib usr/local/bin atrium/sockets var/run/atrium/memfed; do
    install -d -m 0755 "/var/lib/atrium/jails/memfed/$mp"
done

/usr/local/bin/atrium-jaild check-policy --policy /etc/atrium/jaild.policy.toml >"$LOGS/check-policy.log" 2>&1
CP_RC=$?
devfs rule -s 20 show >"$LOGS/devfs-20.log" 2>&1
D20_RC=$?
devfs rule -s 34 show >"$LOGS/devfs-34.log" 2>&1
D34_RC=$?
SVC_COUNT="$(find /etc/atrium/services.d -maxdepth 1 -name '*.toml' | wc -l | tr -d ' ')"

if [ "$SVC_MOD_RC" -eq 0 ] && [ "$CP_RC" -eq 0 ] && [ "$D20_RC" -eq 0 ] && [ "$D34_RC" -eq 0 ] \
   && [ "$(id -u _moderamen 2>/dev/null || echo X)" = "65059" ] \
   && [ "$(id -u _memfed 2>/dev/null || echo X)" = "50091" ] \
   && [ "$SVC_COUNT" = "2" ] \
   && grep -q 'pressure' "$LOGS/devfs-20.log" \
   && grep -q 'laminar-ctl' "$LOGS/devfs-34.log"; then
    ok_step devfs_and_services_commissioned "devfs 20 (/dev/pressure) + 34 (laminar-ctl 0660) + _moderamen(65059) + _memfed(50091) commissioned"
else
    fail_step devfs_and_services_commissioned "mod_rc=$SVC_MOD_RC cp=$CP_RC d20=$D20_RC d34=$D34_RC svc=$SVC_COUNT"
fi

# Step 2: Start REAL atrium-jaild (no --dry-run), REAL portcullisd, child jails,
# and REAL atrium-portcullisd-bootstrap supervising BOTH 51-atrium-memfed.toml & 60-atrium-moderamend.toml
REG="/var/run/atrium/app-registry"
SEAT="/atrium/sockets/ostiarius/active-session"
LOCK="/atrium/sockets/ostiarius/session-locked"
WM_SOCK="/var/run/atrium/moderamen-wm/moderamend-wm.sock"
ST_SOCK="/var/run/atrium/moderamen-status/moderamend-status.sock"
MEM_SOCK="/var/run/atrium/memfed/memfed-ctl.sock"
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
rm -f "$LOCK" "$WM_SOCK" "$ST_SOCK" "$MEM_SOCK" "$PORT_SOCK" /atrium/sockets/portcullis.sock "$JAILD_SOCK" "$JAILD_STATE"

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
    rctl -r "jail:$j" >/dev/null 2>&1 || true
done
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

# Run portcullisd on default SERVICE_SOCKET_PATH so it ALSO creates
# /atrium/sockets/portcullis.sock symlink needed inside memfed's jail.
/usr/local/bin/portcullisd >"$LOGS/portcullisd.log" 2>&1 &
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

rm -f /var/log/atrium/atrium-memfed.log /var/log/atrium/atrium-moderamend.log
/usr/local/bin/atrium-portcullisd-bootstrap \
    --socket "$JAILD_SOCK" \
    --volumes-socket "" \
    --services-dir /etc/atrium/services.d \
    >"$LOGS/bootstrap.log" 2>&1 &
BOOT_PID=$!

MOD_JID=""
MEM_JID=""
PID1=""
MEM_PID=""
i=0
while [ $i -lt 120 ]; do
    MOD_JID="$(jls -j atrium-moderamend jid 2>/dev/null || true)"
    MEM_JID="$(jls -j atrium-memfed jid 2>/dev/null || true)"
    if [ -n "$MOD_JID" ] && [ -n "$MEM_JID" ] && [ -S "$WM_SOCK" ] && [ -S "$ST_SOCK" ] && [ -S "$MEM_SOCK" ]; then
        PID1="$(pgrep -j "$MOD_JID" -n atrium-moderamend 2>/dev/null || true)"
        MEM_PID="$(pgrep -j "$MEM_JID" -n atrium-memfed 2>/dev/null || true)"
        if [ -n "$PID1" ] && [ -n "$MEM_PID" ]; then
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
   && printf '%s\n' "$JLS_NAMES" | grep -qx 'atrium-memfed' \
   && [ -n "$MOD_JID" ] && [ -n "$MEM_JID" ] && [ -n "$PID1" ] && [ -n "$MEM_PID" ] \
   && kill -0 "$BOOT_PID" 2>/dev/null; then
    ok_step dual_jails_bootstrap_started "amd64 dual jails live: atrium-moderamend (jid=$MOD_JID pid=$PID1) + atrium-memfed (jid=$MEM_JID pid=$MEM_PID) + app-gm-u0/u2"
else
    fail_step dual_jails_bootstrap_started "mod=($MOD_JID:$PID1) mem=($MEM_JID:$MEM_PID) jls=[$(printf '%s' "$JLS_NAMES" | tr '\n' ' ')]"
fi

# Step 3: Verify dual jail containment & UIDs/GIDs
MOD_JPARAMS="$(jls -j atrium-moderamend -n ip4 ip6 children.max devfs_ruleset 2>/dev/null | tr -s ' ' | sed 's/^ //;s/ $//' || true)"
MEM_JPARAMS="$(jls -j atrium-memfed -n ip4 ip6 children.max devfs_ruleset 2>/dev/null | tr -s ' ' | sed 's/^ //;s/ $//' || true)"
MOD_IDS="$(ps -o uid= -o gid= -o jid= -p "${PID1:-0}" 2>/dev/null | tr -s ' ' | sed 's/^ //;s/ $//' || true)"
MEM_IDS="$(ps -o uid= -o gid= -o jid= -p "${MEM_PID:-0}" 2>/dev/null | tr -s ' ' | sed 's/^ //;s/ $//' || true)"

if [ "$MOD_JPARAMS" = "ip4=disable ip6=disable children.max=0 devfs_ruleset=34" ] \
   && [ "$MEM_JPARAMS" = "ip4=disable ip6=disable children.max=0 devfs_ruleset=20" ] \
   && [ "$MOD_IDS" = "65059 65059 $MOD_JID" ] \
   && [ "$MEM_IDS" = "50091 50091 $MEM_JID" ]; then
    ok_step dual_jail_containment_and_ids "moderamend ($MOD_JPARAMS, $MOD_IDS) + memfed ($MEM_JPARAMS, $MEM_IDS)"
else
    fail_step dual_jail_containment_and_ids "mod=($MOD_JPARAMS | $MOD_IDS vs $MOD_JID) mem=($MEM_JPARAMS | $MEM_IDS vs $MEM_JID)"
fi

# Step 4: Verify jailed /dev (laminar-ctl 660:0:65059, hidden sensitive nodes) & ro_nullfs EROFS inside jail
install -m 0755 /bin/sh /usr/local/bin/.gm-jail-sh
JDEV_MOD="$(jexec atrium-moderamend /usr/local/bin/.gm-jail-sh -c 'echo /dev/*; [ -c /dev/laminar-ctl ] && echo LAMINAR_CDEV_OK' 2>&1 || true)"
JDEV_MEM="$(jexec atrium-memfed /usr/local/bin/.gm-jail-sh -c 'echo /dev/*; [ -c /dev/pressure ] && echo PRESSURE_CDEV_OK' 2>&1 || true)"
LAMINAR_STAT="$(stat -f '%Lp:%u:%g' /var/lib/atrium/jails/moderamend/dev/laminar-ctl 2>/dev/null || echo missing)"
RO_BIN_ERR="$(jexec atrium-moderamend /usr/local/bin/.gm-jail-sh -c '(: > /usr/local/bin/.gm_ro_probe) 2>&1' || true)"
RO_DB_ERR="$(jexec atrium-moderamend /usr/local/bin/.gm-jail-sh -c '(: > /var/db/atrium/.gm_ro_probe) 2>&1' || true)"
RO_REG_ERR="$(jexec atrium-moderamend /usr/local/bin/.gm-jail-sh -c '(: >> /var/run/atrium/app-registry) 2>&1' || true)"
rm -f /usr/local/bin/.gm-jail-sh

DEV_BAD=""
printf '%s\n' "$JDEV_MOD" | grep -q '/dev/laminar-ctl' || DEV_BAD="$DEV_BAD mod_no_laminar"
printf '%s\n' "$JDEV_MOD" | grep -q 'LAMINAR_CDEV_OK' || DEV_BAD="$DEV_BAD mod_no_cdev"
[ "$LAMINAR_STAT" = "660:0:65059" ] || DEV_BAD="$DEV_BAD stat($LAMINAR_STAT)"
printf '%s\n' "$JDEV_MEM" | grep -q '/dev/pressure' || DEV_BAD="$DEV_BAD mem_no_pressure"
printf '%s\n' "$JDEV_MEM" | grep -q 'PRESSURE_CDEV_OK' || DEV_BAD="$DEV_BAD mem_no_cdev"
for hidden in /dev/mem /dev/kmem /dev/pf /dev/pci /dev/dsp0; do
    if printf '%s\n' "$JDEV_MOD" | grep -qwF "$hidden"; then
        DEV_BAD="$DEV_BAD mod_exposed($hidden)"
    fi
    if printf '%s\n' "$JDEV_MEM" | grep -qwF "$hidden"; then
        DEV_BAD="$DEV_BAD mem_exposed($hidden)"
    fi
done
RO_BAD=""
printf '%s\n' "$RO_BIN_ERR" | grep -qi 'Read-only file system' || RO_BAD="$RO_BAD bin($RO_BIN_ERR)"
printf '%s\n' "$RO_DB_ERR" | grep -qi 'Read-only file system' || RO_BAD="$RO_BAD db($RO_DB_ERR)"
printf '%s\n' "$RO_REG_ERR" | grep -qi 'Read-only file system' || RO_BAD="$RO_BAD reg($RO_REG_ERR)"

if [ -z "$DEV_BAD" ] && [ -z "$RO_BAD" ]; then
    ok_step jail_devfs_and_ro_nullfs "moderamend /dev laminar-ctl ($LAMINAR_STAT) + memfed /dev pressure; mem/kmem/pf/pci/dsp0 hidden; ro_nullfs EROFS"
else
    fail_step jail_devfs_and_ro_nullfs "dev_bad=[$DEV_BAD] ro_bad=[$RO_BAD]"
fi

# Step 5: Record pre-bound socket inodes, confirm memfed (Inherited), and verify idle status
WM_INO_1="$(stat -f '%i' "$WM_SOCK" 2>/dev/null || echo "")"
ST_INO_1="$(stat -f '%i' "$ST_SOCK" 2>/dev/null || echo "")"
MEM_INO_1="$(stat -f '%i' "$MEM_SOCK" 2>/dev/null || echo "")"
sysctl kern.sched.power_policy=5 >/dev/null 2>&1 || true
BASE_POL="$(sysctl -n kern.sched.power_policy 2>/dev/null || echo X)"
BASE_EFF="$(sysctl -n kern.sched.effective_power_policy 2>/dev/null || echo X)"
/usr/local/bin/atrium-stutter --status-sock "$ST_SOCK" --json >"$LOGS/stutter-idle.log" 2>&1
ST_IDLE_RC=$?

# Wait briefly for atrium-memfed.log line showing (Inherited)
i=0
while [ $i -lt 30 ] && ! grep -q '(Inherited)' /var/log/atrium/atrium-memfed.log 2>/dev/null; do
    sleep 0.1
    i=$((i + 1))
done

if [ -n "$WM_INO_1" ] && [ -n "$ST_INO_1" ] && [ -n "$MEM_INO_1" ] \
   && grep -q '(Inherited)' /var/log/atrium/atrium-memfed.log 2>/dev/null \
   && [ "$BASE_POL" = "5" ] && [ "$BASE_EFF" = "5" ] \
   && [ "$ST_IDLE_RC" -eq 0 ] \
   && grep -q '"reachable":true' "$LOGS/stutter-idle.log" \
   && grep -q '"active":false' "$LOGS/stutter-idle.log"; then
    ok_step prebound_sockets_inherited_and_idle "wm_ino=$WM_INO_1 st_ino=$ST_INO_1 mem_ino=$MEM_INO_1; memfed (Inherited); stutter active=false; policy=$BASE_POL effective=$BASE_EFF"
else
    fail_step prebound_sockets_inherited_and_idle "wm=$WM_INO_1 st=$ST_INO_1 mem=$MEM_INO_1 pol=$BASE_POL eff=$BASE_EFF inh=$(grep -c '(Inherited)' /var/log/atrium/atrium-memfed.log 2>/dev/null || echo 0)"
fi

# Step 6: Acquire live Game Mode lease -> verify effective_power_policy (5->9 while power_policy==5),
# min(manifest, gamemode) rctl on app-gm-u2, cross-jail memfed tier weights (w=10 / w=0.25), and stutter active=true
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
while [ $i -lt 60 ]; do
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
       && grep -E 'app-gm-u0[[:space:]]+w=10([[:space:]]|$)' /var/log/atrium/atrium-memfed.log 2>/dev/null \
       && grep -E 'app-gm-u2[[:space:]]+w=0\.25([[:space:]]|$)' /var/log/atrium/atrium-memfed.log 2>/dev/null \
       && grep -q '"reachable":true' "$LOGS/stutter-active.log" \
       && grep -q '"active":true' "$LOGS/stutter-active.log"; then
        ACT_OK=1
        break
    fi
    sleep 0.15
    i=$((i + 1))
done

if [ "$ACT_OK" -eq 1 ]; then
    ok_step gamemode_lease_policy_rctl_and_cross_jail_memfed "power_policy=$ACT_POL effective=$ACT_EFF; app-gm-u2 rctl clamped min(manifest,gamemode); cross-jail memfed w=10/0.25; stutter active=true"
else
    fail_step gamemode_lease_policy_rctl_and_cross_jail_memfed "pol=$ACT_POL eff=$ACT_EFF ready=$(cat "$LOGS/lease1.ready" 2>/dev/null || echo no) mem_u0=$(grep -c 'app-gm-u0' /var/log/atrium/atrium-memfed.log 2>/dev/null || echo 0)"
fi

# Step 7: kill -9 jailed atrium-moderamend PID -> verify effective_power_policy reverts to 5 & app-gm-u2 manifest rctl restores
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
    fail_step sigkill_reverts_policy_and_rctl "pol=$REV_POL eff=$REV_EFF (see logs/rctl-reverted-u2.log)"
fi

# Step 8: Wait for bootstrap auto-restart with NEW PID, identical socket inodes, and stutter active=false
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
    fail_step bootstrap_restarts_with_identical_socket_inodes "rst=$RST_OK pid1=$PID1 pid2=$PID2 wm=($WM_INO_1->$WM_INO_2) st=($ST_INO_1->$ST_INO_2) ps=($PID2_IDS)"
fi

# Step 9: Zero kernel panics/LORs & zero daemon panics & clean teardown
dmesg >"$LOGS/dmesg.log" 2>&1 || true
if ! grep -qiE 'panic:|fatal trap|KASSERT|spin lock.*held too long' "$LOGS/dmesg.log" 2>/dev/null \
   && awk '/lock order reversal/{flag=1} flag{buf=buf $0 "\n"; if (/^$/){if (buf ~ /laminar|pressure/) bad=1; buf=""; flag=0}} END{if (flag && buf ~ /laminar|pressure/) bad=1; exit (bad ? 1 : 0)}' "$LOGS/dmesg.log" 2>/dev/null; then
    ok_step zero_kernel_panics_and_witness "zero kernel panics, KASSERTs, or laminar/pressure LORs in amd64 dmesg"
else
    fail_step zero_kernel_panics_and_witness "kernel panic, KASSERT, or LOR detected in amd64 dmesg"
fi

cp /var/log/atrium/*.log "$LOGS"/ 2>/dev/null || true
if ! grep -qi 'panic' "$LOGS"/*.log 2>/dev/null; then
    ok_step zero_daemon_panics "zero panics across jaild, portcullisd, bootstrap, moderamend, memfed, and probes"
else
    fail_step zero_daemon_panics "panic detected in daemon logs"
fi

cleanup_guest
trap - EXIT
LEFT_JAILS="$(jls name 2>/dev/null | grep -E '^(atrium-moderamend|atrium-memfed|app-gm-|app-org-atrium-forum-wm|system-fabrica-gm1)$' || true)"
if [ -z "$LEFT_JAILS" ]; then
    ok_step guest_teardown_clean "bootstrap, dual jails, child jails, mounts, and epair torn down cleanly"
else
    fail_step guest_teardown_clean "leftover jails: $LEFT_JAILS"
fi
'''

with tempfile.TemporaryDirectory(prefix="gm-jboot-amd64-stage-") as td:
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
        drv = os.path.join(td, "run-jailed-boot-amd64.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-jailed-boot-amd64.sh")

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
    for i in range(0, len(full), 16):
        proc.stdin.write(full[i:i+16])
        proc.stdin.flush()
        time.sleep(0.01)
    out, _ = reader.wait_for(rb"\n__" + marker.encode() + rb"__\r?\n", timeout_s, start_pos=p0)
    return out.decode(errors="replace")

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
        "--mem", "4G",
        "--serial", "stdio",
        "--net", "--net-restrict",
        "--disk", RUN_RAW,
        "--disk", f"{STAGE_TAR},ro",
        "--disk", EVIDENCE_RAW,
    ]

    # Boot 1: extract stage tar, install ATRIUM-NODEBUG kernel + matching kmods + Laminar + racct=1
    with open(os.path.join(EVIDENCE_DIR, "serial-boot1.log"), "wb") as logf1:
        proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf1)
        _, p1 = reader.wait_for(rb"login:", 360)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 90, start_pos=p1)

        send_cmd(proc, reader, "rm -rf /opt/gm-jboot-amd64 && install -d -m 0755 /opt/gm-jboot-amd64", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-jboot-amd64; echo stage_rc=$?", "STG", 180)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")

        nb = send_cmd(
            proc, reader,
            "mkdir -p /boot/kernel.laminar && "
            "cp /opt/gm-jboot-amd64/kernel /boot/kernel.laminar/kernel && "
            "cp /opt/gm-jboot-amd64/kmods/*.ko /boot/kernel.laminar/ && "
            "chmod 555 /boot/kernel.laminar/kernel /boot/kernel.laminar/*.ko && "
            "kldxref /boot/kernel.laminar && "
            "touch /boot/loader.conf && "
            "sed -i '' '/^kern\\.sched\\.name=/d' /boot/loader.conf && "
            "sed -i '' '/^kern\\.racct\\.enable=/d' /boot/loader.conf && "
            "printf 'kern.sched.name=\"Laminar\"\\nkern.racct.enable=\"1\"\\n' >> /boot/loader.conf && "
            "nextboot -k kernel.laminar && echo NEXTBOOT_OK",
            "NB", 120,
        )
        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_boot1 = proc.wait(timeout=180)
        proc = None

    if "NEXTBOOT_OK" not in nb or poweroff_boot1 != 0:
        clean_nb = " ".join(nb.split())
        guest_rows.append(("amd64_boot1_kernel_stage", 1, f"boot1 prep failed (rc={poweroff_boot1}): {clean_nb}"))
    else:
        guest_rows.append(("amd64_boot1_kernel_stage", 0, f"staged ATRIUM-NODEBUG + 6 kmods + Laminar + racct=1 + ACPI S5 rc=0"))
        # Boot 2: run under booted ATRIUM-NODEBUG amd64 kernel with Laminar + racct=1 + /dev/pressure
        with open(os.path.join(EVIDENCE_DIR, "serial-boot2.log"), "wb") as logf2:
            proc = subprocess.Popen(vmm_cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
            reader = SerialReader(proc, logf2)
            _, p2 = reader.wait_for(rb"login:", 360)
            proc.stdin.write(b"root\r")
            proc.stdin.flush()
            reader.wait_for(rb"root@.*#", 90, start_pos=p2)

            kver = send_cmd(
                proc, reader,
                "uname -m; uname -i; sysctl -n kern.version kern.sched.name kern.racct.enable; "
                "ls -l /dev/laminar-ctl /dev/pressure 2>&1 || true",
                "KV", 60,
            )
            if "amd64" in kver and "ATRIUM-NODEBUG" in kver and EXPECTED_IDENT in kver \
               and "Laminar" in kver and re.search(r"(?m)^1\r?$", kver) \
               and "/dev/laminar-ctl" in kver and "/dev/pressure" in kver \
               and "No such file" not in kver:
                guest_rows.append(("amd64_laminar_racct_pressure_booted", 0, f"booted amd64 ATRIUM-NODEBUG+Laminar+racct=1+laminar-ctl+pressure ({EXPECTED_IDENT})"))
                send_cmd(proc, reader, "sh /opt/gm-jboot-amd64/run-jailed-boot-amd64.sh; echo JBOOT_AMD64_DONE=$?", "JBOOT", 480)
                send_cmd(proc, reader, "(cd /opt/gm-jboot-amd64 && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)
            else:
                clean_kv = " ".join(kver.split())
                guest_rows.append(("amd64_laminar_racct_pressure_booted", 1, f"unexpected amd64 kernel/devs: {clean_kv}"))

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
    for name, rc, msg in guest_rows:
        rf.write(f"{name}\t{rc}\t{msg}\n")
    rf.write(f"acpi_s5_poweroff\t{0 if poweroff_boot2 == 0 else 1}\tACPI S5 clean poweroff rc={poweroff_boot2}\n")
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
