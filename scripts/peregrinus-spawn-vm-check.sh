#!/bin/sh
# Peregrinus on x86-64: a Windows program that starts other programs
# (CreateProcess) in an enforcing jail of the `windows-spawn` class
# (peregrinus.md §10.14). Each program it starts is a new process of the
# bundle's launcher in the same jail: it seals its own trap before any Windows
# code runs, gets the command line exactly as its parent wrote it, and counts
# against the jail's process and memory limits, which this check runs into on
# purpose.
#
#   ARCH=amd64 WINSPAWN=<winspawn.exe> WINRAWSYS=<winrawsys.exe> WINHOMEAS=<winhomeas.exe> WINSOCK=<winsock.exe> WINFETCH=<winfetch.exe> \
#       HOSPES_TRAP_KO=<hospes_trap.ko> \
#       sh scripts/peregrinus-spawn-vm-check.sh [out-dir]
#
# WINSPAWN, WINRAWSYS, WINHOMEAS, WINSOCK and WINFETCH are Vaahana's test programs (tests/windows/build.sh).
#
# Needs the guest of scripts/peregrinus-window-vm-check.sh (which should pass
# first): amd64, kernel.atrium with systrap(2) and resource limits on
# (kern.racct.enable=1), this tree's jailed stack and etc/jaild.policy.toml,
# and the disposable-guest marker, because this script too puts a throwaway
# publisher key in the guest's trust list and takes it out when it ends.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin peregrinus-spawn 28
V="$ROOT/scripts/vssh"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
: "${WINSPAWN:?winspawn.exe}" "${WINRAWSYS:?winrawsys.exe}" "${WINHOMEAS:?winhomeas.exe}" "${WINSOCK:?winsock.exe}" "${WINFETCH:?winfetch.exe}" "${HOSPES_TRAP_KO:?hospes_trap.ko}"
got() { "$V" "$1" 2>/dev/null | tr -d '\r'; }
has() { printf '%s\n' "$1" | grep -c -- "$2"; }
T=x86_64-unknown-freebsd
W="${1:-${PG_WORK:-$(mktemp -d)}}"; mkdir -p "$W"
P=/var/tmp/pgsp
# A new set of app ids each run: an app's data cannot simply be removed for a rerun
# (peregrinus-7zfm-vm-check.sh says why).
IDP=org.atrium.peregrinus.sp$(date +%s)
# A web server on the host, outside the guest: its loopback is what the guest reaches at the
# test network's gateway address. FETCH_NAME is any public name; it is only looked up.
FETCH_PORT="${FETCH_PORT:-18431}"; FETCH_GW="${FETCH_GW:-10.0.2.2}"; FETCH_NAME="${FETCH_NAME:-pypi.org}"
GUEST_IP=$(got "ifconfig vtnet0 inet | awk '/inet /{print \$2; exit}'")
REACH="lookup=$FETCH_NAME get=$FETCH_GW:$FETCH_PORT/body.bin try=$GUEST_IP:22"
# name:memory limit in MiB (- = the plain windows class; +loopback = with that network capability):fixed arguments of winspawn.exe
APPS="raw:512:run winrawsys.exe
line:512:run winspawn.exe echo a|b x
home:512:run winhomeas.exe
sleep:512:run winspawn.exe sleep 15000
wait:512:run winspawn.exe sleep 15000
many:4096:many 200
leave:512:leave 2000
hog:256:hog 1024
heap:256:heap 1024
big:8192:echo
net:512+loopback:run winsock.exe
netfull:512+full:run winsock.exe
nonet:512:run winsock.exe
outfull:512+full:run winfetch.exe $REACH
outloop:512+loopback:run winfetch.exe $REACH
plain:-:run winspawn.exe sleep 10"

[ "$(got 'test -f /etc/atrium-disposable-guest && echo yes')" = yes ] \
    || gate_abort "the guest is not marked disposable (/etc/atrium-disposable-guest): this gate changes its trust list"
[ "$(got 'sysctl -n kern.racct.enable')" = 1 ] || gate_abort "the guest booted without kern.racct.enable=1: no limit can be enforced"
# Whatever happens below, the throwaway key leaves the guest's trust list.
cleanup_guest() { got "rm -f /etc/atrium/publishers/peregrinus-gate.pem; pw userdel pgperson -r; pkill -x opifexd; for j in \$(jls -h jid name | grep peregrinus_sp | cut -d\" \" -f1); do pkill -9 -j \$j; done" >/dev/null 2>&1; }
trap cleanup_guest EXIT
atleast1() { [ "$1" -ge 1 ] && echo 1 || echo 0; }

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
# A probe that joins a running jail and makes, opens or removes a shared memory name there.
cat > "$W/shmprobe.c" <<'EOF'
#include <sys/param.h>
#include <sys/jail.h>
#include <sys/mman.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
int main(int c, char **v) {
    if (c != 4 || jail_attach(atoi(v[1])) != 0) { printf("attach errno=%d\n", errno); return 2; }
    int r = strcmp(v[2], "create") == 0 ? shm_open(v[3], O_RDWR | O_CREAT | O_EXCL, 0666)
          : strcmp(v[2], "open") == 0 ? shm_open(v[3], O_RDWR, 0)
          : shm_unlink(v[3]);
    printf("%s %s\n", v[2], r >= 0 ? "ok" : strerror(errno));
    return 0;
}
EOF
"$CC_x86_64_unknown_freebsd" --target=$T --sysroot="$SYSROOT" -fuse-ld=lld -static -O1 -o "$S/shmprobe" "$W/shmprobe.c" \
    >"$W/build.log" 2>&1 || gate_abort "the shared memory probe did not build ($W/build.log)"
cp "$WINSPAWN" "$S/win/winspawn.exe"; cp "$WINRAWSYS" "$S/win/winrawsys.exe"; cp "$WINHOMEAS" "$S/win/winhomeas.exe"; cp "$WINSOCK" "$S/win/winsock.exe"; cp "$WINFETCH" "$S/win/winfetch.exe"
cp "$HOSPES_TRAP_KO" "$S/hospes_trap.ko"; cp "$ROOT/etc/jaild.policy.toml" "$S/jaild.policy.toml"
# One line per app for the guest: id suffix, pack options.
printf '%s\n' "$APPS" | while IFS=: read -r name mem args; do
    net=; case "$mem" in *+*) net="--network ${mem#*+}"; mem="${mem%%+*}";; esac
    opts=$net; [ "$mem" = - ] || opts="$opts --start-programs $mem"
    for a in $args; do opts="$opts --arg $(printf '%s' "$a" | tr '|' ' ' | sed "s/.*/'&'/")"; done
    printf '%s %s\n' "$name" "$opts"
done > "$S/apps.txt"
tar -C "$S" -czf "$W/stage.tgz" .
"$V" "rm -rf $P && mkdir -p $P && cat > $P/s.tgz" < "$W/stage.tgz"

"$V" "set -e; cd $P; tar xzf s.tgz; rm s.tgz; chmod 755 shmprobe peregrinus-pack launch opifex opifexd opifex-check opifex-fetch; chmod 644 win/*
  kldstat -q -n hospes_trap && kldunload hospes_trap; kldload ./hospes_trap.ko
  # jaild sets limits only where the machine's policy says it may (deploy-portcullis.sh keeps the
  # target's own answer); this guest's does, for the run.
  cp jaild.policy.toml /etc/atrium/jaild.policy.toml
  grep -q '^allow_rctl' /etc/atrium/jaild.policy.toml || printf '\n[resource_control]\nallow_rctl = true\n' >> /etc/atrium/jaild.policy.toml
  # The machine turns commit limits on at 200 (jaild adds swapuse:deny beside memoryuse:sigkill);
  # the Windows classes' own share in [class_commit_percent] is 100, and that is what the
  # hog check below sees. This file was just copied from the tree, so it has no value yet.
  awk '{print} /^allow_rctl/{print \"commit_percent = 200\"}' /etc/atrium/jaild.policy.toml > jp.new && cp jp.new /etc/atrium/jaild.policy.toml
  grep -c '^commit_percent = 200' /etc/atrium/jaild.policy.toml > commit.set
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
  cp rt.insula web/gate.invalid/
  while read -r name opts; do
      eval \"./peregrinus-pack app --id $IDP\$name --name \\\"Spawn \$name\\\" --launch $P/launch --target windows-x86_64 --mode cli \
          --native-lane \$opts --entrypoint guest/winspawn.exe --guest $P/win --out app-\$name --archive app-\$name.insula --sign k/platform\"
      ./opifex catalog add site app-\$name --arch amd64 --archive app-\$name.insula --url https://gate.invalid/app-\$name.insula
      cp app-\$name.insula web/gate.invalid/
  done < apps.txt
  ./opifex catalog head site --key k/catalog
  mkdir -p /etc/atrium/publishers
  openssl ec -in k/platform -pubout -out /etc/atrium/publishers/peregrinus-gate.pem 2>/dev/null
  pkill -x opifexd || true; sleep 1
  rm -rf /var/lib/atrium/apps/org.atrium.peregrinus.sp[0-9]*
  mkdir -p state /var/lib/atrium/apps
  OPIFEX_SOCKET=$P/opifex.sock OPIFEX_STATE=$P/state OPIFEX_ROOT_TOML=$P/site/root.toml OPIFEX_CHECK=$P/opifex-check \
      OPIFEX_DAILY=0 PRAECO_SOCKET=none OPIFEX_SHEET_UID=none OPIFEX_FETCH='$P/opifex-fetch --dir $P/web' \
      daemon -f -o $P/opifexd.log $P/opifexd
  i=0; while [ \$i -lt 50 ] && ! test -S $P/opifex.sock; do sleep 0.2; i=\$((i+1)); done
  OPIFEX_SOCKET=$P/opifex.sock ./opifex sync $P/site
  dmesg -c >/dev/null" > "$W/install.log" 2>&1 \
    || gate_abort "setup failed in the guest: $(tail -2 "$W/install.log" | tr '\n' ' ')"
ok "module loaded, jaild on this tree's policy, runtime and the test apps published in a signed catalog"

ask() { got "printf '%s\n' '$1' | nc -U -w 180 $P/opifex.sock"; }
install() {
    sha=$(ask "{\"op\":\"describe\",\"id\":\"$IDP$1\"}" | sed -n 's/.*"manifest_sha256":"\([0-9a-f]*\)".*/\1/p')
    ask "{\"op\":\"install_approved\",\"id\":\"$IDP$1\",\"manifest_sha256\":\"$sha\",\"for_uid\":0}" >> "$W/install.log"
}
for n in raw line home sleep wait many leave hog heap big net netfull nonet outfull outloop plain; do install $n; done
check "all sixteen installed by the package daemon" 16 "$(grep -c '"answer":"done"' "$W/install.log")"
M=$(got "cat $P/app-raw/atrium.toml"); MP=$(got "cat $P/app-plain/atrium.toml")
check "the manifest asks for the windows-spawn class with a memory limit; the plain one for windows with none" "1 1 1 0" \
    "$(has "$M" '^syscalls = "windows-spawn"') $(has "$M" '^memory = "512M"') $(has "$MP" '^syscalls = "windows"$') $(has "$MP" 'resources')"

# launch NAME [SECONDS]: run the app to its end; its output and exit code.
launch() { "$V" "timeout ${2:-120} portcullis launch $IDP$1 > $P/$1.out 2>&1 < /dev/null; echo \"rc=\$?\" >> $P/$1.out" >/dev/null 2>&1; got "cat $P/$1.out"; }

# Consent: the class is the person's to allow. (Every launch here is the ordinary one, without
# --no-prompt, which skips the question.)
R=$(launch raw)
check "before the person allows it, the launch is refused, names what is asked, and nothing runs" "0 0 0 1" \
    "$(has "$R" '^rc=0$') $(has "$R" 'rawsys') $(has "$R" 'spawn:') $(has "$R" 'Start other programs from its own folder')"
printf '%s\n' "$R" | grep -- '^ *- ' | head -3 | cut -c1-160 | sed 's/^/    /'
# Skipping the question is root's, or a person's once root has turned developer mode on; the
# daemon decides, not the command. A person without it is refused and nothing runs.
R=$(got "mv /etc/atrium/developer-mode /etc/atrium/developer-mode.pgsp 2>/dev/null
  id pgperson >/dev/null 2>&1 || pw useradd pgperson -u 1977 -m -d /home/pgperson -s /bin/sh
  su -m pgperson -c 'portcullis launch --no-prompt ${IDP}raw' < /dev/null 2>&1; echo \"rc=\$?\"
  mv /etc/atrium/developer-mode.pgsp /etc/atrium/developer-mode 2>/dev/null; id -u pgperson | sed 's/^/uid=/'")
check "a person who is not root cannot skip the question with --no-prompt: refused by the daemon, nothing runs" "1 1 0 0 0" \
    "$(has "$R" '^uid=1977$') $(has "$R" 'no-prompt needs developer mode') $(has "$R" '^rc=0$') $(has "$R" 'rawsys') $(has "$R" 'spawn:')"
for n in raw line home sleep wait many leave hog heap big net netfull nonet outfull outloop plain; do got "portcullis policy grant $IDP$n" >> "$W/install.log"; done

R=$(launch raw)
check "a started program runs, and its own system call instruction is trapped there too" "1 1 1 1" \
    "$(has "$R" 'rawsys: status c0000002') $(has "$R" '^PASS rawsys') $(has "$R" '^spawn: child exit 0$') $(has "$R" '^rc=0$')"
R=$(launch line)
check "the started program sees the command line exactly as its parent wrote it" "1 1" \
    "$(has "$R" '^line: winspawn.exe echo "a b" x$') $(has "$R" '^spawn: child exit 0$')"
# The home is shown to a Windows program as C:\Users\user (peregrinus.md §10.15), and a program
# it starts is shown the same: the child makes a file there and reads it back by that name.
R=$(launch home)
check "a started program is shown the same home as its parent, C:\\Users\\user, and its file is in the app's own data" "1 1 1 1" \
    "$(has "$R" '^profile: C:\\Users\\user$') $(has "$R" '^PASS winhomeas$') $(has "$R" '^spawn: child exit 0$') $(got "ls /root/.atrium/apps/${IDP}home/*/winhomeas.txt 2>/dev/null | wc -l" | tr -d ' ')"
# What that program is told: names only (winhomeas prints no values). Six come from portcullisd's
# clean environment for every app, the rest are the engine's fixed Windows names; the engine's
# own VAAHANA_* settings are not shown to the program. Anything else (a socket path, a token,
# a variable of the launching session) fails here.
ENV_OK=' HOME SHELL USER PATH TERM ATRIUM_APP_DATA COMPUTERNAME USERNAME NUMBER_OF_PROCESSORS PROCESSOR_REVISION PROCESSOR_LEVEL PROCESSOR_IDENTIFIER PROCESSOR_ARCHITECTURE OS PATHEXT ComSpec TMP TEMP HOMEPATH SystemDrive HOMEDRIVE PUBLIC windir SystemRoot CommonProgramFiles(x86) CommonProgramFiles ProgramW6432 ProgramFiles(x86) ProgramFiles ALLUSERSPROFILE ProgramData LOCALAPPDATA APPDATA USERPROFILE '
ENV_SEEN=$(printf '%s\n' "$R" | sed -n 's/^env: //p')
ENV_N=$(printf '%s\n' "$ENV_SEEN" | grep -c .)
ENV_BAD=$(printf '%s\n' "$ENV_SEEN" | while IFS= read -r n; do [ -n "$n" ] || continue; case "$ENV_OK" in *" $n "*) ;; *) printf '%s ' "$n";; esac; done)
echo "    environment names a started program is told: $ENV_N${ENV_BAD:+; not allowed: $ENV_BAD}"
check "a started program's environment holds only the allowed names (and is not empty)" "1 none" \
    "$([ "$ENV_N" -ge 20 ] && echo 1 || echo 0) ${ENV_BAD:-none}"

# Shared memory names are one jail's own: with two apps of this class running, a name made in one
# can be opened and removed there (the control), and neither opened nor removed from the other.
"$V" "cd $P; for a in sleep wait; do (timeout 120 portcullis launch $IDP\$a > \$a.out 2>&1 < /dev/null; echo \"rc=\$?\" >> \$a.out) >/dev/null 2>&1 & done
  sleep 9; a=\$(jls -h jid name | grep 'peregrinus_sp[0-9]*sleep' | head -1); a=\${a%% *}
  b=\$(jls -h jid name | grep 'peregrinus_sp[0-9]*wait' | head -1); b=\${b%% *}
  { echo \"jails=\$a,\$b\"; ./shmprobe \$a create /pgsp-probe; ./shmprobe \$b open /pgsp-probe | sed 's/^/other /'
    ./shmprobe \$b unlink /pgsp-probe | sed 's/^/other /'; ./shmprobe \$a open /pgsp-probe; ./shmprobe \$a unlink /pgsp-probe
    ./shmprobe \$a open /pgsp-probe | sed 's/^/after /'; } > shm.out 2>&1
  i=0; while [ \$i -lt 40 ] && [ \"\$(cat sleep.out wait.out | grep -c '^rc=')\" != 2 ]; do sleep 1; i=\$((i+1)); done" >/dev/null 2>&1
R=$(got "cat $P/shm.out")
check "a shared memory name made in one app's jail cannot be opened or removed from another's" "1 1 1 1 1 1 1" \
    "$(has "$R" '^jails=[0-9][0-9]*,[0-9][0-9]*$') $(has "$R" '^create ok$') $(has "$R" '^other open No such file or directory$') \
$(has "$R" '^other unlink No such file or directory$') $(has "$R" '^open ok$') $(has "$R" '^unlink ok$') $(has "$R" '^after open No such file or directory$')"

# While a parent waits for its child: two processes of the launcher in one jail, with the limits on it.
"$V" "cd $P; (timeout 120 portcullis launch ${IDP}sleep > sleep.out 2>&1 < /dev/null; echo \"rc=\$?\" >> sleep.out) >/dev/null 2>&1 &
  sleep 8; j=\$(jls -h jid name | grep 'peregrinus_sp[0-9]*sleep' | head -1); jid=\${j%% *}; name=\${j#* }
  echo \"mode=\$(jls -j \$jid -h sysfil.mode | tail -1)\" > sleep.jail
  ps -J \$jid -o comm= | sort | uniq -c | sed 's/^ */procs=/' >> sleep.jail
  rctl | grep \"jail:\$name:\" >> sleep.jail" >/dev/null 2>&1
J=$(got "cat $P/sleep.jail")
check "parent and child are two launcher processes in one jail, filter enforcing" "1 1" "$(has "$J" '^mode=2$') $(has "$J" '^procs=2 launch$')"
check "the jail carries the declared memory limit and the policy's process limit" "1 1" \
    "$(has "$J" ':memoryuse:sigkill=536870912$') $(has "$J" ':maxproc:deny=64$')"
i=0; while [ $i -lt 30 ] && [ "$(got "grep -c '^rc=' $P/sleep.out")" != 1 ]; do sleep 1; i=$((i+1)); done
check "the parent gets the child's exit code" "1 1" "$(got "grep -c '^spawn: child exit 3$' $P/sleep.out") $(got "grep -c '^rc=0$' $P/sleep.out")"

# The limits, reached on purpose. The guest must stay responsive while each is hit: a command
# through ssh is timed in the middle.
resp() { s=$(date +%s); [ "$(got 'echo here')" = here ] && echo $(( $(date +%s) - s )) || echo 999; }
"$V" "cd $P; (timeout 120 portcullis launch ${IDP}many > many.out 2>&1 < /dev/null; echo \"rc=\$?\" >> many.out) >/dev/null 2>&1 &" >/dev/null 2>&1
sleep 3; RT=$(resp)
i=0; while [ $i -lt 90 ] && [ "$(got "grep -c '^rc=' $P/many.out")" != 1 ]; do sleep 1; i=$((i+1)); done
R=$(got "cat $P/many.out")
N=$(printf '%s\n' "$R" | sed -n 's/^spawn: started \([0-9]*\) of 200, first error \([0-9]*\),.*/\1 \2/p')
echo "    $(printf '%s\n' "$R" | grep '^spawn: started') (guest answered in ${RT}s meanwhile)"
check "a program that starts 200 children is stopped by the process limit, told so, and ends cleanly" "1 1 1 1 1" \
    "$([ "${N%% *}" -gt 0 ] 2>/dev/null && [ "${N%% *}" -lt 64 ] && echo 1 || echo 0) $([ "${N##* }" -gt 0 ] 2>/dev/null && echo 1 || echo 0) $(has "$R" '^spawn: children ended$') $(has "$R" '^rc=0$') $([ "$RT" -le 10 ] && echo 1 || echo 0)"

# A child whose parent closes its handles and never waits (as 7-Zip's File Manager does with
# 7zG.exe) must not stay in the process table once it has ended, where it would count against
# the limit: the engine reaps such children before it starts the next one.
"$V" "cd $P; (timeout 120 portcullis launch ${IDP}leave > leave.out 2>&1 < /dev/null; echo \"rc=\$?\" >> leave.out) >/dev/null 2>&1 &" >/dev/null 2>&1
i=0; while [ $i -lt 60 ] && [ "$(got "grep -c 'started and waited for another' $P/leave.out")" != 1 ]; do sleep 1; i=$((i+1)); done
L=$(got "ps -J \$(jls -h jid name | grep 'peregrinus_sp[0-9]*leave' | head -1 | cut -d' ' -f1) -o state= -o comm=")
check "a child nobody waits for is gone from the process table by the time the next one has run" "1 1 0" \
    "$(got "grep -c '^spawn: left the child' $P/leave.out") $(printf '%s\n' "$L" | grep -c 'launch') $(printf '%s\n' "$L" | grep -c '^Z')"
i=0; while [ $i -lt 40 ] && [ "$(got "grep -c '^rc=' $P/leave.out")" != 1 ]; do sleep 1; i=$((i+1)); done

"$V" "cd $P; (timeout 120 portcullis launch ${IDP}hog > hog.out 2>&1 < /dev/null; echo \"rc=\$?\" >> hog.out) >/dev/null 2>&1 &" >/dev/null 2>&1
sleep 3; RT=$(resp)
i=0; while [ $i -lt 90 ] && [ "$(got "grep -c '^rc=' $P/hog.out")" != 1 ]; do sleep 1; i=$((i+1)); done
R=$(got "cat $P/hog.out")
HT=$(printf '%s\n' "$R" | sed -n 's/^hog: touched \([0-9]*\) MiB$/\1/p' | tail -1)
echo "    last step: ${HT:-none} MiB of 1024 asked, limit 256 (guest answered in ${RT}s meanwhile); $(printf '%s\n' "$R" | grep '^rc=')"
HN=$(printf '%s\n' "$R" | sed -n 's/^hog: no memory at \([0-9]*\) MiB, error 8$/\1/p' | tail -1)
HRULE=$(got "grep 'rctl for .*${IDP#org.atrium.peregrinus.}hog' /var/log/atrium/jaild.log | grep 'memoryuse:sigkill=256M' | grep -c 'swapuse:deny=256M'")
echo "    refused at: ${HN:-never} MiB; jaild logged both rules for the jail: ${HRULE:-0}"
# memoryuse:sigkill alone does not hold a fast program: the kernel refreshes resident memory
# about once a second (on real hardware this program took all 1024 MiB in 0.17 s, HANDOFF).
# The commit limit refuses the allocation itself, and the program sees an ordinary
# out-of-memory error. Without commit_percent in the policy this check fails: the program
# is then ended somewhere past its limit or not at all.
check "a program that asks for 1 GiB under a 256 MiB limit is refused memory at the limit, not ended later" "1 1 1 1 0 0 1" \
    "$(got "cat $P/commit.set") $([ "${HRULE:-0}" -ge 1 ] && echo 1 || echo 0) $([ "${HN:-9999}" -le 256 ] && echo 1 || echo 0) $([ "${HT:-9999}" -le 256 ] && echo 1 || echo 0) $(has "$R" '^hog: all of it$') $(has "$R" '^rc=0$') $([ "$RT" -le 10 ] && echo 1 || echo 0)"

# The program and the runtime share the jail's budget. A program refused at the very end
# of it must still leave by its own ExitProcess(4): without a spare held back for the
# runtime, most runs died in the allocator instead ("Failed assertion", another exit code).
"$V" "cd $P; rm -f hogs.out; i=0; while [ \$i -lt 5 ]; do timeout 60 portcullis launch ${IDP}hog >> hogs.out 2>&1 < /dev/null; echo \"rc=\$?\" >> hogs.out; i=\$((i+1)); done" >/dev/null 2>&1
R=$(got "cat $P/hogs.out")
echo "    five more launches: $(printf '%s\n' "$R" | grep -c '^rc=4$') left with their own exit code, $(printf '%s\n' "$R" | grep -c 'Failed assertion') died in the allocator"
check "a refused program still leaves with its own exit code, five launches of five" "5 5 5 0" \
    "$(printf '%s\n' "$R" | grep -c '^rc=') $(printf '%s\n' "$R" | grep -c '^hog: no memory at [0-9]* MiB, error 8$') $(printf '%s\n' "$R" | grep -c '^rc=4$') $(printf '%s\n' "$R" | grep -c 'Failed assertion')"
# The same through the process heap (HeapAlloc, what a C runtime's malloc ends in): those
# blocks come from the runtime's allocator for the program and are held to the spare too.
"$V" "cd $P; rm -f heaps.out; i=0; while [ \$i -lt 5 ]; do timeout 60 portcullis launch ${IDP}heap >> heaps.out 2>&1 < /dev/null; echo \"rc=\$?\" >> heaps.out; i=\$((i+1)); done" >/dev/null 2>&1
R=$(got "cat $P/heaps.out")
echo "    heap, five launches: refused at $(printf '%s\n' "$R" | sed -n 's/^heap: no memory at \([0-9]*\) MiB$/\1/p' | tr '\n' ' ')MiB; $(printf '%s\n' "$R" | grep -c '^rc=5$') left with their own exit code"
check "a program refused memory from its heap leaves with its own exit code, five launches of five" "5 5 5 0 0" \
    "$(printf '%s\n' "$R" | grep -c '^rc=') $(printf '%s\n' "$R" | sed -n 's/^heap: no memory at \([0-9]*\) MiB$/\1/p' | awk '$1 <= 256' | grep -c .) $(printf '%s\n' "$R" | grep -c '^rc=5$') $(printf '%s\n' "$R" | grep -c 'Failed assertion') $(printf '%s\n' "$R" | grep -c '^heap: all of it$')"

R=$(launch big)
check "a manifest that asks for more memory than the policy allows the class is refused, not clamped" "0 0 1" \
    "$(has "$R" '^rc=0$') $(has "$R" '^line:') $(has "$R" '4096 MiB')"
printf '%s\n' "$R" | grep -v '^rc=' | grep . | head -1 | cut -c1-160 | sed 's/^/    /'

# The network comes with the app's network grant, not with the class it names: portcullisd
# gives a Windows class's -networked variant when the manifest has a network capability, and
# jaild gives that only to a jail with a network (peregrinus.md §10.16). Vaahana's Windows
# Sockets test (TCP and UDP over the jail's own loopback, name lookups, select, events) is
# the program; it prints "all ok" and exits with its number of failures.
R=$(launch net 180); MN=$(got "cat $P/app-net/atrium.toml")
echo "    sockets test with the loopback grant: $(printf '%s\n' "$R" | grep -c '^ok ') ok, $(printf '%s\n' "$R" | grep -c '^FAIL') failed; $(printf '%s\n' "$R" | grep '^spawn: child exit')"
check "a Windows app granted the loopback network passes the sockets test" "1 1 1 1 1" \
    "$(has "$MN" '^syscalls = "windows-spawn"$') $(has "$MN" '^network = "loopback"$') $(has "$R" '^all ok$') $(has "$R" '^spawn: child exit 0$') $(has "$R" '^rc=0$')"

# The same with network = "full": a routed jail (its own stack, an address, pf between it and
# the host). The program still talks to itself over loopback; what this adds is that the
# jail's network is set up under the Windows variant's filter, which has the sockets part of
# `networked` and none of its process or module calls.
R=$(launch netfull 180)
echo "    sockets test with the full grant: $(printf '%s\n' "$R" | grep -c '^ok ') ok, $(printf '%s\n' "$R" | grep -c '^FAIL') failed; $(printf '%s\n' "$R" | grep '^spawn: child exit'); $(got "grep -c 'netfull' /var/log/atrium/jaild.log") jaild log lines"
check "a Windows app granted the full network runs in a routed jail and passes the sockets test" "1 1 1" \
    "$(has "$R" '^all ok$') $(has "$R" '^spawn: child exit 0$') $(has "$R" '^rc=0$')"

D=$(got "dmesg | grep 'sysfil:.*denied'")
check "none of the launches so far had a call refused by the filter" 0 "$(printf '%s' "$D" | grep -c denied)"
printf '%s\n' "$D" | grep . | sort | uniq -c | head -5 | sed 's/^/    /'

# The control: the same program in the plain windows class cannot start anything.
got 'dmesg -c' >/dev/null
R=$(launch plain)
D=$(got "dmesg | grep 'sysfil:.*denied'")
check "in the plain windows class the same CreateProcess fails, and the kernel logs the refused fork" "1 0 1" \
    "$(has "$R" '^spawn: could not start') $(has "$R" 'child exit') $([ "$(printf '%s' "$D" | grep -c 'fork')" -gt 0 ] && echo 1 || echo 0)"

# The control: the same sockets program without the grant has no socket to open.
got 'dmesg -c' >/dev/null
R=$(launch nonet 180)
D=$(got "dmesg | grep 'sysfil:.*denied'")
echo "    sockets test without the grant: $(printf '%s\n' "$R" | grep -c '^ok ') ok, $(printf '%s\n' "$R" | grep -c '^FAIL') failed; $(printf '%s\n' "$R" | grep '^spawn: child exit')"
check "without a network grant the same program gets no socket, and the kernel logs the refusal" "0 0 1 1" \
    "$(has "$R" '^all ok$') $(has "$R" '^spawn: child exit 0$') $(has "$R" '^spawn: child exit') $([ "$(printf '%s' "$D" | grep -c denied)" -gt 0 ] && echo 1 || echo 0)"
printf '%s\n' "$D" | grep . | sort | uniq -c | head -3 | sed 's/^/    /'

# Outside the machine: the same program and steps with the full network and with loopback only.
# The body is fresh random bytes, so its sum can only come from this server on this run.
mkdir -p "$W/web"; head -c 300000 /dev/urandom > "$W/web/body.bin"
SUM=$(python3 -I -c 'import sys
h = 2166136261
for b in open(sys.argv[1], "rb").read(): h = ((h ^ b) * 16777619) & 0xffffffff
print("%x" % h)' "$W/web/body.bin")
python3 -I -m http.server "$FETCH_PORT" --bind 127.0.0.1 --directory "$W/web" >"$W/web.log" 2>&1 & WEB=$!
trap 'kill $WEB 2>/dev/null; cleanup_guest' EXIT
sleep 1
check "controls: the guest itself reaches the server outside and its own sshd" "1 1" \
    "$(got "fetch -qo - http://$FETCH_GW:$FETCH_PORT/body.bin | wc -c" | grep -c '300000') $(got "nc -z -w 3 $GUEST_IP 22 && echo open" | grep -c open)"
N0=$(grep -c 'GET /body.bin' "$W/web.log")
R=$(launch outfull 180); N1=$(grep -c 'GET /body.bin' "$W/web.log")
printf '%s\n' "$R" | grep -E '^(lookup|address|get|try)' | sed 's/^/    full: /'
check "with the full network a Windows app looks a name up and downloads from outside the machine, but cannot reach the machine it runs on" "1 1 1 1 1 1" \
    "$(has "$R" "^lookup $FETCH_NAME ok$") $(atleast1 "$(has "$R" '^address ')") $(has "$R" "^get 200 300000 $SUM$") $(has "$R" "^try $GUEST_IP:22 silent$") $(has "$R" '^spawn: child exit 0$') $((N1 - N0))"
R=$(launch outloop 180); N2=$(grep -c 'GET /body.bin' "$W/web.log")
printf '%s\n' "$R" | grep -E '^(lookup|address|get|try)' | sed 's/^/    loopback: /'
check "with loopback only the same steps reach nothing, and the server sees no request" "0 0 1 1 0" \
    "$(has "$R" "^lookup $FETCH_NAME ok$") $(has "$R" '^get 200') $(has "$R" "^try $GUEST_IP:22 error 10051$") $(has "$R" '^spawn: child exit 2$') $((N2 - N1))"
kill $WEB 2>/dev/null

check "the throwaway key is out of the guest's trust list" 0 "$(got 'rm -f /etc/atrium/publishers/peregrinus-gate.pem; ls /etc/atrium/publishers | grep -c peregrinus-gate')"
gate_end
