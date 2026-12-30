#!/bin/sh
# Peregrinus on x86-64: a real, unmodified Windows application with a window,
# 7-Zip's File Manager (7zFM.exe with its 7z.dll and 7zG.exe), runs as a
# signed app in an enforcing jail with the engine as the shared runtime
# `libperegrinus.so.1`, shows its window through frescod, takes pointer and
# key input, and writes only into its own data (peregrinus.md §10.13). Its
# Add and Extract start a second program, 7zG.exe, so the jail is of the
# `windows-spawn` class with a memory limit (§10.14,
# scripts/peregrinus-spawn-vm-check.sh, which should pass first).
#
#   ARCH=amd64 SEVENZIP_FM=<dir with 7zFM.exe, 7zG.exe and 7z.dll> HOSPES_TRAP_KO=<hospes_trap.ko> \
#       sh scripts/peregrinus-7zfm-vm-check.sh [out-dir]
#
# SEVENZIP_FM is the unpacked 64-bit installer from 7-zip.org (24.09 here; the
# installer is itself a 7z archive). 7-Zip is LGPL: it is the program under
# test, fetched by whoever runs this, and never part of the tree or an image.
#
# Needs the same guest as scripts/peregrinus-window-vm-check.sh (which should
# pass first): amd64, kernel.atrium with systrap(2), the jailed stack and this
# tree's etc/jaild.policy.toml, and the disposable-guest marker, because this
# script too puts a throwaway publisher key in the guest's trust list and
# takes it out when it ends. It puts the system font library in the guest
# (scripts/vm-fonts.sh) if it is not there: the app reads it through the
# `fonts` capability, which `peregrinus-pack app --system-fonts` asks for.
#
# The pictures frescod composed (screen-*.png) and the logs land in out-dir.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin peregrinus-7zfm 19
V="$ROOT/scripts/vssh"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
: "${SEVENZIP_FM:?directory with 7zFM.exe, 7zG.exe and 7z.dll}" "${HOSPES_TRAP_KO:?hospes_trap.ko}"
[ -s "$SEVENZIP_FM/7zFM.exe" ] && [ -s "$SEVENZIP_FM/7zG.exe" ] && [ -s "$SEVENZIP_FM/7z.dll" ] \
    || gate_abort "no 7zFM.exe, 7zG.exe and 7z.dll in $SEVENZIP_FM"
command -v 7z >/dev/null 2>&1 || gate_abort "the host needs 7z (p7zip) to read the archive the app makes"
python3 -c 'import PIL' 2>/dev/null || gate_abort "the host needs python3 with Pillow"
got() { "$V" "$1" 2>/dev/null | tr -d '\r'; }
has() { printf '%s\n' "$1" | grep -c -- "$2"; }
T=x86_64-unknown-freebsd
W="${1:-${PG_WORK:-$(mktemp -d)}}"; mkdir -p "$W"
P=/var/tmp/pgfm
# A new app id each run, so the app starts with no data of its own, as after a first install:
# the File Manager remembers the folder it was in. (An app's overlay cannot simply be removed
# for a rerun: what the app deleted through the union mount left whiteouts that readdir hides,
# and `rm -r` of the overlay fails with ENOTEMPTY.)
ID=org.atrium.peregrinus.fm$(date +%s)

[ "$(got 'test -f /etc/atrium-disposable-guest && echo yes')" = yes ] \
    || gate_abort "the guest is not marked disposable (/etc/atrium-disposable-guest): this gate changes its trust list"
# Whatever happens below, the throwaway key leaves the guest's trust list.
trap 'got "rm -f /etc/atrium/publishers/peregrinus-gate.pem; pkill -x opifexd; pkill -x frescod; for j in \$(jls -h jid name | grep peregrinus_fm | cut -d\" \" -f1); do pkill -9 -j \$j; done" >/dev/null 2>&1' EXIT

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
cp "$SEVENZIP_FM/7zFM.exe" "$SEVENZIP_FM/7zG.exe" "$SEVENZIP_FM/7z.dll" "$S/fm/"
cp "$HOSPES_TRAP_KO" "$S/hospes_trap.ko"
tar -C "$S" -czf "$W/stage.tgz" .
"$V" "rm -rf $P && mkdir -p $P && cat > $P/s.tgz" < "$W/stage.tgz"
g() { "$V" "$1" >/dev/null 2>&1; }
put() { "$V" "cat > $2" < "$1"; }
. "$ROOT/scripts/vm-fonts.sh"; vm_install_fonts; vm_install_ui_font
[ "$(got 'ls /usr/share/fonts/atrium/liberation | grep -c ttf')" -gt 0 ] || gate_abort "the font library did not reach the guest"

"$V" "set -e; cd $P; tar xzf s.tgz; rm s.tgz; chmod 755 frescod peregrinus-pack launch opifex opifexd opifex-check opifex-fetch; chmod 644 fm/*
  kldstat -q -n hospes_trap && kldunload hospes_trap; kldload ./hospes_trap.ko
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
  ./peregrinus-pack app --id $ID --name '7-Zip File Manager' --launch $P/launch \
      --target windows-x86_64 --mode gui --native-lane --system-fonts --start-programs 1024 --entrypoint guest/7zFM.exe \
      --guest $P/fm --out fmapp --archive fmapp.insula --sign k/platform
  mkdir -p web/gate.invalid
  for b in rt fmapp; do
      ./opifex catalog add site \$b --arch amd64 --archive \$b.insula --url https://gate.invalid/\$b.insula
      cp \$b.insula web/gate.invalid/
  done
  ./opifex catalog head site --key k/catalog
  openssl ec -in k/platform -pubout -out /etc/atrium/publishers/peregrinus-gate.pem 2>/dev/null
  pkill -x opifexd || true; sleep 1
  rm -rf /var/lib/atrium/apps/org.atrium.peregrinus.fm[0-9]*
  mkdir -p state /var/lib/atrium/apps
  OPIFEX_SOCKET=$P/opifex.sock OPIFEX_STATE=$P/state OPIFEX_ROOT_TOML=$P/site/root.toml OPIFEX_CHECK=$P/opifex-check \
      OPIFEX_DAILY=0 PRAECO_SOCKET=none OPIFEX_SHEET_UID=none OPIFEX_FETCH='$P/opifex-fetch --dir $P/web' \
      daemon -f -o $P/opifexd.log $P/opifexd
  i=0; while [ \$i -lt 50 ] && ! test -S $P/opifex.sock; do sleep 0.2; i=\$((i+1)); done
  OPIFEX_SOCKET=$P/opifex.sock ./opifex sync $P/site
  dmesg -c >/dev/null" > "$W/install.log" 2>&1 \
    || gate_abort "setup failed in the guest: $(tail -2 "$W/install.log" | tr '\n' ' ')"
ok "frescod up (headless), module loaded, font library in place, runtime and the File Manager published in a signed catalog"

ask() { got "printf '%s\n' '$1' | nc -U -w 180 $P/opifex.sock"; }
sha=$(ask "{\"op\":\"describe\",\"id\":\"$ID\"}" | sed -n 's/.*"manifest_sha256":"\([0-9a-f]*\)".*/\1/p')
ask "{\"op\":\"install_approved\",\"id\":\"$ID\",\"manifest_sha256\":\"$sha\",\"for_uid\":0}" >> "$W/install.log"
got "portcullis policy grant $ID" >> "$W/install.log"
A=/var/lib/atrium/apps/$ID
check "installed by the package daemon, with the published engine library linked in and the Windows files unchanged" "1 1 3" \
    "$(grep -c '"answer":"done"' "$W/install.log") $(got "sha256 -q $A/usr/lib/libperegrinus.so.1 $P/libperegrinus.so.1 | sort -u | wc -l" | tr -d ' ') $(got "cd $A/guest && sha256 -q 7zFM.exe 7zG.exe 7z.dll" | sort | comm -12 - "$(cd "$SEVENZIP_FM" && sha256sum 7zFM.exe 7zG.exe 7z.dll | cut -d' ' -f1 | sort > "$W/want.sha"; echo "$W/want.sha")" | wc -l | tr -d ' ')"
M=$(got "cat $P/fmapp/atrium.toml")
check "its manifest asks for the windows-spawn class with a memory limit, fresco, the font library read-only and the shared runtime; no network, no files" "1 1 1 1 1 0 0" \
    "$(has "$M" '^syscalls = "windows-spawn"') $(has "$M" '^memory = "1024M"') $(has "$M" '^graphics = "fresco"') $(has "$M" '^paths = \["/usr/share/fonts/atrium"\]') $(has "$M" '^id = "org.atrium.runtime.peregrinus"') $(has "$M" 'network') $(has "$M" 'filesystem')"

# One frame of the screen, as frescod composed it, to out-dir/screen-NAME.png.
shot() { sleep "${2:-2}"; got "openssl base64 -A -in $P/gui/screen.png" | python3 -I -c 'import sys,base64; open(sys.argv[1],"wb").write(base64.b64decode(sys.stdin.read()))' "$W/screen-$1.png"; }
# Input through frescod's injector: one line per event.
inject() { for l in "$@"; do printf '%s\n' "$l"; done > "$W/inject.txt"; "$V" "nc -U -w 2 $P/gui/inject.sock" < "$W/inject.txt" >/dev/null 2>&1; }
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
# Interface text is thin and dark grey: 96 96 96 94 below is any grey from 2 to 190, which no
# surface of the Light look is.
# Its colour is neutral-600 (#5A636C) of the Light look (docs/design/atrium-visual-language.md;
# grey_text in Vaahana's theme_draw.rs), blended with the surface at the edges.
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
# Atrium Light dialog surfaces: bg_elevated (#FFFFFF) / bg_canvas (#FAFBFC) and bg_surface (#F2F4F6).
dialog_bg() { pixels_any "$1" "$2" "$3" "$4" "$5" 6 255 255 255 242 244 246; }
atleast() { [ "$1" -ge "$2" ] 2>/dev/null && echo 1 || echo 0; }

shot empty 1
"$V" "cd $P; rm -f fm.out fm.jail; (timeout 600 portcullis launch --no-prompt $ID > fm.out 2>&1 < /dev/null; echo \"rc=\$?\" >> fm.out) >/dev/null 2>&1 &
  sleep 8; mount | grep 'peregrinus.fm.*/usr/share/fonts/atrium' > fm.mount; for j in \$(jls -h jid | tail -n +2); do echo \"mode=\$(jls -j \$j -h sysfil.mode 2>/dev/null | tail -1) \$(jls -j \$j -h name | tail -1)\"; done | grep peregrinus_fm > fm.jail" >/dev/null 2>&1
# Wait for the window (the toolbar's green Add picture and the folder list's text), up to 60 s:
# how long the start takes depends on the machine, and the time is printed, not judged.
t0=$(date +%s); i=0
while [ $i -lt 20 ]; do
    shot open 1
    [ "$(pixels open 18 26 22 22 0 255 0)" -ge 100 ] 2>/dev/null && [ "$(pixels open 22 146 82 14 96 96 96 94)" -ge 80 ] 2>/dev/null && break
    i=$((i+1)); sleep 2
done
echo "    window complete about $(( $(date +%s) - t0 + 8 )) s after the launch (emulated guest; not a product number)"
shot open 2

# The window, as frescod composed it: the toolbar's Add (green) and Delete (red) pictures, and
# text in the menu bar and the folder list. The empty screen before the launch has neither.
ADD=$(pixels open 18 26 22 22 0 255 0); DEL=$(pixels open 298 26 22 22 255 0 0)
check "the File Manager's window is on the screen (toolbar pictures; none before the launch)" "1 1 0 0" \
    "$(atleast "$ADD" 100) $(atleast "$DEL" 80) $(pixels empty 18 26 22 22 0 255 0) $(pixels empty 298 26 22 22 255 0 0)"
check "it draws text with the system font library (menu bar and folder names)" "1 1" \
    "$(atleast "$(pixels open 4 2 248 14 96 96 96 94)" 60) $(atleast "$(pixels open 22 146 82 14 96 96 96 94)" 80)"
FM=$(got "cat $P/fm.mount")
check "the font library is in the jail read-only, noexec and nosuid, and holds no symbolic link" "1 1 1 1 0" \
    "$(has "$FM" 'nullfs') $(has "$FM" 'read-only') $(has "$FM" 'noexec') $(has "$FM" 'nosuid') $(got 'find /usr/share/fonts/atrium -type l | wc -l' | tr -d ' ')"
check "the jail ran with the filter enforcing (sysfil.mode 2)" 1 "$(got "grep -c '^mode=2 ' $P/fm.jail")"

# Open Documents with a double click, press F7 (Create Folder): its dialog is a second window.
inject "MOVE 60 153" "BTN 1 1" "BTN 1 0" "BTN 1 1" "BTN 1 0"; sleep 3
# The picture can be caught while the window is still being drawn again (an emulated guest
# takes seconds over it), so each picture below is taken again, a bounded number of times,
# until it shows what is waited for.
dialog_up() { [ "$(atleast "$(dialog_bg dialog 0 0 384 120)" 20000) $(atleast "$(pixels dialog 12 12 70 12 96 96 96 94)" 20)" = "1 1" ]; }
key 0x40; n=0; while shot dialog 3; ! dialog_up && [ $n -lt 5 ]; do n=$((n+1)); done
check "a double click opens Documents and F7 brings up the Create Folder dialog" "1 1" \
    "$(atleast "$(dialog_bg dialog 0 0 384 120)" 20000) $(atleast "$(pixels dialog 12 12 70 12 96 96 96 94)" 20)"
# Type a name after the one it offers and accept: the new folder is selected in the list.
click 300 42; sleep 1
key 0x10; key 0x04; key 0x07; key 0x08; sleep 1    # m a d e
made_shown() { [ "$(atleast "$(pixels_any made 22 126 128 14 16 244 222 192 158 102 40)" 500)" = 1 ]; }
key 0x28; n=0; while shot made 3; ! made_shown && [ $n -lt 5 ]; do n=$((n+1)); done
echo "    the new folder was on the picture after $(( (n + 1) * 3 )) s or so (emulated guest; not a product number)"
check "typing a name and Enter makes the folder and selects it in the list" 1 "$(atleast "$(pixels_any made 22 126 128 14 16 244 222 192 158 102 40)" 500)"
N="New Foldermade"
# (Earlier runs of this check left the same name in their own apps' data: those are not "elsewhere".)
check "the folder is in the app's own data, and nowhere else in the guest" "1 0" \
    "$(got "find /root/.atrium/apps/$ID -type d -name '$N' | wc -l" | tr -d ' ') $(got "find / -name '$N' -not -path '/root/.atrium/apps/org.atrium.peregrinus.fm[0-9]*/*' -not -path '/var/lib/atrium/jails/$ID/*' 2>/dev/null | wc -l" | tr -d ' ')"

# Add (the toolbar's first button) with the folder selected: the File Manager starts 7zG.exe, a
# second process in the same jail, whose Add to Archive dialog is a window of its own.
D=/root/.atrium/apps/$ID
# The launcher's processes in the jail that are running. (The File Manager never waits for 7zG.exe:
# once ended it stays in the table until the engine reaps it, before the next program starts.)
procs() { got "ps -J \$(jls -h jid name | grep peregrinus_fm | head -1 | cut -d' ' -f1) -o state= -o comm= | grep -v '^Z' | grep -c 'launch\$'"; }
dead() { got "ps -J \$(jls -h jid name | grep peregrinus_fm | head -1 | cut -d' ' -f1) -o state= -o comm= | grep -c '^Z'"; }
until_file() { i=0; while [ $i -lt 40 ] && [ "$(got "find $D $1 | wc -l" | tr -d ' ')" = 0 ]; do sleep 1; i=$((i+1)); done; }
until_procs() { i=0; while [ $i -lt 40 ] && [ "$(procs)" != "$1" ]; do sleep 1; i=$((i+1)); done; }
ONE=$(procs)
click 29 37; shot add 12
check "Add starts a second program in the same jail, and its Add to Archive dialog is on the screen" "1 2 1 1" \
    "$ONE $(procs) $(atleast "$(dialog_bg add 0 0 620 500)" 150000) $(atleast "$(pixels add 10 240 180 90 96 96 96 94)" 150)"
click 348 480; until_file "-name '$N.7z' -size +0"; until_procs 1
got "openssl base64 -A -in \"\$(find $D -name '$N.7z' | head -1)\"" | python3 -I -c 'import sys,base64; open(sys.argv[1],"wb").write(base64.b64decode(sys.stdin.read()))' "$W/made.7z"
check "OK writes the archive into the app's own data, the second program ends, and the archive holds the folder (read on the host)" "1 1 1" \
    "$(got "find $D -name '$N.7z' | wc -l" | tr -d ' ') $(procs) $(7z l "$W/made.7z" 2>/dev/null | grep -c "D\.\.\.\..* $N\$")"
# View, Refresh shows the archive; select it and Extract: 7zG.exe again, with its Extract dialog.
# Each step waits, a bounded number of times, for the picture to show the one before it: the open
# menu's Refresh, then the list's second row.
click 89 9; n=0; while shot view 2; [ "$(atleast "$(pixels view 60 497 140 14 96 96 96 94)" 20)" != 1 ] && [ $n -lt 8 ]; do n=$((n+1)); done
click 132 504; n=0; while shot refreshed 2; [ "$(atleast "$(pixels refreshed 22 146 128 14 96 96 96 94)" 80)" != 1 ] && [ $n -lt 8 ]; do n=$((n+1)); done
click 60 153; sleep 1; click 84 37; shot extract 8
check "the list shows the archive after a refresh, and Extract brings up the second program's dialog" "2 1" \
    "$(procs) $(atleast "$(dialog_bg extract 0 0 520 270)" 80000)"
click 252 252; until_file "-type d -path '*/$N/$N'"; until_procs 1
check "OK unpacks the archive: the folder is back, inside the folder Extract named; at most the last 7zG is still in the process table" "1 1 1" \
    "$(got "find $D -type d -path '*/$N/$N' | wc -l" | tr -d ' ') $(procs) $([ "$(dead)" -le 1 ] && echo 1 || echo 0)"

# File, Exit: the last item of the File menu as it is with a file or folder selected (it starts with a 7-Zip submenu then).
click 16 10; shot menu 2; click 50 680
i=0; while [ $i -lt 20 ] && [ "$(got "grep -c '^rc=' $P/fm.out")" != 1 ]; do sleep 1; i=$((i+1)); done
O=$(got "cat $P/fm.out")
check "File, Exit ends the program with exit code 0" 1 "$(has "$O" '^rc=0$')"
check "the engine reported no missing Windows function and no error" "0 0" "$(has "$O" 'unimplemented API') $(printf '%s\n' "$O" | grep -ci 'panicked\|error')"
printf '%s\n' "$O" | grep -v '^rc=' | grep . | head -5 | cut -c1-160 | sed 's/^/    /'
D=$(got "dmesg | grep 'sysfil:.*denied'")
check "the kernel logged no refused call" 0 "$(printf '%s' "$D" | grep -c denied)"
printf '%s\n' "$D" | grep . | sort | uniq -c | head -5 | sed 's/^/    /'
check "frescod is still running" 1 "$(got 'pgrep -x frescod | wc -l' | tr -d ' ')"
got 'pkill -x frescod' >/dev/null
check "the throwaway key is out of the guest's trust list" 0 "$(got 'rm -f /etc/atrium/publishers/peregrinus-gate.pem; ls /etc/atrium/publishers | grep -c peregrinus-gate')"
gate_end
