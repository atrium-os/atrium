#!/bin/sh
# Arca gates in the FreeBSD dev VM (docs/spec/arca.md §5.3, §5.4, §11): §4 the
# courier, §5 a jail per courier (arca-courierd).
#
#   sh scripts/cloud-vm.sh up        # VM running, Portcullis stack deployed
#   sh scripts/arca-vm-test.sh       # cross-build, deploy, run the gates
#
# The VM's jaild must be current (allow.mlock): on a fresh VM, cross-build
# portcullis and run scripts/deploy-portcullis.sh first.
#
# 1. The arca-store and arcad test suites, as root and as an unprivileged
#    user (mlock limits differ).
# 2. arcad as a jailed system service: uid _arca, no network, untraceable.
# 3. Identity over the real socket: app B gets EACCES on app A's item, an
#    unregistered uid gets nothing, only ostiarius's uid unlocks and locks,
#    and a while-unlocked item is unreadable after lock.
# …§4–6 the courier, a jail per courier, web couriers and tickets; §7 the
# Navigator broker's tickets through navigator-cookies' own clients.
# §9 Tessera volume keys (tessera-encryption.md §4.3, E2), when the guest has
# tessera_fs loaded (/dev/tesserakeys; scripts/tessera-sealed-vm.sh deploy
# puts the module and tools in /root/sealed). It must be loaded before arcad
# starts, and the guest's jaild must be current (allow.tessera_keys).
# §10 Passwords' label over the real socket: the registry, ARCA_PASSWORDS
# and the system grant, read through arcad's jail (passwords.md §10), and a
# yes or no on Sigillum's sheet (a stand-in on sigillumd's socket) for Show,
# Delete and Put Back (§13).
# VK_ONLY=1 skips §4–§8.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
# ring (rustls's crypto, in the courier) has C and assembly: build it for the guest.
# (A host whose clang can't target FreeBSD — macOS's — sets these to
# Homebrew's LLVM first; they are kept.)
# A host may have only a versioned llvm-ar (Ubuntu's /usr/lib/llvm-N/bin).
LLVM_AR=$(command -v llvm-ar || ls /usr/lib/llvm-*/bin/llvm-ar 2>/dev/null | sort -V | tail -1)
export CC_aarch64_unknown_freebsd="${CC_aarch64_unknown_freebsd:-clang}" AR_aarch64_unknown_freebsd="${AR_aarch64_unknown_freebsd:-${LLVM_AR:-llvm-ar}}"
export CFLAGS_aarch64_unknown_freebsd="--target=aarch64-unknown-freebsd --sysroot=$VMDIR/sysroot"
# The same for an amd64 guest (ARCH=amd64).
export CC_x86_64_unknown_freebsd="${CC_x86_64_unknown_freebsd:-clang}" AR_x86_64_unknown_freebsd="${AR_x86_64_unknown_freebsd:-${LLVM_AR:-llvm-ar}}"
export CFLAGS_x86_64_unknown_freebsd="${CFLAGS_x86_64_unknown_freebsd:---target=x86_64-unknown-freebsd --sysroot=${SYSROOT:-$VMDIR/sysroot}}"
KEY="$HOME/.ssh/fresco_bsd_ed25519"
SSHOPT="-i $KEY -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
g() { ssh $SSHOPT -o ConnectTimeout=30 -p 2222 root@localhost "$@"; }
put() { scp $SSHOPT -P 2222 -q "$1" "root@localhost:$2"; }
pass=0; fail=0
check() { # name expected actual
    if [ "$2" = "$3" ]; then echo "  PASS $1"; pass=$((pass+1)); else echo "  FAIL $1: expected [$2] got [$3]"; fail=$((fail+1)); fi
}

echo "=== cross-build"
BINS=""
for c in arca/arca-store arca/arcad arca/arca-ui arca/arca-courier arca/arca-courierd; do
    out=$(cd "$ROOT/$c" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo test --release --target "$TARGET" --no-run --message-format=json 2>/dev/null \
        | python3 -c 'import sys,json
for l in sys.stdin:
    m=json.loads(l)
    if m.get("reason")=="compiler-artifact" and m.get("executable") and m["profile"]["test"]: print(m["executable"])')
    BINS="$BINS $out"
done
(cd "$ROOT/arca/arcad" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" --bins --example sigillum-stand-in)
REL="$ROOT/arca/arcad/target/$TARGET/release"
# arca-ui's smime_tool test runs the arca-ui binary; in the guest it is
# found through ARCA_UI_BIN, not the build host's CARGO_BIN_EXE path.
(cd "$ROOT/arca/arca-ui" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" --bin arca-ui)
UREL="$ROOT/arca/arca-ui/target/$TARGET/release"
(cd "$ROOT/arca/arca-courier" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" --bins --examples)
CREL="$ROOT/arca/arca-courier/target/$TARGET/release"
(cd "$ROOT/arca/arca-courierd" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" --bins --examples)
DREL="$ROOT/arca/arca-courierd/target/$TARGET/release"
# The Navigator broker's side (§7): its real arcad and launcher clients.
(cd "$ROOT/navigator-cookies" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" --example cookies-vm-probe)
NREL="$ROOT/navigator-cookies/target/$TARGET/release"
# §8: navigatord itself, with the converter, and a control client.
if [ "${NAV:-1}" = 1 ]; then
    for c in "navigatord --bin navigatord" "navigator-prerender --bin prerender" "navigator-control --example navctl"; do
        set -- $c
        (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2 $3)
    done
    NAVBINS="$ROOT/navigatord/target/$TARGET/release/navigatord $ROOT/navigator-prerender/target/$TARGET/release/prerender $ROOT/navigator-control/target/$TARGET/release/examples/navctl"
fi
# The jailed couriers' TLS server runs here, on the machine running the VM.
(cd "$ROOT/arca/arca-courier" && cargo build -q --example courier-test-server)

# §10: the portcullis command, for Passwords' system grant.
(cd "$ROOT/portcullis" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" -p portcullis-cli --bin portcullis)
PCLI="$ROOT/portcullis/target/$TARGET/release/portcullis"

echo "=== deploy"
g "mkdir -p /root/arca-test && rm -f /root/arca-test/*"
for b in $BINS "$PCLI" "$REL/arcad" "$REL/arca-probe" "$REL/examples/sigillum-stand-in" "$UREL/arca-ui" "$CREL/arca-courier" "$CREL/examples/courier-vm-probe" "$DREL/arca-courierd" "$DREL/examples/courierd-vm-probe" "$NREL/examples/cookies-vm-probe" ${NAVBINS:-}; do
    put "$b" /root/arca-test/
    h=$(sha256sum "$b" | cut -d' ' -f1)
    gh=$(g "sha256 -q /root/arca-test/$(basename "$b")")
    [ "$h" = "$gh" ] || { echo "ABORT: hash mismatch for $(basename "$b")"; exit 1; }
done

echo "=== 1. test suites"
if [ "${SKIP_SUITES:-0}" != 1 ]; then
# The TPM suites run a software TPM (swtpm); a guest without one skips them.
if ! g "command -v swtpm >/dev/null"; then
    echo "  SKIP the TPM suites: no swtpm in the guest"
    BINS=$(for b in $BINS; do case "$(basename "$b")" in tpm_*) ;; *) echo "$b" ;; esac; done)
fi
for b in $BINS; do
    n=$(basename "$b")
    r=$(g "cd /tmp && ARCA_UI_BIN=/root/arca-test/arca-ui /root/arca-test/$n -q 2>&1 | grep -E '^test result' | tail -1")
    case "$r" in *" 0 failed"*) check "root: $n" ok ok ;; *) check "root: $n" ok "$r" ;; esac
done
g "pw usershow arcatest >/dev/null 2>&1 || pw useradd arcatest -u 1999 -d /nonexistent -s /usr/sbin/nologin"
g "mkdir -p /tmp/arcatest && cp /root/arca-test/* /tmp/arcatest/ && chown -R arcatest /tmp/arcatest"
for b in $BINS; do
    n=$(basename "$b")
    r=$(g "cd /tmp/arcatest && su -m arcatest -c 'TMPDIR=/tmp/arcatest ARCA_UI_BIN=/tmp/arcatest/arca-ui ./$n -q' 2>&1 | grep -E '^test result' | tail -1")
    case "$r" in *" 0 failed"*) check "unprivileged: $n" ok ok ;; *) check "unprivileged: $n" ok "$r" ;; esac
done

fi
echo "=== 2. arcad jailed"
J=/var/lib/atrium/jails/arcad
# A previous run's arcad holds the binary (ETXTBSY) and its mounts.
g "service atrium-portcullisd-bootstrap onestop >/dev/null 2>&1; sleep 3; pkill -x atrium-arcad; sleep 1; true"
# deploy-portcullis.sh can't replace the bootstrap while it runs (ETXTBSY);
# it reads allow_mlock from the manifest, so install the fresh one here.
BOOT="$ROOT/portcullis/target/$TARGET/release/atrium-portcullisd-bootstrap"
if [ -x "$BOOT" ]; then
    put "$BOOT" /tmp/atrium-portcullisd-bootstrap
    g "install -m 755 /tmp/atrium-portcullisd-bootstrap /usr/local/bin/atrium-portcullisd-bootstrap"
fi
g "pw usershow _arca >/dev/null 2>&1 || pw useradd _arca -u 65020 -d /nonexistent -s /usr/sbin/nologin"
g "pw usershow _ostiarius >/dev/null 2>&1 || pw useradd _ostiarius -u 50093 -d /nonexistent -s /usr/sbin/nologin"
g "pw usershow _arca-ui >/dev/null 2>&1 || pw useradd _arca-ui -u 65021 -d /nonexistent -s /usr/sbin/nologin"
g "install -m 755 /root/arca-test/arcad /usr/local/bin/atrium-arcad && install -m 755 /root/arca-test/arca-probe /usr/local/bin/arca-probe && install -m 755 /root/arca-test/arca-courier /usr/local/bin/arca-courier"
g "mkdir -p /var/db/arca /atrium/sockets/arca /atrium/sockets/sigillum /var/run/atrium /var/run/arca-setup && chown _arca:_arca /var/db/arca /atrium/sockets/arca /var/run/arca-setup && chmod 700 /var/db/arca /var/run/arca-setup"
g "touch /var/run/atrium/app-registry /var/run/atrium/courier-registry"
g "mkdir -p $J/dev $J/libexec $J/lib $J/usr/lib $J/usr/local/lib $J/usr/local/bin $J/atrium/sockets/arca $J/atrium/sockets/sigillum $J/var/db/arca $J/var/run/atrium $J/var/run/arca-setup && for f in app-registry courier-registry; do test -e $J/var/run/atrium/\$f || touch $J/var/run/atrium/\$f; done"
# jaild policy: the repo's (which carries _arca and Arca's mount sources),
# merged with the live one exactly as deploy-portcullis.sh does.
tmpd=$(mktemp -d)
g 'cat /etc/atrium/jaild.policy.toml' > "$tmpd/live.toml"
sh "$ROOT/scripts/jaild-policy-merge.sh" "$ROOT/etc/jaild.policy.toml" "$tmpd/live.toml" > "$tmpd/jaild.policy.toml" 2>/dev/null
put "$tmpd/jaild.policy.toml" /etc/atrium/jaild.policy.toml
# The web broker (§6): a test app id and publisher, as the Navigator's will be.
BROKER_PUB=$(printf 'b%.0s' $(seq 64))
# And a test system service for the machine store (§3, uid 50804).
# §9: atrium-volumes' own uid (_volumes-vk, 65053), a volume service;
# dispensatord keeps its own (65043, scripts/tessera-sticks-vm.sh).
# §10: a test publisher for Passwords, as its signed bundle's will be.
PW_PUB=$(printf 'c%.0s' $(seq 64))
sed -e "s|^env  = \[|env  = [{ key = \"ARCA_WEB_BROKER\", value = \"org.atrium.navigator $BROKER_PUB\" }, { key = \"ARCA_PASSWORDS\", value = \"org.atrium.passwords $PW_PUB\" }, |" -e "s|vinculumd=65024|vinculumd=50804|" \
    "$ROOT/arca/arcad/etc/services.d/42-atrium-arcad.toml" > "$tmpd/42-atrium-arcad.toml"
put "$tmpd/42-atrium-arcad.toml" /etc/atrium/services.d/42-atrium-arcad.toml
# However the run ends, forget the test bond key (it sits under the
# vinculumd label) while the test manifest still names this user as
# vinculumd, then put arcad's real manifest back: a guest left with the test
# one refuses the real vinculumd (65024) at its next bootstrap start.
BID=""; SPID=""
cleanup() {
    [ -n "$SPID" ] && kill "$SPID" 2>/dev/null
    [ -n "$BID" ] && as arcabt "delete $BID" >/dev/null 2>&1
    put "$ROOT/arca/arcad/etc/services.d/42-atrium-arcad.toml" /etc/atrium/services.d/42-atrium-arcad.toml
    type pwdone >/dev/null 2>&1 && pwdone
    g "test -f /tmp/sgl/pid && kill \$(cat /tmp/sgl/pid) 2>/dev/null; rm -f /atrium/sockets/sigillum/sigillumd.sock; true"
    # The smoke manifests set aside below go back.
    g "mv /etc/atrium/services.d.off/*.toml /etc/atrium/services.d/ 2>/dev/null; rmdir /etc/atrium/services.d.off 2>/dev/null; true"
}
trap cleanup EXIT
# Only Arca's manifest: the smoke manifests would churn the bootstrap log.
g "mkdir -p /etc/atrium/services.d.off && mv /etc/atrium/services.d/*-atrium-smoke-*.toml /etc/atrium/services.d.off/ 2>/dev/null; true"
# arcad's devfs ruleset (32, atrium_arca: basics + tesserakeys) must be loaded.
put "$ROOT/etc/atrium.devfs.rules" /usr/local/etc/atrium/devfs.rules
g "sh -c '. /etc/rc.subr; load_rc_config devfs; devfs_init_rulesets' >/dev/null 2>&1; true"
check "arcad's devfs ruleset is loaded" yes "$(g 'test -n "$(devfs rule -s 32 show 2>/dev/null)" && echo yes || echo no')"
# A stale socket from an earlier run would pass "socket bound" with no arcad.
g "rm -f /atrium/sockets/arca/arcad.sock; service atrium-jaild restart >/dev/null 2>&1; sleep 2; service atrium-portcullisd-bootstrap onestart >/dev/null 2>&1; true"
i=0; while [ $i -lt 60 ] && ! g "test -S /atrium/sockets/arca/arcad.sock"; do sleep 2; i=$((i+1)); done
check "socket bound" yes "$(g 'test -S /atrium/sockets/arca/arcad.sock && echo yes || echo no')"
PID=$(g "pgrep -x atrium-arcad | head -1" || true)
check "runs as _arca" _arca "$(g "ps -o user= -p $PID" | tr -d ' ')"
JID=$(g "ps -o jid= -p $PID" | tr -d ' ')
check "in a jail" yes "$( [ "${JID:-0}" != 0 ] && echo yes || echo no)"
check "jail may lock memory (allow.mlock)" true "$(g "jls -j $JID allow.mlock" | tr -d ' ')"
[ "$(g "jls -j $JID allow.mlock" | tr -d ' ')" = true ] || echo "  hint: the deployed jaild predates allow.mlock; cross-build portcullis and run scripts/deploy-portcullis.sh"
check "no network in the jail" "" "$(g "jls -j $JID ip4.addr ip6.addr 2>/dev/null | tr -d ' -'" || true)"
check "untraceable, even by root (procctl)" refused "$(g "timeout 5 truss -p $PID >/dev/null 2>&1 && echo allowed || echo refused")"

echo "=== 3. identity over the socket"
S=/atrium/sockets/arca/arcad.sock
g "pw usershow arcaapp1 >/dev/null 2>&1 || pw useradd arcaapp1 -u 50801 -d /nonexistent -s /usr/sbin/nologin"
g "pw usershow arcaapp2 >/dev/null 2>&1 || pw useradd arcaapp2 -u 50802 -d /nonexistent -s /usr/sbin/nologin"
g "pw usershow arcabroker >/dev/null 2>&1 || pw useradd arcabroker -u 50803 -d /nonexistent -s /usr/sbin/nologin"
g "grep -q '^50803 ' /var/run/atrium/app-registry || printf '50803 alice org.atrium.navigator $BROKER_PUB\n' >> /var/run/atrium/app-registry"
PUB=$(printf 'a%.0s' $(seq 64))
g "grep -q '^50801 ' /var/run/atrium/app-registry || printf '50801 alice org.example.mail $PUB\n50802 alice org.example.evil $PUB\n' >> /var/run/atrium/app-registry"
P=/usr/local/bin/arca-probe
as() { g "su -m $1 -c '$P $S $2'"; }
# Root outside the registry is the print broker (prelumd, label.rs): it may
# ask for print sign-in grants and nothing else, so a list is DENIED (1).
check "root lists nothing" "status=1 body=" "$(g "$P $S list")"
# The machine store (§6.4): a system service's bond key, with no user
# unlocked (arcad was just restarted, so every user store is locked).
g "pw usershow arcabt >/dev/null 2>&1 || pw useradd arcabt -u 50804 -d /nonexistent -s /usr/sbin/nologin"
BID=$(as arcabt 'store-bond bond-key-0xfeed' | sed -n 's/^status=0 body=//p')
check "a service stores a bond key with no user unlocked" 32 "${#BID}"
check "and gets it back" "status=0 body=$(printf '0f000000'; printf 'bond-key-0xfeed' | od -An -tx1 | tr -d ' \n')" "$(as arcabt "release $BID")"
check "a bond key on disk is not in clear" 0 "$(g 'grep -rl bond-key-0xfeed /var/db/arca | wc -l' | tr -d ' ')"
check "app can't unlock" "status=1 body=" "$(as arcaapp1 'state alice')"
r=$(as _ostiarius 'unlock alice correct-horse')
case "$r" in unlocked*) check "ostiarius unlocks (first login creates)" ok ok ;; *) check "ostiarius unlocks" ok "$r" ;; esac
ID=$(as arcaapp1 'store hunter2' | sed -n 's/^status=0 body=//p')
check "app stores its secret" 32 "${#ID}"
check "an app can't reach a bond key" "status=1 body=" "$(as arcaapp1 "release $BID")"
check "an app can't store a bond key" "status=12 body=" "$(as arcaapp1 'store-bond x')"
check "app-held needs the user's grant" "status=8 body=" "$(as arcaapp1 "release $ID")"
check "another app: EACCES" "status=1 body=" "$(as arcaapp2 "release $ID")"
check "another app lists nothing" "status=0 body=00000000" "$(as arcaapp2 list)"
M=$(as arcaapp1 'mint chat.example' | sed -n 's/^status=0 body=//p')
KID=$(echo "$M" | cut -c1-32)
check "key minted (id + public key)" 96 "${#M}"
check "the app signs" 0 "$(as arcaapp1 "sign $KID hello" | sed -n 's/^status=\([0-9]*\).*/\1/p')"
check "another app can't sign" "status=1 body=" "$(as arcaapp2 "sign $KID hello")"
# Arca's own UI (arca-ui, uid 65021): the chip's list and a generated
# password, for the parent it names; no app may ask.
r=$(as _arca-ui "accounts alice $PUB org.example.mail")
# At least one (earlier runs' items stay in /var/db/arca).
case "$r" in "status=0 body=00000000"*) check "arca-ui lists the app's accounts" ok "$r" ;; "status=0 body="?*) check "arca-ui lists the app's accounts" ok ok ;; *) check "arca-ui lists the app's accounts" ok "$r" ;; esac
check "another publisher's app: nothing" "status=0 body=00000000" "$(as _arca-ui "accounts alice $(printf 'b%.0s' $(seq 64)) org.example.mail")"
check "arca-ui generates (a handle)" 32 "$(as _arca-ui "generate alice $PUB org.example.mail" | sed -n 's/^status=0 body=//p' | tr -d '\n' | wc -c | tr -d ' ')"
check "an app can't ask for the chip" "status=1 body=" "$(as arcaapp1 "accounts alice $PUB org.example.mail")"
check "app can't lock" "status=1 body=" "$(as arcaapp1 'lock alice')"
check "ostiarius locks" "status=0 body=" "$(as _ostiarius 'lock alice')"
check "while-unlocked gone after lock" "status=1 body=" "$(as arcaapp1 "sign $KID hello")"
r=$(as _ostiarius 'unlock alice wrong-horse')
case "$r" in *WRONG_ROOT*|*"Refused(9)"*) check "wrong passcode refused" ok ok ;; *) check "wrong passcode refused" ok "$r" ;; esac
r=$(as _ostiarius 'unlock alice correct-horse')
case "$r" in *Existing*) check "right passcode unlocks again" ok ok ;; *) check "right passcode unlocks again" ok "$r" ;; esac
check "and the key works again" 0 "$(as arcaapp1 "sign $KID hello" | sed -n 's/^status=\([0-9]*\).*/\1/p')"
check "audit log has no value" 0 "$(g 'grep -c hunter2 /var/db/arca/audit.log' || true)"
check "nothing in clear on disk" 0 "$(g 'grep -rl hunter2 /var/db/arca | wc -l' | tr -d ' ')"

if [ "${VK_ONLY:-0}" != 1 ]; then
echo "=== 4. the courier (A1)"
# Two couriers for mail's persona: one bound to api.example, one to
# evil.example. Their labels come from the courier registry by uid.
MP=$(g "arca-probe - persona $PUB org.example.mail")
g "pw usershow arcacourier1 >/dev/null 2>&1 || pw useradd arcacourier1 -u 64001 -d /nonexistent -s /usr/sbin/nologin"
g "pw usershow arcacourier2 >/dev/null 2>&1 || pw useradd arcacourier2 -u 64002 -d /nonexistent -s /usr/sbin/nologin"
g "printf '64001 alice $MP https api.example 443\n64002 alice $MP https evil.example 443\n' > /var/run/atrium/courier-registry"
as _ostiarius 'unlock alice correct-horse' >/dev/null
TID=$(as arcaapp1 'store-for api.example hunter2-token' | sed -n 's/^status=0 body=//p')
check "app stores a token for api.example" 32 "${#TID}"
check "the app can't read it back" "status=1 body=" "$(as arcaapp1 "release $TID")"
CENV="env ARCA_COURIER_CA=/tmp/courier-ca.pem ARCA_COURIER_GRANT_PRIVATE_NETWORK=1 ARCA_SOCKET=$S su -m"
r=$(g "/root/arca-test/courier-vm-probe api.example /tmp/courier-ca.pem $TID \"$CENV arcacourier1 -c\"")
echo "$r" | sed 's/^/    /'
check "courier: the server got the token over TLS" true "$(echo "$r" | sed -n 's/^server_got_token=//p')"
check "courier: 200 to the client" 200 "$(echo "$r" | sed -n 's/^status=//p')"
check "courier: the echoed token is masked" "echo *************" "$(echo "$r" | sed -n 's/^body=//p')"
check "courier: Set-Cookie kept from the client" true "$(echo "$r" | sed -n 's/^cookie_hidden=//p')"
check "courier: a redirect comes back, not followed" "302 https://evil.example/" "$(echo "$r" | sed -n 's/^redirect=//p')"
check "courier: two requests at the server, no more" 2 "$(echo "$r" | sed -n 's/^requests_at_server=//p')"
r=$(as arcaapp1 'list-for api.example')
case "$r" in *"$(printf 'sid' | od -An -tx1 | tr -d ' \n')"*) check "the cookie is a record in Arca" ok ok ;; *) check "the cookie is a record in Arca" ok "$r" ;; esac
r=$(g "/root/arca-test/courier-vm-probe evil.example /tmp/courier-ca.pem $TID \"$CENV arcacourier2 -c\"")
check "courier for evil.example: Arca denies the token" "refused=Denied" "$(echo "$r" | head -1)"
check "and evil.example's server got no token" false "$(echo "$r" | sed -n 's/^server_got_token=//p')"
check "a courier uid is no app" "status=1 body=" "$(as arcacourier1 'store hunter3')"

echo "=== 5. couriers in their own jails (arca-courierd)"
# A TLS server on this machine for api.example and evil.example; the guest
# reaches it as 10.0.2.2 (slirp), a LAN address, so the launcher's test
# grant admits it.
SRV=$(mktemp -d)
"$ROOT/arca/arca-courier/target/debug/examples/courier-test-server" api.example,evil.example "$SRV/ca.pem" "$SRV/port" "$SRV/log" &
SPID=$!
i=0; while [ $i -lt 50 ] && [ ! -s "$SRV/port" ]; do sleep 0.1; i=$((i+1)); done
PORT=$(cat "$SRV/port")
put "$SRV/ca.pem" /tmp/courierd-ca.pem
g "grep -q ' api.example' /etc/hosts || printf '10.0.2.2 api.example evil.example\n' >> /etc/hosts"
D=/atrium/sockets/arca-courier/courierd.sock
g "pkill -x arca-courierd; sleep 1; install -m 755 /root/arca-test/arca-courier /usr/local/bin/atrium-arca-courier && install -m 755 /root/arca-test/arca-courierd /usr/local/bin/arca-courierd && install -m 755 /root/arca-test/courierd-vm-probe /usr/local/bin/courierd-vm-probe"
g "rm -f /tmp/courierd.log; env ARCA_COURIERD_CA=/tmp/courierd-ca.pem ARCA_COURIERD_GRANT_PRIVATE_NETWORK=1 ARCA_WEB_BROKER='org.atrium.navigator $BROKER_PUB' daemon -o /tmp/courierd.log /usr/local/bin/arca-courierd </dev/null >/dev/null 2>&1"
i=0; while [ $i -lt 30 ] && ! g "test -S $D"; do sleep 1; i=$((i+1)); done
check "launcher listening" yes "$(g "test -S $D && echo yes || echo no")"
check "launcher reset the registry" 0 "$(g 'wc -l < /var/run/atrium/courier-registry' | tr -d ' ')"
TID=$(as arcaapp1 "store-for api.example:$PORT hunter2-token" | sed -n 's/^status=0 body=//p')
g "rm -f /tmp/courierd-hold"
g "su -m arcaapp1 -c 'PROBE_HOLD=/tmp/courierd-hold courierd-vm-probe $D api.example $PORT $TID' </dev/null > /tmp/courierd-probe.out 2>&1 &"
i=0; while [ $i -lt 60 ] && ! g "grep -q '^jail=' /tmp/courierd-probe.out"; do sleep 1; i=$((i+1)); done
CJ=$(g "sed -n 's/^jail=//p' /tmp/courierd-probe.out")
check "the courier has its own jail" system-arca-courier-64000 "$CJ"
CPID=$(g "pgrep -j $CJ | head -1" || true)
check "courier runs as its courier uid" 64000 "$(g "ps -o uid= -p $CPID" | tr -d ' ')"
check "courier jail may lock memory" true "$(g "jls -j $CJ allow.mlock" | tr -d ' ')"
check "courier labelled for the app's persona and api.example" "64000 alice $MP https api.example $PORT" "$(g 'cat /var/run/atrium/courier-registry')"
A=$(g "pfctl -a atrium/$CJ -sr 2>/dev/null")
echo "$A" | sed 's/^/    pf: /'
check "pf passes the endpoint's address and port" 1 "$(echo "$A" | grep -c "^pass .* proto tcp .*to 10.0.2.2 port = $PORT ")"
check "pf passes nothing else but DNS" 0 "$(echo "$A" | grep '^pass' | grep -v "to 10.0.2.2 port = $PORT" | grep -vc 'port = domain')"
check "the jail's root holds no user data" "atrium dev etc lib libexec usr var" "$(g "ls /var/lib/atrium/jails/$CJ" | tr '\n' ' ' | sed 's/ $//')"
g "touch /tmp/courierd-hold"
i=0; while [ $i -lt 40 ] && ! g "grep -q '^jail_gone=' /tmp/courierd-probe.out"; do sleep 1; i=$((i+1)); done
r=$(g "cat /tmp/courierd-probe.out")
echo "$r" | sed 's/^/    /'
check "jailed courier: 200" 200 "$(echo "$r" | sed -n 's/^status=//p')"
check "jailed courier: the echoed token is masked" "echo *************" "$(echo "$r" | sed -n 's/^body=//p')"
check "jailed courier: the redirect comes back, not followed" "302 https://evil.example/" "$(echo "$r" | sed -n 's/^redirect=//p')"
check "the server got the token over TLS" 1 "$(grep -c '^GET /me HTTP/1.1 token=true' "$SRV/log")"
check "the jail is gone when the app closes" true "$(echo "$r" | sed -n 's/^jail_gone=//p')"
check "its label is retired" "64000 retired" "$(g 'tail -1 /var/run/atrium/courier-registry')"
# A vnet jail is dying while its connections are in TIME_WAIT (about a
# minute); the launcher waits that out, then unmounts.
i=0; while [ $i -lt 180 ] && g "test -e /var/lib/atrium/jails/$CJ"; do sleep 1; i=$((i+1)); done
check "its root is removed" gone "$(g "test -e /var/lib/atrium/jails/$CJ && echo left || echo gone")"
check "no mounts left under it" 0 "$(g "mount -p | grep -c '/jails/$CJ'" || true)"
N=$(wc -l < "$SRV/log")
r=$(g "su -m arcaapp1 -c 'courierd-vm-probe $D evil.example $PORT $TID'")
check "a courier for evil.example: Arca denies the token" "courier_refused=Denied" "$(echo "$r" | head -1)"
# Arca refuses the fill after the handshake, so no request is ever sent.
check "and evil.example's server got no request" "$N" "$(wc -l < "$SRV/log")"
check "root is no app: refused" "refused=1" "$(g "courierd-vm-probe $D api.example $PORT $TID")"
check "a host with no address: refused" "refused=3" "$(g "su -m arcaapp1 -c 'courierd-vm-probe $D no-such-host.invalid 443 $TID'")"
check "the courier sent Arca's cookie on its next request" 1 "$(grep -c '^GET /redirect HTTP/1.1 token=true cookie=sid=vm-cookie$' "$SRV/log")"
check "an app can't ask for a web courier" "refused=1" "$(g "su -m arcaapp1 -c 'courierd-vm-probe $D api.example $PORT web api.example $S'")"

echo "=== 6. web couriers and tickets (A2)"
N=$(wc -l < "$SRV/log")
r=$(g "su -m arcabroker -c 'courierd-vm-probe $D api.example $PORT web api.example $S'")
echo "$r" | sed 's/^/    /'
tail -n +$((N+1)) "$SRV/log" | sed 's/^/    server: /'
L() { tail -n +$((N+1)) "$SRV/log" | sed -n "${1}p" | sed 's/.*cookie=//'; }
check "web courier: four requests answered" "web0=200 web1=200 web2=200 web3=200" "$(echo "$r" | tr '\n' ' ' | sed 's/ $//')"
check "the reader's own navigation: no cookie yet, Set-Cookie kept" - "$(L 1)"
check "a cross-site subresource: the Lax cookie stays home" - "$(L 2)"
check "a same-site navigation: the cookie goes" sid=vm-cookie "$(L 3)"
check "no ticket: no cookie" - "$(L 4)"
check "the launcher logged no failure" 0 "$(g "grep -c ': .*\(refused\|failed\|errno\)' /tmp/courierd.log" || true)"

echo "=== 7. the Navigator broker's tickets (navigator-cookies, legacy-web §5.4.1e)"
# The broker crate's own clients (ArcadSocket, Launcher) through the real
# sockets and jailed couriers. What the server got decides each check.
g "install -m 755 /root/arca-test/cookies-vm-probe /usr/local/bin/cookies-vm-probe"
N=$(wc -l < "$SRV/log")
r=$(g "su -m arcabroker -c 'cookies-vm-probe $S $D api.example $PORT'")
echo "$r" | sed 's/^/    /'
tail -n +$((N+1)) "$SRV/log" | sed 's/^/    server: /'
C() { tail -n +$((N+1)) "$SRV/log" | grep -F "GET $1 HTTP" | sed -n "${2:-1}p" | sed 's/.*cookie=//'; }
check "an uncookied view: the plain way, no ticket asked for" "uncookied=NotCookied tickets=0" "$(echo "$r" | sed -n 1p)"
check "…and nothing of it reached a courier" "" "$(C /c0)"
check "cookied: the reader's own navigation carries the cookie" "sid=vm-cookie" "$(C '/c1?q=1')"
check "a cross-site subresource: the Lax cookie stays home" - "$(C /c2)"
check "a ticket replayed through its courier: no cookie" - "$(C '/c1?q=1' 2)"
check "a ticket for /c3?a=1 used for /c3?a=2: no cookie" - "$(C '/c3?a=2')"
check "…and the same ticket for its own URL: the cookie" "sid=vm-cookie" "$(C '/c3?a=1')"
# Every courier the run started is taken apart by the launcher's janitor
# once the kernel frees its jail (TIME_WAIT keeps a vnet jail dying for
# about a minute); before the launcher stops.
i=0; while [ $i -lt 240 ] && [ "$(g "mount -p | grep -c '/jails/system-arca-courier-'" || true)" != 0 ]; do sleep 2; i=$((i+2)); done
check "every courier jail torn down: no mounts left" 0 "$(g "mount -p | grep -c '/jails/system-arca-courier-'" || true)"
check "every courier jail torn down: no roots left" 0 "$(g "ls /var/lib/atrium/jails | grep -c '^system-arca-courier-'" || true)"
check "nothing torn down late" 0 "$(g "grep -c 'not torn down' /tmp/courierd.log" || true)"
if [ "${NAV:-1}" = 1 ]; then
echo "=== 8. navigatord: presence and personas (navigator-ui.md §2.4, §6.2, step 5)"
# navigatord as the web broker (uid 50803), converting with prerender; an
# anonymous page comes from a fixture (the plain way), a page whose site
# knows you through Arca's couriers to the test server, in its jar.
N8=/tmp/nav-arca
g "pkill -x navigatord; rm -rf $N8; mkdir -p $N8/fix/api.example && chmod 755 $N8 && printf '<html><head><title>Plain</title></head><body><p>plain</p></body></html>' > $N8/fix/api.example/a0 && chown -R arcabroker $N8"
navd() { g "su -m arcabroker -c 'cd $N8 && env NAVIGATORD_SOCKET=$N8/nav.sock NAVIGATORD_PAGE_SOCKET=$N8/page.sock NAVIGATORD_FIXTURES=$N8/fix \
    NAVIGATORD_STORE=$N8/store NAVIGATORD_PRERENDER=/root/arca-test/prerender NAVIGATORD_ARCA=$S NAVIGATORD_COURIERD=$D \
    daemon -f -o $N8/$1.log /root/arca-test/navigatord --unconfined-for-testing' </dev/null"; i=0; while [ $i -lt 30 ] && ! g "test -S $N8/nav.sock"; do sleep 1; i=$((i+1)); done; }
g "chmod 755 /root /root/arca-test"
navd navd1
U="https://api.example:$PORT"
nav() { g "su -m arcabroker -c '/root/arca-test/navctl $N8/nav.sock $*'"; }
N=$(wc -l < "$SRV/log")
# §7 left a cookie in the Personal api.example jar: forget it first.
r=$(nav forget p $U/ open 1 $U/a0 p 0  open 2 $U/n1 p 1  open 3 $U/n2 p 1  open 4 $U/u1 u:a1 1  open 5 $U/u2 u:a1 1  open 6 $U/v1 u:b2 1 \
        forget u:a1  open 7 $U/u3 u:a1 1  open 8 $U/n3 p 1  forget p $U/n3  open 9 $U/n4 p 1)
echo "$r" | sed 's/^/    /'
tail -n +$((N+1)) "$SRV/log" | sed 's/^/    server: /'
K() { tail -n +$((N+1)) "$SRV/log" | grep -F "GET $1 HTTP" | head -1 | sed 's/.*cookie=//'; }
check "anonymous: opened the plain way" "opened 1 $U/a0 knows=false from=Fetched" "$(echo "$r" | grep '^opened 1 ')"
check "…and nothing of it went through Arca" "" "$(K /a0)"
check "the site knowing you: through Arca, the jar empty at first" - "$(K /n1)"
check "…then its cookie, in the Personal jar" sid=vm-cookie "$(K /n2)"
check "…and the page says the site knew you" "opened 3 $U/n2 knows=true from=Fetched" "$(echo "$r" | grep '^opened 3 ')"
check "an Unrecorded trail: its own jar, empty" - "$(K /u1)"
check "…its own cookie next" sid=vm-cookie "$(K /u2)"
check "another Unrecorded trail shares nothing" - "$(K /v1)"
check "the trail closed: its jar forgotten" - "$(K /u3)"
check "Personal kept its cookie through that" sid=vm-cookie "$(K /n3)"
check "Forget this site (Personal): gone" - "$(K /n4)"
# Sign out here (§6.2): the session cookie ends, the site still knows you.
N=$(wc -l < "$SRV/log")
r=$(nav open 10 $U/s1 p 1  open 11 $U/s2 p 1  signout p $U/s2  open 12 $U/s3 p 1  accounts $U/s3  signout u:c3 $U/s3)
echo "$r" | sed 's/^/    /'
check "the site knowing you again: its cookie" sid=vm-cookie "$(K /s2)"
check "Sign out here: one session cookie ended" "signedout 1" "$(echo "$r" | grep '^signedout' | head -1)"
check "…the next page goes without it" - "$(K /s3)"
check "…and the site still knows you" "opened 12 $U/s3 knows=true from=Fetched" "$(echo "$r" | grep '^opened 12 ')"
check "Arca's accounts for the site, by name (none here)" "accounts 0" "$(echo "$r" | grep '^accounts' | sed 's/ *$//')"
check "an Unrecorded jar with nothing in it: nothing to end" "signedout 0" "$(echo "$r" | grep '^signedout' | sed -n 2p)"
# The site asking (§6.2): a page whose cookie check fails without cookies
# (a stand-in chain beside the fixture) opens again with the site knowing
# you, in a jar of its own here (an Unrecorded trail's).
g "printf '302 1 $U/ck\n302 0 $U/ck-check\n400 0 $U/ck?e=1\n' > $N8/fix/api.example/ck.chain && printf '404 0 $U/gone\n' > $N8/fix/api.example/gone.chain && chown arcabroker $N8/fix/api.example/*.chain"
N=$(wc -l < "$SRV/log")
r=$(nav open 13 $U/ck u:d4 0  open 14 $U/gone u:d4 0)
echo "$r" | sed 's/^/    /'
check "a failed cookie check: the page opened with the site knowing you, and says why" \
    "opened 13 $U/ck knows=true from=Fetched note=this site needs to know you to show this page" "$(echo "$r" | grep '^opened 13 ')"
check "…through Arca, in that trail's jar (empty at first)" - "$(K /ck)"
check "an error that is not a cookie check stays an error" "failed 14 the site answered 404" "$(echo "$r" | grep '^failed 14 ')"
# The site's last page went (Arca §8.6): its session cookies end, and it
# still knows you.
N=$(wc -l < "$SRV/log")
r=$(nav open 15 $U/e1 p 1  open 16 $U/e2 p 1  endsession p $U/  open 17 $U/e3 p 1)
echo "$r" | sed 's/^/    /'
check "a session: the cookie on the next page" sid=vm-cookie "$(K /e2)"
check "the site's last page went: its session cookie ended" - "$(K /e3)"
check "…and navigatord said so" yes "$(g "grep -q 'the last page of api.example went: 1 session cookies ended' $N8/navd1.log && echo yes || echo no")"
# A consent wall (legacy-web §5.4.1e): the converter finds the control
# whose press writes a cookie and marks it; the reader's press (here
# navctl's) keeps that cookie in the trail's jar, and the site's next page
# carries it. Exploration's own press of it never reached Arca.
g "printf '%s' '<html><head><title>Wall</title></head><body><div id=w><p>We use cookies.</p><button id=y>Accept all</button><button id=m>More options</button></div><script>document.getElementById(\"y\").addEventListener(\"click\", function () { document.cookie = \"consent=yes; Path=/; Max-Age=3600\"; document.getElementById(\"w\").hidden = true; });</script></body></html>' > $N8/fix/api.example/wall && chown arcabroker $N8/fix/api.example/wall"
N=$(wc -l < "$SRV/log")
r=$(nav open 18 $U/wall u:f6 0  open 19 $U/w1 u:f6 1  activate 20 $U/wall atrium-consent:0 u:f6  activate 21 $U/wall atrium-consent:3 u:f6  open 22 $U/w2 u:f6 1)
echo "$r" | sed 's/^/    /'
check "a consent wall: opened anonymously" "opened 18 $U/wall knows=false from=Fetched" "$(echo "$r" | grep '^opened 18 ')"
check "…the converter's own press reached no jar" - "$(K /w1)"
check "the reader's press: its answer kept" "link 20 Consented { url: \"$U/wall\" }" "$(echo "$r" | grep '^link 20 ')"
check "…a control the page does not carry is refused" yes "$(echo "$r" | grep -q '^link 21 Blocked' && echo yes || echo no)"
check "…and the site's next page carries the answer" yes "$(K /w2 | grep -q 'consent=yes' && echo yes || echo no)"
check "…navigatord said so" yes "$(g "grep -q 'consent 0 pressed on $U/wall: 1 of 1 cookies kept in u-00000000000000f6.api.example' $N8/navd1.log && echo yes || echo no")"
# A crash leaves an Unrecorded jar (b2 has a cookie): the next navigatord
# forgets every Unrecorded jar before it serves.
g "pkill -x navigatord; sleep 2; true"
navd navd2
check "the next navigatord forgot what was left" yes "$(g "grep -q 'Unrecorded cookie groups left over, forgotten' $N8/navd2.log && ! grep -q ' 0 Unrecorded cookie groups' $N8/navd2.log && echo yes || echo no")"
N=$(wc -l < "$SRV/log")
nav open 1 $U/v2 u:b2 1 >/dev/null
check "…so that trail's cookie is gone" - "$(K /v2)"
check "no page text in navigatord's store (pages the site knew you on stay in memory)" 0 "$(g "grep -rl 'no token' $N8 2>/dev/null | grep -vc '\.log$'" || true)"
g "pkill -x navigatord; true"
fi
g "pkill -x arca-courierd; true"
fi

echo "=== 9. Tessera volume keys (tessera-encryption.md §4.3, E2)"
if g "test -c /dev/tesserakeys"; then
KL=/root/sealed/tessera-keyload
VK=/root/vk-test
g "pw usershow _volumes-vk >/dev/null 2>&1 || pw useradd _volumes-vk -u 65053 -d /nonexistent -s /usr/sbin/nologin"
check "arcad's jail may use the keyring (allow.tessera_keys)" true "$(g "jls -j $JID allow.tessera_keys" | tr -d ' ')"
check "arcad's jail sees the keyring, as _arca" "_arca 600" "$(g "stat -f '%Su %Lp' $J/dev/tesserakeys" 2>/dev/null)"
# Another jail, shown the host's /dev: the kernel still refuses it.
g "jail -r vktest >/dev/null 2>&1; jail -c name=vktest path=/ persist >/dev/null"
check "another jail can't use the keyring" "TKEY_GEN: Operation not permitted" "$(g "jexec vktest $KL gen 00000000000000000000000000000000 2>&1")"
g "jail -r vktest >/dev/null 2>&1; jail -c name=vktest path=/ persist allow.tessera_keys=1 >/dev/null"
check "…unless it has allow.tessera_keys" "TKEY_GEN: No such file or directory" "$(g "jexec vktest $KL gen 00000000000000000000000000000000 2>&1")"
g "jail -r vktest >/dev/null 2>&1; true"

as _ostiarius 'unlock alice correct-horse' >/dev/null
U=$(g "head -c 16 /dev/random | od -An -tx1 | tr -d ' \n'")
FOREIGN=$(g "head -c 16 /dev/random | od -An -tx1 | tr -d ' \n'")
check "an app can't mint a volume key" no "$(as arcaapp1 "vk-mint alice work $U stick" | grep -q '^status=0' && echo yes || echo no)"
check "an unnamed service can't" no "$(as arcabt "vk-mint alice work $U stick" | grep -q '^status=0' && echo yes || echo no)"
r=$(as _volumes-vk "vk-mint alice work $U VM-stick")
KID=$(echo "$r" | sed -n 's/^status=0 body=//p')
check "the volume service mints a key (only its id comes back)" 32 "${#KID}"
loaded() { g "$KL gen $1 >/dev/null 2>&1 && echo loaded || echo absent"; }
check "the key is in the kernel" loaded "$(loaded $KID)"
check "no op returns anything as long as a key" yes "$(as _volumes-vk "vk-sweep alice work $KID $U" | awk -F'[= ]' '{print ($2 < 32) ? "yes" : $0}')"
g "$KL drop $KID >/dev/null"
# Another person, unlocked: their store has no such key. (Locked, arcad can
# only answer LOCKED: the item would be in that store, which it can't read.)
as _ostiarius 'unlock vkbob other-horse' >/dev/null
check "another person: refused" "status=1 body=" "$(as _volumes-vk "vk-load vkbob work $KID $U 0")"
check "another persona: refused" "status=1 body=" "$(as _volumes-vk "vk-load alice personal $KID $U 0")"
check "another volume: refused" "status=1 body=" "$(as _volumes-vk "vk-load alice work $KID $FOREIGN 0")"
check "another key group: refused" "status=1 body=" "$(as _volumes-vk "vk-load alice work $KID $U 7")"
check "an app can't load it" no "$(as arcaapp1 "vk-load alice work $KID $U 0" | grep -q '^status=0' && echo yes || echo no)"
check "…and nothing was loaded" absent "$(loaded $KID)"
as _ostiarius 'lock alice' >/dev/null
check "locked: LOCKED" "status=2 body=" "$(as _volumes-vk "vk-load alice work $KID $U 0")"
check "…nothing loaded" absent "$(loaded $KID)"
as _ostiarius 'unlock alice correct-horse' >/dev/null
check "unlocked: the owner's key loads" "status=0 body=" "$(as _volumes-vk "vk-load alice work $KID $U 0")"
check "…into the kernel" loaded "$(loaded $KID)"
check "record: the high-water mark (8 bytes)" 16 "$(as _volumes-vk "vk-record alice work $KID" | sed -n 's/^status=0 body=//p' | tr -d '\n' | wc -c | tr -d ' ')"
r=$(as _volumes-vk "vk-forget alice work $KID")
check "forget without verification is refused" no "$(echo "$r" | grep -q '^status=0' && echo yes || echo no)"
check "…and the key stays" loaded "$(loaded $KID)"
# Mounts against arcad's key: a volume naming its id for another uuid, and
# one with its uuid under another id, are refused.
g "mkdir -p $VK && head -c 32 /dev/random > $VK/k && mkdir -p /mnt/vk"
dev_of() { g "rm -f $VK/$1.img; /root/sealed/tessera-mkfs-sealed --key-file $VK/k --key-id $2 --uuid $3 --create -s 64 -j 64 $VK/$1.img >/dev/null && mdconfig -a -t vnode -f $VK/$1.img"; }
D1=$(dev_of foreign $KID $FOREIGN) || D1=
D2=$(dev_of otherid 0123456789abcdef0123456789abcdef $U) || D2=
# (No case inside $(): macOS's sh, bash 3.2, ends the substitution at a pattern's ")".)
made="no ($D1/$D2)"
case "$D1/$D2" in md*/md*) made=yes ;; esac
check "test volumes made" yes "$made"
check "a volume naming the key's id, of another uuid: refused" refused "$(g "mount -t tessera -r /dev/$D1 /mnt/vk 2>/dev/null && { umount /mnt/vk; echo mounted; } || echo refused")"
check "the key's own uuid under another key id: refused" refused "$(g "mount -t tessera -r /dev/$D2 /mnt/vk 2>/dev/null && { umount /mnt/vk; echo mounted; } || echo refused")"
# E3 step 1: the kernel formats a volume with arcad's key (TKEY_FORMAT), so
# no process ever holds it, and the volume mounts with that key alone.
D3=$(g "truncate -s 64m $VK/kfmt.img && mdconfig -a -t vnode -f $VK/kfmt.img") || D3=
check "format for another uuid: no such key" "TKEY_FORMAT: No such file or directory" "$(g "$KL format $KID $FOREIGN /dev/$D3 2>&1")"
g "jail -r vktest >/dev/null 2>&1; jail -c name=vktest path=/ persist allow.tessera_keys=1 >/dev/null"
check "a jail can't format, even with allow.tessera_keys" "TKEY_FORMAT: Operation not permitted" "$(g "jexec vktest $KL format $KID $U /dev/$D3 2>&1")"
g "jail -r vktest >/dev/null 2>&1; true"
check "the kernel formats with arcad's key" formatted "$(g "$KL format $KID $U /dev/$D3 2>&1")"
check "it mounts read-write with that key" mounted "$(g "mount -t tessera /dev/$D3 /mnt/vk && echo mounted")"
g "jot -w 'kernel formatted line %06d' 3000 > /mnt/vk/kfmt-secret-notes.txt; sync; umount /mnt/vk"
check "nothing of it in the clear" 0 "$(g "grep -ac -e 'kernel formatted line' -e kfmt-secret-notes $VK/kfmt.img")"
check "it reads back after a remount" 3000 "$(g "mount -t tessera -r /dev/$D3 /mnt/vk && wc -l < /mnt/vk/kfmt-secret-notes.txt | tr -d ' '; umount /mnt/vk")"
g "$KL drop $KID >/dev/null"
check "with the key dropped it won't mount" refused "$(g "mount -t tessera -r /dev/$D3 /mnt/vk 2>/dev/null && { umount /mnt/vk; echo mounted; } || echo refused")"
g "mdconfig -d -u $D1; mdconfig -d -u $D2; mdconfig -d -u $D3; $KL drop $KID >/dev/null 2>&1; rm -rf $VK; true"
else
echo "  SKIP: no /dev/tesserakeys in the guest (load tessera_fs before arcad)"
fi

# The test bond key lives in the machine store under the vinculumd label,
# so the real vinculumd would find it as a corrupt bond (cleanup does it
# too, on an early exit).
check "a service forgets its bond key" "status=0 body=" "$(as arcabt "delete $BID")"
check "and it is gone" gone "$(as arcabt "release $BID" | grep -q '^status=0' && echo present || echo gone)"
BID=""

echo "=== 10. Passwords over the socket (passwords.md §10)"
# arcad labels a connection Passwords only for the registry's
# org.atrium.passwords under ARCA_PASSWORDS's publisher whose installed
# manifest the system policy grants: arcad reads both through its jail.
g "pw usershow arcapw >/dev/null 2>&1 || pw useradd arcapw -u 50805 -d /nonexistent -s /usr/sbin/nologin"
g "pw usershow arcapw2 >/dev/null 2>&1 || pw useradd arcapw2 -u 50806 -d /nonexistent -s /usr/sbin/nologin"
g "grep -q '^50805 ' /var/run/atrium/app-registry || printf '50805 alice org.atrium.passwords $PW_PUB\n50806 alice org.atrium.passwords $PUB\n' >> /var/run/atrium/app-registry"
A=/var/lib/atrium/apps/org.atrium.passwords
put "$ROOT/arca/arca-passwords/atrium.toml" /tmp/passwords-atrium.toml
g "test -e $A || { mkdir -p $A && install -m 644 /tmp/passwords-atrium.toml $A/atrium.toml && touch $A/.arca-vm-test; }"
g "cp -p /etc/atrium/policy.toml /tmp/policy.toml.arca-vm-test 2>/dev/null || rm -f /tmp/policy.toml.arca-vm-test"
pwdone() {
    g "if [ -e /tmp/policy.toml.arca-vm-test ]; then cp -p /tmp/policy.toml.arca-vm-test /etc/atrium/policy.toml; else rm -f /etc/atrium/policy.toml; fi; test -e $A/.arca-vm-test && rm -rf $A; true"
}
r=$(g "/root/arca-test/portcullis policy grant --system org.atrium.passwords" 2>&1)
case "$r" in granted*) check "Passwords granted by the system" ok ok ;; *) check "Passwords granted by the system" ok "$r" ;; esac
check "arcad's jail sees the system policy" yes "$(g "test -f $J/etc/atrium/policy.toml && echo yes || echo no")"
check "and the installed manifest" yes "$(g "test -f $J$A/atrium.toml && echo yes || echo no")"
g "su -m _ostiarius -c '$P $S unlock alice correct-horse'" >/dev/null
r=$(as arcapw 'pw-new https://mail.example.com ana pw-s3cret-42')
PWID=$(echo "$r" | sed -n 's/^status=0 body=//p')
check "Passwords saves a sign-in" 32 "${#PWID}"
ANA=$(printf 'ana' | od -An -tx1 | tr -d ' \n')
case "$(as arcapw pw-list)" in "status=0 body="*"$ANA"*) check "and lists it" ok ok ;; *) check "and lists it" ok "$(as arcapw pw-list)" ;; esac
r=$(as arcapw "pw-reveal $PWID")
check "Show waits for Sigillum's sheet (none here), and says no value" "status=3 body=" "$r"
check "Delete waits for the sheet too" "status=3 body=" "$(as arcapw "pw-delete $PWID")"
check "and the sign-in is still there" ok "$(as arcapw pw-list | grep -q "$ANA" && echo ok || echo gone)"
# §10b: a yes on the sheet reruns exactly the request that asked (passwords.md
# §13). A stand-in answers on sigillumd's socket from /tmp/sgl/sheet and logs
# who asked and the words; the guest's store outlives runs, so items are
# matched by id; the real sheet's drawing is Sigillum's own check.
SG=/atrium/sockets/sigillum/sigillumd.sock
check "no real sigillumd on this guest" "" "$(g "pgrep -x sigillumd" || true)"
g "rm -rf /tmp/sgl && mkdir -m 0700 /tmp/sgl && echo no > /tmp/sgl/sheet"
g "/usr/sbin/daemon -f -p /tmp/sgl/pid /root/arca-test/sigillum-stand-in $SG /tmp/sgl; sleep 1"
check "the sheet's stand-in listens" yes "$(g "test -S $SG && echo yes || echo no")"
VAL=$(printf 'pw-s3cret-42' | od -An -tx1 | tr -d ' \n')
r=$(as arcapw 'pw-new https://other.example.com bobby-77 other-pw-77')
PW2=$(echo "$r" | sed -n 's/^status=0 body=//p')
check "a second sign-in" 32 "${#PW2}"
check "Show with no on the sheet: no value" "status=3 body=" "$(as arcapw "pw-reveal $PWID")"
check "the sheet was asked by arcad's uid, for that sign-in" 1 "$(g "grep -c 'uid=65020 user=alice ArcaItem.*Show the password of .*ana.* for .*mail.example.com' /tmp/sgl/sheets.log" || true)"
g "echo weak > /tmp/sgl/sheet"
check "a yes weaker than the item takes: no value" "status=3 body=" "$(as arcapw "pw-reveal $PWID")"
g "echo other > /tmp/sgl/sheet"
check "a yes for another ceremony: no value" "status=3 body=" "$(as arcapw "pw-reveal $PWID")"
g "echo yes > /tmp/sgl/sheet"
r=$(as arcapw "pw-reveal $PWID")
case "$r" in "status=0 body="*"$VAL"*) check "Show with yes: that sign-in's value" ok ok ;; *) check "Show with yes: that sign-in's value" ok "$r" ;; esac
OTH=$(printf 'other-pw-77' | od -An -tx1 | tr -d ' \n')
case "$r" in *"$OTH"*) check "and not the other's" ok leaked ;; *) check "and not the other's" ok ok ;; esac
g "echo no > /tmp/sgl/sheet"
check "a yes isn't kept: Show again with no gives no value" "status=3 body=" "$(as arcapw "pw-reveal $PWID")"
check "Delete with no: refused" "status=3 body=" "$(as arcapw "pw-delete $PWID")"
check "and still listed" ok "$(as arcapw pw-list | grep -q "$PWID" && echo ok || echo gone)"
g "echo yes > /tmp/sgl/sheet"
check "Delete with yes" "status=0" "$(as arcapw "pw-delete $PWID" | sed 's/ body=.*//')"
check "gone from the list" gone "$(as arcapw pw-list | grep -q "$PWID" && echo still || echo gone)"
check "the other sign-in stays" ok "$(as arcapw pw-list | grep -q "$PW2" && echo ok || echo gone)"
check "and in Recently deleted" ok "$(as arcapw pw-deleted | grep -q "$PWID" && echo ok || echo missing)"
g "echo no > /tmp/sgl/sheet"
check "Put Back with no: refused" "status=3 body=" "$(as arcapw "pw-restore $PWID")"
g "echo yes > /tmp/sgl/sheet"
check "Put Back with yes" "status=0" "$(as arcapw "pw-restore $PWID" | sed 's/ body=.*//')"
check "listed again" ok "$(as arcapw pw-list | grep -q "$PWID" && echo ok || echo gone)"
check "Put Back's sheet named the sign-in, twice" 2 "$(g "grep -c 'Put back the sign-in .*ana.* for .*mail.example.com' /tmp/sgl/sheets.log" || true)"
check "Delete's too" 2 "$(g "grep -c 'Delete the sign-in .*ana.* for .*mail.example.com' /tmp/sgl/sheets.log" || true)"
check "no sheet came from any other uid" 0 "$(g "grep -vc '^uid=65020 ' /tmp/sgl/sheets.log" || true)"
g "kill \$(cat /tmp/sgl/pid) 2>/dev/null; rm -f $SG"
check "Passwords gets no app op" "status=1 body=" "$(as arcapw list)"
check "an app gets no Passwords op" "status=1 body=" "$(as arcaapp1 pw-list)"
check "the name under another publisher: nothing" "status=1 body=" "$(as arcapw2 pw-list)"
g "/root/arca-test/portcullis policy revoke --system org.atrium.passwords" >/dev/null 2>&1
# The right name and key without the grant is an unknown peer (label.rs).
check "without the system grant: nothing" "status=5 body=" "$(as arcapw pw-list)"
check "the value is in no log" 0 "$(g 'grep -c pw-s3cret-42 /var/db/arca/audit.log' || true)"
check "nor in clear on disk" 0 "$(g 'grep -rl pw-s3cret-42 /var/db/arca | wc -l' | tr -d ' ')"
pwdone

echo "=== $pass passed, $fail failed"
[ "$fail" = 0 ]
