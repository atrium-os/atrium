#!/bin/sh
# Boot the Mac's arm64 FreeBSD 16-CURRENT guest (~/atrium-vm, Vaahana HVF)
# with one or more REAL USB devices passed through via `--usb host:VID:PID`
# on Vaahana's PCIe xHCI controller (`nusb` + `hidapi` FIDO fallback).
#
#   USB="1050:0406" sh scripts/usb-host-vm.sh        # non-root FIDO key
#   USB="08bb:27c4" sh scripts/usb-host-vm.sh        # USB audio DAC (note: non-HID macOS drivers may need sudo or DriverKit release)
#   sh scripts/usb-dac-check.sh
#
# USB is a space-separated list of vid:pid (find them with
# `system_profiler SPUSBDataType`). Each device gets `--usb host:VID:PID`.
# Stop cleanly with: scripts/vshutdown
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
USB=${USB:?set USB to a list of vid:pid, e.g. USB=1050:0406}
args=""
for d in $USB; do
    case $d in *:*) ;; *) echo "bad USB entry '$d' (want vid:pid)" >&2; exit 1 ;; esac
    args="$args --usb host:$d"
done
# shellcheck disable=SC2086
exec sh "$ROOT/scripts/run-vm.sh" --daemon --pci --xhci $args
