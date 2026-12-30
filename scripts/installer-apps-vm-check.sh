#!/bin/sh
# installer-apps-vm-check.sh: an installed Atrium comes up to its login screen
# with a network address, lets its person choose a passcode and sign in with it
# to a desktop, locks and unlocks, shares it with a second person, and runs
# Windows apps, with nothing loaded or started by hand
# (docs/spec/conditor.md §5.6-§5.8, §6.2, docs/spec/peregrinus.md §10.20, §12). What
# a person does there is typed on an emulated USB keyboard.
#
# The image builder makes the base payload, conditord installs it on an empty
# disk, that disk boots alone, and a Windows program starts on it. The kernel
# there demands signed modules, so the system call trap also proves its
# signature.
#
#   ARCH=amd64 WINRAWSYS=.. WINGUI=.. sh scripts/installer-apps-vm-check.sh [workdir]
#
# It starts and stops its own two guests on cloud-vm.sh's disk: none may be
# running. Needs, built for x86_64-unknown-freebsd (release):
#   conditor, atrium-oobe, portcullis, dispensator, frescod, vestibulum,
#   forum-wm, forum-bar, forum-dock, forum-shelf, forum-ctl, lyra, choragus,
#   tabula, praeco, monstrator (with --example link-probe), tactus, arca/arcad, atrium-net, atrium-tessera/rs tools, peregrinus launch and libperegrinus.so; for the host: atrium-klp,
#   HOST_OPIFEX and HOST_PACK (opifex, peregrinus-pack), HOST_SEED
#   (fresco-compute's seed_kernels example); tessera_fs.ko
#   (tessera-kmod-rust.sh), hospes_trap.ko (hospes-kmod.sh), atrium_bootfb.ko (bootfb-kmod.sh), KSIG_KO (its Rust
#   part built with atrium-ksig/.cargo/config.toml's flags: an RUSTFLAGS in the
#   environment, even an empty one, replaces them and the module does not link),
#   LOADER_EFI (LOADER_TESSERA_SUPPORT=yes); FreeBSD's userland and kernel
#   (freebsd-base.sh build, KOBJ), which this packs and signs itself; in the
#   guest that runs the installer, /boot/kernel.atrium (hospes-k1-vm.sh kernel).
#   clang and lld-link, for peregrinus-desktop's test program.
#   WINRAWSYS  winrawsys.exe, Vaahana tests/windows/winrawsys.c
#   WINGUI     the window program of peregrinus-window-vm-check.sh
#
# Nothing of the installed system comes from the guest that installs it. What
# the check adds to the image, as its own payload file: a serial console and
# ssh to look inside, and a catalog with throwaway keys. The installed system
# draws on the machine's plain screen (`--framebuffer`), set up by the firmware
# as on a PC; the pictures are taken from that screen, outside the guest. Needs
# a vaahana with it, and firmware built by its scripts/build-uefi-x86.sh.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin installer-apps 72
[ "${ARCH:-}" = amd64 ] || gate_abort "ARCH=amd64 only"
: "${WINRAWSYS:?winrawsys.exe}" "${WINGUI:?the window program}"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
W="${1:-$(mktemp -d)}"
V="$ROOT/scripts/vssh"
T=x86_64-unknown-freebsd
VMDIR="${VMDIR:-$HOME/atrium-vm-amd64}"; export VMDIR
HOST_OPIFEX="${HOST_OPIFEX:-$ROOT/portcullis/target/release/opifex}"
HOST_SEED="${HOST_SEED:-$ROOT/fresco-compute/target/release/examples/seed_kernels}"
RENDERER="$ROOT/frescod/target/$T/release/fresco-renderer"
HOST_PACK="${HOST_PACK:-$ROOT/peregrinus/peregrinus-pack/target/release/peregrinus-pack}"
KLP="${KLP:-$ROOT/atrium-klp/target/release/atrium-klp}"
TRAP_KO="${HOSPES_TRAP_KO:-$ROOT/hospes/kmod/out/amd64-ATRIUM-NODEBUG/hospes_trap.ko}"
SCREEN_KO="${BOOTFB_KO:-$ROOT/atrium-kmod/bootfb/out/amd64-ATRIUM-NODEBUG/atrium_bootfb.ko}"
TESSERA_KO="${TESSERA_KO:-$ROOT/atrium-tessera/kmod/out/amd64-ATRIUM-NODEBUG/tessera_fs.ko}"
: "${KSIG_KO:?atrium_ksig.ko}" "${LOADER_EFI:?loader_lua.efi with Tessera support}"
PLIB="${PEREGRINUS_LIB_DIR:-$ROOT/peregrinus/peregrinus-runtime/target/$T/release}/libperegrinus.so"
LAUNCH="$ROOT/peregrinus/peregrinus-launch/target/$T/release/launch"
CB="$ROOT/conditor/target/$T/release"
TB="$ROOT/atrium-tessera/rs/target/$T/release"
for f in "$HOST_OPIFEX" "$HOST_PACK" "$HOST_SEED" "$RENDERER" "$KLP" "$TRAP_KO" "$SCREEN_KO" "$TESSERA_KO" "$KSIG_KO" "$LOADER_EFI" "$PLIB" "$LAUNCH" \
         "$ROOT/forum-ctl/target/$T/release/forum-ctl" "$ROOT/lyra/target/$T/release/lyra-play" \
         "$ROOT/forum-shelf/target/$T/release/praeco-demo" "$ROOT/monstrator/target/$T/release/examples/link-probe" "$CB/conditord" "$CB/atrium-install-tui" "$TB/mkfs-tessera" "$TB/tessera-fsck" "$WINRAWSYS" "$WINGUI"; do
    [ -f "$f" ] || gate_abort "missing $f"
done
"$V" true 2>/dev/null && gate_abort "a guest is already running: this check starts its own"
got() { "$V" "$1" 2>/dev/null | tr -d '\r'; }
has() { printf '%s\n' "$1" | grep -c -- "$2"; }
DISK="$VMDIR/installed-$$.raw"
vm() { sh "$ROOT/scripts/cloud-vm.sh" "$1" >> "$W/vm.log" 2>&1; }
trap 'VAAHANA_DISK=$DISK vm down; rm -f "$DISK"' EXIT
mkdir -p "$W/pay" "$W/trust/publishers" "$W/k" "$W/site-src"

# ── 1. Keys, signatures, the Windows apps in a catalog, the image ───────────
for n in one two three platform catalog boot; do
    openssl genpkey -algorithm EC -pkeyopt ec_paramgen_curve:P-256 -out "$W/k/$n" 2>/dev/null
done
openssl pkey -in "$W/k/boot" -pubout -out "$W/k/boot.pub"
mkdir -p "$W/ko"
cp "$TRAP_KO" "$W/ko/hospes_trap.ko"; cp "$SCREEN_KO" "$W/ko/atrium_bootfb.ko"
sign() { KLP="$KLP" sh "$ROOT/scripts/sign-kmods.sh" --key "$W/k/boot" "$@" >> "$W/sign.log" 2>&1 || gate_abort "signing: $(tail -1 "$W/sign.log")"; }
sign "$W/ko"
TARGET=amd64 KLP="$KLP" sh "$ROOT/scripts/freebsd-base.sh" pack --key "$W/k/boot" --out "$W/freebsd.tar" \
    --ko "$TESSERA_KO" --ko "$KSIG_KO" > "$W/base.log" 2>&1 || gate_abort "packing FreeBSD: $(tail -3 "$W/base.log" | tr '\n' ' ')"

sh "$ROOT/scripts/peregrinus-desktop/build.sh" "$W/winmenu.exe" > "$W/winmenu.log" 2>&1 || gate_abort "winmenu.exe: $(tail -1 "$W/winmenu.log")"
S="$W/site"
{ "$HOST_OPIFEX" catalog root-new "$S" --name 'Installer gate' --root "$W/k/one" --root "$W/k/two" --root "$W/k/three" \
      --catalog "$W/k/catalog" --platform "$W/k/platform" \
  && "$HOST_OPIFEX" catalog root-sign "$S" --key "$W/k/one" && "$HOST_OPIFEX" catalog root-sign "$S" --key "$W/k/two" \
  && cp "$PLIB" "$W/site-src/libperegrinus.so.1" \
  && "$HOST_PACK" runtime --lib "$W/site-src/libperegrinus.so.1" --out "$W/rt" --arch amd64 --archive "$W/rt.insula" --sign "$W/k/platform" \
  && "$HOST_PACK" app --id org.atrium.peregrinus.wingui --name 'Win GUI' --launch "$LAUNCH" \
      --target windows-x86_64 --mode gui --native-lane --entrypoint guest/app.exe --guest "$WINGUI" \
      --out "$W/wg" --archive "$W/wg.insula" --sign "$W/k/platform" \
  && "$HOST_PACK" app --id org.atrium.peregrinus.winraw --name 'Win raw call' --launch "$LAUNCH" \
      --target windows-x86_64 --mode cli --native-lane --entrypoint guest/app.exe --guest "$WINRAWSYS" \
      --out "$W/wr" --archive "$W/wr.insula" --sign "$W/k/platform" \
  && "$HOST_PACK" app --id org.atrium.peregrinus.winmenu --name 'Menu test' --launch "$LAUNCH" \
      --target windows-x86_64 --mode gui --native-lane --system-fonts --bar-menu --entrypoint guest/app.exe --guest "$W/winmenu.exe" \
      --out "$W/wm" --archive "$W/wm.insula" --sign "$W/k/platform" \
  && for b in rt wg wr wm; do
         "$HOST_OPIFEX" catalog add "$S" "$W/$b" --arch amd64 --archive "$W/$b.insula" --url "https://gate.invalid/$b.insula" || exit 1
     done \
  && "$HOST_OPIFEX" catalog head "$S" --key "$W/k/catalog"; } > "$W/catalog.log" 2>&1 \
    || gate_abort "the catalog: $(tail -1 "$W/catalog.log")"
cp "$S/root.toml" "$W/trust/root.toml"
openssl ec -in "$W/k/platform" -pubout -out "$W/trust/publishers/installer-gate.pem" 2>/dev/null

HOST_OPIFEX="$HOST_OPIFEX" HOST_SEED="$HOST_SEED" sh "$ROOT/scripts/fresco-renderer-image-bundle.sh" \
    amd64 "$RENDERER" "$W/k/platform" "$W/fr" > "$W/renderer.log" 2>&1 || gate_abort "the renderer's bundle: $(tail -1 "$W/renderer.log")"
HOSPES_TRAP_KO="$W/ko/hospes_trap.ko" BOOTFB_KO="$W/ko/atrium_bootfb.ko" sh "$ROOT/scripts/build-live-installer.sh" --arch amd64 --stage-only \
    --stage-dir "$W/live" --loader "$LOADER_EFI" --trust-dir "$W/trust" --freebsd-base "$W/freebsd.tar" \
    --bundle "$W/fr/org.atrium.fresco.renderer" > "$W/image.log" 2>&1 \
    || gate_abort "the image builder: $(tail -2 "$W/image.log" | tr '\n' ' ')"
PAY="$W/live/root/atrium/install-payload"
B="$PAY/base-os.tar"
tar -tvf "$PAY/00-freebsd.tar" > "$W/btoc" 2>/dev/null
check "the image carries FreeBSD, and none of the parts under licences we do not ship" "1 0" \
    "$(grep -c '^freebsd_base=00-freebsd.tar$' "$W/live/STAGING_SUMMARY.txt") $(grep -Ec '/(zfs|zpool|dtrace|libzfs[^/]*|libctf[^/]*|libnvpair[^/]*|opensolaris\.ko|zfs\.ko|dtrace\.ko)$' "$W/btoc")"
check "every module in it is signed, and no account has an empty password" "yes 0" \
    "$([ "$(grep -c '\.ko$' "$W/btoc")" -gt 100 ] && [ "$(grep -c '\.ko$' "$W/btoc")" = "$(grep -c '\.ko\.sig$' "$W/btoc")" ] && echo yes) $(tar -xOf "$PAY/00-freebsd.tar" ./etc/master.passwd | grep -v '^#' | awk -F: '$2 == ""' | wc -l | tr -d ' ')"
check "the image carries the whole app platform and the login screen" "1 1" \
    "$(grep -c '^app_platform=staged$' "$W/live/STAGING_SUMMARY.txt") $(grep -c '^login_screen=staged$' "$W/live/STAGING_SUMMARY.txt")"
tar -tvf "$B" > "$W/toc" 2>/dev/null
check "every file in it belongs to root" 0 "$(awk '$2 != "root/wheel"' "$W/toc" | wc -l | tr -d ' ')"
check "it holds the trap module, its signature, and no setting for unencrypted app data" "1 1 0" \
    "$(grep -c 'boot/kernel/hospes_trap.ko$' "$W/toc") $(grep -c 'boot/kernel/hospes_trap.ko.sig$' "$W/toc") $(tar -xOf "$B" ./etc/atrium/volumes.policy.toml | grep -v '^ *#' | grep -c plain_app_data)"

# ── 2. Install it on an empty disk ──────────────────────────────────────────
G="$W/guest"; rm -rf "$G"; mkdir -p "$G/pay" "$G/zz/etc/atrium" "$G/zz/etc/ssh" "$G/zz/boot" "$G/zz/root/.ssh" "$G/zz/var/gate"
cp "$PAY/00-freebsd.tar" "$PAY/base-os.tar" "$PAY/MANIFEST.sha256" "$G/pay/"
cp "$CB/conditord" "$CB/atrium-install-tui" "$TB/mkfs-tessera" "$TB/tessera-fsck" "$LOADER_EFI" "$TESSERA_KO" "$G/"
mv "$G/$(basename "$LOADER_EFI")" "$G/loader.efi"
# The gate's own additions, in a payload file of their own.
mkdir -p "$G/zz/etc/atrium/services.d"
{ cat "$ROOT/frescod/etc/services.d/40-atrium-frescod.toml"
  # A software machine takes longer than a second from a key press to the app's answer to it.
  printf '\n[[exec.env]]\nkey = "FRESCOD_TOKEN_LIFE_MS"\nvalue = "15000"\n'; } > "$G/zz/etc/atrium/services.d/40-atrium-frescod.toml"
tar -xOf "$PAY/base-os.tar" ./etc/atrium/jaild.policy.toml > "$W/image-policy.toml"
# The longer life of a press is the gate's: an installed system's policy does not allow the key.
sed 's/^    "FRESCOD_FENESTRA_SOCK",$/&\n    "FRESCOD_TOKEN_LIFE_MS",/' "$W/image-policy.toml" > "$G/zz/etc/atrium/jaild.policy.toml"
grep -q FRESCOD_TOKEN_LIFE_MS "$G/zz/etc/atrium/jaild.policy.toml" || { echo "jaild.policy.toml: no place for the gate's key"; exit 1; }
cp -R "$S" "$G/zz/var/gate/site"
mkdir -p "$G/zz/var/gate/web/gate.invalid"
cp "$W/rt.insula" "$W/wg.insula" "$W/wr.insula" "$W/wm.insula" "$G/zz/var/gate/web/gate.invalid/"
cp "$ROOT/portcullis/target/$T/release/opifex-fetch" "$ROOT/forum-ctl/target/$T/release/forum-ctl" "$G/zz/var/gate/"
chmod 755 "$G/zz/var/gate/opifex-fetch" "$G/zz/var/gate/forum-ctl"
# native ID PROGRAM CAPABILITIES [MORE]: a small app of Atrium's own kind.
native() {
    _d="$G/zz/var/gate/native/org.test.$1"; mkdir -p "$_d/bin"
    cp "$ROOT/$2" "$_d/bin/$1"; chmod 755 "$_d/bin/$1"
    printf '[app]\nid = "org.test.%s"\nname = "%s"\nversion = "1"\nentry = "bin/%s"\n\n[capabilities]\nnetwork = "none"\n%b\n%b' \
        "$1" "$1" "$1" "$3" "${4:-}" > "$_d/atrium.toml"
    openssl dgst -sha256 -sign "$W/k/platform" -out "$_d/atrium.toml.sig" "$_d/atrium.toml"
}
native tone "lyra/target/$T/release/lyra-play" 'audio = true\n'
native mute "lyra/target/$T/release/lyra-play" ''
native chat "forum-shelf/target/$T/release/praeco-demo" 'graphics = "fresco"\nnotify = true\n'
native ping "forum-shelf/target/$T/release/praeco-demo" 'notify = true\n'
native asks "monstrator/target/$T/release/examples/link-probe" 'graphics = "fresco"\nopen-uri = true\nclipboard = true\n'
echo 'mailto:ana@atlas.example' > "$G/zz/var/gate/native/org.test.asks/link-probe.url"
native mail "monstrator/target/$T/release/examples/link-probe" 'graphics = "fresco"\nclipboard = true\n' '[[links]]\nschemes = ["mailto"]\n'
cat > "$G/zz/etc/rc.conf.local" <<'RC'
sshd_enable="YES"
atrium_opifexd_env="OPIFEX_DAILY=0 PRAECO_SOCKET=none OPIFEX_SHEET_UID=none OPIFEX_FETCH='/var/gate/opifex-fetch --dir /var/gate/web'"
RC
# Added to FreeBSD's own files, which are read back from the image.
{ tar -xOf "$PAY/00-freebsd.tar" ./boot/loader.conf; printf 'boot_serial="YES"\nboot_multicons="YES"\nconsole="comconsole"\nautoboot_delay="1"\n'; } > "$G/zz/boot/loader.conf"
{ tar -xOf "$PAY/00-freebsd.tar" ./etc/ssh/sshd_config; printf 'PermitRootLogin prohibit-password\n'; } > "$G/zz/etc/ssh/sshd_config"
cp "$HOME/.ssh/fresco_bsd_ed25519.pub" "$G/zz/root/.ssh/authorized_keys"
chmod 700 "$G/zz/root" "$G/zz/root/.ssh"
chmod -R go-w "$G/zz"
tar --owner=root:0 --group=wheel:0 -cf "$G/pay/20-gate.tar" -C "$G/zz" .
(cd "$G/pay" && sha256sum 20-gate.tar >> MANIFEST.sha256)
cat > "$G/plan.json" <<'J'
{"target_disk":"vtbd1","strategy":{"mode":"guided-uefi"},"username":"atrium","full_name":"Atrium Apps Gate","hostname":"atrium-apps","timezone":"UTC","keymap":"us","enable_gpu_trial":false,"payload_source":"/mnt/ia/pay","confirmation_phrase":"ERASE vtbd1"}
J
cat > "$G/install.sh" <<'I'
set -e
cd /mnt/ia
kldload ./tessera_fs.ko 2>/dev/null || kldstat -q -n tessera_fs.ko
pw groupshow _installer >/dev/null 2>&1 || pw groupadd _installer
pw usershow _installer >/dev/null 2>&1 || pw useradd _installer -g _installer -d /nonexistent -s /usr/sbin/nologin
install -m 755 mkfs-tessera tessera-fsck /usr/local/bin/
cp loader.efi /boot/loader.efi
mkdir -p /etc/atrium /atrium/sockets/installer
touch /etc/atrium/live-media.marker; rm -f /atrium/sockets/installer/conditord.sock
pkill -x conditord || true
daemon -f -o conditord.log ./conditord --socket /atrium/sockets/installer/conditord.sock --live-marker /etc/atrium/live-media.marker
i=0; while [ $i -lt 60 ] && [ ! -S /atrium/sockets/installer/conditord.sock ]; do sleep 0.5; i=$((i+1)); done
rc=0
./atrium-install-tui --socket /atrium/sockets/installer/conditord.sock --unattended plan.json > install.log 2>&1 || rc=$?
pkill -x conditord || true
rm -f /etc/atrium/live-media.marker
tail -3 install.log
echo "INSTALL_RC=$rc"
I
tar --owner=root:0 --group=wheel:0 -czf "$W/guest.tgz" --exclude=./zz -C "$G" .
rm -f "$DISK"; truncate -s 6G "$DISK"
VAAHANA_EXTRA="--disk $DISK" vm up
[ "$(got 'test -f /etc/atrium-disposable-guest && echo yes')" = yes ] || gate_abort "the first guest did not start ($W/vm.log)"
got 'nextboot -k kernel.atrium && shutdown -r now' > /dev/null; sleep 15
i=0; while [ $i -lt 60 ] && [ -z "$(got 'sysctl -n kern.bootfile | grep kernel.atrium')" ]; do sleep 5; i=$((i+1)); done
"$V" 'umount /mnt/ia 2>/dev/null; mkdir -p /mnt/ia && mount -t tmpfs tmpfs /mnt/ia && tar -xzf - -C /mnt/ia' < "$W/guest.tgz" || gate_abort "copying to the guest"
"$V" 'sh /mnt/ia/install.sh' > "$W/install.log" 2>&1
check "the installer finishes on the empty disk" 1 "$(grep -c '^INSTALL_RC=0' "$W/install.log")"
grep -q '^INSTALL_RC=0' "$W/install.log" || { got 'cat /mnt/ia/install.log /mnt/ia/conditord.log' > "$W/install-guest.log"; gate_abort "install failed: $(tail -2 "$W/install-guest.log" | tr '\n' ' ')"; }
VAAHANA_EXTRA="--disk $DISK" vm down

# ── 3. Start from that disk alone; nothing is loaded or started by hand ─────
VAAHANA_EXTRA="--xhci --usb hid:kbd --usb hid:tablet --hda wav:$W/sound.wav --framebuffer 1280x720 --framebuffer-dump $W/screen.ppm" VAAHANA_DISK="$DISK" vm up
check "the installed system starts from its own disk" "tessera /boot/kernel/kernel 1" \
    "$(got 'echo $(mount -p | awk "\$2 == \"/\" {print \$3}") $(sysctl -n kern.bootfile) $(sysctl -n kern.kld.require_sig)')"
got 'cat /etc/rc.conf /boot/loader.conf; kldstat; service -e; dmesg | tail -50; cat /var/log/atrium/*.log' > "$W/system.log"
check "the trap module was loaded at boot, its signature accepted" 1 "$(got 'kldstat -n hospes_trap.ko | grep -c hospes_trap')"
check "the app services run" "0 0 0 0 0 0" \
    "$(got 'for s in atrium-jaild atrium-dispensatord atrium-volumes atrium-portcullisd-daemon portcullisd atrium-opifexd; do service $s status >/dev/null 2>&1; printf "%s " $?; done' | sed 's/ $//')"
check "the kernel holds the device rules of app jails and of the secret store" "yes yes" \
    "$(got 'for r in 22 32; do [ -n "$(devfs rule -s $r show)" ] && echo yes || echo no; done' | tr '\n' ' ' | sed 's/ $//')"
check "the services' accounts are there, under the numbers the services know" 0 \
    "$(got 'while read -r n u _; do case "$n" in ""|"#"*) continue ;; esac; [ "$(id -u "$n" 2>/dev/null)" = "$u" ] || echo "$n"; done < /usr/local/share/atrium/platform/accounts | wc -l' | tr -d ' ')"
check "memory limits of apps can be enforced" "1 1" \
    "$(got 'sysctl -n kern.racct.enable') $(got 'grep -c "^allow_rctl = true" /etc/atrium/jaild.policy.toml')"
check "the network rules that keep apps from the host are loaded" 1 "$(got 'pfctl -s rules 2>/dev/null | grep -c "block drop in quick on atrium inet from any to (self)"')"

# Types on the guest's USB keyboard: key names, or text:... for a word.
keys() { python3 -I - "$VMDIR/ctl.sock" "$@" <<'PY'
import socket, sys, time
def key(k):
    s = socket.socket(socket.AF_UNIX); s.settimeout(20); s.connect(sys.argv[1])
    s.sendall(f"sendkey {k}\n".encode()); a = s.recv(200); s.close()
    if not a.startswith(b"ok"): sys.exit(f"sendkey {k}: {a!r}")
    time.sleep(0.15)
for a in sys.argv[2:]:
    for c in a[5:] if a.startswith("text:") else [a]:
        key({"-": "minus"}.get(c, "shift-" + c.lower() if len(c) == 1 and c.isupper() else c))
PY
}
# shown FILE: the picture has text and fields in its middle, and a background:
# the boot logo is on black.
shown() { python3 -I - "$1" <<'PY'
import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert("L"); w, h = im.size
lo, hi = im.crop((w // 4, h // 5, 3 * w // 4, 4 * h // 5)).getextrema()
print("yes" if hi - lo > 100 and im.getpixel((w // 20, 9 * h // 10)) > 30 else "no")
PY
}
# picture FILE: what the screen shows. The machine writes it once a second.
picture() { sleep 2; python3 -I -c 'import sys; from PIL import Image; Image.open(sys.argv[1]).save(sys.argv[2], "PNG")' "$W/screen.ppm" "$1"; }
# await SECONDS CONDITION: in the guest.
await() { got "i=0; while [ \$i -lt $1 ] && ! { $2; }; do sleep 1; i=\$((i+1)); done; sleep 5"; }

# The first start: the person's passcode. A software machine needs a while.
FIRST='ps -ax -o uid= -o jid= -o command= | awk "\$1 == 50093 && \$2 > 0 && /atrium-oobe --first-boot/" | wc -l | tr -d " "'
await 90 "[ \$($FIRST) = 1 ]"
for _ in 1 2 3 4 5 6 7 8; do picture "$W/passcode.png"; [ "$(shown "$W/passcode.png")" = yes ] && break; sleep 4; done
check "the screen the firmware set up is drawn on through the signed driver, in the screen's own size" "1 1" \
    "$(got 'kldstat -n atrium_bootfb.ko | grep -c atrium_bootfb') $(got 'cat /var/log/atrium/*frescod*.log' | grep -c '^frescod-bootfb: /dev/atrium-bootfb0 .* 1280x720 ')"
check "the first start opens the passcode screen by itself, and no login screen before it" "1 0 yes" \
    "$(got "$FIRST") $(got 'pgrep -x vestibulum | wc -l' | tr -d ' ') $(shown "$W/passcode.png")"
PASS=Marble-Lantern-42
keys "text:$PASS" tab "text:$PASS" tab ret; sleep 6
# The recovery key: show it, past Copy, Save and Print to the box, Finish.
keys tab ret; sleep 4; picture "$W/recovery.png"
keys tab tab tab tab spc tab tab ret
await 60 'pgrep -qx vestibulum'
check "the passcode makes the person's store, and it is the only one: the system account has none" "yes gone *" \
    "$(got '[ -s /var/db/arca/users/atrium/header ] && echo yes; [ -e /var/db/atrium/oobe/oobe-pending.toml ] || echo gone; pw usershow atrium | cut -d: -f2' | tr '\n' ' ' | sed 's/ $//')"

got 'cat /var/log/atrium/portcullisd-bootstrap.log /var/log/portcullisd.log /var/log/atrium/platform.log /var/log/atrium/atrium-ostiarius.log; ps -axo uid,jid,command; jls; ifconfig; cat /etc/resolv.conf /var/log/atrium/atrium-net*.log; ls -lR /atrium /var/run/atrium' > "$W/login.log"
check "display, input, secrets and login each run in a jail, under their own accounts" "65010 65018 65020 50093" \
    "$(got 'for p in frescod tactusd arcad ostiarius; do ps -ax -o uid= -o jid= -o comm= | awk -v p="atrium-$p" "\$2 > 0 && \$3 == p {print \$1; exit}"; done' | tr '\n' ' ' | sed 's/ $//')"
check "Vestibulum runs in a jail, and its window is drawn by a renderer of its own" "1 1" \
    "$(got 'ps -ax -o jid= -o comm= | awk "\$1 > 0 && \$2 == \"vestibulum\"" | wc -l' | tr -d ' ') $(got 'ps -ax -o uid= -o jid= -o comm= | awk "\$1 == 65011 && \$2 > 0 && /fresco-renderer/" | wc -l' | tr -d ' ')"
picture "$W/login.png"
check "the login screen is on the picture" "yes" "$(shown "$W/login.png")"
SEAT=/atrium/sockets/ostiarius/active-session
keys esc text:atrium tab text:Wrong-Lantern-42 ret; sleep 10; picture "$W/refused.png"
check "Esc leaves the login screen there, and a wrong passcode signs nobody in" "1 1 none" \
    "$(got "pgrep -x vestibulum | wc -l; od -An -tu4 /var/db/arca/users/atrium/guesses; cat $SEAT 2>/dev/null | grep . || echo none" | tr '\n' ' ' | tr -s ' ' | sed 's/^ //; s/ $//')"
keys "text:$PASS" ret
await 60 "[ -s $SEAT ]"
got 'cat /var/log/atrium/atrium-ostiarius.log /var/log/portcullisd.log; mount -p' > "$W/signin.log"
check "the passcode chosen on the first start signs the person in, and opens their store" "atrium 1 0" \
    "$(got "cat $SEAT") $(grep -c 'arca unlocked for atrium' "$W/signin.log") $(got 'ls /var/db/arca/users/atrium/guesses 2>/dev/null | wc -l' | tr -d ' ')"
check "the network has an address, through Atrium's own service and resolver" "1 1 yes" \
    "$(got 'ifconfig vtnet0 inet | grep -c "inet "; grep -c "^nameserver 127.0.0.1" /etc/resolv.conf; pgrep -qx atrium-net && echo yes' | tr '\n' ' ' | sed 's/ $//')"
check "nothing is set to configure that port or start these by hand" 0 "$(got 'cat /etc/rc.conf /etc/rc.conf.local' | grep -Ec '^(ifconfig_|dhclient|frescod_)')"

check "a taken-over name service can't steer where root writes at the next start" "ran kept 0 refused" "$(got '
  cd /var/unbound; su -m unbound -c "touch ok; mv conf.d gone" 2>/dev/null; [ -f ok ] && echo ran; rm -f ok; [ -d conf.d ] && [ ! -d gone ] && echo kept
  mv conf.d /var/gate/conf.d; mkdir /var/gate/target; ln -s /var/gate/target conf.d
  out=$(service atrium-platform start 2>&1); ls /var/gate/target | wc -l
  echo "$out" | grep -q "left alone" && echo refused
  rm conf.d; mv /var/gate/conf.d conf.d' | tr '\n' ' ' | tr -s ' ' | sed 's/^ //; s/ $//')"

P=/var/gate
got "opifex sync $P/site" > "$W/apps.log"
ask() { got "printf '%s\n' '$1' | nc -U -w 180 /atrium/sockets/opifex/opifex.sock"; }
for id in org.atrium.peregrinus.wingui org.atrium.peregrinus.winraw org.atrium.peregrinus.winmenu; do
    sha=$(ask "{\"op\":\"describe\",\"id\":\"$id\"}" | sed -n 's/.*"manifest_sha256":"\([0-9a-f]*\)".*/\1/p')
    ask "{\"op\":\"install_approved\",\"id\":\"$id\",\"manifest_sha256\":\"$sha\",\"for_uid\":$(got 'id -u atrium')}" >> "$W/apps.log"
    got "su -l atrium -c 'portcullis policy grant $id'" >> "$W/apps.log"
done
check "the Windows apps install from the trusted catalog" 3 "$(grep -c '"answer":"done"' "$W/apps.log")"
# As the person who signed in, with what they granted.
raw() { got "su -l atrium -c 'timeout 120 portcullis launch org.atrium.peregrinus.winraw' 2>&1 </dev/null; echo rc=\$?"; }
R=$(raw); printf '%s\n' "$R" > "$W/raw.log"
check "a Windows program runs, and its raw system call is refused" "1 1" "$(has "$R" '^PASS rawsys') $(has "$R" '^rc=0$')"

got "(su -l atrium -c 'timeout 60 portcullis launch org.atrium.peregrinus.wingui' > $P/g1 2>&1 </dev/null; echo rc=\$? >> $P/g1) &
  i=0; while [ \$i -lt 100 ]; do grep -q 'PAINT_OK\|^rc=' $P/g1 2>/dev/null && break; sleep 0.5; i=\$((i+1)); done
  for j in \$(jls -h jid | tail -n +2); do echo mode=\$(jls -j \$j -h sysfil.mode | tail -1) \$(jls -j \$j -h name | tail -1); done
  cat $P/g1; pkill -f win-x64-gui" > "$W/gui.log"
check "a Windows program opens a window and paints it, in a jail with the filter on" "1 1" \
    "$(grep -c '^WIN_X64_GUI_PAINT_OK' "$W/gui.log") $(grep -c '^mode=2 .*wingui' "$W/gui.log")"
got 'mount -p; cat /var/log/portcullisd.log /var/log/atrium/atrium-volumes.log' > "$W/data.log"
check "each app has its own volume, in the person's encrypted folder" "2 1 0" \
    "$(grep -c '^/dev/md[0-9]*[[:space:]]*/home/atrium/.atrium/apps/org.atrium.peregrinus.*tessera' "$W/data.log") $(grep -c "atrium's personal has key group" "$W/data.log") $(grep -c 'PLAIN\|not encrypted\|stays a plain' "$W/data.log")"
check "a first sign-in does not write the whole free disk over" 0 "$(grep -c 'scrub: .*zeroed' "$W/data.log")"

# ── 4. The desktop ──────────────────────────────────────────────────────────
# Window manager, bar, dock and notifications: one process each, each in a jail, four accounts.
check "the window manager, the bar, the dock and the notifications each run in a jail, under accounts of their own" "4 4" \
    "$(got 'for p in forum-wm forum-bar forum-dock forum-shelf; do ps -ax -o uid= -o jid= -o comm= | awk -v p=$p "\$1 >= 50000 && \$2 > 0 && \$3 == p {print \$1, \$2}"; done' > "$W/desk.log"; cut -d' ' -f1 "$W/desk.log" | sort -u | wc -l | tr -d ' ') $(cut -d' ' -f2 "$W/desk.log" | sort -u | wc -l | tr -d ' ')"
got 'cat /var/log/portcullisd.log' > "$W/dock.log"
check "the dock is given the list of installed programs" "yes 0" \
    "$(grep -q 'catalog -> org.atrium.forum-dock' "$W/dock.log" && echo yes) $(grep -c 'catalog DENIED to org.atrium.forum-dock' "$W/dock.log")"
# A package under the dock's id: not installed, and one put there by hand is
# neither launched nor read for what the running dock may do.
D=org.atrium.forum-dock; C=/usr/local/share/atrium/apps/$D; A=/var/lib/atrium/apps/$D
got "opifex install $C 2>&1; mkdir -p $A && sed 's/^app-launch.*/app-launch = false/' $C/atrium.toml > $A/atrium.toml; portcullis launch --no-prompt $D 2>&1" > "$W/planted.log"
check "no package is installed or launched under the dock's id" "2 yes" \
    "$(grep -c "$D is part of the system" "$W/planted.log") $([ -z "$(got "ls $A/bin 2>/dev/null")" ] && echo yes)"
got "n=\$((\$(wc -l < /var/log/portcullisd.log) + 1)); i=0
  while [ \$i -lt 20 ] && ! tail -n +\$n /var/log/portcullisd.log | grep -q 'catalog.*$D'; do sleep 2; i=\$((i+1)); done
  tail -n +\$n /var/log/portcullisd.log; rm -r $A" > "$W/planted-dock.log"
check "and the running dock keeps its own rights beside one" "yes 0" \
    "$(grep -q "catalog -> $D" "$W/planted-dock.log" && echo yes) $(grep -c "catalog DENIED to $D" "$W/planted-dock.log")"
M=org.atrium.peregrinus.winmenu
FC='env FORUM_CTL_SOCKET=/atrium/sockets/forum-ctl/forum-ctl.sock /var/gate/forum-ctl'
menu_app() { got "(su -l atrium -c 'timeout 300 portcullis launch $M' > $P/$1 2>&1 </dev/null &) ; i=0
  while [ \$i -lt 60 ] && ! $FC app-menu | grep -q $M; do sleep 1; i=\$((i+1)); done; sleep 3"; }
# painted FILE: a picture of the program's window once its controls are in it.
painted() {
    for _ in 1 2 3 4 5 6 7 8; do
        picture "$1"
        python3 -I - "$1" <<'PY' && break
import sys
from PIL import Image
im = Image.open(sys.argv[1]).convert("RGB")
filled = im.getpixel((40, 240)) == im.getpixel((1200, 700))
sys.exit(0 if filled and len(im.convert("L").crop((20, 54, 300, 150)).getcolors()) > 8 else 1)
PY
        sleep 5
    done
}
menu_app m1; painted "$W/menu-light.png"
check "a Windows program's menu is in the bar" "Menu test ($M): File Help" "$(got "$FC app-menu")"
got "$FC app-menu-pick $M 0 0; sleep 3" > /dev/null
check "and what is chosen there reaches the program" 1 "$(got "cat $P/m1" | grep -c '^MENU 000101$')"
got "$FC appearance dark; sleep 12" > /dev/null; picture "$W/menu-dark.png"
got "cat $P/m1" > "$W/m1.log"
check "it is told when the desktop turns dark, and gets the dark colours" "2 yes" \
    "$(grep '^COLOR' "$W/m1.log" | sort -u | wc -l | tr -d ' ') $([ "$(grep '^COLOR' "$W/m1.log" | tail -1)" != "$(grep '^COLOR' "$W/m1.log" | head -1)" ] && echo yes)"
got "$FC app-menu-pick $M 0 2; sleep 5" > /dev/null
check "Exit in the bar's menu ends it" 1 "$(got "cat $P/m1" | grep -c '^END')"
menu_app m2; painted "$W/menu-fresh.png"
# Its window, without the bar. Between the check box and its label Fresco leaves
# a gap; the program's own drawing would have the label start there.
look() { python3 -I - "$W/menu-light.png" "$W/menu-dark.png" "$W/menu-fresh.png" <<'PY'
import sys
from PIL import Image, ImageChops
a, b, c = (Image.open(p).convert("RGB").crop((4, 42, 1276, 716)) for p in sys.argv[1:4])
differ = lambda x, y: sum(1 for p in ImageChops.difference(x, y).convert("L").getdata() if p > 24)
gap = lambda im: len(set(im.crop((34, 92, 38, 104)).getdata()))
print(differ(a, b) > 400000, differ(b, c) < 40, gap(a), gap(b))
PY
}
check "its controls are drawn by the desktop, and a live switch to dark draws them as a dark start does" "True True 1 1" "$(look)"
got "$FC app-menu-pick $M 0 2; $FC appearance light; sleep 5" > /dev/null

# A crash of the desktop's own programs, all four at once and under a program
# that is open: they come back, and the program with its window and menu stays.
# same A B: two pictures of the screen are alike, but for the clock.
same() { python3 -I - "$1" "$2" <<'PY'
import sys
from PIL import Image, ImageChops
a, b = (Image.open(p).convert("RGB") for p in sys.argv[1:3])
for i in (a, b): i.paste((0, 0, 0), (1196, 0, 1280, 38))
n = sum(1 for p in ImageChops.difference(a, b).convert("L").getdata() if p > 24)
print("yes" if n < 40 else f"no, {n} pixels differ")
PY
}
# differs A B: the second has a window over most of the screen that the first has not. (An empty
# window is nearly the wallpaper's own grey, so small differences count.)
differs() { python3 -I - "$1" "$2" <<'PY'
import sys
from PIL import Image, ImageChops
a, b = (Image.open(p).convert("RGB").crop((4, 42, 1276, 640)) for p in sys.argv[1:3])
n = sum(1 for p in ImageChops.difference(a, b).convert("L").getdata() if p > 4)
print("yes" if n > 300000 else f"no, {n} pixels differ")
PY
}
# settled FILE: a picture of the screen once it has stopped changing.
settled() {
    picture "$1"; _still=0
    for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15; do
        sleep 3; picture "$1.next"
        if [ "$(same "$1" "$1.next" 2>/dev/null)" = yes ]; then _still=$((_still+1)); else _still=0; fi
        mv "$1.next" "$1"
        [ $_still -ge 2 ] && return
    done
}
DESK="for p in forum-wm forum-bar forum-dock forum-shelf; do pgrep -x \$p; done"
settled "$W/desk-before.png"
# The text console is a program's screen too: it paints on the same memory.
got 'echo; echo "GATE: a line for the console" > /dev/console; sysctl -n kern.msgbuf | tail -5 | grep GATE' > "$W/console.log"
keys alt-f1; settled "$W/desk-console.png"
check "a console message and the console's own Alt-F1 leave the desktop's picture alone" yes "$(same "$W/desk-before.png" "$W/desk-console.png")"
check "what was typed so far reached no text login: each still waits for a name, and the screen in front has none" "8 0 1" \
    "$(got 'ps -axo command' | grep -c '^/usr/libexec/getty Pc ttyv') $(got 'ps -axo command' | grep -Ec '^login( |$)') $(got 'cat /etc/ttys' | grep -Ec '^ttyv8[[:space:]].*[[:space:]]off([[:space:]]|$)')"
check "a wrong or right passcode is in no log" 0 "$(got "cat /var/log/*log /var/log/atrium/* 2>/dev/null | grep -aEc 'Lantern'")"
menu_app m3; painted "$W/crash-before.png"; settled "$W/crash-before.png"
got "($DESK) > /var/gate/d1; jls jid name | grep winmenu > /var/gate/a1; for i in \$(cat /var/gate/d1); do kill -9 \$i; done; sleep 1"
await 60 "[ \$($DESK | grep -vxF -f /var/gate/d1 | wc -l) = 4 ] && $FC app-menu 2>/dev/null | grep -q $M"
painted "$W/crash-after.png"; settled "$W/crash-after.png"
check "a window manager, bar, dock and notifications that crash are started again, once each" "4 0" \
    "$(got "$DESK" > "$W/d2.log"; got 'cat /var/gate/d1' > "$W/d1.log"; wc -l < "$W/d2.log" | tr -d ' ') $(grep -cxF -f "$W/d1.log" "$W/d2.log")"
check "the program that was open runs on, and its menu is in the bar again" "same Menu test ($M): File Help" \
    "$(got "jls jid name | grep winmenu | cmp -s - /var/gate/a1 && [ \$(grep -c '^END' $P/m3) = 0 ] && echo same" | tr '\n' ' ')$(got "$FC app-menu")"
check "the screen looks as it did" yes "$(same "$W/crash-before.png" "$W/crash-after.png")"
got "$FC app-menu-pick $M 0 2; sleep 5" > /dev/null; settled "$W/desk-after.png"
check "and so does the desktop once the program is ended from the bar" "1 yes" "$(got "cat $P/m3" | grep -c '^END') $(same "$W/desk-before.png" "$W/desk-after.png")"

# ── 5. Sound, notifications, clipboard, links ───────────────────────────────
check "sound, links, the clipboard and notifications each run in a jail, under accounts of their own" "65016 65017 65038 65039 65019" \
    "$(got 'for p in lyrad choragusd monstratord tabulad praecod; do ps -ax -o uid= -o jid= -o comm= | awk -v p="atrium-$p" "\$2 > 0 && index(p, \$3) == 1 {print \$1; exit}"; done' | tr '\n' ' ' | sed 's/ $//')"
check "a service that is given another's socket folder can't put a socket of its own there" "0:755 65019:755 65038:755 65039:755" \
    "$(got 'cd /atrium/sockets && stat -f %u:%Lp portcullis praeco-alarm monstrator clipboard' | tr '\n' ' ' | sed 's/ $//')"
check "the sound card gets Lyra's mix as it is" "0 1" "$(got 'sysctl -n hw.snd.vchans_enable dev.pcm.0.bitperfect' | tr '\n' ' ' | sed 's/ $//')"
for a in tone mute chat ping asks mail; do
    got "opifex install $P/native/org.test.$a; su -l atrium -c 'portcullis policy grant org.test.$a'" >> "$W/native.log"
done
# app NAME: starts it as the person; its output is in $P/NAME.
app() { got "(su -l atrium -c 'timeout 600 portcullis launch org.test.$1' > $P/$1 2>&1 </dev/null &)"; }
said() { got "cat $P/$1" | grep -c -- "$2"; }
app mute; await 60 "grep -q 'lyra-play:' $P/mute"
app tone; await 60 "! pgrep -qf 'bin/tone' && grep -q 'lyra-play: stream' $P/tone"
# heard: whether what the card played is a 500 Hz tone, for two seconds at least. Judged tenth by tenth: a
# slow machine skips up to three times (25 plays on the emulated CPU), and the tone then goes on out of step.
heard() { python3 -I - "$W/sound.wav" <<'PY'
import array, math, sys
d = open(sys.argv[1], "rb").read()
R, wide = int.from_bytes(d[24:28], "little"), int.from_bytes(d[34:36], "little") // 8
a = array.array("i" if wide == 4 else "h"); a.frombytes(d[44 : 44 + (len(d) - 44) // (2 * wide) * 2 * wide]); left = a[::2]
if not left: sys.exit(print("nothing"))
n = R // 10
turn = [(math.cos(2 * math.pi * 500 * i / R), math.sin(2 * math.pi * 500 * i / R)) for i in range(n)]
def tone(p):
    c, s = (sum(x * t[k] for x, t in zip(p, turn)) for k in (0, 1))
    return 2 * (c * c + s * s) / n / sum(x * x for x in p) > 0.9
loud = [p for p in (left[i : i + n] for i in range(0, len(left) - n + 1, n)) if max(map(abs, p)) > 1 << (8 * wide - 8)]
# The first and last may hold the tone's own start and end, so they are not judged; a miss between them is a skip.
hits = [tone(p) for p in loud[1:-1]]; good = sum(hits)
skips = [i for i, h in enumerate(hits, 1) if not h]
if skips: print(f"  WARNING the sound skipped: {len(skips)} of {len(hits)} tenths are not a clean tone (number {', '.join(map(str, skips[:8]))})", file=sys.stderr)
print("tone" if good >= 20 and good >= 0.9 * len(hits) else f"other: {good} of {len(hits)} tenths")
PY
}
check "an app's sound comes out of the card, and one without the right to sound has no way there" "tone 1" "$(heard) $(said mute 'lyra-play: connect')"

# What the desktop shows for an app, and what the person's click on it does.
pointer() { python3 -I - "$VMDIR/ctl.sock" "$1" "$2" <<'PY'
import socket, sys, time
def ask(c):
    s = socket.socket(socket.AF_UNIX); s.settimeout(20); s.connect(sys.argv[1]); s.sendall((c + "\n").encode()); a = s.recv(200); s.close()
    if not a.startswith(b"ok"): sys.exit(f"{c}: {a!r}")
    time.sleep(0.6)
x, y = int(int(sys.argv[2]) * 32767 / 1280), int(int(sys.argv[3]) * 32767 / 720)
for c in (f"mouse-move abs {x} {y}", "mouse-button 1", "mouse-button 0"): ask(c)
PY
}
# toast BEFORE NOW: whether something new is in the picture's top right corner.
toast() { python3 -I - "$1" "$2" <<'PY'
import sys
from PIL import Image, ImageChops
a, b = (Image.open(p).convert("RGB").crop((860, 44, 1280, 200)) for p in sys.argv[1:3])
print("yes" if sum(1 for p in ImageChops.difference(a, b).convert("L").getdata() if p > 24) > 2000 else "no")
PY
}
settled "$W/toast-before.png"
app chat; await 90 "grep -q 'chat posted' $P/chat"; sleep 5; picture "$W/toast.png"
check "an app's notification is shown on its person's screen" yes "$(toast "$W/toast-before.png" "$W/toast.png")"
pointer "${REPLY_X:-1057}" "${REPLY_Y:-121}"; await 30 "grep -q 'chat raised its window' $P/chat"
check "a click on its Reply reaches the app, which may then bring its window forward" "1 1" "$(said chat 'chat heard "reply"') $(said chat 'chat raised its window')"
got 'pkill -f bin/chat; sleep 2' > /dev/null

app mail; await 60 "grep -q 'link-probe: up' $P/mail"; sleep 3
app asks; await 60 "grep -q 'link-probe: up' $P/asks"; sleep 5
keys ctrl-c; await 20 "grep -q 'link-probe: cop' $P/asks"
keys ret; await 30 "grep -q 'link-probe: \(opened\|not opened\)' $P/asks"
check "a link pressed in one app opens in the app that takes it" "1 1" "$(said asks '^link-probe: opened') $(said mail '^link-probe: given mailto:ana@atlas.example')"
sleep 5; keys ctrl-v; await 20 "grep -q 'link-probe: paste' $P/mail"
check "what was copied in the first pastes in the second, which came to the front for the link" "1 1" \
    "$(said asks '^link-probe: copied') $(said mail '^link-probe: pasted "mailto:ana@atlas.example"')"
got "pkill -f 'bin/(asks|mail)'; sleep 3" > /dev/null

# The lock screen, and the login service's watch over it. The window manager
# crashes under it as well: nothing of the session may come out for that.
LOCKFILE=/atrium/sockets/ostiarius/session-locked
LOCKED="\$(ps -ax -o jid= -o command= | awk '\$1 > 0 && /vestibulum --lock atrium/' | wc -l | tr -d ' ')"
got 'printf "{\"op\":\"lock\"}\n" | nc -U -w 20 /atrium/sockets/ostiarius-lock/lock.sock' > "$W/lock.log"
await 40 "[ $LOCKED = 1 ]"
check "Lock opens the lock screen, for the person whose session it is" "1 atrium" "$(got "echo $LOCKED; cat $LOCKFILE" | tr '\n' ' ' | sed 's/ $//')"
settled "$W/lock-before.png"
got 'pgrep -x vestibulum > /var/gate/v1; pgrep -x forum-wm > /var/gate/w1; pkill -9 -x vestibulum; pkill -9 -x forum-wm; sleep 1'
await 40 "[ $LOCKED = 1 ] && pgrep -qx forum-wm"
settled "$W/lock-after.png"
check "a lock screen that crashes comes back as one, and the session stays locked" "1 new atrium" \
    "$(got "echo $LOCKED; [ \$(pgrep -x vestibulum) != \$(cat /var/gate/v1) ] && echo new; cat $LOCKFILE" | tr '\n' ' ' | sed 's/ $//')"
check "and shows itself alone, with a window manager that was started again behind it" "1 new yes" \
    "$(got 'pgrep -x forum-wm | wc -l; [ $(pgrep -x forum-wm) != $(cat /var/gate/w1) ] && echo new' | tr '\n' ' ' | tr -s ' ' | sed 's/^ //')$(same "$W/lock-before.png" "$W/lock-after.png")"
keys "text:$PASS" ret
await 40 "! pgrep -qx vestibulum"
check "the passcode opens it again, and no other screen follows" "0 0 1" \
    "$(got "cat $LOCKFILE 2>/dev/null | grep -c .; pgrep -x vestibulum | wc -l; pgrep -x forum-wm | wc -l" | tr '\n' ' ' | tr -s ' ' | sed 's/^ //; s/ $//')"

# A second person, with an account made by hand. Of the desktops' parts, the
# window manager is the one that only the person in front has running. They sign in and out as
# Vestibulum does it, over its socket and with the uid it runs as, so that
# nothing here depends on how a screen for two looks.
OTHER=guest2 OPASS=Copper-Kettle-17
got "echo $OPASS | pw useradd $OTHER -m -s /usr/sbin/nologin -h 0" > /dev/null
tell() { got "printf '%s\n' '$1' | chroot -u \$(awk '\$2 == \"_login\" && \$3 == \"org.atrium.vestibulum\" {print \$1; exit}' /var/run/atrium/app-registry) / nc -U -w 120 /atrium/sockets/ostiarius/ostiarius.sock" | tee -a "$W/two.log"; }
signin() { tell "{\"op\":\"login\",\"user\":\"$1\",\"password\":\"$2\",\"frontend\":\"gui\"}"; }
# In the guest: pids P PROGRAM is P's process of that name; parts P all their
# desktop's; jails P the jails those are in.
"$V" 'cat > /var/gate/parts.sh' <<'SH'
pids() { for u in $(awk -v p="$1" '$2 == p && $4 == "session" {print $1}' /var/run/atrium/app-registry); do pgrep -u $u -x $2; done; }
parts() { for n in forum-wm forum-bar forum-dock forum-shelf; do pids $1 $n; done; }
jails() { for i in $(parts $1); do ps -o jid= -p $i; done | sort -u | while read j; do jls -j $j name; done; }
SH
G=". /var/gate/parts.sh"
got "$G; parts atrium" > "$W/one.log"
signin $OTHER $OPASS > /dev/null
await 60 "$G; [ \$(parts $OTHER | wc -l) = 4 ]"
check "a second person signs in beside the first, each with a desktop in jails of their own" "$OTHER 3 3 4 7" \
    "$(got "cat $SEAT") $(got "$G; parts atrium" | wc -l | tr -d ' ') $(got "$G; parts atrium" | grep -cxF -f "$W/one.log") $(got "$G; parts $OTHER | wc -l; { jails atrium; jails $OTHER; } | sort -u | wc -l" | tr '\n' ' ' | tr -s ' ' | sed 's/^ //; s/ $//')"
settled "$W/two-before.png"
app ping; await 90 "grep -q 'ping exits' $P/ping"; sleep 5; picture "$W/two-toast.png"
check "a notification for the one who is away is not shown to the one in front" "1 no" "$(said ping 'ping posted') $(toast "$W/two-before.png" "$W/two-toast.png")"
got "(su -l atrium -c 'timeout 900 portcullis launch $M' > $P/m4 2>&1 </dev/null &)"
await 60 "grep -q '^COLOR' $P/m4"; settled "$W/two-window.png"
check "a window that a program of theirs opens is not on that screen either, nor is its menu" "yes yes 0" \
    "$(got "cat $P/m4" | grep -q '^COLOR' && echo yes) $(same "$W/two-before.png" "$W/two-window.png") $(got "$FC app-menu" | grep -c "$M")"
got "$G; parts $OTHER" > "$W/two-other.log"
got "$G; kill -9 \$(pids atrium forum-dock)" > /dev/null
await 30 "grep -q 'forum-dock of atrium.s session ended.*when they are back' /var/log/atrium/atrium-ostiarius.log"
check "a dock that crashes for the one who is away leaves the desktop in front alone, and waits" "same 0 2" \
    "$(got "$G; parts $OTHER" | cmp -s - "$W/two-other.log" && echo same) $(got "$G; pids atrium forum-dock | wc -l; parts atrium | wc -l" | tr '\n' ' ' | tr -s ' ' | sed 's/^ //; s/ $//')"
got "$G; parts atrium" > "$W/two-one.log"
got "$G; kill -9 \$(pids $OTHER forum-dock)" > /dev/null
await 40 "$G; [ -n \"\$(pids $OTHER forum-dock)\" ]"
got "$G; parts $OTHER" > "$W/two-other2.log"
check "one that crashes for the one in front comes back, and nothing of the other's is touched" "4 3 same" \
    "$(wc -l < "$W/two-other2.log" | tr -d ' ') $(grep -cxF -f "$W/two-other.log" "$W/two-other2.log") $(got "$G; parts atrium" | cmp -s - "$W/two-one.log" && echo same)"
signin atrium "$PASS" > /dev/null
await 40 "$G; [ \$(parts atrium | wc -l) = 4 ]"
got "$G; parts atrium" > "$W/two-one2.log"
check "the first person gets their dock and window manager back with the seat, and keeps the rest" "atrium 4 2 3 3" \
    "$(got "cat $SEAT") $(wc -l < "$W/two-one2.log" | tr -d ' ') $(grep -cxF -f "$W/one.log" "$W/two-one2.log") $(got "$G; parts $OTHER" > "$W/two-other3.log"; wc -l < "$W/two-other3.log" | tr -d ' ') $(grep -cxF -f "$W/two-other2.log" "$W/two-other3.log")"
painted "$W/two-back.png"; settled "$W/two-back.png"
check "and finds the window that opened meanwhile, with its menu in the bar" "yes Menu test ($M): File Help" \
    "$(differs "$W/desk-before.png" "$W/two-back.png") $(got "$FC app-menu")"
got "mv $SEAT $SEAT.away" > /dev/null; settled "$W/seat-gone.png"
got "mv $SEAT.away $SEAT" > /dev/null; painted "$W/seat-back.png"; settled "$W/seat-back.png"
check "a seat file that is gone shows nobody's windows, and they are there again with it" "yes yes" \
    "$(differs "$W/two-back.png" "$W/seat-gone.png") $(same "$W/two-back.png" "$W/seat-back.png")"
got "$FC app-menu-pick $M 0 2; sleep 5" > /dev/null
signin $OTHER $OPASS > /dev/null; tell '{"op":"logout"}' > /dev/null
await 40 "$G; [ \$(parts $OTHER | wc -l) = 0 ] && pgrep -qx vestibulum"
signin atrium "$PASS" > /dev/null
got 'pkill -x vestibulum; sleep 3' > /dev/null
await 40 "$G; [ \$(parts atrium | wc -l) = 4 ]"
check "and one's sign-out ends their own desktop only" "atrium 0 4 3 0" \
    "$(got "cat $SEAT; $G; parts $OTHER | wc -l" | tr '\n' ' ' | tr -s ' ')$(got "$G; parts atrium" > "$W/two-one3.log"; wc -l < "$W/two-one3.log" | tr -d ' ') $(grep -cxF -f "$W/two-one2.log" "$W/two-one3.log") $(got "mount -p | grep -c 'jails/org.atrium.forum-dock-'\$(awk '\$2 == \"$OTHER\" && \$3 == \"org.atrium.forum-dock\" {print \$1; exit}' /var/run/atrium/app-registry)")"

# ── 6. Controls ─────────────────────────────────────────────────────────────
# /boot is mounted read-only, so the unsigned module is a copy elsewhere. The
# module stays while a process that uses it lives: the apps' jails go first.
got 'i=0; while [ $i -lt 20 ] && kldstat -q -n hospes_trap.ko; do
    for j in $(jls jid name | awk "/peregrinus/ {print \$1}"); do pkill -9 -j $j; done
    sleep 1; kldunload hospes_trap; i=$((i+1)); done 2>&1
  mkdir -p /var/gate/nosig; cp /boot/kernel/hospes_trap.ko /var/gate/nosig/; kldstat' > "$W/unload.log"
check "unloaded, the same module without its signature does not load" "0 1 0" \
    "$(grep -c hospes_trap.ko "$W/unload.log") $(got 'kldload /var/gate/nosig/hospes_trap.ko 2>/dev/null; echo $?') $(got 'kldstat | grep -c hospes_trap')"
R=$(raw)
check "without the module the Windows program does not start" "0 0" "$(has "$R" '^PASS rawsys') $(has "$R" '^rc=0$')"
got 'service kld restart' > /dev/null
R=$(raw)
check "the system's own start script loads the signed one again, and the program runs" "1 1" "$(has "$R" '^PASS rawsys') $(has "$R" '^rc=0$')"
# The login service again from its start: what the first start opened stays shut.
got 'grep -c "opening the first-boot screen" /var/log/atrium/atrium-ostiarius.log > /var/gate/opened; pkill -x atrium-ostiarius; sleep 3'
await 90 'pgrep -qx vestibulum && pgrep -qx atrium-ostiarius'
check "once somebody has a passcode, the login service starts again without the passcode screen" "gone 0 1 same" \
    "$(got "[ -e /var/db/atrium/oobe/oobe-pending.toml ] || echo gone; $FIRST; pgrep -x vestibulum | wc -l
      [ \$(grep -c 'opening the first-boot screen' /var/log/atrium/atrium-ostiarius.log) = \$(cat /var/gate/opened) ] && echo same" | tr '\n' ' ' | tr -s ' ' | sed 's/^ //; s/ $//')"
got 'pgrep -x vestibulum > /var/gate/v1; pkill -9 -x vestibulum; sleep 1'
await 40 'pgrep -qx vestibulum'
picture "$W/again.png"
check "a login screen that crashes is opened again" "1 new" \
    "$(got 'pgrep -x vestibulum | wc -l; [ $(pgrep -x vestibulum) != $(cat /var/gate/v1) ] && echo new' | tr '\n' ' ' | tr -s ' ' | sed 's/^ //; s/ $//')"
# Last, because it leaves the text console on the screen: the same count does see a login that is typed on.
got 'vidcontrol -s 1 < /dev/ttyv0'; keys text:name ret; sleep 3
check "with the console's own screen in front, the same keys do reach its login" "7 1" \
    "$(got 'ps -axo command' | grep -c '^/usr/libexec/getty Pc ttyv') $(got 'ps -axo command' | grep -Ec '^login( |$)')"
got 'cat /var/log/atrium/atrium-ostiarius.log /var/log/portcullisd.log' > "$W/end.log"
VAAHANA_DISK=$DISK vm down
gate_end
