#!/bin/sh
# Peregrinus on x86-64: a second real, unmodified Windows application, the
# text editor AkelPad, as a signed app in an enforcing jail of the plain
# `windows` class (one process, no memory limit): its window and menu, typed
# text, Save through the engine's file dialog into the app's own Documents
# folder, Exit, and after a relaunch Open of the same file (peregrinus.md
# §10.15).
#
#   ARCH=amd64 AKELPAD=<unpacked AkelPad x64 folder> HOSPES_TRAP_KO=<hospes_trap.ko> \
#       sh scripts/peregrinus-akelpad-vm-check.sh [out-dir]
#
# AKELPAD is the unpacked AkelPad-4.9.8-x64-bin-eng.zip from
# sourceforge.net/projects/akelpad (AkelPad.exe and AkelFiles/). AkelPad is
# under the BSD licence; it is the program under test, fetched by whoever runs
# this, and not part of the tree or an image.
#
# Needs the same guest as scripts/peregrinus-7zfm-vm-check.sh (which should
# pass first), and like it puts a throwaway publisher key in the guest's trust
# list and takes it out when it ends. It installs this tree's
# etc/jaild.policy.toml and restarts jaild.
#
# The pictures frescod composed (screen-*.png) and the logs land in out-dir.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin peregrinus-akelpad 15
: "${AKELPAD:?the unpacked AkelPad x64 folder}" "${HOSPES_TRAP_KO:?hospes_trap.ko}"
[ -s "$AKELPAD/AkelPad.exe" ] || gate_abort "no AkelPad.exe in $AKELPAD"
V="$ROOT/scripts/vssh"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
python3 -c 'import PIL' 2>/dev/null || gate_abort "the host needs python3 with Pillow"
got() { "$V" "$1" 2>/dev/null | tr -d '\r'; }
has() { printf '%s\n' "$1" | grep -c -- "$2"; }
T=x86_64-unknown-freebsd
W="${1:-${PG_WORK:-$(mktemp -d)}}"; mkdir -p "$W"
P=/var/tmp/pgak
# A new app id each run, so the app starts with no data of its own, as after a first install
# (peregrinus-7zfm-vm-check.sh says why an app's data cannot simply be removed for a rerun).
ID=org.atrium.peregrinus.ak$(date +%s)

[ "$(got 'test -f /etc/atrium-disposable-guest && echo yes')" = yes ] \
    || gate_abort "the guest is not marked disposable (/etc/atrium-disposable-guest): this gate changes its trust list"
# Whatever happens below, the throwaway key leaves the guest's trust list.
trap 'got "rm -f /etc/atrium/publishers/peregrinus-gate.pem; pkill -x opifexd; pkill -x frescod; for j in \$(jls -h jid name | grep peregrinus_ak | cut -d\" \" -f1); do pkill -9 -j \$j; done" >/dev/null 2>&1' EXIT

set -- env   # dash passes no arguments to a sourced file
. "$ROOT/scripts/cloud-vm.sh" >/dev/null 2>&1
# The engine's C shims are compiled for the guest, as position-independent code for the library.
CC_x86_64_unknown_freebsd="${CC_x86_64_unknown_freebsd:-clang}"
CFLAGS_x86_64_unknown_freebsd="--target=$T --sysroot=$SYSROOT -fPIC"
export CC_x86_64_unknown_freebsd CFLAGS_x86_64_unknown_freebsd
build() { (cd "$1" && shift && RUSTFLAGS="$CROSS_RUSTFLAGS" cargo build --release --target $T "$@" >"$W/build.log" 2>&1) || gate_abort "build failed in $1 ($W/build.log)"; }
build "$ROOT/frescod"
build "$ROOT/peregrinus/peregrinus-pack"
build "$ROOT/peregrinus/peregrinus-runtime" --features vaahana-engine
PEREGRINUS_LIB_DIR="$ROOT/peregrinus/peregrinus-runtime/target/$T/release"; export PEREGRINUS_LIB_DIR
build "$ROOT/peregrinus/peregrinus-launch" --bin launch
build "$ROOT/portcullis" -p opifex --bin opifex --bin opifexd --bin opifex-check --bin opifex-fetch

S="$W/stage"; rm -rf "$S"; mkdir -p "$S/fm"
O="$ROOT/portcullis/target/$T/release"
cp "$ROOT/frescod/target/$T/release/frescod" "$ROOT/peregrinus/peregrinus-pack/target/$T/release/peregrinus-pack" \
   "$ROOT/peregrinus/peregrinus-launch/target/$T/release/launch" \
   "$O/opifex" "$O/opifexd" "$O/opifex-check" "$O/opifex-fetch" "$S/" || gate_abort "a built file is missing"
cp "$PEREGRINUS_LIB_DIR/libperegrinus.so" "$S/libperegrinus.so.1" || gate_abort "no libperegrinus.so"
cp -R "$AKELPAD"/. "$S/fm/"
cp "$HOSPES_TRAP_KO" "$S/hospes_trap.ko"; cp "$ROOT/etc/jaild.policy.toml" "$S/jaild.policy.toml"
tar -C "$S" -czf "$W/stage.tgz" .
"$V" "rm -rf $P && mkdir -p $P && cat > $P/s.tgz" < "$W/stage.tgz"
g() { "$V" "$1" >/dev/null 2>&1; }
put() { "$V" "cat > $2" < "$1"; }
. "$ROOT/scripts/vm-fonts.sh"; vm_install_fonts; vm_install_ui_font
[ "$(got 'ls /usr/share/fonts/atrium/liberation | grep -c ttf')" -gt 0 ] || gate_abort "the font library did not reach the guest"

"$V" "set -e; cd $P; tar xzf s.tgz; rm s.tgz; chmod 755 frescod peregrinus-pack launch opifex opifexd opifex-check opifex-fetch; chmod -R a+rX fm
  kldstat -q -n hospes_trap && kldunload hospes_trap; kldload ./hospes_trap.ko
  # This tree's policy, keeping the machine's own answer on resource limits.
  r=\$(grep -c '^allow_rctl = true' /etc/atrium/jaild.policy.toml || true); cp jaild.policy.toml /etc/atrium/jaild.policy.toml
  [ \"\$r\" = 0 ] || grep -q '^allow_rctl' /etc/atrium/jaild.policy.toml || printf '\n[resource_control]\nallow_rctl = true\n' >> /etc/atrium/jaild.policy.toml
  service atrium-jaild restart >/dev/null 2>&1; sleep 3
  pgrep -x portcullisd >/dev/null || { mkdir -p /atrium/sockets; rm -f /atrium/sockets/portcullis.sock
      daemon -f -o $P/portcullisd.log /usr/local/bin/portcullisd --socket /atrium/sockets/portcullis.sock; sleep 4; }
  test -S /atrium/sockets/portcullis.sock
  mkdir -p /atrium/sockets/fresco /atrium/sockets/fresco-activation $P/gui; chmod 777 $P/gui
  pkill -x frescod || true; sleep 1
  rm -f /atrium/sockets/fresco/fresco.sock /atrium/sockets/fresco-activation/fresco-activation.sock
  env FRESCOD_SPLIT=0 FRESCOD_RENDERER=compute FRESCOD_HEADLESS_PNG=$P/gui/screen \
      FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock FRESCOD_WM_SOCK=$P/gui/wm.sock \
      FRESCOD_INPUT_SOCK=$P/gui/inject.sock FRESCOD_INJECT_ACTIVATION=1 \
      FRESCOD_ACTIVATION_SOCK=/atrium/sockets/fresco-activation/fresco-activation.sock \
      daemon -f -o $P/gui/frescod.log $P/frescod </dev/null
  i=0; while [ \$i -lt 40 ] && ! test -S $P/gui/inject.sock; do sleep 1; i=\$((i+1)); done
  test -S /atrium/sockets/fresco/fresco.sock; test -S $P/gui/inject.sock
  chmod 666 /atrium/sockets/fresco/fresco.sock
  # A catalog with throwaway keys: three root keys (two sign), a catalog key, a platform key.
  mkdir k; for n in one two three platform catalog; do
      openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out k/\$n 2>/dev/null; done
  ./opifex catalog root-new site --name 'Peregrinus gate' --root k/one --root k/two --root k/three \
      --catalog k/catalog --platform k/platform
  ./opifex catalog root-sign site --key k/one; ./opifex catalog root-sign site --key k/two
  ./peregrinus-pack runtime --lib libperegrinus.so.1 --out rt --arch amd64 --archive rt.insula --sign k/platform
  ./peregrinus-pack app --id $ID --name AkelPad --launch $P/launch \
      --target windows-x86_64 --mode gui --native-lane --system-fonts --entrypoint guest/AkelPad.exe \
      --guest $P/fm --out fmapp --archive fmapp.insula --sign k/platform
  mkdir -p web/gate.invalid
  for b in rt fmapp; do
      ./opifex catalog add site \$b --arch amd64 --archive \$b.insula --url https://gate.invalid/\$b.insula
      cp \$b.insula web/gate.invalid/
  done
  ./opifex catalog head site --key k/catalog
  openssl ec -in k/platform -pubout -out /etc/atrium/publishers/peregrinus-gate.pem 2>/dev/null
  pkill -x opifexd || true; sleep 1
  rm -rf /var/lib/atrium/apps/org.atrium.peregrinus.ak[0-9]*
  mkdir -p state /var/lib/atrium/apps
  OPIFEX_SOCKET=$P/opifex.sock OPIFEX_STATE=$P/state OPIFEX_ROOT_TOML=$P/site/root.toml OPIFEX_CHECK=$P/opifex-check \
      OPIFEX_DAILY=0 PRAECO_SOCKET=none OPIFEX_SHEET_UID=none OPIFEX_FETCH='$P/opifex-fetch --dir $P/web' \
      daemon -f -o $P/opifexd.log $P/opifexd
  i=0; while [ \$i -lt 50 ] && ! test -S $P/opifex.sock; do sleep 0.2; i=\$((i+1)); done
  OPIFEX_SOCKET=$P/opifex.sock ./opifex sync $P/site
  dmesg -c >/dev/null" > "$W/install.log" 2>&1 \
    || gate_abort "setup failed in the guest: $(tail -2 "$W/install.log" | tr '\n' ' ')"
ok "frescod up (headless), module loaded, font library in place, runtime and the editor published in a signed catalog"

ask() { got "printf '%s\n' '$1' | nc -U -w 180 $P/opifex.sock"; }
sha=$(ask "{\"op\":\"describe\",\"id\":\"$ID\"}" | sed -n 's/.*"manifest_sha256":"\([0-9a-f]*\)".*/\1/p')
ask "{\"op\":\"install_approved\",\"id\":\"$ID\",\"manifest_sha256\":\"$sha\",\"for_uid\":0}" >> "$W/install.log"
got "portcullis policy grant $ID" >> "$W/install.log"
A=/var/lib/atrium/apps/$ID
check "installed by the package daemon, with the published engine library linked in and the Windows program unchanged" "1 1 1" \
    "$(grep -c '"answer":"done"' "$W/install.log") $(got "sha256 -q $A/usr/lib/libperegrinus.so.1 $P/libperegrinus.so.1 | sort -u | wc -l" | tr -d ' ') $(got "sha256 -q $A/guest/AkelPad.exe" | grep -c "$(sha256sum "$AKELPAD/AkelPad.exe" | cut -d' ' -f1)")"
M=$(got "cat $P/fmapp/atrium.toml")
check "its manifest asks for the plain windows class, fresco, the font library read-only and the shared runtime; no memory limit, network or files" "1 1 1 1 0 0 0" \
    "$(has "$M" '^syscalls = "windows"$') $(has "$M" '^graphics = "fresco"') $(has "$M" '^paths = \["/usr/share/fonts/atrium"\]') $(has "$M" '^id = "org.atrium.runtime.peregrinus"') $(has "$M" 'resources') $(has "$M" 'network') $(has "$M" 'files')"

# One frame of the screen, as frescod composed it, to out-dir/screen-NAME.png.
shot() { sleep "${2:-2}"; got "openssl base64 -A -in $P/gui/screen.png" | python3 -I -c 'import sys,base64; open(sys.argv[1],"wb").write(base64.b64decode(sys.stdin.read()))' "$W/screen-$1.png"; }
# Input through frescod's injector: one line per event.
# ssh's own failure (255: a busy guest) means nothing was sent: send it again.
inject() {
    for l in "$@"; do printf '%s\n' "$l"; done > "$W/inject.txt"
    for try in 1 2 3; do
        "$V" "nc -U -w 2 $P/gui/inject.sock" < "$W/inject.txt" >/dev/null 2>&1; [ $? = 255 ] || return 0
    done
    echo "    lost input: $*"
}
click() { inject "MOVE $1 $2" "BTN 1 1" "BTN 1 0"; }
key() { inject "KEY $1 1 ${2:-0}" "KEY $1 0 ${2:-0}"; }
# pixels X Y W H R G B TOL: how many pixels of that colour the box holds.
pixels() { python3 -I - "$W/screen-$1.png" "$2" "$3" "$4" "$5" "$6" "$7" "$8" "${9:-24}" <<'PY'
import sys
from PIL import Image
p, x, y, w, h, r, g, b, tol = sys.argv[1], *map(int, sys.argv[2:])
try:
    d = Image.open(p).convert('RGB').crop((x, y, x + w, y + h)).tobytes()
except Exception:
    print(-1); raise SystemExit
print(sum(1 for i in range(0, len(d), 3) if abs(d[i]-r) <= tol and abs(d[i+1]-g) <= tol and abs(d[i+2]-b) <= tol))
PY
}
# pixels_any NAME X Y W H TOL R1 G1 B1 [R2 G2 B2 ...]: count pixels matching any target colour.
pixels_any() {
    _pa_p="$W/screen-$1.png"; shift
    python3 -I - "$_pa_p" "$@" <<'PY'
import sys
from PIL import Image
p = sys.argv[1]
nums = list(map(int, sys.argv[2:]))
x, y, w, h, tol = nums[:5]
rest = nums[5:]
if len(rest) < 3 or len(rest) % 3 != 0:
    print(-1); raise SystemExit
targets = [(rest[i], rest[i + 1], rest[i + 2]) for i in range(0, len(rest), 3)]
try:
    d = Image.open(p).convert('RGB').crop((x, y, x + w, y + h)).tobytes()
except Exception:
    print(-1); raise SystemExit
n = 0
for i in range(0, len(d), 3):
    r, g, b = d[i], d[i + 1], d[i + 2]
    for tr, tg, tb in targets:
        if abs(r - tr) <= tol and abs(g - tg) <= tol and abs(b - tb) <= tol:
            n += 1
            break
print(n)
PY
}
atleast() { [ "$1" -ge "$2" ] 2>/dev/null && echo 1 || echo 0; }
# Dark pixels in the menu bar, and where the first line of text is drawn (the caret alone is under 30).
# Interface text is thin and dark grey: any grey up to 190. A box with no light surface behind it
# (the empty screen) has no text in it.
# Its colour is neutral-600 (#5A636C) of the Light look (docs/design/atrium-visual-language.md;
# grey_text in Vaahana's theme_draw.rs), blended with the surface at the edges.
menu() { [ "$(pixels "$1" 4 2 200 14 243 244 246 12)" -ge 1000 ] && pixels "$1" 4 2 200 14 96 96 96 94 || echo 0; }
text() { [ "$(pixels "$1" 4 40 200 100 250 250 252 12)" -ge 10000 ] && pixels "$1" 4 22 60 16 0 0 0 200 || echo 0; }
# The engine's file dialog: either FEN1 v2 Atrium card (bronze IDOK primary CTA #9E6628
# at (374,216,86,26) + elevated/surface body) or Atrium Light GDI surface (#F2F4F6 / #EFEFEF).
dialog_open() {
    if [ "$(pixels "$1" 368 210 98 38 158 102 40 24)" -ge 800 ] 2>/dev/null \
        && [ "$(pixels_any "$1" 10 285 440 30 6 255 255 255 242 244 246)" -ge 8000 ] 2>/dev/null; then
        echo 1
    elif [ "$(pixels_any "$1" 10 285 440 30 4 242 244 246 239 239 239)" -ge 8000 ] 2>/dev/null; then
        echo 1
    else
        echo 0
    fi
}
# start OUT: launch the app; it runs until it is told to exit.
start() { "$V" "cd $P; rm -f $1; (timeout 600 portcullis launch --no-prompt $ID > $1 2>&1 < /dev/null; echo \"rc=\$?\" >> $1) >/dev/null 2>&1 &
  sleep 14; for j in \$(jls -h jid | tail -n +2); do echo \"mode=\$(jls -j \$j -h sysfil.mode 2>/dev/null | tail -1) \$(jls -j \$j -h name | tail -1)\"; done | grep peregrinus_ak > fm.jail" >/dev/null 2>&1; }
ended() { i=0; while [ $i -lt 20 ] && [ "$(got "grep -c '^rc=' $P/$1")" != 1 ]; do sleep 1; i=$((i+1)); done; got "cat $P/$1"; }
ctrl() { inject "KEY 0xe0 1 1" "KEY $1 1 1" "KEY $1 0 1" "KEY 0xe0 0 0"; }
note() { key 0x11; key 0x12; key 0x17; key 0x08; }   # n o t e
# typestr TEXT: lower-case letters, digits, '.', ':' and '\' as key presses.
typestr() { printf '%s' "$1" | od -An -v -tu1 | tr -s ' ' '\n' | while read -r c; do
    case "$c" in
        '') ;;
        46) key 0x37 ;; 92) key 0x31 ;; 48) key 0x27 ;;
        58) inject "KEY 0xe1 1 2" "KEY 0x33 1 2" "KEY 0x33 0 2" "KEY 0xe1 0 0" ;;
        49|5[0-7]) key $((c - 49 + 30)) ;;
        *) [ "$c" -ge 97 ] && [ "$c" -le 122 ] && key $((c - 97 + 4)) ;;
    esac; done; }

shot empty 1
start run1.out
shot open 1
check "the editor's window is on the screen (its menu bar; nothing before the launch), no text in it yet" "1 0 0" \
    "$(atleast "$(menu open)" 150) $(menu empty) $(atleast "$(text open)" 45)"
check "the jail ran with the filter enforcing (sysfil.mode 2), one process" "1 1" \
    "$(got "grep -c '^mode=2 ' $P/fm.jail") $(got "ps -J \$(jls -h jid name | grep peregrinus_ak | cut -d' ' -f1) -o comm= | grep -c launch")"

click 300 300; key 0x0b; key 0x08; key 0x0f; key 0x0f; key 0x12   # h e l l o
shot typed 5
check "typed keys appear as text" 1 "$(atleast "$(text typed)" 45)"

# Ctrl+S: the engine's Save dialog. The program names no folder and its own is read-only, so
# the dialog starts in the app's Documents: a bare name typed there must land in it.
ctrl 0x16; shot save 4
check "Save brings up the file dialog" "1 0" "$(dialog_open save) $(dialog_open typed)"
note; key 0x28; shot saved 4
F=$(got "find / -name 'note.txt' -newer $P/fm.jail -not -path '/proc/*' 2>/dev/null")
D=$(got "ls -d /root/.atrium/apps/$ID/*/Documents/note.txt 2>/dev/null")
check "the file is in the app's own Documents folder with the typed text, and nowhere outside the app's data" "1 1 0 1" \
    "$(has "$D" '/Documents/note.txt$') $(got "grep -c '^hello' $D") $(printf '%s\n' "$F" | grep -v "/$ID/" | grep -c note) $(atleast "$(text saved)" 45)"
check "nothing was written into the installed program" 0 "$(got "find $A -newer $P/fm.jail | wc -l" | tr -d ' ')"

# File > Exit, by the menu.
click 16 9; shot menu 3
click 50 354
R=$(ended run1.out)
check "File > Exit ends the program with exit code 0 and the jail is gone" "1 0" "$(has "$R" '^rc=0$') $(got 'jls -h name | grep -c peregrinus_ak')"

# Again: the app's data is still there. The editor itself names the folder its Open dialog
# starts in (its own), so the file is opened by its full Windows path: the home as the program
# is shown it, C:\Users\user, which must lead to the same file in the app's data.
start run2.out
shot again 1
ctrl 0x12; shot opendlg 7
typestr 'c:\users\user\documents\note.txt'; key 0x28; shot reopened 5
check "after a relaunch, Open shows the saved file's text again (no text before, the dialog, then the text with the dialog gone)" "0 1 1 1 0" \
    "$(atleast "$(text again)" 45) $(dialog_open opendlg) $(atleast "$(text reopened)" 45) $(atleast "$(menu reopened)" 150) $(dialog_open reopened)"
key 0x29   # Esc is Exit in this editor
R=$(ended run2.out)
check "Esc, the editor's own key for Exit, ends the second run with exit code 0" 1 "$(has "$R" '^rc=0$')"

# A third time: Alt+F4 with the keyboard in the edit control closes the window.
start run3.out
shot third 1
inject "KEY 0xe2 1 4" "KEY 0x3d 1 4" "KEY 0x3d 0 4" "KEY 0xe2 0 0"
R=$(ended run3.out)
check "Alt+F4 closes the window and the program ends with exit code 0" "1 1" "$(atleast "$(menu third)" 150) $(has "$R" '^rc=0$')"

D=$(got 'dmesg | grep sysfil')
check "no call was refused by the filter in any run" 0 "$(printf '%s' "$D" | grep -c denied)"
printf '%s\n' "$D" | grep denied | sort | uniq -c | head -5 | sed 's/^/    /'
check "the throwaway key is out of the guest's trust list" 0 "$(got 'rm -f /etc/atrium/publishers/peregrinus-gate.pem; ls /etc/atrium/publishers | grep -c peregrinus-gate')"
gate_end
