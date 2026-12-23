#!/bin/sh
# Contacts' deeper path (docs/spec/contacts.md §11-§13): Contacts started by
# the real portcullisd in its own jail, which starts Album (albumd) in a
# jail of its own as _album with only that persona's store; `contacts`
# in Contacts' console importing a vCard through the jailed decoder
# (org.atrium.contacts-decode as _contactsdec), and the window on a
# headless frescod. Runs on the HOST of the cloud amd64 VM after
# vm-automount-check.sh (users, jaild):
#
#   ARCH=amd64 VAAHANA_EXTRA="--xhci" sh scripts/cloud-vm.sh up
#   sh scripts/vm-automount-check.sh
#   sh scripts/vm-contacts-check.sh [out-dir]
#   sh scripts/cloud-vm.sh down
#
# Checks:
#   - the decoder and Contacts installed and signed, the publisher pinned;
#     Contacts asks for the contacts decoder and no network, and nothing
#     system-only (it keeps its console);
#   - Contacts runs in its own jail as its own uid; Album runs in another
#     jail as _album (65062) with only its store and endpoint mounted, the
#     store in alice's own data (`.album/`), _album's and 0700;
#   - `contacts import` of a vCard with five cards (3.0, 2.1
#     quoted-printable, 4.0 with an Apple label, one sharing an email with
#     the first, one with no name) adds three, says one looks like one
#     kept and one was left out, decoded as _contactsdec in its own jail;
#   - `contacts count`, `find`, `show` and `export` (three cards back);
#     an edit through `contacts edit` is in `show`; delete and restore;
#   - root in Contacts' jail (not Contacts' uid) gets no answer from Album;
#   - the window shows (a screenshot), and nothing panicked.
# Ends "contacts: N ok, M failed" (scripts/lib/gate.sh: fewer checks than
# declared is a failure).
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/scratch/contacts-check}
export ARCH=amd64
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
K="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
V() { VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" "$@"; }
get() { scp -q $K -P 2222 "root@localhost:$1" "$2"; }
. "$ROOT/scripts/lib/gate.sh"
gate_begin contacts 30
T=/tmp/ctc
PLOG=/var/log/atrium/portcullisd-contacts.log
logs() {
    for f in frescod.log launch.log; do get $T/$f "$OUT/$f" 2>/dev/null; done
    get $PLOG "$OUT/portcullisd.log" 2>/dev/null
}
die() { logs; gate_abort "$1"; }
mkdir -p "$OUT"
rm -f "$OUT"/*.png

V 'test -x /root/am/atrium-portcullisd-jclient && id alice >/dev/null' || die "run vm-automount-check.sh first"
V 'pgrep -qf atrium-jaild || service atrium-jaild start; sleep 2; pgrep -qf atrium-jaild' >/dev/null 2>&1 || die "jaild is not running"
V "pkill -x atrium-contacts; pkill -x atrium-albumd; pkill -x frescod; pkill -x portcullisd; sleep 2; true"

echo "=== cross-build"
xb() { (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || die "build of $1"; }
xb frescod "--bin frescod"
xb portcullis "-p portcullisd -p portcullis-cli -p opifex --bin portcullisd --bin portcullis --bin opifex"
xb atrium-contacts "--bin atrium-contacts --bin contacts --bin contacts-ui"
xb atrium-contacts-decode ""
xb album "--bin albumd"

echo "=== copy and set up"
B=/var/tmp/ctc
V "rm -rf $B; mkdir -p $B; chmod 755 $B"
for b in "frescod/target/$TARGET/release/frescod" \
         "portcullis/target/$TARGET/release/portcullisd" "portcullis/target/$TARGET/release/portcullis" "portcullis/target/$TARGET/release/opifex" \
         "atrium-contacts/target/$TARGET/release/atrium-contacts" "atrium-contacts/target/$TARGET/release/contacts" "atrium-contacts/target/$TARGET/release/contacts-ui" \
         "atrium-contacts/atrium.toml" "album/target/$TARGET/release/albumd" \
         "atrium-contacts-decode/target/$TARGET/release/atrium-contacts-decode" "scripts/contacts-decode-bundle.sh" "scripts/contacts-bundle.sh"; do
    scp -q $K -P 2222 "$ROOT/$b" root@localhost:$B/ || die "copy $b"
    [ "$(sha256sum "$ROOT/$b" | cut -d' ' -f1)" = "$(V "sha256 -q $B/$(basename $b)")" ] || die "$(basename $b) arrived damaged"
done
V "mkdir -p /usr/local/share/fonts/ibm-plex"
for f in "$ROOT"/fonts/ibm-plex/*.ttf "$ROOT"/fonts/phosphor/*.ttf; do
  V "test -f /usr/local/share/fonts/ibm-plex/$(basename "$f")" || scp -q $K -P 2222 "$f" root@localhost:/usr/local/share/fonts/ibm-plex/
done
# Five cards: two kept as they are, one 2.1 quoted-printable, one sharing
# Ana's email (a look-alike), one with no name (left out).
cat > "$OUT/people.vcf" <<'VCF'
BEGIN:VCARD
VERSION:3.0
N:Okafor;Ana;;;
FN:Ana Okafor
EMAIL;TYPE=work:ana@example.com
TEL;TYPE=cell:+1 555 0100
END:VCARD
BEGIN:VCARD
VERSION:2.1
N:M=C3=BCller;J=C3=BCrgen
FN;CHARSET=UTF-8;ENCODING=QUOTED-PRINTABLE:J=C3=BCrgen M=C3=BCller
TEL;HOME:+49 30 1234
END:VCARD
BEGIN:VCARD
VERSION:4.0
FN:Priya Raman
N:Raman;Priya;;;
item1.EMAIL:priya@example.org
item1.X-ABLabel:studio
END:VCARD
BEGIN:VCARD
VERSION:3.0
FN:Ana O.
EMAIL:ana@example.com
END:VCARD
BEGIN:VCARD
VERSION:3.0
NOTE:a card with nothing to know it by
END:VCARD
VCF
scp -q $K -P 2222 "$OUT/people.vcf" root@localhost:$B/ || die "copy the vCard"
REG=/var/run/atrium/app-registry; APPS=/var/lib/atrium/apps
PSOCK=/atrium/sockets/portcullis/portcullis.sock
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
mkdir -p /var/run/atrium /var/log/atrium /etc/atrium/publishers; touch $REG
test -f /root/ctc-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/ctc-key.pem
openssl ec -in /root/ctc-key.pem -pubout -out /etc/atrium/publishers/ctc-gate.pem 2>/dev/null
# A pin from an earlier run's key would refuse this one.
rm -f /etc/atrium/contacts-publisher
for a in org.atrium.contacts org.atrium.contacts-decode; do opifex uninstall \$a >/dev/null 2>&1 || true; done
cd $B
sh contacts-decode-bundle.sh $B/atrium-contacts-decode /root/ctc-key.pem /usr/local/bin/opifex >/dev/null
sh contacts-bundle.sh $B/atrium-contacts $B/contacts $B/contacts-ui $B/albumd $B/atrium.toml /root/ctc-key.pem /usr/local/bin/opifex >/dev/null
install -d -o alice -m 0700 /var/db/atrium/alice; chown alice /var/db/atrium/alice
chown alice /var/db/atrium/alice/policy.toml 2>/dev/null || true
su -m alice -c 'portcullis policy grant org.atrium.contacts' >/dev/null
rm -rf $T; mkdir -p $T; chmod 777 $T
install -d -m 0755 /atrium/sockets/forum-status
mkdir -p /atrium/sockets/portcullis; rm -f $PSOCK
mkdir -p /atrium/sockets/fresco; chmod 755 /atrium/sockets/fresco; rm -f /atrium/sockets/fresco/fresco.sock
printf 'alice\n' > /atrium/sockets/ostiarius/active-session; : > /atrium/sockets/ostiarius/session-locked
EOS
[ $? = 0 ] || die "setup: $(V "tail -3 $PLOG 2>/dev/null")"
V "test -s /etc/atrium/contacts-publisher && test -x /usr/local/libexec/atrium/album/atrium-albumd && id -u _album" | grep -qx 65062 \
    && ok "Contacts and its decoder installed, signed; Album installed and its publisher pinned" || bad "the bundle: $(V "ls -la /etc/atrium/contacts-publisher /usr/local/libexec/atrium/album; id _album" 2>&1 | tr '\n' ';')"
M=$(V "cat $APPS/org.atrium.contacts/atrium.toml")
if echo "$M" | grep -q '^decoders *= *\["contacts"\]' && echo "$M" | grep -q '^network *= *"none"'; then ok "Contacts asks for the contacts decoder and no network"
else bad "Contacts' manifest: $(echo "$M" | grep -E '^(decoders|network)' | tr '\n' ' ')"; fi

echo "=== frescod, portcullisd"
V "cd $T && env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG=$T/screen FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK=$T/wm.sock \
   FRESCOD_INPUT_SOCK=$T/inject.sock FRESCOD_ACTIVATION_SOCK=$T/activation.sock FRESCOD_DEV_CAPS=all \
   FRESCOD_INJECT_ACTIVATION=1 FRESCOD_ACTIVATION_UIDS=0 \
   daemon -f -o $T/frescod.log $B/frescod </dev/null"
i=0; while [ $i -lt 60 ] && ! V "test -S /atrium/sockets/fresco/fresco.sock"; do sleep 2; i=$((i+1)); done
V "chmod 666 $T/*.sock /atrium/sockets/fresco/fresco.sock" || die "frescod: $(V "tail -3 $T/frescod.log" | tr '\n' ';')"
V ": > $PLOG; PORTCULLISD_FRESCO_ACTIVATION=$T/activation.sock daemon -f -o $PLOG /usr/local/bin/portcullisd --socket $PSOCK; sleep 3; test -S $PSOCK" || die "portcullisd: $(V "tail -3 $PLOG")"
shot() { sleep ${1:-3}; rm -f "$OUT/$2.png"; f=$(V "ls -t $T/screen*.png 2>/dev/null | head -1"); [ -n "$f" ] && get "$f" "$OUT/$2.png" 2>/dev/null; [ -s "$OUT/$2.png" ] && echo "  screenshot $2.png" || echo "  (no screenshot for $2)"; }

echo "=== Contacts in its jail, Album in its own"
# The launch lasts as long as the app does.
V "daemon -f -o $T/launch.log su -m alice -c 'portcullis launch org.atrium.contacts' </dev/null"
i=0; while [ $i -lt 60 ] && ! V "pgrep -x atrium-contacts >/dev/null"; do sleep 2; i=$((i+2)); done
CPID=$(V "pgrep -x atrium-contacts | head -1")
[ -n "$CPID" ] && ok "Contacts started" || die "no Contacts: $(V "tail -3 $T/launch.log; grep -iE 'refus|error|album' $PLOG | tail -4" | tr '\n' ';')"
CJ=$(V "ps -o jid= -p $CPID" | tr -d ' ')
CU=$(V "ps -o uid= -p $CPID" | tr -d ' ')
ALICE=$(V "id -u alice")
case "$CU" in ''|0|"$ALICE"|65062) bad "Contacts' uid [$CU] jail [$CJ]" ;; *) ok "Contacts in jail $CJ as its own uid ($CU)" ;; esac
i=0; while [ $i -lt 30 ] && ! V "pgrep -x atrium-albumd >/dev/null"; do sleep 1; i=$((i+1)); done
APID=$(V "pgrep -x atrium-albumd | head -1")
[ -n "$APID" ] && ok "Album started" || die "no Album: $(V "grep -iE 'album' $PLOG | tail -4" | tr '\n' ';')"
AJ=$(V "ps -o jid= -p $APID" | tr -d ' ')
check "Album as _album" 65062 "$(V "ps -o uid= -p $APID" | tr -d ' ')"
[ -n "$AJ" ] && [ "$AJ" != 0 ] && [ "$AJ" != "$CJ" ] && ok "in a jail of its own ($AJ: $(V "jls -j $AJ name"))" || bad "Album's jail [$AJ], Contacts' [$CJ]"
AROOT=$(V "jls -j $AJ path")
# Album's writable mounts: its store and its endpoint, nothing else.
RW=$(V "mount -p | awk -v r=$AROOT/ 'index(\$2, r)==1 && \$4 !~ /(^|,)ro(,|\$)/ {print substr(\$2, length(r) + 1)}' | sort | tr '\n' ' '")
check "Album's writable mounts" "endpoint store " "$RW"
STORE=$(V "mount -p | awk -v d=$AROOT/store '\$2==d {print \$1}'")
case "$STORE" in */.album/*) ok "its store is in alice's data ($STORE)" ;; *) bad "the store is at [$STORE]" ;; esac
check "the store is _album's, 0700" "65062 700" "$(V "stat -f '%u %Lp' $STORE")"

CROOT=$(V "jls -j $CJ path")
CHOME=$(V "procstat -e $CPID" | tr ' ' '\n' | sed -n 's/^HOME=//p' | head -1)
CN=$(V "id -nu $CU")
V "install -m 0644 $B/people.vcf $CROOT/tmp/people.vcf 2>/dev/null || { mkdir -p $CROOT$CHOME; install -m 0644 $B/people.vcf $CROOT$CHOME/people.vcf; }"
VCF=/tmp/people.vcf; V "test -f $CROOT/tmp/people.vcf" || VCF=$CHOME/people.vcf
# Contacts' console command, as Contacts' uid in its jail.
CL() { V "env HOME=$CHOME jexec -u $CN $CJ /bin/contacts $*" 2>&1; }
shot 6 contacts-0-window

echo "=== contacts import, through the decoder"
for id in $(CL list --all | awk '{print $1}' | grep -E '^[0-9a-f]{8}$'); do CL delete $id >/dev/null; done
check "an earlier run's cards deleted" 0 "$(CL count)"
d0=$(V "grep -c 'system worker org.atrium.contacts-decode .* runs as _contactsdec' $PLOG" | tr -d ' ')
IMP=$(CL import $VCF)
echo "$IMP" | sed 's/^/  contacts: /'
echo "$IMP" | grep -qx '3 added' && ok "three added" || bad "import: $IMP"
echo "$IMP" | grep -q '^1 look like ones you have' && ok "Ana's look-alike left out" || bad "no look-alike said"
echo "$IMP" | grep -q 'left out: .*(1)' && ok "the card with no name left out, and said" || bad "the nameless card: $IMP"
d1=$(V "grep -c 'system worker org.atrium.contacts-decode .* runs as _contactsdec' $PLOG" | tr -d ' ')
[ "$d1" -gt "$d0" ] && ok "decoded as _contactsdec" || bad "no decode as _contactsdec: $(V "grep -i 'system worker' $PLOG | tail -3" | tr '\n' ';')"
check "the decoder never ran as Contacts" 0 "$(V "grep -c 'system worker org.atrium.contacts-decode .* runs as [^_]' $PLOG" | tr -d ' ')"

echo "=== the command"
check "count" 3 "$(CL count)"
F=$(CL find jürgen)
echo "$F" | grep -q 'Jürgen Müller' && ok "find gives the 2.1 card, quoted-printable read" || bad "find jürgen: $F"
PID8=$(CL find priya | awk '{print $1}' | head -1)
S=$(CL show $PID8)
echo "$S" | grep -q 'priya@example.org' && echo "$S" | grep -qi 'studio' && ok "show keeps Apple's label (studio)" || bad "show: $S"
# The words go through ssh's shell: quote them for it.
E=$(CL edit $PID8 --note "'met at the studio'")
CL show $PID8 | grep -q 'met at the studio' && ok "an edit is kept" || bad "edit: $E; $(CL show $PID8)"
check "export gives three cards" 3 "$(CL export | grep -c '^BEGIN:VCARD')"
CL export | grep -q '^VERSION:4.0' && ok "as vCard 4.0" || bad "export's version"
CL delete $PID8 >/dev/null
check "delete" 2 "$(CL count)"
CL deleted | grep -q 'Priya' && ok "in Recently deleted" || bad "deleted: $(CL deleted)"
CL restore $PID8 >/dev/null
check "restore" 3 "$(CL count)"

echo "=== who Album answers"
# Root in Contacts' jail is not Contacts' uid: Album drops it unanswered.
# The same command as Contacts' uid, in the same step, is the control.
ALBUMLOG=/var/log/atrium/system-album--$CU.log
r0=$(V "grep -c 'refused uid 0:' $ALBUMLOG 2>/dev/null" | tr -d ' '); r0=${r0:-0}
check "the control: Contacts' uid gets the count" 3 "$(CL count)"
R=$(V "env HOME=$CHOME jexec $CJ /bin/contacts count" 2>&1)
case "$R" in
  *"end of file"*|*"reset by peer"*|*"Broken pipe"*|*"closed"*) ok "root in Contacts' jail gets no answer ($(echo "$R" | head -1))" ;;
  *) bad "root in Contacts' jail: expected the connection dropped, got [$R]" ;;
esac
i=0; r1=$r0; while [ $i -lt 5 ] && [ "$r1" -le "$r0" ]; do sleep 1; r1=$(V "grep -c 'refused uid 0:' $ALBUMLOG 2>/dev/null" | tr -d ' '); r1=${r1:-0}; i=$((i+1)); done
[ "$r1" -gt "$r0" ] && ok "and Album logged the dropped peer" || bad "no 'refused uid 0' in $ALBUMLOG: $(V "tail -3 $ALBUMLOG" 2>&1 | tr '\n' ';')"

echo "=== after"
shot 4 contacts-1-after
V "pkill -x atrium-contacts"; sleep 4
check "no decoder jail is left" 0 "$(V "jls name | grep -c contacts-decode" | tr -d ' ')"
check "no panic" 0 "$(V "grep -c panicked $PLOG $T/frescod.log | awk -F: '{s+=\$2} END {print s}'" | tr -d ' ')"
logs

echo "=== clean up"
V "pkill -x atrium-contacts; pkill -x frescod; pkill -x portcullisd; sleep 2; pkill -x atrium-albumd; rm -rf $T; true"
gate_end
