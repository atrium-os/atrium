#!/bin/sh
# The Sigillum S2 gate's VM with a REAL FIDO key (docs/spec/sigillum.md §16.2):
# the Mac's arm64 FreeBSD 16-CURRENT guest (~/atrium-vm, Vaahana HVF) with the
# physical key passed through on xHCI via `--usb host:VID:PID` (uses non-root
# `hidapi` fallback on macOS).
#
#   sh scripts/sigillum-fido-vm.sh               # starts vaahana in the background
#   ARCH=aarch64 SIGILLUM_REAL_KEY=1 sh scripts/vm-sigillum-check.sh
#
# KEY=vid:pid picks the key (default 1050:0406, a YubiKey 5 FIDO+CCID).
# Stop it with: scripts/vshutdown
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
VMDIR=${VMDIR:-$HOME/atrium-vm}
KEY=${KEY:-1050:0406}
case "$KEY" in *:*) ;; *) echo "bad KEY '$KEY' (want vid:pid)" >&2; exit 1 ;; esac
exec sh "$ROOT/scripts/run-vm.sh" --daemon --pci --xhci --usb "host:$KEY"
