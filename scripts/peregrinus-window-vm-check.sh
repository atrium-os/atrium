#!/bin/sh
# Peregrinus on x86-64: an unmodified Windows program with a window runs as a
# signed app in an enforcing jail of the `windows` class, with the engine as
# the shared runtime `libperegrinus.so.1`, draws through frescod and receives
# a key press (peregrinus.md §10.12, step R3).
#
#   ARCH=amd64 WINRAWSYS=<winrawsys.exe> HOSPES_TRAP_KO=<hospes_trap.ko> \
#       sh scripts/peregrinus-window-vm-check.sh
#
# Needs a running amd64 guest on a kernel.atrium with systrap(2), with the
# jailed stack deployed and etc/jaild.policy.toml of this tree installed
# (scripts/peregrinus-rawsys-vm-check.sh does both and should pass first).
# It puts a throwaway publisher key in the guest's trust list, so it runs only
# in a guest marked disposable (/etc/atrium-disposable-guest, which
# `scripts/cloud-vm.sh up` writes), and takes the key out again when it ends.
#
# The runtime and the two apps go the way a person's would: published in a
# signed catalog (made here with throwaway keys), installed by opifexd, which
# fetches the archives (opifex-fetch --dir, the test fetcher) and links the
# runtime into each app. The consent a new shared runtime needs is given as
# the administrator (root's InstallApproved), standing in for the install
# sheet. The window program, its import libraries and the input probe are the
# ones scripts/peregrinus-vm-gate.sh carries for the arm64 gate; this script
# cuts them out of that file so that there is one copy.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin peregrinus-window 16
V="$ROOT/scripts/vssh"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
: "${WINRAWSYS:?winrawsys.exe (Vaahana tests/windows/winrawsys.c)}" "${HOSPES_TRAP_KO:?hospes_trap.ko}"
got() { "$V" "$1" 2>/dev/null | tr -d '\r'; }
has() { printf '%s\n' "$1" | grep -c -- "$2"; }
T=x86_64-unknown-freebsd
W="${PG_WORK:-$(mktemp -d)}"
G="$ROOT/scripts/peregrinus-vm-gate.sh"

[ "$(got 'test -f /etc/atrium-disposable-guest && echo yes')" = yes ] \
    || gate_abort "the guest is not marked disposable (/etc/atrium-disposable-guest): this gate changes its trust list"
# Whatever happens below, the throwaway key leaves the guest's trust list.
trap 'got "rm -f /etc/atrium/publishers/peregrinus-gate.pem; pkill -x opifexd" >/dev/null 2>&1' EXIT

set -- env   # dash passes no arguments to a sourced file
. "$ROOT/scripts/cloud-vm.sh" >/dev/null 2>&1

# The arm64 gate's sources, by their here-document markers.
cut_out() { awk -v s="$1" -v e="$2" '$0 ~ s {on=1; next} on && $0==e {exit} on {print}' "$G"; }
mkdir -p "$W/win" "$W/probe/src"
cut_out 'kernel32.def" <<' DEF > "$W/win/kernel32.def"
cut_out 'user32.def" <<' DEF > "$W/win/user32.def"
cut_out 'win-x64-gui.c" <<' C > "$W/win/win-x64-gui.c"
cut_out 'PROBE_DIR/src/main.rs" <<' RS > "$W/probe/src/main.rs"
[ -s "$W/win/win-x64-gui.c" ] && [ -s "$W/probe/src/main.rs" ] || gate_abort "could not cut the window program and probe out of peregrinus-vm-gate.sh"
cat > "$W/probe/Cargo.toml" <<TOML
[package]
name = "peregrinus-vm-probe"
version = "0.1.0"
edition = "2021"
publish = false

[workspace]

[dependencies]
fresco-client = { path = "$ROOT/fresco-client" }
fresco-protocol = { path = "$ROOT/fresco-protocol" }
libc = "0.2"
peregrinus-bridge = { path = "$ROOT/peregrinus/peregrinus-bridge" }
peregrinus-input = { path = "$ROOT/peregrinus/peregrinus-input" }
peregrinus-manifest = { path = "$ROOT/peregrinus/peregrinus-manifest" }
peregrinus-wire = { path = "$ROOT/peregrinus/peregrinus-wire" }
portcullis-ipc = { path = "$ROOT/portcullis/portcullis-ipc" }
portcullis-sig = { path = "$ROOT/portcullis/portcullis-sig" }
serde_json = "1"
TOML
LLVM="${LLVM_BIN:-/usr/lib/llvm-19/bin}"
( cd "$W/win" \
  && "$LLVM/llvm-dlltool" -m i386:x86-64 -d kernel32.def -l kernel32.lib \
  && "$LLVM/llvm-dlltool" -m i386:x86-64 -d user32.def -l user32.lib \
  && "$LLVM/clang" --target=x86_64-pc-windows-msvc -ffreestanding -fno-builtin -fno-stack-protector \
        -mno-stack-arg-probe -O2 -c win-x64-gui.c -o gui.obj \
  && "$LLVM/lld-link" /subsystem:windows /entry:mainCRTStartup /nodefaultlib gui.obj kernel32.lib user32.lib \
        /out:win-x64-gui.exe ) >"$W/win.log" 2>&1 || gate_abort "the Windows window program did not build ($W/win.log)"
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
build "$W/probe" --config "target.$T.linker=\"rust-lld\""

S="$W/stage"; rm -rf "$S"; mkdir -p "$S"
O="$ROOT/portcullis/target/$T/release"
cp "$ROOT/frescod/target/$T/release/frescod" "$ROOT/peregrinus/peregrinus-pack/target/$T/release/peregrinus-pack" \
   "$ROOT/peregrinus/peregrinus-launch/target/$T/release/launch" "$W/probe/target/$T/release/peregrinus-vm-probe" \
   "$O/opifex" "$O/opifexd" "$O/opifex-check" "$O/opifex-fetch" "$W/win/win-x64-gui.exe" "$S/" || gate_abort "a built file is missing"
cp "$PEREGRINUS_LIB_DIR/libperegrinus.so" "$S/libperegrinus.so.1" || gate_abort "no libperegrinus.so"
cp "$WINRAWSYS" "$S/winrawsys.exe"; cp "$HOSPES_TRAP_KO" "$S/hospes_trap.ko"
tar -C "$S" -czf "$W/stage.tgz" .
"$V" 'rm -rf /var/tmp/pgw && mkdir -p /var/tmp/pgw && cat > /var/tmp/pgw/s.tgz' < "$W/stage.tgz"

P=/var/tmp/pgw
"$V" "set -e; cd $P; tar xzf s.tgz; rm s.tgz; chmod 755 frescod peregrinus-pack launch peregrinus-vm-probe opifex opifexd opifex-check opifex-fetch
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
  ./peregrinus-pack app --id org.atrium.peregrinus.wingui --name 'Win GUI' --launch $P/launch \
      --target windows-x86_64 --mode gui --native-lane --entrypoint guest/app.exe \
      --guest $P/win-x64-gui.exe --out wg --archive wg.insula --sign k/platform
  ./peregrinus-pack app --id org.atrium.peregrinus.winraw --name 'Win raw call' --launch $P/launch \
      --target windows-x86_64 --mode cli --native-lane --entrypoint guest/app.exe \
      --guest $P/winrawsys.exe --out wr --archive wr.insula --sign k/platform
  mkdir -p web/gate.invalid
  for b in rt wg wr; do
      ./opifex catalog add site \$b --arch amd64 --archive \$b.insula --url https://gate.invalid/\$b.insula
      cp \$b.insula web/gate.invalid/
  done
  ./opifex catalog head site --key k/catalog
  # opifexd on its own state, root pin and socket, so a rerun starts clean.
  openssl ec -in k/platform -pubout -out /etc/atrium/publishers/peregrinus-gate.pem 2>/dev/null
  pkill -x opifexd || true; sleep 1
  for id in org.atrium.peregrinus.wingui org.atrium.peregrinus.winraw; do rm -rf /var/lib/atrium/apps/\$id; done
  mkdir -p state /var/lib/atrium/apps
  OPIFEX_SOCKET=$P/opifex.sock OPIFEX_STATE=$P/state OPIFEX_ROOT_TOML=$P/site/root.toml OPIFEX_CHECK=$P/opifex-check \
      OPIFEX_DAILY=0 PRAECO_SOCKET=none OPIFEX_SHEET_UID=none OPIFEX_FETCH='$P/opifex-fetch --dir $P/web' \
      daemon -f -o $P/opifexd.log $P/opifexd
  i=0; while [ \$i -lt 50 ] && ! test -S $P/opifex.sock; do sleep 0.2; i=\$((i+1)); done
  OPIFEX_SOCKET=$P/opifex.sock ./opifex sync $P/site
  dmesg -c >/dev/null" > "$W/install.log" 2>&1 \
    || gate_abort "setup failed in the guest: $(tail -2 "$W/install.log" | tr '\n' ' ')"
ok "frescod up (headless), module loaded, runtime and two apps published in a signed catalog, opifexd synced"

ask() { got "printf '%s\n' '$1' | nc -U -w 180 $P/opifex.sock"; }
# Without consent the install is refused: a new shared runtime is an authority the person grants.
N=$(got "OPIFEX_SOCKET=$P/opifex.sock $P/opifex get org.atrium.peregrinus.wingui 2>&1; test -e /var/lib/atrium/apps/org.atrium.peregrinus.wingui && echo INSTALLED")
check "opifexd refuses the app until the shared runtime is consented to" "1 0" "$(has "$N" 'requires consent') $(has "$N" 'INSTALLED')"
# The stand-in may approve only because it is root: the same request from another uid is refused.
sha=$(ask "{\"op\":\"describe\",\"id\":\"org.atrium.peregrinus.wingui\"}" | sed -n 's/.*"manifest_sha256":"\([0-9a-f]*\)".*/\1/p')
U=$(got "chmod 755 $P; printf '%s\n' '{\"op\":\"install_approved\",\"id\":\"org.atrium.peregrinus.wingui\",\"manifest_sha256\":\"$sha\",\"for_uid\":65534}' | su -m nobody -c 'nc -U -w 30 $P/opifex.sock'; test -e /var/lib/atrium/apps/org.atrium.peregrinus.wingui && echo INSTALLED")
check "the approval is refused from a uid that is neither root nor the sheet" "1 0 0" "$(has "$U" '"answer":"error"') $(has "$U" '"answer":"done"') $(has "$U" 'INSTALLED')"
printf '%s\n' "$U" | head -1 | cut -c1-160 | sed 's/^/    /'
for id in org.atrium.peregrinus.wingui org.atrium.peregrinus.winraw; do
    sha=$(ask "{\"op\":\"describe\",\"id\":\"$id\"}" | sed -n 's/.*"manifest_sha256":"\([0-9a-f]*\)".*/\1/p')
    ask "{\"op\":\"install_approved\",\"id\":\"$id\",\"manifest_sha256\":\"$sha\",\"for_uid\":0}" >> "$W/install.log"
    got "portcullis policy grant $id" >> "$W/install.log"
done
A=/var/lib/atrium/apps/org.atrium.peregrinus
check "both apps installed, each with the one runtime file linked in (same hash as the published library)" "2 1" \
    "$(grep -c '"answer":"done"' "$W/install.log") $(got "sha256 -q $A.wingui/usr/lib/libperegrinus.so.1 $A.winraw/usr/lib/libperegrinus.so.1 $P/libperegrinus.so.1 | sort -u | wc -l" | tr -d ' ')"
M=$(got "cat $P/wg/atrium.toml")
check "the packed manifest asks for the windows class, fresco and the shared runtime" "1 1 1" \
    "$(has "$M" '^syscalls = "windows"') $(has "$M" '^graphics = "fresco"') $(has "$M" '^id = "org.atrium.runtime.peregrinus"')"

# Launch the window program, wait for its first paint, press Shift+A through
# frescod's injector, and note the jail's filter mode while it runs.
run_gui() { "$V" "cd $P; rm -f $1; : > gui/frescod.mark; wc -l < gui/frescod.log > gui/frescod.mark
  (timeout 90 portcullis launch --no-prompt org.atrium.peregrinus.wingui > $1 2>&1 < /dev/null; echo \"rc=\$?\" >> $1) &
  i=0; while [ \$i -lt 120 ]; do grep -q PAINT_OK $1 2>/dev/null && break; grep -q '^rc=' $1 2>/dev/null && break; sleep 0.5; i=\$((i+1)); done
  if grep -q PAINT_OK $1; then
    for j in \$(jls -h jid | tail -n +2); do echo \"mode=\$(jls -j \$j -h sysfil.mode 2>/dev/null | tail -1) \$(jls -j \$j -h name | tail -1)\"; done | grep wingui >> $1.jail
    sleep 1; ./peregrinus-vm-probe inject $P/gui/inject.sock >> $1.inject 2>&1
  fi
  wait; tail -n +\$((\$(cat gui/frescod.mark)+1)) gui/frescod.log > $1.frescod" >/dev/null 2>&1; got "cat $P/$1"; }

O=$(run_gui g1)
check "the window paints (WM_PAINT, BeginPaint, FillRect, EndPaint)" 1 "$(has "$O" '^WIN_X64_GUI_PAINT_OK')"
check "the key press reaches the program as WM_KEYDOWN" 1 "$(has "$O" '^WIN_X64_GUI_KEY_OK vk=0x41')"
check "the program exits 0" 1 "$(has "$O" '^rc=0$')"
check "frescod delivered that key to a window of this run" 1 "$(got "grep -c 'inject KEY 4 1 -> window [1-9]' $P/g1.frescod" | awk '{print ($1>0)}')"
check "the jail ran with the filter enforcing (sysfil.mode 2)" 1 "$(got "grep -c '^mode=2 ' $P/g1.jail")"
check "the kernel logged no refused call" 0 "$(got "dmesg | grep -c 'sysfil:.*denied'")"

R=$("$V" "timeout 120 portcullis launch --no-prompt org.atrium.peregrinus.winraw > $P/r1 2>&1 < /dev/null; echo \"rc=\$?\" >> $P/r1; cat $P/r1" 2>/dev/null | tr -d '\r')
check "under the same launcher a raw system call from Windows code is refused" "1 1 1" \
    "$(has "$R" '^rawsys: status c0000002') $(has "$R" '^PASS rawsys') $(has "$R" '^rc=0$')"

got 'kldunload hospes_trap' >/dev/null
U=$(run_gui g2)
check "module unloaded: the launcher refuses to start the window program" "1 0 0" \
    "$(has "$U" 'has no system call trap') $(has "$U" 'PAINT_OK') $(has "$U" '^rc=0$')"
got "kldload $P/hospes_trap.ko" >/dev/null
O2=$(run_gui g3)
check "module loaded again: paints, takes the key, exits 0" "1 1 1" \
    "$(has "$O2" '^WIN_X64_GUI_PAINT_OK') $(has "$O2" '^WIN_X64_GUI_KEY_OK vk=0x41') $(has "$O2" '^rc=0$')"
check "frescod is still running" 1 "$(got 'pgrep -x frescod | wc -l' | tr -d ' ')"
got 'pkill -x frescod' >/dev/null
check "the throwaway key is out of the guest's trust list" 0 "$(got 'rm -f /etc/atrium/publishers/peregrinus-gate.pem; ls /etc/atrium/publishers | grep -c peregrinus-gate')"
gate_end
