#!/bin/sh
# The machine's root certificates in app jails (TLS.md, peregrinus.md §10.18): an app with a
# full network sees /etc/ssl/cert.pem as this machine has it now, read-only; an app without one
# doesn't; a bundle with an etc/ssl of its own keeps that; a store that others could have
# written, or that leads to an unlisted place, is not handed out.
#
#   ARCH=amd64 sh scripts/trust-store-vm-check.sh
#
# Guest: a disposable one with this tree's portcullis stack (scripts/deploy-portcullis.sh). The
# check changes the guest's /etc/ssl/cert.pem and trust list, and puts both back when it ends.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin trust-store 13
V="$ROOT/scripts/vssh"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
got() { "$V" "$1" 2>/dev/null | tr -d '\r'; }
P=/var/tmp/trust-store-gate
LOG=$(mktemp)
ID=org.atrium.truststore$(date +%s)
APPS=/var/lib/atrium/apps
NSS=/usr/local/share/certs/ca-root-nss.crt
[ "$(got 'test -f /etc/atrium-disposable-guest && echo yes')" = yes ] \
    || gate_abort "the guest is not marked disposable (/etc/atrium-disposable-guest): this gate changes its trust store"
[ "$(got "test -e $NSS || test -L /etc/ssl/cert.pem || echo plain")" = plain ] \
    || gate_abort "the guest has $NSS or a linked cert.pem already: this gate needs a plain machine"

cleanup() {
    rm -f "$LOG"
    got "rm -f /etc/atrium/publishers/trust-store-gate.pem $NSS
        [ ! -f $P/cert.pem ] || { rm -f /etc/ssl/cert.pem; cp -p $P/cert.pem /etc/ssl/cert.pem; }
        for a in full loopback none own hold; do opifex uninstall $ID\$a; done; rm -rf $P $P.probe" >/dev/null
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

# Five signed apps with one program, which prints the store it sees and tries to write to it;
# as `hold` it stays up for some seconds.
set -- env   # dash passes no arguments to a sourced file
. "$ROOT/scripts/cloud-vm.sh" >/dev/null 2>&1
T="${TARGET:-x86_64-unknown-freebsd}"
(cd "$ROOT/portcullis" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --release --target "$T" -p portcullisd --example trust_store_probe) >"$LOG" 2>&1 \
    || gate_abort "build failed: $(tail -3 "$LOG" | tr '\n' ' ')"
"$V" "cat > $P.probe" < "$ROOT/portcullis/target/$T/release/examples/trust_store_probe" || gate_abort "the probe did not reach the guest"
"$V" "sh -s" <<EOS >"$LOG" 2>&1 || gate_abort "setup failed in the guest: $(tail -2 "$LOG" | tr '\n' ' ')"
set -e
# Started anew, so that its messages are in a file this check reads.
pkill -x portcullisd || true; sleep 1; mkdir -p /atrium/sockets; rm -f /atrium/sockets/portcullis.sock /var/log/trust-store-gate.log
daemon -f -o /var/log/trust-store-gate.log /usr/local/bin/portcullisd --socket /atrium/sockets/portcullis.sock; sleep 4
test -S /atrium/sockets/portcullis.sock
rm -rf $P; mkdir -p $P /etc/atrium/publishers; cp -p /etc/ssl/cert.pem $P/cert.pem
openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out $P/key
openssl ec -in $P/key -pubout -out /etc/atrium/publishers/trust-store-gate.pem
for a in full loopback none own hold; do
    t=$P/\$a; mkdir -p \$t/bin; prog=probe; [ \$a != hold ] || prog=hold; install -m 755 $P.probe \$t/bin/\$prog
    net=\$a; [ \$a != hold ] || net=full; [ \$a != own ] || { net=full; mkdir -p \$t/etc/ssl; echo "the bundle's own" > \$t/etc/ssl/cert.pem; }
    printf '[app]\nid = "%s"\nname = "Trust store %s"\nversion = "1"\nentry = "bin/%s"\n\n[capabilities]\nnetwork = "%s"\n' $ID\$a \$a \$prog \$net > \$t/atrium.toml
    openssl dgst -sha256 -sign $P/key -out \$t/atrium.toml.sig \$t/atrium.toml
    opifex install \$t; portcullis policy grant $ID\$a; rm -rf \$t
done
EOS

launch() { got "cd $P; timeout 60 portcullis launch $ID$1 > $1.out 2> $1.err < /dev/null; echo rc=\$?"; }
seen() { launch "$1" >/dev/null; got "sha256 -q $P/$1.out"; }
store() { got "sha256 -q ${1:-/etc/ssl/cert.pem}"; }
absent() { launch "$1" >/dev/null; got "head -c 60 $P/$1.out"; }

ORIG=$(store)
check "an app with a full network sees the machine's root certificates" "$ORIG" "$(seen full)"
check "and can't write to them" "refused refused  $ORIG" "$(got "grep -o 'refused\|WRITTEN' $P/full.err | tr '\n' ' '") $(store)"
check "with loopback only there is no store in the jail" ABSENT "$(absent loopback)"
check "nor without a network" ABSENT "$(absent none)"
seen own >/dev/null
check "a bundle with an etc/ssl of its own keeps it" "the bundle's own" "$(got "cat $P/own.out")"

# A jail held open: the mount itself, and root on the machine writing through it.
"$V" "timeout 60 portcullis launch $ID""hold > $P/hold.out 2> $P/hold.err < /dev/null" >/dev/null 2>&1 & HOLD=$!
M=; i=0; while [ $i -lt 20 ] && [ -z "$M" ]; do M=$(got "mount | grep '$ID.*etc/ssl '"); i=$((i+1)); sleep 0.5; done
printf '%s\n' "$M" | sed 's/^/    /'
check "it is a folder of this machine's, mounted read-only and without program rights" "1 1 1 1" \
    "$(printf '%s\n' "$M" | grep -c .) $(printf '%s' "$M" | grep -c '^/var/run/atrium/ssl on') $(printf '%s' "$M" | grep -c 'read-only') $(printf '%s' "$M" | grep -c noexec)"
J=$(printf '%s' "$M" | sed 's/^.* on \(.*\) (.*$/\1/')
check "with the one file in it, and even root can't write through the jail" "cert.pem $ORIG refused $ORIG" \
    "$(got "ls -A '$J' | tr '\n' ' '; sha256 -q '$J/cert.pem' | tr '\n' ' '; test -d '$J' && { (echo x >> '$J/cert.pem') 2>/dev/null && echo written || echo refused; }") $(store)"
wait $HOLD

# What the machine changes, the app's next start sees.
got "chmod 644 /etc/ssl/cert.pem; echo '# gate' >> /etc/ssl/cert.pem"
NEW=$(store); S=$(seen full)
check "a change of the machine's store is seen at the next start" "changed $NEW" "$([ "$NEW" != "$ORIG" ] && echo changed) $S"
got "mkdir -p ${NSS%/*}; install -m 444 $P/cert.pem $NSS; ln -sf $NSS /etc/ssl/cert.pem"
check "cert.pem as a link to the package's file: the app sees that file" "$ORIG" "$(seen full)"
got "cp $P/cert.pem $P/elsewhere.pem; ln -sf $P/elsewhere.pem /etc/ssl/cert.pem"
R=$(launch full)
check "a link to any other place gives no store, and the app still starts" "rc=0 0" "$R $(got "grep -c BEGIN $P/full.out")"
got "rm -f /etc/ssl/cert.pem; install -m 444 /dev/null /etc/ssl/cert.pem"
R=$(launch full)
check "an empty store is none, and is logged as that" "rc=0 ABSENT logged" "$R $(got "head -c 60 $P/full.out") $(got "grep -q 'gets no root certificates: .*empty' /var/log/trust-store-gate.log && echo logged")"
got "rm -f /etc/ssl/cert.pem; install -m 664 $P/cert.pem /etc/ssl/cert.pem"
R=$(launch full)
check "nor does a file that others than root may write" "rc=0 0" "$R $(got "grep -c BEGIN $P/full.out")"

cleanup; trap - EXIT
check "the guest has its own store back" "$ORIG 0" "$(store) $(got "ls -d $NSS $P $P.probe $APPS/$ID* /etc/atrium/publishers/trust-store-gate.pem 2>/dev/null | wc -l" | tr -d ' ')"
gate_end
