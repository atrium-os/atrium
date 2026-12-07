#!/bin/sh
# Live non-dry-run FreeBSD jaild M2 verification gate for Fabrica
# (docs/spec/fabrica.md §4.2, §4.4, §5–§6; docs/spec/opifex.md §10.5).
#
# Runs on the HOST with a FreeBSD VM already booted via `scripts/cloud-vm.sh up`:
#
#   ARCH=amd64 MEM=2G SMP=2 sh scripts/cloud-vm.sh up
#   ARCH=amd64 VSSH_CONNECT_TIMEOUT=30 sh scripts/vm-fabrica-m2-check.sh
#   ARCH=amd64 sh scripts/cloud-vm.sh down
#
# Proves real FreeBSD kernel enforcement through a live, non-dry-run
# `atrium-jaild serve` daemon:
#   - devfs_ruleset = 22 loaded from etc/atrium.devfs.rules and verified non-empty
#   - _fabrica (65058:65058) unprivileged build identity with zero extra groups
#   - real nullfs mounts (ro,nosuid,noexec on /build/src; rw,nosuid on /build/work)
#   - signed c-dev@1 toolchain layer compiling a real FreeBSD ELF binary via /usr/bin/cc
#   - cross-directory reproducibility (identical content + manifest SHA-256, opifex sign --expect)
#   - end-to-end `opifex source --jail --install` for both VerifiedMatch and Diverged (dev.local.*)
#   - live kernel isolation probes: EROFS on /build/src, EACCES on noexec /build/src,
#     ENOENT on /etc/atrium, /var/db/arca, /atrium/sockets, /dev/mem, /dev/kmem, /dev/bpf, /dev/pci,
#     empty vnet=new (zero non-loopback NICs, ENETUNREACH on TCP/UDP, EPERM on raw sockets)
#   - live kernel rctl (kern.racct.enable=1): all 4 rules observed live + active
#     memoryuse:sigkill=64M SIGKILL (status 137 collected via pdwait(2)) + wall-clock Reap(Kill)
#   - zero-leak teardown (0 jails including dying, 0 mounts, 0 rctl rules, 0 leftover dirs)
set -u

ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib/gate.sh"
gate_begin fabrica-m2 36

export ARCH=${ARCH:-amd64}
export VSSH_CONNECT_TIMEOUT=${VSSH_CONNECT_TIMEOUT:-30}
VM_SSH_PORT=${VM_SSH_PORT:-2222}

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

SSH_OPTS="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR -o ConnectTimeout=$VSSH_CONNECT_TIMEOUT"
V() { "$ROOT/scripts/vssh" "$@"; }

TGT=${CARGO_TARGET_DIR:-$ROOT/portcullis/target}
RUN_ID="fabrica-m2-$$"
B="/var/tmp/$RUN_ID"
SOCKDIR="/var/run/atrium/fabrica-m2"
SOCK="$SOCKDIR/jaild.sock"
STATE="$SOCKDIR/jaild.state.toml"
PIDFILE="$SOCKDIR/jaild.pid"
SENTINEL_ATRIUM="/etc/atrium/.fabrica-m2-sentinel"
SENTINEL_ARCA="/var/db/arca/.fabrica-m2-sentinel"
SENTINEL_SOCK="/atrium/sockets/.fabrica-m2-sentinel"
GUEST_STAGED=0

cleanup() {
    if [ "$GUEST_STAGED" = 1 ]; then
        V "env PIDFILE='$PIDFILE' SOCKDIR='$SOCKDIR' B='$B' SENTINEL_ATRIUM='$SENTINEL_ATRIUM' SENTINEL_ARCA='$SENTINEL_ARCA' SENTINEL_SOCK='$SENTINEL_SOCK' sh -s" <<'GUEST_CLEANUP' >/dev/null 2>&1 || true
if [ -s "$PIDFILE" ]; then
    kill "$(cat "$PIDFILE")" 2>/dev/null || true
    sleep 1
    kill -9 "$(cat "$PIDFILE")" 2>/dev/null || true
fi
# Destroy any test build jail and unmount any leftover test mounts if aborted mid-run.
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
/usr/local/bin/opifex layer remove c-dev@1 >/dev/null 2>&1 || true
rm -f "$SENTINEL_ATRIUM" "$SENTINEL_ARCA" "$SENTINEL_SOCK"
rm -rf "$SOCKDIR" "$B" /var/db/atrium/fabrica
GUEST_CLEANUP
    fi
}
trap cleanup EXIT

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

echo "=== 0. cross-build ($TARGET) and stage onto live FreeBSD guest"
(
    cd "$ROOT/portcullis" && \
    RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" \
        -p jaild -p fabrica -p opifex \
        --bin atrium-jaild --bin fabrica --bin opifex --bin opifex-fetch
) || gate_abort "cross-build failed for $TARGET"
ok "cross-built atrium-jaild, fabrica, opifex, opifex-fetch ($TARGET)"

V "true" >/dev/null 2>&1 || gate_abort "cannot reach FreeBSD VM via vssh (run ARCH=$ARCH sh scripts/cloud-vm.sh up)"

V "rm -rf '$B' '$SOCKDIR' && install -d -m 0755 -o root -g wheel '$B' && install -d -m 0700 -o root -g wheel '$B/keys' && install -d -m 0755 -o root -g wheel /var/run/atrium && install -d -m 0700 -o root -g wheel '$SOCKDIR'" \
    || gate_abort "failed to create guest staging directories"
GUEST_STAGED=1

for bin in atrium-jaild fabrica opifex opifex-fetch; do
    stage_file "$TGT/$TARGET/release/$bin" "$B/$bin"
done
stage_file "$ROOT/etc/atrium.devfs.rules" "$B/atrium.devfs.rules"
stage_file "$ROOT/etc/jaild.policy.toml" "$B/jaild.policy.toml"
ok "staged binaries + etc/atrium.devfs.rules + etc/jaild.policy.toml (sha256 verified)"

echo "=== 1. guest kernel prerequisites, real live atrium-jaild serve, and signed c-dev@1 layer"
V "env B='$B' SOCKDIR='$SOCKDIR' SOCK='$SOCK' STATE='$STATE' PIDFILE='$PIDFILE' sh -s" <<'GUEST_SETUP' || gate_abort "guest prerequisite setup failed"
set -e
install -d -m 0755 -o root -g wheel /usr/local/bin /usr/local/sbin /usr/local/libexec
install -m 0755 -o root -g wheel "$B/atrium-jaild" /usr/local/bin/atrium-jaild
install -m 0755 -o root -g wheel "$B/fabrica" /usr/local/bin/fabrica
install -m 0755 -o root -g wheel "$B/opifex" /usr/local/bin/opifex
install -m 0755 -o root -g wheel "$B/opifex-fetch" /usr/local/bin/opifex-fetch

# Ensure _fabrica (65058:65058) exists.
pw groupshow _fabrica >/dev/null 2>&1 || pw groupadd _fabrica -g 65058
pw usershow _fabrica >/dev/null 2>&1 || pw useradd _fabrica -u 65058 -g 65058 -d /nonexistent -s /usr/sbin/nologin -c "Fabrica build jail"

# Load stock defaults + etc/atrium.devfs.rules (do not run rc.subr under set -e).
set +e
. /etc/rc.subr
load_rc_config devfs
devfs_rulesets_from_file /etc/defaults/devfs.rules
rc_def=$?
devfs_rulesets_from_file "$B/atrium.devfs.rules"
rc_atr=$?
set -e
[ "$rc_def" -eq 0 ] && [ "$rc_atr" -eq 0 ]

# Build guest-local policy copy enabling resource_control (repo etc/jaild.policy.toml untouched).
cp "$B/jaild.policy.toml" "$B/guest-jaild.policy.toml"
printf '\n[resource_control]\nallow_rctl = true\nallow_reap = true\n' >> "$B/guest-jaild.policy.toml"

# Native C Ping client for jaild's length-prefixed JSON protocol.
cat > "$B/jaild-ping.c" <<'C'
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc != 2) return 2;
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) { perror("socket"); return 1; }
    struct sockaddr_un sa;
    memset(&sa, 0, sizeof(sa));
    sa.sun_family = AF_UNIX;
    if (strlen(argv[1]) >= sizeof(sa.sun_path)) return 2;
    strcpy(sa.sun_path, argv[1]);
    if (connect(fd, (struct sockaddr *)&sa, sizeof(sa)) < 0) {
        fprintf(stderr, "connect: %s\n", strerror(errno));
        close(fd);
        return 1;
    }
    const char *req = "{\"kind\":\"ping\"}";
    uint32_t len = (uint32_t)strlen(req);
    unsigned char hdr[4] = {
        (unsigned char)(len & 0xff),
        (unsigned char)((len >> 8) & 0xff),
        (unsigned char)((len >> 16) & 0xff),
        (unsigned char)((len >> 24) & 0xff),
    };
    if (write(fd, hdr, 4) != 4 || write(fd, req, len) != (ssize_t)len) {
        perror("write");
        close(fd);
        return 1;
    }
    unsigned char rhdr[4];
    if (read(fd, rhdr, 4) != 4) {
        perror("read hdr");
        close(fd);
        return 1;
    }
    uint32_t rlen = (uint32_t)rhdr[0]
        | ((uint32_t)rhdr[1] << 8)
        | ((uint32_t)rhdr[2] << 16)
        | ((uint32_t)rhdr[3] << 24);
    if (rlen == 0 || rlen > 4096) {
        close(fd);
        return 1;
    }
    char buf[4097];
    ssize_t n = read(fd, buf, rlen);
    if (n != (ssize_t)rlen) {
        perror("read body");
        close(fd);
        return 1;
    }
    buf[rlen] = '\0';
    printf("%s\n", buf);
    close(fd);
    return strcmp(buf, "{\"kind\":\"ok\"}") == 0 ? 0 : 1;
}
C
/usr/bin/cc -O2 -Wall -Wextra -o "$B/jaild-ping" "$B/jaild-ping.c"
chmod 0755 "$B/jaild-ping"

# Start REAL LIVE atrium-jaild serve (NOT --dry-run).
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
check "live atrium-jaild serve running (dry_run=false) on 0600 root socket" "yes" "$JAILD_LIVE_OK"

PING_OUT=$(V "'$B/jaild-ping' '$SOCK' 2>&1" | tr -d '\r\n')
check "live atrium-jaild responds to Ping with {\"kind\":\"ok\"}" '{"kind":"ok"}' "$PING_OUT"

NONROOT_DENIED=$(V "if su -m _fabrica -c \"'$B/jaild-ping' '$SOCK'\" >/dev/null 2>&1; then echo allowed; else echo denied; fi" | tr -d '\r\n')
check "non-root (_fabrica) cannot connect to root-only jaild socket" "denied" "$NONROOT_DENIED"

# Build, sign, and install test c-dev@1 toolchain layer invoking real /usr/bin/cc.
V "env B='$B' LAYER_ARCH='$LAYER_ARCH' sh -s" <<'GUEST_LAYER' || gate_abort "failed to pack/install signed c-dev@1 layer"
set -e
rm -rf "$B/c-dev-stage" "$B/layer-keys"
install -d -m 0755 "$B/c-dev-stage/bin"
install -d -m 0700 "$B/layer-keys"

openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt -out "$B/layer-keys/layer.key"
chmod 0600 "$B/layer-keys/layer.key"
openssl ec -in "$B/layer-keys/layer.key" -pubout -out "$B/layer-keys/layer.pem" 2>/dev/null

# Deterministic POSIX cmake driver inside c-dev@1 invoking real /usr/bin/cc.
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
    probe_src=$(sed -n 's/^FABRICA_PROBE=//p' "$src_dir/CMakeLists.txt")
    if [ -n "$probe_src" ]; then
        /usr/bin/cc -O2 -Wall -Wextra -o "$build_dir/probe" "$src_dir/$probe_src"
        "$build_dir/probe" "$build_dir"
    fi
    if [ -n "$bin_name" ] && [ -n "$src_file" ]; then
        # shellcheck disable=SC2086
        /usr/bin/cc -I"$build_dir" $c_flags $ld_flags -o "$build_dir/$bin_name" "$src_dir/$src_file"
    fi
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
summary = "Signed C/CMake test layer for Fabrica M2 live jaild gate"
TOML

/usr/local/bin/opifex layer pack "$B/c-dev-stage" --manifest "$B/c-dev.toml" --sign "$B/layer-keys/layer.key" >/dev/null
/usr/local/bin/opifex layer remove c-dev@1 >/dev/null 2>&1 || true
/usr/local/bin/opifex layer install "$B/c-dev-stage" --keys "$B/layer-keys" --arch "$LAYER_ARCH" >/dev/null
GUEST_LAYER

LAYER_OK=$(V "/usr/local/bin/opifex layer list | grep -q 'c-dev@1' && test -x /var/lib/atrium/layers/c-dev@1/bin/cmake && echo yes || echo no" | tr -d '\r\n')
check "signed c-dev@1 toolchain layer installed into /var/lib/atrium/layers/c-dev@1" "yes" "$LAYER_OK"

echo "=== 2. positive live jaild build + cross-dir reproducibility + opifex sign --expect"
V "env B='$B' LAYER_ARCH='$LAYER_ARCH' sh -s" <<'GUEST_POS' || gate_abort "failed to prepare positive fixture"
set -e
rm -rf "$B/src-a" "$B/deep/other-src-b" "$B/out-a" "$B/out-b"
mkdir -p "$B/src-a" "$B/deep/other-src-b"

cat > "$B/src-a/main.c" <<'MAIN'
#include <stdio.h>
int main(void) {
    printf("hello-from-fabrica-jail file=%s\n", __FILE__);
    return 0;
}
MAIN
cat > "$B/src-a/CMakeLists.txt" <<'CM'
# Fabrica M2 positive reproducible C fixture
FABRICA_BIN=hello-fabrica
FABRICA_SRC=main.c
CM
cat > "$B/src-a/atrium.toml" <<'AT'
[app]
id = "org.atrium.fabricam2"
name = "Fabrica M2 Demo"
version = "1.0.0"
entry = "bin/hello-fabrica"
description = "Live jaild M2 verification app"
AT

# Identical source staged at a deliberately different host path for run 2.
cp "$B/src-a/main.c" "$B/src-a/CMakeLists.txt" "$B/src-a/atrium.toml" "$B/deep/other-src-b/"

LOCK_SHA=$(sha256 -q "$B/src-a/CMakeLists.txt")
cat > "$B/recipe.toml" <<REC
[package]
id = "org.atrium.fabricam2"
kind = "app"
version = "1.0.0"
license = "MIT"

[source]
url = "https://github.com/atrium-os/fabrica-m2-fixture.git"
commit = "1111111111111111111111111111111111111111"
lock_sha256 = "$LOCK_SHA"
source_date_epoch = 1700000000

[toolchain]
layers = ["c-dev@1"]
arch = "$LAYER_ARCH"

[build]
kind = "cmake"
manifest = "atrium.toml"
bins = ["hello-fabrica"]

[output]
strip = true

[limits]
timeout_secs = 120
max_ram_mb = 256
max_procs = 64
pcpu = 400
REC
GUEST_POS

RUN1_OUT=$(V "/usr/local/bin/fabrica build '$B/recipe.toml' --source-dir '$B/src-a' --out '$B/out-a' --enforce-license --jail --jaild-socket '$SOCK' 2>&1; printf '\nRC=%d\n' \$?")
RUN1_RC=$(printf '%s\n' "$RUN1_OUT" | sed -n 's/^RC=//p' | tail -n 1)
LINE_A=$(printf '%s\n' "$RUN1_OUT" | grep '^org\.atrium\.fabricam2 1\.0\.0 sha256:' | tail -n 1)
check "fabrica build --jail run 1 succeeds from source dir A" "0" "$RUN1_RC"

ELF_OK=$(V "f=\$(file '$B/out-a/bin/hello-fabrica' 2>&1); echo \"\$f\" | grep -q 'ELF 64-bit LSB executable' && echo \"\$f\" | grep -q '$ELF_ARCH_GREP' && echo \"\$f\" | grep -q 'FreeBSD' && echo \"\$f\" | grep -q 'stripped' && echo yes || echo \"no:\$f\"" | tr -d '\r\n')
check "built artifact is a real stripped FreeBSD ELF64 executable" "yes" "$ELF_OK"

BIN_OUT=$(V "'$B/out-a/bin/hello-fabrica' 2>&1" | tr -d '\r\n')
check "built FreeBSD binary runs and remaps __FILE__ to /src/main.c" "hello-from-fabrica-jail file=/src/main.c" "$BIN_OUT"

COMP_BOUND=$(V "test -f '$B/out-a/components.index' && [ \"\$(grep -c 'components\.index' '$B/out-a/content.index')\" -eq 1 ] && echo yes || echo no" | tr -d '\r\n')
check "components.index exists and is bound inside content.index" "yes" "$COMP_BOUND"

RUN2_OUT=$(V "/usr/local/bin/fabrica build '$B/recipe.toml' --source-dir '$B/deep/other-src-b' --out '$B/out-b' --enforce-license --jail --jaild-socket '$SOCK' 2>&1; printf '\nRC=%d\n' \$?")
LINE_B=$(printf '%s\n' "$RUN2_OUT" | grep '^org\.atrium\.fabricam2 1\.0\.0 sha256:' | tail -n 1)
if [ -n "$LINE_A" ] && [ "$LINE_A" = "$LINE_B" ]; then
    ok "fabrica build --jail run 2 from distinct source dir B reproduces identical content+manifest SHA-256"
else
    bad "reproducibility mismatch: run1=[$LINE_A] run2=[$LINE_B]"
fi

# Generate test keys for signing, catalog publication, and local dev downgrade.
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
check "opifex sign --expect accepts reproduced build and writes atrium.toml.sig" "yes" "$SIGN_EXPECT_OK"

ZERO_POS=$(V "printf '%s:%s:%s:%s' \
    \"\$(jls -dN name 2>/dev/null | grep -c '^system-fabrica-' || true)\" \
    \"\$(mount | grep -c '/var/db/atrium/fabrica' || true)\" \
    \"\$(rctl 2>/dev/null | grep -c 'jail:system-fabrica-' || true)\" \
    \"\$(ls -A /var/db/atrium/fabrica 2>/dev/null | wc -l | tr -d ' ')\"" | tr -d '\r\n')
check "zero-leak teardown after positive builds (0 jails, 0 mounts, 0 rctl, 0 dirs)" "0:0:0:0" "$ZERO_POS"

echo "=== 3. end-to-end opifex source --jail --install (VerifiedMatch + Diverged)"
CAT_SYNC_COUNT=$(V "env B='$B' LAYER_ARCH='$LAYER_ARCH' sh -s" <<'GUEST_CAT' | tr -d '\r\n'
set -e
cd "$B"
{
    echo 'schema = "atrium-catalog-root/1"'
    echo 'name = "FabricaM2Test"'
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
/usr/local/bin/opifex catalog add cat out-b --arch "$LAYER_ARCH" --archive app.insula --url https://example.org/app.insula --source prov.toml >/dev/null
/usr/local/bin/opifex catalog head cat --key keys/catalog.pem >/dev/null
/usr/local/bin/opifex catalog sync cat-state --from cat --root root.toml >/dev/null
/usr/local/bin/opifex catalog list cat-state | grep -c 'org\.atrium\.fabricam2'
GUEST_CAT
)
check "signed local catalog with SourceProvenance synced cleanly" "1" "$CAT_SYNC_COUNT"

VMATCH_OK=$(V "env B='$B' LAYER_ARCH='$LAYER_ARCH' SOCK='$SOCK' sh -s" <<'GUEST_VMATCH' | tr -d '\r\n'
set -e
rm -rf "$B/src-rebuild-out" "$B/install-root-match"
install -d -m 0755 -o root -g wheel "$B/install-root-match"
out=$(/usr/local/bin/opifex source org.atrium.fabricam2 \
    --source-dir "$B/src-a" \
    --state "$B/cat-state" \
    --arch "$LAYER_ARCH" \
    --out "$B/src-rebuild-out" \
    --jail \
    --jaild-socket "$SOCK" \
    --fabrica /usr/local/bin/fabrica \
    --install \
    --root "$B/install-root-match" 2>&1)
echo "$out" > "$B/vmatch.log"
echo "$out" | grep -q 'installed verified rebuild org\.atrium\.fabricam2' \
    && test -f "$B/install-root-match/apps/org.atrium.fabricam2/atrium.toml" \
    && test -s "$B/install-root-match/apps/org.atrium.fabricam2/atrium.toml.sig" \
    && test -x "$B/install-root-match/apps/org.atrium.fabricam2/bin/hello-fabrica" \
    && echo yes || echo no
GUEST_VMATCH
)
check "opifex source --jail --install (VerifiedMatch) installs under publisher id" "yes" "$VMATCH_OK"

VMATCH_RUN=$(V "'$B/install-root-match/apps/org.atrium.fabricam2/bin/hello-fabrica' 2>&1" | tr -d '\r\n')
check "VerifiedMatch installed FreeBSD binary executes cleanly" "hello-from-fabrica-jail file=/src/main.c" "$VMATCH_RUN"

# Diverged source: modify main.c while keeping CMakeLists.txt lockfile identical.
DIV_REFUSE_OK=$(V "env B='$B' LAYER_ARCH='$LAYER_ARCH' SOCK='$SOCK' sh -s" <<'GUEST_DIV1' | tr -d '\r\n'
set -e
rm -rf "$B/src-mod" "$B/div-out-1" "$B/install-root-div"
mkdir -p "$B/src-mod"
cp "$B/src-a/CMakeLists.txt" "$B/src-a/atrium.toml" "$B/src-mod/"
cat > "$B/src-mod/main.c" <<'MAIN'
#include <stdio.h>
int main(void) {
    printf("hello-from-modified-source file=%s\n", __FILE__);
    return 0;
}
MAIN
install -d -m 0755 -o root -g wheel "$B/install-root-div"
out=$(/usr/local/bin/opifex source org.atrium.fabricam2 \
    --source-dir "$B/src-mod" \
    --state "$B/cat-state" \
    --arch "$LAYER_ARCH" \
    --out "$B/div-out-1" \
    --jail \
    --jaild-socket "$SOCK" \
    --fabrica /usr/local/bin/fabrica \
    --install \
    --root "$B/install-root-div" 2>&1)
echo "$out" > "$B/div-refuse.log"
echo "$out" | grep -q 'diverged and was downgraded to dev\.local\.org\.atrium\.fabricam2' \
    && [ ! -e "$B/install-root-div/apps/org.atrium.fabricam2" ] \
    && [ ! -e "$B/install-root-div/apps/dev.local.org.atrium.fabricam2" ] \
    && [ ! -e "$B/div-out-1/atrium.toml.sig" ] \
    && grep -q 'id = "dev\.local\.org\.atrium\.fabricam2"' "$B/div-out-1/atrium.toml" \
    && echo yes || echo no
GUEST_DIV1
)
check "modified source triggers Diverged and refuses publisher install (no --dev-key)" "yes" "$DIV_REFUSE_OK"

DIV_DEV_OK=$(V "env B='$B' LAYER_ARCH='$LAYER_ARCH' SOCK='$SOCK' sh -s" <<'GUEST_DIV2' | tr -d '\r\n'
set -e
rm -rf "$B/div-out-2" "$B/install-root-dev"
install -d -m 0755 -o root -g wheel "$B/install-root-dev"
out=$(/usr/local/bin/opifex source org.atrium.fabricam2 \
    --source-dir "$B/src-mod" \
    --state "$B/cat-state" \
    --arch "$LAYER_ARCH" \
    --out "$B/div-out-2" \
    --jail \
    --jaild-socket "$SOCK" \
    --fabrica /usr/local/bin/fabrica \
    --install \
    --root "$B/install-root-dev" \
    --dev-key "$B/keys/dev.pem" 2>&1)
echo "$out" > "$B/div-dev.log"
run_out=$("$B/install-root-dev/apps/dev.local.org.atrium.fabricam2/bin/hello-fabrica" 2>&1)
[ ! -e "$B/install-root-dev/apps/org.atrium.fabricam2" ] \
    && test -s "$B/install-root-dev/apps/dev.local.org.atrium.fabricam2/atrium.toml.sig" \
    && [ "$run_out" = "hello-from-modified-source file=/src/main.c" ] \
    && echo yes || echo "no:$run_out"
GUEST_DIV2
)
check "modified source with --dev-key installs strictly as dev.local.org.atrium.fabricam2" "yes" "$DIV_DEV_OK"

echo "=== 4. real kernel isolation probes inside live atrium-jaild build jails"
HOST_POS_OK=$(V "env SENTINEL_ATRIUM='$SENTINEL_ATRIUM' SENTINEL_ARCA='$SENTINEL_ARCA' SENTINEL_SOCK='$SENTINEL_SOCK' sh -s" <<'GUEST_HOSTPOS' | tr -d '\r\n'
set -e
mkdir -p /etc/atrium /var/db/arca /atrium/sockets
printf 'host-secret\n' > "$SENTINEL_ATRIUM"
printf 'host-secret\n' > "$SENTINEL_ARCA"
printf 'host-secret\n' > "$SENTINEL_SOCK"
non_lo=$(ifconfig -l | tr ' ' '\n' | grep -cv '^lo0$' || true)
test -f "$SENTINEL_ATRIUM" \
    && test -f "$SENTINEL_ARCA" \
    && test -f "$SENTINEL_SOCK" \
    && test -c /dev/mem \
    && test -c /dev/kmem \
    && test -c /dev/bpf \
    && test -c /dev/pci \
    && [ "$non_lo" -ge 1 ] \
    && echo yes || echo no
GUEST_HOSTPOS
)
check "host positive controls exist (/etc/atrium, /var/db/arca, /atrium/sockets, /dev/mem, non-lo NIC)" "yes" "$HOST_POS_OK"

# Prepare hostile isolation probe project: isolation_probe.c executes inside
# the live build jail as _fabrica (65058:65058) and writes verified kernel errno
# proofs into /build/work/build/probe_facts.h, which main.c compiles into the ELF.
V "env B='$B' LAYER_ARCH='$LAYER_ARCH' sh -s" <<'GUEST_PROBE_PREP' || gate_abort "failed to prepare isolation probe fixture"
set -e
rm -rf "$B/probe-src" "$B/probe-out"
mkdir -p "$B/probe-src"

cat > "$B/probe-src/noexec_test.sh" <<'SH'
#!/bin/sh
echo SHOULD_NEVER_EXEC
SH
chmod 0755 "$B/probe-src/noexec_test.sh"

cat > "$B/probe-src/isolation_probe.c" <<'C'
#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <ifaddrs.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

static int check_enoent(const char *path) {
    struct stat st;
    errno = 0;
    if (stat(path, &st) == 0) return -1;
    return errno == ENOENT ? 0 : errno;
}

int main(int argc, char **argv) {
    if (argc < 2) return 2;
    char out_path[512];
    snprintf(out_path, sizeof(out_path), "%s/probe_facts.h", argv[1]);
    FILE *out = fopen(out_path, "w");
    if (!out) { perror("fopen probe_facts.h"); return 3; }

    int fail = 0;

    /* 1. Credentials & supplementary groups */
    uid_t uid = getuid(), euid = geteuid();
    gid_t gid = getgid(), egid = getegid();
    gid_t gids[32];
    int ng = getgroups(32, gids);
    int extra_bad = 0;
    if (ng < 0) extra_bad = 1;
    for (int i = 0; i < ng; i++) {
        if (gids[i] != 65058) extra_bad++;
    }
    int creds_ok = (uid == 65058 && euid == 65058 && gid == 65058 && egid == 65058 && extra_bad == 0);
    if (!creds_ok) fail = 1;

    /* 2. devfs_ruleset = 22 */
    int fd_null = open("/dev/null", O_RDWR);
    int fd_urand = open("/dev/urandom", O_RDONLY);
    int null_ok = (fd_null >= 0);
    int urand_ok = (fd_urand >= 0);
    if (fd_null >= 0) close(fd_null);
    if (fd_urand >= 0) close(fd_urand);
    int r_mem = check_enoent("/dev/mem");
    int r_kmem = check_enoent("/dev/kmem");
    int r_bpf = check_enoent("/dev/bpf");
    int r_pci = check_enoent("/dev/pci");
    int devfs_ok = (null_ok && urand_ok && r_mem == 0 && r_kmem == 0 && r_bpf == 0 && r_pci == 0);
    if (!devfs_ok) fail = 1;

    /* 3. Read-only + noexec /build/src:
     * - O_CREAT on 0755 root:wheel dir fails with EACCES (or EROFS)
     * - O_WRONLY and unlink() on existing file hit MNT_RDONLY and return EROFS (30)
     * - execve() on 0755 file hits MNT_NOEXEC and returns EACCES (13) */
    errno = 0;
    int fd_pwn = open("/build/src/pwn", O_CREAT | O_WRONLY, 0644);
    int err_pwn = errno;
    if (fd_pwn >= 0) close(fd_pwn);

    errno = 0;
    int fd_mod = open("/build/src/main.c", O_WRONLY);
    int err_mod = errno;
    if (fd_mod >= 0) close(fd_mod);

    errno = 0;
    int r_unl = unlink("/build/src/main.c");
    int err_unl = errno;

    int ro_ok = (fd_pwn < 0 && (err_pwn == EROFS || err_pwn == EACCES)
                 && fd_mod < 0 && err_mod == EROFS
                 && r_unl < 0 && err_unl == EROFS);
    if (!ro_ok) fail = 1;

    struct stat nx_st;
    int nx_exists = (stat("/build/src/noexec_test.sh", &nx_st) == 0 && (nx_st.st_mode & 0111) != 0);
    int noexec_ok = 0;
    int exec_err = 0;
    if (nx_exists) {
        pid_t pid = fork();
        if (pid == 0) {
            char *av[] = { "/build/src/noexec_test.sh", NULL };
            char *ev[] = { NULL };
            execve("/build/src/noexec_test.sh", av, ev);
            int e = errno;
            _exit(e == EACCES ? 77 : (e & 0x7f));
        } else if (pid > 0) {
            int st = 0;
            if (waitpid(pid, &st, 0) == pid && WIFEXITED(st)) {
                if (WEXITSTATUS(st) == 77) {
                    noexec_ok = 1;
                    exec_err = EACCES;
                } else {
                    exec_err = WEXITSTATUS(st);
                }
            }
        }
    }
    if (!noexec_ok) fail = 1;

    /* 4. Secret/host filesystem isolation */
    int r_atr = check_enoent("/etc/atrium");
    int r_atr_s = check_enoent("/etc/atrium/.fabrica-m2-sentinel");
    int r_arc = check_enoent("/var/db/arca");
    int r_arc_s = check_enoent("/var/db/arca/.fabrica-m2-sentinel");
    int r_sck = check_enoent("/atrium/sockets");
    int r_sck_s = check_enoent("/atrium/sockets/.fabrica-m2-sentinel");
    int r_hom = check_enoent("/usr/home");
    int r_roo = check_enoent("/root");
    int r_pwd = check_enoent("/etc/master.passwd");
    int secrets_ok = (r_atr == 0 && r_atr_s == 0 && r_arc == 0 && r_arc_s == 0
                      && r_sck == 0 && r_sck_s == 0 && r_hom == 0 && r_roo == 0 && r_pwd == 0);
    if (!secrets_ok) fail = 1;

    /* 5. Empty vnet = new network isolation */
    struct ifaddrs *ifa = NULL;
    int non_lo = 0;
    if (getifaddrs(&ifa) == 0) {
        for (struct ifaddrs *p = ifa; p != NULL; p = p->ifa_next) {
            if (p->ifa_name && strcmp(p->ifa_name, "lo0") != 0) non_lo++;
        }
        freeifaddrs(ifa);
    } else {
        non_lo = -1;
    }

    int tcp1_err = 0, tcp2_err = 0, udp_err = 0, raw_err = 0;
    int s1 = socket(AF_INET, SOCK_STREAM, 0);
    if (s1 >= 0) {
        struct sockaddr_in dst;
        memset(&dst, 0, sizeof(dst));
        dst.sin_family = AF_INET;
        dst.sin_port = htons(80);
        inet_pton(AF_INET, "1.1.1.1", &dst.sin_addr);
        errno = 0;
        if (connect(s1, (struct sockaddr *)&dst, sizeof(dst)) < 0) tcp1_err = errno;
        close(s1);
    }
    int s2 = socket(AF_INET, SOCK_STREAM, 0);
    if (s2 >= 0) {
        struct sockaddr_in dst;
        memset(&dst, 0, sizeof(dst));
        dst.sin_family = AF_INET;
        dst.sin_port = htons(80);
        inet_pton(AF_INET, "10.0.2.2", &dst.sin_addr);
        errno = 0;
        if (connect(s2, (struct sockaddr *)&dst, sizeof(dst)) < 0) tcp2_err = errno;
        close(s2);
    }
    int su = socket(AF_INET, SOCK_DGRAM, 0);
    if (su >= 0) {
        struct sockaddr_in dst;
        memset(&dst, 0, sizeof(dst));
        dst.sin_family = AF_INET;
        dst.sin_port = htons(53);
        inet_pton(AF_INET, "1.1.1.1", &dst.sin_addr);
        errno = 0;
        if (sendto(su, "hi", 2, 0, (struct sockaddr *)&dst, sizeof(dst)) < 0) udp_err = errno;
        close(su);
    }
    errno = 0;
    int sr = socket(AF_INET, SOCK_RAW, IPPROTO_ICMP);
    if (sr < 0) raw_err = errno; else close(sr);

    int vnet_ok = (non_lo == 0 && tcp1_err == ENETUNREACH && tcp2_err == ENETUNREACH && udp_err == ENETUNREACH && raw_err == EPERM);
    if (!vnet_ok) fail = 1;

    fprintf(out, "#define PROBE_FACTS \\\n");
    fprintf(out, "  \"CREDS=%s uid=%u euid=%u gid=%u egid=%u extra_bad=%d\\n\" \\\n",
            creds_ok ? "OK" : "FAIL", (unsigned)uid, (unsigned)euid, (unsigned)gid, (unsigned)egid, extra_bad);
    fprintf(out, "  \"DEVFS=%s null=%d urandom=%d mem=%d kmem=%d bpf=%d pci=%d\\n\" \\\n",
            devfs_ok ? "OK" : "FAIL", null_ok, urand_ok, r_mem, r_kmem, r_bpf, r_pci);
    fprintf(out, "  \"SRC_RO_NOEXEC=%s pwn=%d mod=%d unl=%d exec=%d nx_exists=%d\\n\" \\\n",
            (ro_ok && noexec_ok) ? "OK" : "FAIL", err_pwn, err_mod, err_unl, exec_err, nx_exists);
    fprintf(out, "  \"SECRETS=%s atrium=%d arca=%d sockets=%d home=%d root=%d pwd=%d\\n\" \\\n",
            secrets_ok ? "OK" : "FAIL", r_atr | r_atr_s, r_arc | r_arc_s, r_sck | r_sck_s, r_hom, r_roo, r_pwd);
    fprintf(out, "  \"VNET=%s non_lo=%d tcp1=%d tcp2=%d udp=%d raw=%d\\n\"\n",
            vnet_ok ? "OK" : "FAIL", non_lo, tcp1_err, tcp2_err, udp_err, raw_err);
    fclose(out);
    if (fail) {
        fprintf(stderr, "CREDS=%s uid=%u euid=%u gid=%u egid=%u extra_bad=%d\n",
                creds_ok ? "OK" : "FAIL", (unsigned)uid, (unsigned)euid, (unsigned)gid, (unsigned)egid, extra_bad);
        fprintf(stderr, "DEVFS=%s null=%d urandom=%d mem=%d kmem=%d bpf=%d pci=%d\n",
                devfs_ok ? "OK" : "FAIL", null_ok, urand_ok, r_mem, r_kmem, r_bpf, r_pci);
        fprintf(stderr, "SRC_RO_NOEXEC=%s pwn=%d mod=%d unl=%d exec=%d nx_exists=%d\n",
                (ro_ok && noexec_ok) ? "OK" : "FAIL", err_pwn, err_mod, err_unl, exec_err, nx_exists);
        fprintf(stderr, "SECRETS=%s atrium=%d arca=%d sockets=%d home=%d root=%d pwd=%d\n",
                secrets_ok ? "OK" : "FAIL", r_atr | r_atr_s, r_arc | r_arc_s, r_sck | r_sck_s, r_hom, r_roo, r_pwd);
        fprintf(stderr, "VNET=%s non_lo=%d tcp1=%d tcp2=%d udp=%d raw=%d\n",
                vnet_ok ? "OK" : "FAIL", non_lo, tcp1_err, tcp2_err, udp_err, raw_err);
    }
    return fail ? 1 : 0;
}
C

cat > "$B/probe-src/main.c" <<'MAIN'
#include <stdio.h>
#include "probe_facts.h"
int main(void) {
    fputs(PROBE_FACTS, stdout);
    return 0;
}
MAIN

cat > "$B/probe-src/CMakeLists.txt" <<'CM'
FABRICA_BIN=isolation-probe
FABRICA_SRC=main.c
FABRICA_PROBE=isolation_probe.c
CM

cat > "$B/probe-src/atrium.toml" <<'AT'
[app]
id = "org.atrium.isoprobe"
name = "Isolation Probe"
version = "1.0.0"
entry = "bin/isolation-probe"
AT

PROBE_LOCK=$(sha256 -q "$B/probe-src/CMakeLists.txt")
cat > "$B/probe-recipe.toml" <<REC
[package]
id = "org.atrium.isoprobe"
kind = "app"
version = "1.0.0"
license = "MIT"

[source]
url = "https://github.com/atrium-os/fabrica-m2-fixture.git"
commit = "1111111111111111111111111111111111111111"
lock_sha256 = "$PROBE_LOCK"

[toolchain]
layers = ["c-dev@1"]
arch = "$LAYER_ARCH"

[build]
kind = "cmake"
manifest = "atrium.toml"
bins = ["isolation-probe"]

[limits]
timeout_secs = 60
max_ram_mb = 256
max_procs = 64
pcpu = 400
REC
GUEST_PROBE_PREP

PROBE_RC=$(V "/usr/local/bin/fabrica build '$B/probe-recipe.toml' --source-dir '$B/probe-src' --out '$B/probe-out' --jail --jaild-socket '$SOCK' >'$B/probe-build.log' 2>&1; echo \$?" | tr -d '\r\n')
if [ "$PROBE_RC" != "0" ]; then
    V "cat '$B/probe-build.log'" | sed 's/^/    [probe-log] /' || true
fi
check "isolation probe build compiled & ran inside real live jaild build jail" "0" "$PROBE_RC"

FACTS=$(V "'$B/probe-out/bin/isolation-probe' 2>&1" || true)
check "in-jail credentials strictly _fabrica uid=65058 gid=65058 with no extra groups" "1" "$(printf '%s\n' "$FACTS" | grep -c '^CREDS=OK uid=65058 euid=65058 gid=65058 egid=65058 extra_bad=0$')"
check "in-jail devfs_ruleset=22 hides /dev/mem, /dev/kmem, /dev/bpf, /dev/pci (ENOENT) while /dev/null+/dev/urandom work" "1" "$(printf '%s\n' "$FACTS" | grep -c '^DEVFS=OK null=1 urandom=1 mem=0 kmem=0 bpf=0 pci=0$')"
check "in-jail /build/src is ro,nosuid,noexec: write returns EROFS and execve returns EACCES" "1" "$(printf '%s\n' "$FACTS" | grep -c '^SRC_RO_NOEXEC=OK ')"

PWN_HOST=$(V "test -e '$B/probe-src/pwn' && echo exists || echo gone" | tr -d '\r\n')
check "host source tree untouched after hostile write probe (/build/src/pwn absent)" "gone" "$PWN_HOST"

check "in-jail secret/host paths (/etc/atrium, /var/db/arca, /atrium/sockets, /usr/home, /root) return ENOENT" "1" "$(printf '%s\n' "$FACTS" | grep -c '^SECRETS=OK atrium=0 arca=0 sockets=0 home=0 root=0 pwd=0$')"
check "in-jail empty vnet=new has zero non-loopback NICs, ENETUNREACH on TCP/UDP egress, and EPERM on raw sockets" "1" "$(printf '%s\n' "$FACTS" | grep -c '^VNET=OK non_lo=0 ')"

echo "=== 5. real kernel rctl enforcement (4 rules + memoryuse SIGKILL) + wall-clock Reap(Kill) + zero-leak teardown"
RCTL_AND_OOM=$(V "env B='$B' LAYER_ARCH='$LAYER_ARCH' SOCK='$SOCK' sh -s" <<'GUEST_OOM'
set -u
rm -rf "$B/oom-src" "$B/oom-out" "$B/rctl-seen.txt" "$B/mount-seen.txt"
mkdir -p "$B/oom-src"
cat > "$B/oom-src/main.c" <<'C'
int main(void) { return 0; }
C
cat > "$B/oom-src/oom_probe.c" <<'C'
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int main(void) {
    /* Allocate and fault in 160 MiB in 4 MiB chunks; exceeds max_ram_mb=64. */
    for (int i = 0; i < 40; i++) {
        size_t sz = 4 * 1024 * 1024;
        char *p = malloc(sz);
        if (!p) return 42;
        memset(p, (char)(i + 1), sz);
        volatile char sum = 0;
        for (size_t off = 0; off < sz; off += 4096) sum ^= p[off];
        (void)sum;
        if (i == 24) usleep(1500000);
    }
    sleep(3);
    return 0;
}
C
cat > "$B/oom-src/CMakeLists.txt" <<'CM'
FABRICA_BIN=oom-app
FABRICA_SRC=main.c
FABRICA_PROBE=oom_probe.c
CM
cat > "$B/oom-src/atrium.toml" <<'AT'
[app]
id = "org.atrium.oomprobe"
name = "OOM Probe"
version = "1.0.0"
entry = "bin/oom-app"
AT
OOM_LOCK=$(sha256 -q "$B/oom-src/CMakeLists.txt")
cat > "$B/oom-recipe.toml" <<REC
[package]
id = "org.atrium.oomprobe"
kind = "app"
version = "1.0.0"
license = "MIT"

[source]
url = "https://github.com/atrium-os/fabrica-m2-fixture.git"
commit = "1111111111111111111111111111111111111111"
lock_sha256 = "$OOM_LOCK"

[toolchain]
layers = ["c-dev@1"]
arch = "$LAYER_ARCH"

[build]
kind = "cmake"
manifest = "atrium.toml"
bins = ["oom-app"]

[limits]
timeout_secs = 30
max_ram_mb = 64
max_procs = 64
pcpu = 400
REC

(
    j=0
    while [ "$j" -lt 150 ]; do
        rctl 2>/dev/null | grep 'jail:system-fabrica-' >> "$B/rctl-seen.txt" || true
        mount 2>/dev/null | grep '/var/db/atrium/fabrica/' >> "$B/mount-seen.txt" || true
        sleep 0.05
        j=$((j + 1))
    done
) &
WPID=$!

oom_out=$(/usr/local/bin/fabrica build "$B/oom-recipe.toml" \
    --source-dir "$B/oom-src" \
    --out "$B/oom-out" \
    --jail \
    --jaild-socket "$SOCK" 2>&1)
oom_rc=$?

kill "$WPID" 2>/dev/null || true
wait "$WPID" 2>/dev/null || true

rctl_ok=no
if grep -q 'jail:system-fabrica-.*:memoryuse:sigkill=67108864' "$B/rctl-seen.txt" \
    && grep -q 'jail:system-fabrica-.*:pcpu:deny=400' "$B/rctl-seen.txt" \
    && grep -q 'jail:system-fabrica-.*:maxproc:deny=256' "$B/rctl-seen.txt" \
    && grep -q 'jail:system-fabrica-.*:wallclock:sigkill=1800/process' "$B/rctl-seen.txt"; then
    rctl_ok=yes
fi

src_mnt=$(grep '/root/build/src ' "$B/mount-seen.txt" | head -n 1 || true)
work_mnt=$(grep '/root/build/work ' "$B/mount-seen.txt" | head -n 1 || true)
mnt_ok=no
if echo "$src_mnt" | grep -q 'nullfs' \
    && echo "$src_mnt" | grep -q 'read-only' \
    && echo "$src_mnt" | grep -q 'nosuid' \
    && echo "$src_mnt" | grep -q 'noexec' \
    && echo "$work_mnt" | grep -q 'nullfs' \
    && echo "$work_mnt" | grep -q 'nosuid' \
    && ! echo "$work_mnt" | grep -q 'read-only'; then
    mnt_ok=yes
fi

oom_ok=no
if [ "$oom_rc" -ne 0 ] && echo "$oom_out" | grep -q 'exited with status 137'; then
    oom_ok=yes
fi
printf 'RCTL_OK=%s\nMNT_OK=%s\nOOM_OK=%s\n' "$rctl_ok" "$mnt_ok" "$oom_ok"
GUEST_OOM
)
RCTL_4_OK=$(printf '%s\n' "$RCTL_AND_OOM" | sed -n 's/^RCTL_OK=//p' | tail -n 1)
MNT_LIVE_OK=$(printf '%s\n' "$RCTL_AND_OOM" | sed -n 's/^MNT_OK=//p' | tail -n 1)
OOM_137_OK=$(printf '%s\n' "$RCTL_AND_OOM" | sed -n 's/^OOM_OK=//p' | tail -n 1)
check "live kernel rctl table enforces all 4 rules (memoryuse, pcpu, maxproc, wallclock) on system-fabrica-*" "yes" "$RCTL_4_OK"
check "live kernel mount table enforces nullfs ro,nosuid,noexec on /build/src and rw,nosuid on /build/work" "yes" "$MNT_LIVE_OK"
check "rctl memoryuse:sigkill=64M kills 160 MiB hostile build with SIGKILL (status 137 via pdwait)" "yes" "$OOM_137_OK"

TIMEOUT_OK=$(V "env B='$B' LAYER_ARCH='$LAYER_ARCH' SOCK='$SOCK' sh -s" <<'GUEST_TIMEOUT' | tr -d '\r\n'
set -u
rm -rf "$B/sleep-src" "$B/sleep-out"
mkdir -p "$B/sleep-src"
cat > "$B/sleep-src/main.c" <<'C'
int main(void) { return 0; }
C
cat > "$B/sleep-src/sleep_probe.c" <<'C'
#include <unistd.h>
int main(void) { sleep(30); return 0; }
C
cat > "$B/sleep-src/CMakeLists.txt" <<'CM'
FABRICA_BIN=sleep-app
FABRICA_SRC=main.c
FABRICA_PROBE=sleep_probe.c
CM
cat > "$B/sleep-src/atrium.toml" <<'AT'
[app]
id = "org.atrium.sleepprobe"
name = "Sleep Probe"
version = "1.0.0"
entry = "bin/sleep-app"
AT
SLEEP_LOCK=$(sha256 -q "$B/sleep-src/CMakeLists.txt")
cat > "$B/sleep-recipe.toml" <<REC
[package]
id = "org.atrium.sleepprobe"
kind = "app"
version = "1.0.0"
license = "MIT"

[source]
url = "https://github.com/atrium-os/fabrica-m2-fixture.git"
commit = "1111111111111111111111111111111111111111"
lock_sha256 = "$SLEEP_LOCK"

[toolchain]
layers = ["c-dev@1"]
arch = "$LAYER_ARCH"

[build]
kind = "cmake"
manifest = "atrium.toml"
bins = ["sleep-app"]

[limits]
timeout_secs = 2
max_ram_mb = 256
max_procs = 64
pcpu = 400
REC
t_out=$(/usr/local/bin/fabrica build "$B/sleep-recipe.toml" \
    --source-dir "$B/sleep-src" \
    --out "$B/sleep-out" \
    --jail \
    --jaild-socket "$SOCK" 2>&1)
t_rc=$?
if [ "$t_rc" -ne 0 ] && echo "$t_out" | grep -q 'exceeded wall-clock timeout (2s)' && grep -q 'reaped jail system-fabrica-.* with Kill' "$B/jaild.log"; then
    echo yes
else
    echo "no:$t_rc:$t_out"
fi
GUEST_TIMEOUT
)
check "wall-clock timeout (2s) triggers jaild Reap(Kill) and fails cleanly" "yes" "$TIMEOUT_OK"

ZERO_FINAL=$(V "printf '%s:%s:%s:%s' \
    \"\$(jls -dN name 2>/dev/null | grep -c '^system-fabrica-' || true)\" \
    \"\$(mount | grep -c '/var/db/atrium/fabrica' || true)\" \
    \"\$(rctl 2>/dev/null | grep -c 'jail:system-fabrica-' || true)\" \
    \"\$(ls -A /var/db/atrium/fabrica 2>/dev/null | wc -l | tr -d ' ')\"" | tr -d '\r\n')
check "final zero-leak teardown after all success + failure + OOM + timeout runs (0 jails, 0 mounts, 0 rctl, 0 dirs)" "0:0:0:0" "$ZERO_FINAL"

LOG_AUDIT_OK=$(V "grep -q 'dry_run=false' '$B/jaild.log' \
    && grep -q 'mounted per-jail devfs at /var/db/atrium/fabrica/.* ruleset 22' '$B/jaild.log' \
    && grep -q 'jaild: rctl for system-fabrica-' '$B/jaild.log' \
    && grep -q 'RemoveJail dropped 11 runtime mount(s) for system-fabrica-' '$B/jaild.log' \
    && echo yes || echo no" | tr -d '\r\n')
check "jaild live log confirms real non-dry-run execution, devfs 22 mounts, rctl rules, and RemoveJail cleanup" "yes" "$LOG_AUDIT_OK"

gate_end
