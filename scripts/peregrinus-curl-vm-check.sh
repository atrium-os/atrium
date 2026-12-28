#!/bin/sh
# Peregrinus on x86-64: a real, unmodified Windows network program, curl, as signed apps in
# enforcing jails of the `windows-networked` class (peregrinus.md §10.17). It downloads over
# HTTP, over SFTP (key exchange, host key check and public key sign-in by the program's own
# OpenSSL) and over HTTPS (Windows' own TLS calls, answered by the engine from the machine's
# root certificates, §10.18) from servers outside the guest, and what the jail does not grant
# stays out of reach.
#
#   ARCH=amd64 CURL_WIN=<folder> HOSPES_TRAP_KO=<hospes_trap.ko> \
#       sh scripts/peregrinus-curl-vm-check.sh [out-dir]
#
# CURL_WIN holds curl.exe, libcurl.dll, zlib.dll, libssh2.dll, psl-5.dll, icuuc79.dll,
# icudt79.dll, libcrypto-3-x64.dll and libssl-3-x64.dll: from conda-forge's win-64 packages
# curl 8.24.0, libcurl, libzlib 1.3.2, libssh2 1.11.1, libpsl 0.23.3, icu 79.1 and openssl
# 3.5.10 (Library/bin of each; curl, Zlib, BSD, MIT, Apache licences). They are the program
# under test, fetched by whoever runs this, and not part of the tree or an image.
#
# DOTNET_WIN, if given, adds one app and three checks with a .NET program that checks its
# HTTPS server itself: the folder made on any machine with the .NET 8 SDK by
#   dotnet publish -c Release -o <folder> scripts/peregrinus-dotnet
# and one app and two checks with the same program on Windows' own HTTP client (WinHTTP,
# §10.19), which judges the server by the machine's roots.
#
# GIT2_WIN, if given, adds one app and three checks with git's library on the same client: the
# folder with git2.exe, git2.dll, zlib.dll, libssh2.dll and libcrypto-3-x64.dll, from conda-forge's
# win-64 package libgit2 2.0.0 and the packages above. It clones a repository made for the run.
#
# SPARKLE_WIN, if given, adds two apps and three checks with a real updater on WinINet: the folder
# with WinSparkle.dll (x64, from its NuGet package WinSparkle 0.9.4) and sparkle.exe, which
# scripts/peregrinus-sparkle/build.sh <folder> makes there.
#
# The host needs root, python3, curl, openssl, sshd and the ssh client tools: it runs a web
# server, an HTTPS server and an SFTP server on its own loopback for the run, which the guest reaches at the test network's
# gateway (FETCH_GW). The guest holds a key to the SFTP server, so that server is closed to all
# but the download: an unprivileged user, a chroot with the one file, read-only, no forwarding.
# Guest: as for scripts/peregrinus-spawn-vm-check.sh, with this tree's portcullis stack. Like
# it this puts a throwaway publisher key in the guest's trust list, and a throwaway root in its
# root certificates, and takes both out when it ends.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
WANT=22; NAPPS=12
if [ -n "${DOTNET_WIN:-}" ]; then WANT=$((WANT+5)); NAPPS=$((NAPPS+2)); else echo "  (DOTNET_WIN is not set: the five .NET checks are not run)"; fi
if [ -n "${GIT2_WIN:-}" ]; then WANT=$((WANT+3)); NAPPS=$((NAPPS+1)); else echo "  (GIT2_WIN is not set: the three checks with git's library are not run)"; fi
if [ -n "${SPARKLE_WIN:-}" ]; then WANT=$((WANT+3)); NAPPS=$((NAPPS+2)); else echo "  (SPARKLE_WIN is not set: the three checks with WinSparkle are not run)"; fi
gate_begin peregrinus-curl $WANT
: "${CURL_WIN:?the folder with curl.exe and its libraries}" "${HOSPES_TRAP_KO:?hospes_trap.ko}"
DLLS="libcurl.dll zlib.dll libssh2.dll psl-5.dll icuuc79.dll icudt79.dll libcrypto-3-x64.dll libssl-3-x64.dll"
for f in curl.exe $DLLS; do [ -s "$CURL_WIN/$f" ] || gate_abort "no $f in $CURL_WIN"; done
[ -z "${DOTNET_WIN:-}" ] || [ -s "$DOTNET_WIN/net.exe" ] || gate_abort "no net.exe in $DOTNET_WIN"
GITF="git2.exe git2.dll zlib.dll libssh2.dll libcrypto-3-x64.dll"
[ -z "${GIT2_WIN:-}" ] || for f in $GITF; do [ -s "$GIT2_WIN/$f" ] || gate_abort "no $f in $GIT2_WIN"; done
[ -z "${SPARKLE_WIN:-}" ] || for f in sparkle.exe WinSparkle.dll; do [ -s "$SPARKLE_WIN/$f" ] || gate_abort "no $f in $SPARKLE_WIN"; done
SSHD="${SSHD:-/usr/sbin/sshd}"; [ -x "$SSHD" ] || gate_abort "the host needs sshd ($SSHD)"
[ "$(id -u)" = 0 ] || gate_abort "run as root: the SFTP server's chroot needs it"
V="$ROOT/scripts/vssh"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
got() { "$V" "$1" 2>/dev/null | tr -d '\r'; }
has() { printf '%s\n' "$1" | grep -c -- "$2"; }
T=x86_64-unknown-freebsd
W="${1:-${PG_WORK:-$(mktemp -d)}}"; mkdir -p "$W"; W="$(cd "$W" && pwd)"
P=/var/tmp/pgcu
IDP=org.atrium.peregrinus.cu$(date +%s)
FETCH_GW="${FETCH_GW:-10.0.2.2}"
free_port() { python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'; }
WEB_PORT="${WEB_PORT:-$(free_port)}"; SFTP_PORT="${SFTP_PORT:-$(free_port)}"; TLS_PORT="${TLS_PORT:-$(free_port)}"
SFTP_USER=nobody

[ "$(got 'test -f /etc/atrium-disposable-guest && echo yes')" = yes ] \
    || gate_abort "the guest is not marked disposable (/etc/atrium-disposable-guest): this gate changes its trust list"
GUEST_IP=$(got "ifconfig vtnet0 inet | awk '/inet /{print \$2; exit}'")
WEB=; TLS=; J=
# Everything that holds the key: the servers and their folder here, every copy in the guest.
clean_host() {
    [ -z "$WEB" ] || kill "$WEB" 2>/dev/null
    [ -z "$TLS" ] || kill "$TLS" 2>/dev/null
    [ -z "$J" ] || { [ ! -s "$J/sshd.pid" ] || kill "$(cat "$J/sshd.pid")" 2>/dev/null; rm -rf "$J"; }
    WEB=; TLS=; J=; rm -rf "$W/stage" "$W/stage.tgz"
}
# The guest's root certificates, as they were.
untrust() { got "[ ! -f /etc/ssl/cert.pem.pgcu ] || mv -f /etc/ssl/cert.pem.pgcu /etc/ssl/cert.pem" >/dev/null; }
clean_guest() {
    untrust
    got "rm -f /etc/atrium/publishers/peregrinus-gate.pem; pkill -x opifexd; for j in \$(jls -h jid name | grep peregrinus_cu | cut -d\" \" -f1); do pkill -9 -j \$j; done; rm -rf $P/web $P/state $P/win $P/netwin $P/gitwin $P/sparkwin $P/k $P/s.tgz /var/lib/atrium/apps/$IDP*" >/dev/null 2>&1
}
trap 'clean_host; clean_guest' EXIT
trap 'exit 1' HUP INT TERM

# The servers, on the host's loopback. The file is fresh random text, so a right copy can only
# come from here on this run. J is not under /tmp: sshd wants every folder above a chroot to be
# writable by root alone.
mkdir -p "$W/web"
head -c 100000 /dev/urandom | od -An -v -tx1 | tr -d ' ' > "$W/web/body.txt"
SUM=$(sha256sum < "$W/web/body.txt" | cut -d' ' -f1)
J=$(mktemp -d /run/pg-curl-sftp.XXXXXX) || gate_abort "no folder for the SFTP server"
chmod 755 "$J"; mkdir -m 755 "$J/files"; install -m 644 "$W/web/body.txt" "$J/files/body.txt"
ssh-keygen -q -t ed25519 -N '' -f "$J/host"; ssh-keygen -q -t rsa -b 3072 -m PEM -N '' -f "$J/user"
HOSTFP=$(ssh-keygen -lf "$J/host.pub" | awk '{print substr($2, 8)}')
KEYLINE=$(sed -n 5p "$J/user")
printf 'restrict %s\n' "$(cat "$J/user.pub")" > "$J/authorized"; chmod 644 "$J/authorized"
printf '[127.0.0.1]:%s %s\n' "$SFTP_PORT" "$(cut -d' ' -f1,2 "$J/host.pub")" > "$J/known"
cat > "$J/sshd.conf" <<EOF
Port $SFTP_PORT
ListenAddress 127.0.0.1
HostKey $J/host
AuthorizedKeysFile $J/authorized
PidFile $J/sshd.pid
AllowUsers $SFTP_USER
PermitRootLogin no
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
DisableForwarding yes
AllowTcpForwarding no
AllowStreamLocalForwarding no
AllowAgentForwarding no
X11Forwarding no
PermitTunnel no
PermitTTY no
PermitUserRC no
ChrootDirectory $J/files
ForceCommand internal-sftp -R
Subsystem sftp internal-sftp -R
EOF
mkdir -p /run/sshd 2>/dev/null
: > "$W/sshd.log"
"$SSHD" -D -f "$J/sshd.conf" -E "$W/sshd.log" &
python3 -I -m http.server "$WEB_PORT" --bind 127.0.0.1 --directory "$W/web" >"$W/web.log" 2>&1 & WEB=$!
# The HTTPS server's certificate is for good.pgcu.test, from a root made for this run.
mkdir "$J/tls"; chmod 700 "$J/tls"
(cd "$J/tls" && openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=pgcu root $IDP" -keyout root.key -out root.pem \
    && openssl req -newkey rsa:2048 -nodes -subj /CN=good.pgcu.test -keyout srv.key -out srv.csr \
    && printf 'subjectAltName=DNS:good.pgcu.test,IP:%s\nextendedKeyUsage=serverAuth\nbasicConstraints=CA:FALSE\n' "$FETCH_GW" > ext \
    && openssl x509 -req -in srv.csr -CA root.pem -CAkey root.key -CAcreateserial -days 2 -extfile ext -out srv.pem) >"$W/tls.log" 2>&1 \
    || gate_abort "no certificates ($W/tls.log)"
# The other clients' own copy, so that the log tells whose request it was.
cp "$W/web/body.txt" "$W/web/winhttp.txt"
mkdir -p "$J/git"
if [ -n "${GIT2_WIN:-}" ]; then
    # Forty files of random text in ten commits, each changing some of the last ones.
    g() { git -c safe.directory='*' -c user.name=gate -c user.email=gate@gate.invalid -C "$J/tree" "$@"; }
    git init -q -b main "$J/tree"; n=0
    while [ $n -lt 10 ]; do
        for f in 1 2 3 4; do mkdir -p "$J/tree/d$f"; head -c 3000 /dev/urandom | od -An -v -tx1 > "$J/tree/d$f/$n.txt"; done
        [ $n = 0 ] || echo "changed by $n" >> "$J/tree/d1/$((n-1)).txt"
        g add -A && g commit -q -m "commit $n" || gate_abort "no repository for the clone"
        n=$((n+1))
    done
    git clone -q --bare "$J/tree" "$J/git/r.git" || gate_abort "no repository for the clone"
fi
# One line per file, the working tree without git's own folder.
tree_sum() { find . -name .git -prune -o -type f -print | LC_ALL=C sort | while read -r f; do echo "$f $(cat "$f" | openssl dgst -sha256 | sed 's/.* //')"; done | openssl dgst -sha256 | sed 's/.* //'; }
cat > "$J/tls/server.py" <<'EOF'
import functools, http.server, os, ssl, subprocess, sys
port, cert, key, folder, repos = sys.argv[1:]

class Handler(http.server.SimpleHTTPRequestHandler):
    """The files of a folder, and git's own server program for what is under /git/."""
    def body(self):
        if self.headers.get("Transfer-Encoding", "").lower() != "chunked":
            return self.rfile.read(int(self.headers.get("Content-Length") or 0))
        parts = []
        while n := int(self.rfile.readline(20), 16):
            parts.append(self.rfile.read(n))
            self.rfile.readline(4)
        self.rfile.readline(4)
        return b"".join(parts)

    def git(self):
        path, _, query = self.path[4:].partition("?")
        body = self.body()
        env = {"PATH": os.environ["PATH"], "GIT_PROJECT_ROOT": repos, "GIT_HTTP_EXPORT_ALL": "1", "PATH_INFO": path,
               "QUERY_STRING": query, "REQUEST_METHOD": self.command, "CONTENT_LENGTH": str(len(body)),
               "CONTENT_TYPE": self.headers.get("Content-Type", "")}
        got = subprocess.run(["git", "http-backend"], input=body, stdout=subprocess.PIPE, env=env).stdout
        head, _, answer = got.partition(b"\r\n\r\n")
        head = [h.split(": ", 1) for h in head.decode().split("\r\n")]
        self.send_response(next((int(v[:3]) for k, v in head if k == "Status"), 200))
        for k, v in head:
            if k != "Status":
                self.send_header(k, v)
        self.send_header("Content-Length", str(len(answer)))
        self.end_headers()
        self.wfile.write(answer)

    def do_GET(self):
        self.git() if self.path.startswith("/git/") else super().do_GET()

    def do_POST(self):
        self.git() if self.path.startswith("/git/") else self.send_error(405)

h = functools.partial(Handler, directory=folder)
s = http.server.ThreadingHTTPServer(("127.0.0.1", int(port)), h)
c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
c.load_cert_chain(cert, key)
s.socket = c.wrap_socket(s.socket, server_side=True, do_handshake_on_connect=False)
s.serve_forever()
EOF
python3 -I "$J/tls/server.py" "$TLS_PORT" "$J/tls/srv.pem" "$J/tls/srv.key" "$W/web" "$J/git" >"$W/tls-web.log" 2>&1 & TLS=$!
sleep 1; [ -s "$J/sshd.pid" ] && kill -0 "$(cat "$J/sshd.pid")" 2>/dev/null && kill -0 $WEB 2>/dev/null && kill -0 $TLS 2>/dev/null || gate_abort "a server did not start ($W/sshd.log, $W/web.log, $W/tls-web.log)"

# What the key opens, tried from here with the usual client: the one file and nothing else.
SSHO="-F none -i $J/user -o IdentitiesOnly=yes -o BatchMode=yes -o UserKnownHostsFile=$J/known -o ConnectTimeout=5"
fetch() { rm -f "$J/got"; sftp -q $SSHO -P "$SFTP_PORT" "$SFTP_USER@127.0.0.1:$1" "$J/got" >/dev/null 2>&1; [ -s "$J/got" ] && echo read || echo refused; }
UP=$(printf 'put %s /new.txt\n' "$J/known" | sftp -q $SSHO -P "$SFTP_PORT" -b - "$SFTP_USER@127.0.0.1" >/dev/null 2>&1 && echo written || echo refused)
check "the test's SFTP key reads the one file, nothing outside its folder, and writes nothing" "read refused refused refused 1" \
    "$(fetch /body.txt) $(fetch /etc/hostname) $(fetch ../../../etc/hostname) $UP $(ls "$J/files" | wc -l)"
LP=$(free_port); ssh $SSHO -N -L "127.0.0.1:$LP:127.0.0.1:$WEB_PORT" -p "$SFTP_PORT" "$SFTP_USER@127.0.0.1" 2>"$W/forward.log" & FWD=$!
i=0; while [ $i -lt 25 ] && ! grep -q 'prohibited' "$W/forward.log"; do
    curl -s --noproxy '*' -m 2 -o "$W/forward.out" "http://127.0.0.1:$LP/forwarded" ; i=$((i+1)); sleep 0.2; done
kill $FWD 2>/dev/null
check "and opens no way to the host's other services (ssh -L)" "yes 0" \
    "$(grep -q 'administratively prohibited' "$W/forward.log" && echo yes) $(grep -c 'forwarded' "$W/web.log")"
accepted() { grep -c 'Accepted publickey' "$W/sshd.log"; }

set -- env   # dash passes no arguments to a sourced file
. "$ROOT/scripts/cloud-vm.sh" >/dev/null 2>&1
# The engine's C shims are compiled for the guest, as position-independent code for the library.
CC_x86_64_unknown_freebsd="${CC_x86_64_unknown_freebsd:-clang}"
CFLAGS_x86_64_unknown_freebsd="--target=$T --sysroot=$SYSROOT -fPIC"
export CC_x86_64_unknown_freebsd CFLAGS_x86_64_unknown_freebsd
build() { (cd "$1" && shift && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --release --target $T "$@" >"$W/build.log" 2>&1) || gate_abort "build failed in $1 ($W/build.log)"; }
build "$ROOT/peregrinus/peregrinus-pack"
build "$ROOT/peregrinus/peregrinus-runtime" --features vaahana-engine
PEREGRINUS_LIB_DIR="$ROOT/peregrinus/peregrinus-runtime/target/$T/release"; export PEREGRINUS_LIB_DIR
build "$ROOT/peregrinus/peregrinus-launch" --bin launch
build "$ROOT/portcullis" -p opifex --bin opifex --bin opifexd --bin opifex-check --bin opifex-fetch

S="$W/stage"; rm -rf "$S"; mkdir -p "$S/win"
O="$ROOT/portcullis/target/$T/release"
cp "$ROOT/peregrinus/peregrinus-pack/target/$T/release/peregrinus-pack" "$ROOT/peregrinus/peregrinus-launch/target/$T/release/launch" \
   "$O/opifex" "$O/opifexd" "$O/opifex-check" "$O/opifex-fetch" "$S/" || gate_abort "a built file is missing"
cp "$PEREGRINUS_LIB_DIR/libperegrinus.so" "$S/libperegrinus.so.1" || gate_abort "no libperegrinus.so"
for f in curl.exe $DLLS; do cp "$CURL_WIN/$f" "$S/win/"; done
cp "$J/user" "$S/win/user.key"; cp "$J/user.pub" "$S/win/user.pub"
cp "$HOSPES_TRAP_KO" "$S/hospes_trap.ko"; cp "$ROOT/etc/jaild.policy.toml" "$S/jaild.policy.toml"
cp "$J/tls/root.pem" "$S/root.pem"
# For the program's own check: the run's root in its folder, and one that vouches for nothing.
cp "$J/tls/root.pem" "$S/win/own.pem"
openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj "/CN=pgcu stranger" -keyout /dev/null -out "$S/win/stranger.pem" 2>/dev/null \
    || gate_abort "no second root certificate"
if [ -n "${DOTNET_WIN:-}" ]; then
    cp -r "$DOTNET_WIN" "$S/netwin"; cp "$S/win/own.pem" "$S/win/stranger.pem" "$S/netwin/"
fi
if [ -n "${GIT2_WIN:-}" ]; then mkdir "$S/gitwin"; for f in $GITF; do cp "$GIT2_WIN/$f" "$S/gitwin/"; done; fi
if [ -n "${SPARKLE_WIN:-}" ]; then
    mkdir "$S/sparkwin"; cp "$SPARKLE_WIN/sparkle.exe" "$SPARKLE_WIN/WinSparkle.dll" "$S/sparkwin/"
    cat > "$W/web/appcast.xml" <<EOF
<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:sparkle="http://www.andymatuschak.org/xml-namespaces/sparkle"><channel><title>Gate</title>
<item><title>2.0</title><enclosure url="https://$FETCH_GW:$TLS_PORT/setup.exe" sparkle:version="2.0" length="1" type="application/octet-stream"/></item>
</channel></rss>
EOF
fi
# One app per line: id suffix, network capability, curl's arguments. An app starts in the root
# of its bundle; the program's own folder is /guest there.
HTTP="http://$FETCH_GW:$WEB_PORT/body.txt"
SFTPARGS="-u $SFTP_USER: --key /guest/user.key --pubkey /guest/user.pub sftp://$FETCH_GW:$SFTP_PORT/body.txt"
OTHERFP=$(printf x | openssl dgst -sha256 -binary | openssl base64 | tr -d =)
HTTPS="--resolve good.pgcu.test:$TLS_PORT:$FETCH_GW --resolve other.pgcu.test:$TLS_PORT:$FETCH_GW"
APPS="version none -V
https full $HTTPS https://good.pgcu.test:$TLS_PORT/body.txt
othername full $HTTPS https://other.pgcu.test:$TLS_PORT/body.txt
public full https://pypi.org/simple/pip/
ownroot full $HTTPS --ssl-no-revoke --cacert /guest/own.pem https://good.pgcu.test:$TLS_PORT/body.txt
stranger full $HTTPS --ssl-no-revoke --cacert /guest/stranger.pem https://good.pgcu.test:$TLS_PORT/body.txt
revoke full $HTTPS --cacert /guest/own.pem https://good.pgcu.test:$TLS_PORT/body.txt
http full $HTTP
sftp full --hostpubsha256 $HOSTFP $SFTPARGS
wronghost full --hostpubsha256 $OTHERFP $SFTPARGS
self full --connect-timeout 5 http://$GUEST_IP:22/
loop loopback --connect-timeout 5 $HTTP"
[ -z "${DOTNET_WIN:-}" ] || APPS="$APPS
net full https://$FETCH_GW:$TLS_PORT/body.txt /guest/own.pem /guest/stranger.pem machine
netown full https://$FETCH_GW:$TLS_PORT/winhttp.txt winhttp"
[ -z "${GIT2_WIN:-}" ] || APPS="$APPS
git full clone https://$FETCH_GW:$TLS_PORT/git/r.git C:/Users/user/clone"
[ -z "${SPARKLE_WIN:-}" ] || APPS="$APPS
spark1 full https://$FETCH_GW:$TLS_PORT/appcast.xml 1.0
spark2 full https://$FETCH_GW:$TLS_PORT/appcast.xml 2.0"
printf '%s\n' "$APPS" | while read -r name net args; do
    opts="--network $net"; case "$name" in version|net|netown|git|spark?) ;; *) args="-sS -m 60 $args" ;; esac
    for a in $args; do opts="$opts --arg $a"; done
    printf '%s %s\n' "$name" "$opts"
done > "$S/apps.txt"
tar -C "$S" -czf "$W/stage.tgz" .
"$V" "rm -rf $P && mkdir -p $P && cat > $P/s.tgz" < "$W/stage.tgz"

"$V" "set -e; cd $P; tar xzf s.tgz; rm s.tgz; chmod 755 peregrinus-pack launch opifex opifexd opifex-check opifex-fetch; chmod 644 win/*
  for d in netwin gitwin sparkwin; do [ ! -d \$d ] || chmod 644 \$d/*; done
  kldstat -q -n hospes_trap && kldunload hospes_trap; kldload ./hospes_trap.ko
  # This tree's policy, keeping the machine's own answer on resource limits.
  r=\$(grep -c '^allow_rctl = true' /etc/atrium/jaild.policy.toml || true); cp jaild.policy.toml /etc/atrium/jaild.policy.toml
  [ \"\$r\" = 0 ] || grep -q '^allow_rctl' /etc/atrium/jaild.policy.toml || printf '\n[resource_control]\nallow_rctl = true\n' >> /etc/atrium/jaild.policy.toml
  service atrium-jaild restart >/dev/null 2>&1; sleep 3
  pgrep -x portcullisd >/dev/null || { mkdir -p /atrium/sockets; rm -f /atrium/sockets/portcullis.sock
      daemon -f -o $P/portcullisd.log /usr/local/bin/portcullisd --socket /atrium/sockets/portcullis.sock; sleep 4; }
  test -S /atrium/sockets/portcullis.sock
  # A catalog with throwaway keys: three root keys (two sign), a catalog key, a platform key.
  mkdir k; for n in one two three platform catalog; do
      openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out k/\$n 2>/dev/null; done
  ./opifex catalog root-new site --name 'Peregrinus gate' --root k/one --root k/two --root k/three \
      --catalog k/catalog --platform k/platform
  ./opifex catalog root-sign site --key k/one; ./opifex catalog root-sign site --key k/two
  ./peregrinus-pack runtime --lib libperegrinus.so.1 --out rt --arch amd64 --archive rt.insula --sign k/platform
  mkdir -p web/gate.invalid
  ./opifex catalog add site rt --arch amd64 --archive rt.insula --url https://gate.invalid/rt.insula
  mv rt.insula web/gate.invalid/; rm -rf rt libperegrinus.so.1
  while read -r name opts; do
      case \$name in net|netown) dir=netwin exe=net.exe ;; git) dir=gitwin exe=git2.exe ;; spark?) dir=sparkwin exe=sparkle.exe ;; *) dir=win exe=curl.exe ;; esac
      ./peregrinus-pack app --id $IDP\$name --name Curl-\$name --launch $P/launch \
          --target windows-x86_64 --mode cli --native-lane --entrypoint guest/\$exe \
          --guest $P/\$dir \$opts --out app-\$name --archive app-\$name.insula --sign k/platform
      ./opifex catalog add site app-\$name --arch amd64 --archive app-\$name.insula --url https://gate.invalid/app-\$name.insula
      # The libraries are big and the guest's disk is not: keep only the archive and the manifest.
      mv app-\$name.insula web/gate.invalid/; rm -rf app-\$name/guest app-\$name/bin
  done < apps.txt
  # The key stays: the last checks look for it, and then for its absence.
  rm -rf netwin gitwin sparkwin win/*.dll win/*.exe
  ./opifex catalog head site --key k/catalog
  openssl ec -in k/platform -pubout -out /etc/atrium/publishers/peregrinus-gate.pem 2>/dev/null
  pkill -x opifexd || true; sleep 1
  mkdir -p state /var/lib/atrium/apps
  OPIFEX_SOCKET=$P/opifex.sock OPIFEX_STATE=$P/state OPIFEX_ROOT_TOML=$P/site/root.toml OPIFEX_CHECK=$P/opifex-check \
      OPIFEX_DAILY=0 PRAECO_SOCKET=none OPIFEX_SHEET_UID=none OPIFEX_FETCH='$P/opifex-fetch --dir $P/web' \
      daemon -f -o $P/opifexd.log $P/opifexd
  i=0; while [ \$i -lt 50 ] && ! test -S $P/opifex.sock; do sleep 0.2; i=\$((i+1)); done
  OPIFEX_SOCKET=$P/opifex.sock ./opifex sync $P/site
  dmesg -c >/dev/null" > "$W/install.log" 2>&1 \
    || gate_abort "setup failed in the guest: $(tail -2 "$W/install.log" | tr '\n' ' ')"
FREE=$(got "df -m / | awk 'NR == 2 { print \$4 }'")
[ "${FREE:-0}" -ge 200 ] || gate_abort "the guest has $FREE MB free on its disk, this needs 200: clear old /var/tmp/pg* and test apps"
ok "module loaded, runtime and $NAPPS apps published in a signed catalog"

ask() { got "printf '%s\n' '$1' | nc -U -w 180 $P/opifex.sock"; }
A=/var/lib/atrium/apps/$IDP
install() {
    n=$1; sha=$(ask "{\"op\":\"describe\",\"id\":\"$IDP$n\"}" | sed -n 's/.*"manifest_sha256":"\([0-9a-f]*\)".*/\1/p')
    ask "{\"op\":\"install_approved\",\"id\":\"$IDP$n\",\"manifest_sha256\":\"$sha\",\"for_uid\":0}" >> "$W/install.log"
    got "portcullis policy grant $IDP$n" >> "$W/install.log"
}
install http
check "installed by the package daemon, curl.exe unchanged" "1 1" \
    "$(grep -c '"answer":"done"' "$W/install.log") $(got "sha256 -q ${A}http/guest/curl.exe" | grep -c "$(sha256sum "$CURL_WIN/curl.exe" | cut -d' ' -f1)")"
M=$(got "cat $P/app-http/atrium.toml")
check "the manifest asks for the plain windows class and the network, and nothing else of the machine" "1 1 0 0 0" \
    "$(has "$M" '^syscalls = "windows"$') $(has "$M" '^network = "full"') $(has "$M" 'resources') $(has "$M" 'graphics') $(has "$M" '^paths')"

# launch NAME: install the app if it is not, run it to its end and take it off the guest's
# small disk again, archive included. Its output stays in the guest (NAME.out, NAME.err).
launch() {
    [ "$1" = http ] || install "$1"
    launch1 "$1"
    got "rm -rf $A$1 $P/web/gate.invalid/app-$1.insula; find $P/state -type f -size +5M -delete; sync" >/dev/null
}
launch1() { "$V" "cd $P; timeout 150 portcullis launch $IDP$1 > $1.out 2> $1.err < /dev/null; echo \"rc=\$?\" > $1.rc" >/dev/null 2>&1; got "cat $P/$1.rc; head -c 600 $P/$1.err"; }
sum() { got "sha256 -q $P/$1.out"; }
size() { got "wc -c < $P/$1.out" | tr -d ' '; }
R=$(launch version); O=$(got "cat $P/version.out"); printf '%s\n' "$O" | head -1 | cut -c1-120 | sed 's/^/    /'
check "curl starts and names its libraries" "1 1 1" "$(has "$R" '^rc=0$') $(has "$O" '^curl 8') $(has "$O" 'libssh2/')"
R=$(launch http); printf '%s\n' "$R" | head -3 | sed 's/^/    http: /'
check "it downloads a file over HTTP from outside the machine, byte for byte" "1 $SUM" "$(has "$R" '^rc=0$') $(sum http)"
N0=$(accepted); R=$(launch sftp); printf '%s\n' "$R" | head -3 | sed 's/^/    sftp: /'
check "and over SFTP, with the server's key checked and a key of its own; the server saw that key" "1 $SUM 1" \
    "$(has "$R" '^rc=0$') $(sum sftp) $(($(accepted) - N0))"
N0=$(accepted); R=$(launch wronghost); printf '%s\n' "$R" | head -3 | sed 's/^/    wrong host key: /'
check "with another host key expected it refuses before signing in" "1 0 0" \
    "$(has "$R" '^rc=60$') $(size wronghost) $(($(accepted) - N0))"
R=$(launch self); printf '%s\n' "$R" | head -3 | sed 's/^/    self: /'
check "the machine it runs on is out of reach (its own sshd answers the machine itself)" "1 1" \
    "$(has "$R" '^rc=28$') $(got "nc -z -w 3 $GUEST_IP 22 && echo open" | grep -c open)"
N0=$(grep -c 'GET /body.txt' "$W/web.log"); R=$(launch loop); printf '%s\n' "$R" | head -3 | sed 's/^/    loopback: /'
check "with loopback only the download fails and the server sees no request" "1 0 0" \
    "$(has "$R" '^rc=7$') $(size loop) $(($(grep -c 'GET /body.txt' "$W/web.log") - N0))"
# HTTPS: the program leaves it to Windows, so the engine judges the server by the machine's
# roots. The run's own root goes in first, and out again before the last launch.
got "cp -p /etc/ssl/cert.pem /etc/ssl/cert.pem.pgcu && cat /etc/ssl/cert.pem.pgcu $P/root.pem > /etc/ssl/cert.pem.new && chmod 444 /etc/ssl/cert.pem.new && mv -f /etc/ssl/cert.pem.new /etc/ssl/cert.pem" >/dev/null
gets() { grep -c 'GET /body.txt' "$W/tls-web.log"; }
install https; R=$(launch1 https); printf '%s\n' "$R" | head -3 | sed 's/^/    https: /'
check "over HTTPS with Windows' own TLS calls, from a server the machine's roots vouch for, byte for byte" "1 $SUM 1" \
    "$(has "$R" '^rc=0$') $(sum https) $(gets)"
R=$(launch othername); printf '%s\n' "$R" | head -3 | sed 's/^/    other name: /'
check "the same server under a name its certificate doesn't have is refused, and sees no request" "1 0 1" \
    "$(has "$R" '^rc=60$') $(size othername) $(gets)"
# Windows' own HTTP client: a .NET program's, and git's library's.
own() { grep -c 'GET /winhttp.txt' "$W/tls-web.log"; }
clones() { grep -c '"[A-Z]* /git/' "$W/tls-web.log"; }
C="/root/.atrium/apps/${IDP}git"
if [ -n "${DOTNET_WIN:-}" ]; then
    install netown; launch1 netown >/dev/null; O=$(got "cat $P/netown.out"); printf '%s\n' "$O" | tail -1 | cut -c1-200 | sed 's/^/    .NET, WinHTTP: /'
    check "a .NET program downloads the file with Windows' own HTTP client" "1 1" "$(has "$O" "^winhttp: got $SUM") $(own)"
fi
if [ -n "${GIT2_WIN:-}" ]; then
    install git; R=$(launch1 git); printf '%s\n' "$R" | head -3 | cut -c1-200 | sed 's/^/    git: /'
    HERE=$(cd "$J/tree" && tree_sum); FILES=$(find "$J/tree" -name .git -prune -o -type f -print | wc -l)
    # The clone is in the app's own data; the guest has no git, so its files are compared here.
    "$V" "cd $C/nonexistent/clone && tar cf - ." > "$W/clone.tar" 2>/dev/null; rm -rf "$W/clone"; mkdir "$W/clone"; tar -C "$W/clone" -xf "$W/clone.tar" 2>/dev/null
    check "git's library clones a repository over HTTPS: every file, and a history git finds whole" "1 40 $HERE 10 0" \
        "$(has "$R" '^rc=0$') $FILES $(cd "$W/clone" && tree_sum) $(git -c safe.directory='*' -C "$W/clone" rev-list --count HEAD 2>&1) $(git -c safe.directory='*' -C "$W/clone" fsck --full >"$W/fsck.log" 2>&1; echo $?)"
    N1=$(clones)
    check "in two requests, the second a POST" "2 1" "$N1 $(grep -c '"POST /git/r.git/git-upload-pack' "$W/tls-web.log")"
fi
feeds() { grep -c 'GET /appcast.xml' "$W/tls-web.log"; }
if [ -n "${SPARKLE_WIN:-}" ]; then
    install spark1; R=$(launch1 spark1); O=$(got "cat $P/spark1.out"); printf '%s\n' "$R" "$O" | head -4 | cut -c1-200 | sed 's/^/    WinSparkle, 1.0: /'
    check "WinSparkle reads its list of versions over WinINet and finds a newer one; the program goes on with its window" "1 1 0 1" \
        "$(has "$O" '^sparkle: newer$') $(has "$O" 'still running') $(has "$R" 'unhandled\|unimplemented') $(feeds)"
    R=$(launch spark2); O=$(got "cat $P/spark2.out"); printf '%s\n' "$R" "$O" | head -4 | cut -c1-200 | sed 's/^/    WinSparkle, 2.0: /'
    check "and none for the newest" "1 2" "$(has "$O" '^sparkle: none newer$') $(feeds)"
fi
R=$(launch public); printf '%s\n' "$R" | head -3 | sed 's/^/    a public site (not counted): /'; echo "    a public site: $(size public) bytes"
untrust
check "the guest's own root certificates are back" "0 0" \
    "$(got "openssl crl2pkcs7 -nocrl -certfile /etc/ssl/cert.pem | openssl pkcs7 -print_certs -noout | grep -c 'pgcu root'") $(got "ls /etc/ssl | grep -c pgcu")"
R=$(launch1 https); printf '%s\n' "$R" | head -3 | sed 's/^/    root taken out: /'
check "and the first site is refused from the next start on, before any request" "1 0 1" \
    "$(has "$R" '^rc=60$') $(size https) $(gets)"
got "rm -rf ${A}https $P/web/gate.invalid/app-https.insula" >/dev/null
if [ -n "${DOTNET_WIN:-}" ]; then
    launch1 netown >/dev/null; O=$(got "cat $P/netown.out"); printf '%s\n' "$O" | tail -1 | cut -c1-200 | sed 's/^/    .NET, root taken out: /'
    check "so is the .NET program on Windows' client, told the certificate is at fault" "1 1 1" \
        "$(has "$O" '^winhttp: refused, WinHttpException') $(has "$O" '12175') $(own)"
    got "rm -rf ${A}netown $P/web/gate.invalid/app-netown.insula; find $P/state -type f -size +5M -delete" >/dev/null
fi
if [ -n "${GIT2_WIN:-}" ]; then
    # Moved, not removed: rm leaves a folder that holds the overlay's marks for deleted files.
    got "mv $C/nonexistent/clone $C/first-clone" >/dev/null; R=$(launch1 git); printf '%s\n' "$R" | head -3 | cut -c1-200 | sed 's/^/    git, root taken out: /'
    check "and git's library, before any request and with nothing cloned" "0 1 $N1 0" \
        "$(has "$R" '^rc=0$') $(has "$R" 'certificate') $(clones) $(got "ls -d $C/nonexistent/clone/d1 2>/dev/null | wc -l" | tr -d ' ')"
fi
if [ -n "${SPARKLE_WIN:-}" ]; then
    launch1 spark1 >/dev/null; O=$(got "cat $P/spark1.out"); printf '%s\n' "$O" | head -2 | cut -c1-200 | sed 's/^/    WinSparkle, root taken out: /'
    check "and WinSparkle, before any request" "1 2" "$(has "$O" '^sparkle: error$') $(feeds)"
fi
# The machine doesn't vouch for the server now. curl checks it itself against a root in its own
# folder (HTTPS through Windows' calls still, the certificate handed over).
R=$(launch ownroot); printf '%s\n' "$R" | head -3 | sed 's/^/    own root: /'
check "with that root in its own folder curl checks the server itself and downloads the file" "1 $SUM 2" \
    "$(has "$R" '^rc=0$') $(sum ownroot) $(gets)"
R=$(launch stranger); printf '%s\n' "$R" | head -3 | sed 's/^/    a stranger as the root: /'
check "with another root there it refuses, before any request" "1 0 2" \
    "$(has "$R" '^rc=60$') $(size stranger) $(gets)"
R=$(launch revoke); printf '%s\n' "$R" | head -3 | sed 's/^/    withdrawal asked for: /'
check "asked whether the certificate was withdrawn, the answer is unknown and curl refuses" "1 0 2 1" \
    "$(has "$R" '^rc=60$') $(size revoke) $(gets) $(has "$R" 'revocation status is unknown')"
if [ -n "${DOTNET_WIN:-}" ]; then
    R=$(launch net); O=$(got "cat $P/net.out"); printf '%s\n' "$R" "$O" | head -7 | cut -c1-200 | sed 's/^/    .NET: /'
    check "a .NET program with that root as its own checks the server and downloads the file" "1 1" \
        "$(has "$R" '^rc=0$') $(has "$O" "^own: got $SUM")"
    check "with another root, and by the machine's, which lack this one, it refuses" "1 1" \
        "$(has "$O" '^stranger: refused, AuthenticationException') $(has "$O" '^machine: refused, AuthenticationException')"
    check "and the server saw only the first of its three requests" 3 "$(gets)"
fi
D=$(got "dmesg | grep 'sysfil:.*denied'"); printf '%s\n' "$D" | grep . | sort | uniq -c | head -4 | sed 's/^/    /'
check "every one of them was installed by the package daemon" $NAPPS "$(grep -c '"answer":"done"' "$W/install.log")"
check "no call of any of them was refused by the filter" 0 "$(printf '%s' "$D" | grep -c denied)"

# The key goes with the run. The search is tried first while the key is still there.
keys() { got "find /var /tmp /atrium -type f -size -64k -print0 | xargs -0 grep -lF '$KEYLINE' | wc -l" | tr -d ' '; }
K0=$(keys); PID=$(cat "$J/sshd.pid"); J0=$J; clean_host; clean_guest; wait "$PID" 2>/dev/null
check "the guest holds no copy of the key any more, packed or not" "found 0 0" \
    "$([ "${K0:-0}" -gt 0 ] && echo found) $(keys) $(got "ls -d $P/web $P/state $P/win $P/netwin $P/gitwin $P/sparkwin /var/lib/atrium/apps/$IDP* 2>/dev/null | wc -l" | tr -d ' ')"
check "and the SFTP server, its folder and its keys are gone from the host" "stopped 0" \
    "$(kill -0 "$PID" 2>/dev/null || echo stopped) $(ls -d "$J0" "$W/stage" "$W/stage.tgz" 2>/dev/null | wc -l)"
gate_end
