#!/bin/sh
# Homes W2 (docs/spec/homes.md §4, §8): app consoles, in the amd64 cloud VM,
# with frescod headless and real presses. Runs on the HOST after
# cloud-vm.sh up and the open-files gate's users (alice). Ends
# "console: N failed".
#
#   ARCH=amd64 sh scripts/cloud-vm.sh up   # or default arm64 on Vaahana HVF
#   sh scripts/vm-console-check.sh [out-dir]
#
# Apps (all signed by the gate's publisher key):
#   org.test.stay      home_probe as stay_probe: a third-party app that keeps
#                      running and leaves /var/console-mark in its overlay
#   org.test.sys       the same, asking for net-fetch: part of the system
#                      (status-item keeps its console, schema.rs PERSON_GRANTABLE)
#   org.test.launcher  console_probe with app-launch: asks for consoles on
#                      clicks in its window (and once with no press)
#   org.atrium.terminal  atrium-term-socket with `consoles`, tracing screens
#
#   - no press: refused; a click: the console opens, as a window of the
#     terminal's, titled for the app;
#   - in it: the app's uid, its overlay (the mark), its root, no person's
#     files, the toolbox read-only, no host;
#   - Ctrl+Shift+N in the console: a second window, from portcullisd;
#   - a system app: refused, naming why;
#   - Stoa (stoad runs, as root here): Ctrl+Shift+T is a tab (another shell
#     in the session), Ctrl+PageUp goes back; the terminal going away only
#     detaches (the shells run on); Terminal on the app again reattaches,
#     with the screen as it was;
#   - `exit`: that shell ends and is reaped;
#   - stoad ran with a state folder: no console was written to it.
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/console-shots}
mkdir -p "$OUT"
export ARCH=amd64
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
K="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
V() { "$ROOT/scripts/vssh" "$@"; }
get() { scp -q $K -P 2222 "root@localhost:$1" "$2"; }
fails=0
ok() { echo "  ok $1"; }
bad() { echo "  FAIL $1"; fails=$((fails+1)); }
check() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1: expected [$2] got [$3]"; fi; }

echo "=== cross-build"
xb() { (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || { echo "build of $1 failed"; echo "console: 1 failed"; exit 1; }; }
xb frescod "--bin frescod"
xb portcullis "-p portcullisd -p portcullis-cli -p opifex --bin portcullisd --bin portcullis --bin opifex --example home_probe"
xb atrium-term-socket "--bin atrium-term-socket --example console_probe"
xb stoa "-p stoa --bin stoad"
xb horreum "--bin horreumd --bin backup"

echo "=== install"
B=/var/tmp/console
V "pkill -x portcullisd; pkill -x frescod; pkill -x stoad; pkill -x horreumd; pkill -f atrium-term-socket; sleep 1; rm -rf $B; mkdir -p $B; chmod 755 $B"
for b in frescod/target/$TARGET/release/frescod portcullis/target/$TARGET/release/portcullisd portcullis/target/$TARGET/release/portcullis \
         portcullis/target/$TARGET/release/opifex portcullis/target/$TARGET/release/examples/home_probe \
         atrium-term-socket/target/$TARGET/release/atrium-term-socket atrium-term-socket/target/$TARGET/release/examples/console_probe \
         stoa/target/$TARGET/release/stoad horreum/target/$TARGET/release/horreumd horreum/target/$TARGET/release/backup; do
    scp -q $K -P 2222 "$ROOT/$b" root@localhost:$B/ || { echo "copy $b failed"; echo "console: 1 failed"; exit 1; }
done
PSOCK=/atrium/sockets/portcullis/portcullis.sock
LOG=$B/portcullisd.log
STAY=org.test.stay; SYS=org.test.sys; LAUNCHER=org.test.launcher; TERM_ID=org.atrium.terminal
V 'sh -s' <<EOS
set -e
install -m 0755 $B/portcullisd /usr/local/bin/portcullisd
install -m 0755 $B/portcullis /usr/local/bin/portcullis
install -m 0755 $B/opifex /usr/local/bin/opifex
# Backup's command, which portcullisd puts in each console's toolbox.
install -m 0755 $B/backup /usr/local/bin/backup
test -f /root/of-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/of-key.pem
mkdir -p /etc/atrium/publishers; openssl ec -in /root/of-key.pem -pubout -out /etc/atrium/publishers/of-gate.pem 2>/dev/null
mk() { # id name binary-in-B entry-name extra-capabilities
  opifex uninstall \$1 >/dev/null 2>&1 || true
  rm -rf /home/alice/.atrium/apps/\$1
  O=$B/b-\$1; rm -rf \$O; mkdir -p \$O/bin; cp $B/\$3 \$O/bin/\$4
  printf '[app]\nid = "%s"\nname = "%s"\nversion = "1"\nentry = "bin/%s"\n' \$1 "\$2" \$4 > \$O/atrium.toml
  [ -n "\$5" ] && printf '\n[capabilities]\n%b\n' "\$5" >> \$O/atrium.toml
  [ -n "\${6:-}" ] && printf '%b' "\$6" > \$O/\$7
  openssl dgst -sha256 -sign /root/of-key.pem -out \$O/atrium.toml.sig \$O/atrium.toml
  opifex install \$O >/dev/null
}
mk $STAY Stay home_probe stay_probe ''
mk $SYS Sys home_probe stay_probe 'net-fetch = true'
mk $LAUNCHER Launcher console_probe console_probe 'graphics = "fresco"\napp-launch = true' '$STAY\n$SYS\n$STAY\n$STAY\n' targets
mk $TERM_ID Terminal atrium-term-socket atrium-term-socket 'graphics = "fresco"\nconsoles = true' 'on\n' .trace
# A guest without Tessera: app data is plain, which portcullisd allows only
# when the policy says so (mail.md §6.4a A1).
grep -q '^plain_app_data' /etc/atrium/volumes.policy.toml || { awk '!d && /^\[/ { print "plain_app_data = true\n"; d = 1 } { print }' /etc/atrium/volumes.policy.toml > /etc/atrium/volumes.policy.toml.new && mv /etc/atrium/volumes.policy.toml.new /etc/atrium/volumes.policy.toml; }
mkdir -p /atrium/sockets/portcullis /var/run/atrium; rm -f $PSOCK /var/run/atrium/stoad.sock
: > $LOG
mkdir -m 700 $B/stoa-state
daemon -f -o $B/stoad.log env STOA_CTL=/var/run/atrium/stoad.sock STOA_STATE=$B/stoa-state $B/stoad
sleep 1; chmod 600 /var/run/atrium/stoad.sock
daemon -f -o $LOG env PORTCULLISD_FRESCO_ACTIVATION=$B/activation.sock /usr/local/bin/portcullisd --socket $PSOCK
sleep 3; test -S $PSOCK; chmod 666 $PSOCK
# horreumd, unjailed and with no one logged in: it answers every caller
# "no one is logged in", which is enough to show a console reaches it.
mkdir -p -m 755 /atrium/sockets/horreum; rm -f /atrium/sockets/horreum/horreum.sock
daemon -f -o $B/horreumd.log env HORREUM_SOCKET=/atrium/sockets/horreum/horreum.sock $B/horreumd
for i in \$(seq 1 20); do [ -S /atrium/sockets/horreum/horreum.sock ] && break; sleep 1; done
chmod 666 /atrium/sockets/horreum/horreum.sock
EOS
[ $? = 0 ] && ok "portcullisd and the four apps installed" || { bad "setup: $(V "tail -3 $LOG")"; echo "console: $fails failed"; exit 1; }
# Stay and Sys are the person's, never the system's: another gate (Apps
# Access) grants org.test.sys in the system policy, which would make it
# "part of the system" for its own reason rather than for net-fetch.
V "portcullis policy revoke --system $STAY; portcullis policy revoke --system $SYS" >/dev/null 2>&1
V "su -m alice -c 'portcullis policy grant $STAY; portcullis policy grant $SYS' >/dev/null 2>&1"
for a in $LAUNCHER $TERM_ID; do V "su -m alice -c 'portcullis policy grant $a' >/dev/null 2>&1; portcullis policy grant --system $a >/dev/null 2>&1"; done

echo "=== frescod"
V "mkdir -p /atrium/sockets/fresco; cd $B && env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG=$B/screen FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK=$B/wm.sock \
   FRESCOD_INPUT_SOCK=$B/inject.sock FRESCOD_ACTIVATION_SOCK=$B/activation.sock FRESCOD_SLOT_UIDS=0 FRESCOD_DEV_CAPS=all \
   FRESCOD_INJECT_ACTIVATION=1 FRESCOD_ACTIVATION_UIDS=0 \
   daemon -f -o $B/frescod.log $B/frescod </dev/null"
i=0; while [ $i -lt 60 ] && ! V "test -S /atrium/sockets/fresco/fresco.sock"; do sleep 2; i=$((i+1)); done
V "chmod 666 $B/*.sock /atrium/sockets/fresco/fresco.sock"
V "test -S $B/activation.sock" && ok "frescod is up" || { bad "frescod: $(V "tail -3 $B/frescod.log")"; echo "console: $fails failed"; exit 1; }
inj() { V "printf '%s\n' $(printf "'%s' " "$@") | nc -N -U $B/inject.sock" >/dev/null; }
press() { inj "MOVE $1 $2" "BTN 1 1" "BTN 1 0"; sleep ${GAP:-4}; }
shot() { sleep 3; get $B/screen.png "$OUT/$1.png" 2>/dev/null || get $B/screen "$OUT/$1.png" 2>/dev/null; [ -s "$OUT/$1.png" ] && echo "  screenshot $1.png" || echo "  (no screenshot for $1)"; }
# Type text into the focused window (the terminal tracks Shift by key).
typ() {
    python3 -I - "$1" > /tmp/console-keys.txt <<'PY'
import sys
lo = {c: 0x04 + i for i, c in enumerate("abcdefghijklmnopqrstuvwxyz")}
lo.update({c: 0x1e + i for i, c in enumerate("1234567890")})
lo.update({" ": 0x2c, "-": 0x2d, "=": 0x2e, "/": 0x38, ".": 0x37, ";": 0x33, "'": 0x34, ",": 0x36, "\n": 0x28})
hi = {">": 0x37, "<": 0x36, "_": 0x2d, "|": 0x31, ":": 0x33, '"': 0x34, "&": 0x24}
for c in sys.argv[1]:
    if c in lo:
        print(f"KEY {lo[c]:#x} 1"); print(f"KEY {lo[c]:#x} 0")
    elif c in hi:
        print("KEY 0xe1 1 2"); print(f"KEY {hi[c]:#x} 1 2"); print(f"KEY {hi[c]:#x} 0 2"); print("KEY 0xe1 0 0")
PY
    scp -q $K -P 2222 /tmp/console-keys.txt root@localhost:$B/keys.txt
    V "nc -N -U $B/inject.sock < $B/keys.txt" >/dev/null
    sleep ${GAP:-4}
}
screen() { V "grep 'atrium-term: screen' $LOG | tail -1"; }
waitscreen() { # pattern [secs]
    i=0; while [ $i -lt ${2:-30} ] && ! screen | grep -q -- "$1"; do sleep 2; i=$((i+2)); done
    screen | grep -q -- "$1"
}

echo "=== the app runs; the launcher asks"
V "install -m 0644 /dev/null /etc/atrium/developer-mode; daemon -f -o $B/stay.log su -m alice -c 'portcullis launch --no-prompt $STAY'"
i=0; while [ $i -lt 30 ] && ! V "jls -j app-$(echo $STAY | tr . -) jid" >/dev/null 2>&1 && ! V "jls name | grep -q stay"; do sleep 2; i=$((i+2)); done
SU=$(V "grep 'launching $STAY as uid' $LOG | tail -1" | sed -n 's/.* as uid \([0-9]*\) .*/\1/p')
[ -n "$SU" ] && ok "$STAY runs as uid $SU" || bad "$STAY did not start: $(V "tail -3 $B/stay.log")"
V "install -m 0644 /dev/null /etc/atrium/developer-mode; daemon -f -o $B/launcher.log su -m alice -c 'portcullis launch --no-prompt $LAUNCHER'"
i=0; while [ $i -lt 40 ] && ! V "grep -q 'console-probe: nopress' $B/launcher.log"; do sleep 2; i=$((i+2)); done
L=$(V "grep 'console-probe: nopress' $B/launcher.log")
case "$L" in *"-> err"*press*) ok "no press, no console" ;; *) bad "without a press: $L" ;; esac
sleep 4
press 60 60
i=0; while [ $i -lt 30 ] && ! V "grep -q 'console-probe: $STAY ->' $B/launcher.log"; do sleep 2; i=$((i+2)); done
L=$(V "grep 'console-probe: $STAY ->' $B/launcher.log | tail -1")
check "a click on Terminal opens one" "ok Terminal: Stay" "$(echo "$L" | sed 's/.*-> //')"
waitscreen "org.test.stay \\$" 60 && ok "its window shows the prompt" || bad "no prompt: $(screen) / $(V "grep -i 'term\|console' $LOG | tail -5")"
check "the window is the terminal's" "1" "$(V "grep -c 'atrium-term-socket: window .*Terminal: Stay' $LOG" | tr -d ' ')"
screen | grep -qi "termcap" && bad "the shell found no terminal description: $(screen | head -c 200)" || ok "the shell knows its terminal"
shot console-1

echo "=== inside"
press 600 500     # focus the terminal
typ "id
"
waitscreen "uid=$SU" 20 && ok "the app's uid ($SU)" || bad "id: $(screen)"
typ "cat /var/console-mark
"
waitscreen "stay-mark" 20 && ok "its overlay (the mark the app left)" || bad "mark: $(screen)"
typ "ls /
"
waitscreen "bin" 20 && ok "its root" || bad "ls /: $(screen)"
screen | grep -q "Documents" && bad "a person's folder is in reach" || ok "no person's folders"
typ "ls /home/alice /usr/local/bin
"
waitscreen "No such file" 20 && ok "not the host" || bad "host paths: $(screen)"
# Backup from a console (backup.md §13.13): its command is in the toolbox
# and its socket is shown read-only in the app's jail.
check "Backup's socket is in the app's jail, read-only" "1" "$(V "mount -p | awk '\$2 == \"/var/lib/atrium/jails/$STAY/atrium/sockets/horreum\" && \$4 ~ /(^|,)ro(,|\$)/' | wc -l" | tr -d ' ')"
typ "backup status
"
waitscreen "no one is logged in" 20 && ok "the console's backup command reaches horreumd" || bad "backup status: $(screen) / $(V "tail -3 $B/horreumd.log")"
typ "backup restore x
"
waitscreen "Files" 20 && ok "backup restore only points to Settings and Files" || bad "backup restore: $(screen)"
typ "cp /var/console-mark /atrium/console/x
"
# As the app's uid the folder's mode may refuse first (EACCES) or the mount
# (EROFS): either refuses, and the mount itself is asked below.
waitscreen "Read-only\|Permission denied" 20 && ok "the toolbox refuses a write" || bad "toolbox write: $(screen)"
check "the toolbox is mounted read-only in the app's jail" "1" "$(V "mount -p | awk '\$2 == \"/var/lib/atrium/jails/$STAY/atrium/console\" && \$4 ~ /(^|,)ro(,|\$)/' | wc -l" | tr -d ' ')"
shot console-2

# The jail id, from the first shell stoad took (jls -j can miss a name).
SH1=$(V "sed -n 's/.*took shell pid \\([0-9]*\\).*/\\1/p' $B/stoad.log | head -1")
JID=$(V "ps -o jid= -p $SH1" | tr -d ' ')
echo "  (jail $JID, first shell $SH1)"
shells() { V "ps -ax -o jid= -o args= | awk '\$1==$JID && \$2==\"sh\"' | wc -l" | tr -d ' '; }
check "the shell is stoad's (session console.alice:$STAY:1)" "1" "$(V "grep -c 'console \"console.alice:$STAY:1\" ($STAY) took shell' $B/stoad.log" | tr -d ' ')"

echo "=== a tab: Ctrl+Shift+T, Ctrl+PageUp"
inj "KEY 0xe0 1 1" "KEY 0xe1 1 3" "KEY 0x17 1 3" "KEY 0x17 0 3" "KEY 0xe1 0 1" "KEY 0xe0 0 0"
i=0; while [ $i -lt 30 ] && ! V "grep -q 'took shell pid [0-9]* as window 1' $B/stoad.log"; do sleep 2; i=$((i+2)); done
V "grep -q 'took shell pid [0-9]* as window 1' $B/stoad.log" && ok "another shell in the session (window 1)" || bad "no tab: $(V "tail -3 $B/stoad.log") / $(V "grep 'REFUSED' $LOG | tail -1")"
sleep 3
screen | grep -q "stay-mark" && bad "the tab shows the first shell: $(screen)" || ok "the tab is a new screen"
typ "echo tabtwo
"
waitscreen "tabtwo" 20 && ok "it takes input" || bad "tab input: $(screen)"
check "two shells in the app's jail" "2" "$(shells)"
inj "KEY 0xe0 1 1" "KEY 0x4b 1 1" "KEY 0x4b 0 1" "KEY 0xe0 0 0"
waitscreen "stay-mark" 20 && ok "Ctrl+PageUp: back to the first" || bad "previous tab: $(screen)"
sleep 1; screen | grep -q "tabtwo" && bad "the first tab still shows the second's text: $(screen)" || ok "and only the first's text"
shot console-3

echo "=== another window: Ctrl+Shift+N"
inj "KEY 0xe0 1 1" "KEY 0xe1 1 3" "KEY 0x11 1 3" "KEY 0x11 0 3" "KEY 0xe1 0 1" "KEY 0xe0 0 0"
i=0; while [ $i -lt 30 ] && [ "$(V "grep -c 'atrium-term-socket: window .*Terminal: Stay' $LOG" | tr -d ' ')" -lt 2 ]; do sleep 2; i=$((i+2)); done
check "a second window, from portcullisd" "2" "$(V "grep -c 'atrium-term-socket: window .*Terminal: Stay' $LOG" | tr -d ' ')"
check "in a session of its own" "1" "$(V "grep -c 'console \"console.alice:$STAY:2\" ($STAY) took shell' $B/stoad.log" | tr -d ' ')"
check "three shells now" "3" "$(shells)"

echo "=== a system app"
press 60 60
i=0; while [ $i -lt 30 ] && ! V "grep -q 'console-probe: $SYS ->' $B/launcher.log"; do sleep 2; i=$((i+2)); done
L=$(V "grep 'console-probe: $SYS ->' $B/launcher.log | tail -1")
case "$L" in *"part of the system (net-fetch)"*) ok "refused: $(echo "$L" | sed 's/.*-> err //')" ;; *) bad "system app: $L" ;; esac

echo "=== the terminal goes: detached, not ended"
V "pkill -f atrium-term-socket"
i=0; while [ $i -lt 20 ] && [ "$(V "grep -c 'detached' $B/stoad.log" | tr -d ' ')" -lt 2 ]; do sleep 2; i=$((i+2)); done
check "both sessions detached" "2" "$(V "grep -c 'detached' $B/stoad.log" | tr -d ' ')"
check "the shells run on" "3" "$(shells)"
sleep 12   # the terminal's jail goes before it is started again

echo "=== Terminal again: reattached"
press 60 60
i=0; while [ $i -lt 30 ] && [ "$(V "grep -c 'console-probe: $STAY ->' $B/launcher.log" | tr -d ' ')" -lt 2 ]; do sleep 2; i=$((i+2)); done
check "the press opens it" "ok Terminal: Stay" "$(V "grep 'console-probe: $STAY ->' $B/launcher.log | tail -1" | sed 's/.*-> //')"
V "grep -q 'reattached for alice' $LOG" && ok "a session left running is reattached" || bad "not reattached: $(V "grep console $LOG | tail -3")"
check "no new shell for it" "3" "$(shells)"
waitscreen "stay-mark" 60 && ok "the screen as it was (the mark, from before)" || bad "screen after reattach: $(screen)"
shot console-4

echo "=== exit"
press 600 500
typ "exit
"
i=0; while [ $i -lt 20 ] && [ "$(shells)" != 2 ]; do sleep 2; i=$((i+2)); done
check "the shell ended" "2" "$(shells)"
check "no zombie shells" "0" "$(V "ps -ax -o jid= -o stat= | awk '\$1==$JID && \$2 ~ /^Z/' | wc -l" | tr -d ' ')"

echo "=== consoles are never kept (stoa.md §5.4a, §10a)"
# stoad had a state folder all along (a dev one): an app's console session
# must have left nothing in it, neither in the table nor as scrollback.
check "no console in stoad's session table" "0" "$(V "cat $B/stoa-state/meta.json 2>/dev/null | grep -c 'console\\.'" | tr -d ' ')"
check "no console scrollback" "0" "$(V "find $B/stoa-state -name 'w*.txt' | wc -l" | tr -d ' ')"
check "nor the mark it showed" "0" "$(V "grep -rl stay-mark $B/stoa-state | wc -l" | tr -d ' ')"

echo "=== a planted symlink is never mounted over (CB-H1)"
# The jail's root is the app's overlay: as the app's uid, move /atrium away
# and plant the console's and Backup's mount points as links to a host
# folder, then ask for a console again. portcullisd must mount nothing.
AU=$(V "id -nu $SU")
V "rm -rf /tmp/canary; mkdir -p /tmp/canary"
# The toolbox's own programs, by a PATH that still finds them once /atrium
# has moved (a jail has no env(1), and jexec passes no PATH).
PL=$(V "jexec -u $AU $JID /atrium/console/sh -c 'PATH=/atrium/console:/atrium-moved/console; export PATH; mv /atrium /atrium-moved && echo moved || echo not-moved; mkdir -p /atrium/sockets && ln -s /tmp/canary /atrium/console && ln -s /tmp/canary /atrium/sockets/horreum && echo planted || echo not-planted'" 2>&1 | tr '\n' ' ')
echo "  as $AU in the app's tree: $PL"
case "$PL" in *"not found"*) bad "the plant's programs weren't found: $PL" ;; *) ok "the plant ran" ;; esac
# /atrium is a root-owned tmpfs of its own: its root can't be renamed and
# the app can't write in it, so nothing moves and nothing is planted.
case "$PL" in *not-moved*not-planted*) ok "/atrium can't be moved, nor a link planted in it" ;; *) bad "the app moved or planted: $PL" ;; esac
check "/atrium is a tmpfs in the app's jail" "1" "$(V "mount -p | awk '\$2 == \"/var/lib/atrium/jails/$STAY/atrium\" && \$3 == \"tmpfs\"' | wc -l" | tr -d ' ')"
# What the kernel says of mounting, asked by doing it: as the jail's root,
# with a static mount(8) (rescue's) copied into the jail, a tmpfs mount
# must be refused. jls is printed beside it: its two names for the flag
# disagreed on a classed jail (allow.mount true, allow.nomount true).
SJ=$(echo $STAY | tr . _)
echo "  jls: $(V "jls -n -j $SJ allow.mount allow.nomount enforce_statfs; jls -n -j con-$SJ allow.mount allow.nomount enforce_statfs" | tr '\n' ' ')"
# mount(8) runs mount_nullfs for a nullfs, looked up in /rescue first: the
# same crunched rescue binary, under that name, so the kernel is what refuses.
V "mkdir -p /var/lib/atrium/jails/$STAY/mount-test/x /var/lib/atrium/jails/$STAY/rescue && cp /rescue/mount /var/lib/atrium/jails/$STAY/mount-test/mount && cp /rescue/mount /var/lib/atrium/jails/$STAY/rescue/mount_nullfs"
echo "  per-file-system bits: $(V "jls -n -j $SJ | tr ' ' '\n' | grep '^allow.mount'" | tr '\n' ' ')"
for J in $SJ con-$SJ; do
  for FS in "tmpfs tmpfs" "nullfs /mount-test" "devfs devfs"; do
    set -- $FS
    M=$(V "jexec $J /mount-test/mount -t $1 $2 /mount-test/x 2>&1; echo rc=\$?" | tr '\n' ' ')
    case "$M" in *"rc=0"*) bad "root in $J mounted a $1: $M"; V "umount /var/lib/atrium/jails/$STAY/mount-test/x" ;; *"not permitted"*) ok "root in $J may not mount a $1" ;; *) bad "the $1 mount test in $J: $M" ;; esac
  done
done
V "rm -rf /var/lib/atrium/jails/$STAY/mount-test /var/lib/atrium/jails/$STAY/rescue"
check "the app's jail sees only its own mounts" "2" "$(V "jls -j $SJ enforce_statfs" | tr -d ' ')"
# The mounts are made when the app's jail is made (jaild, from the launch),
# so the plant matters at the next start: end the terminal, the console's
# shells and the app, then ask for a console, which starts the app again
# over the planted tree. The launcher is in front once the terminal is gone.
V "pkill -f atrium-term-socket; pkill -j $JID; pkill -f stay_probe" >/dev/null 2>&1
i=0; while [ $i -lt 40 ] && V "jls -N name | grep -q '$STAY'"; do sleep 2; i=$((i+2)); done
V "jls -N name | grep -q '$STAY'" && bad "the app's jails stayed: $(V "jls -N name jid | grep '$STAY'")" || ok "the app and its console are gone"
# The plant moved mount points with /atrium: teardown must find them by
# their kernel id, not by the path they were mounted at (it leads to the
# plant now), or a relaunch stacks on the survivors.
i=0; while [ $i -lt 20 ] && [ "$(V "mount -p | awk '\$2 ~ \"^/var/lib/atrium/jails/$STAY(/|\$)\"' | wc -l" | tr -d ' ')" != 0 ]; do sleep 2; i=$((i+2)); done
check "no mount of the app's outlived it, moved ones too" "0" "$(V "mount -p | awk '\$2 ~ \"^/var/lib/atrium/jails/$STAY(/|\$)\"' | wc -l" | tr -d ' ')"
# Removing the probe tree through the union root left whiteouts for it in
# alice's overlay. readdir hides them, so a later `rm -rf` of the overlay
# fails with ENOTEMPTY; with the union unmounted, undelete them by name.
V "rm -fW /home/alice/.atrium/apps/$STAY/mount-test /home/alice/.atrium/apps/$STAY/rescue"
press 60 60
i=0; while [ $i -lt 40 ] && [ "$(V "grep -c 'console-probe: $STAY ->' $B/launcher.log" | tr -d ' ')" -lt 3 ]; do sleep 2; i=$((i+2)); done
ANS=$(V "grep 'console-probe: $STAY ->' $B/launcher.log | tail -1" | sed 's/.*-> //')
check "the console was asked for again" "3" "$(V "grep -c 'console-probe: $STAY ->' $B/launcher.log" | tr -d ' ')"
echo "  its answer: $ANS"
echo "  jaild: $(V "grep -i 'outside the jail root\|resolves to' /var/log/atrium/jaild.log 2>/dev/null | tail -2")"
case "$ANS" in "ok "*) ok "the app started again and its console opened" ;; *) bad "the start after the plant: $ANS" ;; esac
echo "  portcullisd: $(V "grep '$STAY' $LOG | grep -i 'mount\|in the way\|did not start' | tail -2")"
check "nothing is mounted on the planted target" "0" "$(V "mount -p | awk '\$2 == \"/tmp/canary\"' | wc -l" | tr -d ' ')"
check "and nothing appeared in it" "0" "$(V "ls -A /tmp/canary | wc -l" | tr -d ' ')"

V "pkill -f console_probe; pkill -f stay_probe; pkill -f atrium-term-socket; pkill -x stoad; pkill -x horreumd" >/dev/null 2>&1
echo "console: $fails failed"
[ "$fails" -eq 0 ]
