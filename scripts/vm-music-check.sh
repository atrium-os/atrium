#!/bin/sh
# Music's VM check (docs/spec/music.md, M6): the person's grant of `music`,
# the read-only mount, the walk, tags through the sandboxed worker, and
# playback through the real lyrad and choragusd, read back from the exact
# samples lyrad sent the sound device (LYRA_DUMP). The real portcullisd
# starts Music in its own jail, on a headless frescod with forum-wm. Runs on
# the HOST of the cloud amd64 VM, booted with Vaahana's HDA codec, after
# vm-automount-check.sh (users, jaild, devfs rules, jclient):
#
#   VMDIR=~/atrium-vm-amd64-apps ARCH=amd64 VAAHANA_EXTRA="--xhci --hda none" sh scripts/cloud-vm.sh up
#   VMDIR=~/atrium-vm-amd64-apps sh scripts/vm-automount-check.sh
#   VMDIR=~/atrium-vm-amd64-apps sh scripts/vm-music-check.sh [out-dir]
#   sh scripts/cloud-vm.sh down
#
# The sysroot needs the /usr/local copy of opus, libvorbis and libogg (as for
# scripts/hospes-h3-vm.sh) for Music's worker.
#
# alice's Music holds three songs made by ffmpeg (or, on a host without it,
# GStreamer: scripts/lib/music-songs.py): "Alpha" (FLAC, 440 Hz)
# and "Bravo" (MP3, 660 Hz), both 44.1 kHz on the album "First" by "The
# Band", and "Charlie" (Ogg Opus, 880 Hz, 48 kHz) on "Second"; a file that
# only looks like an MP3; and a link to /etc/master.passwd. Checks:
#   - Music installed and signed, asking for `music` and audio, no network,
#     no other files; alice's grant;
#   - Music in its own jail and uid; its jail's only mount from /home is
#     alice's Music, read-only; a write there is refused (EROFS);
#   - a worker runs in capability mode as Music's uid; the walk finds 4
#     songs and leaves the link out; the index ends with 4 songs and 1
#     refused, so the hostile file didn't stop the ones after it;
#   - `music songs` and `music refused` in Music's console;
#   - a click on "Alpha" plays Alpha, Bravo and Charlie: in lyrad's dump
#     the three tones in that order, Alpha whole and into Bravo with no gap
#     (one stream), Charlie after (a new stream for 48 kHz); choragusd saw
#     org.atrium.music; pitch within 3% on both channels (the dump split
#     where lyrad reopened the device at another rate), each song whole;
#   - Space pauses: lyrad goes on writing silence, Music lives; Space again
#     plays Alpha on;
#   - no worker is left once Music quits, no song name in portcullisd's
#     log, and nothing panicked.
# Logs, screenshots and the dump land in out-dir. Ends "music: N ok, M failed".
set -u
ROOT=$(cd "$(dirname "$0")/.." && pwd)
OUT=${1:-$ROOT/scratch/music-check}
export ARCH=amd64
set -- env
. "$ROOT/scripts/cloud-vm.sh" >/dev/null
set --
K="-i $HOME/.ssh/fresco_bsd_ed25519 -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR"
V() { VSSH_CONNECT_TIMEOUT=30 "$ROOT/scripts/vssh" "$@"; }
get() { scp -q $K -P 2222 "root@localhost:$1" "$2"; }
. "$ROOT/scripts/lib/gate.sh"
gate_begin music 28
T=/tmp/mus
PLOG=/var/log/atrium/portcullisd-music.log
DUMP=/var/tmp/music-mix.raw
logs() {
    for f in frescod.log wm.log launch.log lyrad.log choragusd.log; do get $T/$f "$OUT/$f" 2>/dev/null; done
    get $PLOG "$OUT/portcullisd.log" 2>/dev/null
}
die() { logs; gate_abort "$1"; }
mkdir -p "$OUT"
rm -f "${OUT:?}"/*.png "${OUT:?}"/mix.raw "${OUT:?}"/mix2.raw

command -v ffmpeg >/dev/null || python3 -I -c 'import gi; gi.require_version("Gst", "1.0")' 2>/dev/null || die "the host needs ffmpeg, or GStreamer with PyGObject"
V 'test -x /root/am/atrium-portcullisd-jclient && id alice >/dev/null' || die "run vm-automount-check.sh first"
V 'pgrep -qf atrium-jaild || service atrium-jaild start; sleep 2; pgrep -qf atrium-jaild' >/dev/null 2>&1 || die "jaild is not running"
V "kldload -n snd_hda; for i in 1 2 3 4 5 6 7 8 9 10; do [ -e /dev/dsp0 ] && break; sleep 1; done; test -e /dev/dsp0" || die "no /dev/dsp0: boot with VAAHANA_EXTRA=\"--xhci --hda none\""
# What an earlier run left.
V "pkill -x atrium-music; pkill -x atrium-music-worker; pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; pkill -f 'daemon.*mus-'; pkill -x lyrad; pkill -x choragusd; true"
sleep 3

echo "=== the songs"
SD=$(mktemp -d)
[ -d "$SD" ] || die "no temporary folder"
if command -v ffmpeg >/dev/null; then
    ffmpeg -loglevel error -y -f lavfi -i "sine=frequency=440:sample_rate=44100:duration=3" -ac 2 -c:a flac -metadata title=Alpha -metadata artist="The Band" -metadata album=First -metadata track=1 -metadata date=2020 "$SD/alpha.flac" &&
    ffmpeg -loglevel error -y -f lavfi -i "sine=frequency=660:sample_rate=44100:duration=3" -ac 2 -c:a libmp3lame -b:a 192k -id3v2_version 3 -metadata title=Bravo -metadata artist="The Band" -metadata album=First -metadata track=2 -metadata date=2020 "$SD/bravo.mp3" &&
    ffmpeg -loglevel error -y -f lavfi -i "sine=frequency=880:sample_rate=48000:duration=3" -ac 2 -c:a libopus -b:a 96k -metadata title=Charlie -metadata artist="The Band" -metadata album=Second -metadata track=1 "$SD/charlie.opus" || die "ffmpeg"
else
    python3 -I "$ROOT/scripts/lib/music-songs.py" "$SD" || die "GStreamer"
fi
python3 -I -c 'import sys; open(sys.argv[1], "wb").write(b"ID3\x03\x00\x00\x00\x00\x00\x0a" + bytes(10) + b"\xff\xfb" * 30000)' "$SD/evil.mp3"
ok "three songs (FLAC, MP3, Opus), a hostile file, and a link to come"

echo "=== cross-build"
S=$SYSROOT; TU=$(echo "$TARGET" | tr - _)
xb() { (cd "$ROOT/$1" && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build -q --release --target "$TARGET" $2) || die "build of $1"; }
xb frescod "--bin frescod"
xb portcullis "-p portcullisd -p portcullis-cli -p opifex --bin portcullisd --bin portcullis --bin opifex"
xb forum-wm "--bin forum-wm"
xb forum-ctl "--bin forum-ctl"
xb lyra "--bin lyrad"
xb choragus "--bin choragusd"
# Music's worker links libopus and libvorbis from the sysroot (as Player's).
X="-C link-arg=--sysroot=$S -C link-arg=-L$S/lib -C link-arg=-L$S/usr/lib -C link-arg=--dynamic-linker=/libexec/ld-elf.so.1 -C link-arg=$S/usr/lib/Scrt1.o -C link-arg=$S/usr/lib/crti.o -C link-arg=$S/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$S/usr/lib/crtendS.o -C link-arg=$S/usr/lib/crtn.o"
(cd "$ROOT/atrium-music" && env PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_SYSROOT_DIR="$S" PKG_CONFIG_LIBDIR="$S/usr/local/libdata/pkgconfig" \
    "CC_$TU=clang --target=$TARGET --sysroot=$S" "CFLAGS_$TU=-I$S/usr/local/include" RUSTFLAGS="$X -C link-arg=-L$S/usr/local/lib" \
    cargo build -q --release --target "$TARGET" --bins) || die "build of atrium-music"

echo "=== copy and set up"
B=/var/tmp/mus
V "rm -rf /var/tmp/mus; mkdir -p /var/tmp/mus; chmod 755 /var/tmp/mus"
for b in "frescod/target/$TARGET/release/frescod" "portcullis/target/$TARGET/release/portcullisd" "portcullis/target/$TARGET/release/portcullis" \
         "portcullis/target/$TARGET/release/opifex" "forum-wm/target/$TARGET/release/forum-wm" "forum-ctl/target/$TARGET/release/forum-ctl" \
         "lyra/target/$TARGET/release/lyrad" "choragus/target/$TARGET/release/choragusd" \
         "atrium-music/target/$TARGET/release/atrium-music" "atrium-music/target/$TARGET/release/atrium-music-worker" "atrium-music/target/$TARGET/release/music" \
         "atrium-music/atrium.toml" "scripts/music-bundle.sh"; do
    scp -q $K -P 2222 "$ROOT/$b" root@localhost:$B/ || die "copy $b"
    [ "$(sha256sum "$ROOT/$b" | cut -d' ' -f1)" = "$(V "sha256 -q $B/$(basename $b)")" ] || die "$(basename $b) arrived damaged"
done
for x in alpha.flac bravo.mp3 charlie.opus evil.mp3; do scp -q $K -P 2222 "$SD/$x" root@localhost:$B/ || die "copy $x"; done
rm -rf "${SD:?}"
if V "ldd $B/atrium-music-worker | grep -q 'not found'"; then
    V "pkg install -y opus libvorbis >/dev/null 2>&1"
    V "ldd $B/atrium-music-worker | grep -q 'not found'" && die "the guest lacks libopus/libvorbis: $(V "ldd $B/atrium-music-worker | grep 'not found'" | tr '\n' ';')"
fi
V "mkdir -p /usr/local/share/fonts/ibm-plex"
for fo in "$ROOT"/fonts/ibm-plex/*.ttf "$ROOT"/fonts/phosphor/*.ttf; do
  V "test -f /usr/local/share/fonts/ibm-plex/$(basename "$fo")" || scp -q $K -P 2222 "$fo" root@localhost:/usr/local/share/fonts/ibm-plex/
done
REG=/var/run/atrium/app-registry; APPS=/var/lib/atrium/apps
PSOCK=/atrium/sockets/portcullis/portcullis.sock
AH=$(V "pw usershow alice | cut -d: -f9")
case "$AH" in /home/*|/usr/home/*) ;; *) die "alice's home: [$AH]" ;; esac
M=$AH/Music
V 'sh -s' <<EOS
set -e
install -m 0755 $B/portcullisd /usr/local/bin/portcullisd
install -m 0755 $B/portcullis /usr/local/bin/portcullis
install -m 0755 $B/opifex /usr/local/bin/opifex
install -m 0755 $B/lyrad /usr/local/bin/lyrad
install -m 0755 $B/choragusd /usr/local/bin/choragusd
mkdir -p /var/run/atrium /var/log/atrium /etc/atrium/publishers
touch $REG
test -f /root/mus-key.pem || openssl ecparam -name prime256v1 -genkey -noout -out /root/mus-key.pem
openssl ec -in /root/mus-key.pem -pubout -out /etc/atrium/publishers/mus-gate.pem 2>/dev/null
opifex uninstall org.atrium.music >/dev/null 2>&1 || true
cd $B
sh music-bundle.sh $B/atrium-music $B/atrium-music-worker $B/music $B/atrium.toml /root/mus-key.pem /usr/local/bin/opifex >/dev/null
# alice allows Music (her Music folder) as on the install sheet.
# Her policy dir as portcullisd makes it (0755, policy.toml 0644): choragusd,
# as _choragus, reads her audio grant there.
install -d -o alice -m 0755 /var/db/atrium/alice; chown alice /var/db/atrium/alice; chmod 0755 /var/db/atrium/alice
chown alice /var/db/atrium/alice/policy.toml 2>/dev/null || true
su -m alice -c 'portcullis policy revoke org.atrium.music' >/dev/null 2>&1 || true
su -m alice -c 'portcullis policy grant org.atrium.music' >/dev/null
PF=/var/db/atrium/alice/policy.toml; sed -i '' '/^\[personas.work\]/,+1d' \$PF
# Her Music, as at login: alice:files-alice 2770.
pw groupshow files-alice >/dev/null 2>&1 || pw groupadd files-alice
rm -rf "$M"; mkdir -p "$M/The Band"
chown -R alice:files-alice "$M"; chmod 2770 "$M" "$M/The Band"
install -o alice -g files-alice -m 0660 $B/alpha.flac $B/bravo.mp3 "$M/The Band/"
install -o alice -g files-alice -m 0660 $B/charlie.opus $B/evil.mp3 "$M/"
ln -s /etc/master.passwd "$M/link.mp3"
# Music's own data from an earlier run goes: this run's index is new.
for d in "$AH"/.atrium/apps/org.atrium.music*; do [ -e "\$d" ] && rm -rf "\$d"; done
rm -rf /tmp/mus; mkdir -p /tmp/mus; chmod 777 /tmp/mus
install -d -m 0755 /atrium/sockets/forum-status
# Sound: lyrad as _lyra on the HDA device (its dump is the truth),
# choragusd as _choragus serving the apps' audio socket by the launch
# registry and each person's Portcullis policy.
id _lyra >/dev/null 2>&1 || pw useradd _lyra -u 65016 -d /nonexistent -s /usr/sbin/nologin
id _choragus >/dev/null 2>&1 || pw useradd _choragus -u 65017 -d /nonexistent -s /usr/sbin/nologin
install -d -o _lyra -g _choragus -m 0750 /atrium/sockets/lyrad
# choragusd binds one socket per audio capability and exits if a directory
# is missing (scripts/lyra-service.sh).
for d in audio audio-capture audio-monitor audio-control media-control audio-device audio-attribution audio-gamemode; do
    install -d -o _choragus -g _choragus -m 0755 /atrium/sockets/\$d
done
rm -rf /var/db/choragus; install -d -o _choragus -g _choragus -m 0700 /var/db/choragus
rm -f $DUMP; install -o _lyra -m 0644 /dev/null $DUMP
chmod 666 /dev/dsp0
daemon -f -u _lyra -o $T/lyrad.log -t mus-lyrad env LYRA_DUMP=$DUMP /usr/local/bin/lyrad --serve </dev/null
for i in \$(seq 1 20); do [ -S /atrium/sockets/lyrad/lyrad.sock ] && break; sleep 1; done
daemon -f -u _choragus -o $T/choragusd.log -t mus-choragusd /usr/local/bin/choragusd --serve </dev/null
for i in \$(seq 1 20); do [ -S /atrium/sockets/audio/audio.sock ] && break; sleep 1; done
test -S /atrium/sockets/audio/audio.sock
# It binds audio/ first: still running means it bound all of them.
sleep 2; pgrep -qx choragusd
mkdir -p /atrium/sockets/portcullis /atrium/sockets/fresco; rm -f $PSOCK /atrium/sockets/fresco/fresco.sock; chmod 755 /atrium/sockets/fresco
: > $PLOG
PORTCULLISD_FRESCO_ACTIVATION=$T/activation.sock daemon -f -o $PLOG /usr/local/bin/portcullisd --socket $PSOCK
sleep 3; test -S $PSOCK
EOS
[ $? = 0 ] && ok "portcullisd, lyrad, choragusd and Music installed; alice's Music" || die "setup: $(V "tail -3 $PLOG; tail -3 $T/lyrad.log; tail -3 $T/choragusd.log" | tr '\n' ';')"
MF=$(V "cat $APPS/org.atrium.music/atrium.toml")
if echo "$MF" | grep -q '^music *= *true' && echo "$MF" | grep -q '^audio *= *true' && echo "$MF" | grep -q '^network *= *"none"'; then
    ok "Music asks for music, audio and no network"
else bad "Music's manifest: $(echo "$MF" | grep -E '^(music|audio|network)' | tr '\n' ' ')"; fi
if echo "$MF" | grep -v '^#' | grep -qE 'pictures|removable-files|documents|home-files|filesystem'; then bad "Music asks for other files"; else ok "and for no other files"; fi
G=$(V "su -m alice -c 'portcullis policy show org.atrium.music'" 2>&1)
echo "$G" | grep -q 'manifest_hash' && echo "$G" | grep -q 'music' && ok "alice allowed Music her Music folder" || bad "alice's grant: $(echo "$G" | tr '\n' ' ' | cut -c1-200)"

echo "=== alice logs in; frescod and forum-wm"
V "printf 'alice\n' > /atrium/sockets/ostiarius/active-session; : > /atrium/sockets/ostiarius/session-locked"; sleep 4
V "cd $T && env FRESCOD_SPLIT=0 FRESCOD_HEADLESS_PNG=$T/screen FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK=$T/wm.sock \
   FRESCOD_INPUT_SOCK=$T/inject.sock FRESCOD_ACTIVATION_SOCK=$T/activation.sock FRESCOD_DEV_CAPS=all \
   FRESCOD_INJECT_ACTIVATION=1 FRESCOD_ACTIVATION_UIDS=0 FRESCOD_SLOT_UIDS=0 \
   daemon -f -o $T/frescod.log $B/frescod </dev/null"
i=0; while [ $i -lt 60 ] && ! V "test -S /atrium/sockets/fresco/fresco.sock"; do sleep 2; i=$((i+1)); done
V "chmod 666 $T/*.sock /atrium/sockets/fresco/fresco.sock"
WENV="FRESCO_SOCKET=/atrium/sockets/fresco/fresco.sock FRESCO_WM_SOCKET=$T/wm.sock FORUM_CTL_SOCKET=$T/ctl.sock"
V "cd $T && env $WENV daemon -f -o $T/wm.log $B/forum-wm </dev/null"
i=0; while [ $i -lt 20 ] && ! V "test -S $T/ctl.sock"; do sleep 1; i=$((i+1)); done
V "test -S $T/ctl.sock" || die "forum-wm: $(V "tail -3 $T/wm.log" | tr '\n' ';')"
surfs() { V "env FORUM_CTL_SOCKET=$T/ctl.sock $B/forum-ctl surfaces" 2>/dev/null | sed 's/^\*/ /' | awk '$2 == "Document"'; }
newest_line() { surfs | sort -n -k1 | tail -1; }
geom() { echo "$1" | awk '{print $4}' | tr 'x+' '  '; }
inj() { V "printf '%s\n' $(printf "'%s' " "$@") | nc -w 3 -N -U $T/inject.sock" >/dev/null; }
press() { inj "MOVE $1 $2" "BTN 1 1" "BTN 1 0"; sleep ${GAP:-3}; }
key() { inj "KEY $1 1 ${2:-0}" "KEY $1 0 ${2:-0}"; sleep ${GAP:-2}; }
shot() { sleep ${1:-4}; rm -f "${OUT:?}/$2.png"; f=$(V "ls -t $T/screen*.png 2>/dev/null | head -1"); [ -n "$f" ] && get "$f" "$OUT/$2.png" 2>/dev/null; [ -s "$OUT/$2.png" ] && echo "  screenshot $2.png" || echo "  (no screenshot for $2)"; }
logwait() { i=0; while [ $i -lt ${3:-30} ] && ! V "grep -q -- '$2' $1"; do sleep 2; i=$((i+2)); done; V "grep -q -- '$2' $1"; }
focus_line() { id=$(echo "$1" | awk '{print $1}'); [ -n "$id" ] && V "env FORUM_CTL_SOCKET=$T/ctl.sock $B/forum-ctl focus $id" >/dev/null; sleep 2; }

echo "=== Music"
# Through alice's grant (not --no-prompt).
V "daemon -f -o $T/launch.log su -m alice -c 'portcullis launch org.atrium.music' </dev/null"
i=0; while [ $i -lt 60 ] && ! V "pgrep -x atrium-music >/dev/null"; do sleep 2; i=$((i+2)); done
PID=$(V "pgrep -x atrium-music | head -1")
[ -n "$PID" ] && ok "Music started" || die "no Music: $(V "tail -3 $T/launch.log; grep -iE 'refus|error' $PLOG | tail -3" | tr '\n' ';')"
PJ=$(V "ps -o jid= -p $PID" | tr -d ' '); PU=$(V "ps -o uid= -p $PID" | tr -d ' ')
PROOT=$(V "jls -j $PJ path" 2>/dev/null); ALICE=$(V "id -u alice")
case "$PU" in ''|0|"$ALICE") bad "Music's uid [$PU] jail [$PJ]" ;; *) ok "in jail $PJ as its own uid ($PU)" ;; esac
# A worker: capability mode (procstat -s flag C), Music's uid. Seen while
# the tags are read, or else (a fast host reads 4 tags before the first
# look) while a song plays.
worker() {
    i=0; WP=""; while [ $i -lt "$1" ] && [ -z "$WP" ]; do WP=$(V "pgrep -x atrium-music-worker | head -1"); [ -z "$WP" ] && sleep 0.5; i=$((i+1)); done
    [ -n "$WP" ] || return 1
    WS=$(V "procstat -s $WP" | awk 'NR > 1')
    WU=$(V "ps -o uid= -p $WP" | tr -d ' ')
    echo "$WS" | awk '{print $(NF-1)}' | grep -q C && [ "$WU" = "$PU" ] && ok "a worker in capability mode as Music's uid ($2; $WS)" || bad "the worker ($2): uid [$WU] procstat [$WS]"
}
WLATE=0; worker 60 "reading tags" || WLATE=1
HM=$(V "mount -p | awk -v r=$PROOT/ 'index(\$2, r)==1 && \$1 ~ \"^(/usr)?/home/\"'")
check "its jail's only mount from /home is alice's Music" "$M $PROOT/atrium/home/Music" "$(echo "$HM" | awk '{print $1, $2}' | tr '\n' ';' | sed 's/;$//')"
echo "$HM" | awk '{print $4}' | tr ',' '\n' | grep -qx ro && ok "read-only ($(echo "$HM" | awk '{print $4}'))" || bad "the mount's options: $(echo "$HM" | awk '{print $4}')"
W=$(V "sh -c 'echo x > $PROOT/atrium/home/Music/written.mp3' 2>&1; test -e $M/written.mp3 && echo WROTE")
case "$W" in *WROTE*) bad "Music wrote into its Music folder" ;; *"Read-only file system"*) ok "a write into the mount is refused (EROFS)" ;; *) bad "the write: [$W]" ;; esac
logwait $T/launch.log 'atrium-music: walked Music' 60 && WK=$(V "grep 'atrium-music: walked Music' $T/launch.log | tail -1") || WK=none
case "$WK" in *": 4 songs, "[1-9]*" left out"*) ok "4 songs, the link left out ($WK)" ;; *) bad "the walk: $WK" ;; esac
logwait $T/launch.log 'index saved: .* 0 to go' 120 || true
check "the index: 4 songs, the hostile file refused, the ones after it read" "atrium-music: index saved: 4 songs, 1 refused, 0 to go" "$(V "grep 'index saved' $T/launch.log | tail -1")"

echo "=== music in Music's console"
CHOME=$(V "procstat -e $PID" | tr ' ' '\n' | sed -n 's/^HOME=//p' | head -1)
PN=$(V "id -nu $PU")
MC() { V "env HOME=$CHOME jexec -u $PN $PJ /bin/music $*" 2>&1; }
check "music songs: by album, then track" "Alpha Bravo Charlie" "$(MC songs | awk -F'\t' '{print $4}' | tr '\n' ' ' | sed 's/ $//')"
check "music refused: the hostile file" 1 "$(MC refused | grep -c 'evil.mp3')"

echo "=== play"
PL=$(newest_line); set -- $(geom "$PL"); PW=${1:-0}; PH=${2:-0}; PX=${3:-0}; PY=${4:-0}
[ "$PW" -gt 0 ] && ok "Music's window ${PW}x$PH+$PX+$PY" || bad "Music's window: $(surfs | tr '\n' ';')"
focus_line "$PL"
shot 4 music-0-songs
D0=$(V "stat -f %z $DUMP")
# Songs by title: row 0 is Alpha (44 pt rows under the 38 pt header).
press $(( PX + 200 )) $(( PY + 38 + 22 ))
logwait $T/choragusd.log "org.atrium.music" 20 && ok "choragusd: Music connected ($(V "grep org.atrium.music $T/choragusd.log | head -1" | cut -c1-100))" || bad "choragusd never saw Music: $(V "tail -3 $T/choragusd.log" | tr '\n' ';')"
if [ "$WLATE" = 1 ]; then worker 10 "playing" || bad "no worker seen while the tags were read or a song played"; fi
sleep 10
shot 1 music-1-playing
V "cp $DUMP $T/mix.raw; chmod 644 $T/mix.raw"; get $T/mix.raw "$OUT/mix.raw" || bad "the dump"
# The tones in lyrad's dump from the click on, split where lyrad reopened
# the device at another rate (scripts/lib/music-tones.py): order, pitch
# within 3% on both channels, each song whole, Alpha straight into Bravo.
get $T/lyrad.log "$OUT/lyrad.log"
J=$(python3 -I "$ROOT/scripts/lib/music-tones.py" --judge "$OUT/mix.raw" "$OUT/lyrad.log" "$D0" 2>&1)
echo "  $(echo "$J" | head -1)"
for n in order "in tune" whole gapless; do
    l=$(echo "$J" | grep "^[A-Z]* $n:")
    case "$l" in PASS*) ok "${l#PASS }" ;; FAIL*) bad "${l#FAIL }" ;; *) bad "$n: no answer ($(echo "$J" | tail -1))" ;; esac
done

echo "=== pause"
# Alpha again, paused about 1 s in (it is 3 s long), so a second Space
# finds Alpha with about 2 s to go: no GAP sleep after either input.
GAP=0 press $(( PX + 200 )) $(( PY + 38 + 22 )); sleep 1
key 0x2C                                     # Space
sleep 2
Q0=$(V "stat -f %z $DUMP"); sleep 3; Q1=$(V "stat -f %z $DUMP")
V "cp $DUMP $T/mix2.raw; chmod 644 $T/mix2.raw"; get $T/mix2.raw "$OUT/mix2.raw"; get $T/lyrad.log "$OUT/lyrad.log"
# lyrad goes on writing the device (silence) while Music is paused: about
# 3 s of 44.1 kHz stereo at the least, or a dead lyrad would pass as silence.
[ $(( ${Q1:-0} - ${Q0:-0} )) -ge 441000 ] && ok "lyrad went on writing while paused ($(( (Q1 - Q0) / 1024 )) KiB in 3 s)" || bad "the dump grew by $(( ${Q1:-0} - ${Q0:-0} )) bytes in 3 s"
check "Music is still running while paused" "$PID" "$(V "pgrep -x atrium-music | head -1")"
check "paused: the device gets silence" "loud 0" "$(python3 -I "$ROOT/scripts/lib/music-tones.py" "$OUT/mix2.raw" "$OUT/lyrad.log" "$Q0" "$Q1" 2>&1 | grep '^loud')"
shot 1 music-2-paused
GAP=0 key 0x2C                               # Space again: Alpha goes on
sleep 1; R0=$(V "stat -f %z $DUMP"); sleep 2
V "cp $DUMP $T/mix3.raw; chmod 644 $T/mix3.raw"; get $T/mix3.raw "$OUT/mix3.raw"; get $T/lyrad.log "$OUT/lyrad.log"
RT=$(python3 -I "$ROOT/scripts/lib/music-tones.py" "$OUT/mix3.raw" "$OUT/lyrad.log" "$R0" 2>&1)
case "$(echo "$RT" | grep '^L:')|$(echo "$RT" | grep '^R:')" in
    "L: A"[1-9]*"|R: A"[1-9]*) ok "a second Space plays Alpha on ($(echo "$RT" | head -2 | tr '\n' ' '))" ;;
    *) bad "after the second Space: $(echo "$RT" | tr '\n' ' ')" ;;
esac
shot 1 music-2-paused

echo "=== after"
V "pkill -x atrium-music"; sleep 4
check "no worker is left" 0 "$(V "pgrep -x atrium-music-worker | wc -l" | tr -d ' ')"
check "no panic" 0 "$(V "grep -c panicked $PLOG $T/frescod.log $T/launch.log $T/choragusd.log $T/lyrad.log 2>/dev/null | awk -F: '{s+=\$2} END {print s}'" | tr -d ' ')"
check "no song name in portcullisd's log" 0 "$(V "grep -cE 'Alpha|Bravo|Charlie|alpha.flac' $PLOG" | tr -d ' ')"
logs

echo "=== clean up"
V "pkill -x forum-wm; pkill -x frescod; pkill -x portcullisd; pkill -f 'daemon.*mus-'; pkill -x lyrad; pkill -x choragusd; rm -rf /tmp/mus; true"
gate_end
