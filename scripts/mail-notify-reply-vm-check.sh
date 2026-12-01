#!/bin/sh
# Live installed Mail notification-Reply focus check with Forum and the jailed
# shelf (docs/spec/mail.md §12, docs/spec/tabula.md §5.5):
#
#   1. Starts atrium-jaild, portcullisd, frescod (FRESCOD_SPLIT=1), forum-wm,
#      praecod, a synthetic JMAP/SSE courier (notify_reply_fixture), and the
#      jailed signed forum-shelf (notification-shelf = true, no ostiarius mount).
#   2. Installs and launches signed org.atrium.mail (Personal, plain store ok)
#      with one older seen message in INBOX, then launches org.example.cover so
#      Cover holds keyboard focus in front of Mail.
#   3. Triggers delivery of a fresh unread message ("Priya" / "Project Lunch")
#      over the synthetic JMAP/SSE courier; Mail posts the notification with
#      Archive, Mark read, and Reply.
#   4. Clicks "Reply" on the jailed shelf toast via FRESCOD_INPUT_SOCK; verifies
#      praecod spends the granted activation press, delivers "reply.<msg>" to
#      Mail, Mail opens its compose window (760x640) and calls raise, and
#      forum-wm focuses that compose surface via WindowActivate.
set -eu

d=${1:-/root/mail-notify-stage}

. "$d/lib/gate.sh"
gate_begin mail-notify-reply 15
work=$(mktemp -d "${TMPDIR:-/tmp}/mail-notify-reply-work.XXXXXX") || gate_abort "mktemp failed"

test "$(uname -s)/$(uname -m)" = FreeBSD/arm64 || gate_abort "expected FreeBSD/arm64"
test "$(id -u)" = 0 || gate_abort "must run as root"
for bin in atrium-jaild portcullisd portcullis opifex frescod fresco-renderer forum-wm \
    praecod forum-shelf praeco-demo atrium-mail mail-parse-jail mail-sync-worker \
    mail-office-copy notify_reply_fixture forum-shelf-reminders; do
    test -x "$d/$bin" || gate_abort "missing executable $d/$bin"
done

root_fs=$(mount -p | awk '$2 == "/" {print $3}')
created_volumes_policy=0

cleanup() {
    for p in atrium-mail mail-sync-worker mail-parse-jail praeco-demo forum-shelf \
             praecod forum-wm frescod fresco-renderer notify_reply_fixture \
             portcullisd atrium-jaild; do
        pkill -x "$p" 2>/dev/null || true
    done
    sleep 1
    for j in $(jls name 2>/dev/null | grep -E 'atrium|forum-shelf|example\.cover' || true); do
        jail -r "$j" 2>/dev/null || true
    done
    if [ "${created_volumes_policy:-0}" = 1 ]; then
        rm -f /etc/atrium/volumes.policy.toml
    fi
}
on_exit() {
    cleanup
    case "${work:-}" in
        */mail-notify-reply-work.*) rm -rf "$work" ;;
    esac
}
trap on_exit EXIT

ensure_user() {
    id "$1" >/dev/null 2>&1 || pw useradd "$1" -u "$2" -d /nonexistent -s /usr/sbin/nologin
    test "$(id -u "$1")" = "$2"
}
ensure_user _jaild 65001
ensure_user _portcullis 65002
ensure_user _frescod 65010
ensure_user _praeco 65015
ensure_user _limen 65022
ensure_user _opifex 65041
ensure_user _opifexsheet 65042

person=mailnotify
if ! id "$person" >/dev/null 2>&1; then
    pw useradd "$person" -m -d "/home/$person" -s /bin/sh
fi
install -d -o "$person" -m 755 "/home/$person" "/var/db/atrium/$person"
install -d -m 755 /etc/atrium /usr/local/etc/atrium /usr/local/bin /var/run/atrium /var/db/atrium /var/lib/atrium/apps

if [ -f "$d/jaild.policy.toml" ]; then
    install -m 0644 "$d/jaild.policy.toml" /etc/atrium/jaild.policy.toml
    if [ "$(sysctl -n kern.racct.enable 2>/dev/null || echo 0)" = 1 ] && ! grep -q '^allow_rctl' /etc/atrium/jaild.policy.toml; then
        printf '\n[resource_control]\nallow_rctl = true\n' >>/etc/atrium/jaild.policy.toml
    fi
fi
if [ -f "$d/devfs.rules" ]; then
    install -m 0644 "$d/devfs.rules" /usr/local/etc/atrium/devfs.rules
    sh -c '. /etc/rc.subr; load_rc_config devfs; devfs_rulesets="/etc/defaults/devfs.rules /etc/devfs.rules /usr/local/etc/atrium/devfs.rules"; devfs_init_rulesets'
fi
if [ -d "$d/fonts" ]; then
    mkdir -p /usr/local/share/fonts/ibm-plex
    cp "$d/fonts/"*.ttf /usr/local/share/fonts/ibm-plex/
    chmod 0644 /usr/local/share/fonts/ibm-plex/*.ttf
fi
install -m 0555 "$d/atrium-jaild" /usr/local/bin/atrium-jaild
install -m 0555 "$d/portcullisd" /usr/local/bin/portcullisd
install -m 0555 "$d/portcullis" /usr/local/bin/portcullis
install -m 0555 "$d/opifex" /usr/local/bin/opifex

for service in atrium-portcullisd-bootstrap atrium-portcullisd-daemon atrium-jaild; do
    if service "$service" status >/dev/null 2>&1; then service "$service" stop || true; fi
done
cleanup

if [ "$root_fs" != tessera ] && [ ! -e /etc/atrium/volumes.policy.toml ]; then
    mkdir -p /etc/atrium
    printf 'schema_version = 1\nplain_app_data = true\n' >/etc/atrium/volumes.policy.toml
    chmod 0644 /etc/atrium/volumes.policy.toml
    created_volumes_policy=1
fi

for sdir in fresco fresco-wm forum-ctl forum-status display-settings fresco-activation \
            notify portcullis arca arca-courier limen ostiarius; do
    mkdir -p "/atrium/sockets/$sdir"
    chmod 0755 "/atrium/sockets/$sdir"
done
chown _praeco /atrium/sockets/notify
rm -f /atrium/sockets/fresco/fresco.sock \
      /atrium/sockets/fresco-wm/fresco-wm.sock \
      /atrium/sockets/forum-ctl/forum-ctl.sock \
      /atrium/sockets/forum-status/forum-status.sock \
      /atrium/sockets/display-settings/display-settings.sock \
      /atrium/sockets/fresco-activation/fresco-activation.sock \
      /atrium/sockets/notify/notify.sock \
      /atrium/sockets/portcullis/portcullis.sock \
      /atrium/sockets/arca-courier/courierd.sock \
      /var/run/atrium/jaild.sock

# Verify Mail Reply button hit region in ShelfView directly on FreeBSD.
"$d/forum-shelf-reminders" mail_reply_action_button_hit_region --exact --nocapture >"$work/shelf-rect.out" 2>&1
rect_line=$(grep 'SHELF_MAIL_REPLY_RECT ' "$work/shelf-rect.out" || true)
test -n "$rect_line" && ok "ShelfView Mail Reply hit-region measured ($rect_line)" || gate_abort "missing SHELF_MAIL_REPLY_RECT"
REP_DX=$(printf '%s' "$rect_line" | sed -n 's/.*mid=(\([0-9]*\),\([0-9]*\)).*/\1/p')
REP_DY=$(printf '%s' "$rect_line" | sed -n 's/.*mid=(\([0-9]*\),\([0-9]*\)).*/\2/p')
test -n "$REP_DX" && test -n "$REP_DY" || gate_abort "could not parse REP_DX/REP_DY from $rect_line"

wait_socket() {
    for _ in $(jot 60); do
        if [ -S "$1" ]; then return 0; fi
        sleep 0.25
    done
    return 1
}

wait_log() {
    file=$1; pat=$2; limit=${3:-80}
    for _ in $(jot "$limit"); do
        if [ -f "$file" ] && grep -Eq "$pat" "$file"; then return 0; fi
        sleep 0.25
    done
    return 1
}

daemon -f -o "$work/jaild.log" "$d/atrium-jaild" serve --policy /etc/atrium/jaild.policy.toml --socket /var/run/atrium/jaild.sock --state "$work/jaild.state.toml"
wait_socket /var/run/atrium/jaild.sock || gate_abort "jaild socket did not appear"
ok "atrium-jaild started"

daemon -f -o "$work/portcullisd.log" "$d/portcullisd" --socket /atrium/sockets/portcullis/portcullis.sock
wait_socket /atrium/sockets/portcullis/portcullis.sock || gate_abort "portcullisd socket did not appear"
chmod 0666 /atrium/sockets/portcullis/portcullis.sock
ok "portcullisd started"

# Sign and install org.atrium.forum-shelf, org.atrium.mail, and org.example.cover.
openssl ecparam -name prime256v1 -genkey -noout -out "$work/e2e-key.pem"
openssl ec -in "$work/e2e-key.pem" -pubout -out "$work/e2e-pub.pem" 2>/dev/null
mkdir -p /etc/atrium/publishers
cp "$work/e2e-pub.pem" /etc/atrium/publishers/mail-notify-e2e.pem
chmod 0644 /etc/atrium/publishers/mail-notify-e2e.pem

install_bundle() {
    app_id=$1; dir=$2
    "$d/opifex" uninstall "$app_id" >/dev/null 2>&1 || true
    openssl dgst -sha256 -sign "$work/e2e-key.pem" -out "$dir/atrium.toml.sig" "$dir/atrium.toml"
    "$d/opifex" install "$dir"
    su -m "$person" -c "$d/portcullis policy grant $app_id"
}

mkdir -p "$work/b-shelf/bin"
cp "$d/forum-shelf" "$work/b-shelf/bin/forum-shelf"
cp "$d/forum-shelf.atrium.toml" "$work/b-shelf/atrium.toml"
install_bundle org.atrium.forum-shelf "$work/b-shelf"

mkdir -p "$work/b-mail/bin"
cp "$d/atrium-mail" "$work/b-mail/bin/atrium-mail"
cp "$d/mail-parse-jail" "$work/b-mail/bin/mail-parse-jail"
cp "$d/mail-sync-worker" "$work/b-mail/bin/mail-sync-worker"
cp "$d/mail-office-copy" "$work/b-mail/bin/mail-office-copy"
cp "$d/mail.atrium.toml" "$work/b-mail/atrium.toml"
install_bundle org.atrium.mail "$work/b-mail"

mkdir -p "$work/b-cover/bin"
cp "$d/praeco-demo" "$work/b-cover/bin/cover"
cat >"$work/b-cover/atrium.toml" <<'TOML'
[app]
id = "org.example.cover"
name = "Cover"
version = "1.0.0"
entry = "bin/cover"

[capabilities]
graphics = "fresco"
notify = true
network = "none"
TOML
install_bundle org.example.cover "$work/b-cover"

grep -q 'notification-shelf = true' /var/lib/atrium/apps/org.atrium.forum-shelf/atrium.toml \
    && grep -q 'notify = true' /var/lib/atrium/apps/org.atrium.mail/atrium.toml \
    && ok "signed shelf (notification-shelf), Mail, and Cover bundles installed" \
    || gate_abort "installed manifests missing required capabilities"

# Dry-run launch shelf and Mail so portcullisd assigns lasting app UIDs and
# initializes Mail's overlay directory before we seed its store.
su -m "$person" -c "$d/portcullis launch --no-prompt org.atrium.forum-shelf" >"$work/shelf-dry.log" 2>&1 &
wait_log "$work/portcullisd.log" 'org\.atrium\.forum-shelf as uid [0-9]+' || gate_abort "no uid for forum-shelf"
SU=$(grep -o 'org\.atrium\.forum-shelf as uid [0-9]*' "$work/portcullisd.log" | tail -1 | grep -o '[0-9]*$')
pkill -x forum-shelf 2>/dev/null || true
sleep 1
for j in $(jls name 2>/dev/null | grep forum-shelf || true); do jail -r "$j" 2>/dev/null || true; done

su -m "$person" -c "$d/portcullis launch --no-prompt org.atrium.mail" >"$work/mail-dry.log" 2>&1 &
wait_log "$work/portcullisd.log" 'org\.atrium\.mail as uid [0-9]+' || gate_abort "no uid for org.atrium.mail"
MU=$(grep -o 'org\.atrium\.mail as uid [0-9]*' "$work/portcullisd.log" | tail -1 | grep -o '[0-9]*$')
pkill -x atrium-mail 2>/dev/null || true
sleep 1
for j in $(jls name 2>/dev/null | grep atrium_mail || true); do jail -r "$j" 2>/dev/null || true; done

mu_home=$(pw usershow -u "$MU" | awk -F: '{print $9}')
test -n "$mu_home" || mu_home=/nonexistent
mu_home_rel=${mu_home#/}
mail_store_host="/home/$person/.atrium/apps/org.atrium.mail/$mu_home_rel/.local/share/atrium-mail"
mkdir -p "$mail_store_host"
"$d/notify_reply_fixture" seed "$mail_store_host" "$d/mail-parse-jail" >"$work/seed.log" 2>&1
grep -q 'NOTIFY_FIXTURE_SEED_OK' "$work/seed.log" && ok "seeded Personal JMAP account + baseline seen message (Mail uid $MU)" \
    || gate_abort "seed failed: $(cat "$work/seed.log")"
chown -R "$MU:$MU" "/home/$person/.atrium/apps/org.atrium.mail/$mu_home_rel"

# Active unlocked seat on host (outside shelf's jail).
printf '%s\n' "$person" >/atrium/sockets/ostiarius/active-session
chmod 0644 /atrium/sockets/ostiarius/active-session
rm -f /atrium/sockets/ostiarius/session-locked

PU=$(id -u _praeco)
daemon -f -o "$work/frescod.log" env \
    RUST_LOG=warn \
    FRESCOD_SPLIT=1 \
    FRESCOD_RENDERER=compute \
    FRESCOD_RENDERER_LAUNCHER=unconfined \
    FRESCOD_RENDERER_BIN="$d/fresco-renderer" \
    FRESCOD_HEADLESS_PNG="$work/screen" \
    FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock \
    FRESCOD_WM_SOCK=/atrium/sockets/fresco-wm/fresco-wm.sock \
    FRESCOD_ACTIVATION_SOCK=/atrium/sockets/fresco-activation/fresco-activation.sock \
    FRESCOD_NOTIFY_UIDS="$SU" \
    FRESCOD_FORUM_UID="$SU" \
    FRESCOD_ACTIVATION_UIDS="0=open+console+approve+link,$PU=action" \
    FRESCOD_INJECT_ACTIVATION=1 \
    FRESCOD_TOKEN_LIFE_MS=15000 \
    FRESCOD_INPUT_SOCK="$work/inject.sock" \
    "$d/frescod"
wait_socket /atrium/sockets/fresco/fresco.sock || gate_abort "fresco.sock missing"
wait_socket /atrium/sockets/fresco-wm/fresco-wm.sock || gate_abort "fresco-wm.sock missing"
wait_socket /atrium/sockets/fresco-activation/fresco-activation.sock || gate_abort "fresco-activation.sock missing"
wait_socket "$work/inject.sock" || gate_abort "inject.sock missing"
chmod 0666 /atrium/sockets/fresco/fresco.sock /atrium/sockets/fresco-activation/fresco-activation.sock "$work/inject.sock"

daemon -f -o "$work/wm.log" env \
    FRESCO_WM_SOCKET=/atrium/sockets/fresco-wm/fresco-wm.sock \
    FORUM_CTL_SOCKET=/atrium/sockets/forum-ctl/forum-ctl.sock \
    "$d/forum-wm"
wait_log "$work/wm.log" 'declared layout' || gate_abort "forum-wm did not declare initial layout"

daemon -f -o "$work/praecod.log" -u _praeco env \
    PRAECO_SOCKET=/atrium/sockets/notify/notify.sock \
    PRAECO_SUBSCRIBERS="$SU" \
    PRAECO_SEAT=/atrium/sockets/ostiarius/active-session \
    PRAECO_FRESCOD_ACTIVATION=/atrium/sockets/fresco-activation/fresco-activation.sock \
    "$d/praecod"
wait_socket /atrium/sockets/notify/notify.sock || gate_abort "notify.sock missing"
chmod 0666 /atrium/sockets/notify/notify.sock

daemon -f -o "$work/courier.log" "$d/notify_reply_fixture" courier \
    /atrium/sockets/arca-courier/courierd.sock "$work/trigger"
wait_socket /atrium/sockets/arca-courier/courierd.sock || gate_abort "courierd.sock missing"
chown "$MU:$MU" /atrium/sockets/arca-courier/courierd.sock
chmod 0600 /atrium/sockets/arca-courier/courierd.sock

# Start jailed forum-shelf.
daemon -f -o "$work/shelf.log" su -m "$person" -c "$d/portcullis launch --no-prompt org.atrium.forum-shelf"
sleep 2
sh_info=$(ps -o jid= -o uid= -p "$(pgrep -x forum-shelf | head -1)" 2>/dev/null || true)
sh_jid=$(printf '%s' "$sh_info" | awk '{print $1}')
sh_uid=$(printf '%s' "$sh_info" | awk '{print $2}')
if [ -n "$sh_jid" ] && [ "$sh_jid" != 0 ] && [ "$sh_uid" = "$SU" ]; then
    ok "forum-shelf runs in jail $sh_jid as uid $SU"
else
    bad "forum-shelf jail/uid unexpected: '$sh_info'"
fi

shelf_mounts=$(mount -p | awk '$2 ~ /forum-shelf.*\/atrium\/sockets\// {print $2}' | sed 's#.*/atrium/sockets/##' | sort | tr '\n' ' ')
case "$shelf_mounts" in
    *fresco-activation*notify*)
        if printf '%s' "$shelf_mounts" | grep -q ostiarius; then
            bad "shelf jail unexpectedly mounts ostiarius: $shelf_mounts"
        else
            ok "shelf jail mounts fresco-activation + notify without ostiarius ($shelf_mounts)"
        fi
        ;;
    *)
        bad "shelf jail missing required sockets: '$shelf_mounts'"
        ;;
esac

wait_surface() {
    uid=$1; extra=${2:-}
    for _ in $(jot 80); do
        "$d/notify_reply_fixture" probe list /atrium/sockets/fresco-wm/fresco-wm.sock >"$work/surfaces.txt" 2>/dev/null || true
        if grep -q "uid=$uid " "$work/surfaces.txt"; then
            if [ -z "$extra" ] || grep "uid=$uid " "$work/surfaces.txt" | grep -q "$extra"; then
                return 0
            fi
        fi
        sleep 0.25
    done
    return 1
}

wait_surface "$SU" "role=Notification" || gate_abort "shelf surface did not appear"
ok "shelf Notification surface visible in compositor"

# Launch installed org.atrium.mail (Personal).
daemon -f -o "$work/mail.log" su -m "$person" -c "$d/portcullis launch --no-prompt org.atrium.mail"
wait_surface "$MU" || gate_abort "Mail main window did not appear"
mail_main_sid=$(awk -v u="uid=$MU" '$0 ~ u" " {sub("surface=","",$1); print $1; exit}' "$work/surfaces.txt")
wait_log "$work/wm.log" "focus=$mail_main_sid(\$|[^0-9])" || gate_abort "forum-wm did not focus Mail main window ($mail_main_sid)"
mail_info=$(ps -o jid= -o uid= -p "$(pgrep -x atrium-mail | head -1)" 2>/dev/null || true)
mail_jid=$(printf '%s' "$mail_info" | awk '{print $1}')
mail_uid=$(printf '%s' "$mail_info" | awk '{print $2}')
if [ -n "$mail_jid" ] && [ "$mail_jid" != 0 ] && [ "$mail_uid" = "$MU" ]; then
    ok "installed Mail runs in jail $mail_jid as uid $MU (surface $mail_main_sid)"
else
    bad "Mail jail/uid unexpected: '$mail_info'"
fi

# Launch Cover in front so Mail is no longer focused.
daemon -f -o "$work/cover.log" su -m "$person" -c "$d/portcullis launch --no-prompt org.example.cover"
wait_log "$work/portcullisd.log" 'org\.example\.cover as uid [0-9]+' || gate_abort "no uid for org.example.cover"
CU=$(grep -o 'org\.example\.cover as uid [0-9]*' "$work/portcullisd.log" | tail -1 | grep -o '[0-9]*$')
wait_surface "$CU" || gate_abort "Cover surface did not appear"
cover_sid=$(awk -v u="uid=$CU" '$0 ~ u" " {sub("surface=","",$1); print $1; exit}' "$work/surfaces.txt")
wait_log "$work/wm.log" "focus=$cover_sid(\$|[^0-9])" || gate_abort "forum-wm did not focus Cover ($cover_sid)"
sleep 1
test "$cover_sid" != "$mail_main_sid" && ok "Cover focused in front ($cover_sid != Mail $mail_main_sid)" \
    || bad "Cover surface matched Mail surface"

# Trigger fresh unread message over SSE and wait for courier sync + toast render.
before_png_hash=$(sha256 -q "$work/screen.png" 2>/dev/null || echo none)
touch "$work/trigger"
wait_log "$work/courier.log" 'pushed SSE Email state s2' 80 || gate_abort "courier did not push SSE s2"
# Wait for Mail's notifier (5s poll) to post and shelf to render updated frame.
toast_rendered=0
for _ in $(jot 40); do
    sleep 0.5
    cur_hash=$(sha256 -q "$work/screen.png" 2>/dev/null || echo none)
    if [ "$cur_hash" != "$before_png_hash" ] && [ "$cur_hash" != none ]; then
        toast_rendered=1
        break
    fi
done
if [ "$toast_rendered" = 1 ]; then
    cp "$work/screen.png" "$work/1-toast.png"
    ok "synthetic message synced via SSE and shelf updated display (1-toast.png)"
else
    bad "display did not update after SSE s2 push"
fi

# Click Reply on the jailed shelf toast.
f0=$(grep -c 'focus surface' "$work/wm.log" || true)
"$d/notify_reply_fixture" probe click /atrium/sockets/fresco-wm/fresco-wm.sock "$work/inject.sock" "$SU" "$REP_DX" "$REP_DY" >"$work/click.out"

wait_log "$work/praecod.log" "action \"reply\\.[0-9]+\" on [0-9]+ for org\\.atrium\\.mail \\(uid $MU\\): delivered" 60 \
    && ok "praecod spent granted press and delivered reply.<msg> to Mail" \
    || bad "praecod did not deliver reply action ($(tail -5 "$work/praecod.log" | tr '\n' ';'))"

wait_log "$work/praecod.log" "raised uid $MU's window for its action on [0-9]+" 60 \
    && ok "praecod raised Mail's window after compose paint" \
    || bad "praecod did not record raise for Mail uid $MU ($(tail -5 "$work/praecod.log" | tr '\n' ';'))"

compose_sid=""
for _ in $(jot 80); do
    "$d/notify_reply_fixture" probe list /atrium/sockets/fresco-wm/fresco-wm.sock >"$work/surfaces.txt" 2>/dev/null || true
    compose_sid=$(awk -v u="uid=$MU" -v main="$mail_main_sid" '$0 ~ u" " {sub("surface=","",$1); if ($1 != main) { print $1; exit }}' "$work/surfaces.txt")
    if [ -n "$compose_sid" ]; then
        break
    fi
    sleep 0.25
done
test -n "$compose_sid" || gate_abort "Mail compose window did not open"
if [ "$compose_sid" != "$mail_main_sid" ] && [ "$compose_sid" != "$cover_sid" ]; then
    ok "Mail compose window opened as new surface $compose_sid (!= main $mail_main_sid, cover $cover_sid)"
else
    bad "Mail compose surface invalid: '$compose_sid'"
fi

if wait_log "$work/wm.log" "a link was handed to surface $compose_sid's app .*focus surface $compose_sid" 40; then
    ok "forum-wm focused Mail compose surface $compose_sid via WindowActivate"
else
    bad "forum-wm did not log WindowActivate focus for compose surface $compose_sid ($(tail -6 "$work/wm.log" | tr '\n' ';'))"
fi

sleep 1
cp "$work/screen.png" "$work/2-compose-focused.png"
echo "MAIL_NOTIFY_REPLY_VM_OK main=$mail_main_sid cover=$cover_sid compose=$compose_sid reply_mid=${REP_DX},${REP_DY}"

gate_end
