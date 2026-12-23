#!/bin/sh
# vm-screenshot-check.sh: Screenshot's whole path (docs/spec/screenshot.md
# §3.2, §10 S1-S3) on the cloud amd64 Vaahana guest with the Atrium stack,
# as vm-clock-alarm-check.sh runs:
#
#   VMDIR=~/atrium-vm-amd64-apps ARCH=amd64 VAAHANA_EXTRA="--xhci" sh scripts/cloud-vm.sh up
#   sh scripts/vm-automount-check.sh       # once per VM disk: users, jclient
#   sh scripts/vm-screenshot-check.sh [out-dir]
#   sh scripts/cloud-vm.sh down
#
# Screenshot is installed signed and granted by the system
# (screenshot-bundle.sh); Clock, installed as in the Clock check, is an app
# with a window and no screen-capture grant. forum-wm runs as a session uid
# of alice's that the launch registry names org.atrium.forum-wm, and
# frescod knows it as Forum. Checks:
#   - Clock's jail has no forum-capture socket (it holds no screen-capture);
#   - Print Screen: forum-wm takes the screen, portcullisd hands it to
#     alice's Screenshot, which starts in its own jail and takes in a
#     picture the screen's size;
#   - Alt+Print Screen with Clock focused: a picture of Clock's window size;
#   - Shift+Print Screen: the overlay; a press on Take right away, with the
#     pointer already there, takes nothing; leaving and coming back onto
#     Take after half a second, a press takes the picture; Cancel closes;
#   - with Screenshot's system grant gone, portcullisd refuses the picture;
#   - no panic in frescod, forum-wm, portcullisd or the apps.
# Screenshots and logs land in out-dir. Ends "screenshot: N ok, M failed" (scripts/lib/gate.sh).
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/scratch/screenshot}
export ARCH=amd64
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
K="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
V() { VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" "$@"; }
get() { scp -q $K -P 2222 "root@localhost:$1" "$2"; }
. "$ROOT/scripts/lib/gate.sh"
gate_begin screenshot 17
T=/tmp/ss
PLOG=/var/log/atrium/portcullisd-screenshot.log
WLOG=$T/wm.log
logs() {
    for f in frescod.log wm.log launch.log; do get $T/$f "$OUT/$f" 2>/dev/null; done
    get $PLOG "$OUT/portcullisd.log" 2>/dev/null
}
die() { logs; gate_abort "$1"; }
mkdir -p "$OUT"
rm -f "$OUT"/*.png

python3 -c 'import PIL' 2>/dev/null || die "the host needs python3 with Pillow"
V 'test -x /root/am/atrium-portcullisd-jclient && id alice >/dev/null' || die "run vm-automount-check.sh first"
V 'pgrep -qf atrium-jaild || service atrium-jaild start; sleep 2; pgrep -qf atrium-jaild' >/dev/null 2>&1 || die "jaild is not running"
V "pkill -x atrium-screenshot; pkill -x atrium-clock; pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; sleep 2; true"

echo "=== cross-build"
xb() { (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || die "build of $1"; }
xb frescod "--bin frescod"
xb forum-wm "--bin forum-wm"
xb forum-ctl "--bin forum-ctl"
xb atrium-screenshot "--bin atrium-screenshot"
xb atrium-clock "--bin atrium-clock --bin clock"
xb portcullis "-p portcullisd -p portcullis-cli -p opifex --bin portcullisd --bin portcullis --bin opifex"

echo "=== copy and set up"
B=/var/tmp/ss
V "rm -rf $B; mkdir -p $B/ss $B/clk; chmod -R 755 $B"
put() { # file dir
    scp -q $K -P 2222 "$ROOT/$1" root@localhost:$2/ || die "copy $1"
    [ "$(sha256sum "$ROOT/$1" | cut -d' ' -f1)" = "$(V "sha256 -q $2/$(basename $1)")" ] || die "$(basename $1) arrived damaged"
}
for b in "frescod/target/$TARGET/release/frescod" "forum-wm/target/$TARGET/release/forum-wm" "forum-ctl/target/$TARGET/release/forum-ctl" \
         "portcullis/target/$TARGET/release/portcullisd" "portcullis/target/$TARGET/release/portcullis" "portcullis/target/$TARGET/release/opifex" \
         "scripts/screenshot-bundle.sh" "scripts/clock-bundle.sh" "atrium-clock/target/$TARGET/release/atrium-clock" "atrium-clock/target/$TARGET/release/clock"; do
    put "$b" $B
done
# Two manifests named atrium.toml: one folder each.
put "atrium-screenshot/target/$TARGET/release/atrium-screenshot" $B/ss
put "atrium-screenshot/atrium.toml" $B/ss
put "atrium-clock/atrium.toml" $B/clk
V "mkdir -p /usr/local/share/fonts/ibm-plex"
for f in "$ROOT"/fonts/ibm-plex/*.ttf "$ROOT"/fonts/phosphor/*.ttf; do
  V "test -f /usr/local/share/fonts/ibm-plex/$(basename "$f")" || scp -q $K -P 2222 "$f" root@localhost:/usr/local/share/fonts/ibm-plex/
done
REG=/var/run/atrium/app-registry
PSOCK=/atrium/sockets/portcullis/portcullis.sock
FWU=50095
V 'sh -s' <<EOS
set -e
install -m 0755 $B/portcullisd /usr/local/bin/portcullisd
install -m 0755 $B/portcullis /usr/local/bin/portcullis
install -m 0755 $B/opifex /usr/local/bin/opifex
mkdir -p /var/run/atrium /var/log/atrium /etc/atrium/publishers
touch $REG
test -f /root/clk-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/clk-key.pem
openssl ec -in /root/clk-key.pem -pubout -out /etc/atrium/publishers/clk-gate.pem 2>/dev/null
opifex uninstall org.atrium.screenshot >/dev/null 2>&1 || true
opifex uninstall org.atrium.clock >/dev/null 2>&1 || true
cd $B && sh screenshot-bundle.sh $B/ss/atrium-screenshot $B/ss/atrium.toml /root/clk-key.pem /usr/local/bin/opifex >/dev/null
cd $B && sh clock-bundle.sh $B/atrium-clock $B/clock $B/clk/atrium.toml /root/clk-key.pem /usr/local/bin/opifex >/dev/null
install -d -o alice -m 0700 /var/db/atrium/alice; chown alice /var/db/atrium/alice
chown alice /var/db/atrium/alice/policy.toml 2>/dev/null || true
su -m alice -c 'portcullis policy grant org.atrium.clock' >/dev/null
# forum-wm as alice's session component, as Ostiarius registers it.
pw usershow fwm >/dev/null 2>&1 || pw useradd fwm -u $FWU -d /nonexistent -s /usr/sbin/nologin
grep -v '^$FWU ' $REG > $REG.new || true; mv $REG.new $REG
printf '$FWU alice org.atrium.forum-wm session\n' >> $REG
rm -rf $T; mkdir -p $T; chmod 777 $T
for d in forum-status forum-capture; do rm -rf /atrium/sockets/\$d; install -d -o fwm -m 0755 /atrium/sockets/\$d; done
# Screenshot copies (clipboard): its jail mounts Tabula's directory, which
# no tabulad here makes.
install -d -m 0755 /atrium/sockets/clipboard
mkdir -p /atrium/sockets/portcullis; rm -f $PSOCK
mkdir -p /atrium/sockets/fresco; chmod 755 /atrium/sockets/fresco; rm -f /atrium/sockets/fresco/fresco.sock
printf 'alice\n' > /atrium/sockets/ostiarius/active-session; : > /atrium/sockets/ostiarius/session-locked
EOS
[ $? = 0 ] || die "setup"
V "grep -q 'org.atrium.screenshot' /etc/atrium/policy.toml" && ok "Screenshot installed, signed, granted by the system" || die "no system grant for Screenshot"

echo "=== frescod, portcullisd, forum-wm"
V "cd $T && env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG=$T/screen FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK=$T/wm.sock \
   FRESCOD_INPUT_SOCK=$T/inject.sock FRESCOD_ACTIVATION_SOCK=$T/activation.sock FRESCOD_DEV_CAPS=all \
   FRESCOD_INJECT_ACTIVATION=1 FRESCOD_ACTIVATION_UIDS=0 FRESCOD_FORUM_UID=$FWU \
   daemon -f -o $T/frescod.log $B/frescod </dev/null"
i=0; while [ $i -lt 60 ] && ! V "test -S /atrium/sockets/fresco/fresco.sock"; do sleep 2; i=$((i+1)); done
V "chmod 666 $T/*.sock /atrium/sockets/fresco/fresco.sock" || die "frescod: $(V "tail -3 $T/frescod.log" | tr '\n' ';')"
V ": > $PLOG; PORTCULLISD_FRESCO_ACTIVATION=$T/activation.sock daemon -f -o $PLOG /usr/local/bin/portcullisd --socket $PSOCK; sleep 3; chmod 666 $PSOCK; test -S $PSOCK" || die "portcullisd: $(V "tail -3 $PLOG")"
WENV="FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock FRESCO_WM_SOCKET=$T/wm.sock FORUM_CTL_SOCKET=$T/ctl.sock PORTCULLIS_SOCKET=$PSOCK"
V "daemon -f -o $WLOG su -m fwm -c 'cd $T && env $WENV $B/forum-wm' </dev/null"
i=0; while [ $i -lt 20 ] && ! V "test -S $T/ctl.sock"; do sleep 1; i=$((i+1)); done
V "test -S $T/ctl.sock" && ok "forum-wm up as alice's session (uid $FWU)" || die "forum-wm: $(V "tail -3 $WLOG" | tr '\n' ';')"
V "chmod 666 $T/ctl.sock"

inj() { V "printf '%s\n' $(printf "'%s' " "$@") | nc -w 3 -N -U $T/inject.sock" >/dev/null; }
# Print Screen (HID 0x46 = 70) with a modifier byte: 4 Alt, 2 Shift.
print() { inj "KEY 70 1 ${1:-0}" "KEY 70 0 ${1:-0}"; }
shot() { sleep ${1:-3}; rm -f "$OUT/$2.png"; f=$(V "ls -t $T/screen*.png 2>/dev/null | head -1"); [ -n "$f" ] && get "$f" "$OUT/$2.png" 2>/dev/null; [ -s "$OUT/$2.png" ] && echo "  screenshot $2.png" || echo "  (no screenshot for $2)"; }
pngsize() { python3 -I -c 'import sys; from PIL import Image; print("%d x %d" % Image.open(sys.argv[1]).size)' "$1"; }
went() { V "grep -c 'picture went to org.atrium.screenshot' $WLOG" | tr -d ' '; }
# Screenshot's own lines, wherever its stderr went (portcullisd starts it).
SSLOGS="$PLOG $T/launch.log"
came() { V "cat $SSLOGS 2>/dev/null | grep -c 'atrium-screenshot: a .* picture came'" | tr -d ' '; }
lastsize() { V "cat $SSLOGS 2>/dev/null | sed -n 's/.*atrium-screenshot: a \([0-9]* x [0-9]*\) picture came.*/\1/p' | tail -1"; }
wait_count() { # fn want secs
    i=0; while [ $i -lt $3 ] && [ "$($1)" -lt "$2" ]; do sleep 2; i=$((i+2)); done
    [ "$($1)" -ge "$2" ]
}
surfs() { V "env FORUM_CTL_SOCKET=$T/ctl.sock $B/forum-ctl surfaces" 2>/dev/null | sed 's/^\*/ /'; }

echo "=== Clock, an app without screen-capture"
V "daemon -f -o $T/launch.log su -m alice -c 'portcullis launch org.atrium.clock' </dev/null"
i=0; while [ $i -lt 60 ] && ! V "pgrep -x atrium-clock >/dev/null"; do sleep 2; i=$((i+2)); done
CPID=$(V "pgrep -x atrium-clock | head -1")
[ -n "$CPID" ] || die "no Clock: $(V "tail -3 $T/launch.log; grep -iE 'refus|error' $PLOG | tail -3" | tr '\n' ';')"
CROOT=$(V "jls -j $(V "ps -o jid= -p $CPID" | tr -d ' ') path" 2>/dev/null)
V "test -e $CROOT/atrium/sockets/forum-capture" && bad "Clock's jail has forum-capture" || ok "Clock's jail has no forum-capture socket"
shot 6 ss-0-clock
SCREEN=$(pngsize "$OUT/ss-0-clock.png")
CW=$(surfs | awk '$2 == "Document" {print $4}' | tail -1 | cut -d+ -f1 | tr 'x' ' ')
CID=$(surfs | awk '$2 == "Document" {print $1}' | tail -1)
echo "  the screen is $SCREEN; Clock's window $CW (id $CID)"

echo "=== Print Screen: the screen, to Screenshot"
print 0
wait_count went 1 30 && ok "forum-wm took the screen and handed it over" || bad "Print Screen: $(V "grep -E 'capture|Print Screen' $WLOG | tail -3; grep -i picture $PLOG | tail -2" | tr '\n' ';')"
wait_count came 1 60 && ok "Screenshot started and took it in" || bad "Screenshot: $(V "grep -iE 'screenshot|picture' $PLOG | tail -4" | tr '\n' ';')"
SPID=$(V "pgrep -x atrium-screenshot | head -1")
SU=$(V "ps -o uid= -p ${SPID:-0}" 2>/dev/null | tr -d ' '); SJ=$(V "ps -o jid= -p ${SPID:-0}" 2>/dev/null | tr -d ' ')
case "$SU:$SJ" in :*|0:*|*:0|*:) bad "Screenshot runs as uid [$SU] in jail [$SJ]" ;; *) ok "Screenshot runs in its own jail (jid $SJ, uid $SU)" ;; esac
check "the picture is the screen's size" "$SCREEN" "$(lastsize)"
shot 5 ss-1-screenshot

echo "=== Alt+Print Screen: Clock's window"
V "env FORUM_CTL_SOCKET=$T/ctl.sock $B/forum-ctl focus $CID" >/dev/null 2>&1; sleep 2
print 4
wait_count came 2 30 && ok "the focused window's picture came" || bad "Alt+Print Screen: $(V "grep -E 'capture|Print Screen' $WLOG | tail -3" | tr '\n' ';')"
W2=$(lastsize)
check "the size of Clock's window" "$(echo "$CW" | awk '{print $1 " x " $2}')" "$W2"

echo "=== Shift+Print Screen: the overlay and Take"
n=$(went)
print 2
i=0; while [ $i -lt 20 ] && ! V "grep -q 'overlay shows, Take at' $WLOG"; do sleep 1; i=$((i+1)); done
TAKE=$(V "sed -n 's/.*overlay shows, Take at \([0-9]* [0-9]* [0-9]* [0-9]*\).*/\1/p' $WLOG | tail -1")
[ -n "$TAKE" ] && ok "the overlay shows (Take at $TAKE)" || die "no overlay: $(V "tail -5 $WLOG" | tr '\n' ';')"
set -- $TAKE
TX=$(( $1 + $3 / 2 )); TY=$(( $2 + $4 / 2 )); CX=$(( $1 - 104 + $3 / 2 ))
shot 1 ss-2-overlay
# Pointer already on Take when it showed, pressed at once: not consent.
inj "MOVE $TX $TY" "BTN 1 1" "BTN 1 0"; sleep 3
check "a press on Take at once, without moving onto it, takes nothing" "$n" "$(went)"
# Off Take (onto Cancel, so the motion stays on the overlay) and back
# after half a second: a press counts.
sleep 1; inj "MOVE $CX $TY"; sleep 1; inj "MOVE $TX $TY"; sleep 1; inj "BTN 1 1" "BTN 1 0"
wait_count went $(( n + 1 )) 20 && ok "onto Take after half a second, a press takes it" || bad "Take: $(V "tail -4 $WLOG" | tr '\n' ';')"
wait_count came 3 30 && ok "and Screenshot has it" || bad "the third picture: $(V "grep -i picture $PLOG | tail -2" | tr '\n' ';')"
# The overlay again, closed with Cancel (the button left of Take).
print 2; sleep 3
sleep 1; inj "MOVE $CX $TY"; sleep 1; inj "BTN 1 1" "BTN 1 0"; sleep 3
check "Cancel takes nothing" "$(( n + 1 ))" "$(went)"
shot 2 ss-3-after-cancel

echo "=== without Screenshot's system grant"
V "portcullis policy revoke --system org.atrium.screenshot" >/dev/null 2>&1
V "pkill -x atrium-screenshot"; sleep 2
print 0; sleep 6
V "grep -q 'picture REFUSED from uid $FWU' $PLOG" && ok "portcullisd refuses the picture, and says so" || bad "after revoke: $(V "grep -i picture $PLOG | tail -2; tail -2 $WLOG" | tr '\n' ';')"
check "and no Screenshot started" "" "$(V "pgrep -x atrium-screenshot")"

echo "=== after"
n=$(V "grep -c panicked $T/frescod.log $WLOG $PLOG $T/launch.log | awk -F: '{s+=\$2} END {print s}'" | tr -d ' ')
[ "$n" = 0 ] && ok "no panic" || bad "panics: $(V "grep -h panicked $T/frescod.log $WLOG $PLOG | head -3")"
logs

echo "=== clean up"
V "pkill -x atrium-screenshot; pkill -x atrium-clock; sleep 2; pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; grep -v '^$FWU ' $REG > $REG.new; mv $REG.new $REG; true"
gate_end
