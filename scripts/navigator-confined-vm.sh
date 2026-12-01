#!/bin/sh
# The Navigator with its pages confined (docs/spec/navigator-ui.md §2.1,
# §14): the live stack of navigator-live-vm.sh, but every part that touches
# a page runs as shipped, in a jail of its own, and pages come over a
# network instead of from fixture files.
#
#   sh scripts/cloud-vm.sh down     # if it was booted without the fixture net
#   sh scripts/navigator-confined-vm.sh [out-dir]
#   PORTAL_LAN=1 sh scripts/navigator-confined-vm.sh [out-dir]
#
# PORTAL_LAN=1: the sign-in window's section runs on a real portal LAN
# instead of portal_standin: a second NIC (vtnet1) on atrium-net/sim/lan.py
# (router, DHCP, DNS, the web held behind a captive portal), atrium-net
# with its probe on vtnet1 and atrium-netconf's network-portal socket, as
# scripts/atrium-net-gate.sh runs them.
#
# - The page child (org.atrium.navigator.page) is started by the real
#   limend, as _limen, through portcullisd's ExecInstance: one jail per
#   page, as a uid of the person's (and persona's) own (a per-instance
#   system worker rule), with one capability,
#   `navigator-page` (navigatord's ticket socket). scripts/navigator-page-bundle.sh.
# - navigatord runs without --unconfined-for-testing, as an unprivileged
#   broker (navtest): each page is fetched by navigator-fetchd in a jail of
#   its own (org.atrium.navigator.fetcher, network) and converted by
#   prerender in a one-shot jail with no capabilities
#   (org.atrium.navigator.converter), as navigator-converter-jail-e2e.sh
#   installs them.
# - The network is the hermetic "public" fixture of nuntius-vm-check.sh:
#   slirp in 1.2.3.0/24, 1.2.3.100:80/443 forwarded to a host-side server
#   that serves navigator-ui/fixtures by Host, with a throwaway CA the
#   fetcher's bundle trusts. The guest's /etc/hosts names the fixture
#   sites.
#
# Needs `scripts/cloud-vm.sh setup` (image, sysroot, portcullis stack) and
# kern.racct.enable=1 (every worker here asks for a memory limit).
# - frescod runs as _frescod and starts each client's renderer (the UI's
#   window, each page's window) through portcullisd, in a jail of its own
#   as _fresco-render (org.atrium.fresco.renderer, scripts/fresco-renderer-bundle.sh;
#   fresco-f4-split.md).
# What is not confined here: navigator-ui (an ordinary process as navtest)
# and forum-wm (as root).
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT="${1:-$ROOT/scratch/navigator-confined}"
VMDIR="${VMDIR:-$HOME/atrium-vm}"
WAIT="${WAIT:-120}"
GAP="${GAP:-20}"
KEY="$HOME/.ssh/fresco_bsd_ed25519"
SSHOPT="-i $KEY -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
g() { ssh $SSHOPT -o ConnectTimeout=30 -p "${VM_SSH_PORT:-2222}" root@localhost "$@"; }
put() { scp $SSHOPT -P "${VM_SSH_PORT:-2222}" -q "$1" "root@localhost:$2"; }
get() { scp $SSHOPT -P "${VM_SSH_PORT:-2222}" -q "root@localhost:$1" "$2"; }
FIX="$VMDIR/navfix"
PUB=1.2.3.100
SITES="atlas.example old-atlas.example"
PSOCK=/atrium/sockets/portcullis/portcullis.sock
D=/opt/navigator-confined
PAGE_ID=org.atrium.navigator.page
CONV_ID=org.atrium.navigator.converter
FETCH_ID=org.atrium.navigator.fetcher
fails=0
ok() { echo "  ok: $*"; }
bad() { echo "  FAIL: $*"; fails=$((fails + 1)); }
die() { echo "ABORT: $*"; exit 1; }
PORTAL_LAN="${PORTAL_LAN:-0}"
MAIL_APP=/var/lib/atrium/apps/org.atrium.mail
MAIL_ASIDE=/var/lib/atrium/navigator-confined-mail-$$
cleanup() {
    [ -n "${SRVPID:-}" ] && kill "$SRVPID" 2>/dev/null
    [ -n "${LANPID:-}" ] && kill "$LANPID" 2>/dev/null
    if [ "${MAIL_ISOLATED:-0}" = 1 ]; then
        g "if [ -e $MAIL_ASIDE ]; then test ! -e $MAIL_APP && mv $MAIL_ASIDE $MAIL_APP; fi" \
            || die "could not restore the installed Mail bundle from $MAIL_ASIDE"
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

mkdir -p "$OUT"
echo "=== fixture network"
mkdir -p "$FIX"
if [ ! -f "$FIX/srv.pem" ]; then
    openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -days 30 \
        -subj "/CN=atrium navigator fixture CA" -keyout "$FIX/ca.key" -out "$FIX/ca.pem" 2>/dev/null
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes \
        -subj "/CN=atlas.example" -keyout "$FIX/srv.key" -out "$FIX/srv.csr" 2>/dev/null
    printf 'subjectAltName=IP:%s,DNS:atlas.example,DNS:old-atlas.example\nbasicConstraints=CA:FALSE\n' "$PUB" > "$FIX/ext"
    openssl x509 -req -in "$FIX/srv.csr" -CA "$FIX/ca.pem" -CAkey "$FIX/ca.key" -CAcreateserial \
        -days 30 -extfile "$FIX/ext" -out "$FIX/srv.pem" 2>/dev/null || die "fixture certs"
fi
cat > "$FIX/server.py" <<'EOF'
import http.server, os, socketserver, ssl, sys, threading
root = os.path.realpath(sys.argv[2])
TYPES = {".css": "text/css", ".pdf": "application/pdf"}
class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        host = (self.headers.get("Host") or "").split(":")[0].lower()
        rel = self.path.split("?")[0].lstrip("/") or "index.html"
        p = os.path.realpath(os.path.join(root, host, rel))
        if os.path.isdir(p): p = os.path.join(p, "index.html")
        if not p.startswith(root + os.sep) or not os.path.isfile(p):
            body, code, ctype = b"not here\n", 404, "text/plain"
        else:
            body, code = open(p, "rb").read(), 200
            ctype = TYPES.get(os.path.splitext(p)[1], "text/html; charset=utf-8")
        self.send_response(code); self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body))); self.send_header("Connection", "close")
        self.end_headers(); self.wfile.write(body)
    def do_POST(self):
        # The sign-in window's form (atrium-net.md §8.1 P5): logged, then
        # 303 to the "online" page, as a portal does.
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(min(n, 65536)).decode("utf-8", "replace")
        sys.stderr.write("POST %s %s body=%s\n" % (self.path, self.headers.get("Content-Type"), body)); sys.stderr.flush()
        self.send_response(303 if self.path == "/portal/login" else 404)
        self.send_header("Location", "/portal/online.html"); self.send_header("Content-Length", "0")
        self.send_header("Connection", "close"); self.end_headers()
    def log_message(self, f, *a): sys.stderr.write((f % a) + "\n"); sys.stderr.flush()
class S(socketserver.ThreadingMixIn, http.server.HTTPServer): daemon_threads = True; allow_reuse_address = True
d = sys.argv[1]
plain = S(("127.0.0.1", 18081), H)
tls = S(("127.0.0.1", 18444), H)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); ctx.load_cert_chain(d + "/srv.pem", d + "/srv.key")
tls.socket = ctx.wrap_socket(tls.socket, server_side=True)
threading.Thread(target=plain.serve_forever, daemon=True).start()
tls.serve_forever()
EOF
python3 -I "$FIX/server.py" "$FIX" "$ROOT/navigator-ui/fixtures" > "$FIX/server.log" 2>&1 &
SRVPID=$!
sleep 1
kill -0 "$SRVPID" 2>/dev/null || die "fixture server: $(cat "$FIX/server.log")"
echo "  $SITES at $PUB (server on 127.0.0.1:18081/18444)"

echo "=== boot"
VAAHANA_EXTRA="--net-cidr 1.2.3.0/24,host=1.2.3.2 --guestfwd $PUB:80:127.0.0.1:18081 --guestfwd $PUB:443:127.0.0.1:18444"
if [ -f "$VMDIR/vaahana.pid" ] && kill -0 "$(cat "$VMDIR/vaahana.pid" 2>/dev/null || true)" 2>/dev/null; then
    vargs=$(ps -o args= -p "$(cat "$VMDIR/vaahana.pid")" 2>/dev/null || true)
    printf '%s\n' "$vargs" | grep -q -- "--guestfwd $PUB:80:127.0.0.1:18081" \
        && printf '%s\n' "$vargs" | grep -q -- "--guestfwd $PUB:443:127.0.0.1:18444" \
        || die "the VM is running without this fixture network: sh scripts/cloud-vm.sh down"
fi
if [ "$PORTAL_LAN" = 1 ]; then
    # The portal LAN on a second NIC (atrium-net-gate.sh's), its control
    # on 127.0.0.1:7803. lan.py runs to the end: with resolv.conf on
    # unbound forwarding to the LAN, sshd's lookups stall without it.
    VAAHANA_EXTRA="$VAAHANA_EXTRA --nic socket:local=127.0.0.1:7802,peer=127.0.0.1:7801,mac=02:4e:00:00:00:01"
    pkill -f atrium-net/sim/lan.py 2>/dev/null || true
    python3 "$ROOT/atrium-net/sim/lan.py" 3600 > "$OUT/lan.log" 2>&1 &
    LANPID=$!
    sleep 1
    kill -0 "$LANPID" 2>/dev/null || die "lan.py: $(tail -3 "$OUT/lan.log")"
fi
lanctl() {
    python3 - "$1" <<'PY'
import socket, sys
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(5)
s.sendto(sys.argv[1].encode(), ("127.0.0.1", 7803)); print(s.recv(4096).decode())
PY
}
lanstat() { lanctl stats | python3 -c "import json,sys; print(json.load(sys.stdin).get('$1', 0))"; }
VAAHANA_EXTRA="$VAAHANA_EXTRA" sh "$ROOT/scripts/cloud-vm.sh" up || die "boot"
[ "$PORTAL_LAN" != 1 ] || g "ifconfig vtnet1 >/dev/null 2>&1" || die "no vtnet1: the VM was booted without the portal LAN (sh scripts/cloud-vm.sh down)"
[ "$(g "sysctl -n kern.racct.enable" | tr -d '\r')" = 1 ] || die "kern.racct.enable is 0 (loader.conf, then reboot)"

set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
# After cloud-vm.sh env, which sets its own S (the sysroot).
S=/tmp/nconf
R="$TARGET/release"
if [ "${BUILD:-1}" = 1 ]; then
    echo "=== cross-build"
    T=$(echo "$TARGET" | tr - _)
    if ! env | grep -q "^CC_$T="; then
        # The macOS system ar can leave ring's FreeBSD object archive empty.
        llvm=/opt/homebrew/opt/llvm/bin
        if [ -x "$llvm/clang" ] && [ -x "$llvm/llvm-ar" ]; then
            cc="$llvm/clang"; archiver="$llvm/llvm-ar"
        else
            cc=$(command -v clang); archiver=$(command -v llvm-ar || command -v ar)
        fi
        export "CC_$T=$cc" "CFLAGS_$T=--target=$TARGET --sysroot=${SYSROOT:-$HOME/atrium-vm/sysroot}" "AR_$T=$archiver"
    fi
    xb() { (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || die "build $1"; }
    # The whole portcullis workspace: deploy-portcullis.sh deploys only
    # missing binaries, and would otherwise leave a stale portcullisd.
    (cd "$ROOT/portcullis" && TESSERA_CORE_LIB="$ROOT/atrium-tessera/core" RUSTFLAGS="$CROSS_RUSTFLAGS" \
        cargo build -q --release --target "$TARGET" \
        -p jaild -p atrium-volumes -p portcullisd -p portcullis-cli -p opifex) || die "portcullis cross-build"
    # atrium-net's network-portal socket, a stand-in (the sign-in window).
    (cd "$ROOT/portcullis" && TESSERA_CORE_LIB="$ROOT/atrium-tessera/core" RUSTFLAGS="$CROSS_RUSTFLAGS" \
        cargo build -q --release --target "$TARGET" -p portcullisd --example portal_standin) || die "portal_standin"
    xb frescod "--bin frescod --bin fresco-renderer"
    xb forum-wm "--bin forum-wm"
    xb navigator-ui "--bin navigator-ui"
    xb navigator-page "--bin navigator-page"
    xb limen "--bin limend"
    xb navigator-prerender "--bin prerender"
    xb navigator-fetch "--bin navigator-fetchd --bin nuntiusd"
    xb navigatord "--bin navigatord"
    xb monstrator "--bin monstratord --example monctl --example link-probe"
    xb tabula "--bin tabulad"
    xb opifex-sheet "--bin opifex-sheetd"
    xb prelum-sheet "--bin atrium-prelum-sheet"
    xb atrium-open "--example open-probe"
    [ "$PORTAL_LAN" != 1 ] || xb atrium-net "-p atrium-net -p atrium-lease -p atrium-netconf"
fi

echo "=== portcullis"
# atrium-net's sockets: portal_standin's, or atrium-netconf's on the LAN.
NETCONF=$S/pstand
[ "$PORTAL_LAN" = 1 ] && NETCONF=/tmp/atrium-net/sockets
# The portcullisd this script started last time holds its binary (ETXTBSY).
g "pkill -x portcullisd; sleep 1; true"
deploy_portcullis() {
    if [ "${VM_SSH_PORT:-2222}" = 2222 ]; then
        sh "$ROOT/scripts/deploy-portcullis.sh"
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
    PATH="$_dpwrap:$PATH" sh "$ROOT/scripts/deploy-portcullis.sh"
    _dprc=$?
    rm -rf "$_dpwrap"
    return "$_dprc"
}
deploy_portcullis 2>&1 | grep -v -e '^warning' -e '^ *|' -e '^ \+= ' | tail -2
for b in portcullisd portcullis opifex; do
    [ "$(sha256sum "$ROOT/portcullis/target/$R/$b" | cut -d' ' -f1)" = "$(g "sha256 -q /usr/local/bin/$b" | tr -d '\r')" ] \
        || die "/usr/local/bin/$b is not the build just made"
done
g "P=/etc/atrium/jaild.policy.toml
    if grep -q '^allow_rctl' \$P; then sed -i '' 's/^allow_rctl.*/allow_rctl = true/' \$P
    elif grep -q '^\[resource_control\]' \$P; then sed -i '' '/^\[resource_control\]/a\\
allow_rctl = true
' \$P
    else printf '\n[resource_control]\nallow_rctl = true\n' >> \$P; fi
    # The install sheet's socket directory for atrium-app: links (etc/jaild.policy.toml).
    grep -q '\"/atrium/sockets/opifex-sheet\"' \$P || sed -i '' '/\"\/atrium\/sockets\/fresco-activation\",/a\\
    \"/atrium/sockets/opifex-sheet\",
' \$P
    # Tabula's socket directory for monstratord's Copy address (etc/jaild.policy.toml).
    grep -q '\"/atrium/sockets/clipboard\"' \$P || sed -i '' '/\"\/atrium\/sockets\/fresco-activation\",/a\\
    \"/atrium/sockets/clipboard\",
' \$P
    service atrium-jaild restart >/dev/null 2>&1; sleep 2
    pkill -x portcullisd; sleep 1; mkdir -p /atrium/sockets/portcullis; rm -f $PSOCK
    : > /var/log/atrium/portcullisd-navigator.log
    # atrium-net's network-portal socket is portal_standin's here (the
    # sign-in window's section).
    env PORTCULLISD_NETCONF_DIR=$NETCONF daemon -f -o /var/log/atrium/portcullisd-navigator.log /usr/local/bin/portcullisd --socket $PSOCK; sleep 3
    pgrep -f atrium-jaild >/dev/null && test -S $PSOCK" || die "jaild restart / portcullisd start"
echo "  jaild (rctl allowed) and portcullisd on $PSOCK"

echo "=== binaries"
g "pkill -x navigator-ui; pkill -f atrium-prelum-sheet; pkill -x forum-wm; pkill -x limend; pkill -x navigatord; pkill -x frescod; pkill -x tabulad; pkill -x link-probe; pkill -x opifexd; sleep 1; rm -rf $S; mkdir -p $D $S /var/run/atrium; chmod 777 $S; true"
for b in "$ROOT/frescod/target/$R/frescod" "$ROOT/frescod/target/$R/fresco-renderer" "$ROOT/forum-wm/target/$R/forum-wm" \
         "$ROOT/navigator-ui/target/$R/navigator-ui" "$ROOT/navigator-page/target/$R/navigator-page" \
         "$ROOT/limen/target/$R/limend" "$ROOT/navigator-prerender/target/$R/prerender" \
         "$ROOT/navigator-fetch/target/$R/navigator-fetchd" "$ROOT/navigatord/target/$R/navigatord" \
         "$ROOT/navigator-fetch/target/$R/nuntiusd" "$ROOT/scripts/nuntius-bundle.sh" "$ROOT/portcullis/target/$R/examples/portal_standin" \
         "$ROOT/scripts/navigator-page-bundle.sh" "$ROOT/scripts/fresco-renderer-bundle.sh" \
         "$ROOT/scripts/navigator-broker-bundle.sh" "$ROOT/scripts/navigator-ui-bundle.sh" "$FIX/ca.pem" \
         "$ROOT/monstrator/target/$R/monstratord" "$ROOT/monstrator/target/$R/examples/monctl" \
         "$ROOT/monstrator/target/$R/examples/link-probe" "$ROOT/tabula/target/$R/tabulad" \
         "$ROOT/opifex-sheet/target/$R/opifex-sheetd" "$ROOT/prelum-sheet/target/$R/atrium-prelum-sheet" "$ROOT/portcullis/target/$R/opifexd" "$ROOT/portcullis/target/$R/opifex-check" \
         "$ROOT/atrium-open/target/$R/examples/open-probe" "$ROOT/scripts/monstrator-service.sh" \
         "$ROOT/monstrator/etc/services.d/38-atrium-monstratord.toml" \
         "$ROOT/portcullis/target/$R/atrium-portcullisd-bootstrap"; do
    h=$(sha256sum "$b" | cut -d' ' -f1)
    [ "$h" = "$(g "sha256 -q $D/$(basename "$b") 2>/dev/null || true")" ] && continue
    put "$b" "$D/"
    # TCG scp sometimes lands a run of zeros: check every file.
    [ "$h" = "$(g "sha256 -q $D/$(basename "$b")")" ] || die "hash mismatch for $(basename "$b")"
done
g "mkdir -p /usr/local/share/fonts/ibm-plex"
for f in "$ROOT"/fonts/ibm-plex/*.ttf "$ROOT"/fonts/phosphor/*.ttf; do
    g "test -f /usr/local/share/fonts/ibm-plex/$(basename "$f")" || put "$f" /usr/local/share/fonts/ibm-plex/
done
if [ "$PORTAL_LAN" = 1 ]; then
    AN="$ROOT/atrium-net/target/$R"
    g "mkdir -p /tmp/atrium-net"
    for b in "$AN/atrium-net" "$AN/atrium-lease" "$AN/atrium-probe" "$AN/atrium-netconf" \
             "$ROOT/atrium-net/etc/unbound-atrium-local.conf" "$ROOT/atrium-net/etc/unbound-atrium-tls.conf"; do
        h=$(sha256sum "$b" | cut -d' ' -f1)
        n=0  # TCG scp sometimes lands a run of zeros: send again.
        until put "$b" /tmp/atrium-net/ && [ "$h" = "$(g "sha256 -q /tmp/atrium-net/$(basename "$b")")" ]; do
            n=$((n + 1)); [ $n -lt 3 ] || die "hash mismatch for $(basename "$b")"
        done
    done
fi
echo "  staged in $D"

echo "=== bundles"
# This chooser exercises exactly the two fixture mailto handlers.
g "test ! -e $MAIL_ASIDE" || die "Mail fixture staging path is busy: $MAIL_ASIDE"
MAIL_ISOLATED=1
g "if [ -e $MAIL_APP ]; then mv $MAIL_APP $MAIL_ASIDE; fi" \
    || die "could not set aside the installed Mail bundle"
g "set -e
    grep -q 'atlas.example' /etc/hosts || printf '$PUB $SITES\n' >> /etc/hosts
    test -f /root/e2e-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/e2e-key.pem
    openssl ec -in /root/e2e-key.pem -pubout -out /root/e2e-pub.pem 2>/dev/null
    mkdir -p /etc/atrium/publishers && cp /root/e2e-pub.pem /etc/atrium/publishers/e2e.pem
    rm -rf /root/conv-bundle && mkdir -p /root/conv-bundle/bin
    cp $D/prerender /root/conv-bundle/bin/prerender
    printf '[app]\nid = \"$CONV_ID\"\nname = \"Navigator converter\"\nversion = \"1\"\nentry = \"bin/prerender\"\n\n[resources]\nmemory = \"4G\"\ncpu = 100\n\n[resources.pool]\nweight = 1.0\nfloor = \"256M\"\n' > /root/conv-bundle/atrium.toml
    openssl dgst -sha256 -sign /root/e2e-key.pem -out /root/conv-bundle/atrium.toml.sig /root/conv-bundle/atrium.toml
    opifex install /root/conv-bundle
    rm -rf /root/fetch-bundle && mkdir -p /root/fetch-bundle/bin /root/fetch-bundle/etc/ssl
    cp $D/navigator-fetchd /root/fetch-bundle/bin/navigator-fetchd
    cat /etc/ssl/cert.pem $D/ca.pem > /root/fetch-bundle/etc/ssl/cert.pem
    cp /etc/resolv.conf /etc/hosts /etc/nsswitch.conf /root/fetch-bundle/etc/ 2>/dev/null || true
    printf '[app]\nid = \"$FETCH_ID\"\nname = \"Navigator fetcher\"\nversion = \"1\"\nentry = \"bin/navigator-fetchd\"\n\n[capabilities]\nnetwork = \"full\"\n\n[resources]\nmemory = \"256M\"\ncpu = 100\n' > /root/fetch-bundle/atrium.toml
    openssl dgst -sha256 -sign /root/e2e-key.pem -out /root/fetch-bundle/atrium.toml.sig /root/fetch-bundle/atrium.toml
    opifex install /root/fetch-bundle
    portcullis policy grant --system $FETCH_ID
    chmod +x $D/navigator-page
    sh $D/navigator-page-bundle.sh $D/navigator-page /root/e2e-key.pem /usr/local/bin/opifex
    chmod +x $D/fresco-renderer
    cd /root && sh $D/fresco-renderer-bundle.sh $D/fresco-renderer /usr/local/share/fonts /root/e2e-key.pem /usr/local/bin/opifex
    pw usershow _limen >/dev/null 2>&1 || pw useradd _limen -u 65022 -d /nonexistent -s /usr/sbin/nologin
    pw usershow navtest >/dev/null 2>&1 || pw useradd navtest -m
    printf '%s\n' NAVIGATORD_SOCKET=/atrium/sockets/navigator/{instance}.sock \
        FRESCOD_CHROME_SOCK=/atrium/sockets/fresco-chrome/fresco-chrome.sock \
        NAVIGATORD_ACTIVATION=/atrium/sockets/fresco-activation/fresco-activation.sock \
        NAVIGATORD_LIMEN=/atrium/sockets/limen/limend.sock PORTCULLIS_SOCKET=$PSOCK \
        NAVIGATORD_CONVERTER=jail:$CONV_ID NAVIGATORD_FETCHD=jail:$FETCH_ID \
        NAVIGATORD_STORE=/var/db/navigatord/store \
        NAVIGATORD_UI=jail:org.atrium.navigator.ui NAVIGATORD_TRAILS=/var/db/navigatord/trails.json \
        NAVIGATORD_SCHEMES=mailto \
        NAVIGATOR_UI_TRACE=1 NAVIGATOR_UI_WIRE_LOG=1 NAVIGATOR_UI_LIVE=1 NAVIGATOR_UI_OPEN=https://atlas.example/wiki/Atrium > /root/navigatord.conf
    chmod +x $D/navigator-ui
    sh $D/navigator-ui-bundle.sh $D/navigator-ui /root/e2e-key.pem /usr/local/bin/opifex
    # Nuntius, the system fetcher: the sign-in window's (OpenPortalFetcher).
    chmod +x $D/nuntiusd $D/portal_standin
    sh $D/nuntius-bundle.sh $D/nuntiusd /root/e2e-key.pem /usr/local/bin/opifex
    chmod +x $D/navigatord
    sh $D/navigator-broker-bundle.sh $D/navigatord /root/navigatord.conf /root/e2e-key.pem /usr/local/bin/opifex
    # A mail app for the hand-off (opening-links.md L4): atrium-open's
    # open-probe, taking mailto: links.
    rm -rf /root/mail-bundle && mkdir -p /root/mail-bundle/bin && cp $D/open-probe /root/mail-bundle/bin/
    printf '[app]\nid = \"org.test.mail\"\nname = \"Test mail\"\nversion = \"1\"\nentry = \"bin/open-probe\"\n\n[[links]]\nschemes = [\"mailto\"]\n' > /root/mail-bundle/atrium.toml
    openssl dgst -sha256 -sign /root/e2e-key.pem -out /root/mail-bundle/atrium.toml.sig /root/mail-bundle/atrium.toml
    opifex install /root/mail-bundle
    # A second one: with two and no default, Monstrator asks in its sheet.
    rm -rf /root/mail2-bundle && cp -R /root/mail-bundle /root/mail2-bundle
    printf '[app]\nid = \"org.test.mail2\"\nname = \"Test mail 2\"\nversion = \"1\"\nentry = \"bin/open-probe\"\n\n[[links]]\nschemes = [\"mailto\"]\n' > /root/mail2-bundle/atrium.toml
    openssl dgst -sha256 -sign /root/e2e-key.pem -out /root/mail2-bundle/atrium.toml.sig /root/mail2-bundle/atrium.toml
    opifex install /root/mail2-bundle
    # A PDF app for a download's Open (navigator-ui.md §6.4): open-probe
    # again, opening application/pdf.
    rm -rf /root/pdf-bundle && cp -R /root/mail-bundle /root/pdf-bundle
    printf '[app]\nid = \"org.test.pdfview\"\nname = \"Test PDF\"\nversion = \"1\"\nentry = \"bin/open-probe\"\n\n[[opens]]\ntypes = [\"application/pdf\"]\n' > /root/pdf-bundle/atrium.toml
    openssl dgst -sha256 -sign /root/e2e-key.pem -out /root/pdf-bundle/atrium.toml.sig /root/pdf-bundle/atrium.toml
    opifex install /root/pdf-bundle
    rm -f /var/db/atrium/navtest/links.toml
    # navtest has a Work persona (personas.md §2) for the Work Navigator.
    mkdir -p /var/db/atrium/navtest; P=/var/db/atrium/navtest/policy.toml
    grep -q '^.personas.work.' \$P 2>/dev/null || printf '\n[personas.work]\ncolour = \"blue\"\n' >> \$P
    # Only these two take mailto: here (vm-apps-access-check.sh's own may linger).
    for a in org.test.new org.test.sys; do opifex uninstall \$a >/dev/null 2>&1 || true; done
    chmod +x $D/monstratord $D/monctl $D/link-probe
    # An app with a window that opens a web link with a press in it.
    rm -rf /root/linkprobe-bundle && mkdir -p /root/linkprobe-bundle/bin && cp $D/link-probe /root/linkprobe-bundle/bin/
    printf '[app]\nid = \"org.test.linkprobe\"\nname = \"Link probe\"\nversion = \"1\"\nentry = \"bin/link-probe\"\n\n[capabilities]\ngraphics = \"fresco\"\nopen-uri = true\n' > /root/linkprobe-bundle/atrium.toml
    openssl dgst -sha256 -sign /root/e2e-key.pem -out /root/linkprobe-bundle/atrium.toml.sig /root/linkprobe-bundle/atrium.toml
    opifex install /root/linkprobe-bundle
    portcullis policy grant --system org.test.linkprobe
    # The same probe, asking for atrium-app://org.atrium.l5hello, an app
    # that is only in the catalog (opening-links.md §4.3, L5).
    rm -rf /root/appprobe-bundle && mkdir -p /root/appprobe-bundle/bin && cp $D/link-probe /root/appprobe-bundle/bin/
    echo atrium-app://org.atrium.l5hello > /root/appprobe-bundle/link-probe.url
    printf '[app]\nid = \"org.test.appprobe\"\nname = \"App probe\"\nversion = \"1\"\nentry = \"bin/link-probe\"\n\n[capabilities]\ngraphics = \"fresco\"\nopen-uri = true\nclipboard = true\n' > /root/appprobe-bundle/atrium.toml
    openssl dgst -sha256 -sign /root/e2e-key.pem -out /root/appprobe-bundle/atrium.toml.sig /root/appprobe-bundle/atrium.toml
    opifex install /root/appprobe-bundle
    portcullis policy grant --system org.test.appprobe
    # The install sheet's users and socket directory (opifex-sheet-service.sh).
    id _opifexsheet >/dev/null 2>&1 || pw useradd _opifexsheet -u 65042 -d /nonexistent -s /usr/sbin/nologin -c 'Opifex install sheet'
    id _opifex >/dev/null 2>&1 || pw useradd _opifex -u 65041 -d /nonexistent -s /usr/sbin/nologin -c 'Opifex worker'
    install -d -o _opifexsheet -m 0755 /atrium/sockets/opifex-sheet
    sh $D/monstrator-service.sh $D/monstratord $D/38-atrium-monstratord.toml" > "$OUT.bundles.log" 2>&1 \
    || die "bundles: $(tail -5 "$OUT.bundles.log")"
for a in org.test.mail:open-probe org.test.mail2:open-probe org.atrium.navigator:navigatord org.atrium.navigator.ui:navigator-ui $PAGE_ID:navigator-page $CONV_ID:prerender $FETCH_ID:navigator-fetchd org.atrium.fresco.renderer:fresco-renderer; do
    g "test -x /var/lib/atrium/apps/${a%%:*}/bin/${a#*:}" && ok "${a%%:*} installed" || bad "${a%%:*} not installed"
done
g "awk '/^\\[workers.\"$PAGE_ID\"\\]/ {f=1; next} /^\\[/ {f=0} f && /^per_instance *= *true/ {ok=1} END {exit !ok}' /etc/atrium/policy.toml" && ok "worker rule: _limen starts the page as a uid of the instance it serves" || bad "no per-instance worker rule for $PAGE_ID"

echo "=== start"
# frescod as _frescod, renderers from portcullisd (no FRESCOD_RENDERER_LAUNCHER):
# the worker rule runs each as _fresco-render.
# frescod's activation and chrome sockets and limend's are in directories of
# their own under /atrium/sockets, which the Navigator's jail mounts.
# frescod's own socket where jails find it (Monstrator's sheet, §6).
FS=/atrium/sockets/fresco/fresco.sock
AS=/atrium/sockets/fresco-activation/fresco-activation.sock
CS=/atrium/sockets/fresco-chrome/fresco-chrome.sock
LS=/atrium/sockets/limen/limend.sock
# navigatord's control socket, named by its uid (shared with any other
# Navigator instance's).
NS="/atrium/sockets/navigator/[0-9]*.sock"
g "mkdir -p /atrium/sockets/fresco /atrium/sockets/fresco-activation /atrium/sockets/fresco-chrome /atrium/sockets/limen /atrium/sockets/navigator \
      /atrium/sockets/navigator-page /atrium/sockets/arca /atrium/sockets/arca-courier /atrium/sockets/opifex \
      /atrium/sockets/audio /atrium/sockets/sigillum
   chown _frescod /atrium/sockets/fresco /atrium/sockets/fresco-activation /atrium/sockets/fresco-chrome; chown _limen /atrium/sockets/limen
   rm -f /atrium/sockets/navigator/*.sock /atrium/sockets/navigator-page/*.sock
   # Bound by the Navigator's per-app uid, which portcullisd allocates at its
   # first launch: open to it here (portcullisd making a served socket's
   # directory the app's own is a later step).
   chmod 1777 /atrium/sockets/navigator /atrium/sockets/navigator-page"
# No crossing switch left on by an earlier run: off is where it starts.
g "sed -i '' '/^\[\[crossings\]\]/,/^kinds/d' /var/db/atrium/navtest/policy.toml 2>/dev/null; su -m navtest -c '/usr/local/bin/portcullis daemon reload' >/dev/null 2>&1; true"
# Tabula's uid, before frescod starts: frescod lets _tabula spend copy
# and paste presses (its consumers are read at start).
g "id _tabula >/dev/null 2>&1 || pw useradd _tabula -u 65039 -d /nonexistent -s /usr/sbin/nologin -c 'Tabula, the clipboard'"
# FRESCOD_EXTRA: more of frescod's settings for a variant run (e.g.
# FRESCOD_SPLIT_PIXELS=0, frames to frescod's compositor).
g "cd $S && env FRESCOD_SPLIT=1 FRESCOD_RENDERER=compute ${FRESCOD_EXTRA:-} \
    FRESCOD_APP_REGISTRY=$S/none FRESCOD_HEADLESS_PNG=$S/screen FRESCOD_SOCK=$FS FRESCOD_WM_SOCK=$S/wm.sock \
    FRESCOD_INPUT_SOCK=$S/inject.sock FRESCOD_INJECT_ACTIVATION=1 FRESCOD_TOKEN_LIFE_MS=15000 FRESCOD_CHROME_SOCK=$CS FRESCOD_SLOT_UIDS=65022 FRESCOD_ACTIVATION_SOCK=$AS \
    daemon -f -o $S/frescod.log -u _frescod $D/frescod </dev/null"
i=0; while [ $i -lt 60 ] && ! g "test -S $FS && test -S $AS"; do sleep 2; i=$((i+1)); done
# Tabula, the clipboard (tabula.md), for Copy address: entries in the
# persona of the app they were copied for (personas.md §6).
TS=/atrium/sockets/clipboard/clipboard.sock
# As _tabula, the uid frescod lets spend copy and paste presses.
g "pkill -x tabulad; mkdir -p /atrium/sockets/clipboard; chown _tabula /atrium/sockets/clipboard; rm -f $TS
   cd $S && env TABULA_SOCKET=$TS TABULA_FRESCOD_ACTIVATION=$AS daemon -f -o $S/tabulad.log -u _tabula $D/tabulad </dev/null"
i=0; while [ $i -lt 20 ] && ! g "test -S $TS"; do sleep 1; i=$((i+1)); done
g "test -S $TS" && ok "tabulad is up" || bad "tabulad: $(g "tail -3 $S/tabulad.log")"
# Monstrator, the link opener (opening-links.md §6), as the system service
# it is: portcullisd's bootstrap starts it from its services.d manifest, the
# only one in this run's services directory.
MS=/atrium/sockets/monstrator/monstrator.sock
g "pkill -f atrium-portcullisd-bootstrap; sleep 2; install -m 755 $D/atrium-portcullisd-bootstrap /usr/local/bin/atrium-portcullisd-bootstrap
   rm -rf $S/svc && mkdir -p $S/svc && cp /etc/atrium/services.d/38-atrium-monstratord.toml $S/svc/ && rm -f $MS /var/log/atrium/atrium-monstratord.log
   daemon -f -o $S/bootstrap.log /usr/local/bin/atrium-portcullisd-bootstrap --services-dir $S/svc </dev/null"
i=0; while [ $i -lt 30 ] && ! g "test -S $MS"; do sleep 2; i=$((i+1)); done
MON=$(g "ps -o jid= -o uid= -p \$(pgrep -f atrium-monstratord | head -1)" | tr -d '\r' | awk '{print $1, $2}')
MJID=${MON%% *}; MUID=${MON#* }
[ -n "$MJID" ] && [ "$MJID" != 0 ] && [ "$MUID" = 65038 ] && ok "monstratord runs in a jail (jid $MJID) as _monstrator (65038)" || bad "monstratord: '$MON' $(g "tail -3 $S/bootstrap.log")"
MM=$(g "mount -p | awk '{print \$2}' | grep '/jails/monstratord/atrium/sockets' | sed 's#.*/atrium/sockets/#sockets/#' | sort | tr '\n' ' '" | tr -d '\r')
[ "$MM" = "sockets/clipboard sockets/fresco sockets/fresco-activation sockets/monstrator sockets/opifex-sheet sockets/portcullis " ] && ok "its jail reaches its own socket, portcullisd's, frescod's two, Tabula's and the install sheet's, no other" || bad "monstratord's socket mounts: '$MM'"
# A services.d jail without network: no addresses at all (ip4 and ip6
# disabled), or a stack of its own.
MN=$(g "jls -n -j ${MJID:-0} ip4 ip6 vnet 2>&1" | tr -d '\r')
case "$MN" in *vnet=new*|*ip4=disable*ip6=disable*) ok "no network in its jail ($MN)" ;; *) bad "monstratord's jail network: '$MN'" ;; esac
r=$(g "MONSTRATOR_SOCKET=$MS $D/monctl 'javascript:alert(1)'")
case "$r" in *"never opened in an app"*) ok "a javascript: link is refused before anything is asked" ;; *) bad "javascript: $r" ;; esac
r=$(g "MONSTRATOR_SOCKET=$MS $D/monctl 'mailto:a@b.example'")
case "$r" in *"not a launched app"*) ok "portcullisd takes Monstrator's ask, and refuses an asker that is no app" ;; *) bad "root's mailto: $r" ;; esac
g "grep -q 'renderers are org.atrium.fresco.renderer jails' $S/frescod.log" && ok "frescod (as _frescod) starts renderers as jails" || bad "frescod: $(g "grep -i renderer $S/frescod.log | head -3 | tr '\n' ';'")"
g "cd $S && env FRESCO_SOCKET=$FS FRESCO_WM_SOCKET=$S/wm.sock FORUM_CTL_SOCKET=$S/ctl.sock FORUM_STATE=$S/forum-state daemon -f -o $S/wm.log $D/forum-wm </dev/null"
# limend as _limen: the Navigator is navigatord, launched by navtest, so
# portcullisd's launch registry names its per-app uid (navtest,
# org.atrium.navigator); navigatord opens both the UI's frescod and limend
# connections, so the UI's windows and its limend parent are that uid's.
g "cd $S && env LIMEN_SOCKET=$LS LIMEN_DEFAULTS=doc-viewer=$PAGE_ID \
    LIMEN_FRESCOD_ACTIVATION=$AS daemon -f -o $S/limend.log -u _limen $D/limend </dev/null"
# navigatord as the Navigator app (navigator-ui.md §2.3a): navtest launches
# it, portcullisd runs it as the Navigator's per-app uid in its jail, with
# its settings from the bundle. Its converter and fetcher jails run as that
# uid too (a worker runs as whoever asks, and never as root).
g "cd $S && daemon -f -o $S/navigatord.log -u navtest /usr/local/bin/portcullis launch --no-prompt org.atrium.navigator </dev/null"
i=0; while [ $i -lt 30 ] && ! g "test -S $LS && test -S $NS"; do sleep 2; i=$((i+1)); done
g "test -S $LS && test -S $NS" || { g "tail -5 $S/limend.log $S/navigatord.log /var/log/atrium/portcullisd-navigator.log"; die "limend or navigatord did not start"; }
NAV=$(g "ps -o jid= -o uid= -p \$(pgrep -x navigatord | head -1)" | tr -d '\r' | awk '{print $1, $2}')
NJID=${NAV%% *}; NUID=${NAV#* }
NAVTEST=$(g "id -u navtest" | tr -d '\r')
[ -n "$NJID" ] && [ "$NJID" != 0 ] && ok "navigatord runs in a jail (jid $NJID)" || bad "navigatord is not in a jail: '$NAV'"
[ -n "$NUID" ] && [ "$NUID" -ge 50000 ] && [ "$NUID" != "$NAVTEST" ] && ok "as the Navigator's own uid ($NUID), not navtest's ($NAVTEST)" || bad "navigatord's uid: '$NUID'"
g "grep -q \"^$NUID navtest org.atrium.navigator\" /var/run/atrium/app-registry" && ok "the launch registry names it (navtest, org.atrium.navigator)" || bad "registry: $(g "grep -a navigator /var/run/atrium/app-registry")"
NM=$(g "mount -p | awk '{print \$2}' | grep -E \"/jails/[^/]*navigator[^/.]*/\" | grep -v -e '/dev\$' -e '/tmp\$' | sed 's#.*/atrium/sockets/#sockets/#' | sort | tr '\n' ' '" | tr -d '\r')
echo "  navigator jail mounts: $NM"
for d in navigator navigator-page fresco fresco-chrome fresco-activation limen portcullis arca arca-courier sigillum monstrator opifex clipboard audio opens; do
    echo "$NM" | grep -q "sockets/$d " || bad "no $d socket directory in the Navigator's jail"
done
extra=
for m in $NM; do
    case "$m" in
        sockets/arca|sockets/arca-courier|sockets/audio|sockets/clipboard|sockets/fresco|sockets/fresco-activation|sockets/fresco-chrome|sockets/limen|sockets/monstrator|sockets/navigator|sockets/navigator-page|sockets/opens|sockets/opifex|sockets/portcullis|sockets/sigillum) ;;
        sockets/*) extra="$extra $m" ;;
    esac
done
[ -n "$extra" ] && bad "the Navigator's jail has a socket it was not given:$extra" || ok "the Navigator's jail has its bundle's sockets and no others"
# The jail has no ifconfig; its interfaces, as the host sees its vnet.
VN=$(g "jls -j $NJID vnet 2>&1" | tr -d '\r')
case "$VN" in new|1) ok "no network: a network stack of its own with nothing in it (vnet $VN)" ;; *) bad "the Navigator's jail is on the host's network stack (vnet '$VN')" ;; esac
g "grep -q UNCONFINED $S/navigatord.log" && bad "navigatord says it is unconfined" || ok "navigatord runs confined (no testing switch, no fixtures)"
g "grep -q 'taking links from other apps' $S/navigatord.log" && ok "…and takes web links from other apps on its document channel" || bad "no document channel: $(g "grep -i 'document channel' $S/navigatord.log | tail -2")"
mkdir -p "$OUT"
# The UI is navigatord's worker: what it says goes to navigatord's log.
UL=$S/navigatord.log

shot() { g "cp $S/screen.png $S/shot.png"; get $S/shot.png "$OUT/$1.png" && echo "  frame: $OUT/$1.png"; }
inj() { g "printf '$1\\n' | nc -N -U $S/inject.sock"; }
press() { inj "MOVE $1 $2"; sleep 1; inj "BTN 1 1"; sleep 1; inj "BTN 1 0"; sleep "$GAP"; }
last() { g "grep 'trace' $UL | tail -1"; }
until_trace() { i=0; while [ $i -lt "$WAIT" ]; do last | grep -q "$1" && return 0; sleep 3; i=$((i+3)); done; return 1; }
# The page jails and who runs in them.
jails() { g "jls name | grep -c 'limen-' || true" | tr -d '\r'; }

echo "=== the package catalog"
# A catalog signed with test keys (as vm-opifex-c3-check.sh) with
# org.atrium.l5hello in it, and opifexd on its own socket: the Navigator's
# open-an-app prompt asks it who publishes an app (navigator-ui.md §6.4),
# and the L5 section below installs from it.
L5=$S/l5; L5ID=org.atrium.l5hello; OX=/atrium/sockets/opifex/opifex.sock; ARCHN=$(echo "$TARGET" | cut -d- -f1); [ "$ARCHN" = x86_64 ] && ARCHN=amd64
# A fresh opifex state each run (as vm-opifex-c3-check.sh): the catalog's
# keys are new each time, and the last run installed $L5ID.
g "pkill -x opifex-sheetd; pkill -x opifexd; rm -f $OX; rm -rf $L5 /var/lib/atrium/apps/$L5ID /var/db/atrium/opifex /var/lib/atrium/opifex; mkdir -p $L5; chmod 755 $L5
   install -m 0755 $D/opifexd /usr/local/sbin/opifexd; install -m 0755 $D/opifex-sheetd /usr/local/bin/opifex-sheetd
   mkdir -p /usr/local/libexec; install -m 0755 $D/opifex-check /usr/local/libexec/opifex-check"
g 'sh -s' > "$OUT.l5.log" 2>&1 <<EOS
set -e
cd $L5
for k in root1 root2 catalog platform; do
  openssl ecparam -name prime256v1 -genkey -noout | openssl pkcs8 -topk8 -nocrypt -out \$k.pem
  openssl ec -in \$k.pem -pubout -out \$k.pub 2>/dev/null
done
{
  echo 'schema = "atrium-catalog-root/1"'; echo 'name = "Atrium"'; echo 'version = 1'
  echo 'expires = 4000000000'; echo 'threshold = 2'
  for k in root1 root2; do printf '\n[[key]]\npem = """%s"""\nroles = ["root"]\n' "\$(cat \$k.pub)"; done
  printf '\n[[key]]\npem = """%s"""\nroles = ["catalog"]\n' "\$(cat catalog.pub)"
  printf '\n[[key]]\npem = """%s"""\nroles = ["platform"]\nprefixes = ["org.atrium."]\nkinds = ["app"]\n' "\$(cat platform.pub)"
} > root.toml
mkdir -p cat /etc/atrium/opifex
cp root.toml cat/root.toml; cp root.toml /etc/atrium/opifex/root.toml
opifex catalog root-sign cat --key root1.pem --pub root1.pub >/dev/null
opifex catalog root-sign cat --key root2.pem --pub root2.pub >/dev/null
mkdir -p b/bin; cp /bin/echo b/bin/hello
printf '[app]\nid = "$L5ID"\nname = "L5 hello"\nversion = "1.0"\nentry = "bin/hello"\ndescription = "Says hello"\n' > b/atrium.toml
opifex pack b --sign platform.pem >/dev/null
opifex archive b 1.0.insula >/dev/null
opifex catalog add cat b --arch $ARCHN --archive 1.0.insula --url https://example.org/1.0.insula >/dev/null
opifex catalog head cat --key catalog.pem >/dev/null
mkdir -p /var/db/atrium/opifex/dl; cp 1.0.insula /var/db/atrium/opifex/dl/\$(sha256 -q 1.0.insula).insula
(OPIFEX_SOCKET=$OX /usr/local/sbin/opifexd > $L5/opifexd.log 2>&1 &)
sleep 1
OPIFEX_SOCKET=$OX opifex sync cat >/dev/null
chmod 666 $OX
EOS
[ $? = 0 ] && ok "a catalog with $L5ID, and opifexd" || bad "catalog: $(tail -3 "$OUT.l5.log" | tr '\n' ';')"

echo "=== drive"
# navigatord started the UI as its worker (navigator-ui.md §2.3a J3), with
# its NAVIGATOR_UI_* settings from the bundle's config.
until_trace 'url=https://atlas.example/wiki/Atrium live=shown' && ok "the first page opened over the network" || bad "first page: $(last)"
UI=$(g "ps -o jid= -o uid= -p \$(pgrep -x navigator-ui | head -1)" | tr -d '\r' | awk '{print $1, $2}')
UJID=${UI%% *}; UUID=${UI#* }
[ -n "$UJID" ] && [ "$UJID" != 0 ] && [ "$UJID" != "$NJID" ] && ok "the UI runs in a jail of its own (jid $UJID)" || bad "the UI's jail: '$UI' (navigatord's $NJID)"
# A uid of navtest's Personal Navigator's own, not navigatord's, and named
# in the launch registry as its window (per-instance worker rule).
[ -n "$UUID" ] && [ "$UUID" -ge 50000 ] && [ "$UUID" != "$NUID" ] && g "grep -qx '$UUID navtest org.atrium.navigator.ui' /var/run/atrium/app-registry" \
    && ok "as a uid of its own ($UUID), navtest's Navigator window in the registry" || bad "the UI's uid: '$UUID' $(g "grep -a navigator.ui /var/run/atrium/app-registry" | tr '\n' ';')"
UM=$(g "mount -p | awk '{print \$2}' | grep -E \"/jails/[^/]*navigator[.-]ui[^/]*/\" | grep -c /atrium/sockets || true" | tr -d '\r')
[ "${UM:-1}" = 0 ] && ok "and with no sockets: navigatord passes it what it reaches" || bad "the UI's jail mounts $UM socket directories"
g "grep -q 'kept by navigatord' $UL" && ok "the UI's trails came from navigatord" || bad "trails: $(g "grep -h 'trail store' $UL | tail -2 | tr '\n' ';'")"
sleep "$GAP"
g "grep -q 'laid out \"Atrium (architecture)\"' $UL" && ok "the jailed child redeemed its ticket and laid the page out" \
    || bad "child: $(g "grep -h -e navigator-page -e limend $S/limend.log | tail -4 | tr '\n' ';'")"
PS=$(g "ps -axo user,uid,jid,comm | awk '\$4==\"navigator-page\"'")
echo "$PS" | sed 's/^/    /'
PU=$(g "awk '\$2==\"navtest\" && \$3==\"$PAGE_ID\" && NF==3 {print \$1}' /var/run/atrium/app-registry" | tr -d '\r')
[ -n "$PU" ] && echo "$PS" | awk -v u="$PU" '$2==u && $3!=0 {f=1} END {exit !f}' && ok "navigator-page runs inside a jail as navtest's page uid ($PU)" || bad "navigator-page: '$PU' $PS"
echo "$PS" | awk -v u="$PU" '$2!=u || $3==0 {f=1} END {exit f}' && ok "no navigator-page outside a jail or as another user" || bad "a navigator-page outside: $PS"
JP=$(g "jls name path | awk '\$1 ~ /limen-/ {print \$2; exit}'" | tr -d '\r')
[ -n "$JP" ] || JP=/no-page-jail
M=$(g "mount -p | awk -v r='$JP' 'index(\$2, r)==1 {print \$1\" -> \"substr(\$2, length(r)+1)}'")
echo "$M" | sed 's/^/    /'
echo "$M" | grep -q '/atrium/sockets/navigator-page -> /atrium/sockets/navigator-page' && ok "the page jail mounts navigatord's ticket socket" || bad "no ticket socket in the page jail"
echo "$M" | grep -E -e '/atrium/sockets/(fresco|portcullis|clipboard|broker)' -e "$S" -e '/var/run/atrium' -e 'fonts' >/dev/null \
    && bad "the page jail mounts more than its capability: $(echo "$M" | tr '\n' ';')" || ok "and nothing else of the host's sockets or files"
# A vnet jail of its own with no interface but loopback: no way out.
J=$(g "jls jid name | awk '\$2 ~ /limen-/ {print \$1; exit}'" | tr -d '\r')
NJ=$(g "jls -n -j ${J:-0} vnet; ifconfig -j ${J:-0} -l" | tr '\n' ' ')
echo "    $NJ"
echo "$NJ" | grep -q 'vnet=new' && [ "$(echo "$NJ" | sed 's/vnet=new//' | tr -s ' ' | sed 's/^ //;s/ $//')" = lo0 ] \
    && ok "the page jail has no network (its own stack, lo0 only)" || bad "the page jail's network: $NJ"
L=$(g "grep -h -e '$CONV_ID' -e '$FETCH_ID' -e 'navigator.page' /var/log/atrium/portcullisd-navigator.log | tail -6")
echo "$L" | sed 's/^/    /'
g "grep -q '$CONV_ID' /var/log/atrium/portcullisd-navigator.log" && ok "the conversion ran in a converter jail" || bad "no converter jail was started"
g "grep -q '$FETCH_ID' /var/log/atrium/portcullisd-navigator.log" && ok "the fetches went through a fetcher jail" || bad "no fetcher jail was started"
g "grep -q '$PAGE_ID for navtest.s org.atrium.navigator runs as atrium-app-$PU' /var/log/atrium/portcullisd-navigator.log" && ok "portcullisd applied the worker rule, for the Navigator instance the page serves" || bad "no worker rule line: $(g "grep -h '$PAGE_ID' /var/log/atrium/portcullisd-navigator.log | tail -2" | tr '\n' ';')"
# Images: the converter's verified bytes, kept by navigatord with the page,
# handed over with the ticket, decoded in the page's jail.
g "grep -q 'navigator-page: 1 images with the page' $S/limend.log" && ok "the page's image came with its ticket" || bad "no image with the page: $(g "grep -h -i image $S/limend.log $S/navigatord.log | tail -3 | tr '\n' ';'")"
g "grep -q 'an image not shown' $S/limend.log" && bad "an image was refused: $(g "grep 'an image not shown' $S/limend.log | head -2 | tr '\n' ';'")" || ok "and nothing refused decoding it"
RP=$(g "ps -axo user,uid,jid,comm | awk '\$4==\"fresco-renderer\"'")
echo "$RP" | sed 's/^/    /'
[ "$(echo "$RP" | awk '$2==65011 && $3!=0' | wc -l)" -ge 2 ] && ok "the UI's and the page's windows are drawn by renderers in jails, as _fresco-render" || bad "renderers: $RP"
echo "$RP" | awk '$2!=65011 || $3==0 {f=1} END {exit f}' && ok "no renderer outside a jail" || bad "a renderer outside a jail: $RP"
shot confined-1-atrium

P=$(last | sed -n 's/.* page=\([0-9.]*\),\([0-9.]*\).*/\1 \2/p'); PX=${P% *}; PY=${P#* }; PX=${PX%.*}; PY=${PY%.*}
TOP=62
press $((PX + 50)) $((TOP + PY + 64 + 20))
until_trace 'url=https://atlas.example/wiki/Impluvium live=shown' && ok "a link in the jailed page went through navigatord and followed" || bad "link: $(last)"
sleep "$GAP"
g "grep -q 'laid out \"Impluvium' $UL" && ok "the next page drew in a new jail" || bad "Impluvium: $(g "grep -h navigator-page $S/limend.log | tail -3 | tr '\n' ';'")"
shot confined-2-impluvium
# Back to Atrium, then its in-page link (the fourth nav line, #plan):
# navigatord says it is in the page, the UI asks the page to scroll to it.
press 270 $((TOP + 20))     # the toolbar's Back
until_trace 'url=https://atlas.example/wiki/Atrium live=shown' && ok "Back went to the parent page" || bad "back: $(last)"
# A hand-off (opening-links.md §7, L4): the mailto: link asks in the prompt
# row; Open sends it with the press to Monstrator, portcullisd spends the
# press (purpose LINK, the row's guard seen clear). Two apps take mailto:
# and neither is the default, so Monstrator asks in its own sheet (L3):
# keys only (the sheet has them as the new dialog), Always use ticked, the
# first app picked with Enter, which frescod counts (PROMPT, its own
# window, the rows its guard). portcullisd starts that app with the link
# on its document channel and makes it the default; the next mailto: link
# goes straight to it.
ML=/var/log/atrium/atrium-monstratord.log
PL=/var/log/atrium/portcullisd-navigator.log
key() { inj "KEY $1 1 0"; sleep 1; inj "KEY $1 0 0"; sleep 3; }
links() { g "grep -c 'open-probe: link url=mailto:curator@atlas.example\$' $PL" | tr -d '\r '; }
press $((PX + 50)) $((TOP + PY + 64 + 20 + 5 * 40))    # mailto:
until_trace 'prompt=handoff' && ok "a mailto: link asked before going anywhere" || bad "mailto: $(last)"
W=$(last | sed -n 's/.* w=\([0-9]*\).*/\1/p')
press $((W - 40)) $((TOP + 41 + 22))                   # Open
i=0; while [ $i -lt 60 ] && ! g "grep -q 'asking which of 2 apps' $ML"; do sleep 3; i=$((i+3)); done
g "grep -q 'asking which of 2 apps opens a mailto link' $ML" && ok "two apps take mailto: and none is the default: Monstrator asks in its sheet" || bad "no sheet: $(g "tail -3 $ML")"
sleep 3
shot confined-4-sheet
key 0x51; key 0x51; key 0x51; key 0x51   # Down x4: Always use (past "In: Personal"
                                # and Copy address: navtest has a Work persona)
key 0x2c                  # Space: ticked
key 0x52; key 0x52; key 0x52; key 0x52   # Up x4: Test mail
key 0x28                  # Enter
i=0; while [ $i -lt 90 ] && [ "$(links)" != 1 ]; do sleep 3; i=$((i+3)); done
[ "$(links)" = 1 ] && ok "…the pick counted: the mail app got the link, through Monstrator and portcullisd" \
    || bad "hand-off: $(g "grep -h 'not handed on' $UL | tail -1; tail -3 $ML; grep -h -e link -e LINK $PL | tail -3" | tr '\n' ';')"
g "grep -q 'a mailto link from org.atrium.navigator opened in org.test.mail for navtest' $PL" && ok "…from the Navigator, for navtest, to org.test.mail" || bad "portcullisd: $(g "grep -h link $PL | tail -3" | tr '\n' ';')"
g "grep -q 'handed mailto:curator@atlas.example on' $UL" && ok "…and the Navigator was told it was opened" || bad "UI: $(g "grep -h 'handed on' $UL | tail -2")"
g "grep -qx 'mailto = \"org.test.mail\"' /var/db/atrium/navtest/links.toml" && ok "Always use: org.test.mail is navtest's mailto: default" || bad "links.toml: $(g "cat /var/db/atrium/navtest/links.toml 2>&1")"
until_trace 'prompt=- ' || bad "the row stayed: $(last)"
press $((PX + 50)) $((TOP + PY + 64 + 20 + 5 * 40))    # mailto: again
until_trace 'prompt=handoff' || bad "mailto again: $(last)"
press $((W - 40)) $((TOP + 41 + 22))                   # Open
i=0; while [ $i -lt 90 ] && [ "$(links)" != 2 ]; do sleep 3; i=$((i+3)); done
[ "$(links)" = 2 ] && ok "the next mailto: link went straight to the default, no sheet" || bad "second hand-off: $(links) links; $(g "tail -3 $ML" | tr '\n' ';')"
g "grep -c 'asking which' $ML" | grep -qx 1 && ok "…asked once" || bad "sheets: $(g "grep -c 'asking which' $ML")"
g "grep -h -e monstratord $S/bootstrap.log $ML 2>/dev/null | grep -q curator" && bad "monstratord logged the link itself" || ok "nothing logged the address but the app"
# A download (navigator-ui.md §6.4, personas.md §4.1): the survey PDF asks
# in the prompt row. Save: navigatord spends the press and hands the file
# to portcullisd, which writes it into navtest's Downloads (Personal's),
# the person's with the files group, 0660, with its origin. Then Open (the
# middle answer): portcullisd opens it read-only in the PDF app.
NH=$(g "pw usershow navtest | cut -d: -f9" | tr -d '\r')
g "rm -f $NH/Downloads/survey*.pdf"
press $((PX + 50)) $((TOP + PY + 64 + 20 + 4 * 40))    # The survey (PDF)
until_trace 'prompt=download' && ok "a link to a PDF asked in the prompt row" || bad "download: $(last)"
shot confined-4b-download
press $((W - 40)) $((TOP + 41 + 22))                   # Save
i=0; while [ $i -lt 30 ] && ! g "test -f $NH/Downloads/survey.pdf"; do sleep 2; i=$((i+2)); done
g "grep -q 'portcullisd: a download from org.atrium.navigator saved for navtest in Downloads as “survey.pdf”' $PL" && ok "Save: portcullisd wrote it into navtest's Downloads" || bad "save: $(g "grep -h -e download -e saved $PL $UL | tail -3" | tr '\n' ';')"
[ "$(g "stat -f '%Su %Sg %Lp' $NH/Downloads/survey.pdf" | tr -d '\r')" = "navtest files-navtest 660" ] && ok "…navtest's, the files group, 0660" || bad "mode: $(g "stat -f '%Su %Sg %Lp' $NH/Downloads/survey.pdf")"
g "getextattr -q user atrium.origin $NH/Downloads/survey.pdf" | grep -q 'https://atlas.example/files/survey.pdf' && ok "…with where it came from" || bad "origin: $(g "getextattr user atrium.origin $NH/Downloads/survey.pdf 2>&1")"
until_trace 'prompt=- ' || bad "the row stayed: $(last)"
press $((PX + 50)) $((TOP + PY + 64 + 20 + 4 * 40))    # The survey again
until_trace 'prompt=download' || bad "download again: $(last)"
press $((W - 106)) $((TOP + 41 + 22))                  # Open (Save is 16 px in, then 8 px)
i=0; while [ $i -lt 90 ] && ! g "grep -q 'open-probe: got name=survey.pdf' $PL"; do sleep 3; i=$((i+3)); done
g "grep -q 'portcullisd: a download “survey.pdf” (application/pdf) from org.atrium.navigator opened in org.test.pdfview for navtest' $PL" && ok "Open: portcullisd opened it in the PDF app" || bad "open: $(g "grep -h -e 'download' -e REFUSED $PL | tail -3; grep -h 'not opened' $UL | tail -1" | tr '\n' ';')"
g "grep -q 'open-probe: got name=survey.pdf type=application/pdf write=0 head=%PDF' $PL" && ok "…which read it, read-only" || bad "app: $(g "grep -h 'open-probe: got' $PL | tail -1")"
g "grep -q 'navigator-ui: download opened in Test PDF' $UL" && ok "…and the window says so" || bad "UI: $(g "grep -h 'navigator-ui: download' $UL | tail -1")"
g "ls $NH/Downloads/ | grep -c survey" | grep -qx 1 && ok "Open wrote nothing" || bad "Downloads: $(g "ls $NH/Downloads/")"
until_trace 'prompt=- ' || bad "the row stayed after Open: $(last)"
# An atrium-app: link (navigator-ui.md §6.4): the prompt names the app,
# its publisher and what it asks for, from opifexd's Describe through the
# Navigator jail's opifex socket. Dismiss it here; L5 checks installation below.
press $((PX + 50)) $((TOP + PY + 64 + 20 + 6 * 40))    # atrium-app:
until_trace 'prompt=app' && ok "an atrium-app: link asked before going anywhere" || bad "app link: $(last)"
g "grep -q 'asking: This link opens the app L5 hello by Atrium; it asks for nothing; not installed, Open asks to install it' $UL" \
    && ok "…naming it L5 hello by Atrium, what it asks for, and that it isn't installed" || bad "app prompt: $(g "grep -h 'asking:' $UL | tail -1")"
sleep 3
shot confined-3-app
sleep 15
shot confined-3-app-later   # the same row, a while on (a label drawn late?)
inj "MOVE $((W - 40)) $((TOP + 41 + 22))"; sleep 3   # over Open
shot confined-3-app-hover
inj "MOVE 700 400"
press $((W - 106)) $((TOP + 41 + 22))                  # Not now
until_trace 'prompt=- ' && g "grep -Fq 'prompt answered: Not now (OpenApp' $UL" \
    && ok "Not now dismissed the app prompt" || bad "app dismissal: $(last); $(g "grep -F 'prompt answered:' $UL | tail -1")"
press 270 $((TOP + 20)) >/dev/null 2>&1; press 270 $((TOP + 20)) >/dev/null 2>&1; true
until_trace 'url=https://atlas.example/wiki/Atrium live=shown' || bad "back on Atrium: $(last)"
press $((PX + 50)) $((TOP + PY + 64 + 20 + 120))
g "grep -q 'in-page link #plan' $UL" && ok "the in-page link stayed in the page" || bad "in-page: $(last)"
g "grep -q 'scrolled to #plan at y=' $S/limend.log" && ok "the page scrolled to #plan" || bad "no scroll: $(g "grep -h -e '#plan' -e anchor $S/limend.log | tail -2 | tr '\n' ';'")"
shot confined-3-plan
# Back on Atrium with a budget of one, Impluvium was parked: its jail
# ended, and one page jail is left (one per live page).
N=$(jails)
[ "${N:-0}" = 1 ] && ok "the parked page's jail ended: one live page, one page jail" || bad "$N page jails for one live page"

sleep 3
# From the host, through the jail's root (the jail has no test(1)).
g "test -s \$(jls -j $NJID path)/var/db/navigatord/trails.json" && ok "navigatord keeps the trails in its jail" || bad "no trails.json in the Navigator's jail"

echo "=== a web link from another app (opening-links.md §5)"
# link-probe, an app of navtest's with a window and open-uri: Enter in its
# window sends the fixture's Impluvium page to Monstrator with that press;
# https is the Navigator's (the system's default), so portcullisd hands it
# to the running Navigator on its document channel, and the UI opens it in
# a trail of its own.
T0=$(last | sed -n 's/.* trails=\([0-9]*\) .*/\1/p')
g "cd $S && daemon -f -o $S/linkprobe.log -u navtest /usr/local/bin/portcullis launch --no-prompt org.test.linkprobe </dev/null"
i=0; while [ $i -lt 60 ] && ! g "grep -q 'link-probe: up' $S/linkprobe.log"; do sleep 3; i=$((i+3)); done
g "grep -q 'link-probe: up' $S/linkprobe.log" && ok "link-probe is up in a jail of its own" || bad "link-probe: $(g "tail -3 $S/linkprobe.log")"
sleep 10
key 0x28
i=0; while [ $i -lt 90 ] && ! g "grep -q -e 'link-probe: opened' -e 'link-probe: not opened' $S/linkprobe.log"; do sleep 3; i=$((i+3)); done
g "grep -q 'link-probe: opened' $S/linkprobe.log" && ok "Monstrator took its link with the press, and portcullisd handed it on" || bad "link-probe: $(g "tail -2 $S/linkprobe.log; tail -2 $ML; grep -h link $PL | tail -2" | tr '\n' ';')"
g "grep -q 'a https link from org.test.linkprobe opened in org.atrium.navigator for navtest' $PL" && ok "…to the Navigator, the default for https" || bad "portcullisd: $(g "grep -h link $PL | tail -3" | tr '\n' ';')"
until_trace "trails=$((${T0:-0} + 1)) .*url=https://atlas.example/wiki/Impluvium live=shown" && ok "the Navigator opened it in a trail of its own" || bad "incoming: $(last); $(g "grep -h 'other app' $UL | tail -2")"
# The Navigator was running: portcullisd asks frescod to bring its window
# forward (once per LINK press it spent), and forum-wm does, over
# link-probe's window.
g "grep -q 'org.atrium.navigator.s window [0-9]* brought forward' $PL" && ok "…and its window came forward" || bad "raise: $(g "grep -h 'brought forward' $PL | tail -2; grep -h 'link was handed' $S/wm.log | tail -1")"
g "grep -q 'a link was handed to surface' $S/wm.log" && ok "…by forum-wm, on frescod's word" || bad "forum-wm: $(g "tail -3 $S/wm.log")"
sleep 3
shot confined-5-incoming
g "pkill -x link-probe; true"

echo "=== a Work Navigator beside the Personal one (personas.md §3)"
# navtest's Work persona: a second Navigator, its own instance (uid, jail,
# overlay), with its own page socket in the shared directory. Its page
# children redeem its tickets there, not the Personal one's.
WL=$S/navigatord-work.log
g "cd $S && daemon -f -o $WL -u navtest /usr/local/bin/portcullis launch --no-prompt --persona work org.atrium.navigator </dev/null"
i=0; while [ $i -lt 90 ] && ! g "grep -q 'url=https://atlas.example/wiki/Atrium live=shown' $WL"; do sleep 3; i=$((i+3)); done
WNAV=$(g "for p in \$(pgrep -x navigatord); do ps -o jid= -o uid= -p \$p; done | awk '\$2 != $NUID {print \$1, \$2; exit}'" | tr -d '\r')
WJID=${WNAV%% *}; WUID=${WNAV#* }
[ -n "$WUID" ] && [ "$WUID" != "$NUID" ] && [ "$WJID" != "$NJID" ] && [ "$WJID" != 0 ] && ok "a second navigatord, in a jail of its own (jid $WJID) as another uid ($WUID)" || bad "Work navigatord: '$WNAV' $(g "tail -3 $WL" | tr '\n' ';')"
g "grep -q \"^$WUID navtest org.atrium.navigator .*persona=work\" /var/run/atrium/app-registry" && ok "the launch registry names it Work's" || bad "registry: $(g "grep -a navigator /var/run/atrium/app-registry" | tr '\n' ';')"
g "grep -q 'navigatord: persona work (blue)' $WL" && ok "portcullisd told it its persona, by its uid" || bad "persona: $(g "grep -h persona $WL | tail -2" | tr '\n' ';')"
g "grep -q 'navigatord: persona Personal' $S/navigatord.log" && ok "…and the first one that it is Personal" || bad "Personal: $(g "grep -h persona $S/navigatord.log | tail -2" | tr '\n' ';')"
g "grep -q 'window persona Work' $WL" && ok "its rail names the window's persona Work" || bad "UI persona: $(g "grep -h 'persona' $WL | tail -2" | tr '\n' ';')"
g "test -S /atrium/sockets/navigator-page/$NUID.sock && test -S /atrium/sockets/navigator-page/$WUID.sock" && ok "two page sockets, one per instance ($NUID, $WUID)" || bad "page sockets: $(g "ls /atrium/sockets/navigator-page/")"
g "test -S /atrium/sockets/navigator/$NUID.sock && test -S /atrium/sockets/navigator/$WUID.sock" && ok "two control sockets" || bad "control sockets: $(g "ls -l /atrium/sockets/navigator/")"
CM=$(g "stat -f '%Lp %u' /atrium/sockets/navigator/$WUID.sock" | tr -d '\r')
[ "$CM" = "600 $WUID" ] && ok "Work's control socket is Work's uid's alone" || bad "control socket mode: '$CM'"
sleep "$GAP"
NL=$(g "grep -c 'laid out \"Atrium (architecture)\"' $WL" | tr -d '\r ')
[ "${NL:-0}" -ge 1 ] && ok "Work's page child redeemed its ticket at Work's socket and laid the page out" || bad "Work's page: $NL layouts; $(g "grep -h -e redeem -e 'unknown ticket' $S/limend.log $WL $S/navigatord.log | tail -3" | tr '\n' ';')"
g "grep -q 'unknown ticket' $S/navigatord.log $WL" && bad "a ticket went to the other instance" || ok "no ticket went to the other instance"
# Work's window and pages run as Work's own uids (per-instance worker rules).
WUU=$(g "awk '\$2==\"navtest\" && \$3==\"org.atrium.navigator.ui\" && \$4==\"persona=work\" {print \$1}' /var/run/atrium/app-registry" | tr -d '\r')
WPU=$(g "awk '\$2==\"navtest\" && \$3==\"$PAGE_ID\" && \$4==\"persona=work\" {print \$1}' /var/run/atrium/app-registry" | tr -d '\r')
[ -n "$WUU" ] && [ "$WUU" != "$UUID" ] && g "pgrep -u $WUU -x navigator-ui >/dev/null" && ok "Work's window runs as Work's own uid ($WUU, Personal's $UUID)" || bad "Work's UI uid: '$WUU' (Personal '$UUID')"
[ -n "$WPU" ] && [ "$WPU" != "$PU" ] && g "grep -q '$PAGE_ID for navtest.s org.atrium.navigator (work) runs as atrium-app-$WPU' /var/log/atrium/portcullisd-navigator.log" && ok "Work's pages run as Work's own uid ($WPU, Personal's $PU)" || bad "Work's page uid: '$WPU' (Personal '$PU') $(g "grep -h '$PAGE_ID for' /var/log/atrium/portcullisd-navigator.log | tail -2" | tr '\n' ';')"
WC=$(g "grep -A5 'conn from uid=$WUID ' /var/log/atrium/portcullisd-navigator.log | grep -c -e '$FETCH_ID authorized' -e '$CONV_ID authorized'" | tr -d '\r ')
[ "${WC:-0}" -ge 2 ] && ok "Work's fetcher and converter jails ran as Work's uid" || bad "Work's workers: $(g "grep -h -e '$FETCH_ID' -e '$CONV_ID' /var/log/atrium/portcullisd-navigator.log | tail -3" | tr '\n' ';')"
g "test -s \$(jls -j $WJID path)/var/db/navigatord/trails.json" && ok "Work keeps its own trails, in its own jail" || bad "no trails.json in Work's jail"
g "grep -q 'taking links from other apps' $WL" && ok "Work's Navigator has a document channel of its own" || bad "Work's channel: $(g "grep -h -i 'document channel' $WL | tail -2" | tr '\n' ';')"
# A link from a Work app opens in the Work Navigator, never the Personal
# one (personas.md §3): link-probe, launched as Work's.
WLAST() { g "grep 'trace' $WL | tail -1"; }
WT0=$(WLAST | sed -n 's/.* trails=\([0-9]*\) .*/\1/p')
PT0=$(last | sed -n 's/.* trails=\([0-9]*\) .*/\1/p')
g "cd $S && daemon -f -o $S/linkprobe-work.log -u navtest /usr/local/bin/portcullis launch --no-prompt --persona work org.test.linkprobe </dev/null"
i=0; while [ $i -lt 60 ] && ! g "grep -q 'link-probe: up' $S/linkprobe-work.log"; do sleep 3; i=$((i+3)); done
g "grep -q 'link-probe: up' $S/linkprobe-work.log" && ok "Work's link-probe is up" || bad "Work link-probe: $(g "tail -3 $S/linkprobe-work.log")"
sleep 10
key 0x28
i=0; while [ $i -lt 90 ] && ! g "grep -q -e 'link-probe: opened' -e 'link-probe: not opened' $S/linkprobe-work.log"; do sleep 3; i=$((i+3)); done
g "grep -q 'link-probe: opened' $S/linkprobe-work.log" && ok "Monstrator took Work's link" || bad "Work link: $(g "tail -2 $S/linkprobe-work.log; grep -h link $PL | tail -2" | tr '\n' ';')"
g "grep -q 'a https link from org.test.linkprobe opened in org.atrium.navigator@work for navtest' $PL" && ok "…and portcullisd handed it to Work's Navigator" || bad "Work delivery: $(g "grep -h 'link from org.test.linkprobe' $PL | tail -2" | tr '\n' ';')"
i=0; while [ $i -lt 60 ] && ! WLAST | grep -q "trails=$((${WT0:-0} + 1)) .*url=https://atlas.example/wiki/Impluvium live=shown"; do sleep 3; i=$((i+3)); done
WLAST | grep -q "trails=$((${WT0:-0} + 1)) .*url=https://atlas.example/wiki/Impluvium live=shown" && ok "the Work window opened it in a trail of its own" || bad "Work incoming: $(WLAST)"
last | grep -q "trails=${PT0:-x} " && ok "the Personal window got nothing" || bad "Personal: $(last)"
[ "$(g "grep -c 'org.atrium.navigator.s window [0-9]* brought forward' $PL" | tr -d '\r ')" -ge 2 ] && ok "Work's window came forward" || bad "Work raise: $(g "grep -h -e 'brought forward' $PL | tail -2" | tr '\n' ';')"
g "pkill -x link-probe; true"
shot confined-6-work
# Open with… in the Work window (personas.md §6): Monstrator's sheet offers
# the Personal Navigator, but navtest's switch for links from Work to
# Personal is off, so it says so and nothing crosses.
sheets() { g "grep -c 'asking which' $ML" | tr -d '\r '; }
# Open with… is in the More menu (navigator-ui.md §15.1): press More, then
# the row the window's trace names. $1 reads that window's last trace.
openwith() {
    press $((W - 26)) $((TOP + 20))
    R=$($1 | sed -n 's/.* more=[^ ]*OpenWith:\([0-9]*\),\([0-9]*\).*/\1 \2/p')
    if [ -n "$R" ]; then press ${R% *} $((TOP + ${R#* })); else bad "no More menu: $($1)"; fi
}
S0=$(sheets)
openwith WLAST                                         # More, then Open with…
i=0; while [ $i -lt 60 ] && [ "$(sheets)" = "$S0" ]; do sleep 3; i=$((i+3)); done
g "tail -1 $ML | grep -q 'opens a https link, in which of 2 personas'" && ok "Open with… in Work: Monstrator asks, with the personas" || bad "Open with: $(g "tail -2 $ML; grep -h 'open with' $WL | tail -1" | tr '\n' ';')"
sleep 3
key 0x51; key 0x28        # Down to "In: Work", Enter: In: Personal (off)
shot confined-7-crossing-off
key 0x52; key 0x28        # Up to Navigator, Enter: refused in the sheet
key 0x51; key 0x51; key 0x28   # Down x2 to Copy address, Enter
i=0; while [ $i -lt 30 ] && ! g "grep -q 'not handed on' $WL"; do sleep 3; i=$((i+3)); done
g "grep -q 'atlas.example/wiki/Impluvium not handed on: address copied' $WL" && ok "…the switch is off: the sheet said so, nothing crossed, and Copy address copied it instead" || bad "off: $(g "grep -h 'handed' $WL | tail -2; tail -2 $ML" | tr '\n' ';')"
g "grep -q 'tabulad: uid 65038 copied for uid [0-9]*, in work for navtest' $S/tabulad.log" && ok "…in Work, the asker's persona, so it pastes only there" || bad "Copy address: $(g "tail -3 $S/tabulad.log" | tr '\n' ';')"
g "grep -q 'crosses from Work to Personal' $PL" && bad "a link crossed with the switch off" || ok "portcullisd crossed nothing"
# The switch on (Curia will ask for user verification; here, the file),
# then the same: the Work page opens in the Personal Navigator, in a
# trail of its own.
g "printf '\n[[crossings]]\nfrom = \"work\"\nto = \"personal\"\nkinds = [\"links\"]\n' >> /var/db/atrium/navtest/policy.toml
   su -m navtest -c '/usr/local/bin/portcullis daemon reload' >/dev/null"
# With that same switch on, an unavailable source tunnel has no authority
# to release the host. Exercise DeliverLink before the public control below.
P=/var/db/atrium/navtest/policy.toml
g "sed -i '' '/^\[personas\.work\]$/a\\
vpn = \"link-gate-down\"
' $P && grep -Fqx 'vpn = \"link-gate-down\"' $P && su -m navtest -c '/usr/local/bin/portcullis daemon reload' >/dev/null" || bad "install down VPN fixture"
PT0=$(last | sed -n 's/.* trails=\([0-9]*\) .*/\1/p')
S0=$(sheets)
openwith WLAST
i=0; while [ $i -lt 60 ] && [ "$(sheets)" = "$S0" ]; do sleep 3; i=$((i+3)); done
sleep 3
key 0x51; key 0x28
key 0x52; key 0x28
i=0; while [ $i -lt 60 ] && ! g "grep -Fq 'cap.link.vpn:' $PL"; do sleep 3; i=$((i+3)); done
if g "grep -Fq 'cap.link.vpn:' $PL" && ! g "grep -q 'crosses from Work to Personal' $PL" && last | grep -q "trails=${PT0:-x} "; then
    ok "Work VPN unavailable: explicit refusal and no trail in Personal"
else
    bad "VPN refusal or Personal trail count: $(last)"
fi
g "sed -i '' '/^vpn = \"link-gate-down\"$/d' $P && su -m navtest -c '/usr/local/bin/portcullis daemon reload' >/dev/null" || bad "restore Work policy"
PT0=$(last | sed -n 's/.* trails=\([0-9]*\) .*/\1/p')
S0=$(sheets)
openwith WLAST
i=0; while [ $i -lt 60 ] && [ "$(sheets)" = "$S0" ]; do sleep 3; i=$((i+3)); done
sleep 3
key 0x51; key 0x28        # In: Personal
key 0x52; key 0x28        # Navigator
i=0; while [ $i -lt 60 ] && ! g "grep -q 'crosses from Work to Personal' $PL"; do sleep 3; i=$((i+3)); done
g "grep -q 'a https link crosses from Work to Personal for navtest, by the person.s switch' $PL" && ok "with the switch on, the link crossed from Work to Personal, on one press" || bad "on: $(g "tail -2 $ML; grep -h -e cross -e 'link from org.atrium.navigator' $PL | tail -2" | tr '\n' ';')"
g "grep -q 'a https link from org.atrium.navigator opened in org.atrium.navigator for navtest' $PL" && ok "…into the Personal Navigator" || bad "where: $(g "grep -h 'link from org.atrium.navigator' $PL | tail -2" | tr '\n' ';')"
until_trace "trails=$((${PT0:-0} + 1)) .*url=https://atlas.example/wiki/Impluvium live=shown" && ok "…which opened it in a trail of its own" || bad "Personal: $(last)"
shot confined-8-crossed
# Into Work (personas.md §6): with navtest's switch from Personal to Work,
# Open with… in the Personal window sends the page to the Work Navigator,
# which opens it in a new trail where no site knows you.
g "printf '\n[[crossings]]\nfrom = \"personal\"\nto = \"work\"\nkinds = [\"links\"]\n' >> /var/db/atrium/navtest/policy.toml
   su -m navtest -c '/usr/local/bin/portcullis daemon reload' >/dev/null"
S0=$(sheets)
openwith last
i=0; while [ $i -lt 60 ] && [ "$(sheets)" = "$S0" ]; do sleep 3; i=$((i+3)); done
sleep 3
key 0x51; key 0x28        # In: Work
key 0x52; key 0x28        # Navigator
i=0; while [ $i -lt 60 ] && ! g "grep -q 'crosses from Personal to Work' $PL"; do sleep 3; i=$((i+3)); done
g "grep -q 'a https link crosses from Personal to Work for navtest' $PL" && ok "with that switch on, the link crossed from Personal into Work" || bad "into Work: $(g "tail -2 $ML; grep -h cross $PL | tail -2" | tr '\n' ';')"
i=0; while [ $i -lt 60 ] && ! g "grep -q 'a link sent from personal' $WL"; do sleep 3; i=$((i+3)); done
g "grep -q 'navigator-ui: a link sent from personal: a new trail, anonymous' $WL" && ok "…and the Work window opened it in a new trail, anonymous" || bad "Work anonymous: $(g "grep -h -e 'sent from' -e 'link from' $WL | tail -2" | tr '\n' ';')"
sleep 5
shot confined-9-into-work
# The New window menu (navigator-ui.md §2.4): the Work window, in front
# after that link, opens the rail's persona chip and asks for a Personal
# window; portcullisd brings the running Personal Navigator forward.
# Nothing crosses, so no switch is asked.
g "grep -q 'navigatord: other personas personal' $WL" && ok "Work's Navigator knows the person's other persona" || bad "others: $(g "grep -h 'other personas' $WL $S/navigatord.log" | tr '\n' ';')"
g "grep -q 'navigatord: other personas work' $S/navigatord.log" && ok "…and Personal's knows Work" || bad "Personal's others: $(g "grep -h 'other personas' $S/navigatord.log" | tr '\n' ';')"
press 73 $((TOP + 20))                       # the rail's persona chip
shot confined-11-new-window-menu
press 100 $((TOP + 152))                     # New Personal window
i=0; while [ $i -lt 30 ] && ! g "grep -q 'a new window for org.atrium.navigator in personal' $PL"; do sleep 2; i=$((i+2)); done
g "grep -q 'a new window for org.atrium.navigator in personal: running, window [0-9]* brought forward (from work, for navtest)' $PL" && ok "New Personal window, from Work: the Personal Navigator came forward" || bad "new window: $(g "grep -h -e 'new window' $PL $WL | tail -3" | tr '\n' ';')"
g "grep -q 'navigator-ui: a window in personal' $WL" && ok "…and the Work window heard so" || bad "Work UI: $(g "grep -h 'window in' $WL | tail -2" | tr '\n' ';')"
g "grep -q 'new window REFUSED' $PL" && bad "a refusal: $(g "grep -h 'new window REFUSED' $PL | tail -1")" || ok "nothing refused"
R=$(g "printf '{\"op\":\"hello\",\"version\":1}\n{\"op\":\"new_window_in\",\"persona\":\"work\",\"activation\":[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16]}\n' | nc -N -U /atrium/sockets/portcullis/portcullis.sock")
case "$R" in *"not a launched app"*) ok "root asking for a window: refused" ;; *) bad "root new window: $R" ;; esac
sleep 3
shot confined-12-personal-forward

echo "=== printing (navigator-ui.md §7 Printing)"
# The print sheet as _prelum-sheet, Limen's print provider (no prelumd
# here: it offers no printer, and Escape cancels). Ctrl-P in the Personal
# window: the page child lays the page out on A4 in its jail and hands
# back a PDF, which the UI gives the sheet over its window.
g "id _prelum-sheet >/dev/null 2>&1 || pw useradd _prelum-sheet -u 65046 -d /nonexistent -s /usr/sbin/nologin
   pkill -f atrium-prelum-sheet; : > $S/sheet.log; chmod 666 $S/sheet.log
   cd $S && daemon -f -o $S/sheet.log -u _prelum-sheet env HOME=/nonexistent LIMEN_SOCKET=$LS FRESCO_SOCKET=$FS PRELUM_SOCKET=/nonexistent \
   PRELUM_SHEET_ACTIVATION=$AS PRELUM_SHEET_NEARBY=0 $D/atrium-prelum-sheet </dev/null"
i=0; while [ $i -lt 30 ] && ! g "grep -q 'providing print' $S/sheet.log"; do sleep 2; i=$((i+2)); done
g "grep -q 'providing print' $S/sheet.log" && ok "the print sheet provides Limen's print role" || bad "sheet: $(g "tail -3 $S/sheet.log" | tr '\n' ';')"
inj "KEY 0x13 1 1"; sleep 1; inj "KEY 0x13 0 1"   # Ctrl-P
i=0; while [ $i -lt 90 ] && ! g "grep -q -e 'print sheet open' -e 'print: Failed' $UL"; do sleep 3; i=$((i+3)); done
g "grep -q 'navigator-page: printed on 595x842 pt: [1-9][0-9]* pages' $S/limend.log" && ok "the page child laid the page out on A4: $(g "grep -h 'navigator-page: printed' $S/limend.log | tail -1 | sed 's/.*: printed/printed/'")" || bad "page PDF: $(g "grep -h -e 'navigator-page: print' -e 'a page child' $S/limend.log $UL | tail -3" | tr '\n' ';')"
g "grep -q 'navigator-ui: print sheet open ([1-9][0-9]* pages' $UL" && ok "…and the window opened the print sheet with it" || bad "sheet open: $(g "grep -h 'print' $UL | tail -3" | tr '\n' ';')"
g "grep -q 'sheet [0-9]* for org.atrium.navigator' $S/sheet.log" && ok "the sheet is over the Navigator's window" || bad "sheet for: $(g "tail -3 $S/sheet.log" | tr '\n' ';')"
g "grep -q 'limend refused the PDF' $S/sheet.log" && bad "limend refused the page's PDF" || ok "limend took the page's PDF"
sleep 20
shot confined-13-print-sheet
key 0x29                  # Escape: the sheet goes, nothing printed
i=0; while [ $i -lt 30 ] && ! g "grep -q 'navigator-ui: print: ' $UL"; do sleep 2; i=$((i+2)); done
g "grep -q 'navigator-ui: print: Cancelled' $UL" && ok "Escape: the sheet closed, cancelled" || bad "cancel: $(g "grep -h -e 'print' $UL | tail -2; tail -2 $S/sheet.log" | tr '\n' ';')"
shot confined-14-print-cancelled

echo "=== atrium-app: an app that isn't installed (L5)"
# The catalog above, opifexd and the install sheet as _opifexsheet. App probe asks for
# atrium-app://org.atrium.l5hello: Monstrator asks the install sheet for it,
# Install on the sheet installs it, and portcullisd opens it.
g "rm -f /atrium/sockets/opifex-sheet/opifex-sheet.sock
   cd $S && daemon -f -u _opifexsheet -o $L5/sheet.log env OPIFEX_SHEET_SOCKET=/atrium/sockets/opifex-sheet/opifex-sheet.sock OPIFEX_SOCKET=$OX \
   OPIFEX_SHEET_ACTIVATION=$AS FRESCO_SOCKET=$FS /usr/local/bin/opifex-sheetd </dev/null"
i=0; while [ $i -lt 20 ] && ! g "test -S /atrium/sockets/opifex-sheet/opifex-sheet.sock"; do sleep 1; i=$((i+1)); done
g "test -S /atrium/sockets/opifex-sheet/opifex-sheet.sock" && ok "the install sheet is up" || bad "opifex-sheetd: $(g "tail -3 $L5/sheet.log")"
g "cd $S && daemon -f -o $S/appprobe.log -u navtest /usr/local/bin/portcullis launch --no-prompt org.test.appprobe </dev/null"
i=0; while [ $i -lt 60 ] && ! g "grep -q 'link-probe: up' $S/appprobe.log"; do sleep 3; i=$((i+3)); done
sleep 10
# A paste refused across personas (personas.md §6): the clipboard still
# holds the address Copy address copied in Work; App probe is Personal's
# and navtest's switch lets no clipboard entry cross, so nothing pastes
# and frescod's strip notes where it was copied (its words, Tabula's ask).
inj "KEY 0x19 1 1"; sleep 1; inj "KEY 0x19 0 1"; sleep 3   # Ctrl-V
i=0; while [ $i -lt 30 ] && ! g "grep -q 'link-probe: paste' $S/appprobe.log"; do sleep 3; i=$((i+3)); done
g "grep -q 'link-probe: paste refused: Refused { reason: 10' $S/appprobe.log" && ok "a paste in a Personal app of what was copied in Work is refused" || bad "paste: $(g "grep -h paste $S/appprobe.log | tail -1; tail -2 $S/tabulad.log" | tr '\n' ';')"
g "grep -q 'a strip note over window [0-9]* for uid 65039: paste refused: copied in work' $S/frescod.log" && ok "…and the strip says it was copied in work" || bad "strip note: $(g "grep -h -e 'strip note' -e 'did not show' $S/frescod.log $S/tabulad.log | tail -2" | tr '\n' ';')"
shot confined-10-paste-refused
sleep 5
key 0x28                  # Enter in App probe's window: open the link
i=0; while [ $i -lt 60 ] && ! g "grep -q 'asking about' $L5/sheet.log"; do sleep 3; i=$((i+3)); done
g "grep -q 'not installed: to install first' $PL" && ok "portcullisd: $L5ID isn't installed, so it is to be installed first" || bad "grant: $(g "grep -h 'atrium-app' $PL | tail -2; tail -2 $ML" | tr '\n' ';')"
g "grep -q 'asking about $L5ID' $L5/sheet.log" && ok "Monstrator asked the install sheet, which shows" || bad "no install sheet: $(g "tail -3 $L5/sheet.log; tail -2 $ML; tail -2 $S/appprobe.log" | tr '\n' ';')"
sleep 5
shot confined-10-install
key 0x52; key 0x28        # Up to Install, Enter
i=0; while [ $i -lt 90 ] && ! g "grep -q -e 'link-probe: opened' -e 'link-probe: not opened' $S/appprobe.log"; do sleep 3; i=$((i+3)); done
g "grep -q 'link-probe: opened' $S/appprobe.log" && ok "Install on the sheet, then the link opened" || bad "L5: $(g "tail -2 $S/appprobe.log; tail -2 $ML; tail -2 $L5/sheet.log" | tr '\n' ';')"
AP=$(g "awk '\$3 == \"org.test.appprobe\" {print \$1}' /var/run/atrium/app-registry | tail -1" | tr -d '\r')
g "grep -q '$L5ID for uid $AP (asked by uid 65038): Installed' $L5/sheet.log" && ok "…installed for App probe (uid $AP), asked by Monstrator" || bad "sheet: $(g "tail -2 $L5/sheet.log" | tr '\n' ';')"
g "test -x /var/lib/atrium/apps/$L5ID/bin/hello" && ok "$L5ID is installed" || bad "not installed: $(g "tail -3 $L5/opifexd.log" | tr '\n' ';')"
g "grep -q '$L5ID opened from org.test.appprobe for navtest' $PL" && ok "…and portcullisd opened it" || bad "open: $(g "grep -h '$L5ID' $PL | tail -2" | tr '\n' ';')"
g "pkill -x link-probe; pkill -x opifex-sheetd; pkill -x opifexd; OPIFEX_SOCKET=/nonexistent opifex uninstall $L5ID >/dev/null 2>&1; true"

asks() { g "printf '%s\\n%s\\n' '{\"op\":\"hello\",\"version\":1}' '$1' | su -m navtest -c 'nc -U -w 5 $PSOCK'" | tr -d '\r' | tail -1; }
PLAST() { g "grep 'navigator-ui: trace' $PL | tail -1"; }
if [ "$PORTAL_LAN" = 1 ]; then
echo "=== the network's sign-in window on a portal LAN (atrium-net.md §8.1 S3, lan.py)"
# atrium-net on vtnet1 with its probe, the LAN holding the web behind its
# portal (the router's /login: one form, POST /accept lets the machine
# through), atrium-netconf's network-portal socket for portcullisd.
lanctl web-captive >/dev/null
g "set -e
    pkill -f 'dhclient.*vtnet1' 2>/dev/null || true
    for a in \$(ifconfig vtnet1 inet | awk '/inet /{print \$2}'); do ifconfig vtnet1 inet \$a -alias; done
    id _atrium-lease >/dev/null 2>&1 || pw useradd _atrium-lease -u 65034 -d /nonexistent -s /usr/sbin/nologin -c 'atrium-net lease parser'
    id _atrium-probe >/dev/null 2>&1 || pw useradd _atrium-probe -u 65048 -d /nonexistent -s /usr/sbin/nologin -c 'atrium-net connectivity probe'
    id _atrium-netconf >/dev/null 2>&1 || pw useradd _atrium-netconf -u 65036 -d /nonexistent -s /usr/sbin/nologin -c 'atrium-net settings front'
    mkdir -p /var/empty
    # local-unbound-setup refuses until local_unbound is enabled.
    sysrc local_unbound_enable=YES >/dev/null
    if [ ! -f /var/unbound/unbound.conf ] || ! grep -q conf.d /var/unbound/unbound.conf; then local-unbound-setup >/dev/null; fi
    mkdir -p /var/unbound/conf.d
    printf 'server:\n    local-zone: \"test.\" nodefault\n    domain-insecure: \"atrium.test\"\n' > /var/unbound/conf.d/atrium-test.conf
    cp /tmp/atrium-net/unbound-atrium-local.conf /var/unbound/conf.d/atrium-local.conf
    service local_unbound restart >/dev/null 2>&1 || service local_unbound start >/dev/null
    cp /etc/resolv.conf /tmp/atrium-net/resolv.conf.saved
    [ -f /tmp/atrium-net/forward.conf.saved ] || cp /var/unbound/forward.conf /tmp/atrium-net/forward.conf.saved
    printf 'nameserver 127.0.0.1\n' > /etc/resolv.conf
    route -n get default 2>/dev/null | awk '/gateway/{print \$2}' > /tmp/atrium-net/default.saved
    pkill -f 'atrium-net -v' 2>/dev/null || true; sleep 1
    daemon -f -o /tmp/atrium-net/net.log /tmp/atrium-net/atrium-net -v --iface vtnet1 --capsicum --lease /tmp/atrium-net/atrium-lease --probe http://probe.atrium.test/generate_204 --probe-bin /tmp/atrium-net/atrium-probe --no-mdns --sock /tmp/atrium-net/ctl.sock" 2>&1 | tail -5 || true
g "pgrep -f 'atrium-net -v' >/dev/null" || bad "atrium-net did not start"
lanback() {
    g "pkill -x atrium-netconf; pkill -f 'atrium-net -v'; sleep 1
        for a in \$(ifconfig vtnet1 inet | awk '/inet /{print \$2}'); do ifconfig vtnet1 inet \$a -alias; done
        ifconfig vtnet1 inet6 -accept_rtadv
        for a in \$(ifconfig vtnet1 inet6 | awk '/inet6 fd77:/{print \$2}'); do ifconfig vtnet1 inet6 \$a -alias; done
        g=\$(cat /tmp/atrium-net/default.saved 2>/dev/null); [ -n \"\$g\" ] && { while route -q delete default 2>/dev/null; do :; done; route -q add default \$g; }
        [ -f /tmp/atrium-net/resolv.conf.saved ] && cp /tmp/atrium-net/resolv.conf.saved /etc/resolv.conf
        [ -f /tmp/atrium-net/forward.conf.saved ] && cp /tmp/atrium-net/forward.conf.saved /var/unbound/forward.conf
        true"
}
stl() { g "printf 'status\n' | nc -U -w 2 /tmp/atrium-net/ctl.sock" | grep 'name=vtnet1'; }
i=0; while [ $i -lt 90 ] && ! stl | grep -q 'internet=captive'; do sleep 3; i=$((i+3)); done
stl | grep -q 'internet=captive' && ok "atrium-net on vtnet1: the LAN's web is behind a portal" || bad "not captive: $(stl) $(g 'tail -n 5 /tmp/atrium-net/net.log' | tr '\n' ';')"
g "pkill -x atrium-netconf 2>/dev/null || true; sleep 1; rm -rf /tmp/atrium-net/sockets
    daemon -f -o /tmp/atrium-net/netconf.log /tmp/atrium-net/atrium-netconf -v --ctl /tmp/atrium-net/ctl.sock --dir /tmp/atrium-net/sockets --uid 65036 --capsicum"
i=0; while [ $i -lt 20 ] && ! g "test -S /tmp/atrium-net/sockets/network-portal/network-portal.sock"; do sleep 1; i=$((i+1)); done
LSTART='http://10.88.0.1/login?from=atrium'
r=$(asks '{"op":"portal_window"}')
[ "$r" = '{"kind":"ok"}' ] && ok "navtest asks for the sign-in window" || bad "PortalWindow: $r $(g "tail -3 $PL" | tr '\n' ';')"
i=0; while [ $i -lt 90 ] && ! g "grep -q 'navigatord: the sign-in window for .* at $LSTART' $PL"; do sleep 3; i=$((i+3)); done
g "grep -q 'navigatord: the sign-in window for .* at $LSTART' $PL" && ok "the sign-in window opened at the portal's own page: $(g "grep -h 'navigatord: the sign-in window for' $PL | tail -1" | tr -d '\r')" || bad "no sign-in window: $(g "grep -h -e 'sign-in window' -e 'portal' $PL | tail -3" | tr '\n' ';')"
g "grep -q 'portal fetcher .* for org.atrium.navigator (uid [0-9]*) on vtnet1, DNS 10.88.0.53' $PL" && ok "its fetcher is Nuntius on vtnet1 with the LAN's DNS servers" || bad "portal fetcher: $(g "grep -h -i 'portal fetcher' $PL | tail -2" | tr '\n' ';')"
i=0; while [ $i -lt 90 ] && ! PLAST | grep -q "url=$LSTART live=shown"; do sleep 3; i=$((i+3)); done
PLAST | grep -q "url=$LSTART live=shown" && [ "$(lanstat portal_page)" -ge 1 ] && ok "the window shows the router's sign-in page ($(lanstat portal_page) GET /login at lan.py)" \
    || bad "portal page: $(PLAST) portal_page=$(lanstat portal_page) web_syn=$(lanstat web_syn) $(g 'pfctl -s nat 2>&1 | head -5; ifconfig -g atrium_egress 2>&1; route -n get 10.88.0.1 | grep interface' | tr '\n' ';')"
i=0; while [ $i -lt 60 ] && ! PLAST | grep -q 'form=[0-9|]'; do sleep 3; i=$((i+3)); done
F=$(PLAST | sed -n 's/.* form=\([^ ]*\).*/\1/p')
BTN=${F#*|}; BTN=${BTN%%;*}
case "$BTN" in [0-9]*,[0-9]*) ok "its page child read the form: Accept and connect at $BTN" ;; *) BTN=0,0; bad "forms: $F $(g "grep -h 'form' $PL | tail -2" | tr '\n' ';')" ;; esac
shot confined-15-portal-lan
press "${BTN%,*}" $((TOP + ${BTN#*,}))
i=0; while [ $i -lt 60 ] && [ "$(lanstat portal_accept)" -lt 1 ]; do sleep 3; i=$((i+3)); done
[ "$(lanstat portal_accept)" -ge 1 ] && ok "the press sent the form: lan.py's portal let the machine through" || bad "no POST /accept: $(g "grep -h 'form' $PL | tail -2" | tr '\n' ';')"
i=0; while [ $i -lt 60 ] && ! PLAST | grep -q 'url=http://10.88.0.1/accept live=shown'; do sleep 3; i=$((i+3)); done
PLAST | grep -q 'url=http://10.88.0.1/accept live=shown' && ok "the portal's answer shows in the window" || bad "after POST: $(PLAST)"
shot confined-16-portal-lan-online
PU2=$(g "awk '\$2==\"navtest\" && \$3==\"org.atrium.navigator\" && \$4==\"persona=portal\" {print \$1}' /var/run/atrium/app-registry" | tr -d '\r')
i=0; while [ $i -lt 60 ] && ! g "grep -q 'is online; the sign-in window closes' $PL"; do sleep 3; i=$((i+3)); done
g "grep -q 'is online; the sign-in window closes' $PL" && ok "atrium-net's probe saw the web: the sign-in window closed itself" || bad "online: $(stl) $(g "grep -h -e 'online' -e 'sign-in' $PL | tail -3" | tr '\n' ';')"
sleep 10
g "pgrep -u ${PU2:-0} -x navigatord >/dev/null" && bad "the sign-in window's navigatord is still running" || ok "…its navigatord and window are gone"
stl | grep -q 'internet=yes' && ok "atrium-net: online" || bad "atrium-net after sign-in: $(stl)"
get /tmp/atrium-net/net.log "$OUT/atrium-net.log" 2>/dev/null
get /tmp/atrium-net/netconf.log "$OUT/netconf.log" 2>/dev/null
lanback
else
echo "=== the network's sign-in window (atrium-net.md §8.1 S3, P5)"
# atrium-net's network-portal socket is portal_standin's: a Wi-Fi network
# "Hotel Guest" captive at the fixture server's /portal/, online once
# $PSD/online exists. navtest asks portcullisd for the sign-in window, as
# the bar will (S4); portcullisd starts navtest's Navigator in the reserved
# portal persona, which fetches through a Nuntius of the network's own.
PSD=$S/pstand
PSTART=http://$PUB/portal/
g "rm -rf $PSD; mkdir -p $PSD; daemon -f -o $S/pstand.log $D/portal_standin $PSD $PSTART 1.2.3.3 $PSD/online </dev/null"
i=0; while [ $i -lt 20 ] && ! g "test -S $PSD/network-portal/network-portal.sock"; do sleep 1; i=$((i+1)); done
r=$(asks '{"op":"portal_status"}')
case "$r" in *"only the sign-in window"*) ok "the network's state is the sign-in window's alone: navtest is refused" ;; *) bad "PortalStatus as navtest: $r" ;; esac
r=$(asks '{"op":"portal_window"}')
[ "$r" = '{"kind":"ok"}' ] && ok "navtest asks for the sign-in window" || bad "PortalWindow: $r $(g "tail -3 $PL" | tr '\n' ';')"
i=0; while [ $i -lt 90 ] && ! g "grep -q 'the sign-in window for Hotel Guest at $PSTART' $PL"; do sleep 3; i=$((i+3)); done
g "grep -q 'navigatord: the sign-in window for Hotel Guest at $PSTART' $PL" && ok "portcullisd started the Navigator as the sign-in window for Hotel Guest, at the network's page" || bad "no sign-in window: $(g "grep -h -e 'sign-in window' -e 'portal' $PL | tail -3" | tr '\n' ';')"
g "grep -q '^[0-9]* navtest org.atrium.navigator .*persona=portal' /var/run/atrium/app-registry" && ok "in the reserved portal persona: a uid of its own" || bad "registry: $(g "grep -a navigator /var/run/atrium/app-registry" | tr '\n' ';')"
g "grep -q 'portal fetcher .* for org.atrium.navigator (uid [0-9]*) on vtnet0, DNS 1.2.3.3' $PL" && ok "its fetcher is Nuntius with the network's DNS server" || bad "portal fetcher: $(g "grep -h -i 'portal fetcher' $PL | tail -2" | tr '\n' ';')"
g "grep -q 'PORTAL_WATCH on' $S/pstand.log" && ok "…and atrium-net is told to watch for the sign-in" || bad "watch: $(g "tail -3 $S/pstand.log" | tr '\n' ';')"
i=0; while [ $i -lt 90 ] && ! PLAST | grep -q "url=$PSTART live=shown"; do sleep 3; i=$((i+3)); done
PLAST | grep -q "url=$PSTART live=shown" && ok "the window shows the network's page" || bad "portal page: $(PLAST)"
grep -q "GET /portal/ " "$FIX/server.log" && ok "fetched from the network, not through the Navigator's own fetcher" || bad "no GET /portal/ at the fixture server"
i=0; while [ $i -lt 60 ] && ! PLAST | grep -q 'form=[0-9]'; do sleep 3; i=$((i+3)); done
g "grep -q 'navigator-ui: the page has 1 form' $PL" && ok "its page child read the page's form" || bad "forms: $(g "grep -h -e 'form' $PL | tail -3" | tr '\n' ';')"
F=$(PLAST | sed -n 's/.* form=\([^ ]*\).*/\1/p')
[ -n "$F" ] && [ "$F" != - ] || F="0,0;0,0|0,0"
ROOM=${F%%;*}; REST=${F#*;}; TERMS=${REST%%|*}; BTN=${F#*|}; BTN=${BTN%%;*}
echo "  form rows and button: room $ROOM, terms $TERMS, Connect $BTN"
press "${ROOM%,*}" $((TOP + ${ROOM#*,}))
key 0x21; key 0x1e; key 0x1f            # 4 1 2
press "${TERMS%,*}" $((TOP + ${TERMS#*,}))
shot confined-15-portal-form
press "${BTN%,*}" $((TOP + ${BTN#*,}))   # Connect
i=0; while [ $i -lt 60 ] && ! grep -q "POST /portal/login" "$FIX/server.log"; do sleep 3; i=$((i+3)); done
grep -q "POST /portal/login application/x-www-form-urlencoded body=session=a1b2c3&room=412&terms=yes&connect=1" "$FIX/server.log" \
    && ok "Connect sent the form as typed and ticked, with the page's own hidden field and the button's value" || bad "POST: $(grep POST "$FIX/server.log" | tail -2 | tr '\n' ';')"
i=0; while [ $i -lt 60 ] && ! PLAST | grep -q 'url=http://1.2.3.100/portal/online.html live=shown'; do sleep 3; i=$((i+3)); done
PLAST | grep -q 'url=http://1.2.3.100/portal/online.html live=shown' && ok "the network's answer (303 to its online page) shows in the window" || bad "after POST: $(PLAST) $(g "grep -h 'form' $PL | tail -2" | tr '\n' ';')"
shot confined-16-portal-online
PU2=$(g "awk '\$2==\"navtest\" && \$3==\"org.atrium.navigator\" && \$4==\"persona=portal\" {print \$1}' /var/run/atrium/app-registry" | tr -d '\r')
g "touch $PSD/online"
i=0; while [ $i -lt 40 ] && ! g "grep -q 'Hotel Guest is online; the sign-in window closes' $PL"; do sleep 2; i=$((i+2)); done
g "grep -q 'Hotel Guest is online; the sign-in window closes' $PL" && ok "atrium-net said online: the sign-in window closed itself" || bad "online: $(g "grep -h -e 'online' -e 'sign-in' $PL | tail -3" | tr '\n' ';')"
sleep 10
g "pgrep -u ${PU2:-0} -x navigatord >/dev/null" && bad "the sign-in window's navigatord is still running" || ok "…its navigatord and window are gone"
g "grep -q 'PORTAL_WATCH off' $S/pstand.log" && ok "…and the watch ended with its fetcher" || bad "watch off: $(g "tail -2 $S/pstand.log" | tr '\n' ';')"
fi

echo "=== end"
g "pkill -x open-probe; pkill -f atrium-portcullisd-bootstrap; sleep 3; true"
g "jls name | grep -qx atrium-monstratord" && bad "monstratord's jail outlived the bootstrap" || ok "monstratord's jail ended with the bootstrap"
g "pkill -x navigator-ui"
sleep 15
g "pgrep -x navigatord >/dev/null" && bad "navigatord outlived its UI" || ok "the Navigator ended with its UI"
N=$(jails)
[ "${N:-0}" = 0 ] && ok "the page jails ended with the Navigator" || bad "$N page jails left"
LEFT=$(g "jls name | grep -cE 'navigator[-_](converter|fetcher)' || true" | tr -d '\r')
[ "${LEFT:-0}" = 0 ] && ok "no converter or fetcher jail left" || bad "$LEFT converter/fetcher jails left"
for f in ui limend navigatord navigatord-work frescod bootstrap sheet pstand; do get $S/$f.log "$OUT/$f.log" 2>/dev/null; done
get /var/log/atrium/portcullisd-navigator.log "$OUT/portcullisd.log" 2>/dev/null
g "pkill -x limend; pkill -x navigatord; pkill -x forum-wm; pkill -x frescod; true"
sleep 5
LEFT=$(g "jls name | grep -c 'fresco-renderer' || true" | tr -d '\r')
[ "${LEFT:-0}" = 0 ] && ok "no renderer jail left after frescod" || bad "$LEFT renderer jails left"
echo "navigator-confined: $fails failed"
[ "$fails" = 0 ]
