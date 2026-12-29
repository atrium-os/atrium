#!/bin/sh
# Install the per-app GPU executor (docs/spec/tier2-robust-access.md §4).
# Runs IN the FreeBSD guest:
#
#   sh aqueduct-gpu-bundle.sh <aqueduct-gpu-host> <atrium-spv-compile> <signing key.pem> [opifex]
#
# Builds, signs and installs the worker bundle org.atrium.aqueduct.gpu: the
# jail portcullisd starts for each app connection. Its root holds only the two
# binaries; it gets no capabilities (no network, no device node, none of the
# host's files) and a memory cap. It writes no files: compiled shaders are
# mapped straight from the compiler's reply and stay in its memory, per app.
# The compiler runs inside it, in Capsicum capability mode on top.
#
# And org.atrium.aqueduct.gpu-direct, the executor on the GPU itself: the
# same program under the name that takes its device at fd 3, a descriptor
# the broker mints for the one app it serves. The broker uses it where the
# GPU's driver isolates its clients and minted descriptors are proven
# (aqueduct-gpu-host/src/broker.rs, PROVEN_GPUS), the CPU executor otherwise.
#
# Also installs the broker (/usr/local/bin/atrium-aqueduct-gpu, run by
# 45-atrium-aqueduct-gpu.toml), its users, its socket dir and the system
# policy's worker rules. The broker's jail is shown the GPU's control node
# by devfs ruleset 38 (etc/atrium.devfs.rules), pinned to it in
# etc/jaild.policy.toml; the host's node stays root's.
set -e
HOST=$1 COMPILER=$2 KEY=$3 OPIFEX=${4:-./opifex}
NATIVE_EXECUTOR=${AQUEDUCT_GPU_NATIVE_EXECUTOR:-${5:-}}
SHADER_COMPILE=${ATRIUM_SHADER_COMPILE:-${6:-}}
AOT_DIR=${ATRIUM_GPU_NATIVE_AOT_DIR:-${7:-}}
[ -x "$HOST" ] && [ -x "$COMPILER" ] && [ -f "$KEY" ] || {
    echo "usage: $0 <aqueduct-gpu-host> <atrium-spv-compile> <key.pem> [opifex] [native-executor] [shader-compile] [aot-dir]"; exit 2; }
if [ -n "$NATIVE_EXECUTOR" ]; then
    if [ ! -f "$NATIVE_EXECUTOR" ] || [ ! -x "$NATIVE_EXECUTOR" ]; then
        echo "$0: native executor not found or not executable: $NATIVE_EXECUTOR" >&2
        exit 2
    fi
fi
if [ -n "$SHADER_COMPILE" ]; then
    if [ ! -f "$SHADER_COMPILE" ] || [ ! -x "$SHADER_COMPILE" ]; then
        echo "$0: shader compiler not found or not executable: $SHADER_COMPILE" >&2
        exit 2
    fi
fi
B=/root/aq-gpu-bundle
rm -rf $B && mkdir -p $B/bin
# Started with no arguments, the binary runs as a Tier-2 worker on fd 0
# because of its name (aqueduct-gpu-host/src/bin/main.rs, is_worker_argv0).
cp "$HOST" $B/bin/aqueduct-gpu-worker
cp "$COMPILER" $B/bin/atrium-spv-compile
cat > $B/atrium.toml <<'T'
[app]
id = "org.atrium.aqueduct.gpu"
name = "GPU executor (one per app)"
version = "1"
entry = "bin/aqueduct-gpu-worker"
commands = ["bin/atrium-spv-compile"]

# renderer plus starting its bundled compiler (etc/jaild.policy.toml).
[capabilities]
syscalls = "gpu-executor"

[resources]
memory = "1G"
cpu = 100

[resources.pool]
weight = 1.0
floor = "64M"
T
openssl dgst -sha256 -sign "$KEY" -out $B/atrium.toml.sig $B/atrium.toml
"$OPIFEX" install $B

# The executor on the device. Its manifest is the tree's.
D=/root/aq-gpu-direct-bundle
MANIFESTS=${AQUEDUCT_GPU_MANIFESTS:-$(dirname "$0")/../aqueduct-gpu-host/bundles}
[ -f "$MANIFESTS/org.atrium.aqueduct.gpu-direct.toml" ] || {
    echo "$0: no org.atrium.aqueduct.gpu-direct.toml in $MANIFESTS (set AQUEDUCT_GPU_MANIFESTS)"; exit 2; }
rm -rf $D && mkdir -p $D/bin
cp "$HOST" $D/bin/aqueduct-gpu-direct-worker
cp "$MANIFESTS/org.atrium.aqueduct.gpu-direct.toml" $D/atrium.toml
openssl dgst -sha256 -sign "$KEY" -out $D/atrium.toml.sig $D/atrium.toml
"$OPIFEX" install $D
# Both executors' system call classes are restricted ones: the system's
# grant, for these bundles alone.
PORTCULLIS=${PORTCULLIS:-portcullis}
"$PORTCULLIS" policy grant --system org.atrium.aqueduct.gpu </dev/null
"$PORTCULLIS" policy grant --system org.atrium.aqueduct.gpu-direct </dev/null

# Optional Stage 1 minimal native GPU executor bundle (zero Vulkan, zero compiler).
if [ -n "$NATIVE_EXECUTOR" ]; then
    [ -f "$MANIFESTS/org.atrium.aqueduct.gpu-native.toml" ] || {
        echo "$0: no org.atrium.aqueduct.gpu-native.toml in $MANIFESTS (set AQUEDUCT_GPU_MANIFESTS)"; exit 2; }
    N=/root/aq-gpu-native-bundle
    rm -rf $N && mkdir -p $N/bin
    cp "$NATIVE_EXECUTOR" $N/bin/atrium-gpu-native-executor
    aot_src=${AOT_DIR:-$(dirname "$NATIVE_EXECUTOR")}
    for aot in ludus-gfx1036.aota ludus-gfx12.aota; do
        if [ -f "$aot_src/$aot" ]; then
            mkdir -p $N/share/atrium-gpu-native
            cp "$aot_src/$aot" "$N/share/atrium-gpu-native/$aot"
        fi
    done
    cp "$MANIFESTS/org.atrium.aqueduct.gpu-native.toml" $N/atrium.toml
    openssl dgst -sha256 -sign "$KEY" -out $N/atrium.toml.sig $N/atrium.toml
    "$OPIFEX" install $N
    "$PORTCULLIS" policy grant --system org.atrium.aqueduct.gpu-native </dev/null
fi

# Optional Stage 1 one-shot isolated SPIR-V compiler bundle (zero GPU fds).
if [ -n "$SHADER_COMPILE" ]; then
    [ -f "$MANIFESTS/org.atrium.shader-compile.toml" ] || {
        echo "$0: no org.atrium.shader-compile.toml in $MANIFESTS (set AQUEDUCT_GPU_MANIFESTS)"; exit 2; }
    C=/root/aq-shader-compile-bundle
    rm -rf $C && mkdir -p $C/bin
    cp "$SHADER_COMPILE" $C/bin/atrium-shader-compile
    cp "$MANIFESTS/org.atrium.shader-compile.toml" $C/atrium.toml
    openssl dgst -sha256 -sign "$KEY" -out $C/atrium.toml.sig $C/atrium.toml
    "$OPIFEX" install $C
    "$PORTCULLIS" policy grant --system org.atrium.shader-compile </dev/null
fi

BROKER_BIN=${ATRIUM_GPU_BROKER_BIN:-}
if [ -n "$BROKER_BIN" ] && [ -x "$BROKER_BIN" ]; then
    install -m 0755 "$BROKER_BIN" /usr/local/bin/atrium-gpu-brokerd
fi

# Atomic Q1 UID 65014 migration: rename legacy `_aqueduct-gpu` -> `_gpu-broker` if present.
if pw groupshow _aqueduct-gpu >/dev/null 2>&1 && ! pw groupshow _gpu-broker >/dev/null 2>&1; then
    pw groupmod _aqueduct-gpu -n _gpu-broker
fi
pw groupshow _gpu-broker >/dev/null 2>&1 || pw groupadd _gpu-broker -g 65014
if id _aqueduct-gpu >/dev/null 2>&1 && ! id _gpu-broker >/dev/null 2>&1; then
    pw usermod _aqueduct-gpu -l _gpu-broker -g _gpu-broker -c "Atrium GPU broker"
fi
id _gpu-broker >/dev/null 2>&1 || pw useradd _gpu-broker -u 65014 -g _gpu-broker -d /nonexistent -s /usr/sbin/nologin -c "Atrium GPU broker"
if id _aqueduct-gpu-app >/dev/null 2>&1; then
    pw usermod _aqueduct-gpu-app -g _gpu-broker
else
    pw useradd _aqueduct-gpu-app -u 65015 -g _gpu-broker -d /nonexistent -s /usr/sbin/nologin -c "aqueduct-gpu per-app executor"
fi

for sdir in \
    /var/run/atrium/gpu-broker-compositor \
    /var/run/atrium/gpu-broker-moderamen \
    /var/run/atrium/gpu-broker-memfed \
    /var/run/atrium/gpu-broker-status
do
    install -d -m 0755 -o _gpu-broker -g _gpu-broker "$sdir"
done
install -d -m 0755 -o root -g wheel /var/lib/atrium/storage /var/lib/atrium/storage/jails /var/lib/atrium/storage/jails/atrium-gpu-broker
SHADER_CACHE=/var/lib/atrium/storage/jails/atrium-gpu-broker/shader-cache
test ! -L "$SHADER_CACHE" || { echo "$0: $SHADER_CACHE is a symlink" >&2; exit 1; }
install -d -m 0700 -o _gpu-broker -g _gpu-broker "$SHADER_CACHE"
J=/var/lib/atrium/jails/gpu-broker
mkdir -p \
    $J/dev $J/libexec $J/lib $J/usr/lib $J/usr/local/lib $J/usr/local/bin \
    $J/atrium/sockets/portcullis $J/var/db/atrium $J/var/cache/shaders \
    $J/var/run/atrium/gpu-broker-compositor \
    $J/var/run/atrium/gpu-broker-moderamen \
    $J/var/run/atrium/gpu-broker-memfed \
    $J/var/run/atrium/gpu-broker-status

ensure_worker_descriptors() {
    section_hdr=$1
    want_desc=$2
    if ! awk -v hdr="$section_hdr" -v want="$want_desc" '
        {
            trimmed = $0
            sub(/^[ \t]+/, "", trimmed)
            sub(/[ \t]*(#.*)?$/, "", trimmed)
        }
        trimmed == hdr { on = 1; next }
        trimmed ~ /^\[/ { on = 0 }
        on && $0 ~ "^[ \t]*descriptors[ \t]*=[ \t]*" want "[ \t]*(#.*)?$" { found = 1 }
        END { exit !found }
    ' "$P"; then
        TMP_P=$(mktemp /tmp/atrium-policy.XXXXXX)
        awk -v hdr="$section_hdr" -v want="$want_desc" '
            {
                trimmed = $0
                sub(/^[ \t]+/, "", trimmed)
                sub(/[ \t]*(#.*)?$/, "", trimmed)
            }
            trimmed == hdr { on = 1; saw = 0; blanks = ""; print; next }
            on && trimmed ~ /^\[/ { if (!saw) print "descriptors = " want; printf "%s", blanks; blanks = ""; on = 0 }
            on && /^[ \t]*$/ { blanks = blanks $0 "\n"; next }
            on && /^[ \t]*descriptors[ \t]*=/ { printf "%s", blanks; blanks = ""; print "descriptors = " want; saw = 1; next }
            on { printf "%s", blanks; blanks = ""; print; next }
            { print }
            END { if (on) { if (!saw) print "descriptors = " want; printf "%s", blanks } }
        ' "$P" >"$TMP_P"
        install -S -o root -g wheel -m 0644 "$TMP_P" "$P"
        rm -f "$TMP_P"
    fi
}

ensure_worker_caller() {
    section_hdr=$1
    want_caller=$2
    TMP_P=$(mktemp /tmp/atrium-policy.XXXXXX)
    awk -v hdr="$section_hdr" -v want="$want_caller" '
        {
            trimmed = $0
            sub(/^[ \t]+/, "", trimmed)
            sub(/[ \t]*(#.*)?$/, "", trimmed)
        }
        trimmed == hdr { on = 1; print; next }
        on && trimmed ~ /^\[/ { on = 0 }
        on && /^[ \t]*callers[ \t]*=/ { print "callers     = [\"" want "\"]"; next }
        { print }
    ' "$P" >"$TMP_P"
    install -S -o root -g wheel -m 0644 "$TMP_P" "$P"
    rm -f "$TMP_P"
}

P=/etc/atrium/policy.toml
if ! grep -qE '^[[:space:]]*\[workers\."org\.atrium\.aqueduct\.gpu"\][[:space:]]*(#.*)?$' "$P" 2>/dev/null; then
    cat >> $P <<'T'

[workers."org.atrium.aqueduct.gpu"]
callers    = ["_gpu-broker"]
run_as     = "_aqueduct-gpu-app"
concurrent = 64
T
    chown root:wheel $P && chmod 644 $P
else
    ensure_worker_caller '[workers."org.atrium.aqueduct.gpu"]' "_gpu-broker"
fi
# `descriptors = 2`: the broker may pass the executor two descriptors past
# stdio — the GPU device minted for that app (fd 3) and its pre-opened
# per-app persistent shader cache dirfd (fd 4).
if ! grep -qE '^[[:space:]]*\[workers\."org\.atrium\.aqueduct\.gpu-direct"\][[:space:]]*(#.*)?$' "$P" 2>/dev/null; then
    cat >> $P <<'T'

[workers."org.atrium.aqueduct.gpu-direct"]
callers     = ["_gpu-broker"]
run_as      = "_aqueduct-gpu-app"
concurrent  = 64
descriptors = 2
T
    chown root:wheel $P && chmod 644 $P
else
    ensure_worker_caller '[workers."org.atrium.aqueduct.gpu-direct"]' "_gpu-broker"
    ensure_worker_descriptors '[workers."org.atrium.aqueduct.gpu-direct"]' 2
fi
# `descriptors = 3`: minted GPU device (fd 3), per-app persistent shader cache
# dirfd (fd 4), and sealed read-only per-boot HMAC attestation key memfd (fd 5).
if ! grep -qE '^[[:space:]]*\[workers\."org\.atrium\.aqueduct\.gpu-native"\][[:space:]]*(#.*)?$' "$P" 2>/dev/null; then
    cat >> $P <<'T'

[workers."org.atrium.aqueduct.gpu-native"]
callers     = ["_gpu-broker"]
run_as      = "_aqueduct-gpu-app"
concurrent  = 64
descriptors = 3
T
    chown root:wheel $P && chmod 644 $P
else
    ensure_worker_caller '[workers."org.atrium.aqueduct.gpu-native"]' "_gpu-broker"
    ensure_worker_descriptors '[workers."org.atrium.aqueduct.gpu-native"]' 3
fi
# `descriptors = 1`: sealed read-only per-boot HMAC attestation key memfd (fd 3)
# passed by `_gpu-broker` on `ASCC` door connections (NEVER a GPU fd;
# `[sysfil.profiles.shader-compiler]` blocks `ioctl` at the kernel level).
# Always replace any existing stanza cleanly so legacy `caller_apps` /
# `per_instance` entries are never combined with `descriptors = 1` (which
# `portcullis-policy::check_worker_rules()` rightly rejects).
if ! grep -qE '^[[:space:]]*\[workers\."org\.atrium\.shader-compile"\][[:space:]]*(#.*)?$' "$P" 2>/dev/null; then
    cat >> $P <<'T'

[workers."org.atrium.shader-compile"]
callers     = ["_gpu-broker"]
run_as      = "_aqueduct-gpu-app"
concurrent  = 16
descriptors = 1
T
    chown root:wheel $P && chmod 644 $P
else
    TMP_P=$(mktemp /tmp/atrium-policy.XXXXXX)
    awk '
        {
            trimmed = $0
            sub(/^[ \t]+/, "", trimmed)
            sub(/[ \t]*(#.*)?$/, "", trimmed)
        }
        trimmed == "[workers.\"org.atrium.shader-compile\"]" {
            print "[workers.\"org.atrium.shader-compile\"]"
            print "callers     = [\"_gpu-broker\"]"
            print "run_as      = \"_aqueduct-gpu-app\""
            print "concurrent  = 16"
            print "descriptors = 1"
            skip = 1
            next
        }
        skip && trimmed ~ /^\[/ { print ""; skip = 0 }
        skip { next }
        { print }
    ' "$P" >"$TMP_P"
    install -S -o root -g wheel -m 0644 "$TMP_P" "$P"
    rm -f "$TMP_P"
fi
echo "aqueduct-gpu-bundle: installed $(du -sh $B | cut -f1)"
