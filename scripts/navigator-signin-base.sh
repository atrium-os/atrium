#!/bin/sh
# Build the sign-in gate's guest base (vpn.md "Installed Sign In gate
# fixture") from ~/atrium-vm/navigator-i0-tessera, read-only, outside /tmp:
#
#   sh scripts/navigator-signin-base.sh [DEST]     (default ~/atrium-vm/navigator-signin-base)
#
# Needs the shared VM slot (SSH port 24223) free and main's arm64 builds of
# arca/arcad (arcad, arca-probe), arca/arca-courierd, portcullis (the CLI)
# and navigator-fetch (navigator-fetchd). Boots a cloned copy of the
# navigator-i0-tessera root under Vaahana (`--net-restrict`), runs
# navigator-signin-base/provision.sh in it, shuts it down and leaves
# DEST/base.raw (and DEST/firmware-boot.raw if present) mode 0444. A run
# clones its own writable copy via `cp -c DEST/base.raw RUN/measurement.raw`.
#
# Never keep a base under /tmp: macOS's daily clean-tmps deletes files there
# that nothing read for three days (it took the previous base, 2026-11-24).
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC=$HOME/atrium-vm/navigator-i0-tessera
DEST=${1:-$HOME/atrium-vm/navigator-signin-base}
T=aarch64-unknown-freebsd/release
VAAHANA_BIN=${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN=$HOME/girivs82/vaahana/target/release/vaahana
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN=$(command -v vaahana 2>/dev/null || true)
VAAHANA_UEFI=${VAAHANA_UEFI_ARM64:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}
[ -f "$VAAHANA_UEFI" ] || VAAHANA_UEFI=$HOME/girivs82/vaahana/guest/uefi/vaahana-uefi.fd
[ -x "$VAAHANA_BIN" ] || { echo "missing vaahana binary: $VAAHANA_BIN" >&2; exit 1; }
[ -f "$VAAHANA_UEFI" ] || { echo "missing vaahana UEFI: $VAAHANA_UEFI" >&2; exit 1; }
for f in "$SRC/root.raw" \
         "$ROOT/arca/arcad/target/$T/arcad" "$ROOT/arca/arcad/target/$T/arca-probe" \
         "$ROOT/arca/arca-courierd/target/$T/arca-courierd" "$ROOT/portcullis/target/$T/portcullis" \
         "$ROOT/navigator-fetch/target/$T/navigator-fetchd"; do
    test -s "$f" || { echo "missing $f" >&2; exit 1; }
done
test ! -e "$DEST" || { echo "$DEST exists; remove it (or pick another) first" >&2; exit 1; }
if /usr/sbin/lsof -nP -iTCP:24223 -sTCP:LISTEN >/dev/null; then echo "port 24223 is in use (the shared slot)" >&2; exit 1; fi

mkdir -p "$DEST/stage/fonts"
clone_raw() {
    if [ "$(uname -s)" = Darwin ]; then cp -c "$1" "$2"; else cp --reflink=auto --sparse=always "$1" "$2"; fi
}
clone_raw "$SRC/root.raw" "$DEST/base.raw"
chmod 600 "$DEST/base.raw"
DISK_ARGS="--disk $DEST/base.raw"
if [ -s "$SRC/firmware-boot.raw" ]; then
    clone_raw "$SRC/firmware-boot.raw" "$DEST/firmware-boot.raw"
    chmod 600 "$DEST/firmware-boot.raw"
    DISK_ARGS="--disk $DEST/firmware-boot.raw --disk $DEST/base.raw"
fi

S=$DEST/stage
cp "$ROOT/arca/arcad/target/$T/arcad" "$ROOT/arca/arcad/target/$T/arca-probe" \
   "$ROOT/arca/arca-courierd/target/$T/arca-courierd" "$ROOT/portcullis/target/$T/portcullis" \
   "$ROOT/navigator-fetch/target/$T/navigator-fetchd" "$S/"
cp "$ROOT/navigator-ladybird/mail-page/atrium.toml" "$S/mail-page.toml"
cp "$ROOT"/fonts/ibm-plex/IBMPlex*.ttf "$ROOT/fonts/phosphor/Phosphor.ttf" "$S/fonts/"
cp "$ROOT/scripts/navigator-signin-base/provision.sh" "$S/"

# shellcheck disable=SC2086
"$VAAHANA_BIN" run --kernel "$VAAHANA_UEFI" --smp 4 --mem 4G \
    $DISK_ARGS \
    --net-restrict --hostfwd 24223:22 \
    </dev/null > "$DEST/provision-serial.log" 2>&1 &
qp=$!
ssh_() { ssh -i "$HOME/.ssh/fresco_bsd_ed25519" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
             -o LogLevel=ERROR -o ConnectTimeout=10 -p 24223 root@localhost "$@"; }
up=no
for i in $(seq 1 60); do
    if ssh_ true 2>/dev/null; then up=yes; break; fi
    kill -0 $qp || { echo "Vaahana exited: $(tail -20 "$DEST/provision-serial.log")" >&2; exit 1; }
    sleep 5
done
[ $up = yes ] || { kill $qp; echo "the guest never answered SSH" >&2; exit 1; }
(cd "$S" && COPYFILE_DISABLE=1 tar --no-xattrs -czf - .) \
    | ssh_ 'rm -rf /root/signin-base && mkdir /root/signin-base && cd /root/signin-base && tar --no-xattrs -xzf - 2>/dev/null; sh provision.sh /root/signin-base && rm -rf /root/signin-base' \
    | tee "$DEST/provision.log"
grep -q 'navigator-signin-base: provisioned' "$DEST/provision.log"
ssh_ 'sync; shutdown -p now' || true
for i in $(seq 1 60); do kill -0 $qp 2>/dev/null || break; sleep 2; done
if kill -0 $qp 2>/dev/null; then echo "the guest did not power off; Vaahana $qp left running" >&2; exit 1; fi
grep -q 'unmount ENTRY' "$DEST/provision-serial.log" || echo "warning: no Tessera unmount line in the serial log" >&2
rm -rf "$S"
chmod 0444 "$DEST/base.raw"
[ ! -f "$DEST/firmware-boot.raw" ] || chmod 0444 "$DEST/firmware-boot.raw"
(cd "$DEST" && shasum -a 256 base.raw > base.sha256)
echo "navigator-signin-base: $DEST (base.raw over $SRC/root.raw)"
