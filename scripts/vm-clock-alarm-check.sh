#!/bin/sh
# vm-clock-alarm-check.sh: Clock's alarm, the whole path (docs/spec/clock.md
# §14-§15), on the cloud amd64 Vaahana VM with the Atrium stack, as
# vm-image-open-check.sh runs:
#
#   VMDIR=~/atrium-vm-amd64-apps ARCH=amd64 VAAHANA_EXTRA="--xhci" sh scripts/cloud-vm.sh up
#   sh scripts/vm-automount-check.sh       # once per VM disk: users, jclient
#   sh scripts/vm-clock-alarm-check.sh [out-dir]
#   sh scripts/cloud-vm.sh down
#
# Clock is installed signed, with its `alarms` capability granted by alice
# as on the install sheet, and launched by portcullisd into its own jail.
# praecod runs with its alarm socket; the notification shelf (forum-shelf)
# runs as alice's surface on a headless frescod. Checks:
#   - Clock's jail has praecod's alarm socket (the `alarms` mount) and Clock
#     runs as its own uid there;
#   - `clock alarm add` in Clock's jail (its console's command) sets an
#     alarm a minute or two ahead, and `clock alarms` lists it;
#   - when it is due, Clock posts it and praecod takes it from
#     org.atrium.clock for alice (praecod read her policy and the bundle);
#   - the shelf draws the card (the screen changed where it shows), and
#     either sounds it or tells Praeco it can't (Unheard: no silent alarm);
#   - Snooze on the card, pressed through frescod: praecod takes the press
#     and answers Clock "Snooze"; the card goes;
#   - a second alarm, Stop on its card: praecod answers "Stop";
#   - alice's seat locked: Vestibulum's lock screen (as `_login`) listens,
#     draws an alarm above its form, and Snooze there reaches Clock;
#   - an app without the `alarms` grant is refused, loudly;
#   - no panic in praecod, the shelf or Clock.
# Screenshots and logs land in out-dir. Ends "clock-alarm: N failed".
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/scratch/clock-alarm}
export ARCH=amd64
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
K="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
V() { VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" "$@"; }
get() { scp -q $K -P 2222 "root@localhost:$1" "$2"; }
fails=0
ok() { echo "  ok $1"; }
bad() { echo "  FAIL $1"; fails=$((fails+1)); }
check() { [ "$2" = "$3" ] && ok "$1" || bad "$1: wanted [$2], got [$3]"; }
logs() {
    for f in frescod.log praecod.log shelf.log launch.log vest.log; do get /tmp/clk/$f "$OUT/$f" 2>/dev/null; done
    get /var/log/atrium/portcullisd-clock.log "$OUT/portcullisd.log" 2>/dev/null
}
die() { bad "$1"; logs; echo "clock-alarm: $fails failed"; exit 1; }
mkdir -p "$OUT"
rm -f "$OUT"/*.png

python3 -c 'import PIL' 2>/dev/null || die "the host needs python3 with Pillow"
V 'test -x /root/am/atrium-portcullisd-jclient && id alice >/dev/null' || die "run vm-automount-check.sh first"
V 'pgrep -qf atrium-jaild || service atrium-jaild start; sleep 2; pgrep -qf atrium-jaild' >/dev/null 2>&1 || die "jaild is not running"
V "pkill -x atrium-clock; pkill -x forum-shelf; pkill -x praecod; pkill -x frescod; pkill -x portcullisd; sleep 2; true"

echo "=== cross-build"
xb() { (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || die "build of $1"; }
xb frescod "--bin frescod"
xb forum-shelf "--bin forum-shelf"
xb praeco "--bin praecod"
xb vestibulum "--bin vestibulum"
xb atrium-clock "--bin atrium-clock --bin clock"
xb portcullis "-p portcullisd -p portcullis-cli -p opifex --bin portcullisd --bin portcullis --bin opifex"

echo "=== copy and set up"
B=/var/tmp/clk
V "rm -rf $B; mkdir -p $B; chmod 755 $B"
for b in "frescod/target/$TARGET/release/frescod" "forum-shelf/target/$TARGET/release/forum-shelf" "praeco/target/$TARGET/release/praecod" \
         "atrium-clock/target/$TARGET/release/atrium-clock" "atrium-clock/target/$TARGET/release/clock" "atrium-clock/atrium.toml" "scripts/clock-bundle.sh" \
         "portcullis/target/$TARGET/release/portcullisd" "portcullis/target/$TARGET/release/portcullis" "portcullis/target/$TARGET/release/opifex" "vestibulum/target/$TARGET/release/vestibulum"; do
    scp -q $K -P 2222 "$ROOT/$b" root@localhost:$B/ || die "copy $b"
    [ "$(sha256sum "$ROOT/$b" | cut -d' ' -f1)" = "$(V "sha256 -q $B/$(basename $b)")" ] || die "$(basename $b) arrived damaged"
done
V "mkdir -p /usr/local/share/fonts/ibm-plex"
for f in "$ROOT"/fonts/ibm-plex/*.ttf "$ROOT"/fonts/phosphor/*.ttf; do
  V "test -f /usr/local/share/fonts/ibm-plex/$(basename "$f")" || scp -q $K -P 2222 "$f" root@localhost:/usr/local/share/fonts/ibm-plex/
done
REG=/var/run/atrium/app-registry; APPS=/var/lib/atrium/apps
PSOCK=/atrium/sockets/portcullis/portcullis.sock
PLOG=/var/log/atrium/portcullisd-clock.log
ALOG=/tmp/clk/praecod.log; SLOG=/tmp/clk/shelf.log
ALICE=$(V "id -u alice")
V 'sh -s' <<EOS
set -e
install -m 0755 $B/portcullisd /usr/local/bin/portcullisd
install -m 0755 $B/portcullis /usr/local/bin/portcullis
install -m 0755 $B/opifex /usr/local/bin/opifex
# jaild must know praecod's alarm socket directory (an older guest's policy
# may predate it).
P=/etc/atrium/jaild.policy.toml
if ! grep -q '"praeco-alarm"' \$P; then
    sed -i '' 's/"ostiarius-lock",/"ostiarius-lock", "praeco-alarm",/' \$P
    grep -q '"praeco-alarm"' \$P
    service atrium-jaild restart >/dev/null 2>&1; sleep 2
fi
mkdir -p /var/run/atrium /var/log/atrium /etc/atrium/publishers
touch $REG
test -f /root/clk-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/clk-key.pem
openssl ec -in /root/clk-key.pem -pubout -out /etc/atrium/publishers/clk-gate.pem 2>/dev/null
opifex uninstall org.atrium.clock >/dev/null 2>&1 || true
cd $B && sh clock-bundle.sh $B/atrium-clock $B/clock $B/atrium.toml /root/clk-key.pem /usr/local/bin/opifex >/dev/null
# alice installs Clock and allows its alarms, as on the install sheet.
install -d -o alice -m 0700 /var/db/atrium/alice; chown alice /var/db/atrium/alice
chown alice /var/db/atrium/alice/policy.toml 2>/dev/null || true
su -m alice -c 'portcullis policy grant org.atrium.clock' >/dev/null
rm -rf /tmp/clk; mkdir -p /tmp/clk; chmod 777 /tmp/clk
install -d -m 0755 /atrium/sockets/praeco-alarm /atrium/sockets/notify
# Every app jail mounts forum-wm's status-item directory; no forum-wm runs here.
install -d -m 0755 /atrium/sockets/forum-status
rm -f /atrium/sockets/praeco-alarm/praeco-alarm.sock /atrium/sockets/notify/notify.sock
mkdir -p /atrium/sockets/portcullis; rm -f $PSOCK
mkdir -p /atrium/sockets/fresco; chmod 755 /atrium/sockets/fresco; rm -f /atrium/sockets/fresco/fresco.sock
printf 'alice\n' > /atrium/sockets/ostiarius/active-session; : > /atrium/sockets/ostiarius/session-locked
EOS
[ $? = 0 ] || die "setup: $(V "tail -3 $PLOG 2>/dev/null")"
G=$(V "su -m alice -c 'portcullis policy show org.atrium.clock'" 2>&1)
echo "$G" | grep -q 'manifest_hash' && ok "Clock installed, signed; alice allowed it" || die "alice's grant: $G"

echo "=== frescod, praecod, the shelf, portcullisd"
V "cd /tmp/clk && env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG=/tmp/clk/screen FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK=/tmp/clk/wm.sock \
   FRESCOD_INPUT_SOCK=/tmp/clk/inject.sock FRESCOD_ACTIVATION_SOCK=/tmp/clk/activation.sock FRESCOD_DEV_CAPS=all \
   FRESCOD_INJECT_ACTIVATION=1 FRESCOD_ACTIVATION_UIDS=0 FRESCOD_NOTIFY_UIDS=$ALICE FRESCOD_FORUM_UID=$ALICE \
   daemon -f -o /tmp/clk/frescod.log $B/frescod </dev/null"
i=0; while [ $i -lt 60 ] && ! V "test -S /atrium/sockets/fresco/fresco.sock"; do sleep 2; i=$((i+1)); done
V "chmod 666 /tmp/clk/*.sock /atrium/sockets/fresco/fresco.sock" || die "frescod: $(V 'tail -3 /tmp/clk/frescod.log' | tr '\n' ';')"
V "daemon -f -o $ALOG env PRAECO_SUBSCRIBERS=$ALICE PRAECO_FRESCOD_ACTIVATION=/tmp/clk/activation.sock $B/praecod </dev/null"
i=0; while [ $i -lt 20 ] && ! V "test -S /atrium/sockets/praeco-alarm/praeco-alarm.sock"; do sleep 1; i=$((i+1)); done
V "chmod 666 /atrium/sockets/praeco-alarm/praeco-alarm.sock /atrium/sockets/notify/notify.sock 2>/dev/null; test -S /atrium/sockets/praeco-alarm/praeco-alarm.sock" \
    && ok "praecod up with its alarm socket" || die "praecod: $(V "tail -3 $ALOG" | tr '\n' ';')"
V "daemon -f -o $SLOG su -m alice -c 'env FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock SHELF_FRESCOD_ACTIVATION=/tmp/clk/activation.sock SHELF_AUDIO_SOCKET=/tmp/clk/no-audio.sock $B/forum-shelf' </dev/null"
i=0; while [ $i -lt 30 ] && ! V "grep -q 'Shelf uid $ALICE listens' $ALOG"; do sleep 1; i=$((i+1)); done
V "grep -q 'Shelf uid $ALICE listens' $ALOG" && ok "the shelf, as alice's surface, listens for alarm cards" || bad "the shelf: $(V "tail -3 $SLOG; tail -2 $ALOG" | tr '\n' ';')"
V ": > $PLOG; PORTCULLISD_FRESCO_ACTIVATION=/tmp/clk/activation.sock daemon -f -o $PLOG /usr/local/bin/portcullisd --socket $PSOCK; sleep 3; test -S $PSOCK" || die "portcullisd: $(V "tail -3 $PLOG")"

inj() { V "printf '%s\n' $(printf "'%s' " "$@") | nc -w 3 -N -U /tmp/clk/inject.sock" >/dev/null; }
press() { inj "MOVE $1 $2" "BTN 1 1" "BTN 1 0"; sleep 4; }
shot() { sleep ${1:-3}; rm -f "$OUT/$2.png"; f=$(V "ls -t /tmp/clk/screen*.png 2>/dev/null | head -1"); [ -n "$f" ] && get "$f" "$OUT/$2.png" 2>/dev/null; [ -s "$OUT/$2.png" ] && echo "  screenshot $2.png" || echo "  (no screenshot for $2)"; }
# The box two screenshots differ in ("x0 y0 x1 y1", or nothing) in the
# shelf's part of the screen (the right 40%, where its cards stack at the top
# right; Clock's own window is on the left and changes too), and in it
# the leftmost and second control of its bottom row (the card's Stop, then
# Snooze): "x y" centres, found as runs of colour unlike the card's own.
changed() { # before after
    python3 -I - "$@" <<'PY'
import sys
from PIL import Image, ImageChops
a = Image.open(sys.argv[1]).convert("RGB"); b = Image.open(sys.argv[2]).convert("RGB")
x0 = a.width * 6 // 10
box = ImageChops.difference(a.crop((x0, 0, a.width, a.height)), b.crop((x0, 0, b.width, b.height))).convert("L").point(lambda v: 255 if v > 24 else 0).getbbox()
print(" ".join(map(str, (box[0] + x0, box[1], box[2] + x0, box[3]))) if box else "")
PY
}
buttons() { # png x0 y0 x1 y1
    python3 -I - "$@" <<'PY'
import sys
from collections import Counter
from PIL import Image
im = Image.open(sys.argv[1]).convert("RGB")
x0, y0, x1, y1 = (int(v) for v in sys.argv[2:6])
px = im.load()
bg = Counter(px[x, y] for x in range(x0, x1, 2) for y in range(y0, y1, 2)).most_common(1)[0][0]
far = lambda p: sum(abs(p[i] - bg[i]) for i in range(3)) > 60
# The bottom row: the lowest band of rows, above the card's own edge, with
# many unlike pixels (buttons are filled or outlined).
rows = [y for y in range(y1 - 6, y0, -1) if sum(far(px[x, y]) for x in range(x0 + 6, x1 - 6)) > (x1 - x0) // 8]
if not rows:
    sys.exit()
bottom = rows[0]; top = bottom
while top - 1 in rows:
    top -= 1
mid = (top + bottom) // 2
# Columns in that band with unlike pixels, grouped into runs.
cols = [x for x in range(x0 + 6, x1 - 6) if any(far(px[x, y]) for y in range(top, bottom + 1))]
runs, start = [], None
for i, x in enumerate(cols):
    if start is None:
        start = x
    if i + 1 == len(cols) or cols[i + 1] > x + 6:
        runs.append((start, x)); start = None
for s, e in runs[:2]:
    print((s + e) // 2, mid)
PY
}
alog_has() { V "grep -q -- '$1' $ALOG"; }
wait_alog() { # pattern secs
    i=0; while [ $i -lt $2 ] && ! alog_has "$1"; do sleep 2; i=$((i+2)); done
    alog_has "$1"
}
shot 6 clock-0-desktop

echo "=== Clock in its jail"
# The launch lasts as long as the app does.
V "daemon -f -o /tmp/clk/launch.log su -m alice -c 'portcullis launch org.atrium.clock' </dev/null"
i=0; while [ $i -lt 60 ] && ! V "pgrep -x atrium-clock >/dev/null"; do sleep 2; i=$((i+2)); done
CPID=$(V "pgrep -x atrium-clock | head -1")
[ -n "$CPID" ] && ok "Clock started" || die "no Clock: $(V "tail -3 /tmp/clk/launch.log; grep -iE 'refus|error' $PLOG | tail -3" | tr '\n' ';')"
CJ=$(V "ps -o jid= -p $CPID" | tr -d ' ')
CU=$(V "ps -o uid= -p $CPID" | tr -d ' ')
CROOT=$(V "jls -j $CJ path" 2>/dev/null)
case "$CU" in ''|0|"$ALICE") bad "Clock's uid [$CU] jail [$CJ]" ;; *) ok "in jail $CJ as its own uid ($CU)" ;; esac
V "test -S $CROOT/atrium/sockets/praeco-alarm/praeco-alarm.sock" && ok "its jail has praecod's alarm socket (alarms)" || bad "no alarm socket in $CROOT: $(V "ls $CROOT/atrium/sockets 2>&1" | tr '\n' ' ')"
CHOME=$(V "procstat -e $CPID" | tr ' ' '\n' | sed -n 's/^HOME=//p' | head -1)
CN=$(V "id -nu $CU")
# portcullisd marks the uid it gave Clock's overlay: root's, 0600, beside it.
MARK=$(V "find ~alice/.atrium -maxdepth 4 -path '*/.uids/org.atrium.clock*' -type f 2>/dev/null | head -1")
check "the overlay's uid mark (root's, 0600, Clock's uid)" "0 600 $CU" "$(V "stat -f '%u %Lp' $MARK 2>/dev/null; cat $MARK 2>/dev/null" | tr '\n' ' ' | sed 's/ *$//')"
# jexec without -l passes the environment on (the jail has no env(1)).
CL() { V "env HOME=$CHOME jexec -u $CN $CJ /bin/clock $*" 2>&1; }
# Start from no alarms (an earlier run's are in Clock's overlay), through
# the command, which also checks Clock picks up the command's edits.
for id in $(CL alarms | awk '$1 ~ /^[0-9]+$/ {print $1}'); do CL alarm delete $id >/dev/null; done
check "an earlier run's alarms deleted" "No alarms" "$(CL alarms)"
shot 6 clock-1-window
# Idle with its window open, Clock waits: under a tenth of a second of CPU
# in 10 s (it spun at its 5% cap once, painting a view it marked dirty).
secs() { V "ps -o time= -p $CPID" | awk -F: '{print $1 * 60 + $2}'; }
c0=$(secs); sleep 10; c1=$(secs)
idle=$(echo "$c0 $c1" | awk '{printf "%.2f", $2 - $1}')
[ "$(echo "$idle" | awk '{print ($1 < 0.1)}')" = 1 ] && ok "idle, Clock waits (${idle} s of CPU in 10 s)" || bad "idle, Clock used ${idle} s of CPU in 10 s"

# An alarm at the next whole minute at least 40 s off, guest time.
# 1SS - 100 is the seconds without a leading zero (sh reads 08 and 09 as bad octal).
due() { V "date -v+\$(( 200 - 1\$(date +%S) ))S +%H:%M"; }

echo "=== an alarm: Snooze on its card"
D1=$(due)
out=$(CL alarm add "$D1" --label Tea)
echo "$out" | grep -q "^Alarm [0-9]* at $D1" && ok "clock alarm add $D1 ($out)" || die "clock alarm add [$D1]: $out"
CL alarms | grep -q "$D1" && ok "clock alarms lists it" || bad "clock alarms: $(CL alarms | tr '\n' ';')"
wait_alog "from org.atrium.clock for alice taken" 150 && ok "Clock posted it and praecod took it from org.atrium.clock for alice" \
    || die "praecod took nothing: $(V "tail -5 $ALOG" | tr '\n' ';') clock: $(V "tail -3 $PLOG" | tr '\n' ';')"
T1=$(V "sed -n 's/.*praecod: alarm \([0-9]*\) from org.atrium.clock for alice taken.*/\1/p' $ALOG | tail -1")
shot 4 clock-2-card
BOX=$(changed "$OUT/clock-1-window.png" "$OUT/clock-2-card.png")
[ -n "$BOX" ] && ok "the shelf drew the card (the screen changed at $BOX)" || bad "no card on the screen"
sleep 4
if V "grep -q 'alarm $T1 sounding' $SLOG"; then ok "the shelf sounds it"
elif alog_has "alarm $T1 unheard on the shelf: status 0" && alog_has "alarm $T1: Unheard"; then ok "no sound here: the shelf told Praeco, and Praeco told Clock (Unheard)"
else bad "neither sound nor Unheard: $(V "tail -3 $SLOG; grep 'alarm $T1' $ALOG" | tr '\n' ';')"; fi
set -- $BOX
BTN=$( [ -n "$BOX" ] && buttons "$OUT/clock-2-card.png" "$@")
SNOOZE=$(echo "$BTN" | sed -n 2p)
[ -n "$SNOOZE" ] && press $SNOOZE || bad "no Snooze button found on the card ($BTN)"
wait_alog "alarm $T1 snooze from Shelf uid $ALICE: status 0" 10 && ok "Snooze pressed on the card: praecod took the press" \
    || bad "snooze: $(V "grep 'alarm $T1' $ALOG; tail -3 $SLOG" | tr '\n' ';')"
wait_alog "alarm $T1: Snooze" 10 && ok "and answered Clock Snooze" || bad "Clock's answer: $(V "grep 'alarm $T1' $ALOG" | tr '\n' ';')"
shot 4 clock-3-snoozed
[ -z "$(changed "$OUT/clock-1-window.png" "$OUT/clock-3-snoozed.png")" ] && ok "the card went" || bad "the card stayed after Snooze"

echo "=== a second alarm: Stop on its card"
D2=$(due)
out=$(CL alarm add "$D2" --label Train)
echo "$out" | grep -q "^Alarm [0-9]* at $D2" || bad "clock alarm add [$D2]: $out"
taken() { V "grep -c 'from org.atrium.clock for alice taken' $ALOG" | tr -d ' '; }
i=0; while [ $i -lt 150 ] && [ "$(taken)" -lt 2 ]; do sleep 3; i=$((i+3)); done
T2=$(V "sed -n 's/.*praecod: alarm \([0-9]*\) from org.atrium.clock for alice taken.*/\1/p' $ALOG | tail -1")
[ -n "$T2" ] && [ "$T2" != "$T1" ] && ok "the second alarm taken ($T2)" || bad "no second alarm: $(V "tail -3 $ALOG" | tr '\n' ';')"
shot 4 clock-4-card
BOX=$(changed "$OUT/clock-1-window.png" "$OUT/clock-4-card.png")
set -- $BOX
STOP=$( [ -n "$BOX" ] && buttons "$OUT/clock-4-card.png" "$@" | sed -n 1p)
[ -n "$STOP" ] && press $STOP || bad "no Stop button found on the card"
wait_alog "alarm $T2 stop from Shelf uid $ALICE: status 0" 10 && wait_alog "alarm $T2: Stop" 10 && ok "Stop pressed: praecod answered Clock Stop" \
    || bad "stop: $(V "grep 'alarm $T2' $ALOG; tail -3 $SLOG" | tr '\n' ';')"
shot 4 clock-5-stopped

echo "=== locked: the lock screen draws the alarm"
# Vestibulum as Ostiarius launches it (`_login`, org.atrium.vestibulum in
# the registry), alice's seat locked (clock.md §5).
V "pw usershow vlock >/dev/null 2>&1 || pw useradd vlock -u 50890 -d /nonexistent -s /usr/sbin/nologin; sed -i '' '/^50890 /d' $REG; printf '50890 _login org.atrium.vestibulum session\n' >> $REG"
V "printf 'alice\n' > /atrium/sockets/ostiarius/session-locked"
shot 3 clock-6-locked-before
V "daemon -f -o /tmp/clk/vest.log -u vlock env FRESCO_SOCK=/atrium/sockets/fresco/fresco.sock VESTIBULUM_ALARM_SOCKET=/atrium/sockets/praeco-alarm/praeco-alarm.sock RUST_LOG=info $B/vestibulum --lock alice </dev/null"
wait_alog "uid 50890 listens for alarm cards" 30 && ok "the lock screen listens for alarm cards" || bad "the lock screen: $(V "tail -3 /tmp/clk/vest.log; tail -2 $ALOG" | tr '\n' ';')"
shot 4 clock-7-lockscreen
D4=$(due)
CL alarm add "$D4" --label Secret >/dev/null
i=0; while [ $i -lt 150 ] && [ "$(taken)" -lt 3 ]; do sleep 3; i=$((i+3)); done
T4=$(V "sed -n 's/.*praecod: alarm \([0-9]*\) from org.atrium.clock for alice taken.*/\1/p' $ALOG | tail -1")
[ -n "$T4" ] && [ "$T4" != "$T2" ] && ok "an alarm taken while locked ($T4)" || bad "no alarm while locked: $(V "tail -3 $ALOG" | tr '\n' ';')"
shot 4 clock-8-lock-alarm
# Vestibulum's window is the whole 1280x720 screen: "Alarm HH:MM" at
# y 48, Stop and Snooze under it (centres 516,108 and 764,108).
band() { python3 -I - "$@" <<'PY'
import sys
from PIL import Image, ImageChops
a = Image.open(sys.argv[1]).convert("RGB"); b = Image.open(sys.argv[2]).convert("RGB")
box = ImageChops.difference(a.crop((380, 40, 900, 130)), b.crop((380, 40, 900, 130))).convert("L").point(lambda v: 255 if v > 24 else 0).getbbox()
print("yes" if box else "no")
PY
}
check "the lock screen drew the alarm above the form" yes "$(band "$OUT/clock-7-lockscreen.png" "$OUT/clock-8-lock-alarm.png")"
press 764 108
wait_alog "alarm $T4 snooze from .* uid 50890: status 0" 10 && ok "Snooze on the lock screen: praecod took it from the lock screen" \
    || bad "lock snooze: $(V "grep 'alarm $T4' $ALOG; tail -3 /tmp/clk/vest.log" | tr '\n' ';')"
wait_alog "alarm $T4: Snooze" 10 && ok "and answered Clock Snooze" || bad "Clock's answer: $(V "grep 'alarm $T4' $ALOG" | tr '\n' ';')"
shot 4 clock-9-lock-snoozed
check "the alarm went from the lock screen" no "$(band "$OUT/clock-7-lockscreen.png" "$OUT/clock-9-lock-snoozed.png")"
check "the label (Secret) is in no lock-screen log" 0 "$(V "grep -c Secret /tmp/clk/vest.log; grep 50890 $ALOG | grep -c Secret" | awk '{s+=$1} END {print s+0}')"
V "pkill -x vestibulum; : > /atrium/sockets/ostiarius/session-locked; sed -i '' '/^50890 /d' $REG"

echo "=== without the grant"
V "su -m alice -c 'portcullis policy revoke org.atrium.clock'" >/dev/null 2>&1
D3=$(due)
CL alarm add "$D3" --label Nothing >/dev/null
wait_alog "alarm from uid $CU refused: not an app that holds" 150 && ok "with alarms revoked, praecod refuses Clock's alarm, and says so" \
    || bad "after revoke: $(V "tail -3 $ALOG" | tr '\n' ';')"

CPU=$(V "ps -o time= -p $CPID" | tr -d ' ')
echo "  Clock used $CPU of CPU in the run"
echo "=== after"
n=$(V "grep -c panicked $ALOG $SLOG $PLOG | awk -F: '{s+=\$2} END {print s}'" | tr -d ' ')
[ "$n" = 0 ] && ok "no panic" || bad "panics: $(V "grep -h panicked $ALOG $SLOG $PLOG | head -3")"
logs

echo "=== clean up"
V "pkill -x atrium-clock; pkill -x forum-shelf; sleep 2; pkill -x praecod; pkill -x frescod; pkill -x portcullisd; true"
echo "clock-alarm: $fails failed"
[ $fails = 0 ]
