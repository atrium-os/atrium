#!/bin/sh
# Stage the keyboard gate's binaries, praecod, forum-shelf, reminder_probe and
# lib/gate.sh in a private, marked disposable FreeBSD desktop. This advances its clock.
set -eu
D=$(pwd)
test -n "$1"
test "$(cat .isolated-gate)" = "$1"
test "$(uname -sm)" = "FreeBSD arm64"
. "$D/lib/gate.sh"
gate_begin calendar-reminders 23
marker=$1
cal() { sh "$D/calendar-installed-guest-check.sh" "$marker" "$@"; }
click() {
    printf '%s\n' "MOVE $1 $2" 'BTN 1 1' 'BTN 1 0' | nc -w 3 -N -U inject.sock
    sleep 1
}
for u in calsinkd calwork calpersonal calother calunknown calworkshelf; do
    id "$u" >/dev/null 2>&1 || pw useradd "$u" -d /nonexistent -s /usr/sbin/nologin
done
w=$(id -u calwork)
p=$(id -u calpersonal)
o=$(id -u calother)
x=$(id -u calunknown)
ws=$(id -u calworkshelf)
export FRESCOD_NOTIFY_UIDS="$ws"
cal keyboard-setup

sock=/atrium/sockets/notify/notify.sock
test ! -S "$sock"
install -d -m 755 -o calsinkd /atrium/sockets/notify

seat_dir=$(mktemp -d "$D/seat.XXXXXX")
chmod 755 "$seat_dir"
seat=$seat_dir/active-session
lock=$seat_dir/session-locked
quiet=$seat_dir/quiet.conf
printf 'calfixture\n' > "$seat"
chmod 644 "$seat"

reg=$D/sink-registry
: > "$reg"
start_praeco() {
    daemon -f -u calsinkd -o "$D/praeco.log" -p "$D/praeco.pid" \
        env PRAECO_SOCKET="$sock" PRAECO_APP_REGISTRY="$reg" \
        PRAECO_SUBSCRIBERS="$w,$p,$o,$x,$ws" \
        PRAECO_SEAT="$seat" PRAECO_QUIET_POLICY="$quiet" "$D/praecod"
    for i in $(jot 10); do test -S "$sock" && break; sleep 1; done
    test -S "$sock"
    chmod 666 "$sock"
    pid=$(cat praeco.pid)
    test "$(ps -p "$pid" -o comm=)" = praecod
}
restart_praeco() {
    old=$pid
    kill -TERM "$pid"
    for i in $(jot 10); do kill -0 "$old" 2>/dev/null || break; sleep 1; done
    if kill -0 "$old" 2>/dev/null; then gate_abort "old Praeco still running"; fi
    test ! -S "$sock" || unlink "$sock"
    start_praeco
    test "$old" != "$pid"
}
start_praeco
date -u 203110140800.00 >/dev/null
for persona in personal work; do cal keyboard-open "$persona"; done
work=org_atrium_calendar__p_work
personal=org_atrium_calendar
install_probe() {
    root=$(jls -j "$1" path)
    test -S "$root$sock"
    install -m 555 reminder_probe "$root/bin/reminder-probe"
}
install_probe "$work"
install_probe "$personal"
probe() { jexec -u "$(id -nu "$(cat "$1.uid")")" "$2" /bin/reminder-probe "$3" "${4-}" "${5-}" "${6-}" "${7-}" "${8-}" "${9-}"; }
registry() {
    cp /var/run/atrium/app-registry "$reg.new"
    printf '%s calfixture org.example.shelf persona=work\n' "$w" >> "$reg.new"
    printf '%s calfixture org.example.shelf\n' "$p" >> "$reg.new"
    printf '%s seconduser org.example.shelf persona=work\n' "$o" >> "$reg.new"
    printf '%s calfixture org.atrium.forum-shelf persona=work\n' "$ws" >> "$reg.new"
    mv "$reg.new" "$reg"
}
watch() { su -m "$1" -c "env PRAECO_SOCKET=$sock $D/reminder_probe watch $2 ${3:-5} ${4-}"; }
ordinary() { su -m "$1" -c "env PRAECO_SOCKET=$sock $D/reminder_probe history"; }
registry
probe personal "$personal" pin
signer=$(cat /etc/atrium/calendar-publisher)
store=/home/calfixture/.atrium/persona-apps/work/.fasti/$signer
mode=$(stat -f %Lp "$store")
service_jail=system-fasti--$(cat work.uid)
service_pid=$(pgrep -j "$service_jail" -x atrium-fastid)
wait_zone() {
    for i in $(jot 20); do
        if probe work "$work" zone "$1"; then return; fi
        sleep 1
    done
    return 1
}
chmod 500 "$store"
tzsetup -s Europe/Paris
wait_zone unavailable
probe personal "$personal" zone UTC
chmod "$mode" "$store"
wait_zone Europe/Paris
test "$(pgrep -j "$service_jail" -x atrium-fastid)" = "$service_pid"
tzsetup -s UTC
wait_zone UTC
ok "same Fasti process recovered from a failed zone write while pinned Personal stayed available"
sleep 3
probe work "$work" seed
click 60 60
click 600 270
click 445 340
snapshot=$store/calendar.json
test "$(tr ',' '\n' < "$snapshot" | grep -c '"received":null')" = 19
click 600 270
cp screen.png opt-in.png
click 445 340
test "$(tr ',' '\n' < "$snapshot" | grep -c '"received":null')" = 20
ok "the Work editor removed and restored one opt-in at the saved start"
probe personal "$personal" review 0 0
ok "twenty Work opt-ins survive a cancellation and Personal is empty"
cal keyboard-close work
watch calwork 0 2 > catch-up.log 2>&1 & catchup=$!
for i in $(jot 5); do grep -q READY catch-up.log && break; sleep 1; done
grep -q READY catch-up.log
date -u 203110140906.02 >/dev/null
for i in $(jot 15); do
    count=$(tr ',' '\n' < "$snapshot" | grep -Ec '"received":[0-9]+' || :)
    [ "$count" = 19 ] && break
    sleep 1
done
wait "$catchup"
grep -q 'PASS received 0 live reminders' catch-up.log
ok "already-connected Work receiver saw no live catch-up on two waits"
check "window closed at wake; Fasti recorded overdue occurrences" 19 "$count"
cal keyboard-open work
install_probe "$work"
registry
probe work "$work" review 1 18
probe personal "$personal" review 0 0
ok "one private Work review groups one current and eighteen ended reminders"
for attempt in 1 2; do ordinary calwork; ordinary calunknown; done
ok "two ordinary subscriber reconnects return no Calendar history"
cal keyboard-restart work
probe work "$work" review 1 18
ok "Fasti restart retains exactly nineteen receipts"
restart_praeco
ordinary calwork
ok "Praeco restart and reconnection produce no reminder replay"
date -u 203110140907.51 >/dev/null
watch calwork 1 > matched.log 2>&1 & mw=$!
watch calpersonal 0 > personal-sink.log 2>&1 & mp=$!
watch calother denied > other-sink.log 2>&1 & mo=$!
watch calunknown denied > unresolved.log 2>&1 & mx=$!
wait "$mx" || gate_abort "unresolved subscriber was not denied"
wait "$mo" || gate_abort "off-seat other-owner subscriber was not denied"
for f in matched.log personal-sink.log; do
    for i in $(jot 5); do grep -q READY "$f" && break; sleep 1; done
    grep -q READY "$f" || gate_abort "subscriber did not become ready: $f"
done
for child in "$mw" "$mp"; do wait "$child" || gate_abort "sink assertion failed"; done
grep -q 'PASS received 1 live reminders' matched.log
ok "fresh due reminder reached the registered Work sink once"
grep -q 'PASS received 0 live reminders' personal-sink.log
grep -q 'DENIED unresolved subscriber' other-sink.log
grep -q 'DENIED unresolved subscriber' unresolved.log
ok "same-owner Personal, other-owner off-seat Work and unresolved receivers excluded"
ordinary calunknown
ordinary calwork
probe work "$work" review 2 18
ok "the fresh private receipt persists and ordinary subscribers have no replay"
cal keyboard-restart work
restart_praeco
watch calwork 0 2
probe work "$work" review 2 18
probe personal "$personal" review 0 0
ok "restart after fresh delivery preserves all twenty receipts and persona isolation"
click 105 545
cp screen.png review.png
click 85 60
cp screen.png back.png

# --- Extended section 7.30 checks ---

# 14. Authoritative fail-closed seat checks (missing, empty, malformed, other-user).
rm -f "$seat"
watch calwork denied > seat-missing.log 2>&1
grep -q 'DENIED unresolved subscriber' seat-missing.log
probe work "$work" post-detail "OffSeat-Missing" "Room-1" not_allowed >/dev/null

: > "$seat"
chmod 644 "$seat"
watch calwork denied > seat-empty.log 2>&1
grep -q 'DENIED unresolved subscriber' seat-empty.log
probe personal "$personal" post-detail "OffSeat-Empty" "Room-1" not_allowed >/dev/null

printf 'calfixture\nseconduser\n' > "$seat"
watch calwork denied > seat-malformed.log 2>&1
grep -q 'DENIED unresolved subscriber' seat-malformed.log
probe work "$work" post-detail "OffSeat-Malformed" "Room-1" not_allowed >/dev/null

printf 'seconduser\n' > "$seat"
watch calwork denied > seat-other.log 2>&1
grep -q 'DENIED unresolved subscriber' seat-other.log
probe personal "$personal" post-detail "OffSeat-Other" "Room-1" not_allowed >/dev/null

printf 'calfixture\n' > "$seat"
chmod 644 "$seat"
restart_praeco
ok "missing, empty, malformed and wrong-user seat files fail closed at Praeco"

# 15. Per-persona quiet hours: Work suppressed with durable receipt; Personal delivers.
printf 'persona=work dnd\n' > "$quiet"
chmod 644 "$quiet"
probe work "$work" add-live 2031-10-14 550 570 "Quiet-Work-Sync" 1 >/dev/null
watch calwork 0 4 > quiet-work.log 2>&1 & qw=$!
for i in $(jot 5); do grep -q READY quiet-work.log && break; sleep 1; done
grep -q READY quiet-work.log || gate_abort "quiet-work watcher not ready"
date -u 203110140909.53 >/dev/null
wait "$qw" || gate_abort "quiet-work watch failed"
grep -q 'PASS received 0 live reminders' quiet-work.log
for i in $(jot 10); do
    if probe work "$work" check-review "Quiet-Work-Sync" present >/dev/null 2>&1; then break; fi
    sleep 1
done
probe work "$work" check-review "Quiet-Work-Sync" present >/dev/null

watch calpersonal 1 4 personal > quiet-pers.log 2>&1 & qp=$!
for i in $(jot 5); do grep -q READY quiet-pers.log && break; sleep 1; done
grep -q READY quiet-pers.log || gate_abort "quiet-pers watcher not ready"
probe personal "$personal" post-detail "Personal-Walk" "Park" ok >/dev/null
wait "$qp" || gate_abort "quiet-pers watch failed"
grep -q 'title=Personal-Walk' quiet-pers.log
ok "Work quiet hours suppress live Work alerts with durable receipt while Personal delivers"

# 16. Corrupt quiet-hours policy fails closed to quiet across personas.
printf 'garbled invalid quiet rule\n' > "$quiet"
chmod 644 "$quiet"
probe personal "$personal" post-detail "Blocked-Personal" "Home" quiet >/dev/null
rm -f "$quiet"
ok "corrupt quiet-hours policy fails closed to quiet across personas"

# 17. Lock-screen wire redaction and corrupt lock file fail closed while keeping private review.
printf 'calfixture\n' > "$lock"
chmod 644 "$lock"
probe work "$work" add-live 2031-10-14 552 580 "Confidential-Board-Call" 1 >/dev/null
watch calwork 1 5 locked > locked-watch.log 2>&1 & lw=$!
for i in $(jot 5); do grep -q READY locked-watch.log && break; sleep 1; done
grep -q READY locked-watch.log || gate_abort "locked watcher not ready"
date -u 203110140911.53 >/dev/null
wait "$lw" || gate_abort "locked watch failed"
grep -q 'title=Reminder' locked-watch.log
if grep -q 'Confidential-Board-Call' locked-watch.log; then
    gate_abort "locked wire delivery leaked private title"
fi
probe work "$work" check-review "Confidential-Board-Call" present >/dev/null

printf '\377\376' > "$lock"
chmod 644 "$lock"
watch calwork 1 4 locked > corrupt-lock-watch.log 2>&1 & clw=$!
for i in $(jot 5); do grep -q READY corrupt-lock-watch.log && break; sleep 1; done
grep -q READY corrupt-lock-watch.log || gate_abort "corrupt-lock watcher not ready"
probe work "$work" post-detail "Secret-Merger" "Suite-9" ok >/dev/null
wait "$clw" || gate_abort "corrupt-lock watch failed"
grep -q 'title=Reminder' corrupt-lock-watch.log
rm -f "$lock"
restart_praeco
ok "locked seat and corrupt lock file redact live reminder details while keeping private review"

# 18. Bounded snooze RPC enforces locked seat, corrupt lock, wrong persona, bounds, and single-use.
watch calwork 1 4 title=Probe-Snooze > snz-watch.log 2>&1 & sw=$!
for i in $(jot 5); do grep -q READY snz-watch.log && break; sleep 1; done
grep -q READY snz-watch.log || gate_abort "snz watcher not ready"
probe work "$work" post-detail "Probe-Snooze" "Room-2" ok > post-snz.log
wait "$sw" || gate_abort "snz watch failed"
snz_id=$(sed -n 's/^DELIVERED id=\([0-9]*\).*/\1/p' post-snz.log | head -1)
test -n "$snz_id"
test "$snz_id" -gt 0

su -m calwork -c "env PRAECO_SOCKET=$sock $D/reminder_probe snooze-rpc $snz_id 59 err" >/dev/null
su -m calwork -c "env PRAECO_SOCKET=$sock $D/reminder_probe snooze-rpc $snz_id 86401 err" >/dev/null
printf 'calfixture\n' > "$lock"
chmod 644 "$lock"
su -m calwork -c "env PRAECO_SOCKET=$sock $D/reminder_probe snooze-rpc $snz_id 600 not_allowed" >/dev/null
printf '\377\376' > "$lock"
chmod 644 "$lock"
su -m calwork -c "env PRAECO_SOCKET=$sock $D/reminder_probe snooze-rpc $snz_id 600 not_allowed" >/dev/null
rm -f "$lock"
su -m calpersonal -c "env PRAECO_SOCKET=$sock $D/reminder_probe snooze-rpc $snz_id 600 not_allowed" >/dev/null
su -m calwork -c "env PRAECO_SOCKET=$sock $D/reminder_probe snooze-rpc $snz_id 600 ok" >/dev/null
su -m calwork -c "env PRAECO_SOCKET=$sock $D/reminder_probe snooze-rpc $snz_id 600 not_yours" >/dev/null
ok "bounded snooze refuses locked seat, corrupt lock, wrong persona, out-of-range duration and replay"

# 19 & 20. Real Forum Shelf locked/unlocked presentation & Snooze 10m -> Praeco -> Calendar -> Fasti -> Restart -> Wake.
start_shelf() {
    daemon -f -u calworkshelf -o "$D/shelf.log" -p "$D/shelf.pid" \
        env FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock \
        PRAECO_SOCKET="$sock" \
        SHELF_SEAT="$seat" \
        SHELF_QUIET_POLICY="$quiet" \
        SHELF_FRESCOD_ACTIVATION="$D/act.sock" \
        SHELF_PERSONA=work \
        "$D/forum-shelf"
    sleep 3
    test -f "$D/shelf.pid"
    shelf_pid=$(cat "$D/shelf.pid")
    kill -0 "$shelf_pid"
}
stop_shelf() {
    if [ -f "$D/shelf.pid" ]; then
        sp=$(cat "$D/shelf.pid")
        kill -TERM "$sp" 2>/dev/null || :
        for i in $(jot 10); do kill -0 "$sp" 2>/dev/null || break; sleep 1; done
        rm -f "$D/shelf.pid"
    fi
}
start_shelf

printf 'calfixture\n' > "$lock"
chmod 644 "$lock"
before_locked=$(grep -c 'ShownRedactedLocked' "$D/shelf.log" 2>/dev/null || :)
probe work "$work" add-live 2031-10-14 555 585 "Locked-Shelf-Secret" 1 >/dev/null
date -u 203110140914.53 >/dev/null
for i in $(jot 40); do
    now_locked=$(grep -c 'ShownRedactedLocked' "$D/shelf.log" 2>/dev/null || :)
    [ "$now_locked" -gt "$before_locked" ] && break
    sleep 0.5
done
test "$now_locked" -gt "$before_locked"
cp screen.png shelf-locked.png
rm -f "$lock"

before_unlocked=$(grep -c 'ShownUnlocked' "$D/shelf.log" 2>/dev/null || :)
probe work "$work" add-live 2031-10-14 557 590 "Shelf-Snooze-Sync" 1 >/dev/null
date -u 203110140916.53 >/dev/null
for i in $(jot 40); do
    now_unlocked=$(grep -c 'ShownUnlocked' "$D/shelf.log" 2>/dev/null || :)
    [ "$now_unlocked" -gt "$before_unlocked" ] && break
    sleep 0.5
done
test "$now_unlocked" -gt "$before_unlocked"
cp screen.png shelf-unlocked.png
ok "real Forum Shelf renders locked redaction and unlocked Snooze toast"

# Click Snooze 10m button on Forum Shelf toast (top-right notification band).
click 998 68
for i in $(jot 20); do
    if probe work "$work" check-review "Shelf-Snooze-Sync" snoozed >/dev/null 2>&1; then break; fi
    sleep 0.5
done
grep -q 'Snoozed' "$D/shelf.log"
probe work "$work" check-review "Shelf-Snooze-Sync" snoozed >/dev/null

# Restart Fasti & Praeco, restart Forum Shelf, confirm snooze persists with zero replay, then wake +10m.
stop_shelf
cal keyboard-restart work
restart_praeco
start_shelf
grep -q 'snooze_until' "$snapshot"
probe work "$work" check-review "Shelf-Snooze-Sync" snoozed >/dev/null

before_wake=$(grep -c 'ShownUnlocked' "$D/shelf.log" 2>/dev/null || :)
date -u 203110140926.53 >/dev/null
for i in $(jot 40); do
    now_wake=$(grep -c 'ShownUnlocked' "$D/shelf.log" 2>/dev/null || :)
    [ "$now_wake" -gt "$before_wake" ] && break
    sleep 0.5
done
test "$now_wake" -gt "$before_wake"
cp screen.png shelf-snooze-wake.png
for i in $(jot 10); do
    if probe work "$work" check-review "Shelf-Snooze-Sync" unsnoozed >/dev/null 2>&1; then break; fi
    sleep 0.5
done
probe work "$work" check-review "Shelf-Snooze-Sync" unsnoozed >/dev/null
stop_shelf
ok "Forum Shelf Snooze 10m persists snooze_until in Fasti across restart and wakes once without replay"

# 21. Calendar private review Snooze 10m succeeds on live item and refuses ended meeting.
probe work "$work" snooze "Shelf-Snooze-Sync" 600 >/dev/null
probe work "$work" snooze "Synthetic reminder 0" 600 expect-err >/dev/null
ok "Calendar private review Snooze 10m succeeds on live item and refuses ended meeting"

# 22. Whole-series opt-in tracks moved occurrence, skips cancelled and muted slots, and toggles off cleanly.
restart_praeco
probe work "$work" seed-series 2031-10-15 600 630 "Weekly-Sync" 1 1 1 >/dev/null
grep -q '"series_reminders":' "$snapshot"

watch calwork 1 5 title=Weekly-Sync > series-w1.log 2>&1 & sw1=$!
for i in $(jot 5); do grep -q READY series-w1.log && break; sleep 1; done
date -u 203110150959.54 >/dev/null
wait "$sw1" || gate_abort "series w1 watch failed"
grep -q 'PASS received 1 live reminders' series-w1.log

watch calwork 0 2 > series-w2-old.log 2>&1 & sw2o=$!
for i in $(jot 5); do grep -q READY series-w2-old.log && break; sleep 1; done
date -u 203110220959.54 >/dev/null
wait "$sw2o" || gate_abort "series w2-old watch failed"
grep -q 'PASS received 0 live reminders' series-w2-old.log

watch calwork 1 5 title=Weekly-Sync > series-w2-moved.log 2>&1 & sw2m=$!
for i in $(jot 5); do grep -q READY series-w2-moved.log && break; sleep 1; done
date -u 203110231029.54 >/dev/null
wait "$sw2m" || gate_abort "series w2-moved watch failed"
grep -q 'PASS received 1 live reminders' series-w2-moved.log

watch calwork 0 2 > series-w3-cancel.log 2>&1 & sw3=$!
for i in $(jot 5); do grep -q READY series-w3-cancel.log && break; sleep 1; done
date -u 203110290959.54 >/dev/null
wait "$sw3" || gate_abort "series w3-cancel watch failed"
grep -q 'PASS received 0 live reminders' series-w3-cancel.log

watch calwork 0 2 > series-w4-mute.log 2>&1 & sw4=$!
for i in $(jot 5); do grep -q READY series-w4-mute.log && break; sleep 1; done
date -u 203111050959.54 >/dev/null
wait "$sw4" || gate_abort "series w4-mute watch failed"
grep -q 'PASS received 0 live reminders' series-w4-mute.log

watch calwork 1 5 title=Weekly-Sync > series-w5.log 2>&1 & sw5=$!
for i in $(jot 5); do grep -q READY series-w5.log && break; sleep 1; done
date -u 203111120959.54 >/dev/null
wait "$sw5" || gate_abort "series w5 watch failed"
grep -q 'PASS received 1 live reminders' series-w5.log

probe work "$work" series-reminder 2031-10-15 "Weekly-Sync" off >/dev/null
if grep -q '"series_reminders":' "$snapshot"; then
    gate_abort "series_reminders not cleared when toggled off"
fi
ok "whole-series opt-in tracks moved occurrence, skips cancelled and muted slots, and toggles off cleanly"

# 23. Snapshot v16 caps receipt history at 256 with fired_through_due watermark, avoids starvation, and restarts without replay.
restart_praeco
probe work "$work" seed-staggered 2031-11-17 >/dev/null
date -u 203206292000.00 >/dev/null
for i in $(jot 20); do
    if grep -q '"version":16' "$snapshot" && grep -q '"fired_through_due":' "$snapshot"; then break; fi
    sleep 1
done
"$D/reminder_probe" verify-v16 "$snapshot" >/dev/null

probe work "$work" add-live 2032-07-05 600 630 "Week-33-One-Off" 1 >/dev/null
watch calwork 1 5 title=Week-33-One-Off > w33.log 2>&1 & sw33=$!
for i in $(jot 5); do grep -q READY w33.log && break; sleep 1; done
date -u 203207050959.54 >/dev/null
wait "$sw33" || gate_abort "week 33 one-off watch failed"
grep -q 'PASS received 1 live reminders' w33.log

date -u 203207051035.00 >/dev/null
for i in $(jot 10); do
    if "$D/reminder_probe" verify-v16 "$snapshot" >/dev/null 2>&1; then break; fi
    sleep 1
done
"$D/reminder_probe" verify-v16 "$snapshot" > v16.log
grep -q 'receipts=256' v16.log

cal keyboard-restart work
restart_praeco
watch calwork 0 2 > no-replay.log 2>&1
grep -q 'PASS received 0 live reminders' no-replay.log
ok "snapshot v16 caps receipt history at 256 with fired_through_due watermark, avoids starvation, and restarts without replay"

gate_end
