#!/bin/sh
# Live non-dry-run FreeBSD jaild Cargo + signed rust@1.100.1 toolchain-layer gate
# (docs/spec/fabrica.md §4.1–§4.4, §5–§6, §8; docs/spec/opifex.md §8.3, §10.5).
#
# Runs on the HOST (boots Vaahana if VM_ALREADY_UP!=1 and shuts it down cleanly
# on EXIT/INT/TERM; refuses to touch or stop an already-running Vaahana VM):
#
#   ARCH=amd64 sh scripts/vm-fabrica-rust-check.sh
#
# Optional overrides:
#   VM_ALREADY_UP=1              Use an already-running FreeBSD VM without
#                                booting or stopping it (e.g. Hostkey wrapper).
#   RUST_LAYER_TREE=<host-dir>   Pack a custom/aarch64 rust layer directory
#                                (e.g. from scripts/layers/build-rust-layer.sh)
#                                instead of downloading official amd64 1.100.1.
#   RUST_LAYER_CACHE=<host-dir>  Cache dir for downloaded 1.100.1 tarballs and
#                                assembled rust-1.100.1-amd64.tar.gz.
set -u

ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib/gate.sh"
gate_begin fabrica-rust 26

export ARCH=${ARCH:-amd64}
export MEM=${MEM:-2G}
export SMP=${SMP:-2}
export VSSH_CONNECT_TIMEOUT=${VSSH_CONNECT_TIMEOUT:-30}
VM_SSH_PORT=${VM_SSH_PORT:-2222}
VM_ALREADY_UP=${VM_ALREADY_UP:-0}
RUST_LAYER_VERSION=${RUST_LAYER_VERSION:-1.100.1}
RUST_LAYER_REF="rust@${RUST_LAYER_VERSION}"

# Pinned official Rust 1.100.1 FreeBSD amd64 dist tarballs (2026-11-27).
RUST_DIST_BASE="https://static.rust-lang.org/dist/2026-11-27"
CARGO_TB="cargo-1.100.1-x86_64-unknown-freebsd.tar.xz"
CARGO_SHA="01591e5545fd7ca8d34e80d22c213e7e12b8e160bd4f6cfd3af3c828c67807ba"
STD_TB="rust-std-1.100.1-x86_64-unknown-freebsd.tar.xz"
STD_SHA="673cd30a692c57c72e76faade613667b789e44f1d549ed4a5517d01f18e29af0"
RUSTC_TB="rustc-1.100.1-x86_64-unknown-freebsd.tar.xz"
RUSTC_SHA="9856c73a5e36ec27697944e70932817b4fea6920185ab2da5edf2e4778c5752a"
PIN_FINGERPRINT="rust-1.100.1-amd64:${CARGO_SHA}:${STD_SHA}:${RUSTC_SHA}"

# Source cloud-vm.sh env without polluting positional parameters.
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --

case "$ARCH" in
    amd64)
        LAYER_ARCH=amd64
        ELF_ARCH_GREP='x86-64'
        ;;
    aarch64)
        LAYER_ARCH=aarch64
        ELF_ARCH_GREP='ARM aarch64'
        ;;
    *)
        gate_abort "unsupported ARCH=$ARCH (expected amd64 or aarch64)"
        ;;
esac

RUST_LAYER_CACHE=${RUST_LAYER_CACHE:-$VMDIR/rust-1.100.1-cache}
SSH_OPTS="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=$VSSH_CONNECT_TIMEOUT"
V() { "$ROOT/scripts/vssh" "$@"; }

PORT_TGT=${CARGO_TARGET_DIR:-$ROOT/portcullis/target}

RUN_ID="fabrica-rust-$$"
B="/var/tmp/$RUN_ID"
SOCKDIR="/var/run/atrium/$RUN_ID"
SOCK="$SOCKDIR/jaild.sock"
STATE="$SOCKDIR/jaild.state.toml"
PIDFILE="$SOCKDIR/jaild.pid"
MIRROR="$B/mirror"

VM_BOOTED=0
GUEST_STAGED=0
CLEANED=0
HOST_TMP=""

cleanup() {
    [ "$CLEANED" = 1 ] && return 0
    CLEANED=1
    if [ -n "$HOST_TMP" ] && [ -d "$HOST_TMP" ]; then
        rm -rf "$HOST_TMP" 2>/dev/null || true
    fi
    if [ -n "${RUST_LAYER_CACHE:-}" ] && [ -d "$RUST_LAYER_CACHE" ]; then
        rm -f "$RUST_LAYER_CACHE"/*.tmp.$$ 2>/dev/null || true
    fi
    if [ "$GUEST_STAGED" = 1 ]; then
        V "env PIDFILE='$PIDFILE' SOCKDIR='$SOCKDIR' B='$B' RUST_LAYER_REF='$RUST_LAYER_REF' sh -s" <<'GUEST_CLEANUP' >/dev/null 2>&1 || true
if [ -s "$PIDFILE" ]; then
    pid=$(cat "$PIDFILE" 2>/dev/null || true)
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || true
        sleep 0.5
        kill -9 "$pid" 2>/dev/null || true
    fi
fi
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
/usr/local/bin/opifex layer remove "$RUST_LAYER_REF" >/dev/null 2>&1 || true
rm -rf "/var/lib/atrium/layers/$RUST_LAYER_REF" "/var/lib/atrium/layers/.staging-${RUST_LAYER_REF}"*
rm -rf "$SOCKDIR" "$B" /var/db/atrium/fabrica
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

download_and_verify() {
    tb=$1
    want=$2
    dst="$RUST_LAYER_CACHE/$tb"
    if [ -f "$dst" ]; then
        got=$(host_sha256_file "$dst")
        if [ "$got" != "$want" ]; then
            rm -f "$dst"
        fi
    fi
    if [ ! -f "$dst" ]; then
        tmp_dst="$dst.tmp.$$"
        curl -fLsS -o "$tmp_dst" "$RUST_DIST_BASE/$tb" \
            || { rm -f "$tmp_dst"; gate_abort "failed to download $RUST_DIST_BASE/$tb"; }
        got=$(host_sha256_file "$tmp_dst")
        if [ "$got" != "$want" ]; then
            rm -f "$tmp_dst"
            gate_abort "SHA-256 mismatch for downloaded $tb (want $want got $got)"
        fi
        mv "$tmp_dst" "$dst"
    fi
    got=$(host_sha256_file "$dst")
    [ "$got" = "$want" ] || gate_abort "SHA-256 mismatch for $tb (want $want got $got)"
}

echo "=== 0. Host cross-build ($TARGET), rust@$RUST_LAYER_VERSION layer prep, VM boot, and SHA-256 staging"
(
    cd "$ROOT/portcullis" && \
    RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --locked -q --release --target "$TARGET" \
        -p jaild -p fabrica -p opifex \
        --bin atrium-jaild --bin fabrica --bin opifex --bin opifex-fetch
) || gate_abort "portcullis cross-build failed for $TARGET"
ok "cross-built atrium-jaild, fabrica, opifex, opifex-fetch ($TARGET)"

LAYER_TARBALL=""
if [ -n "${RUST_LAYER_TREE:-}" ]; then
    [ -d "$RUST_LAYER_TREE" ] || gate_abort "RUST_LAYER_TREE is not a directory: $RUST_LAYER_TREE"
    [ -x "$RUST_LAYER_TREE/bin/rustc" ] || gate_abort "RUST_LAYER_TREE missing bin/rustc: $RUST_LAYER_TREE"
    [ -x "$RUST_LAYER_TREE/bin/cargo" ] || gate_abort "RUST_LAYER_TREE missing bin/cargo: $RUST_LAYER_TREE"
    HOST_TMP=$(mktemp -d) || gate_abort "mktemp -d failed"
    LAYER_TARBALL="$HOST_TMP/rust-${RUST_LAYER_VERSION}-${LAYER_ARCH}.tar.gz"
    tar -czf "$LAYER_TARBALL" -C "$RUST_LAYER_TREE" . \
        || gate_abort "failed to pack RUST_LAYER_TREE=$RUST_LAYER_TREE"
    ok "packed custom RUST_LAYER_TREE ($RUST_LAYER_REF, $LAYER_ARCH)"
elif [ "$ARCH" = "amd64" ]; then
    [ "$RUST_LAYER_VERSION" = "1.100.1" ] \
        || gate_abort "pinned amd64 download only supports RUST_LAYER_VERSION=1.100.1 (got $RUST_LAYER_VERSION; pass RUST_LAYER_TREE=<host-dir> for custom versions)"
    mkdir -p "$RUST_LAYER_CACHE" || gate_abort "mkdir failed: $RUST_LAYER_CACHE"
    LAYER_TARBALL="$RUST_LAYER_CACHE/rust-1.100.1-amd64.tar.gz"
    STAMP_FILE="$RUST_LAYER_CACHE/rust-1.100.1-amd64.stamp"
    NEED_ASSEMBLE=1
    if [ -s "$LAYER_TARBALL" ] && [ -f "$STAMP_FILE" ]; then
        CUR_TB_SHA=$(host_sha256_file "$LAYER_TARBALL")
        if [ "$(cat "$STAMP_FILE" 2>/dev/null || true)" = "${CUR_TB_SHA} ${PIN_FINGERPRINT}" ]; then
            NEED_ASSEMBLE=0
        fi
    fi
    if [ "$NEED_ASSEMBLE" = 1 ]; then
        download_and_verify "$CARGO_TB" "$CARGO_SHA"
        download_and_verify "$STD_TB" "$STD_SHA"
        download_and_verify "$RUSTC_TB" "$RUSTC_SHA"

        HOST_TMP=$(mktemp -d) || gate_abort "mktemp -d failed"
        mkdir -p "$HOST_TMP/unpack" "$HOST_TMP/tree"
        for tb in "$CARGO_TB" "$STD_TB" "$RUSTC_TB"; do
            base="${tb%.tar.xz}"
            tar -xJf "$RUST_LAYER_CACHE/$tb" -C "$HOST_TMP/unpack" \
                || gate_abort "failed to extract $tb"
            sh "$HOST_TMP/unpack/$base/install.sh" \
                --prefix=/ \
                --destdir="$HOST_TMP/tree" \
                --disable-ldconfig \
                --disable-verify >/dev/null \
                || gate_abort "install.sh failed for $base"
        done
        rm -rf \
            "$HOST_TMP/tree/share/doc" \
            "$HOST_TMP/tree/share/man" \
            "$HOST_TMP/tree/etc" \
            "$HOST_TMP/tree/lib/rustlib/uninstall.sh" \
            "$HOST_TMP/tree/lib/rustlib/install.log"
        [ -x "$HOST_TMP/tree/bin/rustc" ] && [ -x "$HOST_TMP/tree/bin/cargo" ] \
            || gate_abort "assembled rust layer missing bin/rustc or bin/cargo"
        tar -czf "$LAYER_TARBALL.tmp.$$" -C "$HOST_TMP/tree" . \
            || { rm -f "$LAYER_TARBALL.tmp.$$"; gate_abort "failed to compress $LAYER_TARBALL"; }
        mv "$LAYER_TARBALL.tmp.$$" "$LAYER_TARBALL"
        NEW_TB_SHA=$(host_sha256_file "$LAYER_TARBALL")
        printf '%s %s\n' "$NEW_TB_SHA" "$PIN_FINGERPRINT" > "$STAMP_FILE.tmp.$$"
        mv "$STAMP_FILE.tmp.$$" "$STAMP_FILE"
        rm -rf "$HOST_TMP"
        HOST_TMP=""
    fi
    ok "assembled and SHA-256 verified host $RUST_LAYER_REF layer tarball ($LAYER_TARBALL)"
else
    gate_abort "ARCH=$ARCH requires RUST_LAYER_TREE=<host-dir> (e.g. from scripts/layers/build-rust-layer.sh)"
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

AVAIL_MB=$(V "df -m / /var/tmp | awk 'NR>1 { if (min == \"\" || \$4 + 0 < min) min = \$4 + 0 } END { print min }'" 2>/dev/null | tr -d '\r\n')
case "$AVAIL_MB" in
    ''|*[!0-9]*)
        gate_abort "failed to read guest free space from df -m / /var/tmp (got '$AVAIL_MB')"
        ;;
esac
if [ "$AVAIL_MB" -ge 1600 ]; then
    ok "guest filesystems (/ and /var/tmp) have sufficient free space (${AVAIL_MB} MiB >= 1600 MiB)"
else
    gate_abort "insufficient guest free space on / or /var/tmp: ${AVAIL_MB} MiB < 1600 MiB needed for $RUST_LAYER_REF"
fi

V "rm -rf '$B' '$SOCKDIR' /var/db/atrium/fabrica && \
   install -d -m 0755 -o root -g wheel '$B' '$B/stage' '$MIRROR' /var/run/atrium && \
   install -d -m 0700 -o root -g wheel '$SOCKDIR' '$B/keys'" \
    || gate_abort "failed to create guest staging directories"
GUEST_STAGED=1

for bin in atrium-jaild fabrica opifex opifex-fetch; do
    stage_file "$PORT_TGT/$TARGET/release/$bin" "$B/stage/$bin"
done
stage_file "$ROOT/etc/atrium.devfs.rules" "$B/stage/atrium.devfs.rules"
stage_file "$ROOT/etc/jaild.policy.toml" "$B/stage/jaild.policy.toml"
stage_file "$LAYER_TARBALL" "$B/stage/rust-layer.tar.gz"
ok "staged 4 FreeBSD binaries, devfs rules, jaild policy, and $RUST_LAYER_REF tarball (sha256 verified)"

echo "=== 1. Guest prerequisites, live atrium-jaild serve, and signed $RUST_LAYER_REF layer"
V "env B='$B' SOCKDIR='$SOCKDIR' SOCK='$SOCK' STATE='$STATE' PIDFILE='$PIDFILE' \
    LAYER_ARCH='$LAYER_ARCH' RUST_LAYER_VERSION='$RUST_LAYER_VERSION' RUST_LAYER_REF='$RUST_LAYER_REF' sh -s" <<'GUEST_SETUP' || gate_abort "guest prerequisite + layer setup failed"
set -e
install -d -m 0755 -o root -g wheel /usr/local/bin /usr/local/sbin /usr/local/libexec
install -m 0755 -o root -g wheel "$B/stage/atrium-jaild" /usr/local/bin/atrium-jaild
install -m 0755 -o root -g wheel "$B/stage/fabrica" /usr/local/bin/fabrica
install -m 0755 -o root -g wheel "$B/stage/opifex" /usr/local/bin/opifex
install -m 0755 -o root -g wheel "$B/stage/opifex-fetch" /usr/local/bin/opifex-fetch

# Ensure _fabrica (65058:65058) exists.
pw groupshow _fabrica >/dev/null 2>&1 || pw groupadd _fabrica -g 65058
pw usershow _fabrica >/dev/null 2>&1 || pw useradd _fabrica -u 65058 -g 65058 -d /nonexistent -s /usr/sbin/nologin -c "Fabrica build jail"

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

# Ephemeral guest-only policy copy enabling live rctl + reap (repo etc/jaild.policy.toml untouched).
cp "$B/stage/jaild.policy.toml" "$B/guest-jaild.policy.toml"
printf '\n[resource_control]\nallow_rctl = true\nallow_reap = true\n' >> "$B/guest-jaild.policy.toml"

# Start REAL LIVE atrium-jaild serve (dry_run=false) on 0700 root socket dir.
daemon -f -p "$PIDFILE" -o "$B/jaild.log" env RUST_LOG=info \
    /usr/local/bin/atrium-jaild serve \
    --policy "$B/guest-jaild.policy.toml" \
    --socket "$SOCK" \
    --state "$STATE"

i=0
while [ "$i" -lt 50 ] && [ ! -S "$SOCK" ]; do
    sleep 0.2
    i=$((i + 1))
done
test -S "$SOCK"

# Unpack, sign with ephemeral P-256 test key, and install signed rust@1.100.1 layer.
rm -rf "$B/rust-stage" "$B/layer-keys"
install -d -m 0755 -o root -g wheel "$B/rust-stage"
install -d -m 0700 -o root -g wheel "$B/layer-keys"
tar -xzf "$B/stage/rust-layer.tar.gz" -C "$B/rust-stage"
rm -f "$B/stage/rust-layer.tar.gz"

openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt -out "$B/layer-keys/layer.key"
chmod 0600 "$B/layer-keys/layer.key"
openssl ec -in "$B/layer-keys/layer.key" -pubout -out "$B/layer-keys/layer.pem" 2>/dev/null

cat > "$B/rust-layer.toml" <<TOML
kind = "layer"

[layer]
name = "rust"
version = "$RUST_LAYER_VERSION"
arch = "$LAYER_ARCH"
mount = "/atrium/toolchains/rust"
path = ["bin"]
summary = "Signed production Rust $RUST_LAYER_VERSION toolchain layer for Fabrica jailed Cargo gate"
TOML

/usr/local/bin/opifex layer pack "$B/rust-stage" --manifest "$B/rust-layer.toml" --sign "$B/layer-keys/layer.key" >/dev/null
/usr/local/bin/opifex layer remove "$RUST_LAYER_REF" >/dev/null 2>&1 || true
rm -rf "/var/lib/atrium/layers/$RUST_LAYER_REF"
/usr/local/bin/opifex layer install "$B/rust-stage" --keys "$B/layer-keys" --arch "$LAYER_ARCH" >/dev/null
rm -rf "$B/rust-stage"
GUEST_SETUP

RACCT_EN=$(V "sysctl -n kern.racct.enable 2>/dev/null" | tr -d '\r\n')
check "guest kernel has kern.racct.enable=1" "1" "$RACCT_EN"

DEVFS22_OK=$(V "out=\$(devfs rule -s 22 show 2>/dev/null); echo \"\$out\" | grep -q 'include 1' && echo \"\$out\" | grep -q 'include 2' && echo \"\$out\" | grep -q 'include 3' && echo yes || echo no" | tr -d '\r\n')
check "devfs ruleset 22 loaded from etc/atrium.devfs.rules and non-empty" "yes" "$DEVFS22_OK"

FAB_ID=$(V "printf '%s:%s' \"\$(id -u _fabrica)\" \"\$(id -g _fabrica)\"" | tr -d '\r\n')
check "_fabrica account exists with uid=65058 gid=65058" "65058:65058" "$FAB_ID"

POLICY_OK=$(V "/usr/local/bin/atrium-jaild check-policy --policy '$B/guest-jaild.policy.toml' 2>&1 | grep -c '^ok: schema_version=1'" | tr -d '\r\n')
check "guest-local policy passes atrium-jaild check-policy" "1" "$POLICY_OK"

JAILD_LIVE_OK=$(V "test -S '$SOCK' && [ \"\$(stat -f '%Lp:%u:%g' '$SOCK')\" = '600:0:0' ] && [ \"\$(stat -f '%Lp:%u:%g' '$SOCKDIR')\" = '700:0:0' ] && grep -q 'dry_run=false' '$B/jaild.log' && echo yes || echo no" | tr -d '\r\n')
check "live atrium-jaild serve running (dry_run=false) on 0700/0600 root socket" "yes" "$JAILD_LIVE_OK"

LAYER_OK=$(V "/usr/local/bin/opifex layer list | grep -q '$RUST_LAYER_REF' && test -x '/var/lib/atrium/layers/$RUST_LAYER_REF/bin/rustc' && test -x '/var/lib/atrium/layers/$RUST_LAYER_REF/bin/cargo' && test -s '/var/lib/atrium/layers/$RUST_LAYER_REF/atrium.toml.sig' && echo yes || echo no" | tr -d '\r\n')
check "signed $RUST_LAYER_REF toolchain layer installed into /var/lib/atrium/layers/$RUST_LAYER_REF" "yes" "$LAYER_OK"

RUST_VERS=$(V "rv=\$('/var/lib/atrium/layers/$RUST_LAYER_REF/bin/rustc' --version 2>&1); cv=\$('/var/lib/atrium/layers/$RUST_LAYER_REF/bin/cargo' --version 2>&1); printf '%s | %s' \"\$rv\" \"\$cv\"" | tr -d '\r\n')
if printf '%s\n' "$RUST_VERS" | grep -q "rustc ${RUST_LAYER_VERSION}" && printf '%s\n' "$RUST_VERS" | grep -q "cargo ${RUST_LAYER_VERSION}"; then
    ok "installed $RUST_LAYER_REF rustc and cargo execute natively on FreeBSD ($RUST_VERS)"
else
    bad "unexpected rustc/cargo --version output: [$RUST_VERS]"
fi

echo "=== 2. Real Cargo app + vendored hello-dep + hostile build.rs probe + live jailed build & reproducibility"
V "env B='$B' MIRROR='$MIRROR' LAYER_ARCH='$LAYER_ARCH' RUST_LAYER_REF='$RUST_LAYER_REF' sh -s" <<'GUEST_FIXTURE' || gate_abort "failed to prepare Cargo fixture"
set -e
rm -rf "$B/src-a" "$B/deep/other-rust-src-b" "$B/vendor-stage" "$B/out-a" "$B/out-b"
install -d -m 0755 -o root -g wheel \
    "$B/src-a/src" \
    "$B/deep/other-rust-src-b/src" \
    "$B/vendor-stage/hello-dep-0.1.0/src" \
    "$MIRROR/mirror.example"

# Vendored crate hello-dep 0.1.0 (MIT)
cat > "$B/vendor-stage/hello-dep-0.1.0/Cargo.toml" <<'TOML'
[package]
name = "hello-dep"
version = "0.1.0"
edition = "2021"
license = "MIT"
TOML

cat > "$B/vendor-stage/hello-dep-0.1.0/src/lib.rs" <<'RS'
pub fn tag() -> &'static str {
    "hello-dep-ok"
}

pub fn loc() -> &'static str {
    file!()
}
RS

printf '{"files":{}}\n' > "$B/vendor-stage/hello-dep-0.1.0/.cargo-checksum.json"

tar --format ustar -czf "$MIRROR/mirror.example/fabricarust-vendor-1.0.0.tar.gz" \
    -C "$B/vendor-stage" hello-dep-0.1.0
chmod 0644 "$MIRROR/mirror.example/fabricarust-vendor-1.0.0.tar.gz"

# Root crate fabricarust 1.0.0 (MIT OR Apache-2.0) with hostile build.rs jail probe
cat > "$B/src-a/Cargo.toml" <<'TOML'
[package]
name = "fabricarust"
version = "1.0.0"
edition = "2021"
license = "MIT OR Apache-2.0"

[dependencies]
hello-dep = "0.1.0"

[[bin]]
name = "fabricarust"
path = "src/main.rs"
TOML

cat > "$B/src-a/Cargo.lock" <<'LOCK'
version = 3

[[package]]
name = "fabricarust"
version = "1.0.0"
dependencies = [
 "hello-dep",
]

[[package]]
name = "hello-dep"
version = "0.1.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
LOCK

cat > "$B/src-a/build.rs" <<'RS'
use std::env;
use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::net::TcpStream;

fn main() {
    for secret in [
        "ARCA_TOKEN",
        "AWS_SECRET_ACCESS_KEY",
        "SSH_AUTH_SOCK",
    ] {
        assert!(
            env::var_os(secret).is_none(),
            "ambient secret leaked into build.rs: {secret}"
        );
    }
    for wrapper in ["RUSTC_WRAPPER", "RUSTC_WORKSPACE_WRAPPER"] {
        assert!(
            env::var_os(wrapper).map_or(true, |v| v.is_empty()),
            "non-empty rustc wrapper leaked into build.rs: {wrapper}={:?}",
            env::var_os(wrapper)
        );
    }

    let net_err = TcpStream::connect("1.1.1.1:80")
        .expect_err("empty vnet=new jail must block TCP egress to 1.1.1.1:80");
    assert!(
        net_err.kind() == ErrorKind::NetworkUnreachable || net_err.raw_os_error() == Some(51),
        "expected NetworkUnreachable / ENETUNREACH(51), got kind={:?} raw={:?}",
        net_err.kind(),
        net_err.raw_os_error()
    );

    let ro_err = OpenOptions::new()
        .write(true)
        .open("/build/src/Cargo.toml")
        .expect_err("/build/src must be mounted read-only");
    assert_eq!(
        ro_err.raw_os_error(),
        Some(30),
        "expected EROFS(30) writing /build/src/Cargo.toml, got {:?}",
        ro_err.raw_os_error()
    );

    println!("cargo:rustc-env=FABRICA_BUILD_PROOF=env_clean:vnet_unreachable:src_ro");
}
RS

cat > "$B/src-a/src/main.rs" <<'RS'
fn main() {
    println!(
        "fabricarust dep={} dep_file={} file={} proof={}",
        hello_dep::tag(),
        hello_dep::loc(),
        file!(),
        env!("FABRICA_BUILD_PROOF")
    );
}
RS

cat > "$B/src-a/atrium.toml" <<'AT'
[app]
id = "org.atrium.fabricarust"
name = "Fabrica Rust Demo"
version = "1.0.0"
entry = "bin/fabricarust"
description = "Live jailed Rust toolchain-layer verification app"
AT

# Identical source staged at a deliberately different host path for run 2.
cp "$B/src-a/Cargo.toml" "$B/src-a/Cargo.lock" "$B/src-a/build.rs" "$B/src-a/atrium.toml" "$B/deep/other-rust-src-b/"
cp "$B/src-a/src/main.rs" "$B/deep/other-rust-src-b/src/"

tar --format ustar -czf "$MIRROR/mirror.example/fabricarust-1.0.0.tar.gz" \
    -C "$B/src-a" Cargo.toml Cargo.lock build.rs atrium.toml src
chmod 0644 "$MIRROR/mirror.example/fabricarust-1.0.0.tar.gz"

SRC_TAR_SHA=$(sha256 -q "$MIRROR/mirror.example/fabricarust-1.0.0.tar.gz")
VENDOR_TAR_SHA=$(sha256 -q "$MIRROR/mirror.example/fabricarust-vendor-1.0.0.tar.gz")
LOCK_SHA=$(sha256 -q "$B/src-a/Cargo.lock")

cat > "$B/recipe.toml" <<REC
[package]
id = "org.atrium.fabricarust"
kind = "app"
version = "1.0.0"
license = "MIT OR Apache-2.0"

[source]
url = "https://mirror.example/fabricarust-1.0.0.tar.gz"
commit = "1111111111111111111111111111111111111111"
archive_sha256 = "$SRC_TAR_SHA"
lock_sha256 = "$LOCK_SHA"
vendor_url = "https://mirror.example/fabricarust-vendor-1.0.0.tar.gz"
vendor_sha256 = "$VENDOR_TAR_SHA"
source_date_epoch = 1700000000

[toolchain]
layers = ["$RUST_LAYER_REF"]
arch = "$LAYER_ARCH"

[build]
kind = "cargo"
manifest = "atrium.toml"
bins = ["fabricarust"]

[output]
strip = true

[limits]
timeout_secs = 600
max_ram_mb = 2048
max_procs = 128
pcpu = 400
REC
GUEST_FIXTURE

# Run 1: Phase 1 opifex-fetch --dir (BOTH archive_sha256 + vendor_sha256, zero host git)
# + Phase 2 live atrium-jaild Cargo build, while poisoning host env to prove scrubbing
# and sampling the live kernel mount table to prove rust@1.100.1 + ro/noexec mounts.
RUN1_OUT=$(V "env B='$B' MIRROR='$MIRROR' SOCK='$SOCK' RUST_LAYER_REF='$RUST_LAYER_REF' sh -s" <<'GUEST_RUN1'
set -u
rm -f "$B/mount-seen.txt"
(
    j=0
    while [ "$j" -lt 400 ]; do
        mount 2>/dev/null | grep '/var/db/atrium/fabrica/' >> "$B/mount-seen.txt" || true
        sleep 0.1
        j=$((j + 1))
    done
) &
WPID=$!

out=$(ARCA_TOKEN="host-secret-arca" \
    AWS_SECRET_ACCESS_KEY="host-secret-aws" \
    SSH_AUTH_SOCK="/tmp/host-ssh-agent.sock" \
    RUSTC_WRAPPER="/usr/bin/false" \
    RUSTC_WORKSPACE_WRAPPER="/usr/bin/false" \
    /usr/local/bin/fabrica build "$B/recipe.toml" \
        --fetch-cmd /usr/local/bin/opifex-fetch \
        --fetch-dir "$MIRROR" \
        --out "$B/out-a" \
        --enforce-license \
        --jail \
        --jaild-socket "$SOCK" 2>&1)
rc=$?

kill "$WPID" 2>/dev/null || true
wait "$WPID" 2>/dev/null || true

printf '%s\n' "$out"
printf 'RC=%d\n' "$rc"
GUEST_RUN1
)
RUN1_RC=$(printf '%s\n' "$RUN1_OUT" | sed -n 's/^RC=//p' | tail -n 1)
LINE_A=$(printf '%s\n' "$RUN1_OUT" | grep '^org\.atrium\.fabricarust 1\.0\.0 sha256:' | tail -n 1)
if [ "$RUN1_RC" != "0" ]; then
    printf '%s\n' "$RUN1_OUT" | sed 's/^/    [run1] /'
fi
check "fabrica build --jail run 1 via opifex-fetch --dir (source+vendor, poisoned host env) succeeds" "0" "$RUN1_RC"

MNT_LIVE_OK=$(V "env B='$B' RUST_LAYER_REF='$RUST_LAYER_REF' sh -s" <<'GUEST_MNT' | tr -d '\r\n'
rust_m=$(grep "/var/lib/atrium/layers/$RUST_LAYER_REF on /var/db/atrium/fabrica/.*/root/atrium/toolchains/rust " "$B/mount-seen.txt" | head -n 1 || true)
src_m=$(grep '/root/build/src ' "$B/mount-seen.txt" | head -n 1 || true)
vend_m=$(grep '/root/build/vendor ' "$B/mount-seen.txt" | head -n 1 || true)
work_m=$(grep '/root/build/work ' "$B/mount-seen.txt" | head -n 1 || true)
if echo "$rust_m" | grep -q 'nullfs' \
    && echo "$rust_m" | grep -q 'read-only' \
    && echo "$rust_m" | grep -q 'nosuid' \
    && echo "$src_m" | grep -q 'nullfs' \
    && echo "$src_m" | grep -q 'read-only' \
    && echo "$src_m" | grep -q 'nosuid' \
    && echo "$src_m" | grep -q 'noexec' \
    && echo "$vend_m" | grep -q 'nullfs' \
    && echo "$vend_m" | grep -q 'read-only' \
    && echo "$vend_m" | grep -q 'nosuid' \
    && echo "$vend_m" | grep -q 'noexec' \
    && echo "$work_m" | grep -q 'nullfs' \
    && echo "$work_m" | grep -q 'nosuid' \
    && ! echo "$work_m" | grep -q 'read-only'; then
    echo yes
else
    printf 'no:rust=[%s] src=[%s] vend=[%s] work=[%s]' "$rust_m" "$src_m" "$vend_m" "$work_m"
fi
GUEST_MNT
)
check "live kernel mount table confirmed $RUST_LAYER_REF (ro,nosuid), /build/src (ro,nosuid,noexec), /build/vendor (ro,nosuid,noexec), /build/work (rw,nosuid)" "yes" "$MNT_LIVE_OK"

ELF_OK=$(V "f=\$(file '$B/out-a/bin/fabricarust' 2>&1); echo \"\$f\" | grep -q 'ELF 64-bit LSB' && echo \"\$f\" | grep -q '$ELF_ARCH_GREP' && echo \"\$f\" | grep -q 'FreeBSD' && echo \"\$f\" | grep -q 'stripped' && echo yes || echo \"no:\$f\"" | tr -d '\r\n')
check "built artifact is a real stripped FreeBSD ELF64 binary" "yes" "$ELF_OK"

EXPECTED_BIN_OUT="fabricarust dep=hello-dep-ok dep_file=/vendor/hello-dep-0.1.0/src/lib.rs file=src/main.rs proof=env_clean:vnet_unreachable:src_ro"
BIN_OUT=$(V "'$B/out-a/bin/fabricarust' 2>&1" | tr -d '\r\n')
check "built Rust binary prints dep=hello-dep-ok, remapped /vendor path, clean file, and build.rs isolation proof" "$EXPECTED_BIN_OUT" "$BIN_OUT"

COMP_OK=$(V "test -f '$B/out-a/components.index' \
    && [ \"\$(grep -c 'components\.index' '$B/out-a/content.index')\" -eq 1 ] \
    && grep -q '^component	cargo:hello-dep	0\.1\.0	' '$B/out-a/components.index' \
    && grep -q '^component	cargo:fabricarust	1\.0\.0	' '$B/out-a/components.index' \
    && echo yes || echo no" | tr -d '\r\n')
check "components.index exists, is bound in content.index, and records both cargo:hello-dep 0.1.0 and cargo:fabricarust 1.0.0" "yes" "$COMP_OK"

# Run 2: distinct host source directory + --vendor-archive -> byte-identical content + manifest SHA-256
RUN2_OUT=$(V "/usr/local/bin/fabrica build '$B/recipe.toml' \
    --source-dir '$B/deep/other-rust-src-b' \
    --vendor-archive '$MIRROR/mirror.example/fabricarust-vendor-1.0.0.tar.gz' \
    --out '$B/out-b' \
    --enforce-license \
    --jail \
    --jaild-socket '$SOCK' 2>&1; printf '\nRC=%d\n' \$?")
LINE_B=$(printf '%s\n' "$RUN2_OUT" | grep '^org\.atrium\.fabricarust 1\.0\.0 sha256:' | tail -n 1)
if [ -n "$LINE_A" ] && [ "$LINE_A" = "$LINE_B" ]; then
    ok "fabrica build --jail run 2 from distinct source dir B + --vendor-archive reproduces identical content+manifest SHA-256"
else
    printf '%s\n' "$RUN2_OUT" | sed 's/^/    [run2] /'
    bad "reproducibility mismatch: run1=[$LINE_A] run2=[$LINE_B]"
fi

SIGN_EXPECT_OK=$(V "env B='$B' sh -s" <<'GUEST_SIGN' | tr -d '\r\n'
set -e
cd "$B/keys"
for k in root1 root2 catalog platform dev; do
    openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt -out "$k.pem"
    chmod 0600 "$k.pem"
    openssl ec -in "$k.pem" -pubout -out "$k.pub" 2>/dev/null
done
/usr/local/bin/opifex sign --list "$B/out-a" > "$B/expect.txt"
/usr/local/bin/opifex sign "$B/out-b" --key "$B/keys/platform.pem" --expect "$B/expect.txt" >/dev/null
test -s "$B/out-b/atrium.toml.sig" && echo yes || echo no
GUEST_SIGN
)
check "opifex sign --expect accepts reproduced Cargo build and writes atrium.toml.sig" "yes" "$SIGN_EXPECT_OK"

echo "=== 3. SPDX --enforce-license negative control (vendored GPL-3.0-only crate)"
GPL_OK=$(V "env B='$B' LAYER_ARCH='$LAYER_ARCH' RUST_LAYER_REF='$RUST_LAYER_REF' SOCK='$SOCK' sh -s" <<'GUEST_GPL' | tr -d '\r\n'
set -u
rm -rf "$B/vendor-gpl" "$B/vendor-gpl.tar.gz" "$B/out-gpl" "$B/recipe-gpl.toml"
install -d -m 0755 -o root -g wheel "$B/vendor-gpl/hello-dep-0.1.0/src"
cat > "$B/vendor-gpl/hello-dep-0.1.0/Cargo.toml" <<'TOML'
[package]
name = "hello-dep"
version = "0.1.0"
edition = "2021"
license = "GPL-3.0-only"
TOML
cp "$B/vendor-stage/hello-dep-0.1.0/src/lib.rs" "$B/vendor-gpl/hello-dep-0.1.0/src/lib.rs"
cp "$B/vendor-stage/hello-dep-0.1.0/.cargo-checksum.json" "$B/vendor-gpl/hello-dep-0.1.0/.cargo-checksum.json"
tar --format ustar -czf "$B/vendor-gpl.tar.gz" -C "$B/vendor-gpl" hello-dep-0.1.0
GPL_VSHA=$(sha256 -q "$B/vendor-gpl.tar.gz")
LOCK_SHA=$(sha256 -q "$B/src-a/Cargo.lock")

cat > "$B/recipe-gpl.toml" <<REC
[package]
id = "org.atrium.fabricarust"
kind = "app"
version = "1.0.0"
license = "MIT OR Apache-2.0"

[source]
url = "https://mirror.example/fabricarust-1.0.0.tar.gz"
commit = "1111111111111111111111111111111111111111"
lock_sha256 = "$LOCK_SHA"
vendor_url = "https://mirror.example/fabricarust-vendor-gpl.tar.gz"
vendor_sha256 = "$GPL_VSHA"
source_date_epoch = 1700000000

[toolchain]
layers = ["$RUST_LAYER_REF"]
arch = "$LAYER_ARCH"

[build]
kind = "cargo"
manifest = "atrium.toml"
bins = ["fabricarust"]

[output]
strip = true

[limits]
timeout_secs = 600
max_ram_mb = 2048
max_procs = 128
pcpu = 400
REC

gpl_out=$(/usr/local/bin/fabrica build "$B/recipe-gpl.toml" \
    --source-dir "$B/src-a" \
    --vendor-archive "$B/vendor-gpl.tar.gz" \
    --out "$B/out-gpl" \
    --enforce-license \
    --jail \
    --jaild-socket "$SOCK" 2>&1)
gpl_rc=$?
leftover=$(ls -A "$B/out-gpl" 2>/dev/null | wc -l | tr -d ' ')
if [ "$gpl_rc" -ne 0 ] \
    && echo "$gpl_out" | grep -q 'license audit failed' \
    && echo "$gpl_out" | grep -q 'hello-dep 0\.1\.0' \
    && [ "$leftover" -eq 0 ]; then
    echo yes
else
    printf 'no:rc=%s:leftover=%s:out=%s' "$gpl_rc" "$leftover" "$(printf '%s' "$gpl_out" | tr '\n' ' ')"
fi
GUEST_GPL
)
check "SPDX --enforce-license rejects GPL-3.0-only vendored hello-dep (non-zero, zero bundle emitted)" "yes" "$GPL_OK"

echo "=== 4. End-to-end opifex source --fetch-cmd --fetch-dir --jail --install (VerifiedMatch + Diverged)"
CAT_SYNC_COUNT=$(V "env B='$B' LAYER_ARCH='$LAYER_ARCH' sh -s" <<'GUEST_CAT' | tr -d '\r\n'
set -e
cd "$B"
{
    echo 'schema = "atrium-catalog-root/1"'
    echo 'name = "FabricaRustTest"'
    echo 'version = 1'
    echo 'expires = 4000000000'
    echo 'threshold = 2'
    for k in root1 root2; do
        printf '\n[[key]]\npem = """%s"""\nroles = ["root"]\n' "$(cat "keys/$k.pub")"
    done
    printf '\n[[key]]\npem = """%s"""\nroles = ["catalog"]\n' "$(cat keys/catalog.pub)"
    printf '\n[[key]]\npem = """%s"""\nroles = ["platform"]\nprefixes = ["org.atrium."]\nkinds = ["app"]\n' "$(cat keys/platform.pub)"
} > root.toml
rm -rf cat cat-state prov.toml app.insula
mkdir -p cat cat-state
cp root.toml cat/root.toml
/usr/local/bin/opifex catalog root-sign cat --key keys/root1.pem --pub keys/root1.pub >/dev/null
/usr/local/bin/opifex catalog root-sign cat --key keys/root2.pem --pub keys/root2.pub >/dev/null
/usr/local/bin/fabrica provenance recipe.toml --out prov.toml --enforce-license >/dev/null
/usr/local/bin/opifex archive out-b app.insula >/dev/null
/usr/local/bin/opifex catalog add cat out-b --arch "$LAYER_ARCH" --archive app.insula --url https://mirror.example/fabricarust.insula --source prov.toml >/dev/null
/usr/local/bin/opifex catalog head cat --key keys/catalog.pem >/dev/null
/usr/local/bin/opifex catalog sync cat-state --from cat --root root.toml >/dev/null
/usr/local/bin/opifex catalog list cat-state | grep -c 'org\.atrium\.fabricarust'
GUEST_CAT
)
check "signed local catalog with Cargo SourceProvenance ($RUST_LAYER_REF, archive+vendor sha256) synced cleanly" "1" "$CAT_SYNC_COUNT"

VMATCH_OK=$(V "env B='$B' MIRROR='$MIRROR' LAYER_ARCH='$LAYER_ARCH' SOCK='$SOCK' sh -s" <<'GUEST_VMATCH' | tr -d '\r\n'
set -e
rm -rf "$B/src-rebuild-out" "$B/install-root-match"
install -d -m 0755 -o root -g wheel "$B/install-root-match"
out=$(/usr/local/bin/opifex source org.atrium.fabricarust \
    --fetch-cmd /usr/local/bin/opifex-fetch \
    --fetch-dir "$MIRROR" \
    --state "$B/cat-state" \
    --arch "$LAYER_ARCH" \
    --out "$B/src-rebuild-out" \
    --enforce-license \
    --jail \
    --jaild-socket "$SOCK" \
    --fabrica /usr/local/bin/fabrica \
    --install \
    --root "$B/install-root-match" 2>&1)
echo "$out" > "$B/vmatch.log"
if echo "$out" | grep -q 'installed verified rebuild org\.atrium\.fabricarust' \
    && test -f "$B/install-root-match/apps/org.atrium.fabricarust/atrium.toml" \
    && cmp -s "$B/out-b/atrium.toml.sig" "$B/install-root-match/apps/org.atrium.fabricarust/atrium.toml.sig" \
    && test -x "$B/install-root-match/apps/org.atrium.fabricarust/bin/fabricarust"; then
    echo yes
else
    printf 'no:%s' "$(printf '%s' "$out" | tr '\n' ' ')"
fi
GUEST_VMATCH
)
check "opifex source --fetch-cmd --fetch-dir --jail --install achieves VerifiedMatch and preserves org.atrium.fabricarust + atrium.toml.sig" "yes" "$VMATCH_OK"

VMATCH_RUN=$(V "'$B/install-root-match/apps/org.atrium.fabricarust/bin/fabricarust' 2>&1" | tr -d '\r\n')
check "VerifiedMatch installed Rust binary executes cleanly" "$EXPECTED_BIN_OUT" "$VMATCH_RUN"

# Diverged source: modify src/main.rs while keeping Cargo.lock identical.
DIV_REFUSE_OK=$(V "env B='$B' MIRROR='$MIRROR' LAYER_ARCH='$LAYER_ARCH' SOCK='$SOCK' sh -s" <<'GUEST_DIV1' | tr -d '\r\n'
set -e
rm -rf "$B/src-mod" "$B/div-out-1" "$B/install-root-div"
install -d -m 0755 -o root -g wheel "$B/src-mod/src" "$B/install-root-div"
cp "$B/src-a/Cargo.toml" "$B/src-a/Cargo.lock" "$B/src-a/build.rs" "$B/src-a/atrium.toml" "$B/src-mod/"
cat > "$B/src-mod/src/main.rs" <<'RS'
fn main() {
    println!(
        "fabricarust-modified dep={} dep_file={} file={} proof={}",
        hello_dep::tag(),
        hello_dep::loc(),
        file!(),
        env!("FABRICA_BUILD_PROOF")
    );
}
RS
out=$(/usr/local/bin/opifex source org.atrium.fabricarust \
    --source-dir "$B/src-mod" \
    --vendor-archive "$MIRROR/mirror.example/fabricarust-vendor-1.0.0.tar.gz" \
    --state "$B/cat-state" \
    --arch "$LAYER_ARCH" \
    --out "$B/div-out-1" \
    --enforce-license \
    --jail \
    --jaild-socket "$SOCK" \
    --fabrica /usr/local/bin/fabrica \
    --install \
    --root "$B/install-root-div" 2>&1)
echo "$out" > "$B/div-refuse.log"
if echo "$out" | grep -q 'diverged and was downgraded to dev\.local\.org\.atrium\.fabricarust' \
    && [ ! -e "$B/install-root-div/apps/org.atrium.fabricarust" ] \
    && [ ! -e "$B/install-root-div/apps/dev.local.org.atrium.fabricarust" ] \
    && [ ! -e "$B/div-out-1/atrium.toml.sig" ] \
    && grep -q 'id = "dev\.local\.org\.atrium\.fabricarust"' "$B/div-out-1/atrium.toml"; then
    echo yes
else
    printf 'no:%s' "$(printf '%s' "$out" | tr '\n' ' ')"
fi
GUEST_DIV1
)
check "modified source triggers Diverged, rewrites dev.local.org.atrium.fabricarust, writes zero .sig, and refuses publisher install" "yes" "$DIV_REFUSE_OK"

EXPECTED_MOD_OUT="fabricarust-modified dep=hello-dep-ok dep_file=/vendor/hello-dep-0.1.0/src/lib.rs file=src/main.rs proof=env_clean:vnet_unreachable:src_ro"
DIV_DEV_OK=$(V "env B='$B' MIRROR='$MIRROR' LAYER_ARCH='$LAYER_ARCH' SOCK='$SOCK' EXPECTED_MOD_OUT='$EXPECTED_MOD_OUT' sh -s" <<'GUEST_DIV2' | tr -d '\r\n'
set -e
rm -rf "$B/div-out-2" "$B/install-root-dev"
install -d -m 0755 -o root -g wheel "$B/install-root-dev"
out=$(/usr/local/bin/opifex source org.atrium.fabricarust \
    --source-dir "$B/src-mod" \
    --vendor-archive "$MIRROR/mirror.example/fabricarust-vendor-1.0.0.tar.gz" \
    --state "$B/cat-state" \
    --arch "$LAYER_ARCH" \
    --out "$B/div-out-2" \
    --enforce-license \
    --jail \
    --jaild-socket "$SOCK" \
    --fabrica /usr/local/bin/fabrica \
    --install \
    --root "$B/install-root-dev" \
    --dev-key "$B/keys/dev.pem" 2>&1)
echo "$out" > "$B/div-dev.log"
run_out=$("$B/install-root-dev/apps/dev.local.org.atrium.fabricarust/bin/fabricarust" 2>&1)
if [ ! -e "$B/install-root-dev/apps/org.atrium.fabricarust" ] \
    && test -s "$B/install-root-dev/apps/dev.local.org.atrium.fabricarust/atrium.toml.sig" \
    && [ "$run_out" = "$EXPECTED_MOD_OUT" ]; then
    echo yes
else
    printf 'no:run=[%s]:out=[%s]' "$run_out" "$(printf '%s' "$out" | tr '\n' ' ')"
fi
GUEST_DIV2
)
check "modified source with --dev-key installs strictly as dev.local.org.atrium.fabricarust and executes cleanly" "yes" "$DIV_DEV_OK"

echo "=== 5. Live jaild log audit and zero-leak teardown"
LOG_AUDIT_OK=$(V "grep -q 'dry_run=false' '$B/jaild.log' \
    && grep -q 'mounted per-jail devfs at /var/db/atrium/fabrica/.* ruleset 22' '$B/jaild.log' \
    && grep -q 'jaild: rctl for system-fabrica-' '$B/jaild.log' \
    && grep -q 'RemoveJail dropped 12 runtime mount(s) for system-fabrica-' '$B/jaild.log' \
    && grep -q 'jaild: RemoveJail system-fabrica-' '$B/jaild.log' \
    && echo yes || echo no" | tr -d '\r\n')
check "jaild live log confirms dry_run=false, devfs 22, rctl, and RemoveJail dropped 12 runtime mounts" "yes" "$LOG_AUDIT_OK"

ZERO_FINAL=$(V "printf '%s:%s:%s:%s' \
    \"\$(jls -dN name 2>/dev/null | grep -c '^system-fabrica-' || true)\" \
    \"\$(mount | grep -c '/var/db/atrium/fabrica' || true)\" \
    \"\$(rctl 2>/dev/null | grep -c 'jail:system-fabrica-' || true)\" \
    \"\$(ls -A /var/db/atrium/fabrica 2>/dev/null | wc -l | tr -d ' ')\"" | tr -d '\r\n')
check "final zero-leak teardown (0 jails, 0 mounts, 0 rctl rules, 0 /var/db/atrium/fabrica dirs)" "0:0:0:0" "$ZERO_FINAL"

gate_end
