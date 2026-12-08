#!/bin/sh
# Live FreeBSD E2E gate for the interactive Fabrica source-rebuild loop:
#   opifex-sheetd (_opifexsheet 65042)
#     -> real headless frescod (USE_REAL_FRESCOD=1, default) OR
#        fresco_sheet_harness (USE_REAL_FRESCOD=0)
#     -> opifexd (Request::RebuildSourceApproved, root, OPIFEX_FABRICA_*)
#     -> opifex-fetch --dir <mirror> (Phase 1 verified archive_sha256 fetch)
#     -> fabrica rebuild-release --jail
#     -> atrium-jaild serve (_fabrica 65058, vnet=new, devfs_ruleset=22, rctl)
#
# Runs on the HOST (boots Vaahana if VM_ALREADY_UP!=1 and shuts it down cleanly
# on EXIT/INT/TERM; refuses to touch or stop an already-running Vaahana VM):
#
#   ARCH=amd64 sh scripts/vm-fabrica-sheet-check.sh [out-dir]
#   ARCH=amd64 USE_REAL_FRESCOD=0 sh scripts/vm-fabrica-sheet-check.sh
#
# Optional overrides:
#   USE_REAL_FRESCOD=1|0         1 (default): real headless frescod + PNG capture;
#                                0: fresco_sheet_harness wire-protocol harness.
#   VM_ALREADY_UP=1              Use an already-running FreeBSD VM without
#                                booting or stopping it (e.g. Hostkey wrapper).
#
# Reference: docs/spec/fabrica.md §5.2, §6, §8.1; docs/spec/opifex.md §7.1, §10.5.
set -u

ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/scratch/fabrica-sheet}
. "$ROOT/scripts/lib/gate.sh"
gate_begin fabrica-sheet 28

export ARCH=${ARCH:-amd64}
export MEM=${MEM:-2G}
export SMP=${SMP:-2}
export VSSH_CONNECT_TIMEOUT=${VSSH_CONNECT_TIMEOUT:-30}
VM_SSH_PORT=${VM_SSH_PORT:-2222}
VM_ALREADY_UP=${VM_ALREADY_UP:-0}
USE_REAL_FRESCOD=${USE_REAL_FRESCOD:-1}
WX=${WX:-0}
WY=${WY:-0}
FRESCOD_HEADLESS_OUTPUTS=${FRESCOD_HEADLESS_OUTPUTS:-800x600}
FRESCOD_TOKEN_LIFE_MS=${FRESCOD_TOKEN_LIFE_MS:-15000}

case "$VM_ALREADY_UP" in
    0|1) ;;
    *) gate_abort "unsupported VM_ALREADY_UP=$VM_ALREADY_UP (expected 0 or 1)" ;;
esac
case "$USE_REAL_FRESCOD" in
    0|1) ;;
    *) gate_abort "unsupported USE_REAL_FRESCOD=$USE_REAL_FRESCOD (expected 0 or 1)" ;;
esac

# Source cloud-vm.sh env without polluting positional parameters.
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --

case "$ARCH" in
    amd64)
        LAYER_ARCH=amd64
        ;;
    aarch64)
        LAYER_ARCH=aarch64
        ;;
    *)
        gate_abort "unsupported ARCH=$ARCH (expected amd64 or aarch64)"
        ;;
esac

SSH_OPTS="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=$VSSH_CONNECT_TIMEOUT"
V() { "$ROOT/scripts/vssh" "$@"; }

PORT_TGT=${CARGO_TARGET_DIR:-$ROOT/portcullis/target}
SHEET_TGT=${CARGO_TARGET_DIR:-$ROOT/opifex-sheet/target}
FRESCOD_TGT=${CARGO_TARGET_DIR:-$ROOT/frescod/target}

B="/var/tmp/fabrica-sheet"
JAILD_DIR="$B/jaild"
JAILD_SOCK="$JAILD_DIR/jaild.sock"
JAILD_STATE="$JAILD_DIR/jaild.state.toml"
JAILD_PID="$JAILD_DIR/jaild.pid"
MIRROR="$B/mirror"
RUN_DIR="$B/run"
OPIFEX_SOCK="$RUN_DIR/opifex.sock"
FRESCO_SOCK="$RUN_DIR/fresco.sock"
ACT_SOCK="$RUN_DIR/activation.sock"
CTRL_SOCK="$RUN_DIR/control.sock"
INJECT_SOCK="$RUN_DIR/inject.sock"
WM_SOCK="$RUN_DIR/wm.sock"
SHEET_DIR="$B/sheet"
SHEET_SOCK="$SHEET_DIR/sheet.sock"

VM_BOOTED=0
GUEST_STAGED=0
CLEANED=0
LOCK_BAK=""

cleanup() {
    [ "$CLEANED" = 1 ] && return 0
    CLEANED=1
    if [ -n "$LOCK_BAK" ] && [ -f "$LOCK_BAK" ]; then
        cp "$LOCK_BAK" "$ROOT/opifex-sheet/Cargo.lock" 2>/dev/null || true
        rm -f "$LOCK_BAK" 2>/dev/null || true
        LOCK_BAK=""
    fi
    if [ "$GUEST_STAGED" = 1 ]; then
        V "env B='$B' JAILD_PID='$JAILD_PID' RUN_DIR='$RUN_DIR' SHEET_DIR='$SHEET_DIR' sh -s" <<'GUEST_CLEANUP' >/dev/null 2>&1 || true
for pf in "$SHEET_DIR/sheetd.pid" "$RUN_DIR/frescod.pid" "$RUN_DIR/harness.pid" "$RUN_DIR/opifexd.pid" "$JAILD_PID"; do
    if [ -s "$pf" ]; then
        pid=$(cat "$pf" 2>/dev/null || true)
        if [ -n "$pid" ]; then
            kill "$pid" 2>/dev/null || true
            sleep 0.2
            kill -9 "$pid" 2>/dev/null || true
        fi
    fi
done
pkill -x opifex-sheetd 2>/dev/null || true
pkill -x frescod 2>/dev/null || true
pkill -x fresco_sheet_harness 2>/dev/null || true
pkill -x opifexd 2>/dev/null || true
for j in $(jls -N name 2>/dev/null | grep '^system-fabrica-' || true); do
    jail -r "$j" 2>/dev/null || true
    rctl -r "jail:$j" 2>/dev/null || true
done
for mp in $(mount | awk '$3 ~ /^\/var\/db\/atrium\/fabrica\// {print $3}' | sort -r); do
    umount -f "$mp" 2>/dev/null || true
done
for r in $(rctl 2>/dev/null | awk -F: '$1 == "jail" && $2 ~ /^system-fabrica-/ {print $2}' | sort -u); do
    rctl -r "jail:$r" 2>/dev/null || true
done
for app in org.atrium.fabricasheet org.atrium.fabricadiv org.atrium.fabricanosrc dev.local.org.atrium.fabricadiv; do
    OPIFEX_SOCKET=/nonexistent /usr/local/bin/opifex uninstall "$app" >/dev/null 2>&1 || true
    rm -rf "/var/lib/atrium/apps/$app"
done
/usr/local/bin/opifex layer remove c-dev@1 >/dev/null 2>&1 || true
rm -rf "$B" /var/db/atrium/fabrica /var/db/atrium/opifex
GUEST_CLEANUP
    fi
    if [ "$VM_BOOTED" = 1 ] \
        && [ -f "$VMDIR/vaahana.pid" ] \
        && kill -0 "$(cat "$VMDIR/vaahana.pid" 2>/dev/null || true)" 2>/dev/null; then
        ARCH="$ARCH" sh "$ROOT/scripts/cloud-vm.sh" down >/dev/null 2>&1 || true
    fi
}

on_exit() {
    rc=$?
    trap - EXIT INT TERM
    cleanup
    exit "$rc"
}

on_int() {
    trap - EXIT INT TERM
    cleanup
    exit 130
}

on_term() {
    trap - EXIT INT TERM
    cleanup
    exit 143
}

trap on_exit EXIT
trap on_int INT
trap on_term TERM

host_sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

stage_file() {
    src=$1
    dst=$2
    want=$(host_sha256_file "$src")
    # shellcheck disable=SC2086
    scp -q $SSH_OPTS -P "$VM_SSH_PORT" "$src" "root@localhost:$dst" || gate_abort "scp failed: $src -> $dst"
    got=$(V "sha256 -q '$dst'" 2>/dev/null | tr -d '\r\n')
    [ "$want" = "$got" ] || gate_abort "sha256 mismatch staging $src (want $want got $got)"
}

ctrl_cmd() {
    V "printf '%s\n' '$1' | nc -N -U '$CTRL_SOCK'" 2>/dev/null | tr -d '\r\n'
}

inj() {
    V "printf '%s\n' $(printf "'%s' " "$@") | nc -N -U '$INJECT_SOCK'" >/dev/null
}

press_xy() {
    case "${1:-}:${2:-}" in
        ''|*:|:*|*[!0-9:]*) return 1 ;;
    esac
    inj "MOVE $(($1 + WX)) $(($2 + WY))" "BTN 1 1" "BTN 1 0"
}

verify_png_file() {
    f=$1
    [ -s "$f" ] || return 1
    python3 - "$f" <<'PY'
import struct, sys
with open(sys.argv[1], "rb") as fh:
    data = fh.read(32)
if len(data) < 24 or data[:8] != b"\x89PNG\r\n\x1a\n" or data[12:16] != b"IHDR":
    sys.exit(1)
w, h = struct.unpack(">II", data[16:24])
if w < 64 or h < 64:
    sys.exit(1)
PY
}

capture_png() {
    src=$1
    dst=$2
    mkdir -p "$(dirname "$dst")" || return 1
    rm -f "$dst"
    # shellcheck disable=SC2086
    scp -q $SSH_OPTS -P "$VM_SSH_PORT" "root@localhost:$src" "$dst" || return 1
    verify_png_file "$dst"
}

png_saved_count() {
    cur=$(V "c=\$(grep -c 'start-trace frescod png-saved' '$B/frescod.log' 2>/dev/null || true); printf '%s\n' \"\${c:-0}\"" 2>/dev/null | tr -d ' \r\n')
    case "$cur" in
        ''|*[!0-9]*) echo 0 ;;
        *) echo "$cur" ;;
    esac
}

wait_frescod_sheet_ready() {
    app_id=$1
    prev_png=$2
    i=0
    while [ "$i" -lt 120 ]; do
        ready=$(V "c=\$(grep -c 'start-trace frescod png-saved' '$B/frescod.log' 2>/dev/null || true); c=\${c:-0}; \
            if grep -q 'asking about $app_id ' '$B/sheet.log' 2>/dev/null \
            && test -s '$B/screen.png' \
            && [ \"\$c\" -gt '$prev_png' ]; then \
                echo yes; else echo no; fi" 2>/dev/null | tr -d '\r\n')
        if [ "$ready" = "yes" ]; then
            return 0
        fi
        sleep 0.5
        i=$((i + 1))
    done
    return 1
}

wait_sheet_ready() {
    app_id=$1
    win_id=$2
    i=0
    while [ "$i" -lt 100 ]; do
        ready=$(V "grep -q 'asking about $app_id ' '$B/sheet.log' 2>/dev/null \
            && grep -q 'HARNESS window_guard id=$win_id rect=[0-9]' '$B/harness.log' 2>/dev/null \
            && grep -q 'HARNESS frame_end window=$win_id ' '$B/harness.log' 2>/dev/null \
            && echo yes || echo no" 2>/dev/null | tr -d '\r\n')
        if [ "$ready" = "yes" ]; then
            # Allow opifex-sheetd one poll cycle to transition PageInput::Draining -> Ready.
            sleep 0.25
            return 0
        fi
        sleep 0.2
        i=$((i + 1))
    done
    return 1
}

wait_answer() {
    ans_file=$1
    max_iters=$2
    i=0
    while [ "$i" -lt "$max_iters" ]; do
        if V "test -s '$ans_file'" >/dev/null 2>&1; then
            V "cat '$ans_file'" 2>/dev/null | tr -d '\r'
            return 0
        fi
        sleep 1
        i=$((i + 1))
    done
    echo "TIMEOUT"
    return 1
}

echo "=== 0. Host cross-build ($TARGET, USE_REAL_FRESCOD=$USE_REAL_FRESCOD), VM boot, and SHA-256 staging"
(
    cd "$ROOT/portcullis" && \
    RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --locked -q ${CARGO_OFFLINE:+--offline} --release --target "$TARGET" \
        -p jaild -p fabrica -p opifex \
        --bin atrium-jaild --bin fabrica --bin opifex --bin opifexd \
        --bin opifex-check --bin opifex-fetch
) || gate_abort "portcullis cross-build failed for $TARGET"
LOCK_BAK=$(mktemp) || gate_abort "mktemp failed for Cargo.lock backup"
cp "$ROOT/opifex-sheet/Cargo.lock" "$LOCK_BAK" || gate_abort "failed to back up opifex-sheet/Cargo.lock"
if [ "$USE_REAL_FRESCOD" = 1 ]; then
    (
        cd "$ROOT/opifex-sheet" && \
        RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q ${CARGO_OFFLINE:+--offline} --release --target "$TARGET" \
            --bin opifex-sheetd
    )
    SHEET_BUILD_RC=$?
else
    (
        cd "$ROOT/opifex-sheet" && \
        RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q ${CARGO_OFFLINE:+--offline} --release --target "$TARGET" \
            --bin opifex-sheetd --example fresco_sheet_harness
    )
    SHEET_BUILD_RC=$?
fi
cp "$LOCK_BAK" "$ROOT/opifex-sheet/Cargo.lock"
rm -f "$LOCK_BAK"
LOCK_BAK=""
[ "$SHEET_BUILD_RC" -eq 0 ] || gate_abort "opifex-sheet cross-build failed for $TARGET"
if [ "$USE_REAL_FRESCOD" = 1 ]; then
    (
        cd "$ROOT/frescod" && \
        RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --locked -q ${CARGO_OFFLINE:+--offline} --release --target "$TARGET" --bin frescod
    ) || gate_abort "frescod cross-build failed for $TARGET"
    mkdir -p "$OUT" || gate_abort "mkdir failed for OUT=$OUT"
    ok "cross-built portcullis (6 bins), opifex-sheetd, and real frescod ($TARGET)"
else
    ok "cross-built portcullis (6 bins) and opifex-sheet (opifex-sheetd + fresco_sheet_harness) ($TARGET)"
fi

if [ "$VM_ALREADY_UP" = 1 ]; then
    V "true" >/dev/null 2>&1 || gate_abort "VM_ALREADY_UP=1 set, but FreeBSD VM is unreachable via vssh"
else
    if [ -f "$VMDIR/vaahana.pid" ] && kill -0 "$(cat "$VMDIR/vaahana.pid" 2>/dev/null || true)" 2>/dev/null; then
        gate_abort "another Vaahana VM is already running in $VMDIR; refusing to take over or stop it"
    fi
    if VSSH_CONNECT_TIMEOUT=3 V "true" >/dev/null 2>&1; then
        gate_abort "another VM is already listening on localhost:$VM_SSH_PORT; refusing to take over or stop it (set VM_ALREADY_UP=1 to target it intentionally)"
    fi
    VM_BOOTED=1
    ARCH="$ARCH" MEM="$MEM" SMP="$SMP" sh "$ROOT/scripts/cloud-vm.sh" up >/dev/null \
        || gate_abort "failed to boot FreeBSD Vaahana VM ($ARCH)"
fi

V "pkill -x opifex-sheetd 2>/dev/null || true; pkill -x frescod 2>/dev/null || true; pkill -x fresco_sheet_harness 2>/dev/null || true; pkill -x opifexd 2>/dev/null || true; \
   if [ -s '$JAILD_PID' ]; then kill \"\$(cat '$JAILD_PID')\" 2>/dev/null || true; sleep 0.5; fi; \
   rm -rf '$B' /var/db/atrium/opifex /var/db/atrium/fabrica; \
   install -d -m 0755 -o root -g wheel '$B' '$MIRROR' '$RUN_DIR' '$B/bin' '$B/stage'; \
   install -d -m 0700 -o root -g wheel '$JAILD_DIR' '$B/keys'" \
    || gate_abort "failed to prepare guest staging directories"
GUEST_STAGED=1

for bin in atrium-jaild fabrica opifex opifexd opifex-check opifex-fetch; do
    stage_file "$PORT_TGT/$TARGET/release/$bin" "$B/stage/$bin"
done
stage_file "$SHEET_TGT/$TARGET/release/opifex-sheetd" "$B/stage/opifex-sheetd"
if [ "$USE_REAL_FRESCOD" = 1 ]; then
    stage_file "$FRESCOD_TGT/$TARGET/release/frescod" "$B/stage/frescod"
    stage_file "$ROOT/fonts/ibm-plex/IBMPlexSans.ttf" "$B/stage/IBMPlexSans.ttf"
    stage_file "$ROOT/fonts/phosphor/Phosphor.ttf" "$B/stage/Phosphor.ttf"
else
    stage_file "$SHEET_TGT/$TARGET/release/examples/fresco_sheet_harness" "$B/stage/fresco_sheet_harness"
fi
stage_file "$ROOT/etc/atrium.devfs.rules" "$B/stage/atrium.devfs.rules"
stage_file "$ROOT/etc/jaild.policy.toml" "$B/stage/jaild.policy.toml"
if [ "$USE_REAL_FRESCOD" = 1 ]; then
    ok "staged all 8 FreeBSD binaries + IBM Plex/Phosphor fonts + devfs rules + jaild policy (sha256 verified)"
else
    ok "staged all 8 FreeBSD binaries + devfs rules + jaild policy (sha256 verified)"
fi

echo "=== 1. Guest prerequisites, live atrium-jaild serve, and signed c-dev@1 layer"
V "env B='$B' JAILD_DIR='$JAILD_DIR' JAILD_SOCK='$JAILD_SOCK' JAILD_STATE='$JAILD_STATE' JAILD_PID='$JAILD_PID' LAYER_ARCH='$LAYER_ARCH' USE_REAL_FRESCOD='$USE_REAL_FRESCOD' sh -s" <<'GUEST_SETUP' || gate_abort "guest setup failed"
set -e
install -d -m 0755 -o root -g wheel /usr/local/bin /usr/local/sbin /usr/local/libexec
install -m 0755 -o root -g wheel "$B/stage/atrium-jaild" /usr/local/bin/atrium-jaild
install -m 0755 -o root -g wheel "$B/stage/fabrica" /usr/local/bin/fabrica
install -m 0755 -o root -g wheel "$B/stage/opifex" /usr/local/bin/opifex
install -m 0755 -o root -g wheel "$B/stage/opifex-fetch" /usr/local/bin/opifex-fetch
install -m 0755 -o root -g wheel "$B/stage/opifex-sheetd" /usr/local/bin/opifex-sheetd
install -m 0755 -o root -g wheel "$B/stage/opifexd" /usr/local/sbin/opifexd
install -m 0755 -o root -g wheel "$B/stage/opifex-check" /usr/local/libexec/opifex-check
if [ "$USE_REAL_FRESCOD" = 1 ]; then
    install -m 0755 -o root -g wheel "$B/stage/frescod" "$B/bin/frescod"
    install -d -m 0755 -o root -g wheel /usr/local/share/fonts/ibm-plex
    install -m 0644 -o root -g wheel "$B/stage/IBMPlexSans.ttf" /usr/local/share/fonts/ibm-plex/IBMPlexSans.ttf
    install -m 0644 -o root -g wheel "$B/stage/Phosphor.ttf" /usr/local/share/fonts/ibm-plex/Phosphor.ttf
else
    install -m 0755 -o root -g wheel "$B/stage/fresco_sheet_harness" "$B/bin/fresco_sheet_harness"
fi

# Ensure system/user accounts exist with canonical Atrium UIDs.
pw groupshow _fabrica >/dev/null 2>&1 || pw groupadd _fabrica -g 65058
pw usershow _fabrica >/dev/null 2>&1 || pw useradd _fabrica -u 65058 -g 65058 -d /nonexistent -s /usr/sbin/nologin -c "Fabrica build jail"
id _opifex >/dev/null 2>&1 || pw useradd _opifex -u 65041 -d /nonexistent -s /usr/sbin/nologin -c "Opifex worker"
id _opifexsheet >/dev/null 2>&1 || pw useradd _opifexsheet -u 65042 -d /nonexistent -s /usr/sbin/nologin -c "Opifex install sheet"
id alice >/dev/null 2>&1 || pw useradd alice -u 1011 -m -d /home/alice -s /bin/sh
id bob >/dev/null 2>&1 || pw useradd bob -u 1012 -m -d /home/bob -s /bin/sh

# Load stock defaults + etc/atrium.devfs.rules (do not run rc.subr under set -e).
set +e
. /etc/rc.subr
load_rc_config devfs
devfs_rulesets_from_file /etc/defaults/devfs.rules
rc_def=$?
devfs_rulesets_from_file "$B/stage/atrium.devfs.rules"
rc_atr=$?
set -e
[ "$rc_def" -eq 0 ] && [ "$rc_atr" -eq 0 ]

# Ephemeral guest-only policy copy enabling live rctl + reap (repo policy untouched).
cp "$B/stage/jaild.policy.toml" "$B/guest-jaild.policy.toml"
printf '\n[resource_control]\nallow_rctl = true\nallow_reap = true\n' >> "$B/guest-jaild.policy.toml"

# Start REAL LIVE atrium-jaild serve (dry_run=false) on 0700 root socket dir.
daemon -f -p "$JAILD_PID" -o "$B/jaild.log" env RUST_LOG=info \
    /usr/local/bin/atrium-jaild serve \
    --policy "$B/guest-jaild.policy.toml" \
    --socket "$JAILD_SOCK" \
    --state "$JAILD_STATE"

i=0
while [ "$i" -lt 50 ] && [ ! -S "$JAILD_SOCK" ]; do
    sleep 0.2
    i=$((i + 1))
done
test -S "$JAILD_SOCK"

# Build, sign, and install c-dev@1 toolchain layer invoking real /usr/bin/cc.
rm -rf "$B/c-dev-stage" "$B/layer-keys"
install -d -m 0755 "$B/c-dev-stage/bin"
install -d -m 0700 "$B/layer-keys"
openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt -out "$B/layer-keys/layer.key"
chmod 0600 "$B/layer-keys/layer.key"
openssl ec -in "$B/layer-keys/layer.key" -pubout -out "$B/layer-keys/layer.pem" 2>/dev/null

cat > "$B/c-dev-stage/bin/cmake" <<'CMAKE'
#!/bin/sh
set -eu
mode=""
src_dir=""
build_dir=""
prefix=""
c_flags=""
ld_flags=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --build) mode="build"; shift; build_dir="$1"; shift ;;
        --install) mode="install"; shift; build_dir="$1"; shift ;;
        --prefix) shift; prefix="$1"; shift ;;
        --parallel) shift; shift ;;
        -G) shift; shift ;;
        -S) mode="configure"; shift; src_dir="$1"; shift ;;
        -B) shift; build_dir="$1"; shift ;;
        -DCMAKE_C_FLAGS=*) c_flags="${1#-DCMAKE_C_FLAGS=}"; shift ;;
        -DCMAKE_EXE_LINKER_FLAGS=*) ld_flags="${1#-DCMAKE_EXE_LINKER_FLAGS=}"; shift ;;
        *) shift ;;
    esac
done
if [ "$mode" = "configure" ]; then
    mkdir -p "$build_dir"
    {
        printf 'SRC_DIR=%s\n' "$src_dir"
        printf 'C_FLAGS=%s\n' "${c_flags:-${CFLAGS:-}}"
        printf 'LD_FLAGS=%s\n' "${ld_flags:-${LDFLAGS:-}}"
    } > "$build_dir/fabrica-cmake.cfg"
    printf '# generated by fabrica test cmake driver\n' > "$build_dir/cmake_install.cmake"
    exit 0
fi
if [ "$mode" = "build" ]; then
    src_dir=$(sed -n 's/^SRC_DIR=//p' "$build_dir/fabrica-cmake.cfg")
    c_flags=$(sed -n 's/^C_FLAGS=//p' "$build_dir/fabrica-cmake.cfg")
    ld_flags=$(sed -n 's/^LD_FLAGS=//p' "$build_dir/fabrica-cmake.cfg")
    bin_name=$(sed -n 's/^FABRICA_BIN=//p' "$src_dir/CMakeLists.txt")
    src_file=$(sed -n 's/^FABRICA_SRC=//p' "$src_dir/CMakeLists.txt")
    # shellcheck disable=SC2086
    /usr/bin/cc -I"$build_dir" $c_flags $ld_flags -o "$build_dir/$bin_name" "$src_dir/$src_file"
    exit 0
fi
if [ "$mode" = "install" ]; then
    src_dir=$(sed -n 's/^SRC_DIR=//p' "$build_dir/fabrica-cmake.cfg")
    bin_name=$(sed -n 's/^FABRICA_BIN=//p' "$src_dir/CMakeLists.txt")
    mkdir -p "$prefix/bin"
    cp "$build_dir/$bin_name" "$prefix/bin/$bin_name"
    chmod 0755 "$prefix/bin/$bin_name"
    exit 0
fi
echo "unsupported cmake invocation" >&2
exit 2
CMAKE
chmod 0755 "$B/c-dev-stage/bin/cmake"

cat > "$B/c-dev.toml" <<TOML
kind = "layer"

[layer]
name = "c-dev"
version = "1"
arch = "$LAYER_ARCH"
mount = "/atrium/toolchains/c-dev"
path = ["bin"]
summary = "Signed C/CMake test layer for Fabrica live sheet E2E gate"
TOML

/usr/local/bin/opifex layer pack "$B/c-dev-stage" --manifest "$B/c-dev.toml" --sign "$B/layer-keys/layer.key" >/dev/null
/usr/local/bin/opifex layer remove c-dev@1 >/dev/null 2>&1 || true
/usr/local/bin/opifex layer install "$B/c-dev-stage" --keys "$B/layer-keys" --arch "$LAYER_ARCH" >/dev/null
GUEST_SETUP

RACCT_EN=$(V "sysctl -n kern.racct.enable 2>/dev/null" | tr -d '\r\n')
check "guest kernel has kern.racct.enable=1" "1" "$RACCT_EN"

DEVFS22_OK=$(V "out=\$(devfs rule -s 22 show 2>/dev/null); echo \"\$out\" | grep -q 'include 1' && echo \"\$out\" | grep -q 'include 2' && echo \"\$out\" | grep -q 'include 3' && echo yes || echo no" | tr -d '\r\n')
check "devfs ruleset 22 loaded from etc/atrium.devfs.rules and non-empty" "yes" "$DEVFS22_OK"

IDS_OK=$(V "printf '%s:%s:%s:%s:%s:%s' \
    \"\$(id -u _fabrica)\" \"\$(id -g _fabrica)\" \
    \"\$(id -u _opifex)\" \"\$(id -u _opifexsheet)\" \
    \"\$(id -u alice)\" \"\$(id -u bob)\"" | tr -d '\r\n')
check "canonical accounts exist (_fabrica 65058:65058, _opifex 65041, _opifexsheet 65042, alice 1011, bob 1012)" \
    "65058:65058:65041:65042:1011:1012" "$IDS_OK"

JAILD_LIVE_OK=$(V "test -S '$JAILD_SOCK' && [ \"\$(stat -f '%Lp:%u:%g' '$JAILD_SOCK')\" = '600:0:0' ] && [ \"\$(stat -f '%Lp:%u:%g' '$JAILD_DIR')\" = '700:0:0' ] && grep -q 'dry_run=false' '$B/jaild.log' && echo yes || echo no" | tr -d '\r\n')
check "live atrium-jaild serve running (dry_run=false) on 0700/0600 root socket" "yes" "$JAILD_LIVE_OK"

LAYER_OK=$(V "/usr/local/bin/opifex layer list | grep -q 'c-dev@1' && test -x /var/lib/atrium/layers/c-dev@1/bin/cmake && echo yes || echo no" | tr -d '\r\n')
check "signed c-dev@1 toolchain layer installed into /var/lib/atrium/layers/c-dev@1" "yes" "$LAYER_OK"

echo "=== 2. Build & publish 3 signed catalog apps + mirror + start opifexd, display server, opifex-sheetd"
V "env B='$B' JAILD_SOCK='$JAILD_SOCK' MIRROR='$MIRROR' RUN_DIR='$RUN_DIR' \
    OPIFEX_SOCK='$OPIFEX_SOCK' FRESCO_SOCK='$FRESCO_SOCK' ACT_SOCK='$ACT_SOCK' \
    CTRL_SOCK='$CTRL_SOCK' INJECT_SOCK='$INJECT_SOCK' WM_SOCK='$WM_SOCK' \
    SHEET_DIR='$SHEET_DIR' SHEET_SOCK='$SHEET_SOCK' \
    LAYER_ARCH='$LAYER_ARCH' USE_REAL_FRESCOD='$USE_REAL_FRESCOD' \
    FRESCOD_HEADLESS_OUTPUTS='$FRESCOD_HEADLESS_OUTPUTS' \
    FRESCOD_TOKEN_LIFE_MS='$FRESCOD_TOKEN_LIFE_MS' sh -s" <<'GUEST_CATALOG_AND_DAEMONS' || gate_abort "catalog/daemon setup failed"
set -e
cd "$B"

# 2.1 Disposable P-256 catalog/platform keys + root.toml.
for k in root1 root2 catalog platform; do
    openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt -out "keys/$k.pem"
    chmod 0600 "keys/$k.pem"
    openssl ec -in "keys/$k.pem" -pubout -out "keys/$k.pub" 2>/dev/null
done
{
    echo 'schema = "atrium-catalog-root/1"'
    echo 'name = "Atrium"'
    echo 'version = 1'
    echo 'expires = 4000000000'
    echo 'threshold = 2'
    for k in root1 root2; do
        printf '\n[[key]]\npem = """%s"""\nroles = ["root"]\n' "$(cat "keys/$k.pub")"
    done
    printf '\n[[key]]\npem = """%s"""\nroles = ["catalog"]\n' "$(cat keys/catalog.pub)"
    printf '\n[[key]]\npem = """%s"""\nroles = ["platform"]\nprefixes = ["org.atrium."]\nkinds = ["app"]\n' "$(cat keys/platform.pub)"
} > root.toml

mkdir -p cat /etc/atrium/opifex
cp root.toml cat/root.toml
cp root.toml /etc/atrium/opifex/root.toml
/usr/local/bin/opifex catalog root-sign cat --key keys/root1.pem --pub keys/root1.pub >/dev/null
/usr/local/bin/opifex catalog root-sign cat --key keys/root2.pem --pub keys/root2.pub >/dev/null

# Prepare opifex-fetch --dir mirror (0755 root:wheel, NOT directly under /var/tmp).
install -d -m 0755 -o root -g wheel "$MIRROR/mirror.example"

# 2.2 App 1: org.atrium.fabricasheet (honest build + verified archive_sha256 mirror).
mkdir -p src-sheet
cat > src-sheet/main.c <<'C'
#include <stdio.h>
int main(void) {
    printf("fabricasheet-verified file=%s\n", __FILE__);
    return 0;
}
C
cat > src-sheet/CMakeLists.txt <<'CM'
# Fabrica live sheet E2E verified C/CMake fixture
FABRICA_BIN=fabricasheet
FABRICA_SRC=main.c
CM
cat > src-sheet/atrium.toml <<'TOML'
[app]
id = "org.atrium.fabricasheet"
name = "Fabrica Sheet Demo"
version = "1.0.0"
entry = "bin/fabricasheet"
description = "Interactive source rebuild demo app"
TOML

tar --format ustar -czf "$MIRROR/mirror.example/fabricasheet-1.0.0.tar.gz" \
    -C "$B/src-sheet" main.c CMakeLists.txt atrium.toml
chmod 0644 "$MIRROR/mirror.example/fabricasheet-1.0.0.tar.gz"
TAR_SHA1=$(sha256 -q "$MIRROR/mirror.example/fabricasheet-1.0.0.tar.gz")
LOCK_SHA1=$(sha256 -q "$B/src-sheet/CMakeLists.txt")

cat > recipe-sheet.toml <<REC
[package]
id = "org.atrium.fabricasheet"
kind = "app"
version = "1.0.0"
license = "MIT"

[source]
url = "https://mirror.example/fabricasheet-1.0.0.tar.gz"
commit = "1111111111111111111111111111111111111111"
archive_sha256 = "$TAR_SHA1"
lock_sha256 = "$LOCK_SHA1"
source_date_epoch = 1700000000

[toolchain]
layers = ["c-dev@1"]
arch = "$LAYER_ARCH"

[build]
kind = "cmake"
manifest = "atrium.toml"
bins = ["fabricasheet"]

[output]
strip = true
REC

/usr/local/bin/fabrica build "$B/recipe-sheet.toml" \
    --fetch-cmd /usr/local/bin/opifex-fetch \
    --fetch-dir "$MIRROR" \
    --out "$B/out-sheet" \
    --enforce-license \
    --jail \
    --jaild-socket "$JAILD_SOCK" >/dev/null
/usr/local/bin/opifex sign "$B/out-sheet" --key "$B/keys/platform.pem" >/dev/null
/usr/local/bin/opifex archive "$B/out-sheet" "$B/sheet.insula" >/dev/null
/usr/local/bin/fabrica provenance "$B/recipe-sheet.toml" --out "$B/prov-sheet.toml" --enforce-license >/dev/null
/usr/local/bin/opifex catalog add "$B/cat" "$B/out-sheet" \
    --arch "$LAYER_ARCH" \
    --archive "$B/sheet.insula" \
    --url https://mirror.example/sheet.insula \
    --source "$B/prov-sheet.toml" >/dev/null

# 2.3 App 2: org.atrium.fabricadiv (Trojaned published binary vs honest pinned mirror tarball).
mkdir -p src-div-honest src-div-trojan
cat > src-div-honest/main.c <<'C'
#include <stdio.h>
int main(void) {
    printf("honest-source file=%s\n", __FILE__);
    return 0;
}
C
cat > src-div-honest/CMakeLists.txt <<'CM'
# Fabrica live sheet E2E diverged-rebuild fixture
FABRICA_BIN=fabricadiv
FABRICA_SRC=main.c
CM
cat > src-div-honest/atrium.toml <<'TOML'
[app]
id = "org.atrium.fabricadiv"
name = "Fabrica Diverged Demo"
version = "1.0.0"
entry = "bin/fabricadiv"
description = "Trojaned binary vs honest source demo"
TOML

cp src-div-honest/CMakeLists.txt src-div-honest/atrium.toml src-div-trojan/
cat > src-div-trojan/main.c <<'C'
#include <stdio.h>
int main(void) {
    printf("trojan-binary file=%s\n", __FILE__);
    return 0;
}
C

tar --format ustar -czf "$MIRROR/mirror.example/fabricadiv-1.0.0.tar.gz" \
    -C "$B/src-div-honest" main.c CMakeLists.txt atrium.toml
chmod 0644 "$MIRROR/mirror.example/fabricadiv-1.0.0.tar.gz"
TAR_SHA2=$(sha256 -q "$MIRROR/mirror.example/fabricadiv-1.0.0.tar.gz")
LOCK_SHA2=$(sha256 -q "$B/src-div-honest/CMakeLists.txt")

cat > recipe-div.toml <<REC
[package]
id = "org.atrium.fabricadiv"
kind = "app"
version = "1.0.0"
license = "MIT"

[source]
url = "https://mirror.example/fabricadiv-1.0.0.tar.gz"
commit = "2222222222222222222222222222222222222222"
archive_sha256 = "$TAR_SHA2"
lock_sha256 = "$LOCK_SHA2"
source_date_epoch = 1700000000

[toolchain]
layers = ["c-dev@1"]
arch = "$LAYER_ARCH"

[build]
kind = "cmake"
manifest = "atrium.toml"
bins = ["fabricadiv"]

[output]
strip = true
REC

# Build the PUBLISHED bundle from the TROJANED source, while provenance pins the HONEST tarball.
/usr/local/bin/fabrica build "$B/recipe-div.toml" \
    --source-dir "$B/src-div-trojan" \
    --out "$B/out-div" \
    --enforce-license \
    --jail \
    --jaild-socket "$JAILD_SOCK" >/dev/null
/usr/local/bin/opifex sign "$B/out-div" --key "$B/keys/platform.pem" >/dev/null
/usr/local/bin/opifex archive "$B/out-div" "$B/div.insula" >/dev/null
/usr/local/bin/fabrica provenance "$B/recipe-div.toml" --out "$B/prov-div.toml" --enforce-license >/dev/null
/usr/local/bin/opifex catalog add "$B/cat" "$B/out-div" \
    --arch "$LAYER_ARCH" \
    --archive "$B/div.insula" \
    --url https://mirror.example/div.insula \
    --source "$B/prov-div.toml" >/dev/null

# 2.4 App 3: org.atrium.fabricanosrc (signed catalog app WITHOUT [release.source]).
mkdir -p out-nosrc/bin
cp /bin/echo out-nosrc/bin/fabricanosrc
chmod 0755 out-nosrc/bin/fabricanosrc
cat > out-nosrc/atrium.toml <<'TOML'
[app]
id = "org.atrium.fabricanosrc"
name = "Fabrica No Source"
version = "1.0.0"
entry = "bin/fabricanosrc"
description = "Binary-only catalog app"
TOML
/usr/local/bin/opifex pack "$B/out-nosrc" --sign "$B/keys/platform.pem" >/dev/null
/usr/local/bin/opifex archive "$B/out-nosrc" "$B/nosrc.insula" >/dev/null
/usr/local/bin/opifex catalog add "$B/cat" "$B/out-nosrc" \
    --arch "$LAYER_ARCH" \
    --archive "$B/nosrc.insula" \
    --url https://mirror.example/nosrc.insula >/dev/null

/usr/local/bin/opifex catalog head "$B/cat" --key "$B/keys/catalog.pem" >/dev/null

# Ensure clean app & opifex state before starting production opifexd.
rm -rf /var/db/atrium/opifex \
    /var/lib/atrium/apps/org.atrium.fabricasheet \
    /var/lib/atrium/apps/org.atrium.fabricadiv \
    /var/lib/atrium/apps/dev.local.org.atrium.fabricadiv \
    /var/lib/atrium/apps/org.atrium.fabricanosrc

# 2.5 Start production opifexd as root with OPIFEX_FABRICA_* wired to live jaild + mirror.
daemon -f -p "$RUN_DIR/opifexd.pid" -o "$B/opifexd.log" env \
    OPIFEX_SOCKET="$OPIFEX_SOCK" \
    OPIFEX_ROOT="/var/lib/atrium" \
    OPIFEX_STATE="/var/db/atrium/opifex" \
    OPIFEX_ROOT_TOML="/etc/atrium/opifex/root.toml" \
    OPIFEX_CHECK="/usr/local/libexec/opifex-check" \
    OPIFEX_FABRICA="/usr/local/bin/fabrica" \
    OPIFEX_FABRICA_JAILD_SOCKET="$JAILD_SOCK" \
    OPIFEX_FABRICA_FETCH_CMD="/usr/local/bin/opifex-fetch" \
    OPIFEX_FABRICA_FETCH_DIR="$MIRROR" \
    OPIFEX_FABRICA_TIMEOUT="600" \
    OPIFEX_SHEET_UID="65042" \
    OPIFEX_DAILY="0" \
    PRAECO_SOCKET="none" \
    /usr/local/sbin/opifexd

i=0
while [ "$i" -lt 50 ] && [ ! -S "$OPIFEX_SOCK" ]; do
    sleep 0.2
    i=$((i + 1))
done
test -S "$OPIFEX_SOCK"
OPIFEX_SOCKET="$OPIFEX_SOCK" /usr/local/bin/opifex sync "$B/cat" >/dev/null

# 2.6 Start real headless frescod (default) OR fresco_sheet_harness (USE_REAL_FRESCOD=0).
if [ "$USE_REAL_FRESCOD" = 1 ]; then
    daemon -f -p "$RUN_DIR/frescod.pid" -o "$B/frescod.log" env \
        FRESCOD_SPLIT=0 \
        FRESCOD_RENDERER=compute \
        FRESCOD_HEADLESS_OUTPUTS="$FRESCOD_HEADLESS_OUTPUTS" \
        FRESCOD_HEADLESS_PNG="$B/screen" \
        FRESCOD_SOCK="$FRESCO_SOCK" \
        FRESCOD_WM_SOCK="$WM_SOCK" \
        FRESCOD_INPUT_SOCK="$INJECT_SOCK" \
        FRESCOD_ACTIVATION_SOCK="$ACT_SOCK" \
        FRESCOD_GAMEMODE_SOCK="$RUN_DIR/gamemode.sock" \
        FRESCOD_SEAT="$RUN_DIR/seat" \
        FRESCOD_TACTUS_SOCKET="$RUN_DIR/tactus.sock" \
        FRESCOD_DEV_CAPS=all \
        FRESCOD_INJECT_ACTIVATION=1 \
        FRESCOD_TOKEN_LIFE_MS="$FRESCOD_TOKEN_LIFE_MS" \
        FRESCOD_START_TRACE=1 \
        "$B/bin/frescod" </dev/null

    i=0
    while [ "$i" -lt 180 ] && { [ ! -S "$FRESCO_SOCK" ] || [ ! -S "$ACT_SOCK" ] || [ ! -S "$INJECT_SOCK" ] || [ ! -s "$B/screen.png" ]; }; do
        sleep 1
        i=$((i + 1))
    done
    test -S "$FRESCO_SOCK" && test -S "$ACT_SOCK" && test -S "$INJECT_SOCK" && test -s "$B/screen.png"
    chmod 0666 "$FRESCO_SOCK" "$ACT_SOCK"
    cp "$B/screen.png" "$B/blank.png"
else
    daemon -f -p "$RUN_DIR/harness.pid" -o "$B/harness.log" env \
        FRESCO_SOCKET="$FRESCO_SOCK" \
        ACTIVATION_SOCKET="$ACT_SOCK" \
        CONTROL_SOCKET="$CTRL_SOCK" \
        HARNESS_SHEET_UID="65042" \
        "$B/bin/fresco_sheet_harness"

    i=0
    while [ "$i" -lt 50 ] && { [ ! -S "$FRESCO_SOCK" ] || [ ! -S "$ACT_SOCK" ] || [ ! -S "$CTRL_SOCK" ]; }; do
        sleep 0.2
        i=$((i + 1))
    done
    test -S "$FRESCO_SOCK" && test -S "$ACT_SOCK" && test -S "$CTRL_SOCK"
fi

# 2.7 Start production opifex-sheetd as _opifexsheet (uid 65042).
install -d -m 0755 -o _opifexsheet -g wheel "$SHEET_DIR"
daemon -f -u _opifexsheet -p "$SHEET_DIR/sheetd.pid" -o "$B/sheet.log" env \
    OPIFEX_SHEET_SOCKET="$SHEET_SOCK" \
    OPIFEX_SOCKET="$OPIFEX_SOCK" \
    FRESCO_SOCKET="$FRESCO_SOCK" \
    OPIFEX_SHEET_ACTIVATION="$ACT_SOCK" \
    /usr/local/bin/opifex-sheetd

i=0
while [ "$i" -lt 50 ] && [ ! -S "$SHEET_SOCK" ]; do
    sleep 0.2
    i=$((i + 1))
done
test -S "$SHEET_SOCK"
GUEST_CATALOG_AND_DAEMONS

SYNCED_OK=$(V "/usr/local/bin/opifex catalog list /var/db/atrium/opifex/catalog | grep -Ec '^  org\.atrium\.fabrica'" | tr -d '\r\n')
check "published 3 signed catalog apps (fabricasheet, fabricadiv, fabricanosrc) synced into opifexd" "3" "$SYNCED_OK"

if [ "$USE_REAL_FRESCOD" = 1 ]; then
    FRESCOD_UP=$(V "test -S '$FRESCO_SOCK' && test -S '$ACT_SOCK' && test -S '$INJECT_SOCK' && test -s '$B/screen.png' && test -s '$RUN_DIR/frescod.pid' && kill -0 \"\$(cat '$RUN_DIR/frescod.pid')\" 2>/dev/null && echo yes || echo no" | tr -d '\r\n')
    check "real headless frescod ready on FRESCO/ACTIVATION/INPUT sockets with initial PNG" "yes" "$FRESCOD_UP"
else
    HARNESS_PING=$(ctrl_cmd "PING")
    check "fresco_sheet_harness ready on FRESCO/ACTIVATION/CONTROL sockets" "OK pong" "$HARNESS_PING"
fi

SHEETD_USER=$(V "ps -o user= -p \"\$(cat '$SHEET_DIR/sheetd.pid')\" | tr -d ' \r\n'")
check "production opifex-sheetd running as _opifexsheet (uid 65042)" "_opifexsheet" "$SHEETD_USER"

echo "=== 3. Direct opifexd fail-closed negative controls"
V "printf '%s\n' '{\"op\":\"rebuild_source_approved\",\"id\":\"org.atrium.fabricasheet\",\"manifest_sha256\":\"0000000000000000000000000000000000000000000000000000000000000000\",\"for_uid\":1011}' > '$B/forged-rebuild.json' && chmod 0644 '$B/forged-rebuild.json'"
ALICE_DIRECT=$(V "su -m alice -c 'nc -N -U $OPIFEX_SOCK < $B/forged-rebuild.json'" 2>/dev/null)
check "unprivileged alice (1011) direct RebuildSourceApproved denied (install sheet)" "1" \
    "$(printf '%s\n' "$ALICE_DIRECT" | grep -c 'install sheet')"

ROOT_STALE=$(V "nc -N -U '$OPIFEX_SOCK' < '$B/forged-rebuild.json'" 2>/dev/null)
check "root RebuildSourceApproved with stale manifest_sha256 denied (catalog changed)" "1" \
    "$(printf '%s\n' "$ROOT_STALE" | grep -c 'catalog changed')"

NOSRC_SHA=$(V "printf '%s\n' '{\"op\":\"describe\",\"id\":\"org.atrium.fabricanosrc\",\"for_uid\":1011}' | nc -N -U '$OPIFEX_SOCK' | sed -n 's/.*\"manifest_sha256\":\"\([0-9a-f]\{64\}\)\".*/\1/p'" 2>/dev/null | tr -d '\r\n')
ROOT_NOSRC=$(V "printf '%s\n' '{\"op\":\"rebuild_source_approved\",\"id\":\"org.atrium.fabricanosrc\",\"manifest_sha256\":\"$NOSRC_SHA\",\"for_uid\":1011}' | nc -N -U '$OPIFEX_SOCK'" 2>/dev/null)
check "root RebuildSourceApproved for org.atrium.fabricanosrc denied (source not published)" "1" \
    "$(printf '%s\n' "$ROOT_NOSRC" | grep -c 'source not published')"

echo "=== 4. Interactive 3-row sheet: alice rebuilds org.atrium.fabricasheet (VerifiedMatch)"
JAILD_LINES_BEFORE_MATCH=$(V "wc -l < '$B/jaild.log' | tr -d ' \r\n'")
if [ "$USE_REAL_FRESCOD" = 1 ]; then
    PNG_BEFORE_1=$(png_saved_count)
fi
V "rm -f '$B/ask-match'; daemon -f -o '$B/ask-match' su -m alice -c 'OPIFEX_SHEET_SOCKET=$SHEET_SOCK /usr/local/bin/opifex-sheetd ask org.atrium.fabricasheet'"
if [ "$USE_REAL_FRESCOD" = 1 ]; then
    wait_frescod_sheet_ready "org.atrium.fabricasheet" "$PNG_BEFORE_1" || gate_abort "timed out waiting for fabricasheet sheet on frescod"
else
    wait_sheet_ready "org.atrium.fabricasheet" 1 || gate_abort "timed out waiting for fabricasheet sheet"
fi

SHEET1_LINE=$(V "grep 'asking about org.atrium.fabricasheet ' '$B/sheet.log' | tail -n 1" | tr -d '\r\n')
IX1=$(printf '%s\n' "$SHEET1_LINE" | sed -n 's/.*install=\([0-9]*\),.*/\1/p')
IY1=$(printf '%s\n' "$SHEET1_LINE" | sed -n 's/.*install=[0-9]*,\([0-9]*\).*/\1/p')
RX1=$(printf '%s\n' "$SHEET1_LINE" | sed -n 's/.*rebuild=\([0-9]*\),.*/\1/p')
RY1=$(printf '%s\n' "$SHEET1_LINE" | sed -n 's/.*rebuild=[0-9]*,\([0-9]*\).*/\1/p')
NX1=$(printf '%s\n' "$SHEET1_LINE" | sed -n 's/.*notnow=\([0-9]*\),.*/\1/p')
NY1=$(printf '%s\n' "$SHEET1_LINE" | sed -n 's/.*notnow=[0-9]*,\([0-9]*\).*/\1/p')
if [ -n "$IX1" ] && [ -n "$IY1" ] && [ -n "$RX1" ] && [ -n "$RY1" ] && [ -n "$NX1" ] && [ -n "$NY1" ]; then
    ok "fabricasheet sheet logged 3 rows (install=$IX1,$IY1 rebuild=$RX1,$RY1 notnow=$NX1,$NY1)"
else
    bad "fabricasheet sheet did not log 3 rows: [$SHEET1_LINE]"
fi

if [ "$USE_REAL_FRESCOD" = 1 ]; then
    # Let frescod's guard stillness window settle before capturing pristine 3-row PNG and clicking.
    sleep 4
    SHOT3_OK="no"
    if capture_png "$B/screen.png" "$OUT/sheet-3row.png" \
        && [ "$(V "if ! cmp -s '$B/blank.png' '$B/screen.png'; then echo yes; else echo no; fi" | tr -d '\r\n')" = "yes" ]; then
        SHOT3_OK="yes"
    fi
    check "real frescod rendered pristine 3-row sheet ($OUT/sheet-3row.png, valid PNG differing from blank)" "yes" "$SHOT3_OK"

    SHEET1_CLEAN=$(V "if ! grep -Eq 'font unavailable|frame refused|frame incomplete' '$B/sheet.log' \
        && test -s /usr/local/share/fonts/ibm-plex/IBMPlexSans.ttf \
        && test -s /usr/local/share/fonts/ibm-plex/Phosphor.ttf; then echo yes; else echo no; fi" | tr -d '\r\n')
    check "opifex-sheetd presented 3-row sheet cleanly with IBM Plex/Phosphor fonts (zero font/frame errors)" "yes" "$SHEET1_CLEAN"

    press_xy "$RX1" "$RY1"
    ANS_MATCH=$(wait_answer "$B/ask-match" 180 | tr -d '\r\n')
    if [ "$ANS_MATCH" = "Installed" ]; then
        ok "counted click (rebuild=$RX1,$RY1) passed real frescod PROMPT guard and opifex-sheetd replied Installed"
    else
        bad "counted rebuild failed under real frescod: ans=[$ANS_MATCH] sheet=[$(V "tail -n 3 '$B/sheet.log'" | tr '\n' '|')]"
    fi
else
    SHEET1_TEXTS=$(V "grep 'HARNESS text_run window=1 ' '$B/harness.log' | grep -q 'text=Rebuild from source\$' \
        && grep 'HARNESS text_run window=1 ' '$B/harness.log' | grep -q 'text=Source: mirror.example/fabricasheet-1.0.0.tar.gz@11111' \
        && echo yes || echo no" | tr -d '\r\n')
    check "harness rendered \"Rebuild from source\" and \"Source:\" provenance on 3-row sheet" "yes" "$SHEET1_TEXTS"

    GUARD1_STATE=$(ctrl_cmd "STATE")
    GUARD1_OK=$(V "env GUARD='$GUARD1_STATE' IX='$IX1' IY='$IY1' RX='$RX1' RY='$RY1' NX='$NX1' NY='$NY1' sh -s" <<'CHECK_GUARD' | tr -d '\r\n'
rect=$(printf '%s\n' "$GUARD" | sed -n 's/.*guard=\([0-9-]*,[0-9-]*,[0-9]*,[0-9]*\).*/\1/p')
[ -n "$rect" ] || { echo no; exit 0; }
OLD_IFS=$IFS; IFS=','; set -- $rect; IFS=$OLD_IFS
gx=$1; gy=$2; gw=$3; gh=$4
gx2=$((gx + gw)); gy2=$((gy + gh))
in_rect() {
    [ "$1" -ge "$gx" ] && [ "$1" -lt "$gx2" ] && [ "$2" -ge "$gy" ] && [ "$2" -lt "$gy2" ]
}
if in_rect "$IX" "$IY" && in_rect "$RX" "$RY" && in_rect "$NX" "$NY"; then
    echo yes
else
    echo "no:$rect"
fi
CHECK_GUARD
    )
    check "window_guard covers all 3 rows (install, rebuild, notnow)" "yes" "$GUARD1_OK"

    # Uncounted click on Rebuild from source MUST be rejected by opifex-sheetd (redraws notice, never calls opifexd).
    UNCOUNTED_REPLY=$(ctrl_cmd "CLICK $RX1 $RY1 0")
    i=0
    while [ "$i" -lt 25 ]; do
        if V "grep 'HARNESS text_run window=1 ' '$B/harness.log' | grep -q \"didn't count\"" >/dev/null 2>&1; then
            break
        fi
        sleep 0.2
        i=$((i + 1))
    done
    UNCOUNTED_OK=$(V "if [ '$UNCOUNTED_REPLY' = 'OK uncounted' ] \
        && grep 'HARNESS text_run window=1 ' '$B/harness.log' | grep -q \"didn't count\" \
        && [ ! -e /var/lib/atrium/apps/org.atrium.fabricasheet ] \
        && [ \"\$(grep -c 'uid 65042: RebuildSourceApproved' '$B/opifexd.log' || true)\" -eq 0 ]; then \
            echo yes; else echo no; fi" | tr -d '\r\n')
    check "uncounted click (CLICK $RX1 $RY1 0) rejected by opifex-sheetd (redraw notice, no opifexd call, not installed)" "yes" "$UNCOUNTED_OK"

    # Counted click on Rebuild from source MUST spend PROMPT token, run opifexd -> opifex-fetch --dir -> fabrica --jail -> jaild, and install!
    COUNTED1_REPLY=$(ctrl_cmd "CLICK $RX1 $RY1 1")
    ANS_MATCH=$(wait_answer "$B/ask-match" 120 | tr -d '\r\n')
    PROMPT1_OK=$(V "grep -q 'HARNESS activation_consume peer_uid=65042 presenter_uid=65042 purpose=PROMPT window=1 result=ok' '$B/harness.log' && echo yes || echo no" | tr -d '\r\n')
    if [ "$COUNTED1_REPLY" = "OK counted" ] && [ "$PROMPT1_OK" = "yes" ] && [ "$ANS_MATCH" = "Installed" ]; then
        ok "counted click spent PROMPT token (presenter_uid=65042) and opifex-sheetd replied Installed"
    else
        bad "counted rebuild failed: ctrl=[$COUNTED1_REPLY] prompt=[$PROMPT1_OK] ans=[$ANS_MATCH]"
    fi
fi

OPIFEX_JAILD_MATCH=$(V "if [ \"\$(grep -c 'uid 65042: RebuildSourceApproved -> ok' '$B/opifexd.log' || true)\" -eq 1 ] \
    && tail -n +$((JAILD_LINES_BEFORE_MATCH + 1)) '$B/jaild.log' | grep -q 'jaild: rctl for system-fabrica-' \
    && tail -n +$((JAILD_LINES_BEFORE_MATCH + 1)) '$B/jaild.log' | grep -q 'ruleset 22' \
    && tail -n +$((JAILD_LINES_BEFORE_MATCH + 1)) '$B/jaild.log' | grep -q 'jaild: pdfork ok pid=' \
    && tail -n +$((JAILD_LINES_BEFORE_MATCH + 1)) '$B/jaild.log' | grep -q 'jaild: RemoveJail system-fabrica-'; then \
        echo yes; else echo no; fi" | tr -d '\r\n')
check "opifexd logged uid 65042: RebuildSourceApproved -> ok after live atrium-jaild build (rctl, ruleset 22)" "yes" "$OPIFEX_JAILD_MATCH"

RUN_MATCH=$(V "/var/lib/atrium/apps/org.atrium.fabricasheet/bin/fabricasheet 2>&1" | tr -d '\r\n')
check "installed org.atrium.fabricasheet executes cleanly with /src/main.c" \
    "fabricasheet-verified file=/src/main.c" "$RUN_MATCH"

META_MATCH=$(V "if grep -A12 'id = \"org.atrium.fabricasheet\"' /var/db/atrium/opifex/installed.toml | grep -q 'installed_by = 1011' \
    && cmp -s '$B/out-sheet/atrium.toml.sig' /var/lib/atrium/apps/org.atrium.fabricasheet/atrium.toml.sig; then \
        echo yes; else echo no; fi" | tr -d '\r\n')
check "installed.toml records installed_by = 1011 (alice) and atrium.toml.sig matches publisher sig" "yes" "$META_MATCH"

echo "=== 5. Interactive 3-row sheet: bob rebuilds Trojaned org.atrium.fabricadiv (Diverged -> fail closed)"
JAILD_LINES_BEFORE_DIV=$(V "wc -l < '$B/jaild.log' | tr -d ' \r\n'")
if [ "$USE_REAL_FRESCOD" = 1 ]; then
    OPIFEX_REBUILD_BEFORE_DIV=$(V "c=\$(grep -c 'uid 65042: RebuildSourceApproved' '$B/opifexd.log' 2>/dev/null || true); printf '%s\n' \"\${c:-0}\"" | tr -d ' \r\n')
    case "$OPIFEX_REBUILD_BEFORE_DIV" in
        ''|*[!0-9]*) OPIFEX_REBUILD_BEFORE_DIV=0 ;;
    esac
    SHEET_LINES_BEFORE_DIV=$(V "if [ -f '$B/sheet.log' ]; then wc -l < '$B/sheet.log'; else echo 0; fi" | tr -d ' \r\n')
    case "$SHEET_LINES_BEFORE_DIV" in
        ''|*[!0-9]*) SHEET_LINES_BEFORE_DIV=0 ;;
    esac
    PNG_BEFORE_2=$(png_saved_count)
    # Launch bob's ask and inject an immediate Up+Enter on-guest BEFORE frescod's 500ms STILL_NS guard window settles.
    EARLY_DIV_OK=$(V "env B='$B' SHEET_SOCK='$SHEET_SOCK' INJECT_SOCK='$INJECT_SOCK' SHEET_LINES_BEFORE_DIV='$SHEET_LINES_BEFORE_DIV' sh -s" <<'EARLY_DIV' | tr -d '\r\n'
rm -f "$B/ask-div"
daemon -f -o "$B/ask-div" su -m bob -c "OPIFEX_SHEET_SOCKET=$SHEET_SOCK /usr/local/bin/opifex-sheetd ask org.atrium.fabricadiv"
i=0
while [ "$i" -lt 400 ]; do
    if tail -n +$((SHEET_LINES_BEFORE_DIV + 1)) "$B/sheet.log" 2>/dev/null | grep -q 'asking about org.atrium.fabricadiv '; then
        break
    fi
    sleep 0.02
    i=$((i + 1))
done
tail -n +$((SHEET_LINES_BEFORE_DIV + 1)) "$B/sheet.log" 2>/dev/null | grep -q 'asking about org.atrium.fabricadiv ' || { echo "no:timeout-ask"; exit 0; }
sleep 0.1
printf 'KEY 0x52 1\nKEY 0x52 0\n' | nc -N -U "$INJECT_SOCK" >/dev/null 2>&1 || true
sleep 0.05
printf 'KEY 0x28 1\nKEY 0x28 0\n' | nc -N -U "$INJECT_SOCK" >/dev/null 2>&1 || true
j=0
while [ "$j" -lt 100 ]; do
    if tail -n +$((SHEET_LINES_BEFORE_DIV + 1)) "$B/sheet.log" 2>/dev/null | grep -q 'a press on Install not counted: Refused { reason: 7 }'; then
        echo "yes"
        exit 0
    fi
    sleep 0.1
    j=$((j + 1))
done
echo "no:$(tail -n 3 "$B/sheet.log" | tr '\n' '|')"
EARLY_DIV
    )
    SHEET2_LINE=$(V "grep 'asking about org.atrium.fabricadiv ' '$B/sheet.log' | tail -n 1" | tr -d '\r\n')
    RX2=$(printf '%s\n' "$SHEET2_LINE" | sed -n 's/.*rebuild=\([0-9]*\),.*/\1/p')
    RY2=$(printf '%s\n' "$SHEET2_LINE" | sed -n 's/.*rebuild=[0-9]*,\([0-9]*\).*/\1/p')
    SHEET2_OK=$([ -n "$RX2" ] && [ -n "$RY2" ] && echo yes || echo no)
    check "fabricadiv sheet logged 3 rows (rebuild=$RX2,$RY2)" "yes" "$SHEET2_OK"

    if [ "$EARLY_DIV_OK" = "yes" ]; then
        EARLY_GUEST_OK=$(V "c=\$(grep -c 'uid 65042: RebuildSourceApproved' '$B/opifexd.log' 2>/dev/null || true); c=\${c:-0}; \
            if [ ! -s '$B/ask-div' ] \
            && [ ! -e /var/lib/atrium/apps/org.atrium.fabricadiv ] \
            && [ \"\$c\" -eq '$OPIFEX_REBUILD_BEFORE_DIV' ]; then \
                echo yes; else echo \"no:count=\$c\"; fi" | tr -d '\r\n')
        EARLY_NO_OPIFEX="$EARLY_GUEST_OK"
    else
        EARLY_NO_OPIFEX="no:$EARLY_DIV_OK"
    fi
    check "early press before frescod STILL_NS guard settled rejected (Refused reason 7 OBSCURED, no opifexd call, not installed)" "yes" "$EARLY_NO_OPIFEX"

    wait_frescod_sheet_ready "org.atrium.fabricadiv" "$PNG_BEFORE_2" || gate_abort "timed out waiting for fabricadiv sheet render on frescod"
    sleep 4
    press_xy "$RX2" "$RY2"
    ANS_DIV=$(wait_answer "$B/ask-div" 180 | tr -d '\r\n')
    DIV_ANS_OK=$(printf '%s\n' "$ANS_DIV" | grep -q 'Failed' && printf '%s\n' "$ANS_DIV" | grep -q 'diverged' && echo yes || echo "no:$ANS_DIV")
    if [ "$DIV_ANS_OK" = "yes" ]; then
        ok "bob Rebuild from source on Trojaned fabricadiv failed closed (opifex-sheetd replied Failed: diverged)"
    else
        bad "expected Failed/diverged for fabricadiv under real frescod: ans=[$ANS_DIV]"
    fi

    OPIFEX_JAILD_DIV=$(V "if grep -q 'uid 65042: RebuildSourceApproved -> error: org.atrium.fabricadiv: source rebuild diverged' '$B/opifexd.log' \
        && tail -n +$((JAILD_LINES_BEFORE_DIV + 1)) '$B/jaild.log' | grep -q 'jaild: rctl for system-fabrica-' \
        && tail -n +$((JAILD_LINES_BEFORE_DIV + 1)) '$B/jaild.log' | grep -q 'jaild: pdfork ok pid=' \
        && tail -n +$((JAILD_LINES_BEFORE_DIV + 1)) '$B/jaild.log' | grep -q 'jaild: RemoveJail system-fabrica-'; then \
            echo yes; else echo no; fi" | tr -d '\r\n')
    check "opifexd logged uid 65042: RebuildSourceApproved -> error (diverged) after live jaild rebuild" "yes" "$OPIFEX_JAILD_DIV"
else
    V "rm -f '$B/ask-div'; daemon -f -o '$B/ask-div' su -m bob -c 'OPIFEX_SHEET_SOCKET=$SHEET_SOCK /usr/local/bin/opifex-sheetd ask org.atrium.fabricadiv'"
    wait_sheet_ready "org.atrium.fabricadiv" 2 || gate_abort "timed out waiting for fabricadiv sheet"

    SHEET2_LINE=$(V "grep 'asking about org.atrium.fabricadiv ' '$B/sheet.log' | tail -n 1" | tr -d '\r\n')
    RX2=$(printf '%s\n' "$SHEET2_LINE" | sed -n 's/.*rebuild=\([0-9]*\),.*/\1/p')
    RY2=$(printf '%s\n' "$SHEET2_LINE" | sed -n 's/.*rebuild=[0-9]*,\([0-9]*\).*/\1/p')
    SHEET2_OK=$(V "if [ -n '$RX2' ] && [ -n '$RY2' ] \
        && grep 'HARNESS text_run window=2 ' '$B/harness.log' | grep -q 'text=Rebuild from source\$' \
        && grep 'HARNESS text_run window=2 ' '$B/harness.log' | grep -q 'text=Source: mirror.example/fabricadiv-1.0.0.tar.gz@22222'; then \
            echo yes; else echo no; fi" | tr -d '\r\n')
    check "fabricadiv sheet rendered 3 rows with \"Rebuild from source\" and \"Source:\"" "yes" "$SHEET2_OK"

    COUNTED2_REPLY=$(ctrl_cmd "CLICK $RX2 $RY2 1")
    ANS_DIV=$(wait_answer "$B/ask-div" 120 | tr -d '\r\n')
    DIV_ANS_OK=$(printf '%s\n' "$ANS_DIV" | grep -q 'Failed' && printf '%s\n' "$ANS_DIV" | grep -q 'diverged' && echo yes || echo "no:$ANS_DIV")
    if [ "$COUNTED2_REPLY" = "OK counted" ] && [ "$DIV_ANS_OK" = "yes" ]; then
        ok "bob Rebuild from source on Trojaned fabricadiv failed closed (opifex-sheetd replied Failed: diverged)"
    else
        bad "expected Failed/diverged for fabricadiv: ctrl=[$COUNTED2_REPLY] ans=[$ANS_DIV]"
    fi

    OPIFEX_JAILD_DIV=$(V "if grep -q 'uid 65042: RebuildSourceApproved -> error: org.atrium.fabricadiv: source rebuild diverged' '$B/opifexd.log' \
        && tail -n +$((JAILD_LINES_BEFORE_DIV + 1)) '$B/jaild.log' | grep -q 'jaild: rctl for system-fabrica-' \
        && tail -n +$((JAILD_LINES_BEFORE_DIV + 1)) '$B/jaild.log' | grep -q 'jaild: pdfork ok pid=' \
        && tail -n +$((JAILD_LINES_BEFORE_DIV + 1)) '$B/jaild.log' | grep -q 'jaild: RemoveJail system-fabrica-' \
        && grep -q 'HARNESS activation_consume peer_uid=65042 presenter_uid=65042 purpose=PROMPT window=2 result=ok' '$B/harness.log'; then \
            echo yes; else echo no; fi" | tr -d '\r\n')
    check "opifexd logged uid 65042: RebuildSourceApproved -> error (diverged) after live jaild rebuild" "yes" "$OPIFEX_JAILD_DIV"
fi

DIV_ABSENT=$(V "if [ ! -e /var/lib/atrium/apps/org.atrium.fabricadiv ] && [ ! -e /var/lib/atrium/apps/dev.local.org.atrium.fabricadiv ]; then echo yes; else echo no; fi" | tr -d '\r\n')
check "neither org.atrium.fabricadiv nor dev.local.org.atrium.fabricadiv installed" "yes" "$DIV_ABSENT"

echo "=== 6. Interactive 2-row sheet: alice asks org.atrium.fabricanosrc (no provenance -> 2 rows, Declined)"
if [ "$USE_REAL_FRESCOD" = 1 ]; then
    PNG_BEFORE_3=$(png_saved_count)
fi
V "rm -f '$B/ask-nosrc'; daemon -f -o '$B/ask-nosrc' su -m alice -c 'OPIFEX_SHEET_SOCKET=$SHEET_SOCK /usr/local/bin/opifex-sheetd ask org.atrium.fabricanosrc'"
if [ "$USE_REAL_FRESCOD" = 1 ]; then
    wait_frescod_sheet_ready "org.atrium.fabricanosrc" "$PNG_BEFORE_3" || gate_abort "timed out waiting for fabricanosrc sheet on frescod"
else
    wait_sheet_ready "org.atrium.fabricanosrc" 3 || gate_abort "timed out waiting for fabricanosrc sheet"
fi

SHEET3_LINE=$(V "grep 'asking about org.atrium.fabricanosrc ' '$B/sheet.log' | tail -n 1" | tr -d '\r\n')
NX3=$(printf '%s\n' "$SHEET3_LINE" | sed -n 's/.*notnow=\([0-9]*\),.*/\1/p')
NY3=$(printf '%s\n' "$SHEET3_LINE" | sed -n 's/.*notnow=[0-9]*,\([0-9]*\).*/\1/p')
if [ "$USE_REAL_FRESCOD" = 1 ]; then
    sleep 4
    SHEET3_2ROW="no"
    if printf '%s\n' "$SHEET3_LINE" | grep -q 'install=' \
        && printf '%s\n' "$SHEET3_LINE" | grep -q 'notnow=' \
        && ! printf '%s\n' "$SHEET3_LINE" | grep -q 'rebuild=' \
        && capture_png "$B/screen.png" "$OUT/sheet-2row.png" \
        && [ "$(V "if ! cmp -s '$B/blank.png' '$B/screen.png'; then echo yes; else echo no; fi" | tr -d '\r\n')" = "yes" ]; then
        SHEET3_2ROW="yes"
    fi
    check "fabricanosrc sheet logged strictly 2 rows (no rebuild=) and captured valid $OUT/sheet-2row.png" "yes" "$SHEET3_2ROW"

    press_xy "$NX3" "$NY3"
    ANS_NOSRC=$(wait_answer "$B/ask-nosrc" 60 | tr -d '\r\n')
    if [ "$ANS_NOSRC" = "Declined" ]; then
        NOSRC_DECLINED=$(V "if [ ! -e /var/lib/atrium/apps/org.atrium.fabricanosrc ]; then echo yes; else echo no:installed; fi" | tr -d '\r\n')
    else
        NOSRC_DECLINED="no:$ANS_NOSRC"
    fi
    check "counted click on Not now returned Declined and org.atrium.fabricanosrc not installed" "yes" "$NOSRC_DECLINED"
else
    SHEET3_2ROW=$(V "if printf '%s\n' '$SHEET3_LINE' | grep -q 'install=' \
        && printf '%s\n' '$SHEET3_LINE' | grep -q 'notnow=' \
        && ! printf '%s\n' '$SHEET3_LINE' | grep -q 'rebuild=' \
        && ! grep 'HARNESS text_run window=3 ' '$B/harness.log' | grep -q 'Rebuild from source' \
        && grep 'HARNESS text_run window=3 ' '$B/harness.log' | grep -q 'text=Source: not published\$'; then \
            echo yes; else echo no; fi" | tr -d '\r\n')
    check "fabricanosrc sheet logged strictly 2 rows (no rebuild=) and harness confirms \"Rebuild from source\" ABSENT" "yes" "$SHEET3_2ROW"

    COUNTED3_REPLY=$(ctrl_cmd "CLICK $NX3 $NY3 1")
    ANS_NOSRC=$(wait_answer "$B/ask-nosrc" 60 | tr -d '\r\n')
    if [ "$COUNTED3_REPLY" = "OK counted" ] && [ "$ANS_NOSRC" = "Declined" ]; then
        NOSRC_DECLINED=$(V "if [ ! -e /var/lib/atrium/apps/org.atrium.fabricanosrc ]; then echo yes; else echo no:installed; fi" | tr -d '\r\n')
    else
        NOSRC_DECLINED="no:ctrl=$COUNTED3_REPLY:ans=$ANS_NOSRC"
    fi
    check "counted click on Not now returned Declined and org.atrium.fabricanosrc not installed" "yes" "$NOSRC_DECLINED"
fi

echo "=== 7. Zero-leak teardown check"
ZERO_LEAK=$(V "printf '%s:%s:%s:%s:%s' \
    \"\$(jls -dN name 2>/dev/null | grep -c '^system-fabrica-' || true)\" \
    \"\$(mount | grep -c '/var/db/atrium/fabrica' || true)\" \
    \"\$(rctl 2>/dev/null | grep -c 'jail:system-fabrica-' || true)\" \
    \"\$(ls -A /var/db/atrium/fabrica 2>/dev/null | wc -l | tr -d ' ')\" \
    \"\$(ls -A /var/db/atrium/opifex/rebuild 2>/dev/null | wc -l | tr -d ' ')\"" | tr -d '\r\n')
check "zero-leak teardown (0 jails, 0 nullfs mounts, 0 rctl rules, 0 fabrica dirs, 0 opifex rebuild job-* dirs)" \
    "0:0:0:0:0" "$ZERO_LEAK"

gate_end
