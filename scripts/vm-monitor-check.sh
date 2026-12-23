#!/bin/sh
# vm-monitor-check.sh: System Monitor's whole path (docs/spec/system-monitor.md
# §6, §9-§10) on the cloud amd64 Vaahana VM with the Atrium stack, as
# vm-clock-alarm-check.sh runs:
#
#   VMDIR=~/atrium-vm-amd64-apps ARCH=amd64 VAAHANA_EXTRA="--xhci" sh scripts/cloud-vm.sh up
#   sh scripts/vm-automount-check.sh       # once per VM disk: users, jclient
#   sh scripts/vm-monitor-check.sh [out-dir]
#   sh scripts/cloud-vm.sh down
#
# Monitor is installed signed and granted by the system (monitor-bundle.sh);
# Clock is installed by alice as the app it watches. Both are launched by
# portcullisd into jails of their own, on a headless frescod with forum-wm
# tiling them. Checks:
#   - `portcullis apps` as alice (an Own viewer, Personal) lists Clock with
#     CPU and memory, coarse (64 KiB steps, whole minutes), the counters
#     this build doesn't read as null, never 0; its memory agrees with ps;
#   - Clock's own uid asking Usage is refused, and portcullisd says so;
#   - from alice's shell, quitting Clock (it has a window) and Force Quit
#     are refused, and Clock still runs;
#   - `portcullis stats --json`: one value per core, memory, load and uptime,
#     and null (not 0) for what this VM has none of (a battery);
#   - Monitor runs as its own uid in its own jail and Usage answers it (no
#     refusal); its window is drawn (screenshot);
#   - in Monitor, Shift+Delete asks first and Escape quits nothing; Delete
#     on Clock's row quits Clock with the key's press, and portcullisd
#     says Monitor quit it (Delete asks, Enter on the band confirms);
#   - with Monitor's system grant revoked, Usage refuses Monitor;
#   - no panic.
# The host needs python3 with Pillow. Screenshots and logs land in out-dir. Ends "monitor: N ok, M failed"
# (scripts/lib/gate.sh).
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/scratch/monitor}
export ARCH=amd64
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
K="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
V() { VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" "$@"; }
get() { scp -q $K -P 2222 "root@localhost:$1" "$2"; }
. "$ROOT/scripts/lib/gate.sh"
gate_begin monitor 25
T=/tmp/mon
PLOG=/var/log/atrium/portcullisd-monitor.log
logs() {
    for f in frescod.log wm.log clock.log monitor.log; do get $T/$f "$OUT/$f" 2>/dev/null; done
    get $PLOG "$OUT/portcullisd.log" 2>/dev/null
}
die() { logs; gate_abort "$1"; }
mkdir -p "$OUT"
rm -f "$OUT"/*.png

python3 -c 'import PIL' 2>/dev/null || die "the host needs python3 with Pillow"
V 'test -x /root/am/atrium-portcullisd-jclient && id alice >/dev/null' || die "run vm-automount-check.sh first"
V 'pgrep -qf atrium-jaild || service atrium-jaild start; sleep 2; pgrep -qf atrium-jaild' >/dev/null 2>&1 || die "jaild is not running"
V "pkill -x atrium-monitor; pkill -x atrium-clock; pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; sleep 2; true"

echo "=== cross-build"
xb() { (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || die "build of $1"; }
xb frescod "--bin frescod"
xb forum-wm "--bin forum-wm"
xb forum-ctl "--bin forum-ctl"
xb atrium-monitor "--bin atrium-monitor"
xb atrium-clock "--bin atrium-clock --bin clock"
xb portcullis "-p portcullisd -p portcullis-cli -p opifex --bin portcullisd --bin portcullis --bin opifex"

echo "=== copy and set up"
B=/var/tmp/mon
V "rm -rf $B; mkdir -p $B; chmod 755 $B"
for b in "frescod/target/$TARGET/release/frescod" "forum-wm/target/$TARGET/release/forum-wm" "forum-ctl/target/$TARGET/release/forum-ctl" \
         "atrium-monitor/target/$TARGET/release/atrium-monitor" "scripts/monitor-bundle.sh" \
         "atrium-clock/target/$TARGET/release/atrium-clock" "atrium-clock/target/$TARGET/release/clock" "scripts/clock-bundle.sh" \
         "portcullis/target/$TARGET/release/portcullisd" "portcullis/target/$TARGET/release/portcullis" "portcullis/target/$TARGET/release/opifex"; do
    scp -q $K -P 2222 "$ROOT/$b" root@localhost:$B/ || die "copy $b"
    [ "$(sha256sum "$ROOT/$b" | cut -d' ' -f1)" = "$(V "sha256 -q $B/$(basename $b)")" ] || die "$(basename $b) arrived damaged"
done
scp -q $K -P 2222 "$ROOT/atrium-monitor/atrium.toml" root@localhost:$B/monitor.toml || die "copy Monitor's manifest"
scp -q $K -P 2222 "$ROOT/atrium-clock/atrium.toml" root@localhost:$B/clock.toml || die "copy Clock's manifest"
V "mkdir -p /usr/local/share/fonts/ibm-plex"
for f in "$ROOT"/fonts/ibm-plex/*.ttf "$ROOT"/fonts/phosphor/*.ttf; do
  V "test -f /usr/local/share/fonts/ibm-plex/$(basename "$f")" || scp -q $K -P 2222 "$f" root@localhost:/usr/local/share/fonts/ibm-plex/
done
REG=/var/run/atrium/app-registry
PSOCK=/atrium/sockets/portcullis/portcullis.sock
V 'sh -s' <<EOS
set -e
install -m 0755 $B/portcullisd /usr/local/bin/portcullisd
install -m 0755 $B/portcullis /usr/local/bin/portcullis
install -m 0755 $B/opifex /usr/local/bin/opifex
mkdir -p /var/run/atrium /var/log/atrium /etc/atrium/publishers
touch $REG
test -f /root/mon-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/mon-key.pem
openssl ec -in /root/mon-key.pem -pubout -out /etc/atrium/publishers/mon-gate.pem 2>/dev/null
for a in org.atrium.monitor org.atrium.clock; do opifex uninstall \$a >/dev/null 2>&1 || true; done
cd $B
sh monitor-bundle.sh $B/atrium-monitor $B/monitor.toml /root/mon-key.pem /usr/local/bin/opifex >/dev/null
sh clock-bundle.sh $B/atrium-clock $B/clock $B/clock.toml /root/mon-key.pem /usr/local/bin/opifex >/dev/null
install -d -o alice -m 0700 /var/db/atrium/alice; chown alice /var/db/atrium/alice
chown alice /var/db/atrium/alice/policy.toml 2>/dev/null || true
su -m alice -c 'portcullis policy grant org.atrium.clock' >/dev/null
rm -rf $T; mkdir -p $T; chmod 777 $T
# Every app jail mounts forum-wm's status-item directory, and Clock's its
# alarm socket's (no praecod here: Clock waits for it).
install -d -m 0755 /atrium/sockets/forum-status /atrium/sockets/praeco-alarm
mkdir -p /atrium/sockets/portcullis; rm -f $PSOCK
mkdir -p /atrium/sockets/fresco; chmod 755 /atrium/sockets/fresco; rm -f /atrium/sockets/fresco/fresco.sock
printf 'alice\n' > /atrium/sockets/ostiarius/active-session; : > /atrium/sockets/ostiarius/session-locked
EOS
[ $? = 0 ] || die "setup: $(V "tail -3 $PLOG 2>/dev/null")"
V "grep -q '^\[grants\.\"org\.atrium\.monitor\"\]' /etc/atrium/policy.toml" && ok "Monitor installed, signed, granted by the system" \
    || die "no system grant for Monitor: $(V "grep -A3 monitor /etc/atrium/policy.toml" | tr '\n' ';')"

echo "=== frescod, forum-wm, portcullisd"
V "cd $T && env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG=$T/screen FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK=$T/wm.sock \
   FRESCOD_INPUT_SOCK=$T/inject.sock FRESCOD_ACTIVATION_SOCK=$T/activation.sock FRESCOD_DEV_CAPS=all \
   FRESCOD_INJECT_ACTIVATION=1 FRESCOD_ACTIVATION_UIDS=0 \
   daemon -f -o $T/frescod.log $B/frescod </dev/null"
i=0; while [ $i -lt 60 ] && ! V "test -S /atrium/sockets/fresco/fresco.sock"; do sleep 2; i=$((i+1)); done
V "chmod 666 $T/*.sock /atrium/sockets/fresco/fresco.sock" || die "frescod: $(V "tail -3 $T/frescod.log" | tr '\n' ';')"
WENV="FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock FRESCO_WM_SOCKET=$T/wm.sock FORUM_CTL_SOCKET=$T/ctl.sock"
V "cd $T && env $WENV daemon -f -o $T/wm.log $B/forum-wm </dev/null"
i=0; while [ $i -lt 20 ] && ! V "test -S $T/ctl.sock"; do sleep 1; i=$((i+1)); done
V "test -S $T/ctl.sock" || die "forum-wm: $(V "tail -3 $T/wm.log" | tr '\n' ';')"
V ": > $PLOG; PORTCULLISD_FRESCO_ACTIVATION=$T/activation.sock daemon -f -o $PLOG /usr/local/bin/portcullisd --socket $PSOCK; sleep 3; test -S $PSOCK" || die "portcullisd: $(V "tail -3 $PLOG")"
surfs() { V "env FORUM_CTL_SOCKET=$T/ctl.sock $B/forum-ctl surfaces" 2>/dev/null | sed 's/^\*/ /' | awk '$2 == "Document"'; }
geom() { echo "$1" | awk '{print $4}' | tr 'x+' '  '; }   # -> W H X Y
focus_line() { id=$(echo "$1" | awk '{print $1}'); [ -n "$id" ] && V "env FORUM_CTL_SOCKET=$T/ctl.sock $B/forum-ctl focus $id" >/dev/null; sleep 2; }
inj() { V "printf '%s\n' $(printf "'%s' " "$@") | nc -w 3 -N -U $T/inject.sock" >/dev/null; }
press() { inj "MOVE $1 $2" "BTN 1 1" "BTN 1 0"; sleep ${GAP:-4}; }
key() { inj "KEY $1 1 ${2:-0}" "KEY $1 0 ${2:-0}"; sleep ${GAP:-4}; }
shot() { sleep ${1:-4}; rm -f "$OUT/$2.png"; f=$(V "ls -t $T/screen*.png 2>/dev/null | head -1"); [ -n "$f" ] && get "$f" "$OUT/$2.png" 2>/dev/null; [ -s "$OUT/$2.png" ] && echo "  screenshot $2.png" || echo "  (no screenshot for $2)"; }
logwait() { # file pattern [secs]
    i=0; while [ $i -lt ${3:-30} ] && ! V "grep -q -- '$2' $1"; do sleep 2; i=$((i+2)); done
    V "grep -q -- '$2' $1"
}
launch() { # app-id process log
    V "daemon -f -o $T/$3 su -m alice -c 'portcullis launch $1' </dev/null"
    i=0; while [ $i -lt 60 ] && ! V "pgrep -x $2 >/dev/null"; do sleep 2; i=$((i+2)); done
    V "pgrep -x $2 | head -1"
}

echo "=== Clock, the app watched"
CPID=$(launch org.atrium.clock atrium-clock clock.log)
[ -n "$CPID" ] || die "no Clock: $(V "tail -3 $T/clock.log; grep -iE 'refus|error' $PLOG | tail -3" | tr '\n' ';')"
CU=$(V "ps -o uid= -p $CPID" | tr -d ' ')
CN=$(V "id -nu $CU")
ALICE=$(V "id -u alice")
sleep 6
AS() { V "su -m alice -c 'portcullis apps $*'" 2>&1; }
J=$(AS --json)
echo "$J" | head -c 600; echo
row() { echo "$J" | tr '{' '\n' | grep '"app_id":"org.atrium.clock"'; }
field() { row | sed -n "s/.*\"$1\":\([^,}]*\).*/\1/p"; }
[ -n "$(row)" ] && ok "portcullis apps, as alice, lists Clock" || bad "no Clock in: $J"
check "Clock is Personal (persona null)" null "$(field persona)"
check "and has a window" true "$(field windowed)"
CPUNS=$(field cpu_ns); MEM=$(field memory_bytes); RUNS=$(field running_secs)
case "$CPUNS:$MEM" in *null*|:*|*:) bad "CPU time [$CPUNS], memory [$MEM]" ;; *) ok "with CPU time ($CPUNS ns) and memory ($MEM bytes)" ;; esac
check "memory in 64 KiB steps for an Own viewer" 0 "$(( ${MEM:-1} % 65536 ))"
check "running time in whole minutes" 0 "$(( ${RUNS:-1} % 60 ))"
check "what this build doesn't count is null, not 0" "null null null null null" "$(echo $(field swap_bytes) $(field read_bytes) $(field write_bytes) $(field net_rx) $(field net_tx))"
# ps's resident size of Clock's uid, the same counter, within a quarter.
PSMEM=$(V "ps -o rss= -U $CU" | awk '{s += $1} END {print s * 1024}')
[ "$(echo "$MEM $PSMEM" | awk '{d = $1 - $2; if (d < 0) d = -d; print ($2 > 0 && d * 4 <= $2)}')" = 1 ] \
    && ok "its memory agrees with ps ($MEM vs $PSMEM)" || bad "memory: Usage $MEM, ps $PSMEM"
CI=$(echo "$J" | tr '{' '\n' | grep '"app_id":"org.atrium.clock"' | sed -n 's/.*"instance":"\([0-9a-f]*\)".*/\1/p')

echo "=== who may ask, and quit"
r0=$(V "grep -c 'Usage REFUSED to uid $CU:' $PLOG" | tr -d ' ')
V "su -m $CN -c 'portcullis apps'" >/dev/null 2>&1
check "Clock's own uid is refused Usage, and portcullisd says so" $(( r0 + 1 )) "$(V "grep -c 'Usage REFUSED to uid $CU:' $PLOG" | tr -d ' ')"
Q=$(AS quit $CI)
echo "$Q" | grep -qi 'window' && ok "from alice's shell, Clock (a window) isn't quit ($Q)" || bad "quit from a shell: [$Q]"
Q=$(AS quit $CI --force)
echo "$Q" | grep -qE 'force quit only from System Monitor|has a window: quit it there' && V "pgrep -x atrium-clock >/dev/null" && ok "nor force quit ($Q)" || bad "force quit from a shell: [$Q]"
check "Clock still runs" "$CPID" "$(V "pgrep -x atrium-clock | head -1")"
S=$(V "su -m alice -c 'portcullis stats --json'" 2>&1)
echo "  $S" | head -c 400; echo
NC=$(V "sysctl -n hw.ncpu")
check "stats: one value per core" "$NC" "$(echo "$S" | sed -n 's/.*"cores":\[\([^]]*\)\].*/\1/p' | tr ',' '\n' | grep -c .)"
echo "$S" | grep -qE '"memory_bytes":[1-9][0-9]*,' && echo "$S" | grep -qE '"uptime_secs":[1-9]' && echo "$S" | grep -q '"load":\[' \
    && ok "stats: memory, uptime and load" || bad "stats: $S"
check "stats: no battery here is null, not 0" null "$(echo "$S" | sed -n 's/.*"battery":\([^,}]*\).*/\1/p')"

echo "=== Monitor"
MPID=$(launch org.atrium.monitor atrium-monitor monitor.log)
[ -n "$MPID" ] || die "no Monitor: $(V "tail -3 $T/monitor.log; grep -iE 'refus|error' $PLOG | tail -3" | tr '\n' ';')"
MU=$(V "ps -o uid= -p $MPID" | tr -d ' ')
MJ=$(V "ps -o jid= -p $MPID" | tr -d ' ')
CJ=$(V "ps -o jid= -p $CPID" | tr -d ' ')
case "$MU:$MJ" in :*|0:*|$ALICE:*|*:0|*:|*:$CJ) bad "Monitor runs as uid [$MU] in jail [$MJ] (Clock's is $CJ)" ;; *) ok "Monitor in a jail of its own ($MJ) as its own uid ($MU)" ;; esac
sleep 6
shot 4 monitor-0-window
ML=$(surfs | sort -n -k1 | tail -1)
set -- $(geom "$ML")
[ -n "${4:-}" ] || die "no Monitor window: $(surfs | tr '\n' ';')"
MX=$3; MY=$4
# Offsets are Pergola points; the output's scale turns them into pixels.
SCALE=$(V "grep -o 'at scale [0-9]*' $T/frescod.log | tail -1 | awk '{print \$3}'"); SCALE=${SCALE:-1000}
px() { echo $(( $1 * SCALE / 1000 )); }
focus_line "$ML"
# Sort by App (its heading, under the 38 high header): Clock comes before
# System Monitor. Then Clock's row, the first under the 30 high heading row.
press $(( MX + $(px 60) )) $(( MY + $(px 53) ))
press $(( MX + $(px 60) )) $(( MY + $(px 82) ))
shot 3 monitor-1-clock-chosen
key 0x4C 2                                   # Shift+Delete: Force Quit asks
shot 2 monitor-2-asks
# The band (40 high under the 38 high header) shows only with a row
# chosen: the row click landed. Compared over the heading row's place,
# which nothing else changes (the rows' numbers change every second).
BAND=$(python3 -I - "$OUT/monitor-1-clock-chosen.png" "$OUT/monitor-2-asks.png" $MX $(( MY + $(px 40) )) $(( MX + $(px 400) )) $(( MY + $(px 66) )) <<'PY' 2>&1
import sys
from PIL import Image, ImageChops
a, b = (Image.open(f).convert("RGB") for f in sys.argv[1:3])
box = tuple(int(v) for v in sys.argv[3:7])
print("yes" if ImageChops.difference(a.crop(box), b.crop(box)).convert("L").point(lambda v: 255 if v > 24 else 0).getbbox() else "no")
PY
)
check "Shift+Delete on the chosen row asks first (the band shows)" yes "$BAND"
key 0x29                                     # Escape
sleep 2
check "Shift+Delete then Escape quits nothing" "$CPID" "$(V "pgrep -x atrium-clock | head -1")"
key 0x4C                                     # Delete: Quit asks (a shortcut's press approves nothing)
key 0x28                                     # Enter on the band: its press quits
logwait $PLOG "quit org.atrium.clock (personal) for uid $MU" 20 && ok "Delete, then Enter on the band: portcullisd says Monitor quit Clock" \
    || bad "no quit: $(V "grep -E 'QuitApp|quit' $PLOG | tail -3" | tr '\n' ';')"
i=0; while [ $i -lt 10 ] && V "pgrep -x atrium-clock >/dev/null"; do sleep 1; i=$((i+1)); done
check "and Clock has ended" "" "$(V "pgrep -x atrium-clock")"
# The quit is the positive control: Monitor could only name Clock's
# instance from a Usage answer.
check "Usage answered Monitor and never refused it" "1 0" "$(V "grep -c 'quit org.atrium.clock (personal) for uid $MU' $PLOG; grep -c 'Usage REFUSED to uid $MU:' $PLOG" | tr -d ' ' | tr '\n' ' ' | sed 's/ $//')"
check "Monitor didn't quit itself" "$MPID" "$(V "pgrep -x atrium-monitor | head -1")"
shot 4 monitor-3-after-quit

echo "=== without the system grant"
V "portcullis policy revoke --system org.atrium.monitor" >/dev/null 2>&1
logwait $PLOG "Usage REFUSED to uid $MU:" 10 && ok "with its grant revoked, Usage refuses Monitor" || bad "after revoke: $(V "grep -E 'uid $MU' $PLOG | tail -3" | tr '\n' ';')"
shot 3 monitor-4-refused

echo "=== after"
n=$(V "grep -c panicked $PLOG $T/frescod.log $T/wm.log $T/monitor.log | awk -F: '{s+=\$2} END {print s}'" | tr -d ' ')
[ "$n" = 0 ] && ok "no panic" || bad "panics: $(V "grep -h panicked $PLOG $T/frescod.log $T/monitor.log | head -3")"
logs

echo "=== clean up"
V "pkill -x atrium-monitor; pkill -x atrium-clock; sleep 2; pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; true"
gate_end
