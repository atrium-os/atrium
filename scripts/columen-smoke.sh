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
gate_begin columen-smoke 75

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

CORES=3
# COLUMEN_SMOKE_CPU names another processor model: with one that lacks
# more than the smoke build waives (qemu64), the loader must refuse
# and this script must fail. That is its positive control.
CPU="${COLUMEN_SMOKE_CPU:-max,-la57}"
MEMORY_MB=768
LOG="${COLUMEN_SMOKE_LOG:-${TMPDIR:-/tmp}/columen-smoke.log}"

# Boot a loader; the serial port's lines go to $RUN/serial.log and a
# copy beside $LOG, the way the run ended to $code.
# -no-reboot: a fault with no handler resets the machine, and the
# reset ends the run instead of starting it again.
boot() {
    rm -rf "$RUN/esp"
    mkdir -p "$RUN/esp/EFI/BOOT"
    cp "$1" "$RUN/esp/EFI/BOOT/BOOTX64.EFI"
    cp "$OVMF_DIR/OVMF_VARS_4M.fd" "$RUN/vars.fd"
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
    cp "$RUN/serial.log" "$2"
    grep -a '^columen' "$RUN/serial.log" || true
}

has() { grep -a -c -- "$1" "$RUN/serial.log" || true; }
line() { grep -a -- "$1" "$RUN/serial.log" | head -1; }
# The number of the first line that has the words, or nothing.
where() { grep -a -n -- "$1" "$RUN/serial.log" | head -1 | cut -d: -f1; }

boot "$LOADER" "$LOG"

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
# The kernel's own stacks and tables (step H3 a): made for every
# core the firmware lists, and the boot core goes on on its own.
check "every core's stacks are mapped, 12 pages each, and the interrupt table" 1 \
    "$(has "^columen: stacks of $CORES cores mapped with a gap around each, $((CORES * 12 + 1)) pages; segment, task and interrupt tables loaded")"
check "the boot core went on on its own stack" 1 "$(has "^columen: on the boot core's own stack, below 0xfffffffec0004ff0")"
# More processors (step H4): the kernel finds the one it boots on in
# the firmware's list, and says how long a core waits for the lock.
check "the kernel found the processor it boots on in the firmware's list" 1 \
    "$(has "^columen: this is processor 0 of the firmware's list, number 0x0 at its interrupt controller")"
check "a core's wait for the lock is bounded, longer under a hypervisor, and by the time counter" 1 \
    "$(has "^columen: a core waits 10 s for the kernel's lock, under a hypervisor\$")"
# No emulated processor says its time counter's rate: it is measured
# against the power management timer the firmware names.
check "the time counter's rate was measured against the power management timer" 1 \
    "$(has '^columen: the time counter counts [1-9][0-9]\{7,10\} times a second, measured against the power management timer$')"
# The floating-point and vector registers (step H3 b): turned on and
# read back; a saved state the processor refuses is the one fault the
# kernel goes on from, once, and the first state loads after it.
check "the extended registers are on, saved in the standard form here" 1 \
    "$(has '^columen: extended registers on: mask 0x[0-9a-f]*[37], [0-9]* bytes saved, standard form$')"
check "a refused saved state was gone on from, once" 1 "$(has '^columen: TEST the processor refused a saved state: going on without it')"
check "the first state, a saved one and the one after a refusal all loaded" 1 "$(has '^COLUMEN-TEST refused-state ok')"
# The ways in (step H3 c): the call entry is set.
check "the call entry is set and the other two ways in are closed" 1 \
    "$(has '^columen: calls enter at 0xffffffff8[0-9a-f]*; 32-bit calls and SYSENTER are closed$')"
# The first program (step H3 d): a file of its own that the loader
# carries; the kernel builds the first cell from it by its own calls,
# has the boot core run its thread and leaves for it. The program
# makes every kind of entry, reads what the kernel answered or what
# the kernel said its fault was, and says each line itself through a
# call only a test image's kernel answers.
check "the loader carried the first program" 1 "$(has '^columen-boot: carrying the first program, sha256 [0-9a-f]\{64\}$')"
check "the kernel built the first cell from it" 1 \
    "$(has '^columen: first cell built: [0-9][0-9]* capabilities, [0-9][0-9]* words of boot information, entry 0x2[0-9a-f]\{5\}$')"
check "the kernel left for the program" 1 "$(has '^columen: leaving for the first program at 0x2[0-9a-f]\{5\}$')"
for name in call no-such-trap call-with-trap-flag user-single-step int-0x80 privileged-instruction \
    sysenter user-gs-base call-with-nested-task-flag kernel-read code-write information-write \
    call-outside-trap-page method-of-another-object empty-slot unmap-then-touch retype-map-write delete-then-touch \
    expect-outside-code last-call; do
    check "the program's entry: $name" 1 "$(has "^COLUMEN-TEST $name ok\$")"
done
check "the program stopped its own thread and the core was left with none" 1 "$(has '^columen: the first program left the core$')"
check "no line of the test image says FAILED" 0 "$(has 'FAILED')"
# A processor reports the step of the call made with the trap flag
# at the first instruction of the kernel's entry, once; this
# emulator does not report it at all. The kernel goes on either way,
# and never sees a second.
steps="$(has '^columen: TEST single step at the first instruction of the call entry: going on$')"
if [ "$steps" = 0 ] || [ "$steps" = 1 ]; then
    ok "single steps reported at the call entry: $steps"
else
    bad "single steps reported at the call entry: [$steps]"
fi
used="$(line '^columen: TEST the call stack was used' | sed -n 's/.* depth of \([0-9][0-9]*\) bytes of 16384$/\1/p')"
if [ -n "$used" ] && [ "$used" -gt 0 ] && [ "$used" -le 8192 ]; then
    ok "the call stack was used to $used bytes of 16384"
else
    bad "the call stack was used to [$used] bytes of 16384"
fi
check "the kernel reached its idle loop" 1 "$(has '^columen: idle')"

check "the firmware's tables were in memory and no window was opened" 0 "$(has "pages of the firmware's tables were read")"

# Firmware that keeps its tables where its map names no memory: the
# same kernel in a loader that calls the memory of ACPI's tables
# reserved and maps none of it. The kernel reads them through its
# window, takes the window out again and boots as before.
WINDOW="$(sh "$ROOT/scripts/columen-image.sh" --smoke-window)" || gate_abort "the images did not build"
boot "$WINDOW" "$LOG.window"
check "tables in reserved memory: the run ended through the exit port, booted" 33 "$code"
check "the loader said what it calls reserved" 1 "$(has "^columen-boot: SMOKE: the memory of ACPI's tables is called reserved")"
check "the kernel read the tables through the window" 1 \
    "$(has "^columen: [1-9][0-9]* pages of the firmware's tables were read where its map names no memory")"
check "it found the processors the machine has there" 1 "$(has "^columen: firmware: $CORES processors, ")"
check "the tables were looked at again after the window was gone, and nothing stopped" 1 \
    "$( [ "$(has 'STOP')" = 0 ] && has '^columen: stacks of ' || echo 0)"
check "the first program ran as before" 1 "$( [ "$(has '^COLUMEN-TEST .* ok$')" -ge 20 ] && has '^columen: idle' || echo 0)"

# A fault of the kernel's stops the machine and says where: an
# instruction that is none.
UNDEFINED="$(sh "$ROOT/scripts/columen-image.sh" --smoke-undefined)" || gate_abort "the images did not build"
boot "$UNDEFINED" "$LOG.undefined"
check "an instruction that is none: the run ended through the exit port, stopped" 35 "$code"
check "the kernel said which fault and where in its image" 1 \
    "$(has '^columen: STOP kernel fault: vector 6 (invalid opcode), error 0x0, at 0xffffffff8[0-9a-f]*$')"
check "the registers were written out" 3 "$(has '^columen:   \(cs 0x8 ss 0x10 \|rax \|r8 \)')"
check "nothing ran after the fault" 0 "$( [ "$(has 'TEST next, an instruction that is none')" = 1 ] && has 'TEST FAILED\|columen: idle' || echo missing)"

# A stack that runs over meets a page that is not mapped; the fault
# cannot be taken on that stack, and the double fault has its own.
OVERFLOW="$(sh "$ROOT/scripts/columen-image.sh" --smoke-overflow)" || gate_abort "the images did not build"
boot "$OVERFLOW" "$LOG.overflow"
check "a stack that runs over: the run ended through the exit port, stopped" 35 "$code"
check "the kernel said it was a double fault" 1 \
    "$(has '^columen: STOP kernel fault: vector 8 (double fault), error 0x0, at 0xffffffff8[0-9a-f]*$')"
# The address that could not be written is in the page below the
# boot core's call stack, which is the first page of the kernel's
# own region; the stack pointer was at the stack's last word or
# already below it.
check "the fault was at the unmapped page below the stack" 1 \
    "$(has '^columen:   cs 0x8 ss 0x10 rflags 0x[0-9a-f]* rsp 0xfffffffec000[01][0-9a-f][0-9a-f][0-9a-f] address 0xfffffffec0000[0-9a-f][0-9a-f][0-9a-f] ')"
check "nothing ran after the fault" 0 "$( [ "$(has 'TEST next, a stack that runs over')" = 1 ] && has 'TEST FAILED\|columen: idle' || echo missing)"

# A fault before the kernel has made its own tables is taken through
# the image's first ones: said, with the stack it was taken on (the
# loader's, no core's), and the machine stops.
EARLY="$(sh "$ROOT/scripts/columen-image.sh" --smoke-early)" || gate_abort "the images did not build"
boot "$EARLY" "$LOG.early"
check "an early fault: the run ended through the exit port, stopped" 35 "$code"
check "the kernel said which fault and where, before it had a table of its own" 1 \
    "$(has "^columen: STOP an entry on a stack that is no core's: vector 6 (invalid opcode), error 0x0, at 0xffffffff8[0-9a-f]*\$")"
check "the stack that ran then was the loader's" 1 \
    "$(has '^columen:   cs 0x8 ss 0x10 rflags 0x[0-9a-f]* rsp 0xffffffff3ff[8-f][0-9a-f]* ')"
check "nothing ran after the early fault" 0 "$( [ "$(has 'TEST next, an instruction that is none, early')" = 1 ] && has 'TEST FAILED\|processor ok' || echo missing)"

# A core that would leave the kernel with the kernel's lock held is
# not let out: this image's boot core keeps the lock on purpose.
HELD="$(sh "$ROOT/scripts/columen-image.sh" --smoke-held)" || gate_abort "the images did not build"
boot "$HELD" "$LOG.held"
check "a core that keeps the lock: the run ended through the exit port, stopped" 35 "$code"
check "the kernel said the core would leave with the lock held" 1 \
    "$(has "^columen: STOP the core would leave the kernel with the kernel's lock held\$")"
check "the first program was not left for" 0 "$( [ "$(has '^columen: first cell built')" = 1 ] && has '^columen: leaving for the first program\|^columen: idle' || echo missing)"
echo "serial log: $LOG"
gate_end
