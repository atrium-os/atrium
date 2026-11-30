#!/bin/sh
# Boot the dev VM ENTIRELY on the Tessera dev root (vm/tessera-devroot.img)
# under Vaahana (`vaahana run`, arm64 HVF). Headless serial on stdio; SSH via
# `--hostfwd 2222:22` (`scripts/vssh` works unchanged).
#
# tessera-root.img is deliberately NOT attached here: it carries its own ESP and
# would give EFI a competing \EFI\BOOT\BOOTAA64.EFI. crashtest + storage attach
# behind devroot when present.
set -eu

BSD_DIR="$(cd "$(dirname "$0")/.." && pwd)"
VAAHANA_BIN="${VAAHANA_BIN:-$HOME/src/vaahana/target/release/vaahana}"
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN="$HOME/girivs82/vaahana/target/release/vaahana"
[ -x "$VAAHANA_BIN" ] || VAAHANA_BIN="$(command -v vaahana 2>/dev/null || true)"
[ -x "$VAAHANA_BIN" ] || { echo "error: vaahana binary not found (set VAAHANA_BIN)" >&2; exit 1; }

VAAHANA_UEFI_ARM64="${VAAHANA_UEFI_ARM64:-$HOME/src/vaahana/guest/uefi/vaahana-uefi.fd}"
[ -f "$VAAHANA_UEFI_ARM64" ] || VAAHANA_UEFI_ARM64="$HOME/girivs82/vaahana/guest/uefi/vaahana-uefi.fd"
[ -f "$VAAHANA_UEFI_ARM64" ] || { echo "error: vaahana-uefi.fd not found (set VAAHANA_UEFI_ARM64)" >&2; exit 1; }

SMP="${SMP:-4}"
MEM="${MEM:-4G}"
VM_SSH_PORT="${VM_SSH_PORT:-2222}"
DEVROOT="$BSD_DIR/vm/tessera-devroot.img"

test -f "$DEVROOT" || { echo "no tessera-devroot.img — run build_devroot.sh first" >&2; exit 1; }

EXTRA_DISKS=""
[ -f "$BSD_DIR/vm/crash-test.img" ] && EXTRA_DISKS="$EXTRA_DISKS --disk $BSD_DIR/vm/crash-test.img"
[ -f "$BSD_DIR/vm/tessera-storage.img" ] && EXTRA_DISKS="$EXTRA_DISKS --disk $BSD_DIR/vm/tessera-storage.img"

taskpolicy -B -p $$ 2>/dev/null || true

# shellcheck disable=SC2086
exec "$VAAHANA_BIN" run \
    --kernel "$VAAHANA_UEFI_ARM64" \
    --smp "$SMP" \
    --mem "$MEM" \
    --disk "$DEVROOT" \
    $EXTRA_DISKS \
    --hostfwd "${VM_SSH_PORT}:22" \
    ${VAAHANA_EXTRA:-}
