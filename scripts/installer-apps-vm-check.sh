#!/bin/sh
# installer-apps-vm-check.sh: an installed Atrium runs Windows apps with
# nothing loaded or started by hand (docs/spec/conditor.md §5.6,
# docs/spec/peregrinus.md §10.20).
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
#   conditor, atrium-oobe, portcullis, dispensator, frescod, atrium-tessera/rs
#   tools, peregrinus launch and libperegrinus.so; for the host: atrium-klp,
#   HOST_OPIFEX and HOST_PACK (opifex, peregrinus-pack); tessera_fs.ko
#   (tessera-kmod-rust.sh), hospes_trap.ko (hospes-kmod.sh), KSIG_KO (its Rust
#   part built with atrium-ksig/.cargo/config.toml's flags: an RUSTFLAGS in the
#   environment, even an empty one, replaces them and the module does not link),
#   LOADER_EFI (LOADER_TESSERA_SUPPORT=yes); in the guest /boot/kernel.atrium
#   (hospes-k1-vm.sh kernel), whose modules' build directory is KMODS_DIR.
#   WINRAWSYS  winrawsys.exe, Vaahana tests/windows/winrawsys.c
#   WINGUI     the window program of peregrinus-window-vm-check.sh
#
# What the check adds to the image, as its own payload files: FreeBSD's base
# and the kernel (from the guest; the builder has none), ssh and a network
# address to look inside, `plain_app_data = true` (no person logs in here, so
# no key group is open), and a catalog with throwaway keys. The desktop is
# not part of the image yet: frescod, which is, is started by the check.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin installer-apps 17
[ "${ARCH:-}" = amd64 ] || gate_abort "ARCH=amd64 only"
: "${WINRAWSYS:?winrawsys.exe}" "${WINGUI:?the window program}"
export VSSH_CONNECT_TIMEOUT="${VSSH_CONNECT_TIMEOUT:-30}"
W="${1:-$(mktemp -d)}"
V="$ROOT/scripts/vssh"
T=x86_64-unknown-freebsd
VMDIR="${VMDIR:-$HOME/atrium-vm-amd64}"; export VMDIR
HOST_OPIFEX="${HOST_OPIFEX:-$ROOT/portcullis/target/release/opifex}"
HOST_PACK="${HOST_PACK:-$ROOT/peregrinus/peregrinus-pack/target/release/peregrinus-pack}"
KLP="${KLP:-$ROOT/atrium-klp/target/release/atrium-klp}"
TRAP_KO="${HOSPES_TRAP_KO:-$ROOT/hospes/kmod/out/amd64-ATRIUM-NODEBUG/hospes_trap.ko}"
TESSERA_KO="${TESSERA_KO:-$ROOT/atrium-tessera/kmod/out/amd64-ATRIUM-NODEBUG/tessera_fs.ko}"
: "${KMODS_DIR:?the module build directory of the guest kernel.atrium}"
: "${KSIG_KO:?atrium_ksig.ko}" "${LOADER_EFI:?loader_lua.efi with Tessera support}"
PLIB="${PEREGRINUS_LIB_DIR:-$ROOT/peregrinus/peregrinus-runtime/target/$T/release}/libperegrinus.so"
LAUNCH="$ROOT/peregrinus/peregrinus-launch/target/$T/release/launch"
CB="$ROOT/conditor/target/$T/release"
TB="$ROOT/atrium-tessera/rs/target/$T/release"
for f in "$HOST_OPIFEX" "$HOST_PACK" "$KLP" "$TRAP_KO" "$TESSERA_KO" "$KSIG_KO" "$LOADER_EFI" "$PLIB" "$LAUNCH" \
         "$CB/conditord" "$CB/atrium-install-tui" "$TB/mkfs-tessera" "$TB/tessera-fsck" "$WINRAWSYS" "$WINGUI"; do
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
BOOTID=$(openssl pkey -in "$W/k/boot" -pubout -outform DER | sha256sum | cut -d' ' -f1)
BOOTKEY="$BOOTID:$(openssl pkey -in "$W/k/boot" -pubout -outform DER | tail -c 65 | od -An -v -tx1 | tr -d ' \n')"
mkdir -p "$W/ko"
cp "$TRAP_KO" "$W/ko/hospes_trap.ko"
sign() { KLP="$KLP" sh "$ROOT/scripts/sign-kmods.sh" --key "$W/k/boot" "$@" >> "$W/sign.log" 2>&1 || gate_abort "signing: $(tail -1 "$W/sign.log")"; }
sign "$W/ko"
sign --out "$W/sigs" "$KMODS_DIR"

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
  && for b in rt wg wr; do
         "$HOST_OPIFEX" catalog add "$S" "$W/$b" --arch amd64 --archive "$W/$b.insula" --url "https://gate.invalid/$b.insula" || exit 1
     done \
  && "$HOST_OPIFEX" catalog head "$S" --key "$W/k/catalog"; } > "$W/catalog.log" 2>&1 \
    || gate_abort "the catalog: $(tail -1 "$W/catalog.log")"
cp "$S/root.toml" "$W/trust/root.toml"
openssl ec -in "$W/k/platform" -pubout -out "$W/trust/publishers/installer-gate.pem" 2>/dev/null

HOSPES_TRAP_KO="$W/ko/hospes_trap.ko" sh "$ROOT/scripts/build-live-installer.sh" --arch amd64 --stage-only \
    --stage-dir "$W/live" --loader "$LOADER_EFI" --trust-dir "$W/trust" > "$W/image.log" 2>&1 \
    || gate_abort "the image builder: $(tail -2 "$W/image.log" | tr '\n' ' ')"
B="$W/live/root/atrium/install-payload/base-os.tar"
check "the image carries the whole app platform" 1 "$(grep -c '^app_platform=staged$' "$W/live/STAGING_SUMMARY.txt")"
tar -tvf "$B" > "$W/toc" 2>/dev/null
check "every file in it belongs to root" 0 "$(awk '$2 != "root/wheel"' "$W/toc" | wc -l | tr -d ' ')"
check "it holds the trap module, its signature, and no setting for unencrypted app data" "1 1 0" \
    "$(grep -c 'boot/kernel/hospes_trap.ko$' "$W/toc") $(grep -c 'boot/kernel/hospes_trap.ko.sig$' "$W/toc") $(tar -xOf "$B" ./etc/atrium/volumes.policy.toml | grep -v '^ *#' | grep -c plain_app_data)"

# ── 2. Install it on an empty disk ──────────────────────────────────────────
G="$W/guest"; rm -rf "$G"; mkdir -p "$G/pay" "$G/zz/etc/atrium" "$G/zz/var/gate"
cp "$B" "$G/pay/10-base-os.tar"
cp "$CB/conditord" "$CB/atrium-install-tui" "$TB/mkfs-tessera" "$TB/tessera-fsck" "$LOADER_EFI" "$TESSERA_KO" "$KSIG_KO" "$G/"
mv "$G/$(basename "$LOADER_EFI")" "$G/loader.efi"
# The gate's own additions, in a payload file of their own.
{ printf 'plain_app_data = true\n'; cat "$ROOT/etc/volumes.policy.toml"; } > "$G/zz/etc/atrium/volumes.policy.toml"
cp -R "$S" "$G/zz/var/gate/site"
mkdir -p "$G/zz/var/gate/web/gate.invalid"
cp "$W/rt.insula" "$W/wg.insula" "$W/wr.insula" "$G/zz/var/gate/web/gate.invalid/"
cp "$ROOT/portcullis/target/$T/release/opifex-fetch" "$G/zz/var/gate/opifex-fetch"; chmod 755 "$G/zz/var/gate/opifex-fetch"
cat > "$G/zz/etc/rc.conf.local" <<'RC'
ifconfig_vtnet0="DHCP"
sshd_enable="YES"
atrium_opifexd_env="OPIFEX_DAILY=0 PRAECO_SOCKET=none OPIFEX_SHEET_UID=none OPIFEX_FETCH='/var/gate/opifex-fetch --dir /var/gate/web'"
RC
chmod -R go-w "$G/zz"
tar --owner=root:0 --group=wheel:0 -cf "$G/pay/20-gate.tar" -C "$G/zz" .
cp -R "$W/sigs" "$G/sigs"
cat > "$G/plan.json" <<'J'
{"target_disk":"vtbd1","strategy":{"mode":"guided-uefi"},"username":"atrium","full_name":"Atrium Apps Gate","hostname":"atrium-apps","timezone":"UTC","keymap":"us","enable_gpu_trial":false,"payload_source":"/mnt/ia/pay","confirmation_phrase":"ERASE vtbd1"}
J
cat > "$G/install.sh" <<'I'
set -e
cd /mnt/ia
K=/boot/kernel.atrium
R=/mnt/ia/tree
mkdir -p $R/boot/kernel $R/dev $R/mnt $R/media $R/proc $R/root/.ssh $R/tmp $R/usr/local/bin $R/var/db $R/var/empty $R/var/tmp $R/etc
chmod 1777 $R/tmp $R/var/tmp; chmod 700 $R/root $R/root/.ssh
mtree -deU -f /etc/mtree/BSD.var.dist -p $R/var >/dev/null
cp $K/kernel $K/*.ko $R/boot/kernel/
cp tessera_fs.ko atrium_ksig.ko sigs/*.sig $R/boot/kernel/
cp -a /boot/lua /boot/defaults /boot/device.hints $R/boot/
cp /root/.ssh/authorized_keys $R/root/.ssh/
tar -cf - -C / --exclude etc/atrium --exclude etc/rc.conf --exclude etc/rc.conf.local --exclude 'etc/start_if.*' \
    --exclude etc/devfs.rules --exclude etc/fstab --exclude etc/atrium-disposable-guest etc | tar -xpf - -C $R
# FreeBSD's own accounts only, not those earlier checks left in this guest:
# the installer makes Atrium's.
awk -F: '/^#/ || $3 < 1000 || $1 == "nobody"' /etc/master.passwd > $R/etc/master.passwd
awk -F: '/^#/ || $3 < 1000 || $1 ~ /^no(body|group)$/' /etc/group > $R/etc/group
pwd_mkdb -p -d $R/etc $R/etc/master.passwd
printf 'boot_serial="YES"\nconsole="comconsole"\nautoboot_delay="1"\nkern.kld.require_sig="1"\nkern.klp.boot_keys="%s"\n' "$(cat bootkey)" > $R/boot/loader.conf
printf 'PermitRootLogin prohibit-password\n' >> $R/etc/ssh/sshd_config
tar --no-fflags --no-acls --no-xattrs -cf pay/00-freebsd.tar \
    --exclude usr/lib/debug --exclude 'usr/lib/*.a' --exclude usr/lib/clang --exclude usr/share/doc --exclude usr/share/man \
    --exclude usr/share/examples --exclude usr/bin/clang --exclude usr/bin/lldb \
    -C / bin sbin lib libexec usr/bin usr/sbin usr/lib usr/libexec usr/share -C $R boot dev etc mnt media proc root tmp usr var
rm -rf $R
for f in pay/*.tar; do echo "$(sha256 -q $f)  $(basename $f)"; done > pay/MANIFEST.sha256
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
printf '%s' "$BOOTKEY" > "$G/bootkey"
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
VAAHANA_DISK="$DISK" vm up
check "the installed system starts from its own disk" "tessera /boot/kernel/kernel 1" \
    "$(got 'echo $(mount -p | awk "\$2 == \"/\" {print \$3}") $(sysctl -n kern.bootfile) $(sysctl -n kern.kld.require_sig)')"
got 'cat /etc/rc.conf /boot/loader.conf; kldstat; service -e; dmesg | tail -50; cat /var/log/atrium/*.log' > "$W/system.log"
check "the trap module was loaded at boot, its signature accepted" 1 "$(got 'kldstat -n hospes_trap.ko | grep -c hospes_trap')"
check "the app services run" "0 0 0 0 0 0" \
    "$(got 'for s in atrium-jaild atrium-dispensatord atrium-volumes atrium-portcullisd-daemon portcullisd atrium-opifexd; do service $s status >/dev/null 2>&1; printf "%s " $?; done' | sed 's/ $//')"
check "the kernel holds the device rules of app jails and of the secret store" "yes yes" \
    "$(got 'for r in 22 32; do [ -n "$(devfs rule -s $r show)" ] && echo yes || echo no; done' | tr '\n' ' ' | sed 's/ $//')"
check "the installer made the account the volume service hands its keys to" 65053 "$(got 'id -u _volumes-vk')"
check "memory limits of apps can be enforced" "1 1" \
    "$(got 'sysctl -n kern.racct.enable') $(got 'grep -c "^allow_rctl = true" /etc/atrium/jaild.policy.toml')"
check "the network rules that keep apps from the host are loaded" 1 "$(got 'pfctl -s rules 2>/dev/null | grep -c "block drop in quick on atrium inet from any to (self)"')"

P=/var/gate
got "opifex sync $P/site" > "$W/apps.log"
ask() { got "printf '%s\n' '$1' | nc -U -w 180 /atrium/sockets/opifex/opifex.sock"; }
for id in org.atrium.peregrinus.wingui org.atrium.peregrinus.winraw; do
    sha=$(ask "{\"op\":\"describe\",\"id\":\"$id\"}" | sed -n 's/.*"manifest_sha256":"\([0-9a-f]*\)".*/\1/p')
    ask "{\"op\":\"install_approved\",\"id\":\"$id\",\"manifest_sha256\":\"$sha\",\"for_uid\":0}" >> "$W/apps.log"
    got "portcullis policy grant $id" >> "$W/apps.log"
done
check "both Windows apps install from the trusted catalog" 2 "$(grep -c '"answer":"done"' "$W/apps.log")"
raw() { got "timeout 120 portcullis launch --no-prompt org.atrium.peregrinus.winraw 2>&1 </dev/null; echo rc=\$?"; }
R=$(raw); printf '%s\n' "$R" > "$W/raw.log"
check "a Windows program runs, and its raw system call is refused" "1 1" "$(has "$R" '^PASS rawsys') $(has "$R" '^rc=0$')"

"$V" "mkdir -p $P/gui /atrium/sockets/fresco /atrium/sockets/fresco-activation
  env FRESCOD_SPLIT=0 FRESCOD_RENDERER=compute FRESCOD_HEADLESS_PNG=$P/gui/screen FRESCOD_SOCK=/atrium/sockets/fresco/fresco.sock \
      FRESCOD_WM_SOCK=$P/gui/wm.sock FRESCOD_INPUT_SOCK=$P/gui/inject.sock FRESCOD_ACTIVATION_SOCK=/atrium/sockets/fresco-activation/fresco-activation.sock \
      daemon -f -o $P/gui/frescod.log /usr/local/bin/frescod </dev/null
  i=0; while [ \$i -lt 80 ] && ! test -S /atrium/sockets/fresco/fresco.sock; do sleep 0.5; i=\$((i+1)); done
  chmod 666 /atrium/sockets/fresco/fresco.sock" > /dev/null 2>&1
got "(timeout 60 portcullis launch --no-prompt org.atrium.peregrinus.wingui > $P/g1 2>&1 </dev/null; echo rc=\$? >> $P/g1) &
  i=0; while [ \$i -lt 100 ]; do grep -q 'PAINT_OK\|^rc=' $P/g1 2>/dev/null && break; sleep 0.5; i=\$((i+1)); done
  for j in \$(jls -h jid | tail -n +2); do echo mode=\$(jls -j \$j -h sysfil.mode | tail -1) \$(jls -j \$j -h name | tail -1); done
  cat $P/g1; pkill -f win-x64-gui; pkill -x frescod; tail -5 $P/gui/frescod.log" > "$W/gui.log"
check "a Windows program opens a window and paints it, in a jail with the filter on" "1 1" \
    "$(grep -c '^WIN_X64_GUI_PAINT_OK' "$W/gui.log") $(grep -c '^mode=2 .*wingui' "$W/gui.log")"

# ── 4. Controls ─────────────────────────────────────────────────────────────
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
VAAHANA_DISK=$DISK vm down
gate_end
