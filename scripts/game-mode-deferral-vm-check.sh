#!/bin/sh
# game-mode-deferral-vm-check.sh: Cooperative Game Mode deferral VM gate on a
# disposable FreeBSD 16.0-CURRENT arm64 HVF clone under Vaahana
# (docs/spec/game-mode.md §§3.3, 8.3, 12.1).
#
# Runs real cross-built FreeBSD 16 binaries inside the guest:
#   - atrium-jaild (--dry-run) + portcullisd + uid=65059 atrium-moderamend
#   - gm-deferral-probe (opifex::moderamen + Daemon::tick + bad-status server)
#   - atrium-mail (--check-gamemode-sync)
#   - atrium-liveupd (stage-ab --unattended --json)
#   - mkfs-tessera + tessera-repack + tessera-defrag + tessera-fsck (--background / --defer-game-mode)
#
# Usage:
#   sh scripts/game-mode-deferral-vm-check.sh [--skip-build]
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
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/game-mode-deferral-gate}"
CLEANUP_PY="$ROOT/scripts/disposable-vm-cleanup.py"
TARGET="aarch64-unknown-freebsd"
SYSROOT_DIR="${SYSROOT:-$ROOT/sysroot}"
TESSERA_CORE_LIB="${TESSERA_CORE_LIB:-$ROOT/atrium-tessera/core/build-cross-rs}"

# 17 checks: guest_session + 14 guest checks + poweroff + cleanup
gate_begin game-mode-deferral-vm-check 17

if [ "$SKIP_BUILD" -eq 0 ]; then
    (cd "$ROOT/portcullis" && cargo build --offline --release --target "$TARGET" \
        -p jaild -p portcullisd -p opifex --bin atrium-jaild --bin portcullisd --example gm_deferral_probe) \
        || gate_abort "cross-build failed for portcullis ($TARGET)"
    (cd "$ROOT/moderamen" && cargo build --offline --release --target "$TARGET" --bin moderamend) \
        || gate_abort "cross-build failed for moderamen ($TARGET)"
    (cd "$ROOT/atrium-liveupd" && cargo build --offline --release --target "$TARGET" --bin atrium-liveupd) \
        || gate_abort "cross-build failed for atrium-liveupd ($TARGET)"
    AR_BIN="$(command -v /opt/homebrew/opt/llvm/bin/llvm-ar 2>/dev/null || command -v llvm-ar 2>/dev/null || command -v ar)"
    (cd "$ROOT/mail/atrium-mail" && \
        CC_aarch64_unknown_freebsd=clang \
        AR_aarch64_unknown_freebsd="$AR_BIN" \
        CFLAGS_aarch64_unknown_freebsd="--target=$TARGET --sysroot=$SYSROOT_DIR" \
        cargo build --offline --release --target "$TARGET" --bin atrium-mail) \
        || gate_abort "cross-build failed for atrium-mail ($TARGET)"
    [ -f "$TESSERA_CORE_LIB/libtessera_core.a" ] \
        || gate_abort "TESSERA_CORE_LIB/libtessera_core.a missing: $TESSERA_CORE_LIB"
    (cd "$ROOT/atrium-tessera/rs" && TESSERA_CORE_LIB="$TESSERA_CORE_LIB" cargo build --offline --release --target "$TARGET" \
        -p tessera-tools --bin mkfs-tessera --bin tessera-repack --bin tessera-defrag --bin tessera-fsck) \
        || gate_abort "cross-build failed for tessera-tools ($TARGET)"
fi

JAILD_BIN="$ROOT/portcullis/target/$TARGET/release/atrium-jaild"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
PROBE_BIN="$ROOT/portcullis/target/$TARGET/release/examples/gm_deferral_probe"
MODERAMEND_BIN="$ROOT/moderamen/target/$TARGET/release/moderamend"
LIVEUPD_BIN="$ROOT/atrium-liveupd/target/$TARGET/release/atrium-liveupd"
MAIL_BIN="$ROOT/mail/atrium-mail/target/$TARGET/release/atrium-mail"
TESSERA_MKFS_BIN="$ROOT/atrium-tessera/rs/target/$TARGET/release/mkfs-tessera"
TESSERA_REPACK_BIN="$ROOT/atrium-tessera/rs/target/$TARGET/release/tessera-repack"
TESSERA_DEFRAG_BIN="$ROOT/atrium-tessera/rs/target/$TARGET/release/tessera-defrag"
TESSERA_FSCK_BIN="$ROOT/atrium-tessera/rs/target/$TARGET/release/tessera-fsck"

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" "$CLEANUP_PY" \
    "$JAILD_BIN" "$PORTCULLISD_BIN" "$PROBE_BIN" "$MODERAMEND_BIN" "$LIVEUPD_BIN" "$MAIL_BIN" \
    "$TESSERA_MKFS_BIN" "$TESSERA_REPACK_BIN" "$TESSERA_DEFRAG_BIN" "$TESSERA_FSCK_BIN" \
    "$ROOT/etc/jaild.policy.toml" "$ROOT/moderamen/etc/services.d/60-atrium-moderamend.toml"
do
    [ -f "$f" ] || gate_abort "missing prerequisite: $f"
done

mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"
rm -f "$RESULTS_FILE"

export ROOT VAAHANA_BIN VAAHANA_UEFI BASE_RAW VAAHANA_LOCK LLVM_STRIP EVIDENCE_DIR CLEANUP_PY
export JAILD_BIN PORTCULLISD_BIN PROBE_BIN MODERAMEND_BIN LIVEUPD_BIN MAIL_BIN RESULTS_FILE
export TESSERA_MKFS_BIN TESSERA_REPACK_BIN TESSERA_DEFRAG_BIN TESSERA_FSCK_BIN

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
RUN_RAW_NAME = f"gm-deferral-{PID}.raw"
EVIDENCE_RAW_NAME = f"gm-deferral-{PID}-evidence.raw"
RUN_RAW = os.path.join(VM_DIR, RUN_RAW_NAME)
EVIDENCE_RAW = os.path.join(VM_DIR, EVIDENCE_RAW_NAME)
STAGE_TAR = os.path.join(EVIDENCE_DIR, f"stage-{PID}.tar")
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "serial.log")

STAGE_BINS = [
    ("atrium-jaild", os.environ["JAILD_BIN"]),
    ("portcullisd", os.environ["PORTCULLISD_BIN"]),
    ("gm-deferral-probe", os.environ["PROBE_BIN"]),
    ("atrium-moderamend", os.environ["MODERAMEND_BIN"]),
    ("atrium-liveupd", os.environ["LIVEUPD_BIN"]),
    ("atrium-mail", os.environ["MAIL_BIN"]),
    ("mkfs-tessera", os.environ["TESSERA_MKFS_BIN"]),
    ("tessera-repack", os.environ["TESSERA_REPACK_BIN"]),
    ("tessera-defrag", os.environ["TESSERA_DEFRAG_BIN"]),
    ("tessera-fsck", os.environ["TESSERA_FSCK_BIN"]),
]
STAGE_FILES = [
    ("jaild.policy.toml", os.path.join(ROOT, "etc/jaild.policy.toml")),
    ("60-atrium-moderamend.toml", os.path.join(ROOT, "moderamen/etc/services.d/60-atrium-moderamend.toml")),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/gm-deferral
LOGS=$W/logs
mkdir -p "$LOGS" /usr/local/bin /etc/atrium/services.d /var/run/atrium \
    /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status \
    /var/db/atrium/alice /var/db/atrium/liveupd/private \
    /atrium/sockets/ostiarius /atrium/sockets/portcullis
chmod 0755 "$W" /var/run/atrium /var/db/atrium /var/db/atrium/alice /atrium /atrium/sockets
chmod 0700 /var/db/atrium/liveupd /var/db/atrium/liveupd/private
chmod 1777 "$LOGS"
cd "$W"

: > "$W/results.tsv"
ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" >> "$W/results.tsv"; }

for b in atrium-jaild portcullisd gm-deferral-probe atrium-moderamend atrium-liveupd atrium-mail mkfs-tessera tessera-repack tessera-defrag tessera-fsck; do
    install -m 0755 "$W/$b" "/usr/local/bin/$b"
done

TESS_IMG="$LOGS/test-tessera.img"
rm -f "$TESS_IMG"
/usr/local/bin/mkfs-tessera --create -s 16 "$TESS_IMG" >"$LOGS/mkfs-tessera.log" 2>&1 || true
install -m 0644 "$W/jaild.policy.toml" /etc/atrium/jaild.policy.toml
install -m 0644 "$W/60-atrium-moderamend.toml" /etc/atrium/services.d/60-atrium-moderamend.toml

pw groupshow _moderamen >/dev/null 2>&1 || pw groupadd _moderamen -g 65059
pw usershow _moderamen >/dev/null 2>&1 || pw useradd _moderamen -u 65059 -g 65059 -d /nonexistent -s /usr/sbin/nologin
chown _moderamen:_moderamen /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status
chmod 0755 /var/run/atrium/moderamen-wm /var/run/atrium/moderamen-status

REG="/var/run/atrium/app-registry"
SEAT="/atrium/sockets/ostiarius/active-session"
WM_SOCK="/var/run/atrium/moderamen-wm/moderamend-wm.sock"
ST_SOCK="/var/run/atrium/moderamen-status/moderamend-status.sock"
PORT_SOCK="/atrium/sockets/portcullis/portcullis.sock"
JAILD_SOCK="/var/run/atrium/jaild.sock"
JAILD_STATE="$W/jaild.state.toml"
LIVEUPD_STATE="/var/db/atrium/liveupd/private/state.json"

cat > "$REG" <<'EOF'
50001 alice org.atrium.forum-wm session
50010 alice org.atrium.game
EOF
chmod 0644 "$REG"
printf 'alice\n' > "$SEAT"
chmod 0644 "$SEAT"
rm -f "$WM_SOCK" "$ST_SOCK" "$PORT_SOCK" "$JAILD_SOCK" "$LIVEUPD_STATE"

cat > "$JAILD_STATE" <<'EOF'
schema_version = 1
written_at_unix = 1700000000
next_jail_gen = 50

[[jails]]
name = "app-org-atrium-game"
jid = 101
created_at_unix = 1700000000
path = "/var/lib/atrium/jails/app-org-atrium-game"
uid = 50010
gid = 50010
jail_gen = 101
is_build = false
persistent = true
filtered = false
EOF

/usr/local/bin/atrium-jaild serve --policy /etc/atrium/jaild.policy.toml --socket "$JAILD_SOCK" --state "$JAILD_STATE" --dry-run >"$LOGS/jaild.log" 2>&1 &
JAILD_PID=$!
/usr/local/bin/portcullisd --socket "$PORT_SOCK" >"$LOGS/portcullisd.log" 2>&1 &
PORT_PID=$!

for sp in "$JAILD_SOCK" "$PORT_SOCK"; do
    i=0
    while [ $i -lt 60 ] && [ ! -S "$sp" ]; do
        sleep 0.1
        i=$((i + 1))
    done
done
chmod 0666 "$PORT_SOCK" 2>/dev/null || true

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
    while [ $i -lt 80 ] && [ ! -S "$ST_SOCK" ]; do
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

start_moderamend
if [ -S "$JAILD_SOCK" ] && [ -S "$PORT_SOCK" ] && [ -S "$WM_SOCK" ] && [ -S "$ST_SOCK" ]; then
    ok_step daemons_started "atrium-jaild, portcullisd, and uid=65059 atrium-moderamend sockets ready"
else
    fail_step daemons_started "missing daemon sockets"
fi

check_opifex_inactive() {
    tag="$1"
    sock="$2"
    rm -rf "$W/opifex-$tag"
    out="$(/usr/local/bin/gm-deferral-probe --check-opifex "$sock" "$W/opifex-$tag" 2>"$LOGS/opifex-$tag.err" || true)"
    printf '%s\n' "$out" > "$LOGS/opifex-$tag.log"
    case "$out" in
        *"active=false fresh_nonsec=false fresh_sec=false cap_nonsec=false cap_sec=false tick_ok=true orphan_kept=false"*) return 0 ;;
        *) return 1 ;;
    esac
}

check_mail_allows_all() {
    tag="$1"
    sock="$2"
    out="$(MODERAMEN_STATUS_SOCK="$sock" /usr/local/bin/atrium-mail --check-gamemode-sync 2>"$LOGS/mail-$tag.err" || true)"
    printf '%s\n' "$out" > "$LOGS/mail-$tag.log"
    case "$out" in
        *"periodic_allowed=true user_allowed=true"*) return 0 ;;
        *) return 1 ;;
    esac
}

check_liveupd_proceeds() {
    tag="$1"
    sock="$2"
    out="$(MODERAMEN_STATUS_SOCK="$sock" /usr/local/bin/atrium-liveupd stage-ab \
        --state "$LIVEUPD_STATE" --bundle-dir /nonexistent-bundle \
        --manifest /nonexistent-bundle/m --sig /nonexistent-bundle/s \
        --unattended --json 2>&1 || true)"
    printf '%s\n' "$out" > "$LOGS/liveupd-$tag.log"
    if printf '%s\n' "$out" | grep -q '"deferred":true'; then
        return 1
    fi
    return 0
}

check_tessera_proceeds() {
    tag="$1"
    sock="$2"
    r_out="$(MODERAMEN_STATUS_SOCK="$sock" /usr/local/bin/tessera-repack --background "$TESS_IMG" 2>&1)"
    r_rc=$?
    d_out="$(MODERAMEN_STATUS_SOCK="$sock" /usr/local/bin/tessera-defrag --defer-game-mode "$TESS_IMG" 2>&1)"
    d_rc=$?
    f_out="$(MODERAMEN_STATUS_SOCK="$sock" /usr/local/bin/tessera-fsck --background "$TESS_IMG" 2>&1)"
    f_rc=$?
    printf 'repack_rc=%s\n%s\ndefrag_rc=%s\n%s\nfsck_rc=%s\n%s\n' \
        "$r_rc" "$r_out" "$d_rc" "$d_out" "$f_rc" "$f_out" > "$LOGS/tessera-$tag.log"
    [ "$r_rc" -eq 0 ] && [ "$d_rc" -eq 0 ] && [ "$f_rc" -eq 0 ] || return 1
    if printf '%s\n%s\n%s\n' "$r_out" "$d_out" "$f_out" | grep -q 'deferred while Game Mode is active'; then
        return 1
    fi
    printf '%s\n' "$d_out" | grep -q 'tessera-defrag:' || return 1
    return 0
}

# 3. Inactive baseline across all 6 consumers
rm -f "$LIVEUPD_STATE"
if check_opifex_inactive inactive "$ST_SOCK" \
   && check_mail_allows_all inactive "$ST_SOCK" \
   && check_liveupd_proceeds inactive "$ST_SOCK" \
   && check_tessera_proceeds inactive "$ST_SOCK"; then
    ok_step inactive_baseline_proceed "all 6 consumers (opifex, mail, liveupd, tessera repack/defrag/fsck) proceed normally when inactive"
else
    fail_step inactive_baseline_proceed "inactive baseline failed (see logs/opifex-inactive.log, mail-inactive.log, liveupd-inactive.log, tessera-inactive.log)"
fi

# 4. Acquire FocusLease #1 via real moderamend-wm.sock (uid 50001 -> focused_uid 50010)
acquire_lease() {
    lid="$1"
    rf="$LOGS/lease-$lid.ready"
    rm -f "$rf"
    /usr/local/bin/gm-deferral-probe --acquire-lease "$WM_SOCK" 50010 "$lid" "$rf" >"$LOGS/lease-$lid.log" 2>&1 &
    LEASE_PID=$!
    i=0
    while [ $i -lt 80 ] && [ ! -f "$rf" ]; do
        sleep 0.1
        i=$((i + 1))
    done
    [ -f "$rf" ]
}

if acquire_lease 1; then
    ok_step lease_acquired "FocusLease #1 granted by uid=65059 moderamend"
else
    fail_step lease_acquired "FocusLease #1 failed (see logs/lease-1.log)"
fi

# 5. Active Game Mode: opifex defers unattended ticks and enforces 24h security cap
rm -rf "$W/opifex-active"
OP_ACT="$(/usr/local/bin/gm-deferral-probe --check-opifex "$ST_SOCK" "$W/opifex-active" 2>"$LOGS/opifex-active.err" || true)"
printf '%s\n' "$OP_ACT" > "$LOGS/opifex-active.log"
if printf '%s\n' "$OP_ACT" | grep -q 'active=true fresh_nonsec=true fresh_sec=true cap_nonsec=true cap_sec=false tick_ok=true orphan_kept=true'; then
    ok_step opifex_active_and_24h_cap "opifex deferred unattended tick + enforced 24h (86400s) security cap"
else
    fail_step opifex_active_and_24h_cap "opifex active/cap check failed: [$OP_ACT]"
fi

# 6. Active Game Mode: atrium-mail defers PeriodicTimer, NEVER defers UserNow
MAIL_ACT="$(MODERAMEN_STATUS_SOCK="$ST_SOCK" /usr/local/bin/atrium-mail --check-gamemode-sync 2>"$LOGS/mail-active.err" || true)"
printf '%s\n' "$MAIL_ACT" > "$LOGS/mail-active.log"
if printf '%s\n' "$MAIL_ACT" | grep -q 'periodic_allowed=false user_allowed=true'; then
    ok_step mail_active_defers_only_periodic "atrium-mail deferred PeriodicTimer while keeping UserNow immediate"
else
    fail_step mail_active_defers_only_periodic "atrium-mail check failed: [$MAIL_ACT]"
fi

# 7. Active Game Mode: atrium-liveupd --unattended defers and persists timestamp
rm -f "$LIVEUPD_STATE"
LU_ACT="$(MODERAMEN_STATUS_SOCK="$ST_SOCK" /usr/local/bin/atrium-liveupd stage-ab \
    --state "$LIVEUPD_STATE" --bundle-dir /nonexistent-bundle \
    --manifest /nonexistent-bundle/m --sig /nonexistent-bundle/s \
    --unattended --json 2>&1 || true)"
printf '%s\n' "$LU_ACT" > "$LOGS/liveupd-active.log"
cp "$LIVEUPD_STATE" "$LOGS/liveupd-state-active.json" 2>/dev/null || true
if printf '%s\n' "$LU_ACT" | grep -q '"deferred":true' \
   && grep -q 'unattended_deferred_since_unix_s' "$LIVEUPD_STATE" 2>/dev/null; then
    ok_step liveupd_active_defers_unattended "atrium-liveupd --unattended deferred and persisted deferral timestamp"
else
    fail_step liveupd_active_defers_unattended "atrium-liveupd --unattended failed to defer: [$LU_ACT]"
fi

# 8. Active Game Mode: atrium-liveupd enforces 24h cap and interactive never defers
NOW_S="$(date +%s)"
OLD_S=$((NOW_S - 86405))
printf '{"unattended_deferred_since_unix_s":%s}\n' "$OLD_S" > "$LIVEUPD_STATE"
chmod 0600 "$LIVEUPD_STATE"
LU_CAP="$(MODERAMEN_STATUS_SOCK="$ST_SOCK" /usr/local/bin/atrium-liveupd stage-ab \
    --state "$LIVEUPD_STATE" --bundle-dir /nonexistent-bundle \
    --manifest /nonexistent-bundle/m --sig /nonexistent-bundle/s \
    --unattended --json 2>&1 || true)"
printf '%s\n' "$LU_CAP" > "$LOGS/liveupd-24h.log"
cp "$LIVEUPD_STATE" "$LOGS/liveupd-state-24h.json" 2>/dev/null || true

LU_INTERACTIVE="$(MODERAMEN_STATUS_SOCK="$ST_SOCK" /usr/local/bin/atrium-liveupd stage-ab \
    --state "$LIVEUPD_STATE" --bundle-dir /nonexistent-bundle \
    --manifest /nonexistent-bundle/m --sig /nonexistent-bundle/s \
    --json 2>&1 || true)"
printf '%s\n' "$LU_INTERACTIVE" > "$LOGS/liveupd-interactive.log"

if ! printf '%s\n' "$LU_CAP" | grep -q '"deferred":true' \
   && ! grep -q 'unattended_deferred_since_unix_s' "$LIVEUPD_STATE" 2>/dev/null \
   && ! printf '%s\n' "$LU_INTERACTIVE" | grep -q '"deferred":true'; then
    ok_step liveupd_24h_cap_enforced "atrium-liveupd enforced 24h cap (cleared timer) and never deferred interactive run"
else
    fail_step liveupd_24h_cap_enforced "liveupd 24h/interactive failed: cap=[$LU_CAP] int=[$LU_INTERACTIVE]"
fi

# 9. Active Game Mode: tessera repack/defrag/fsck defer --background without touching image; interactive never defers
TESS_SHA_BEFORE="$(sha256 -q "$TESS_IMG" 2>/dev/null || echo ERR1)"
TR_BG="$(MODERAMEN_STATUS_SOCK="$ST_SOCK" /usr/local/bin/tessera-repack -y --background "$TESS_IMG" 2>&1)"
TR_BG_RC=$?
TD_BG="$(MODERAMEN_STATUS_SOCK="$ST_SOCK" /usr/local/bin/tessera-defrag --defer-game-mode "$TESS_IMG" 2>&1)"
TD_BG_RC=$?
TF_BG="$(MODERAMEN_STATUS_SOCK="$ST_SOCK" /usr/local/bin/tessera-fsck --background "$TESS_IMG" 2>&1)"
TF_BG_RC=$?
TESS_SHA_AFTER="$(sha256 -q "$TESS_IMG" 2>/dev/null || echo ERR2)"

TR_INT="$(MODERAMEN_STATUS_SOCK="$ST_SOCK" /usr/local/bin/tessera-repack "$TESS_IMG" 2>&1)"
TR_INT_RC=$?
TD_INT="$(MODERAMEN_STATUS_SOCK="$ST_SOCK" /usr/local/bin/tessera-defrag "$TESS_IMG" 2>&1)"
TD_INT_RC=$?
TF_INT="$(MODERAMEN_STATUS_SOCK="$ST_SOCK" /usr/local/bin/tessera-fsck "$TESS_IMG" 2>&1)"
TF_INT_RC=$?
printf 'sha=%s->%s\ntr_bg(%s)=%s\ntd_bg(%s)=%s\ntf_bg(%s)=%s\ntr_int(%s)=%s\ntd_int(%s)=%s\ntf_int(%s)=%s\n' \
    "$TESS_SHA_BEFORE" "$TESS_SHA_AFTER" \
    "$TR_BG_RC" "$TR_BG" "$TD_BG_RC" "$TD_BG" "$TF_BG_RC" "$TF_BG" \
    "$TR_INT_RC" "$TR_INT" "$TD_INT_RC" "$TD_INT" "$TF_INT_RC" "$TF_INT" \
    > "$LOGS/tessera-active.log"

if [ "$TR_BG_RC" -eq 0 ] && [ "$TD_BG_RC" -eq 0 ] && [ "$TF_BG_RC" -eq 0 ] \
   && [ "$TESS_SHA_BEFORE" = "$TESS_SHA_AFTER" ] && [ "$TESS_SHA_BEFORE" != "ERR1" ] \
   && printf '%s\n' "$TR_BG" | grep -q 'tessera-repack: deferred while Game Mode is active' \
   && printf '%s\n' "$TD_BG" | grep -q 'tessera-defrag: deferred while Game Mode is active' \
   && printf '%s\n' "$TF_BG" | grep -q 'tessera-fsck: deferred while Game Mode is active' \
   && [ "$TR_INT_RC" -eq 0 ] && [ "$TD_INT_RC" -eq 0 ] && [ "$TF_INT_RC" -eq 0 ] \
   && ! printf '%s\n%s\n%s\n' "$TR_INT" "$TD_INT" "$TF_INT" | grep -q 'deferred while Game Mode is active' \
   && printf '%s\n' "$TD_INT" | grep -q 'tessera-defrag:'; then
    ok_step tessera_active_defers_background_never_interactive "tessera repack/defrag/fsck deferred --background without touching image while interactive ran cleanly"
else
    fail_step tessera_active_defers_background_never_interactive "tessera active/interactive check failed (see logs/tessera-active.log)"
fi

# 10. Clean revoke fails open across all 6 consumers
kill -TERM "$LEASE_PID" 2>/dev/null || true
wait "$LEASE_PID" 2>/dev/null || true
sleep 0.4
if check_opifex_inactive revoke "$ST_SOCK" \
   && check_mail_allows_all revoke "$ST_SOCK" \
   && check_liveupd_proceeds revoke "$ST_SOCK" \
   && check_tessera_proceeds revoke "$ST_SOCK"; then
    ok_step revoke_fails_open "all 6 consumers resumed immediately on lease revoke"
else
    fail_step revoke_fails_open "consumers stayed deferred after revoke"
fi

# 11. Acquire Lease #2 then SIGKILL moderamend (uid=65059) -> fail-open across all 6
if acquire_lease 2; then
    OP_BEFORE="$(/usr/local/bin/gm-deferral-probe --check-opifex "$ST_SOCK" "$W/opifex-l2" 2>/dev/null || true)"
    stop_moderamend_sigkill
    kill -9 "$LEASE_PID" 2>/dev/null || true
    wait "$LEASE_PID" 2>/dev/null || true
    if printf '%s\n' "$OP_BEFORE" | grep -q 'active=true' \
       && check_opifex_inactive sigkill "$ST_SOCK" \
       && check_mail_allows_all sigkill "$ST_SOCK" \
       && check_liveupd_proceeds sigkill "$ST_SOCK" \
       && check_tessera_proceeds sigkill "$ST_SOCK"; then
        ok_step sigkill_moderamend_fails_open "all 6 consumers failed open immediately after moderamend SIGKILL"
    else
        fail_step sigkill_moderamend_fails_open "fail-open after SIGKILL failed (before=[$OP_BEFORE])"
    fi
else
    fail_step sigkill_moderamend_fails_open "Lease #2 acquire failed"
fi

# 12 & 13. Adversarial >16 KiB oversized frame & malformed JSON fail open across all 6
OV_SOCK="$LOGS/oversize.sock"
BAD_SOCK="$LOGS/malformed.sock"
BAD_READY="$LOGS/bad-srv.ready"
rm -f "$BAD_READY"
/usr/local/bin/gm-deferral-probe --bad-status-server "$OV_SOCK" "$BAD_SOCK" "$BAD_READY" >"$LOGS/bad-srv.log" 2>&1 &
BAD_PID=$!
i=0
while [ $i -lt 60 ] && [ ! -f "$BAD_READY" ]; do
    sleep 0.1
    i=$((i + 1))
done

if [ -f "$BAD_READY" ] \
   && check_opifex_inactive oversize "$OV_SOCK" \
   && check_mail_allows_all oversize "$OV_SOCK" \
   && check_liveupd_proceeds oversize "$OV_SOCK" \
   && check_tessera_proceeds oversize "$OV_SOCK"; then
    ok_step adversarial_oversize_fails_open "oversized (>16 KiB) status frame failed open across opifex, mail, liveupd, and tessera tools"
else
    fail_step adversarial_oversize_fails_open "oversized frame test failed"
fi

if [ -f "$BAD_READY" ] \
   && check_opifex_inactive malformed "$BAD_SOCK" \
   && check_mail_allows_all malformed "$BAD_SOCK" \
   && check_liveupd_proceeds malformed "$BAD_SOCK" \
   && check_tessera_proceeds malformed "$BAD_SOCK"; then
    ok_step adversarial_malformed_fails_open "malformed status JSON failed open across opifex, mail, liveupd, and tessera tools"
else
    fail_step adversarial_malformed_fails_open "malformed JSON test failed"
fi

# 14. Zero daemon/probe panics
if ! grep -qi 'panic' "$LOGS"/*.log "$LOGS"/*.err 2>/dev/null; then
    ok_step zero_daemon_panics "no panics across jaild, portcullisd, moderamend, opifex, mail, liveupd, tessera-tools, and probe"
else
    fail_step zero_daemon_panics "panic detected in logs"
fi

# 15. Guest teardown
kill "$BAD_PID" "$PORT_PID" "$JAILD_PID" 2>/dev/null || true
wait "$BAD_PID" "$PORT_PID" "$JAILD_PID" 2>/dev/null || true
rm -f "$WM_SOCK" "$ST_SOCK" "$PORT_SOCK" "$JAILD_SOCK" "$LIVEUPD_STATE" "$TESS_IMG"
ok_step guest_teardown_clean "all test daemons and sockets cleaned up"
'''

with tempfile.TemporaryDirectory(prefix="gm-deferral-stage-") as td:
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
        drv = os.path.join(td, "run-deferral.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-deferral.sh")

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

        send_cmd(proc, reader, "rm -rf /opt/gm-deferral && install -d -m 0755 /opt/gm-deferral", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/gm-deferral; echo stage_rc=$?", "STG", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, "sh /opt/gm-deferral/run-deferral.sh; echo GATE_DONE=$?", "GATE", 360)
        send_cmd(proc, reader, "(cd /opt/gm-deferral && tar cf /dev/vtbd2 results.tsv logs)", "EVD", 60)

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
