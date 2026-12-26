#!/bin/sh
# Peregrinus on x86-64: a raw system call from a Windows program's own code is
# refused inside an app jail of the `windows` class (peregrinus.md §10.11,
# step R2).
#
#   ARCH=amd64 VAAHANA_X86=<vaahana-x86 for FreeBSD amd64> WINRAWSYS=<winrawsys.exe> \
#       HOSPES_TRAP_KO=<hospes_trap.ko> sh scripts/peregrinus-rawsys-vm-check.sh
#
# Needs a running amd64 guest on a kernel.atrium that has systrap(2)
# (ARCH=amd64 sh scripts/hospes-k1-vm.sh kernel). VAAHANA_X86 and WINRAWSYS
# come from Vaahana (docs/HANDOFF.md, row "Windows programs on a FreeBSD
# x86-64 host"; tests/windows/winrawsys.c); HOSPES_TRAP_KO from
# scripts/hospes-kmod.sh. It installs this tree's etc/jaild.policy.toml in the
# guest and restarts jaild.
#
# Two bundles with the same files: one asks for `syscalls = "windows"`, the
# other for nothing (the `app` class). The entry (gate-amd64/pgraw-gate)
# requires the trap, so the second must refuse to start: that difference is
# the control for the first.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin peregrinus-rawsys 11
V="$ROOT/scripts/vssh"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
G="$ROOT/peregrinus/gate-amd64"
: "${VAAHANA_X86:?the Windows runtime for FreeBSD amd64}" "${WINRAWSYS:?winrawsys.exe}" "${HOSPES_TRAP_KO:?hospes_trap.ko}"
got() { "$V" "$1" 2>/dev/null | tr -d '\r'; }

set -- env   # dash passes no arguments to a sourced file
. "$ROOT/scripts/cloud-vm.sh" >/dev/null 2>&1
(cd "$G/pgraw-gate" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --release --target x86_64-unknown-freebsd >/dev/null 2>&1) \
    || gate_abort "pgraw-gate did not build"

S=$(mktemp -d)
for b in win app; do
    mkdir -p "$S/$b/bin" "$S/$b/win"
    cp "$G/pgraw-gate/target/x86_64-unknown-freebsd/release/pgraw-gate" "$S/$b/bin/pgraw"
    cp "$VAAHANA_X86" "$S/$b/bin/vaahana-x86"
    cp "$WINRAWSYS" "$S/$b/win/winrawsys.exe"; chmod 644 "$S/$b/win/winrawsys.exe"
    class=""; [ $b = win ] && class='syscalls = "windows"'
    printf '[app]\nid = "org.atrium.peregrinus.rawsys-%s"\nname = "Raw call (%s)"\nversion = "1.0.0"\nentry = "bin/pgraw"\ncommands = ["bin/vaahana-x86"]\n\n[capabilities]\nnetwork = "none"\n%s\n\n[resources]\nmemory = "512M"\ncpu = 100\n' \
        "$b" "$b" "$class" > "$S/$b/atrium.toml"
done
cp "$HOSPES_TRAP_KO" "$S/hospes_trap.ko"
cp "$ROOT/etc/jaild.policy.toml" "$S/jaild.policy.toml"
tar -C "$S" -czf "$S/r.tgz" win app hospes_trap.ko jaild.policy.toml
"$V" 'rm -rf /root/pgraw && mkdir -p /root/pgraw && cat > /root/pgraw/r.tgz' < "$S/r.tgz"
rm -rf "$S"

"$V" "set -e; cd /root/pgraw; tar xzf r.tgz
  test -f /root/e2e-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/e2e-key.pem
  openssl ec -in /root/e2e-key.pem -pubout -out /root/e2e-pub.pem 2>/dev/null
  mkdir -p /etc/atrium/publishers && cp /root/e2e-pub.pem /etc/atrium/publishers/e2e.pem
  cp jaild.policy.toml /etc/atrium/jaild.policy.toml; service atrium-jaild restart >/dev/null 2>&1; sleep 3
  kldstat -q -n hospes_trap && kldunload hospes_trap; kldload ./hospes_trap.ko
  for b in win app; do
    id=org.atrium.peregrinus.rawsys-\$b
    openssl dgst -sha256 -sign /root/e2e-key.pem -out \$b/atrium.toml.sig \$b/atrium.toml
    opifex uninstall \$id >/dev/null 2>&1 || true
    opifex install \$b && portcullis policy grant \$id
  done
  mkdir -p /atrium/sockets; pkill -x portcullisd || true; sleep 1; rm -f /atrium/sockets/portcullis.sock
  daemon -f -o /root/pgraw/portcullisd.log /usr/local/bin/portcullisd --socket /atrium/sockets/portcullis.sock
  sleep 4; test -S /atrium/sockets/portcullis.sock; dmesg -c >/dev/null" > /tmp/pgraw-install.log 2>&1 \
    || gate_abort "install failed in the guest: $(tail -2 /tmp/pgraw-install.log | tr '\n' ' ')"
ok "policy with the windows classes installed, module loaded, two signed bundles installed"
check "jaild runs with the new policy" 1 "$(got 'service atrium-jaild status | grep -c "is running"')"

launch() { "$V" "timeout 300 portcullis launch --no-prompt org.atrium.peregrinus.rawsys-$1 > /root/pgraw/$2 2>&1 < /dev/null; echo \"rc=\$?\" >> /root/pgraw/$2" >/dev/null 2>&1; got "cat /root/pgraw/$2"; }
has() { printf '%s\n' "$1" | grep -c -- "$2"; }

W=$(launch win w1)
check "windows class: the raw call is refused with STATUS_NOT_IMPLEMENTED" 1 "$(has "$W" '^rawsys: status c0000002')"
check "windows class: the program carries on and exits 0" "1 1" "$(has "$W" '^PASS rawsys') $(has "$W" '^rc=0$')"
check "the overlay question is answered" 1 "$(has "$W" '^note overlay: ')"
printf '%s\n' "$W" | grep '^note overlay' | sed 's/^/    /'

A=$(launch app a1)
check "app class: the runtime finds no trap call and refuses to start" "1 1" "$(has "$A" 'has no system call trap') $(has "$A" '^rc=126$')"
check "app class: no Windows code ran" 0 "$(has "$A" '^rawsys:')"
check "app class: the kernel logged the refused systrap" 1 "$(got "dmesg | grep -c 'sysfil:.*denied syscall systrap'" | awk '{print ($1>0)}')"
check "windows class: the kernel logged no refused systrap for it" 0 "$(got "dmesg | grep 'denied syscall systrap' | grep -c -v vaahana" )"

got 'kldunload hospes_trap' >/dev/null
U=$(launch win w2)
check "module unloaded: the windows bundle refuses to start" "1 1 0" "$(has "$U" 'has no system call trap') $(has "$U" '^rc=126$') $(has "$U" '^rawsys:')"
got 'kldload /root/pgraw/hospes_trap.ko' >/dev/null
W2=$(launch win w3)
check "module loaded again: refused again, exit 0" "1 1" "$(has "$W2" '^rawsys: status c0000002') $(has "$W2" '^rc=0$')"
gate_end
