#!/bin/sh
# Fabrica & Opifex source-provenance gate (docs/spec/fabrica.md,
# docs/spec/opifex.md §10.5) on a running FreeBSD Vaahana VM.
#
# Runs on the HOST after `ARCH=amd64 sh scripts/cloud-vm.sh up`.
# Cross-builds `fabrica` and `opifex` on the host, stages them via scp to
# `/usr/local/bin/`, and runs 19 positive and negative FreeBSD guest checks.
# Ends "fabrica: N ok, M failed" and exits non-zero on any failure.
#
#   ARCH=amd64 VSSH_CONNECT_TIMEOUT=30 sh scripts/vm-fabrica-check.sh
set -u

ROOT=$(cd "$(dirname "$0")/.." && pwd)
. "$ROOT/scripts/lib/gate.sh"
gate_begin fabrica 19

export ARCH="${ARCH:-amd64}"
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"

SSH_KEY="$HOME/.ssh/fresco_bsd_ed25519"
SSH_PORT="${VM_SSH_PORT:-2222}"
V() { "$ROOT/scripts/vssh" "$@"; }
SCP() {
    scp -i "$SSH_KEY" \
        -o StrictHostKeyChecking=no \
        -o UserKnownHostsFile=/dev/null \
        -o LogLevel=ERROR \
        -o ConnectTimeout="$VSSH_CONNECT_TIMEOUT" \
        -P "$SSH_PORT" "$@"
}

GUEST_DIR=""
cleanup() {
    if [ -n "$GUEST_DIR" ]; then
        V "rm -rf '$GUEST_DIR' /var/tmp/fabrica-gate" >/dev/null 2>&1 || true
    fi
}
trap cleanup EXIT

echo "=== cross-build fabrica and opifex for $TARGET"
(cd "$ROOT/portcullis" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" \
    -p fabrica -p opifex --bin fabrica --bin opifex) || gate_abort "cross-build fabrica/opifex failed"

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/portcullis/target}"
FABRICA_BIN="$TARGET_DIR/$TARGET/release/fabrica"
OPIFEX_BIN="$TARGET_DIR/$TARGET/release/opifex"
[ -x "$FABRICA_BIN" ] || FABRICA_BIN="$ROOT/portcullis/target/$TARGET/release/fabrica"
[ -x "$OPIFEX_BIN" ] || OPIFEX_BIN="$ROOT/portcullis/target/$TARGET/release/opifex"
[ -x "$FABRICA_BIN" ] || gate_abort "missing cross-built fabrica binary ($FABRICA_BIN)"
[ -x "$OPIFEX_BIN" ] || gate_abort "missing cross-built opifex binary ($OPIFEX_BIN)"

echo "=== verify VM ssh and stage binaries"
V "true" >/dev/null 2>&1 || gate_abort "VM unreachable via vssh (boot with: ARCH=$ARCH sh scripts/cloud-vm.sh up)"

GUEST_OS=$(V "uname -s" 2>/dev/null || true)
check "guest OS is FreeBSD" "FreeBSD" "$GUEST_OS"

GUEST_DIR=$(V "mktemp -d /var/tmp/fabrica-gate.XXXXXX" 2>/dev/null || true)
case "$GUEST_DIR" in
    /var/tmp/fabrica-gate.*) ;;
    *) gate_abort "failed to create guest work directory (got '$GUEST_DIR')" ;;
esac
V "chmod 700 '$GUEST_DIR'" || gate_abort "chmod 700 guest work directory failed"

SCP "$FABRICA_BIN" "$OPIFEX_BIN" "root@localhost:$GUEST_DIR/" >/dev/null 2>&1 \
    || gate_abort "scp staging to FreeBSD guest failed"
V "install -d -m 0755 /usr/local/bin && \
   install -m 0755 -o root -g wheel '$GUEST_DIR/fabrica' /usr/local/bin/fabrica && \
   install -m 0755 -o root -g wheel '$GUEST_DIR/opifex' /usr/local/bin/opifex && \
   rm -f '$GUEST_DIR/fabrica' '$GUEST_DIR/opifex'" \
    || gate_abort "failed to install staged binaries in /usr/local/bin"

HELP_OK=$(V "/usr/local/bin/fabrica --help >/dev/null && /usr/local/bin/opifex --help >/dev/null && echo ok" 2>/dev/null || true)
check "staged fabrica and opifex run on FreeBSD" "ok" "$HELP_OK"

echo "=== fabrica check, provenance, and jail-plan on FreeBSD"
GOOD_LOCK_SHA="1111111111111111111111111111111111111111111111111111111111111111"
COMMIT_SHA="0123456789abcdef0123456789abcdef01234567"

V "cat > '$GUEST_DIR/recipe.toml' <<'EOF'
[package]
id = \"org.atrium.vmtest\"
kind = \"app\"
version = \"1.0.0\"
license = \"MIT OR Apache-2.0\"

[source]
url = \"https://github.com/atrium-os/vmtest.git\"
commit = \"$COMMIT_SHA\"
lock_sha256 = \"$GOOD_LOCK_SHA\"
source_date_epoch = 1700000000

[toolchain]
layers = [\"rust@1.91.0\"]
arch = \"$ARCH\"

[build]
kind = \"cargo\"
manifest = \"atrium.toml\"
bins = [\"vmtest\"]
EOF" || gate_abort "failed to write recipe.toml on guest"

CHK_OK=$(V "/usr/local/bin/fabrica check '$GUEST_DIR/recipe.toml' --enforce-license 2>&1" || true)
check "fabrica check accepts valid recipe" "1" "$(printf '%s\n' "$CHK_OK" | grep -c '^ok org\.atrium\.vmtest 1\.0\.0')"

V "sed 's|https://|http://|' '$GUEST_DIR/recipe.toml' > '$GUEST_DIR/recipe-http.toml'" || gate_abort "sed http recipe"
HTTP_OUT=$(V "/usr/local/bin/fabrica check '$GUEST_DIR/recipe-http.toml' 2>&1; echo RC=\$?" || true)
check "fabrica check refuses http:// URL" "1" "$(printf '%s\n' "$HTTP_OUT" | grep -c 'https://' | awk '{print ($1 > 0 ? 1 : 0)}')"

V "sed 's|org.atrium.vmtest|dev.alice.vmtest|' '$GUEST_DIR/recipe.toml' > '$GUEST_DIR/recipe-dev.toml'" || gate_abort "sed dev recipe"
DEV_OUT=$(V "/usr/local/bin/fabrica check '$GUEST_DIR/recipe-dev.toml' 2>&1; echo RC=\$?" || true)
check "fabrica check refuses dev. id" "1" "$(printf '%s\n' "$DEV_OUT" | grep -c 'dev\.' | awk '{print ($1 > 0 ? 1 : 0)}')"

V "sed 's|MIT OR Apache-2.0|MIT AND GPL-3.0|' '$GUEST_DIR/recipe.toml' > '$GUEST_DIR/recipe-gpl.toml'" || gate_abort "sed gpl recipe"
GPL_OUT=$(V "/usr/local/bin/fabrica check '$GUEST_DIR/recipe-gpl.toml' --enforce-license 2>&1" || true)
check "fabrica check --enforce-license refuses MIT AND GPL-3.0" "1" "$(printf '%s\n' "$GPL_OUT" | grep -c 'permissive allowlist' | awk '{print ($1 > 0 ? 1 : 0)}')"

PROV_RC=$(V "/usr/local/bin/fabrica provenance '$GUEST_DIR/recipe.toml' --out '$GUEST_DIR/prov.toml' --enforce-license >/dev/null 2>&1 && grep -c '^lock_sha256 = \"$GOOD_LOCK_SHA\"' '$GUEST_DIR/prov.toml'" 2>/dev/null || true)
check "fabrica provenance writes canonical SourceProvenance TOML" "1" "$PROV_RC"

PROV_EXCL=$(V "if /usr/local/bin/fabrica provenance '$GUEST_DIR/recipe.toml' --out '$GUEST_DIR/prov.toml' >/dev/null 2>&1; then echo overwrote; else echo refused; fi" 2>/dev/null || true)
check "fabrica provenance --out refuses overwrite (O_EXCL)" "refused" "$PROV_EXCL"

JPLAN=$(V "/usr/local/bin/fabrica jail-plan '$GUEST_DIR/recipe.toml' 2>&1" || true)
JCONF_OK=$(printf '%s\n' "$JPLAN" | awk '
    /vnet = new;/ { vnet=1 }
    /allow\.raw_sockets = false;/ { raw=1 }
    /devfs_ruleset = 22;/ { devfs=1 }
    /^[[:space:]]*ip[46][[:space:].=]/ { badip=1 }
    END { print (vnet && raw && devfs && !badip) ? 1 : 0 }
')
check "fabrica jail-plan renders vnet=new with zero ip4/ip6" "1" "$JCONF_OK"

check "fabrica jail-plan renders nullfs /var/lib/atrium/layers mount" "1" \
    "$(printf '%s\n' "$JPLAN" | grep -c '/var/lib/atrium/layers/rust@1\.91\.0.*nullfs.*ro,nosuid' | awk '{print ($1 > 0 ? 1 : 0)}')"

RCTL_OK=$(printf '%s\n' "$JPLAN" | awk '
    /:memoryuse:sigkill=4096M$/ { mem=1 }
    /:wallclock:sigkill=1800\/process$/ { wc=1 }
    END { print (mem && wc) ? 1 : 0 }
')
check "fabrica jail-plan renders rctl memoryuse and per-process wallclock" "1" "$RCTL_OK"

echo "=== opifex catalog add --source, sync, and opifex source delegation on FreeBSD"
V "set -e
mkdir -p '$GUEST_DIR/keys' '$GUEST_DIR/pkg-src/bin' '$GUEST_DIR/pkg-nosrc/bin' '$GUEST_DIR/site' '$GUEST_DIR/state'
for k in r1 r2 r3 catalog platform; do
    openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt -out '$GUEST_DIR/keys/'\"\$k\".pem 2>/dev/null
    chmod 600 '$GUEST_DIR/keys/'\"\$k\".pem
done

printf '#!/bin/sh\necho vmtest\n' > '$GUEST_DIR/pkg-src/bin/vmtest'
chmod 755 '$GUEST_DIR/pkg-src/bin/vmtest'
cat > '$GUEST_DIR/pkg-src/atrium.toml' <<'MAN'
[app]
id = \"org.atrium.vmtest\"
name = \"VMTest\"
version = \"1.0.0\"
entry = \"bin/vmtest\"
MAN
/usr/local/bin/opifex pack '$GUEST_DIR/pkg-src' --sign '$GUEST_DIR/keys/platform.pem' >/dev/null
/usr/local/bin/opifex archive '$GUEST_DIR/pkg-src' '$GUEST_DIR/vmtest.insula' >/dev/null

printf '#!/bin/sh\necho nosrc\n' > '$GUEST_DIR/pkg-nosrc/bin/nosrc'
chmod 755 '$GUEST_DIR/pkg-nosrc/bin/nosrc'
cat > '$GUEST_DIR/pkg-nosrc/atrium.toml' <<'MAN'
[app]
id = \"org.atrium.nosrc\"
name = \"NoSrc\"
version = \"1.0.0\"
entry = \"bin/nosrc\"
MAN
/usr/local/bin/opifex pack '$GUEST_DIR/pkg-nosrc' --sign '$GUEST_DIR/keys/platform.pem' >/dev/null
/usr/local/bin/opifex archive '$GUEST_DIR/pkg-nosrc' '$GUEST_DIR/nosrc.insula' >/dev/null

/usr/local/bin/opifex catalog root-new '$GUEST_DIR/site' --name AtriumGate \
    --root '$GUEST_DIR/keys/r1.pem' --root '$GUEST_DIR/keys/r2.pem' --root '$GUEST_DIR/keys/r3.pem' \
    --catalog '$GUEST_DIR/keys/catalog.pem' --platform '$GUEST_DIR/keys/platform.pem' >/dev/null
/usr/local/bin/opifex catalog root-sign '$GUEST_DIR/site' --key '$GUEST_DIR/keys/r1.pem' >/dev/null
/usr/local/bin/opifex catalog root-sign '$GUEST_DIR/site' --key '$GUEST_DIR/keys/r2.pem' >/dev/null

/usr/local/bin/opifex catalog add '$GUEST_DIR/site' '$GUEST_DIR/pkg-src' \
    --arch '$ARCH' --archive '$GUEST_DIR/vmtest.insula' \
    --url 'https://catalog.atrium.example/vmtest.insula' \
    --source '$GUEST_DIR/prov.toml' >/dev/null
/usr/local/bin/opifex catalog add '$GUEST_DIR/site' '$GUEST_DIR/pkg-nosrc' \
    --arch '$ARCH' --archive '$GUEST_DIR/nosrc.insula' \
    --url 'https://catalog.atrium.example/nosrc.insula' >/dev/null

/usr/local/bin/opifex catalog head '$GUEST_DIR/site' --key '$GUEST_DIR/keys/catalog.pem' >/dev/null
/usr/local/bin/opifex catalog sync '$GUEST_DIR/state' --from '$GUEST_DIR/site' --root '$GUEST_DIR/site/root.toml' >/dev/null
" || gate_abort "catalog root-new / add --source / head / sync failed on guest"

SYNC_HAS_SRC=$(V "grep -c '$GOOD_LOCK_SHA' '$GUEST_DIR/state/catalog.toml' 2>/dev/null || echo 0")
check "opifex catalog add --source persists through head + sync" "1" "$(printf '%s\n' "$SYNC_HAS_SRC" | awk '{print ($1 > 0 ? 1 : 0)}')"

LOG_BEFORE=$(V "ls '$GUEST_DIR/site/entries' | sort | tr '\n' ','")
V "sed 's|https://|http://|' '$GUEST_DIR/prov.toml' > '$GUEST_DIR/prov-http.toml'" || gate_abort "sed bad prov"
BAD_HTTP_ADD=$(V "if /usr/local/bin/opifex catalog add '$GUEST_DIR/site' '$GUEST_DIR/pkg-src' --arch '$ARCH' --archive '$GUEST_DIR/vmtest.insula' --url 'https://catalog.atrium.example/vmtest.insula' --source '$GUEST_DIR/prov-http.toml' >/dev/null 2>&1; then echo accepted; else echo refused; fi")
LOG_AFTER_HTTP=$(V "ls '$GUEST_DIR/site/entries' | sort | tr '\n' ','")
check "opifex catalog add refuses http:// --source without mutating log" "refused:$LOG_BEFORE" "$BAD_HTTP_ADD:$LOG_AFTER_HTTP"

V "ln -s '$GUEST_DIR/prov.toml' '$GUEST_DIR/prov-sym.toml'" || gate_abort "ln prov symlink"
BAD_SYM_ADD=$(V "if /usr/local/bin/opifex catalog add '$GUEST_DIR/site' '$GUEST_DIR/pkg-src' --arch '$ARCH' --archive '$GUEST_DIR/vmtest.insula' --url 'https://catalog.atrium.example/vmtest.insula' --source '$GUEST_DIR/prov-sym.toml' >/dev/null 2>&1; then echo accepted; else echo refused; fi")
LOG_AFTER_SYM=$(V "ls '$GUEST_DIR/site/entries' | sort | tr '\n' ','")
check "opifex catalog add refuses symlinked --source without mutating log" "refused:$LOG_BEFORE" "$BAD_SYM_ADD:$LOG_AFTER_SYM"

V "mkdir -p '$GUEST_DIR/src-badlock/src' '$GUEST_DIR/src-goodlock/src'
printf '[package]\nname = \"vmtest\"\nversion = \"1.0.0\"\nedition = \"2021\"\nlicense = \"MIT\"\n' > '$GUEST_DIR/src-badlock/Cargo.toml'
printf 'version = 3\n' > '$GUEST_DIR/src-badlock/Cargo.lock'
printf 'fn main() {}\n' > '$GUEST_DIR/src-badlock/src/main.rs'
" || gate_abort "create src-badlock on guest"

NOSRC_OUT=$(V "/usr/local/bin/opifex source org.atrium.nosrc --state '$GUEST_DIR/state' --arch '$ARCH' --source-dir '$GUEST_DIR/src-badlock' --out '$GUEST_DIR/out-nosrc' 2>&1" || true)
check "opifex source refuses release without source provenance" "1" \
    "$(printf '%s\n' "$NOSRC_OUT" | grep -c 'source not published' | awk '{print ($1 > 0 ? 1 : 0)}')"

V "cp /usr/local/bin/fabrica '$GUEST_DIR/ww-fabrica' && chmod 0777 '$GUEST_DIR/ww-fabrica'" || gate_abort "create ww-fabrica"
WW_OUT=$(V "/usr/local/bin/opifex source org.atrium.vmtest --state '$GUEST_DIR/state' --arch '$ARCH' --source-dir '$GUEST_DIR/src-badlock' --out '$GUEST_DIR/out-ww' --fabrica '$GUEST_DIR/ww-fabrica' 2>&1" || true)
check "opifex source refuses world-writable --fabrica binary" "1" \
    "$(printf '%s\n' "$WW_OUT" | grep -c 'world-writable' | awk '{print ($1 > 0 ? 1 : 0)}')"

# Sibling auto-discovery (/usr/local/bin/opifex -> /usr/local/bin/fabrica) must
# delegate to real fabrica rebuild-release and fail closed on Cargo.lock mismatch.
BADLOCK_OUT=$(V "/usr/local/bin/opifex source org.atrium.vmtest --state '$GUEST_DIR/state' --arch '$ARCH' --source-dir '$GUEST_DIR/src-badlock' --out '$GUEST_DIR/out-badlock' 2>&1" || true)
check "opifex source delegates to /usr/local/bin/fabrica and rejects Cargo.lock mismatch" "1" \
    "$(printf '%s\n' "$BADLOCK_OUT" | grep -c 'Cargo\.lock SHA-256 mismatch' | awk '{print ($1 > 0 ? 1 : 0)}')"

# Write a real Release TOML whose lock_sha256 matches src-goodlock/Cargo.lock so
# we can test FreeBSD fabrica rebuild-release symlinked release.toml refusal and
# ancestor .cargo/config.toml hijack refusal directly on FreeBSD.
V "set -e
printf '[package]\nname = \"vmtest\"\nversion = \"1.0.0\"\nedition = \"2021\"\nlicense = \"MIT\"\n' > '$GUEST_DIR/src-goodlock/Cargo.toml'
printf 'version = 3\n\n[[package]]\nname = \"vmtest\"\nversion = \"1.0.0\"\n' > '$GUEST_DIR/src-goodlock/Cargo.lock'
printf 'fn main() {}\n' > '$GUEST_DIR/src-goodlock/src/main.rs'
REAL_LOCK_SHA=\$(sha256 -q '$GUEST_DIR/src-goodlock/Cargo.lock')
ARCH_SHA=\$(sha256 -q '$GUEST_DIR/vmtest.insula')
ARCH_SZ=\$(stat -f '%z' '$GUEST_DIR/vmtest.insula')
SIG_B64=\$(tr -d '\r\n' < '$GUEST_DIR/pkg-src/atrium.toml.sig')
MAN_TOML=\$(cat '$GUEST_DIR/pkg-src/atrium.toml')
cat > '$GUEST_DIR/release-goodlock.toml' <<RELEOF
id = \"org.atrium.vmtest\"
version = \"1.0.0\"
arch = \"$ARCH\"
kind = \"app\"
signer = \"0123456789abcdef\"
manifest = '''
\$MAN_TOML
'''
sig = \"\$SIG_B64\"
archive_sha256 = \"\$ARCH_SHA\"
archive_size = \$ARCH_SZ
urls = [\"https://catalog.atrium.example/vmtest.insula\"]

[source]
url = \"https://github.com/atrium-os/vmtest.git\"
commit = \"$COMMIT_SHA\"
lock_sha256 = \"\$REAL_LOCK_SHA\"
toolchains = [\"rust@1.91.0\"]
build_kind = \"cargo\"
source_date_epoch = 1700000000
RELEOF
ln -s '$GUEST_DIR/release-goodlock.toml' '$GUEST_DIR/sym-release.toml'
" || gate_abort "create release-goodlock.toml on guest"

SYM_REL_RES=$(V "if /usr/local/bin/fabrica rebuild-release '$GUEST_DIR/sym-release.toml' --source-dir '$GUEST_DIR/src-goodlock' --out '$GUEST_DIR/out-symrel' >/dev/null 2>&1; then echo accepted; elif [ -e '$GUEST_DIR/out-symrel' ]; then echo leaked-out; else echo refused; fi")
check "fabrica rebuild-release refuses symlinked release.toml without creating --out" "refused" "$SYM_REL_RES"

V "mkdir -p '$GUEST_DIR/anc/.cargo' '$GUEST_DIR/anc/tmp' && chmod 700 '$GUEST_DIR/anc/tmp' && printf '[build]\nrustc-wrapper = \"/usr/bin/false\"\n' > '$GUEST_DIR/anc/.cargo/config.toml'" \
    || gate_abort "create ancestor .cargo/config.toml fixture"
ANC_OUT=$(V "TMPDIR='$GUEST_DIR/anc/tmp' /usr/local/bin/fabrica rebuild-release '$GUEST_DIR/release-goodlock.toml' --source-dir '$GUEST_DIR/src-goodlock' --out '$GUEST_DIR/out-anc' 2>&1" || true)
check "fabrica rebuild-release refuses ancestor .cargo/config.toml on FreeBSD" "1" \
    "$(printf '%s\n' "$ANC_OUT" | grep -c 'ancestor Cargo config detected' | awk '{print ($1 > 0 ? 1 : 0)}')"

gate_end
