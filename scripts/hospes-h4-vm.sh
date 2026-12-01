#!/bin/sh
# Hospes H4 in a FreeBSD VM (cloud-vm.sh): Widevine end to end. Shaka's Widevine test stream
# (angel-one) plays through the player as `nobody`, the CDM installed by hospes-install from
# Google's signed Chrome package and the licence POSTed through Nuntius to Shaka's proxy.
#
#   ARCH=amd64 sh scripts/hospes-h4-vm.sh        # (ARCH=aarch64 works the same way)
#   JAILED=1 ARCH=aarch64 sh scripts/hospes-h4-vm.sh   # as the system runs it: the player
#       as a jailed app, the CDM from OpenCdm, the licence through OpenFetcher (h4-jail-run.sh)
#
# The container has no direct route out, so the guest's network gets a fixture address,
# 1.2.3.100, as scripts/nuntius-vm-check.sh does: its port 443 is a host-side relay holding a
# throwaway CA's certificate for the proxy's name, which forwards each POST to the real proxy
# through this environment's own HTTPS proxy. The guest maps the name there and trusts the CA.
#
# The script (re)boots the VM with that network if it runs without it, then boots the fork
# kernel (hospes-k1-vm.sh kernel, which needs SRC= the fork checkout; nextboot is one-shot). hospes_trap.ko must be built
# (hospes-k1-vm.sh test or hospes-kmod.sh). Downloads (not in the tree, never committed):
# Shaka's media into $VMDIR/shaka and Google's InRelease, Packages and Chrome .deb into
# $VMDIR/chrome (CHROME_DEB=path reuses a .deb that matches the Packages fetched).
#
# Nothing here runs the CDM on the host: it runs only in the guest, under Hospes.
# INSTALL_ONLY=1 stops after the install step, before anything runs the CDM.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ARCH="${ARCH:-amd64}"
case "$ARCH" in
    aarch64|arm64) ARCH=aarch64; T=aarch64-unknown-freebsd; A=aarch64; KT=arm64; DEBARCH=arm64; VMDIR="${VMDIR:-$HOME/atrium-vm}" ;;
    *) ARCH=amd64; T=x86_64-unknown-freebsd; A=x86_64; KT=amd64; DEBARCH=amd64; VMDIR="${VMDIR:-$HOME/atrium-vm-amd64}" ;;
esac
S="${SYSROOT:-$VMDIR/sysroot}"
TU=$(echo "$T" | tr - _)
V="$ROOT/scripts/vssh"
PUB=1.2.3.100
PROXY=cwip-shaka-proxy.appspot.com
SHAKA=https://storage.googleapis.com/shaka-demo-assets/angel-one-widevine
APT=https://dl.google.com/linux/chrome/deb
MEDIA="v-0144p-0100k-libx264.mp4 v-0144p-0100k-vp9.webm a-eng-0096k-libopus-2c.webm dash.mpd"
FIX="$VMDIR/h4fix"
say() { printf '\n=== %s\n' "$*" >&2; }
die() { printf '\nFAILED: %s\n' "$*" >&2; exit 1; }

# ---- downloads ----------------------------------------------------------------
say "downloads"
mkdir -p "$VMDIR/shaka" "$VMDIR/chrome"
for f in $MEDIA; do
    [ -s "$VMDIR/shaka/$f" ] || curl -sSf -o "$VMDIR/shaka/$f" "$SHAKA/$f" || die "fetch $f"
done
curl -sSf -o "$VMDIR/chrome/InRelease" "$APT/dists/stable/InRelease" || die "fetch InRelease"
curl -sSf -o "$VMDIR/chrome/Packages" "$APT/dists/stable/main/binary-$DEBARCH/Packages" || die "fetch Packages"
# Which .deb the signed index names (verified on the host too: a bad index stops here).
(cd "$ROOT/hospes" && cargo build -q --release -p hospes-install) || die "hospes-install (host)"
IDX=$("$ROOT/hospes/target/release/hospes-install" widevine-index "$VMDIR/chrome/InRelease" "$VMDIR/chrome/Packages" "$DEBARCH") || die "index"
set -- $IDX
DEBPATH=$1 DEBSIZE=$2 DEBSHA=$3 DEBVER=$4
if [ -n "${CHROME_DEB:-}" ] && [ "$(sha256sum "$CHROME_DEB" | cut -d' ' -f1)" = "$DEBSHA" ]; then
    cp "$CHROME_DEB" "$VMDIR/chrome/chrome.deb"
elif [ ! -s "$VMDIR/chrome/chrome.deb" ] || [ "$(sha256sum "$VMDIR/chrome/chrome.deb" | cut -d' ' -f1)" != "$DEBSHA" ]; then
    curl -sSf -o "$VMDIR/chrome/chrome.deb" "$APT/$DEBPATH" || die "fetch $DEBPATH"
fi
echo "  chrome $DEBVER ($DEBSIZE bytes)" >&2

# ---- the licence relay ----------------------------------------------------------
say "licence relay ($PROXY at $PUB:443 -> the real proxy)"
mkdir -p "$FIX"
if [ ! -f "$FIX/ca.pem" ]; then
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 30 \
        -subj "/CN=atrium h4 fixture CA" -keyout "$FIX/ca.key" -out "$FIX/ca.pem" 2>/dev/null
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
        -subj "/CN=$PROXY" -keyout "$FIX/srv.key" -out "$FIX/srv.csr" 2>/dev/null
    printf 'subjectAltName=DNS:%s\nbasicConstraints=CA:FALSE\n' "$PROXY" > "$FIX/ext"
    openssl x509 -req -in "$FIX/srv.csr" -CA "$FIX/ca.pem" -CAkey "$FIX/ca.key" -CAcreateserial \
        -days 30 -extfile "$FIX/ext" -out "$FIX/srv.pem" 2>/dev/null || die "fixture certs"
fi
cat > "$FIX/relay.py" <<'EOF'
import http.server, os, socketserver, ssl, sys, urllib.request
d, upstream = sys.argv[1], sys.argv[2]
cafile = os.environ.get("SSL_CERT_FILE") or "/root/.ccr/ca-bundle.crt"
class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
        req = urllib.request.Request(upstream, data=body, method="POST",
                                     headers={"Content-Type": self.headers.get("Content-Type", "application/octet-stream")})
        try:
            with urllib.request.urlopen(req, timeout=20, context=ssl.create_default_context(cafile=cafile)) as r:
                status, out = r.status, r.read()
        except urllib.error.HTTPError as e:
            status, out = e.code, e.read()
        sys.stderr.write("POST %s %d bytes -> %d, %d bytes\n" % (self.path, len(body), status, len(out))); sys.stderr.flush()
        self.send_response(status); self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(len(out))); self.send_header("Connection", "close")
        self.end_headers(); self.wfile.write(out)
    def do_GET(self):
        self.send_response(404); self.send_header("Content-Length", "0"); self.send_header("Connection", "close"); self.end_headers()
    def log_message(self, f, *a): pass
class S(socketserver.ThreadingMixIn, http.server.HTTPServer): daemon_threads = True; allow_reuse_address = True
srv = S(("127.0.0.1", 18445), H)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); ctx.load_cert_chain(d + "/srv.pem", d + "/srv.key")
srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
srv.serve_forever()
EOF
pkill -f "$FIX/relay.py" 2>/dev/null || true
python3 -I "$FIX/relay.py" "$FIX" "https://$PROXY/no_auth" > "$FIX/relay.log" 2>&1 &
RELAY=$!
trap '[ -n "${RELAY:-}" ] && kill "$RELAY" 2>/dev/null || true' EXIT INT TERM
sleep 1
kill -0 "$RELAY" 2>/dev/null || die "relay: $(cat "$FIX/relay.log")"

# ---- the VM, with the fixture network and the fork kernel -----------------------------
say "boot"
# One VM at a time: the other architecture's goes down first.
case $ARCH in
    amd64) OTHER=aarch64; OTHER_VMDIR=$HOME/atrium-vm ;;
    *)     OTHER=amd64; OTHER_VMDIR=$HOME/atrium-vm-amd64 ;;
esac
if [ -f "$OTHER_VMDIR/vaahana.pid" ] && kill -0 "$(cat "$OTHER_VMDIR/vaahana.pid" 2>/dev/null || true)" 2>/dev/null; then
    ARCH=$OTHER sh "$ROOT/scripts/cloud-vm.sh" down >&2
fi
if [ -f "$VMDIR/vaahana.pid" ] && kill -0 "$(cat "$VMDIR/vaahana.pid" 2>/dev/null || true)" 2>/dev/null; then
    vargs=$(ps -o args= -p "$(cat "$VMDIR/vaahana.pid")" 2>/dev/null || true)
    printf '%s\n' "$vargs" | grep -q -- "--guestfwd $PUB:443:127.0.0.1:18445" \
        || ARCH=$ARCH sh "$ROOT/scripts/cloud-vm.sh" down >&2
fi
VAAHANA_EXTRA="--net-cidr 1.2.3.0/24,host=1.2.3.2 --guestfwd $PUB:443:127.0.0.1:18445" \
    ARCH=$ARCH sh "$ROOT/scripts/cloud-vm.sh" up >&2 || die "boot"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
if [ "$("$V" 'sysctl -n kern.bootfile' | tr -d '\r')" != /boot/kernel.atrium/kernel ]; then
    ARCH=$ARCH sh "$ROOT/scripts/hospes-k1-vm.sh" kernel >&2 || die "fork kernel"
fi

# ---- cross-build ------------------------------------------------------------------
say "cross-build ($T)"
X="-C link-arg=--sysroot=$S -C link-arg=-L$S/lib -C link-arg=-L$S/usr/lib -C link-arg=--dynamic-linker=/libexec/ld-elf.so.1 -C link-arg=$S/usr/lib/Scrt1.o -C link-arg=$S/usr/lib/crti.o -C link-arg=$S/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$S/usr/lib/crtendS.o -C link-arg=$S/usr/lib/crtn.o"
sh "$ROOT/scripts/hospes-build.sh" cdm "$T" >/dev/null || die "hospes-cdm cross-build"
(cd "$ROOT/hospes" && RUSTFLAGS="$X" cargo build --release -p hospes-install --target "$T" >&2) || die "hospes-install cross-build"
(cd "$ROOT/atrium-player" && env PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_SYSROOT_DIR="$S" PKG_CONFIG_LIBDIR="$S/usr/local/libdata/pkgconfig" \
    "CC_$TU=clang --target=$T --sysroot=$S" "CFLAGS_$TU=-I$S/usr/local/include" RUSTFLAGS="$X -C link-arg=-L$S/usr/local/lib" \
    cargo build --release --target "$T" -p atrium-player -p atrium-player-decode --bins --example atrium-player-bundle-launch >&2) || die "player cross-build (disk full?)"
AR_X=$(command -v llvm-ar || ls /opt/homebrew/opt/llvm/bin/llvm-ar /usr/local/opt/llvm/bin/llvm-ar 2>/dev/null | head -1)
export "CC_$TU=clang" "AR_$TU=${AR_X:-llvm-ar}" "CFLAGS_$TU=--target=$T --sysroot=$S"
(cd "$ROOT/navigator-fetch" && RUSTFLAGS="$X" cargo build --quiet --release --target "$T" -Z build-std=std,panic_abort --bin nuntiusd >&2) || die "nuntiusd cross-build"
(cd "$ROOT/nuntius" && RUSTFLAGS="$X" cargo build --quiet --release --target "$T" -Z build-std=std,panic_abort --example fetcher-standin >&2) || die "fetcher-standin cross-build"

if [ "${JAILED:-0}" = 1 ]; then
    # The Portcullis stack (portcullisd, jaild, opifex) as the system runs it.
    (cd "$ROOT/portcullis" && TESSERA_CORE_LIB="$ROOT/atrium-tessera/core" RUSTFLAGS="$X" \
        cargo build --quiet --release --target "$T" \
        -p jaild -p atrium-volumes -p portcullisd -p portcullis-cli -p opifex) >&2 || die "portcullis cross-build"
    deploy_portcullis() {
        if [ "${VM_SSH_PORT:-2222}" = 2222 ]; then
            CROSS_RUSTFLAGS="$X" TARGET=$T sh "$ROOT/scripts/deploy-portcullis.sh"
            return
        fi
        _real_ssh=$(command -v ssh); _real_scp=$(command -v scp)
        _dpwrap=$(mktemp -d "${TMPDIR:-/tmp}/dpwrap.XXXXXX") || return 1
        cat > "$_dpwrap/ssh" <<EOF
#!/bin/sh
prev=
for a do
    shift
    if [ "\$prev" = -p ] && [ "\$a" = 2222 ]; then set -- "\$@" "${VM_SSH_PORT}"; prev=
    else set -- "\$@" "\$a"; prev=\$a; fi
done
exec "$_real_ssh" "\$@"
EOF
        cat > "$_dpwrap/scp" <<EOF
#!/bin/sh
prev=
for a do
    shift
    if [ "\$prev" = -P ] && [ "\$a" = 2222 ]; then set -- "\$@" "${VM_SSH_PORT}"; prev=
    else set -- "\$@" "\$a"; prev=\$a; fi
done
exec "$_real_scp" "\$@"
EOF
        chmod +x "$_dpwrap/ssh" "$_dpwrap/scp"
        PATH="$_dpwrap:$PATH" CROSS_RUSTFLAGS="$X" TARGET=$T sh "$ROOT/scripts/deploy-portcullis.sh"
        _dprc=$?
        rm -rf "$_dpwrap"
        return "$_dprc"
    }
    deploy_portcullis 2>&1 | grep -v -e '^warning' -e '^ *|' -e '^ \+= ' | tail -2 >&2
fi

# ---- copy and run -------------------------------------------------------------------
say "run in the guest"
B=$(mktemp -d)/h4vm
mkdir -p "$B/bin" "$B/media" "$B/chrome"
for f in hospes/target/$T/release/hospes-cdm hospes/target/$T/release/hospes-install \
         atrium-player/target/$T/release/atrium-player atrium-player/target/$T/release/atrium-player-decode \
         navigator-fetch/target/$T/release/nuntiusd nuntius/target/$T/release/examples/fetcher-standin; do
    cp "$ROOT/$f" "$B/bin/"
done
for f in "$B"/bin/*; do llvm-strip "$f" 2>/dev/null || true; done
for f in $MEDIA; do cp "$VMDIR/shaka/$f" "$B/media/"; done
cp "$VMDIR/chrome/InRelease" "$VMDIR/chrome/Packages" "$VMDIR/chrome/chrome.deb" "$B/chrome/"
cp "$ROOT/atrium-player/target/$T/release/examples/atrium-player-bundle-launch" "$B/bin/"
cp "$ROOT/hospes/vm/h4-jail-run.sh" "$ROOT/scripts/hospes-cdm-bundle.sh" "$ROOT/scripts/nuntius-bundle.sh" "$B/"
cp "$FIX/ca.pem" "$ROOT/hospes/vm/h4-run.sh" "$ROOT/hospes/kmod/out/$KT-${KERNCONF:-ATRIUM-NODEBUG}/hospes_trap.ko" "$B/"
tar czf - -C "$(dirname "$B")" h4vm | "$V" 'rm -rf /tmp/h4vm && tar xzf - -C /tmp'
# A full host disk has cut a copy short without an error: check the largest file arrived whole.
[ "$("$V" 'sha256 -q /tmp/h4vm/chrome/chrome.deb' | tr -d '\r')" = "$DEBSHA" ] || die "the Chrome package did not reach the guest whole (host disk full?)"
rm -rf "$(dirname "$B")"
rc=0
"$V" "cd /tmp/h4vm && PUB=$PUB INSTALL_ONLY=${INSTALL_ONLY:-0} ${VIDEOS:+VIDEOS='$VIDEOS'} TRACE=${TRACE:-0} PLAY_TIMEOUT=${PLAY_TIMEOUT:-900} sh $([ "${JAILED:-0}" = 1 ] && echo h4-jail-run.sh || echo h4-run.sh)" || rc=$?
echo "relay: $(grep -c '^POST' "$FIX/relay.log") licence POSTs"; grep '^POST' "$FIX/relay.log" | head -5
exit $rc
