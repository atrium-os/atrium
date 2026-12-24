#!/bin/sh
# Contacts' picker and field in Mail (docs/spec/contacts.md §14, C3): the
# real portcullisd, a limend as _limen, forum-wm and a headless frescod;
# Mail installed and launched in its jail with a seeded account; Contacts
# with three cards in Album. Runs on the HOST of the cloud amd64 VM after
# vm-automount-check.sh (users, jaild):
#
#   ARCH=amd64 VAAHANA_EXTRA="--xhci" sh scripts/cloud-vm.sh up
#   sh scripts/vm-automount-check.sh
#   sh scripts/vm-contacts-mail-check.sh [out-dir]
#   sh scripts/cloud-vm.sh down
#
# Checks:
#   - Mail's compose window asks limend for To and Cc typed in Contacts'
#     field (Mail logs each; Bcc only once shown), and portcullisd starts contacts-ui
#     for them as Contacts' uid in alice's Personal, in a jail with Album's
#     read-only socket and none of Contacts' own mounts;
#   - the Contacts button beside To opens the picker over the window
#     (limend spends the press); Enter, Enter picks the first person and
#     answers: Mail logs one person for To, and To holds one recipient;
#   - typing "pri" in To's field and Enter commits Priya from the book:
#     Mail logs a recipient chosen for To, and To holds two;
#   - Mail never got the typing (it logs nothing for the keys), no log
#     names an address (the vCard does: the control), nothing
#     panicked.
# Ends "contacts-mail: N ok, M failed" (scripts/lib/gate.sh).
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/scratch/contacts-mail-check}
export ARCH=amd64
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
K="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
V() { VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" "$@"; }
get() { scp -q $K -P 2222 "root@localhost:$1" "$2"; }
. "$ROOT/scripts/lib/gate.sh"
gate_begin contacts-mail 19
T=/tmp/ctm
PLOG=/var/log/atrium/portcullisd-contacts-mail.log
logs() {
    for f in frescod.log limend.log wm.log seed.log mail.log contacts.log; do get $T/$f "$OUT/$f" 2>/dev/null; done
    get $PLOG "$OUT/portcullisd.log" 2>/dev/null; get $T/compose.log "$OUT/compose.log" 2>/dev/null
}
die() { logs; gate_abort "$1"; }
mkdir -p "$OUT"
rm -f "$OUT"/*.png

V 'test -x /root/am/atrium-portcullisd-jclient && id alice >/dev/null' || die "run vm-automount-check.sh first"
V 'pgrep -qf atrium-jaild || service atrium-jaild start; sleep 2; pgrep -qf atrium-jaild' >/dev/null 2>&1 || die "jaild is not running"
V "pkill -x atrium-mail; pkill -x contacts-ui; pkill -x atrium-contacts; pkill -x atrium-albumd; pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; pkill -x limend; sleep 2; true"

echo "=== cross-build"
xb() { (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || die "build of $1"; }
xb frescod "--bin frescod"
xb limen "--bin limend"
xb forum-wm "--bin forum-wm"
xb forum-ctl "--bin forum-ctl"
xb portcullis "-p portcullisd -p portcullis-cli -p opifex --bin portcullisd --bin portcullis --bin opifex"
xb atrium-contacts "--bin atrium-contacts --bin contacts --bin contacts-ui"
xb atrium-contacts-decode ""
xb album "--bin albumd"
xb mail/atrium-mail "--bin atrium-mail --example notify_reply_fixture"
xb mail/mail-parse "--bin mail-parse-jail"
xb mail/mail-sync "--bin mail-sync-worker"
xb mail/mail-office-copy "--bin mail-office-copy"

echo "=== copy and set up"
B=/var/tmp/ctm
V "rm -rf $B; mkdir -p $B; chmod 755 $B"
for b in "frescod/target/$TARGET/release/frescod" "limen/target/$TARGET/release/limend" \
         "forum-wm/target/$TARGET/release/forum-wm" "forum-ctl/target/$TARGET/release/forum-ctl" \
         "portcullis/target/$TARGET/release/portcullisd" "portcullis/target/$TARGET/release/portcullis" "portcullis/target/$TARGET/release/opifex" \
         "atrium-contacts/target/$TARGET/release/atrium-contacts" "atrium-contacts/target/$TARGET/release/contacts" "atrium-contacts/target/$TARGET/release/contacts-ui" \
         "atrium-contacts/atrium.toml" "album/target/$TARGET/release/albumd" \
         "atrium-contacts-decode/target/$TARGET/release/atrium-contacts-decode" "scripts/contacts-decode-bundle.sh" "scripts/contacts-bundle.sh" \
         "mail/atrium-mail/target/$TARGET/release/atrium-mail" "mail/atrium-mail/target/$TARGET/release/examples/notify_reply_fixture" \
         "mail/mail-parse/target/$TARGET/release/mail-parse-jail" "mail/mail-sync/target/$TARGET/release/mail-sync-worker" \
         "mail/mail-office-copy/target/$TARGET/release/mail-office-copy"; do
    scp -q $K -P 2222 "$ROOT/$b" root@localhost:$B/ || die "copy $b"
    [ "$(sha256sum "$ROOT/$b" | cut -d' ' -f1)" = "$(V "sha256 -q $B/$(basename $b)")" ] || die "$(basename $b) arrived damaged"
done
scp -q $K -P 2222 "$ROOT/mail/atrium-mail/atrium.toml" root@localhost:$B/mail.toml || die "copy Mail's manifest"
V "mkdir -p /usr/local/share/fonts/ibm-plex"
for f in "$ROOT"/fonts/ibm-plex/*.ttf "$ROOT"/fonts/phosphor/*.ttf; do
  V "test -f /usr/local/share/fonts/ibm-plex/$(basename "$f")" || scp -q $K -P 2222 "$f" root@localhost:/usr/local/share/fonts/ibm-plex/
done
cat > "$OUT/people.vcf" <<'VCF'
BEGIN:VCARD
VERSION:3.0
N:Okafor;Ana;;;
FN:Ana Okafor
EMAIL:ana@example.com
END:VCARD
BEGIN:VCARD
VERSION:3.0
N:Raman;Priya;;;
FN:Priya Raman
EMAIL:priya@example.org
END:VCARD
BEGIN:VCARD
VERSION:3.0
N:Ude;Tobi;;;
FN:Tobi Ude
EMAIL:tobi@example.net
END:VCARD
VCF
scp -q $K -P 2222 "$OUT/people.vcf" root@localhost:$B/ || die "copy the vCard"
APPS=/var/lib/atrium/apps
PSOCK=/atrium/sockets/portcullis/portcullis.sock
LSOCK=/atrium/sockets/limen/limend.sock
V 'sh -s' <<EOS
set -e
install -m 0755 $B/portcullisd /usr/local/bin/portcullisd
install -m 0755 $B/portcullis /usr/local/bin/portcullis
install -m 0755 $B/opifex /usr/local/bin/opifex
P=/etc/atrium/jaild.policy.toml
if ! grep -q '^allow_rctl = true' \$P; then
    if grep -q '^allow_rctl' \$P; then sed -i '' 's/^allow_rctl.*/allow_rctl = true/' \$P
    elif grep -q '^\[resource_control\]' \$P; then sed -i '' '/^\[resource_control\]/a\\
allow_rctl = true
' \$P
    else printf '\n[resource_control]\nallow_rctl = true\n' >> \$P; fi
    service atrium-jaild restart >/dev/null 2>&1; sleep 2
fi
# jaild must allow Album's read-only folder for Contacts' picker and field
# (an older guest's policy may predate it).
if ! grep -q '"/var/run/atrium/album/\*/read"' \$P; then
    grep -q '^ro_patterns = \[' \$P
    sed -i '' '/^ro_patterns = \[/a\\
    "/var/run/atrium/album/*/read",
' \$P
    grep -q '"/var/run/atrium/album/\*/read"' \$P
    service atrium-jaild restart >/dev/null 2>&1; sleep 2
fi
pw usershow _limen >/dev/null 2>&1 || pw useradd _limen -u 65022 -d /nonexistent -s /usr/sbin/nologin
mkdir -p /var/run/atrium /var/log/atrium /etc/atrium/publishers; touch /var/run/atrium/app-registry
test -f /root/ctm-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/ctm-key.pem
openssl ec -in /root/ctm-key.pem -pubout -out /etc/atrium/publishers/ctm-gate.pem 2>/dev/null
rm -f /etc/atrium/contacts-publisher
for a in org.atrium.contacts org.atrium.contacts-decode org.atrium.mail; do opifex uninstall \$a >/dev/null 2>&1 || true; done
cd $B
sh contacts-decode-bundle.sh $B/atrium-contacts-decode /root/ctm-key.pem /usr/local/bin/opifex >/dev/null
sh contacts-bundle.sh $B/atrium-contacts $B/contacts $B/contacts-ui $B/albumd $B/atrium.toml /root/ctm-key.pem /usr/local/bin/opifex >/dev/null
O=$B/mail-bundle; rm -rf \$O; mkdir -p \$O/bin
cp $B/atrium-mail $B/mail-parse-jail $B/mail-sync-worker $B/mail-office-copy \$O/bin/; cp $B/mail.toml \$O/atrium.toml
openssl dgst -sha256 -sign /root/ctm-key.pem -out \$O/atrium.toml.sig \$O/atrium.toml
opifex install \$O >/dev/null; rm -rf \$O
install -d -o alice -m 0700 /var/db/atrium/alice; chown alice /var/db/atrium/alice
chown alice /var/db/atrium/alice/policy.toml 2>/dev/null || true
su -m alice -c 'portcullis policy grant org.atrium.contacts' >/dev/null
su -m alice -c 'portcullis policy grant org.atrium.mail' >/dev/null
rm -rf $T; mkdir -p $T; chmod 777 $T
for d in forum-status limen portcullis fresco arca-courier; do install -d -m 0755 /atrium/sockets/\$d; done
chown _limen /atrium/sockets/limen
rm -f $PSOCK $LSOCK /atrium/sockets/fresco/fresco.sock
printf 'alice\n' > /atrium/sockets/ostiarius/active-session; : > /atrium/sockets/ostiarius/session-locked
: > $PLOG
PORTCULLISD_FRESCO_ACTIVATION=$T/activation.sock daemon -f -o $PLOG /usr/local/bin/portcullisd --socket $PSOCK
sleep 3; test -S $PSOCK
EOS
[ $? = 0 ] && ok "portcullisd up; Contacts, its decoder and Mail installed and signed" || die "setup: $(V "tail -3 $PLOG")"

echo "=== frescod, limend as _limen, forum-wm"
LU=$(V "id -u _limen")
V "cd $T && env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG=$T/screen FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK=$T/wm.sock \
   FRESCOD_INPUT_SOCK=$T/inject.sock FRESCOD_ACTIVATION_SOCK=$T/activation.sock FRESCOD_DEV_CAPS=all \
   FRESCOD_INJECT_ACTIVATION=1 FRESCOD_ACTIVATION_UIDS=0,$LU FRESCOD_SLOT_UIDS=$LU \
   daemon -f -o $T/frescod.log $B/frescod </dev/null"
i=0; while [ $i -lt 60 ] && ! V "test -S /atrium/sockets/fresco/fresco.sock"; do sleep 2; i=$((i+1)); done
V "chmod 666 $T/*.sock /atrium/sockets/fresco/fresco.sock" || die "frescod: $(V "tail -3 $T/frescod.log" | tr '\n' ';')"
# The book is made before limend runs, so Contacts' picker and field
# providers (which limend has portcullisd start) aren't up beside it.
echo "=== Contacts' book"
V "daemon -f -o $T/contacts.log su -m alice -c 'portcullis launch org.atrium.contacts' </dev/null"
i=0; while [ $i -lt 60 ] && ! V "pgrep -x atrium-contacts >/dev/null"; do sleep 2; i=$((i+2)); done
CPID=$(V "pgrep -x atrium-contacts | head -1")
[ -n "$CPID" ] || die "no Contacts: $(V "tail -3 $T/contacts.log; grep -iE 'refus|error|album' $PLOG | tail -4" | tr '\n' ';')"
CJ=$(V "ps -o jid= -p $CPID" | tr -d ' '); CU=$(V "ps -o uid= -p $CPID" | tr -d ' '); CN=$(V "id -nu $CU")
CROOT=$(V "jls -j $CJ path")
CHOME=$(V "procstat -e $CPID" | tr ' ' '\n' | sed -n 's/^HOME=//p' | head -1)
# The jail's root is the bundle, which may have no tmp/: the home then.
V "install -m 0644 $B/people.vcf $CROOT/tmp/people.vcf 2>/dev/null || { mkdir -p $CROOT$CHOME; install -m 0644 $B/people.vcf $CROOT$CHOME/people.vcf; }"
VCF=/tmp/people.vcf; V "test -f $CROOT/tmp/people.vcf" || VCF=$CHOME/people.vcf
CL() { V "env HOME=$CHOME jexec -u $CN $CJ /bin/contacts $*" 2>&1; }
i=0; while [ $i -lt 30 ] && ! V "pgrep -x atrium-albumd >/dev/null"; do sleep 1; i=$((i+1)); done
for id in $(CL list --all | awk '{print $1}' | grep -E '^[0-9a-f]{8}$'); do CL delete $id >/dev/null; done
CL import $VCF | sed 's/^/  contacts: /'
check "three people in alice's Personal book" 3 "$(CL count)"
V "pkill -x atrium-contacts"; sleep 2

# limend is _limen: portcullisd starts a pinned role's provider only for it.
V "cd $T && daemon -f -o $T/limend.log -u _limen env LIMEN_SOCKET=$LSOCK LIMEN_FRESCOD_ACTIVATION=$T/activation.sock $B/limend </dev/null"
i=0; while [ $i -lt 20 ] && ! V "test -S $LSOCK"; do sleep 1; i=$((i+1)); done
V "test -S $LSOCK" || die "limend: $(V "tail -3 $T/limend.log" | tr '\n' ';')"
WENV="FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock FRESCO_WM_SOCKET=$T/wm.sock FORUM_CTL_SOCKET=$T/ctl.sock"
V "cd $T && env $WENV daemon -f -o $T/wm.log $B/forum-wm </dev/null"
i=0; while [ $i -lt 20 ] && ! V "test -S $T/ctl.sock"; do sleep 1; i=$((i+1)); done
V "test -S $T/ctl.sock" && ok "frescod, limend (as _limen) and forum-wm up" || die "forum-wm: $(V "tail -3 $T/wm.log" | tr '\n' ';')"
surfs() { V "env FORUM_CTL_SOCKET=$T/ctl.sock $B/forum-ctl surfaces" 2>/dev/null | sed 's/^\*/ /' | awk '$2 == "Document"'; }
newest_line() { surfs | sort -n -k1 | tail -1; }
geom() { echo "$1" | awk '{print $4}' | tr 'x+' '  '; }   # -> W H X Y
focus_line() { id=$(echo "$1" | awk '{print $1}'); [ -n "$id" ] && V "env FORUM_CTL_SOCKET=$T/ctl.sock $B/forum-ctl focus $id" >/dev/null; sleep 2; }
inj() { V "printf '%s\n' $(printf "'%s' " "$@") | nc -w 3 -N -U $T/inject.sock" >/dev/null; }
press() { inj "MOVE $1 $2" "BTN 1 1" "BTN 1 0"; sleep ${GAP:-4}; }
key() { inj "KEY $1 1 ${2:-0}" "KEY $1 0 ${2:-0}"; sleep ${GAP:-2}; }
shot() { sleep ${1:-3}; rm -f "$OUT/$2.png"; f=$(V "ls -t $T/screen*.png 2>/dev/null | head -1"); [ -n "$f" ] && get "$f" "$OUT/$2.png" 2>/dev/null; [ -s "$OUT/$2.png" ] && echo "  screenshot $2.png" || echo "  (no screenshot for $2)"; }
logwait() { # file pattern [secs]
    i=0; while [ $i -lt ${3:-30} ] && ! V "grep -q -- \"$2\" $1"; do sleep 2; i=$((i+2)); done
    V "grep -q -- \"$2\" $1"
}

echo "=== Mail, with a seeded account"
# A first launch gives Mail its uid and overlay; the store is seeded there.
V "install -m 0644 /dev/null /etc/atrium/developer-mode; daemon -f -o $T/mail.log su -m alice -c 'portcullis launch --no-prompt org.atrium.mail' </dev/null"
logwait $PLOG 'org\.atrium\.mail as uid [0-9]' 60 || die "no uid for Mail: $(V "tail -4 $PLOG" | tr '\n' ';')"
MU=$(V "grep -o 'org\.atrium\.mail as uid [0-9]*' $PLOG | tail -1 | grep -o '[0-9]*\$'")
V "pkill -x atrium-mail"; sleep 3
MHOME=$(V "pw usershow -u $MU | awk -F: '{print \$9}'"); MHOME=${MHOME:-/nonexistent}
AH=$(V "pw usershow alice | awk -F: '{print \$9}'")
STORE=$AH/.atrium/apps/org.atrium.mail${MHOME}/.local/share/atrium-mail
# A fresh store each run: an earlier run's draft would open by itself.
V "rm -rf $STORE && mkdir -p $STORE && $B/notify_reply_fixture seed $STORE $B/mail-parse-jail > $T/seed.log 2>&1; chown -R $MU:$MU $AH/.atrium/apps/org.atrium.mail"
V "grep -q NOTIFY_FIXTURE_SEED_OK $T/seed.log" && ok "Mail's store seeded with an account (Mail uid $MU)" || die "seed: $(V "tail -3 $T/seed.log" | tr '\n' ';')"
V "install -m 0644 /dev/null /etc/atrium/developer-mode; daemon -f -o $T/compose.log su -m alice -c 'portcullis launch --no-prompt org.atrium.mail' </dev/null"
i=0; while [ $i -lt 60 ] && ! V "pgrep -x atrium-mail >/dev/null"; do sleep 2; i=$((i+2)); done
V "pgrep -x atrium-mail >/dev/null" || die "no Mail: $(V "tail -5 $PLOG" | tr '\n' ';')"
sleep 6
ML=$(newest_line); focus_line "$ML"
shot 2 mail-0-main
# Mail writes to its launch's output; this launch's own log.
MLOG=$T/compose.log
mlog() { V "grep -c -- \"$1\" $MLOG" | tr -d ' '; }

echo "=== compose: To, Cc and Bcc typed in Contacts"
key 0x06                                    # c: a new message
i=0; while [ $i -lt 30 ] && [ "$(surfs | wc -l | tr -d ' ')" -lt 2 ]; do sleep 2; i=$((i+2)); done
CW=$(newest_line)
set -- $(geom "$CW"); MW=${1:-0}; MH=${2:-0}; MX=${3:-0}; MY=${4:-0}
[ "$MW" -gt 0 ] && [ "$CW" != "$ML" ] && ok "the compose window ${MW}x$MH+$MX+$MY" || die "no compose window: $(surfs | tr '\n' ';')"
logwait $MLOG "atrium-mail: To typed in Contacts' field" 30 && ok "Mail's To is typed in Contacts' field" \
    || bad "To isn't in Contacts: $(V "grep -E 'atrium-mail|contact' $MLOG | tail -4; tail -3 $T/limend.log" | tr '\n' ';')"
check "and Cc" 1 "$(mlog "atrium-mail: Cc typed in Contacts' field")"
i=0; while [ $i -lt 30 ] && ! V "pgrep -x contacts-ui >/dev/null"; do sleep 2; i=$((i+2)); done
UPID=$(V "pgrep -x contacts-ui | head -1")
[ -n "$UPID" ] && ok "contacts-ui runs for the fields" || bad "no contacts-ui: $(V "grep -iE 'role|contact' $PLOG | tail -4" | tr '\n' ';')"
UU=$(V "ps -o uid= -p ${UPID:-0}" | tr -d ' '); UJ=$(V "ps -o jid= -p ${UPID:-0}" | tr -d ' ')
check "as Contacts' uid in alice's Personal" "$CU" "$UU"
UROOT=$(V "jls -j ${UJ:-0} path" 2>/dev/null)
MOUNTS=$(V "mount -p | awk -v r=$UROOT/ 'index(\$2, r)==1 {print substr(\$2, length(r) + 1)}' | grep '^atrium/sockets/' | sort | tr '\n' ' '")
case "$MOUNTS" in *contacts-read*) case "$MOUNTS" in *portcullis*|*album/*|*decode*) bad "contacts-ui's jail mounts more: $MOUNTS" ;; *) ok "in a jail with Album's read-only socket and no other of Contacts' ($MOUNTS)" ;; esac ;;
  *) bad "contacts-ui's sockets: [$MOUNTS]" ;; esac
check "its Album folder is Personal Contacts' own" "/var/run/atrium/album/$CU/read" "$(V "mount -p | awk -v r=$UROOT/atrium/sockets/contacts-read '\$2==r {print \$1}'")"
shot 3 mail-1-compose

echo "=== the Contacts button beside To: the picker"
# The button is at the field's end (compose.rs): 28 in from the right,
# 98 down (header 38, From 40, the To row's middle at +20).
p0=$(mlog "atrium-mail: Contacts' picker gave")
uis() { V "pgrep -x contacts-ui | wc -l" | tr -d ' '; }
u0=$(uis)
upwait() { i=0; while [ $i -lt ${1:-10} ] && [ "$(uis)" -le "$u0" ]; do sleep 2; i=$((i+2)); done; [ "$(uis)" -gt "$u0" ]; }
TOY=98
press $(( MX + MW - 28 )) $(( MY + TOY ))
upwait 10 || echo "  (no new contacts-ui for the picker)"
shot 3 mail-2-picker
key 0x28; key 0x28                          # Enter: the first person; Enter: Add
logwait $MLOG "atrium-mail: Contacts' picker gave" 20 || true
check "the picker gave one person for To" "atrium-mail: Contacts' picker gave 1 for To: 1 now" "$(V "grep \"atrium-mail: Contacts' picker gave\" $MLOG | tail -1")"
[ "$(mlog "atrium-mail: Contacts' picker gave")" -gt "$p0" ] && ok "once" || bad "no answer from the picker: $(V "tail -4 $T/limend.log" | tr '\n' ';')"
shot 3 mail-3-picked

echo "=== typing in To's field"
# The field's slot runs to the field's end, left of the button.
press $(( MX + MW - 80 )) $(( MY + TOY ))
k0=$(mlog "atrium-mail: Contacts' field chose")
for c in 0x13 0x15 0x0c; do key $c; done      # p r i
sleep 3
shot 1 mail-4-typed
check "Mail heard nothing while the person typed" "$k0" "$(mlog "atrium-mail: Contacts' field chose")"
key 0x28                                    # Enter: Priya, from the book
logwait $MLOG "atrium-mail: Contacts' field chose a recipient for To" 15 || true
check "Enter chose a recipient for To from the book" "atrium-mail: Contacts' field chose a recipient for To: 2 now" "$(V "grep \"atrium-mail: Contacts' field chose\" $MLOG | tail -1")"
shot 3 mail-5-chosen

echo "=== after"
ADDR='ana@example.com|priya@example.org|tobi@example.net|reader@example.org'
check "the pattern finds the vCard's three (the control)" 3 "$(V "grep -cE '$ADDR' $B/people.vcf" | tr -d ' ')"
check "no other log names one" 0 "$(V "cat $PLOG $T/limend.log $T/mail.log $MLOG 2>/dev/null | grep -cE '$ADDR'" | tr -d ' ')"
check "no panic" 0 "$(V "grep -c panicked $PLOG $T/frescod.log $T/limend.log $MLOG | awk -F: '{s+=\$2} END {print s}'" | tr -d ' ')"
V "pgrep -x atrium-mail >/dev/null" && ok "Mail still runs" || bad "Mail is gone"
logs

echo "=== clean up"
V "pkill -x atrium-mail; pkill -x contacts-ui; sleep 2; pkill -x atrium-albumd; pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; pkill -x limend; rm -rf $T; true"
gate_end
