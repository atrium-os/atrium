#!/bin/sh
# lock-screen-e2e-vm-check.sh: End-to-end lock-screen & Curia Security Keys
# verification on a disposable FreeBSD 16.0-CURRENT arm64 HVF clone under Vaahana
# (docs/spec/lock-screen.md, docs/spec/sigillum.md §12, docs/spec/curia.md).
#
# Exercises headless frescod (FRESCOD_SPLIT=0, FRESCOD_INPUT_SOCK) with real:
#   - portcullisd (--features pam + /etc/pam.d/atrium-login)
#   - ostiarius (--serve-prod, OSTIARIUS_NO_BOOT=1)
#   - sigillumd (_sigillum, 65028) + navigator-softkey (_sigillum-dev, 65029, PIN 4711)
#   - graphical sigillum-ui (_sigillum-ui, 65030)
#   - vestibulum --lock (_login, 65031)
#   - curia (registered signed org.atrium.curia, _curia 50910)
#
# Usage:
#   sh scripts/lock-screen-e2e-vm-check.sh
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"

VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
VAAHANA_UEFI="${VAAHANA_UEFI:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
BASE_RAW="${BASE_RAW:-$HOME/atrium-vm/vaahana-arm64/base.raw}"
VAAHANA_LOCK="${VAAHANA_LOCK:-/private/tmp/vaahana-mac-heavy.lock}"
LLVM_STRIP="${LLVM_STRIP:-/opt/homebrew/opt/llvm/bin/llvm-strip}"
EVIDENCE_DIR="${EVIDENCE_DIR:-$ROOT/scratch/lock-screen-e2e-gate}"

TARGET="aarch64-unknown-freebsd"
SIGILLUMD_BIN="$ROOT/sigillum/target/$TARGET/release/sigillumd"
SIGILLUM_UI_BIN="$ROOT/sigillum/sigillum-ui/target/$TARGET/release/sigillum-ui"
SIGILLUM_PROBE_BIN="$ROOT/sigillum/target/$TARGET/release/examples/sigillum-probe"
SOFTKEY_BIN="$ROOT/sigillum/target/$TARGET/release/examples/navigator-softkey"
CURIA_BIN="$ROOT/curia/target/$TARGET/release/curia"
PORTCULLISD_BIN="$ROOT/portcullis/target/$TARGET/release/portcullisd"
OSTIARIUS_BIN="$ROOT/portcullis/target/$TARGET/release/ostiarius"
VESTIBULUM_BIN="$ROOT/vestibulum/target/$TARGET/release/vestibulum"
FRESCOD_BIN="$ROOT/frescod/target/$TARGET/release/frescod"
PAM_CONF="$ROOT/portcullis/ostiarius/etc/pam.d/atrium-login"
OSTIARIUS_MANIFEST="$ROOT/portcullis/ostiarius/etc/services.d/45-atrium-ostiarius.toml"

gate_begin lock-screen-e2e-vm-check 11

for f in \
    "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$LLVM_STRIP" \
    "$SIGILLUMD_BIN" "$SIGILLUM_UI_BIN" "$SIGILLUM_PROBE_BIN" "$SOFTKEY_BIN" \
    "$CURIA_BIN" "$PORTCULLISD_BIN" "$OSTIARIUS_BIN" "$VESTIBULUM_BIN" "$FRESCOD_BIN" \
    "$PAM_CONF" "$OSTIARIUS_MANIFEST" \
    "$ROOT/test-assets/IBMPlexSans.ttf" \
    "$ROOT/test-assets/Phosphor.ttf" \
    "$ROOT/test-assets/IBMPlexMono-Regular.ttf"
do
    [ -e "$f" ] || gate_abort "missing required input: $f"
done
ok "prerequisites (vaahana arm64 HVF, base.raw, FreeBSD release binaries, PAM, fonts)"

rm -rf "$EVIDENCE_DIR"
mkdir -p "$EVIDENCE_DIR"
RESULTS_FILE="$EVIDENCE_DIR/gate-results.tsv"

python3 - "$ROOT" "$VAAHANA_BIN" "$VAAHANA_UEFI" "$BASE_RAW" "$VAAHANA_LOCK" "$EVIDENCE_DIR" "$LLVM_STRIP" "$RESULTS_FILE" <<'PY'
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

ROOT, VAAHANA, UEFI, BASE_RAW, LOCK_PATH, EVIDENCE_DIR, LLVM_STRIP, RESULTS_FILE = sys.argv[1:9]
VM_DIR = os.path.dirname(BASE_RAW)
PID = os.getpid()
RUN_RAW = os.path.join(VM_DIR, f"lock-e2e-run-{PID}.raw")
STAGE_TAR = os.path.join(VM_DIR, f"lock-e2e-stage-{PID}.tar")
EVIDENCE_RAW = os.path.join(VM_DIR, f"lock-e2e-out-{PID}.raw")
SERIAL_LOG = os.path.join(EVIDENCE_DIR, "lock-screen-e2e-serial.log")
TARGET = "aarch64-unknown-freebsd"

STAGE_BINS = [
    ("sigillumd", os.path.join(ROOT, f"sigillum/target/{TARGET}/release/sigillumd")),
    ("sigillum-ui", os.path.join(ROOT, f"sigillum/sigillum-ui/target/{TARGET}/release/sigillum-ui")),
    ("sigillum-probe", os.path.join(ROOT, f"sigillum/target/{TARGET}/release/examples/sigillum-probe")),
    ("navigator-softkey", os.path.join(ROOT, f"sigillum/target/{TARGET}/release/examples/navigator-softkey")),
    ("curia", os.path.join(ROOT, f"curia/target/{TARGET}/release/curia")),
    ("portcullisd", os.path.join(ROOT, f"portcullis/target/{TARGET}/release/portcullisd")),
    ("ostiarius", os.path.join(ROOT, f"portcullis/target/{TARGET}/release/ostiarius")),
    ("vestibulum", os.path.join(ROOT, f"vestibulum/target/{TARGET}/release/vestibulum")),
    ("frescod", os.path.join(ROOT, f"frescod/target/{TARGET}/release/frescod")),
]
STAGE_FILES = [
    ("atrium-login", os.path.join(ROOT, "portcullis/ostiarius/etc/pam.d/atrium-login")),
    ("45-atrium-ostiarius.toml", os.path.join(ROOT, "portcullis/ostiarius/etc/services.d/45-atrium-ostiarius.toml")),
    ("fonts/IBMPlexSans.ttf", os.path.join(ROOT, "test-assets/IBMPlexSans.ttf")),
    ("fonts/Phosphor.ttf", os.path.join(ROOT, "test-assets/Phosphor.ttf")),
    ("fonts/IBMPlexMono-Regular.ttf", os.path.join(ROOT, "test-assets/IBMPlexMono-Regular.ttf")),
]

GUEST_DRIVER = r'''#!/bin/sh
set -u
W=/opt/lock-e2e
SHOTS=$W/shots
LOGS=$W/logs
FR=/tmp/fresco
mkdir -p "$SHOTS" "$LOGS" "$FR"
chmod 0755 "$W" "$SHOTS" "$FR"
chmod 1777 "$LOGS"
cd "$W"

ok_step() { printf 'CHECK\t%s\t0\t%s\n' "$1" "$2" > "$W/step.tmp" && cat "$W/step.tmp" >> "$W/results.tsv"; }
fail_step() { printf 'CHECK\t%s\t1\t%s\n' "$1" "$2" > "$W/step.tmp" && cat "$W/step.tmp" >> "$W/results.tsv"; FAIL=1; }
: > "$W/results.tsv"
FAIL=0

inj() {
    printf '%b' "$1" | nc -U -N "$FR/inject.sock" >/dev/null 2>&1 || printf '%b' "$1" | nc -U "$FR/inject.sock" >/dev/null 2>&1
}

tap_hid() {
    # $1 = hex usage, $2 = mods (default 0)
    mods="${2:-0}"
    inj "KEY $1 1 $mods\nKEY $1 0 $mods\n"
    sleep 0.08
}

type_text() {
    s="$1"
    i=1
    n=${#s}
    while [ "$i" -le "$n" ]; do
        ch=$(printf '%s' "$s" | cut -c"$i")
        case "$ch" in
            a) tap_hid 0x04 0 ;; b) tap_hid 0x05 0 ;; c) tap_hid 0x06 0 ;; d) tap_hid 0x07 0 ;;
            e) tap_hid 0x08 0 ;; f) tap_hid 0x09 0 ;; g) tap_hid 0x0a 0 ;; h) tap_hid 0x0b 0 ;;
            i) tap_hid 0x0c 0 ;; j) tap_hid 0x0d 0 ;; k) tap_hid 0x0e 0 ;; l) tap_hid 0x0f 0 ;;
            m) tap_hid 0x10 0 ;; n) tap_hid 0x11 0 ;; o) tap_hid 0x12 0 ;; p) tap_hid 0x13 0 ;;
            q) tap_hid 0x14 0 ;; r) tap_hid 0x15 0 ;; s) tap_hid 0x16 0 ;; t) tap_hid 0x17 0 ;;
            u) tap_hid 0x18 0 ;; v) tap_hid 0x19 0 ;; w) tap_hid 0x1a 0 ;; x) tap_hid 0x1b 0 ;;
            y) tap_hid 0x1c 0 ;; z) tap_hid 0x1d 0 ;;
            A) tap_hid 0x04 2 ;; B) tap_hid 0x05 2 ;; C) tap_hid 0x06 2 ;; D) tap_hid 0x07 2 ;;
            E) tap_hid 0x08 2 ;; F) tap_hid 0x09 2 ;; G) tap_hid 0x0a 2 ;; H) tap_hid 0x0b 2 ;;
            I) tap_hid 0x0c 2 ;; J) tap_hid 0x0d 2 ;; K) tap_hid 0x0e 2 ;; L) tap_hid 0x0f 2 ;;
            M) tap_hid 0x10 2 ;; N) tap_hid 0x11 2 ;; O) tap_hid 0x12 2 ;; P) tap_hid 0x13 2 ;;
            Q) tap_hid 0x14 2 ;; R) tap_hid 0x15 2 ;; S) tap_hid 0x16 2 ;; T) tap_hid 0x17 2 ;;
            U) tap_hid 0x18 2 ;; V) tap_hid 0x19 2 ;; W) tap_hid 0x1a 2 ;; X) tap_hid 0x1b 2 ;;
            Y) tap_hid 0x1c 2 ;; Z) tap_hid 0x1d 2 ;;
            1) tap_hid 0x1e 0 ;; 2) tap_hid 0x1f 0 ;; 3) tap_hid 0x20 0 ;; 4) tap_hid 0x21 0 ;;
            5) tap_hid 0x22 0 ;; 6) tap_hid 0x23 0 ;; 7) tap_hid 0x24 0 ;; 8) tap_hid 0x25 0 ;;
            9) tap_hid 0x26 0 ;; 0) tap_hid 0x27 0 ;; -) tap_hid 0x2d 0 ;;
            *) echo "unsupported char: $ch" >&2; return 1 ;;
        esac
        i=$((i+1))
    done
}

click_at() {
    inj "MOVE $1 $2\nBTN 1 1\nBTN 1 0\n"
    sleep 0.3
}

shot() {
    sleep 1
    if [ -s "$FR/screen.png" ]; then
        cp "$FR/screen.png" "$SHOTS/$1"
    fi
}

chmod 0755 "$W/sigillumd" "$W/sigillum-ui" "$W/sigillum-probe" "$W/navigator-softkey" \
    "$W/curia" "$W/portcullisd" "$W/ostiarius" "$W/vestibulum" "$W/frescod"
chmod -R a+rX "$W"
cp "$W/frescod" /usr/local/bin/frescod

# 1. Guest accounts, PAM, manifests, and portcullisd
PW="veu-Correct-2468"
add_u() { id "$1" >/dev/null 2>&1 || pw useradd "$1" -u "$2" -d /nonexistent -s /usr/sbin/nologin; }
add_u _sigillum 65028
add_u _sigillum-dev 65029
add_u _sigillum-ui 65030
add_u _login 65031
add_u _ostiarius 50093
add_u _curia 50910
add_u _curia_bob 50911
id veutest >/dev/null 2>&1 || pw useradd veutest -u 1990 -d /nonexistent -s /usr/sbin/nologin
printf '%s\n' "$PW" | pw usermod veutest -h 0

install -d -m 0755 /etc/pam.d /etc/atrium/services.d /var/run/atrium /atrium/sockets
install -m 0644 "$W/atrium-login" /etc/pam.d/atrium-login
install -m 0644 "$W/45-atrium-ostiarius.toml" /etc/atrium/services.d/45-atrium-ostiarius.toml
install -d -m 0755 /atrium/sockets/portcullis
install -d -o _sigillum -g _sigillum -m 0755 /atrium/sockets/sigillum
install -d -o _sigillum -g _sigillum-dev -m 0750 /atrium/sockets/sigillum-dev
install -d -o _sigillum -g _sigillum-ui -m 0750 /atrium/sockets/sigillum-ui
install -d -o _sigillum -g _sigillum -m 0700 /var/db/sigillum /var/db/sigillum/keys
install -d -o _ostiarius -g _ostiarius -m 0755 /atrium/sockets/ostiarius /atrium/sockets/ostiarius-lock
install -d -m 0755 /atrium/sockets/fresco /atrium/sockets/fresco-activation

: > /var/run/atrium/app-registry
printf '65031 _login org.atrium.vestibulum 1111111111111111111111111111111111111111111111111111111111111111\n' >> /var/run/atrium/app-registry
printf '50910 veutest org.atrium.curia 2222222222222222222222222222222222222222222222222222222222222222\n' >> /var/run/atrium/app-registry
printf '50911 bob org.atrium.curia 2222222222222222222222222222222222222222222222222222222222222222\n' >> /var/run/atrium/app-registry
chmod 0644 /var/run/atrium/app-registry

pkill -x portcullisd 2>/dev/null || true
pkill -x ostiarius 2>/dev/null || true
pkill -x sigillumd 2>/dev/null || true
pkill -x sigillum-ui 2>/dev/null || true
pkill -x frescod 2>/dev/null || true
pkill -f navigator-softkey 2>/dev/null || true
pkill -x vestibulum 2>/dev/null || true
pkill -x curia 2>/dev/null || true
sleep 1

PAM_LINK=$(ldd "$W/portcullisd" 2>/dev/null | grep -c libpam || true)
daemon -f -o "$LOGS/portcullisd.log" "$W/portcullisd" --socket /atrium/sockets/portcullis/portcullis.sock </dev/null
i=0; while [ $i -lt 30 ] && [ ! -S /atrium/sockets/portcullis/portcullis.sock ]; do sleep 0.5; i=$((i+1)); done
if [ "$PAM_LINK" -ge 1 ] && [ -S /atrium/sockets/portcullis/portcullis.sock ]; then
    ok_step "guest_portcullis_pam" "portcullisd running with libpam ($PAM_LINK)"
else
    fail_step "guest_portcullis_pam" "portcullisd/PAM missing (libpam=$PAM_LINK)"
fi

# 2. Start frescod, sigillumd, ostiarius, navigator-softkey, sigillum-ui
su -m _ostiarius -c 'printf "" > /atrium/sockets/ostiarius/active-session && printf "" > /atrium/sockets/ostiarius/session-locked'
chmod 0644 /atrium/sockets/ostiarius/active-session /atrium/sockets/ostiarius/session-locked

daemon -f -o "$LOGS/frescod.log" env \
    FRESCOD_SPLIT=0 \
    FRESCOD_HEADLESS_OUTPUTS=1280x720 \
    FRESCOD_HEADLESS_PNG="$FR/screen" \
    FRESCOD_APP_REGISTRY=/var/run/atrium/app-registry \
    FRESCOD_SEAT=/atrium/sockets/ostiarius/active-session \
    FRESCOD_SHEET_UIDS=65030 \
    FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock \
    FRESCOD_WM_SOCK="$FR/wm.sock" \
    FRESCOD_INPUT_SOCK="$FR/inject.sock" \
    FRESCOD_ACTIVATION_SOCK=/atrium/sockets/fresco-activation/fresco-activation.sock \
    FRESCOD_INJECT_ACTIVATION=1 \
    FRESCOD_ACTIVATION_UIDS=65030,65031,50910 \
    ATRIUM_FONT_PATH="$W/fonts" \
    "$W/frescod" </dev/null
i=0; while [ $i -lt 40 ] && { [ ! -S /atrium/sockets/fresco/fresco.sock ] || [ ! -S "$FR/inject.sock" ] || [ ! -S /atrium/sockets/fresco-activation/fresco-activation.sock ]; }; do sleep 0.5; i=$((i+1)); done
chmod 0666 /atrium/sockets/fresco/fresco.sock /atrium/sockets/fresco-activation/fresco-activation.sock 2>/dev/null || true

daemon -f -o "$LOGS/sigillumd.log" su -m _sigillum -c "env \
    SIGILLUM_APP_REGISTRY=/var/run/atrium/app-registry \
    SIGILLUM_OSTIARIUS_UID=50093 \
    SIGILLUM_DEV_UID=65029 \
    SIGILLUM_UI_UID=65030 \
    SIGILLUM_KEY_DIR=/var/db/sigillum/keys \
    SIGILLUM_OSTIARIUS_VERIFY=/atrium/sockets/ostiarius/verify.sock \
    $W/sigillumd" </dev/null
i=0; while [ $i -lt 40 ] && [ ! -S /atrium/sockets/sigillum/sigillumd.sock ]; do sleep 0.5; i=$((i+1)); done

daemon -f -o "$LOGS/ostiarius.log" su -m _ostiarius -c "env \
    OSTIARIUS_NO_BOOT=1 \
    OSTIARIUS_APP_REGISTRY=/var/run/atrium/app-registry \
    OSTIARIUS_SEAT=/atrium/sockets/ostiarius/active-session \
    OSTIARIUS_SOCK=/atrium/sockets/ostiarius/ostiarius.sock \
    OSTIARIUS_LOCK_SOCK=none \
    OSTIARIUS_VERIFY_SOCK=/atrium/sockets/ostiarius/verify.sock \
    SIGILLUM_SOCKET=/atrium/sockets/sigillum/sigillumd.sock \
    $W/ostiarius --serve-prod" </dev/null
i=0; while [ $i -lt 40 ] && { [ ! -S /atrium/sockets/ostiarius/ostiarius.sock ] || [ ! -S /atrium/sockets/ostiarius/verify.sock ]; }; do sleep 0.5; i=$((i+1)); done

daemon -f -o "$LOGS/softkey.log" su -m _sigillum-dev -c "$W/navigator-softkey --empty" </dev/null
sleep 1
daemon -f -o "$LOGS/sigillum-ui.log" su -m _sigillum-ui -c "env \
    FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock \
    FRESCO_ACTIVATION=/atrium/sockets/fresco-activation/fresco-activation.sock \
    SIGILLUM_UI_SOCKET=/atrium/sockets/sigillum-ui/ui.sock \
    $W/sigillum-ui" </dev/null
sleep 2

if pgrep -qx frescod && pgrep -qx sigillumd && pgrep -qx ostiarius && pgrep -qx sigillum-ui && pgrep -f navigator-softkey >/dev/null; then
    ok_step "services_up" "frescod + sigillumd + ostiarius + softkey(PIN 4711) + sigillum-ui running"
else
    fail_step "services_up" "one or more services did not stay up"
fi

# 3. EnrolKey as org.atrium.curia (_curia) via graphical sigillum-ui
(
    su -m _curia -c "timeout 90 $W/sigillum-probe enrol veutest 'Desk YubiKey'" > "$LOGS/enrol.log" 2>&1
    echo $? > "$LOGS/enrol.rc"
) </dev/null &
E_PID=$!
sleep 2.5
shot "01-sigillum-enrol-sheet.png"
# EnrolKey starts in Choose stage (row 0 = "Add I3 soft key"): Enter -> Passcode stage -> passcode + Enter -> PIN stage -> 4711 + Enter.
tap_hid 0x28 0
sleep 1.5
type_text "$PW"
tap_hid 0x28 0
sleep 1.5
shot "01b-sigillum-enrol-pin.png"
type_text "4711"
tap_hid 0x28 0
wait $E_PID 2>/dev/null || true
ENROL_RC=$(cat "$LOGS/enrol.rc" 2>/dev/null || echo 99)
if [ "$ENROL_RC" = "0" ] && grep -q "^enrol: KeyEnrolled" "$LOGS/enrol.log"; then
    ok_step "enrol_key_gui" "EnrolKey for veutest via org.atrium.curia + sigillum-ui succeeded"
else
    fail_step "enrol_key_gui" "EnrolKey failed (rc=$ENROL_RC): $(tr '\n' ' ' < "$LOGS/enrol.log")"
fi

# 4. Persistence permissions & ListKeys user isolation
KF=/var/db/sigillum/keys/veutest.json
STAT_K=$(stat -f '%Sp %Su' "$KF" 2>/dev/null || echo missing)
LIST_OK=$(su -m _curia -c "timeout 20 $W/sigillum-probe list-keys veutest" 2>&1 || true)
LIST_DENY=$(su -m _curia_bob -c "timeout 20 $W/sigillum-probe list-keys veutest" 2>&1 || true)
if [ "$STAT_K" = "-rw------- _sigillum" ] && echo "$LIST_OK" | grep -q "Desk YubiKey" && echo "$LIST_DENY" | grep -q "Denied"; then
    ok_step "list_keys_and_isolation" "veutest.json 0600 _sigillum; list-keys shows Desk YubiKey; bob Denied"
else
    fail_step "list_keys_and_isolation" "stat='$STAT_K' list='$LIST_OK' deny='$LIST_DENY'"
fi
CRED_HEX=$(printf '%s\n' "$LIST_OK" | sed -n 's/^key cred=\([0-9a-f]*\) .*/\1/p' | head -1)
SC_BEFORE=$(grep -o '"sign_count":[0-9]*' "$KF" 2>/dev/null | head -1)

# 5. Lock screen: vestibulum --lock veutest -> "Use a security key" -> sigillum-ui Verify -> unlock!
su -m _ostiarius -c 'printf "veutest\n" > /atrium/sockets/ostiarius/active-session && printf "veutest\n" > /atrium/sockets/ostiarius/session-locked'
(
    su -m _login -c "timeout 90 env FRESCO_SOCK=/atrium/sockets/fresco/fresco.sock OSTIARIUS_SOCK=/atrium/sockets/ostiarius/ostiarius.sock $W/vestibulum --lock veutest" > "$LOGS/vestibulum.log" 2>&1
    echo $? > "$LOGS/vestibulum.rc"
) </dev/null &
V_PID=$!
sleep 2.5
shot "02-vestibulum-lock.png"
# "Use a security key" button in vestibulum is centered at x=640, y=434 (FORM_Y=180, top=416).
click_at 640 434
sleep 2
shot "03-sigillum-verify-sheet.png"
# On Verify sheet with key=true, row 0 is "Use your passcode" and row 1 is "Use I3 soft key": Down + Enter selects the key -> PIN stage -> 4711 + Enter.
tap_hid 0x51 0
tap_hid 0x28 0
sleep 1.5
shot "03b-sigillum-verify-pin.png"
type_text "4711"
tap_hid 0x28 0
wait $V_PID 2>/dev/null || true
V_RC=$(cat "$LOGS/vestibulum.rc" 2>/dev/null || echo 99)
LOCK_AFTER=$(cat /atrium/sockets/ostiarius/session-locked 2>/dev/null || echo ERR)
SC_AFTER=$(grep -o '"sign_count":[0-9]*' "$KF" 2>/dev/null | head -1)
if [ "$V_RC" = "0" ] && [ -z "$LOCK_AFTER" ] && [ "$SC_AFTER" != "$SC_BEFORE" ]; then
    ok_step "lock_screen_key_unlock" "vestibulum --lock exited 0, session-locked cleared, $SC_BEFORE -> $SC_AFTER"
else
    fail_step "lock_screen_key_unlock" "rc=$V_RC lock='$LOCK_AFTER' before='$SC_BEFORE' after='$SC_AFTER' log=$(tr '\n' ' ' < "$LOGS/vestibulum.log")"
fi

# 6. Curia Devices page screenshot showing enrolled Security Key
(
    su -m _curia -c "timeout 30 env USER=veutest FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock SIGILLUM_SOCKET=/atrium/sockets/sigillum/sigillumd.sock CURIA_SIZE=1280x720 CURIA_SECS=10 $W/curia" > "$LOGS/curia.log" 2>&1
    echo $? > "$LOGS/curia.rc"
) </dev/null &
C_PID=$!
sleep 2.5
# Sidebar row 4 ("Devices"): HEADER_BAR_H=38 + space::SM=12 + 4*36 = 194..228 -> y=211, x=90.
click_at 90 211
sleep 2.5
shot "04-curia-devices-keys.png"
wait $C_PID 2>/dev/null || true
C_RC=$(cat "$LOGS/curia.rc" 2>/dev/null || echo 99)
if [ "$C_RC" = "0" ] && [ -s "$SHOTS/04-curia-devices-keys.png" ]; then
    ok_step "curia_devices_screenshot" "Curia rendered Devices page cleanly (rc=0, screenshot captured)"
else
    fail_step "curia_devices_screenshot" "Curia failed (rc=$C_RC): $(tr '\n' ' ' < "$LOGS/curia.log")"
fi

# 7. RemoveKey via graphical sigillum-ui passcode confirmation
if [ -n "$CRED_HEX" ]; then
    (
        su -m _curia -c "timeout 60 $W/sigillum-probe remove-key veutest $CRED_HEX" > "$LOGS/remove.log" 2>&1
        echo $? > "$LOGS/remove.rc"
    ) </dev/null &
    R_PID=$!
    sleep 2.5
    shot "05-sigillum-remove-sheet.png"
    # RemoveKey starts in Choose stage (row 0 = "Remove with passcode"): Enter -> Passcode stage -> passcode + Enter.
    tap_hid 0x28 0
    sleep 1.5
    type_text "$PW"
    tap_hid 0x28 0
    wait $R_PID 2>/dev/null || true
    REM_RC=$(cat "$LOGS/remove.rc" 2>/dev/null || echo 99)
    LIST_AFTER=$(su -m _curia -c "timeout 20 $W/sigillum-probe list-keys veutest" 2>&1 || true)
    if [ "$REM_RC" = "0" ] && grep -q "^remove-key: KeyRemoved" "$LOGS/remove.log" && echo "$LIST_AFTER" | grep -q "^list-keys: count=0"; then
        ok_step "remove_key_gui" "RemoveKey confirmed by PAM passcode on sigillum-ui; ListKeys now empty"
    else
        fail_step "remove_key_gui" "rc=$REM_RC list_after='$LIST_AFTER' log=$(tr '\n' ' ' < "$LOGS/remove.log")"
    fi
else
    fail_step "remove_key_gui" "no cred hex extracted from list-keys"
fi

# Pack screenshots and logs to vtbd2
pkill -x frescod 2>/dev/null || true
tar -cf /dev/vtbd2 -C "$W" shots logs results.tsv 2>/dev/null || true
sync
exit $FAIL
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

# Build STAGE_TAR and blank 32 MiB EVIDENCE_RAW
with tempfile.TemporaryDirectory(prefix="lock-e2e-stage-") as td:
    os.makedirs(os.path.join(td, "fonts"), exist_ok=True)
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
        drv = os.path.join(td, "run-e2e.sh")
        with open(drv, "w") as f:
            f.write(GUEST_DRIVER)
        os.chmod(drv, 0o755)
        tf.add(drv, arcname="run-e2e.sh")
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
    cmd = [VAAHANA, "run", "--kernel", UEFI, "--mem", "4G", "--smp", "4",
           "--disk", RUN_RAW, "--disk", STAGE_TAR, "--disk", EVIDENCE_RAW]
    with open(SERIAL_LOG, "wb") as logf:
        proc = subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        reader = SerialReader(proc, logf)
        _, p = reader.wait_for(rb"login:", 300)
        proc.stdin.write(b"root\r")
        proc.stdin.flush()
        reader.wait_for(rb"root@.*#", 60, start_pos=p)

        send_cmd(proc, reader, "rm -rf /opt/lock-e2e && install -d -m 0755 /opt/lock-e2e", "MKD", 30)
        st = send_cmd(proc, reader, "tar xf /dev/vtbd1 -C /opt/lock-e2e; echo stage_rc=$?", "STG", 120)
        if "stage_rc=0" not in st:
            raise RuntimeError(f"stage extract failed: {st}")
        send_cmd(proc, reader, "sh /opt/lock-e2e/run-e2e.sh; echo E2E_DONE=$?", "E2E", 360)

        proc.stdin.write(b"shutdown -p now\r")
        proc.stdin.flush()
        poweroff_rc = proc.wait(timeout=180)

    # Extract EVIDENCE_RAW tar contents before unlinking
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
    for p_rm in (RUN_RAW, STAGE_TAR, EVIDENCE_RAW):
        if os.path.exists(p_rm):
            os.unlink(p_rm)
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
