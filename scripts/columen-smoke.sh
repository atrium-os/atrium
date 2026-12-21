#!/bin/sh
# Boot Columen's smoke build under QEMU and read what it says on the
# serial port.
#
# Usage: sh scripts/columen-smoke.sh
#
# A smoke boot shows that the loader and the kernel's boot work on
# an emulated machine with real firmware. It is not a test of the
# kernel proper: the emulator translates instructions and lacks
# features the kernel needs, which the smoke build runs without and
# names. Timings mean nothing. Needs qemu-system-x86_64 and the OVMF
# firmware (apt: qemu-system-x86 ovmf); set OVMF_DIR if it is not in
# /usr/share/OVMF.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
gate_begin columen-smoke 16

OVMF_DIR="${OVMF_DIR:-/usr/share/OVMF}"
command -v qemu-system-x86_64 >/dev/null 2>&1 || gate_abort "qemu-system-x86_64 is not installed"
[ -f "$OVMF_DIR/OVMF_CODE_4M.fd" ] || gate_abort "no firmware at $OVMF_DIR/OVMF_CODE_4M.fd"

LOADER="$(sh "$ROOT/scripts/columen-image.sh" --smoke)" || gate_abort "the images did not build"
# What the linker made: no part of the kernel's image may be written
# (it has no writable data in H2), so none is both written and run.
KERNEL="$(dirname "$(dirname "$(dirname "$LOADER")")")/x86_64-unknown-none/release/columen-kernel"
loads="$(readelf -lW "$KERNEL" 2>/dev/null | awk '$1 == "LOAD"' || true)"
writable="$(printf '%s\n' "$loads" | grep -cE ' [R ][W][E ] ' || true)"
if [ -n "$loads" ] && [ "$writable" = 0 ]; then
    ok "the kernel's image has $(printf '%s\n' "$loads" | wc -l | tr -d ' ') segments, none writable"
else
    bad "the kernel's image has $writable writable segments (or none could be read)"
fi

RUN="$(mktemp -d "${TMPDIR:-/tmp}/columen-smoke.XXXXXX")"
trap 'rm -rf "$RUN"' EXIT INT TERM
mkdir -p "$RUN/esp/EFI/BOOT"
cp "$LOADER" "$RUN/esp/EFI/BOOT/BOOTX64.EFI"
cp "$OVMF_DIR/OVMF_VARS_4M.fd" "$RUN/vars.fd"

CORES=3
# COLUMEN_SMOKE_CPU names another processor model: with one that lacks
# more than the smoke build waives (qemu64), the loader must refuse
# and this script must fail. That is its positive control.
CPU="${COLUMEN_SMOKE_CPU:-max,-la57}"
MEMORY_MB=768
# -no-reboot: a fault with no handler resets the machine, and the
# reset ends the run instead of starting it again.
code=0
timeout 180 qemu-system-x86_64 -machine q35 -cpu "$CPU" -m "$MEMORY_MB" -smp "$CORES" \
    -nographic -no-reboot -net none \
    -drive if=pflash,format=raw,readonly=on,file="$OVMF_DIR/OVMF_CODE_4M.fd" \
    -drive if=pflash,format=raw,file="$RUN/vars.fd" \
    -drive format=raw,file=fat:rw:"$RUN/esp" \
    -device isa-debug-exit,iobase=0xf4,iosize=0x01 \
    -device virtio-rng-pci \
    > "$RUN/serial.raw" 2>&1 || code=$?
# The firmware colours its lines; the kernel does not.
tr -d '\r' < "$RUN/serial.raw" | sed 's/\x1b\[[0-9;?=]*[a-zA-Z]//g' > "$RUN/serial.log"
LOG="${COLUMEN_SMOKE_LOG:-${TMPDIR:-/tmp}/columen-smoke.log}"
cp "$RUN/serial.log" "$LOG"
grep -a '^columen' "$RUN/serial.log" || true

has() { grep -a -c -- "$1" "$RUN/serial.log" || true; }
line() { grep -a -- "$1" "$RUN/serial.log" | head -1; }

# The exit port gives (code << 1) | 1: 0x10 for a boot that reached
# its end is 33; 0x11 for one that stopped is 35; 124 is the timeout.
check "the run ended through the kernel's exit port, booted" 33 "$code"
check "the loader ran" 1 "$(has '^columen-boot: loading the kernel')"
check "the loader left the firmware" 1 "$(has '^columen-boot: leaving the firmware')"
check "the kernel was entered" 1 "$(has '^columen: kernel entered')"
check "the control registers were set and read back" 1 "$(has '^columen: processor ok, control registers set and read back')"
check "the loader's addresses were unmapped and the kernel ran on" 1 "$(has '^columen: lower half unmapped')"
check "the firmware's tables list the processors the machine has" 1 \
    "$(has "^columen: firmware: $CORES processors, ")"
check "the boot reached its end" 1 "$(has '^columen: boot ok')"
# The machine has a random number device, so the firmware has bytes
# to give and the kernel's key is made of both sources.
check "the firmware's random bytes reached the kernel" 1 "$(has "^columen: key from: .*the firmware's random bytes")"
check "the image said it is a smoke image" 1 "$(has '^columen: SMOKE IMAGE')"
check "the kernel looked at the loader's page tables" 1 "$(has '^columen: page tables checked')"
check "nothing stopped" 0 "$(has 'STOP')"
check "the smoke build said what it is" 1 "$( [ "$(has 'SMOKE BUILD, NOT A KERNEL TO RUN')" -ge 1 ] && echo 1 || echo 0)"
# Most of the machine's memory is free and all of it is accounted for.
free_mb="$(line '^columen: firmware: ' | sed -n 's/.* \([0-9][0-9]*\) MiB free$/\1/p')"
handed_mb="$(line '^columen: kernel took ' | sed -n 's/.* blocks, \([0-9][0-9]*\) MiB to the root task.*/\1/p')"
if [ -n "$free_mb" ] && [ "$free_mb" -gt $((MEMORY_MB * 8 / 10)) ] && [ "$free_mb" -le "$MEMORY_MB" ]; then
    ok "free memory is $free_mb MiB of $MEMORY_MB"
else
    bad "free memory is [$free_mb] MiB of $MEMORY_MB"
fi
if [ -n "$handed_mb" ] && [ "$handed_mb" -ge $((free_mb - 2)) ] && [ "$handed_mb" -le "$free_mb" ]; then
    ok "the root task is handed $handed_mb MiB of them"
else
    bad "the root task is handed [$handed_mb] MiB of [$free_mb]"
fi
echo "serial log: $LOG"
gate_end
