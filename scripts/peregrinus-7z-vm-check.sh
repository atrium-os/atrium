#!/bin/sh
# Peregrinus on x86-64: an unmodified Windows program in an ordinary app jail
# with the `app` system call class enforcing (peregrinus.md §10.9, step R3,
# the command-line half).
#
#   ARCH=amd64 VAAHANA_X86=<vaahana-x86 for FreeBSD amd64> SEVENZIP=<7za.exe> \
#       sh scripts/peregrinus-7z-vm-check.sh
#
# Needs a running amd64 guest (scripts/cloud-vm.sh up) booted on kernel.atrium
# (ARCH=amd64 sh scripts/hospes-k1-vm.sh kernel): GENERIC has no sysfil, and
# its unionfs panicked on the first app launch. VAAHANA_X86 is Vaahana's
# Windows runtime built for FreeBSD (Vaahana docs/HANDOFF.md, row "Windows
# programs on a FreeBSD x86-64 host"); SEVENZIP is 7-Zip's standalone console
# program from 7-zip.org's "7-Zip Extra" package. Neither is in this tree.
#
# The bundle is signed with a key made in the guest, installed with opifex and
# launched four times with `portcullis launch`: its entry (gate-amd64/pg7z-gate)
# turns into the runtime for add, test and extract, then checks the result and
# the jail from inside.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin peregrinus-7z 14
V="$ROOT/scripts/vssh"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
G="$ROOT/peregrinus/gate-amd64"
ID=org.atrium.peregrinus.sevenzip
: "${VAAHANA_X86:?the Windows runtime for FreeBSD amd64}" "${SEVENZIP:?7za.exe}"

check "the guest kernel has the system call filter" 0 "$("$V" 'sysctl -n security.jail.param.sysfil.mode' 2>&1 | tr -d '\r')"

set -- env   # dash passes no arguments to a sourced file
. "$ROOT/scripts/cloud-vm.sh" >/dev/null 2>&1
(cd "$G/pg7z-gate" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --release --target x86_64-unknown-freebsd >/dev/null 2>&1) \
    || gate_abort "pg7z-gate did not build"

S=$(mktemp -d)
mkdir -p "$S/b/bin" "$S/b/win" "$S/b/src"
cp "$G/pg7z-gate/target/x86_64-unknown-freebsd/release/pg7z-gate" "$S/b/bin/pg7z"
cp "$VAAHANA_X86" "$S/b/bin/vaahana-x86"
cp "$SEVENZIP" "$S/b/win/7za.exe"
chmod 644 "$S/b/win/7za.exe"
cp "$G/atrium.toml" "$S/b/"
for f in $(ls "$ROOT"/docs/spec/*.md | head -25); do cp "$f" "$S/b/src/"; done
tar -C "$S" -czf "$S/b.tgz" b
"$V" 'rm -rf /root/pg7z && mkdir -p /root/pg7z && cat > /root/pg7z/b.tgz' < "$S/b.tgz"
rm -rf "$S"

"$V" "set -e; cd /root/pg7z; tar xzf b.tgz
  test -f /root/e2e-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/e2e-key.pem
  openssl ec -in /root/e2e-key.pem -pubout -out /root/e2e-pub.pem 2>/dev/null
  mkdir -p /etc/atrium/publishers && cp /root/e2e-pub.pem /etc/atrium/publishers/e2e.pem
  openssl dgst -sha256 -sign /root/e2e-key.pem -out b/atrium.toml.sig b/atrium.toml
  opifex uninstall $ID >/dev/null 2>&1 || true
  rm -rf /root/.atrium/apps/$ID 2>/dev/null || true
  opifex install b && portcullis policy grant $ID
  mkdir -p /atrium/sockets; pkill -x portcullisd || true; sleep 1; rm -f /atrium/sockets/portcullis.sock
  daemon -f -o /root/pg7z/portcullisd.log /usr/local/bin/portcullisd --socket /atrium/sockets/portcullis.sock
  sleep 4; test -S /atrium/sockets/portcullis.sock; dmesg -c >/dev/null" > /dev/null 2>&1 \
    || gate_abort "install or portcullisd start failed in the guest"
ok "signed bundle installed with opifex, portcullisd up"

for n in 1 2 3 4; do
    "$V" "timeout 300 portcullis launch --no-prompt $ID > /root/pg7z/launch.$n 2>&1 < /dev/null; echo \"rc=\$?\" >> /root/pg7z/launch.$n" >/dev/null 2>&1
done
got() { "$V" "$1" 2>/dev/null | tr -d '\r'; }
for n in 1 2 3; do
    check "launch $n (7za.exe $(echo a t x | cut -d' ' -f$n)): Everything is Ok, exit 0" "1 rc=0" \
        "$(got "grep -c 'Everything is Ok' /root/pg7z/launch.$n; tail -1 /root/pg7z/launch.$n" | tr '\n' ' ' | sed 's/ $//')"
done
L4=$(got "cat /root/pg7z/launch.4")
has() { printf '%s\n' "$L4" | grep -c -- "$1"; }
check "25 extracted files match the sources" 1 "$(has '^ok extracted files match (0 of 25 differ)')"
check "a child process is refused inside" 1 "$(has '^ok starting a child process is refused')"
check "the runtime cannot be replaced" 1 "$(has '^ok the runtime cannot be replaced')"
check "no host password file, no /root, no other bundle" 3 "$(printf '%s\n' "$L4" | grep -c -e '^ok no host password file' -e '^ok no /root' -e "^ok no other app's bundle")"
check "no network" 1 "$(has '^ok no network')"
check "the inside checks all ran and none failed" 1 "$(has '^PEREGRINUS-7Z-DONE 0$')"
check "the signed tree did not take the app's write" 0 "$(got "ls /var/lib/atrium/apps/$ID/probe 2>/dev/null | wc -l" | tr -d ' ')"
check "launched as an app uid, not root" 1 "$(got "grep -c 'launching $ID as uid 5[0-9][0-9][0-9][0-9] ' /root/pg7z/portcullisd.log" | awk '{print ($1>0)}')"
# Positive control for the filter: the kernel logged the refusals it made.
check "the kernel logged the refused fork and socket (filter enforcing)" 2 \
    "$(got "dmesg | grep 'sysfil:.*(pg7z): denied' | grep -c -e 'syscall rfork' -e 'family inet'")"
echo "  denied calls seen by the kernel:"
got "dmesg | grep sysfil: | sed 's/jail [0-9]* pid [0-9]* //' | sort | uniq -c" | sed 's/^/    /'
gate_end
