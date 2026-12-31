#!/bin/sh
# Boot Columen's smoke build and read what it says on the serial port.
#
# Usage: sh scripts/columen-smoke.sh
#
# The machine is Vaahana (Shankar, 2026-12-23: Columen uses Vaahana,
# not QEMU): under KVM where there is KVM, and as Vaahana's software
# machine where there is none, as in a cloud session, whose run is a
# check of the script and the boot and no evidence of what a
# processor does. Vaahana is found as scripts/lib/vaahana-env.sh
# finds it (VAAHANA_BIN, VAAHANA_HOME, the sibling checkout), its
# firmware by VAAHANA_UEFI_X86 or beside it. COLUMEN_ACCEL=kvm or =soft
# chooses by hand. COLUMEN_VAAHANA_EXTRA is added to every boot's
# command line, for one run that differs from another in one thing
# of the machine (`--mem-prealloc`).
#
# There was a run under QEMU's translator before. It was taken out
# with the step that delivers a device's interrupt, when it could no
# longer be run where the script is checked: an unrun path is worse
# than none. What that costs is said in the hardware layer design
# (§5d): QEMU's AMD IOMMU was a second reading of the specification.
#
# A smoke boot shows that the loader and the kernel's boot work on
# an emulated machine with real firmware. It is not a test of the
# kernel proper, and on the software machine timings mean nothing.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
. "$ROOT/scripts/lib/columen-toolchain.sh"
columen_toolchain || gate_abort "the pinned toolchain cannot be used"

ACCEL="${COLUMEN_ACCEL:-}"
if [ -z "$ACCEL" ]; then
    if [ -r /dev/kvm ] && [ -w /dev/kvm ]; then ACCEL=kvm; else ACCEL=soft; fi
fi
# The boots that ask whether the fences order: four on the software
# machine, which can be an AMD processor of each kind, one under KVM,
# which is the processor it runs on.
if [ "$ACCEL" = soft ]; then gate_begin columen-smoke 297; else gate_begin columen-smoke 291; fi
. "$ROOT/scripts/lib/vaahana-env.sh"
VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}" || gate_abort "no vaahana binary found (VAAHANA_BIN, VAAHANA_HOME)"
[ -x "$VAAHANA_BIN" ] || gate_abort "no vaahana binary at $VAAHANA_BIN"
VAAHANA_UEFI_X86="${VAAHANA_UEFI_X86:-$(vaahana_resolve_uefi vaahana-uefi-x86.fd)}" \
    || gate_abort "no vaahana-uefi-x86.fd found (VAAHANA_UEFI_X86, VAAHANA_UEFI_DIR)"
[ -f "$VAAHANA_UEFI_X86" ] || gate_abort "no firmware at $VAAHANA_UEFI_X86"
case "$ACCEL" in
    kvm) echo "columen-smoke: Vaahana under KVM: $VAAHANA_BIN" ;;
    soft) echo "columen-smoke: Vaahana's software machine, a check and not evidence of a processor: $VAAHANA_BIN" ;;
    *) gate_abort "COLUMEN_ACCEL is kvm or soft, not $ACCEL" ;;
esac

# One run at a time: two share the images' build directory and the
# logs, and each then boots and reads what the other made (it has
# happened: a boot of the wrong image, reported as a kernel fault).
LOCK="${COLUMEN_IMAGE_DIR:-${TMPDIR:-/tmp}/columen-image}.smoke-lock"
mkdir -p "$(dirname "$LOCK")"
mkdir "$LOCK" 2>/dev/null || gate_abort "another smoke run holds $LOCK (remove it if none runs)"
trap 'rmdir "$LOCK" 2>/dev/null' EXIT INT TERM

# The images the Ubuntu box boots under KVM are other builds than the
# ones booted here, and each is held to the same bounds on its own
# (a frame that fits in one build was too large in another). The
# ordinary image, which has nothing of a test in it, is booted
# nowhere yet and is built here for the same reason.
sh "$ROOT/scripts/columen-image.sh" > /dev/null \
    && sh "$ROOT/scripts/columen-image.sh" --test > /dev/null \
    && sh "$ROOT/scripts/columen-image.sh" --test-no-iommu > /dev/null \
    || gate_abort "the ordinary image or the test images that run under KVM did not build"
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
trap 'rm -rf "$RUN"; rmdir "$LOCK" 2>/dev/null' EXIT INT TERM

CORES=3
# COLUMEN_SMOKE_CPU names another processor model: with one that lacks
# more than the smoke build waives (qemu64), the loader must refuse
# and this script must fail. That is its positive control.
# Under Vaahana the model is the host's processor less what is named
# (COLUMEN_SMOKE_CPU=-xsaves is the control there).
CPU="${COLUMEN_SMOKE_CPU:-max,-la57}"
MEMORY_MB=768
LOG="${COLUMEN_SMOKE_LOG:-${TMPDIR:-/tmp}/columen-smoke.log}"

# Boot a loader; the serial port's lines go to $RUN/serial.log and a
# copy beside $LOG, the way the run ended to $code. EXTRA is more of
# the machine, for one run.
# -no-reboot: a fault with no handler resets the machine, and the
# reset ends the run instead of starting it again.
boot() {
    rm -rf "$RUN/esp"
    mkdir -p "$RUN/esp/EFI/BOOT"
    cp "$1" "$RUN/esp/EFI/BOOT/BOOTX64.EFI"
    code=0
    # Under KVM the host's clocks are kept beside the serial log
    # (Vaahana's --clock-trace): the guest's timers are fired from
    # the host's clock and its counter is the processor's, and a
    # timer that comes early is read against the two.
    clock=""
    if [ "$ACCEL" = kvm ]; then clock="--clock-trace $2.clock"; fi
    # The loader as the one file of the boot volume; the exit port
    # as QEMU has it; a reset ends the run; Vaahana's own timeout
    # ends a run that hangs with 124, as `timeout` does.
    # shellcheck disable=SC2086
    timeout 180 "$VAAHANA_BIN" x86-sys --accel "$ACCEL" --firmware "$VAAHANA_UEFI_X86" \
        --pci --smp "$CORES" --mem "${MEMORY_MB}M" --serial stdio --esp "$1" \
        --exit-port --no-reboot --timeout 150 --cpu="$CPU" $clock ${EXTRA:-} ${COLUMEN_VAAHANA_EXTRA:-} \
        < /dev/null > "$RUN/serial.raw" 2>&1 || code=$?
    # The firmware colours its lines; the kernel does not.
    tr -d '\r' < "$RUN/serial.raw" | sed 's/\x1b\[[0-9;?=]*[a-zA-Z]//g' > "$RUN/serial.log"
    cp "$RUN/serial.log" "$2"
    grep -a '^columen' "$RUN/serial.log" || true
}

has() { grep -a -c -- "$1" "$RUN/serial.log" || true; }
line() { grep -a -- "$1" "$RUN/serial.log" | head -1; }
# Whether the first line that has the first words comes before the
# first that has the second, both being there.
before() {
    a="$(where "$1")"
    b="$(where "$2")"
    [ -n "$a" ] && [ -n "$b" ] && [ "$a" -lt "$b" ] && echo 1 || echo 0
}
# The number of the first line that has the words, or nothing.
where() { grep -a -n -- "$1" "$RUN/serial.log" | head -1 | cut -d: -f1; }
# How many lines have the words, of those after line $1 and before
# line $2; 0 if either line is not there.
between() {
    [ -n "$1" ] && [ -n "$2" ] || { echo 0; return; }
    awk -v a="$1" -v b="$2" 'NR > a && NR < b' "$RUN/serial.log" | grep -a -c -- "$3" || true
}
# 1 if the first words are on one line only and the second words
# follow on the very next line, else 0.
has_before() {
    a="$(where "$1")"; b="$(where "$2")"
    [ "$(has "$1")" = 1 ] && [ -n "$a" ] && [ -n "$b" ] && [ "$b" = "$((a + 1))" ] && echo 1 || echo 0
}

boot "$LOADER" "$LOG"

# The exit port gives (code << 1) | 1: 0x10 for a boot that reached
# its end is 33; 0x11 for one that stopped is 35; 124 is the timeout.
check "the run ended through the kernel's exit port, booted" 33 "$code"
check "the loader ran" 1 "$(has '^columen-boot: loading the kernel')"
check "the loader left the firmware" 1 "$(has '^columen-boot: leaving the firmware')"
check "the kernel was entered" 1 "$(has '^columen: kernel entered')"
# The image says which compiler built it, and it is the one the tree
# pins (review finding C-K-1: two machines once booted different
# builds of one commit).
check "the kernel was built by the pinned compiler: $COLUMEN_RUSTC" 1 \
    "$(grep -a -c -F -- "columen: built by $COLUMEN_RUSTC" "$RUN/serial.log" || true)"
check "the control registers were set and read back" 1 "$(has '^columen: processor ok, control registers set and read back')"
check "the loader's addresses were unmapped and the kernel ran on" 1 "$(has '^columen: lower half unmapped')"
check "the firmware's tables list the processors the machine has" 1 \
    "$(has "^columen: firmware: $CORES processors, ")"
# The machine's one range of configuration space is in the kernel's
# device region (no IOMMU in this machine yet).
check "configuration space was mapped for the kernel alone" 1 \
    "$(has "^columen: kernel's registers: 0 iommus, 1 config spaces, 1 pin controllers, [0-9]* pages")"
# Every pin of the machine's interrupt controllers is masked by the
# kernel itself, whatever the firmware left (review finding C-H5-25);
# without an IOMMU none is opened again.
check "every pin of the interrupt controller and both old controllers were masked and read back" 1,0 \
    "$(has '^columen: 24 pins of 1 interrupt controllers masked and read back, and both old controllers$'),$(has '^columen: TEST: pins')"
check "this machine has no IOMMU, and the smoke build says what that means" 1 \
    "$(has '^columen: NO IOMMU: a device that may start transfers writes where it likes$')"
check "without an IOMMU the loader took bus mastering all the same, once the firmware was left" 1 \
    "$(has '^columen-boot: after the firmware, bus mastering taken from [1-9][0-9]* of [1-9][0-9]* functions$')"
check "the boot reached its end" 1 "$(has '^columen: boot ok')"
# The machine has a random number device, so the firmware has bytes
# to give and the kernel's key is made of both sources.
check "the firmware's random bytes reached the kernel" 1 "$(has "^columen: key from: .*the firmware's random bytes")"
check "the image said it is a smoke image" 1 "$(has '^columen: SMOKE IMAGE')"
check "the kernel looked at the loader's page tables" 1 "$(has '^columen: page tables checked')"
check "nothing stopped" 0 "$(has 'STOP')"
# A real processor under KVM has all the kernel asks for.
check "the processor lacks nothing: the smoke build waived nothing" 0 "$(has 'SMOKE BUILD, NOT A KERNEL TO RUN')"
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
check "every core's stacks are mapped, 12 pages each, the interrupt table and the page of the stop's word" 1 \
    "$(has "^columen: stacks of $CORES cores mapped with gaps, $((CORES * 12 + 2)) pages; segment, task and interrupt tables loaded; the stop's page")"
check "the boot core went on on its own stack" 1 "$(has "^columen: on the boot core's own stack, below 0xfffffffec0004ff0")"
# More processors (step H4): the kernel finds the one it boots on in
# the firmware's list, and says how long a core waits for the lock.
check "the kernel found the processor it boots on in the firmware's list" 1 \
    "$(has "^columen: this is processor 0 of the firmware's list, number 0x0 at its interrupt controller")"
check "a core's wait for the lock is bounded, longer under a hypervisor, and by the time counter" 1 \
    "$(has "^columen: a core waits 10 s for the kernel's lock, under a hypervisor\$")"
# The interrupt controller is on in the mode whose registers are the
# processor's own, and the other processors are started through it:
# each begins on a page below 1 MiB, arrives in the kernel on its
# own stack, is set up and compared like the boot processor, and
# starts with the kernel. QEMU's translator clears a processor's
# memory type ranges when it resets it for the start, which no
# processor does: each gets the boot processor's. Vaahana leaves them,
# and nothing is written.
RANGES=''
check "the boot processor's interrupt controller is on" 1 \
    "$(has '^columen: interrupt controller on, every local vector masked$')"
# Each core's timer: set to interrupt at a count of the time counter
# (kernel spec §8.1), with no count until a wait has a deadline.
check "the core's timer is set to interrupt at a count of the time counter" 1 \
    "$(has "^columen: each core's timer interrupts at a count of the time counter; none is set yet\$")"
check "a page below 1 MiB and a table below 4 GiB were set aside for the others to begin with" 1 \
    "$(has '^columen: other processors begin on the page at 0x[0-9a-f]\{4,5\}, with the table at 0x[0-9a-f]\{5,8\}$')"
for n in 1 2; do
    check "processor $n arrived, was made like the boot processor and runs" 1 \
        "$(has "^columen: processor $n runs, number 0x$n at its interrupt controller$RANGES\$")"
done
# Each started processor set its time counter beside the boot
# processor's and found them in step (review finding C-T-14).
check "every started processor's time counter is in step with the boot processor's" 2 \
    "$(has "^columen: processor [12]'s time counter is in step with the boot processor's, as far as [0-9]* counts say after [0-9]* exchanges\$")"
check "every processor runs" 1 "$(has "^columen: $CORES of $CORES processors run; ")"
check "the boot said that the fences the time counter is read between order" 1 \
    "$(has '^columen: the time counter is read between two fences, which \(order on this processor as on all of its maker.s\|the processor says always order\)$')"
# And none was seen to fall behind another afterwards: every count the
# kernel is told is read under its lock.
check "no core's time counter was seen behind another's afterwards" 1,0 \
    "$(has "^columen: TEST no core's time counter was seen behind another's by more than [0-9]* counts\$"),$(has "time counter was [0-9]* counts behind")"
check "no processor was left out" 0 "$(has 'is left out\|did not answer\|is not started')"
# The lines of a processor that starts are whole: it writes under
# the kernel's lock while the core that started it waits.
check "the processors' lines came one after the other, before the first program" 1 \
    "$( [ "$(where '^columen: processor 1 runs')" -lt "$(where '^columen: processor 2 runs')" ] \
        && [ "$(where '^columen: processor 2 runs')" -lt "$(where '^columen: leaving for the first program')" ] && echo 1 || echo 0)"
# A call that takes a page away returns when every core has
# forgotten it: the started cores are interrupted where they wait,
# and answer for themselves.
answers="$(line '^columen: TEST [0-9]* calls waited for other cores')"
waited="$(printf '%s\n' "$answers" | sed -n 's/^columen: TEST \([0-9][0-9]*\) calls waited.*/\1/p')"
if [ -n "$waited" ] && [ "$waited" -ge 1 ]; then
    ok "$waited calls of the first program waited for the other cores"
else
    bad "calls of the first program that waited for the other cores: [$waited]"
fi
for n in 1 2; do
    times="$(printf '%s\n' "$answers" | sed -n "s/.*; core $n answered \([0-9][0-9]*\) times.*/\1/p")"
    if [ -n "$times" ] && [ "$times" = "$waited" ]; then
        ok "core $n was interrupted where it waited and answered each of them"
    else
        bad "core $n answered [$times] times of [$waited]"
    fi
done
# QEMU's translator does not say its time counter's rate: it is
# measured against the power management timer the firmware names.
# Under KVM the hypervisor says it.
# The software machine also gives the rate as a processor does,
# which the kernel takes first.
check "the time counter's rate is the one the machine says" 1 \
    "$(has '^columen: the time counter counts [1-9][0-9]\{7,10\} times a second, the \(hypervisor\|processor\) says$')"
# The floating-point and vector registers (step H3 b): turned on and
# read back; a saved state the processor refuses is the one fault the
# kernel goes on from, once, and the first state loads after it.
check "the extended registers are on, saved in the standard form here" 1 \
    "$(has '^columen: extended registers on: mask 0x[0-9a-f]*[37], [0-9]* bytes saved, standard form$')"
check "programs are told what all processors can do, on alike ones all of it" 1 \
    "$(has '^columen: all processors can do 0x[1-9a-f][0-9a-f]*, registers 0x[0-9a-f]*[37], [0-9]* bytes; the boot processor 0x0 more$')"
check "a refused saved state was gone on from, once" 1 "$(has '^columen: TEST the processor refused a saved state: going on without it')"
check "the first state, a saved one and the one after a refusal all loaded" 1 "$(has '^COLUMEN-TEST refused-state ok')"
# A register no processor has is refused, read and written, and the
# kernel goes on from both; one that is there is read by the same way.
check "a register that is not there was refused and gone on from, by a kernel that said it may write it" 1,1 \
    "$(has '^COLUMEN-TEST refused-register \(ok\|not refused \)'),$(has '^columen: TEST this kernel may write a register no processor has$')"
# The register for the counter's adjustment is not watched under a
# hypervisor, which both of this run's machines are: a look at it
# leaves the guest, and only this kernel writes it there.
check "the boot said the counter's adjustment is not watched where the kernel is hosted" 1,0 \
    "$(has '^columen: a write of the time counter is not watched for: hosted, where only this kernel writes it$'),$(has 'a look at the time counter.s adjustment took')"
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
for name in call processors-run no-such-trap call-with-trap-flag user-single-step int-0x80 int-every-number breakpoint-instruction divide-by-nought stack-at-no-address simd-exception x87-exception privileged-instruction \
    sysenter user-gs-base call-with-nested-task-flag entries-with-access-flag kernel-read code-write information-write \
    call-outside-trap-page method-of-another-object empty-slot unmap-then-touch retype-map-write delete-then-touch retype-largest-frame \
    expect-outside-code second-core-runs second-core-stopped second-core-again signal-then-wait \
    same-core-yield-wait higher-thread-takes-the-core all-registers-kept other-core-wakes-a-higher other-core-waits wait-for-other-core wait-times-out rate-page-read processors-can rate-page-not-written rate-page-kernels-own port-read-back port-range-holds port-kept port-revoked wait-deadline-passed \
    signal-before-deadline other-core-times-out budget-ends tiny-budget-runs second-budget-goes-on other-core-budget call-answered lower-server-answers long-call-answered capability-each-way buffer-taken-back message-nobody-there other-core-call-answered passive-call-answered other-core-passive-call-answered reserve-serves-a-message other-core-reserve-serves-a-message \
    foreign-calls-reach-the-entry foreign-call-in-single-steps foreign-program-ended fault-mended fault-never-answered fault-nowhere called-by-and-for-whom fault-in-the-kernels-half-made-again fault-moved-past fault-thread-ended other-core-fault-mended other-core-fault-never-answered other-core-fault-moved-past other-core-fault-thread-ended fault-capability-deleted receive-hears-bits receive-woken-by-signal receive-unbound endpoint-deleted notification-deleted \
    last-call; do
    check "the program's entry: $name" 1 "$(has "^COLUMEN-TEST $name ok\$")"
done
# With no IOMMU there is no group of devices, and the program is told
# so when it asks for the first one's.
check "the three uses of ports the kernel keeps were counted" 1 \
    "$(has '^columen: TEST 3 accesses to ports the kernel keeps were asked for, on one core at most$')"
check "with no IOMMU no device is given out" 1 "$(has '^COLUMEN-TEST device-attach none-to-give  *[0-9a-f][0-9a-f]*$')"
check "and there is no device for the program to drive" 1 "$(has '^COLUMEN-TEST device-dma none-to-drive$')"
# A thread of the program's on a second core: its time is on that
# core, which finds it in its queue of ready threads and runs it; the
# program stops it from the first core and the second idles, never
# going back to it; started again it runs again. Line by line in that
# order.
check "the kernel says how threads get a core" 1,1 \
    "$(has "^columen: a thread runs on the core its time is on, from that core's queue;\$"),$(has "^columen: nothing moves it to another core; its budget's end takes the core from it\$")"
# Time without an end is a core that can be kept for good, and the
# kernel counts it for each core: when the program has ended, its own
# thread's on the boot core and no other, whatever the tests made and
# took away in between.
check "time without an end is counted for each core, and only the program's own is left" 1 \
    "$(has '^columen: TEST time without an end is in 1 on core 0; no more$')"
# One call of the test is made to a server of a level below its
# caller's, and the kernel counts the calls that meet one (kernel spec
# 8.3): it, and no other.
check "calls that met a server below their own level are counted, the one there is" 1 \
    "$(has '^columen: TEST calls that met a server of a lower level: 1$')"
# Under a hypervisor a timer may come a little before its count, and
# the kernel sets it again; early by a part of the wait is a timer
# that runs at another rate than the kernel believes.
check "what interrupts cost a core is answered to the holder of the control of time, and a core there is none of refused" 1 \
    "$(has '^COLUMEN-TEST interrupt-time-answered ok$')"
check "no interrupt of a timer came before the count it was set for by more than a hair" 1 \
    "$(has '^columen: TEST no timer came early by more than a 1024th of its wait and a 50000th of a second$')"
# How late the kernel ended a wait or a budget at most (review finding
# C-T-6): said in every run, and a number only where a processor ran it.
check "the kernel says how late the latest end of a wait or a budget came" 1 \
    "$(has '^columen: TEST the latest end of a wait or a budget came [0-9][0-9]* counts after its count, on core [0-9][0-9]*$')"
ok "late: $(line '^columen: TEST the latest end of a wait or a budget came ' | sed 's/^columen: TEST //')"
# What the kernel did in its longest hold of the lock (review finding
# C-T-11), and the most it zeroed for any one entry: the largest frame
# is retyped, 2 MiB, and no entry zeroes more than one step of 64 KiB
# and the header and slot of what it makes (kernel spec 3.4a).
# Both are there: a step was zeroed (the largest frame is made in the
# test), and most entries zero nothing.
check "the longest hold is told apart: with a whole step zeroed, and with nothing zeroed and by which entry" 1,1 \
    "$(has '^columen: TEST the lock was held for at most [1-9][0-9]* counts by an entry that zeroed a whole step, and [1-9][0-9]* by one that zeroed nothing$'),$(has '^columen: TEST the one that zeroed nothing was \(trap 0x[0-9a-f]* with the message header\|a fault of the program.s, vector\|an interrupt, vector\) 0x[0-9a-f]*$')"
check "no entry from the program had the kernel zero more than one step" 1 \
    "$(line '^columen: TEST no entry from the program had the kernel zero more than [0-9][0-9]* bytes$' | awk '{ n = $(NF-1); print (n >= 65536 && n <= 66560) ? 1 : 0 }')"
check "the kernel says what it did in its longest hold of the lock" 1 \
    "$(has '^columen: TEST for that entry the kernel had zeroed [0-9][0-9]* bytes and looked for other cores. answers [0-9][0-9]* times$')"
ok "hold: $(line '^columen: TEST the kernel.s lock was held for at most ' | sed 's/^columen: TEST //'); $(line '^columen: TEST for that entry ' | sed 's/^columen: TEST //')"
# The program made a call, a fault and had a timer's interrupt with the
# flag set that would open its memory to a kernel that kept it (review
# finding C-R-2); the kernel stops the machine if it ever runs with it.
check "the program entered the kernel each way with its access flag set" 1 \
    "$(has '^columen: TEST the program had its flag for reaching its memory set at [1-9][0-9]* calls, [1-9][0-9]* faults and [1-9][0-9]* interrupts$')"
# How far ahead a timer is set at the least (review finding C-B-16).
check "the kernel says how far ahead a timer is set at the least" 1 \
    "$(has '^columen: a core.s timer is set for [1-9][0-9]* counts ahead at the least$')"
ok "least: $(line '^columen: a core.s timer is set for ' | sed 's/^columen: //')"
check "the kernel says how far a budget was run past its end" 1 \
    "$(has '^columen: TEST a budget was run past its end by [0-9][0-9]* counts at most$')"
# Of one run past a budget no more than the bound is owed (review
# finding C-B-14): the bound is told, and is not none.
check "the kernel says what budgets were run past and nobody owes" 1 \
    "$(has '^columen: TEST of what budgets were run past their ends, [0-9][0-9]* counts are owed by nobody, and [1-9][0-9]\{3,8\} at most of one run$')"
# The bound is no less than the longest work of the kernel's own, a
# whole step of zeroing, as this machine takes for it, or a thread
# could have the difference for nothing.
check "a whole step's hold is within what a run past a budget costs" 1 \
    "$(has '^columen: TEST a whole step is held for [1-9][0-9]* counts at least, and [0-9][0-9]* holds were longer than the [1-9][0-9]* a run past a budget costs$')"
ok "step: $(line '^columen: TEST a whole step is held for ' | sed 's/^columen: TEST //'); $(line '^columen: a step of zeroing takes ' | sed 's/^columen: //')"
ok "overrun: $(line '^columen: TEST a budget was run past its end by ' | sed 's/^columen: TEST //')"
a="$(where '^columen: TEST core 1 runs a thread from its queue$')"
b="$(where '^COLUMEN-TEST second-core-runs ok$')"
c="$(where '^columen: TEST core 1 runs no thread any more, and waits$')"
d="$(where '^COLUMEN-TEST second-core-stopped ok$')"
check "a second core ran the program's thread until the first stopped it, and then idled" 1 \
    "$( [ -n "$a" ] && [ -n "$b" ] && [ -n "$c" ] && [ -n "$d" ] && [ "$a" -lt "$b" ] && [ "$b" -lt "$c" ] && [ "$c" -lt "$d" ] && echo 1 || echo 0)"
# Twice for that test, and then for the threads that wait and signal
# there: how often those wait depends on which core is first, so the
# count has a floor and no more.
takes="$(has '^columen: TEST core 1 runs a thread from its queue$')"
leaves="$(has '^columen: TEST core 1 runs no thread any more, and waits$')"
check "it took threads from its queue and was left with none, four times or more each" 1 \
    "$( [ "$takes" -ge 4 ] && [ "$leaves" -ge 4 ] && echo 1 || echo 0)"
# The program's own thread waits for a signal from the second core:
# the boot core has nothing to run and idles, is woken when the
# signal makes the thread ready, and takes it from its queue. Both
# lines between the two results around that test.
a="$(where '^COLUMEN-TEST other-core-waits ok$')"
d="$(where '^COLUMEN-TEST wait-for-other-core ok$')"
b="$(between "$a" "$d" '^columen: TEST core 0 runs no thread any more, and waits$')"
c="$(between "$a" "$d" '^columen: TEST core 0 runs a thread from its queue$')"
check "the boot core idled while its thread waited, and ran it again when it was signalled" 1,1 "$b,$c"
check "the longest hold of the kernel's lock by one entry was said" 1 \
    "$(has "^columen: TEST the kernel's lock was held for at most [1-9][0-9]* counts of the time counter by one entry from the program\$")"
check "the program stopped its own thread and the core was left with none" 1 "$(has '^columen: the first program left the core$')"
check "no line of the test image says FAILED" 0 "$(has 'FAILED')"
check "calls and answers went by the short path" 1,1 \
    "$(has '^columen: TEST short path: a call [1-9][0-9]*$'),$(has '^columen: TEST short path: an answer [1-9][0-9]*$')"
check "what the short path takes for granted was so at every call" 1 "$(has "^columen: TEST short path: no: the kernel's own 0\$")"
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
# The same image on a machine with an IOMMU (hardware layer design
# H5-1): the loader takes bus mastering from every function, the
# kernel looks at each, switches the unit on with every device
# blocked, has its first wait answered, finds every function behind
# it, and goes on as before. A machine that has one gets it started
# whatever the build waives.
# QEMU's unit translates nothing for its own devices unless it is told
# it cannot pass them through (`pt=off`; from QEMU 10.1 the word is
# `dma-remap=on`): without it a device's transfers go to the address
# they name, as if no unit were there (quirk Q-33). `edu` is QEMU's
# device for teaching, which copies to and from memory when told.
# QEMU from 10.1 is needed for the pin interrupt: before it the I/O
# interrupt controller's interrupts went around the unit (quirk Q-36).
IOMMU="${COLUMEN_SMOKE_IOMMU:--device amd-iommu,dma-remap=on}"
# Vaahana's unit translates always; `pins` puts the I/O interrupt
# controller's pins behind it, and `trace=` writes a line for every
# interrupt request that reaches it.
# The emulator writes down every message interrupt that reaches its
# IOMMU and what became of it: that the device interrupted at all is
# read there, since the program can only see that nothing arrived.
TRACE="$LOG.iommu.trace"
rm -f "$TRACE"
# `edu` keeps 28 bits of an address unless told: the test has it
# write where message interrupts are written, which is above them.
MACHINE="--amd-iommu=pins --edu dma_mask=0xffffffff"
# In this boot there are two of them, each in a group of its own
# (Vaahana from PR 190 on): one storms and the other behaves.
MACHINE_TRACED="--amd-iommu=pins,trace=$TRACE --edu dma_mask=0xffffffff --edu dma_mask=0xffffffff"
# And a disk the firmware writes its variables to while it is left: a
# loader that takes bus mastering before that waits for ever (H5-2).
python3 "$ROOT/scripts/columen-smoke-volume.py" "$RUN/volume" || gate_abort "the volume was not made"
EXTRA="$MACHINE_TRACED --disk $RUN/volume" boot "$LOADER" "$LOG.iommu"
traced() { grep -c -e "$1" "$TRACE" 2>/dev/null || true; }
# A line is `amdvi-ir unit=N device=XXXX address=0x.. data=0x..`
# and then ` passed address=.. data=..` or ` refused code=N why=..`.
# The device's number depends on the machine's other devices: it
# is the one the test's first message came under, and every other
# message of the device must name the same.
EDU="$(sed -n 's/^amdvi-ir unit=[0-9]* device=\([0-9a-f]*\) address=0xfee00000 data=0xb1 .*/\1/p' "$TRACE" 2>/dev/null | head -1)"
PINS=00a0
sent() { traced "^amdvi-ir unit=[0-9]* device=$3 address=$1 data=$2 "; }
# From the test's first message on: how many requests, how many
# of them refused, how many passed on.
requests() {
    awk -v edu="device=$EDU" '$3 == edu && $4 == "address=0xfee00000" && $5 == "data=0xb1" { on = 1 }
         $3 == edu && $5 == "data=0x0" { on = 0 }
         on { n++; if ($6 == "refused") r++; if ($6 == "passed") p++ }
         END { print n + 0 "," r + 0 "," p + 0 }' "$TRACE" 2>/dev/null || echo missing
}
check "with an IOMMU: the run ended through the exit port, booted" 33 "$code"
check "the firmware wrote its variables to the disk, and the loader left it all the same" 1,1 \
    "$(grep -a -c -i nvvars "$RUN/volume" || true),$(has '^columen-boot: leaving the firmware$')"
check "the loader took bus mastering once the firmware was left, from the functions that had it" 1 \
    "$(has '^columen-boot: after the firmware, bus mastering taken from [1-9][0-9]* of [1-9][0-9]* functions$')"
check "it looked at what it had placed after that, and nothing was changed" 1 \
    "$(has '^columen-boot: the kernel and the first program are in memory as they were placed$')"
check "the kernel said whether the firmware claims to have guarded memory before" 1 \
    "$(has '^columen: the firmware \(says\|does not say\) that it kept devices from memory until now$')"
check "the kernel said where the unit is" 1 \
    "$(has "^columen: an iommu's registers are at 0x[0-9a-f]*, its table at 0x[0-9a-f]*$")"
check "the kernel switched the IOMMU on with every device blocked, and it answered" 1 \
    "$(has '^columen: 1 iommus on, every device blocked; [0-9]* were on and went off first; answered at look [0-9]*$')"
check "every function is behind it, none may start transfers, each is in a group" 1 \
    "$(has '^columen: [1-9][0-9]* functions behind them, none may start transfers, in [1-9][0-9]* groups$')"
# No pin could interrupt between the firmware and the unit's first
# answer: all were masked before the unit was touched, and the test's
# own pins are opened only when it is on and has answered.
check "the pins were masked before the IOMMU was switched on" 1 \
    "$(before '^columen: 24 pins of 1 interrupt controllers masked and read back, and both old controllers$' '^columen: 1 iommus on, every device blocked')"
check "the test's pins were opened after the IOMMU had answered" 1 \
    "$(before '^columen: 1 iommus on, every device blocked' '^columen: TEST: pins 16 to 23 opened to vector 86 after the iommus were on$')"
check "the kernel did not say it runs without an IOMMU, and nothing stopped" 0 "$(has 'NO IOMMU: \|STOP')"
# The first group's device is issued, put behind a domain with a top
# table, taken away and put back, and goes with the domain: each call
# is back when the unit has read the group's entry again and answered
# (hardware layer design H5-7).
check "a group of devices is put behind a domain and taken away, and the IOMMU answers each time" 1 \
    "$(has '^COLUMEN-TEST device-attach ok$')"
# A device does transfers through its driver's domain and nowhere
# else (H5-8, H5-11): the program finds the device in configuration
# space, maps its registers, puts its group behind a domain holding
# one page, and the device copies from the page and back. With the
# page out of the domain, or the group away from it, a copy writes
# nothing.
check "the kernel handed out the devices' registers and configuration space" 1 \
    "$(has '^columen: for the root task: [1-9][0-9]* ranges of device memory, 0 left out, [0-9]* registers passed over$')"
check "a device copies to and from the one page its domain holds, and not when the page or the device is taken out" 1 \
    "$(has '^COLUMEN-TEST device-dma ok$')"
check "the device was told to interrupt twice, and the program ran on" 1 \
    "$(has '^COLUMEN-TEST device-interrupt none-arrived ok$')"
check "each kind of message the device sent reached the IOMMU under the device's number" 1,1,1,1,1,1,1 \
    "$(sent 0xfee00000 0xb1 "$EDU"),$(sent 0xfee00000 0x1b1 "$EDU"),$(sent 0xfee00000 0x2b1 "$EDU"),$(sent 0xfee00000 0x4b1 "$EDU"),$(sent 0xfee00000 0x5b1 "$EDU"),$(sent 0xfee00000 0x7b1 "$EDU"),$(sent 0xfee00010 0xb5 "$EDU")"
# The unit's own interrupt, at the vector for it, tells the program
# that holds the group's Device; one nobody answers for goes quiet.
check "what the IOMMU refused the device was told to the program that listens for its group" 1 \
    "$(has '^COLUMEN-TEST device-refused told ok$')"
check "the IOMMU's interrupts for refused interrupts that nobody is told of were switched off in the storm" 1 \
    "$(has '^COLUMEN-TEST device-refused storm-ended ok$')"
check "that storm was one: the IOMMU refused the device's interrupts by the hundred" 1 \
    "$([ "$(sent 0xfee00000 0xb6 "$EDU")" -ge 100 ] && echo 1 || echo 0)"
ok "endless storm: $(sent 0xfee00000 0xb6 "$EDU") messages; $(sed -n "s/^columen: TEST the kernel's lock \(was held for at most [0-9]* counts\).*/longest hold: \1/p" "$LOG.iommu" | tail -1); $(sed -n 's/^columen: TEST \(the latest end of a wait.*\)$/\1/p' "$LOG.iommu" | tail -1)"
check "whoever holds another device of the unit's was told, and heard in the storm what its own was refused" 1 \
    "$(has '^COLUMEN-TEST device-refused heard-in-anothers-storm ok$')"
# The pin's message carries the level bit, and the device raises
# its pin again whenever its status stands with messages switched
# off, as a real one does: once at least.
check "the device's pin interrupted through the interrupt controller, under that one's number" 1 \
    "$([ "$(sent 0xfee00000 0x4056 "$PINS")" -ge 1 ] && echo 1 || echo 0)"
# A copy to where interrupts are written is a transfer of the
# device's own, and a real unit judges it under the device's
# number.
check "what the device copied to where interrupts are written was taken for two messages" 1,1 \
    "$(sent 0xfee00000 0xb3 "$EDU"),$(sent 0xfee00004 0xb4 "$EDU")"
all="$(requests)"
check "the IOMMU refused every request from the test's first on, ten at least, and passed none on" 1 \
    "$(echo "$all" | awk -F, '$1 >= 10 && $2 == $1 && $3 == 0 { print 1; exit } { print 0 }')"
ok "requests, refused, passed: $all; by reason: $(sed -n 's/.* why=\([a-z-]*\)$/\1/p' "$TRACE" 2>/dev/null | sort | uniq -c | tr -s ' \n' ' ')"
# A handler's interrupts arrive (hardware layer design H5-16): the test
# program takes a handler for the device's first entry on its own
# core, and with a second processor one for the second entry there;
# then a storm that nobody answers, and one that is answered again
# and again while the kernel measures its lock.
check "the device's interrupts reached the program that held their handler, and the storms ended" 1 \
    "$(has '^COLUMEN-TEST device-interrupt handled ok$')"
measured() { sed -n "/^COLUMEN-TEST device-interrupt measured-$1\$/,\$p" "$LOG.iommu" | grep -a "^columen: TEST measured: [0-9]* $2" | head -1; }
check "the kernel said what it measured with the device quiet and in the storm" 1,1,1,1 \
    "$(measured quiet 'interrupts of devices' | grep -c .),$(measured quiet 'entries from programs' | grep -c .),$(measured storm 'interrupts of devices' | grep -c .),$(measured storm 'entries from programs' | grep -c .)"
check "with the device quiet no interrupt of a device was counted, and in the storm some were" 1 \
    "$( [ "$(measured quiet 'interrupts of devices' | sed 's/^columen: TEST measured: \([0-9]*\) .*/\1/')" = 0 ] && [ "$(measured storm 'interrupts of devices' | sed 's/^columen: TEST measured: \([0-9]*\) .*/\1/')" -ge 1 ] && echo 1 || echo 0)"
# What the kernel counts as spent on interrupts: the handler's own
# count grows in the storm, and the core's is never under its
# handlers' (the timer's and other cores' interrupts are in it too).
spent() { sed -n "/^COLUMEN-TEST device-interrupt measured-$1\$/,\$p" "$LOG.iommu" | sed -n 's/^columen: TEST measured: on core [0-9]* the kernel has spent \([0-9]*\) counts on interrupts, \([0-9]*\) of them on those of its \([0-9]*\) handlers$/\1 \2 \3/p' | head -1; }
check "interrupt time is counted for the core and for the handler, whose count grows in a storm" 1 \
    "$(q="$(spent quiet)"; t="$(spent storm)"; set -- $q $t; [ $# = 6 ] && [ "$3" -ge 1 ] && [ "$5" -gt "$2" ] && [ "$1" -ge "$2" ] && [ "$4" -ge "$5" ] && echo 1 || echo 0)"
ok "storm: $(sed -n '/^COLUMEN-TEST device-interrupt measured-storm$/,$p' "$LOG.iommu" | grep -a -m1 'the kernel has spent' | sed 's/^columen: TEST measured: //')"
check "the handler's own count is the answer of its Ack, and is more after the storm" 1 \
    "$(grep -a -c '^COLUMEN-TEST device-interrupt cost-answered$' "$LOG.iommu" || true)"
# A switch-off posts a command to the unit under the kernel's lock: the
# buffer it goes into was never found full, storm or none.
check "no command to an IOMMU ever waited for room in its buffer" 1 \
    "$(grep -a -c '^columen: TEST a command to an IOMMU waited for room in its buffer for 0 looks$' "$LOG.iommu" || true)"
ok "quiet: $(measured quiet 'entries from programs' | sed 's/^columen: TEST measured: //')"
ok "storm: $(measured storm 'interrupts of devices' | sed 's/^columen: TEST measured: //')"
ok "storm: $(measured storm 'entries from programs' | sed 's/^columen: TEST measured: //')"
ok "$(grep -a -m1 '^columen: TEST measured: the time counter makes' "$LOG.iommu" | sed 's/^columen: TEST measured: //')"
# What the IOMMU did with each message, by the entry it named:
# 0 and 1 are the handlers the program waited on, 2 the storm
# nobody answered, 3 the storm that was answered.
became() { traced "^amdvi-ir unit=[0-9]* device=$EDU address=0xfee00000 data=$1 $2"; }
check "the IOMMU passed on what the program waited for: twice to its own core, once to the other" 1 \
    "$( [ "$(became 0x0 passed)" -ge 2 ] && [ "$(became 0x1 passed)" -ge 1 ] && echo 1 || echo 0)"
check "of the storm nobody answered, 200000 messages, the IOMMU refused most: the kernel had switched the entries off" 1 \
    "$( [ "$(( $(became 0x2 passed) + $(became 0x2 refused) ))" -ge 200000 ] && [ "$(became 0x2 passed)" -ge 1 ] && [ "$(( $(became 0x2 passed) * 4 ))" -lt "$(became 0x2 refused)" ] && echo 1 || echo 0)"
ok "storm nobody answered: $(became 0x2 passed) passed, $(became 0x2 refused) refused; storm answered 512 times: $(became 0x3 passed) passed, $(became 0x3 refused) refused"
check "the first program ran as before" 1 "$( [ "$(has '^COLUMEN-TEST .* ok$')" -ge 24 ] && has '^columen: idle' || echo 0)"

WINDOW="$(sh "$ROOT/scripts/columen-image.sh" --smoke-window)" || gate_abort "the images did not build"
boot "$WINDOW" "$LOG.window"
check "tables in reserved memory: the run ended through the exit port, booted" 33 "$code"
check "the loader said what it calls reserved" 1 "$(has "^columen-boot: SMOKE: the memory of ACPI's tables is called reserved")"
check "the kernel read the tables through the window" 1 \
    "$(has "^columen: [1-9][0-9]* pages of the firmware's tables were read where its map names no memory")"
check "it found the processors the machine has there" 1 "$(has "^columen: firmware: $CORES processors, ")"
check "the tables were looked at again after the window was gone, and nothing stopped" 1 \
    "$( [ "$(has 'STOP')" = 0 ] && has '^columen: stacks of ' || echo 0)"
check "the first program ran as before" 1 "$( [ "$(has '^COLUMEN-TEST .* ok$')" -ge 24 ] && has '^columen: idle' || echo 0)"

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

# The same on a started core (owed from the review of the stacks): its
# call stack ends at a page that is not mapped too, in its own pages
# of the kernel's region, and the double fault is taken on a stack of
# that core's own. The core says so itself and stops the machine.
OVERFLOW_OTHER="$(sh "$ROOT/scripts/columen-image.sh" --smoke-overflow-other)" || gate_abort "the images did not build"
boot "$OVERFLOW_OTHER" "$LOG.overflow-other"
check "a started core's stack that runs over: the run ended through the exit port, stopped" 35 "$code"
check "core 1 said it stops the machine, for a double fault" 1,1 \
    "$(has '^columen: the machine is stopped by core 1$'),$(has '^columen: STOP kernel fault: vector 8 (double fault), error 0x0, at 0xffffffff8[0-9a-f]*$')"
check "the fault was at the unmapped page below that core's stack, not the boot core's" 1,0 \
    "$(has '^columen:   cs 0x8 ss 0x10 rflags 0x[0-9a-f]* rsp 0xfffffffec002[01][0-9a-f][0-9a-f][0-9a-f] address 0xfffffffec0020[0-9a-f][0-9a-f][0-9a-f] '),$(has ' address 0xfffffffec0000[0-9a-f][0-9a-f][0-9a-f] ')"
check "nothing ran after the fault" 0 "$( [ "$(has 'TEST next, a started core.s stack that runs over')" = 1 ] && has 'TEST FAILED' || echo missing)"

# The same on a stack an exception has for itself (owed from the
# review of the stacks): this image raises the debug exception from
# the kernel and has its entry run the stack over. That stack is the
# highest of the boot core's four, and the page below it is not
# mapped either; the double fault is taken on another of the four.
OVERFLOW_OWN="$(sh "$ROOT/scripts/columen-image.sh" --smoke-overflow-own)" || gate_abort "the images did not build"
boot "$OVERFLOW_OWN" "$LOG.overflow-own"
check "an exception's own stack that runs over: the run ended through the exit port, stopped" 35 "$code"
check "the kernel said it was a double fault" 1 \
    "$(has '^columen: STOP kernel fault: vector 8 (double fault), error 0x0, at 0xffffffff8[0-9a-f]*$')"
check "the fault was at the unmapped page below the debug exception's stack, not the call stack's" 1,0 \
    "$(has '^columen:   cs 0x8 ss 0x10 rflags 0x[0-9a-f]* rsp 0xfffffffec000[ef][0-9a-f][0-9a-f][0-9a-f] address 0xfffffffec000e[0-9a-f][0-9a-f][0-9a-f] '),$(has ' address 0xfffffffec0000[0-9a-f][0-9a-f][0-9a-f] ')"
check "nothing ran after the fault" 0 "$( [ "$(has 'TEST next, an exception.s own stack that runs over')" = 1 ] && has 'TEST FAILED\|columen: idle' || echo missing)"

# A time counter that falls out of step after the processors started
# (review finding C-T-14): this image has the first started core set
# its own counter back by a hundredth of a second once it runs. The
# next count it tells the kernel lies below one told before, and the
# core that sees it stops the machine. Needs a machine that honours
# a write of the counter (Vaahana from PR 174 on).
BACK="$(sh "$ROOT/scripts/columen-image.sh" --smoke-back)" || gate_abort "the images did not build"
boot "$BACK" "$LOG.back"
check "a counter set back after the start: the run ended through the exit port, stopped" 35 "$code"
check "the core that saw it said so and stopped the machine, once" 1,1 \
    "$(has "^columen: STOP a core's time counter was behind another's by more than the processors' counters may differ"),$(has '^columen: STOP')"
check "every processor had started in step before it" 1,0 \
    "$(has "^columen: $CORES of $CORES processors run; "),$(has 'is left out')"

# A time counter set forward on one core (review finding C-T-17) fires
# that core's deadlines early, and another core sees it only when it
# enters after it. Each core watches the register that holds what was
# added to its counter, and asks it before it tells the kernel the
# time. Two images have the first started core set its counter forward
# by a hundredth of a second, one by a write of the counter and one by
# a write of that register: the core itself must stop the machine at
# its next entry, and not for a count seen behind.
for forward in forward forward-adjust; do
    FORWARD="$(sh "$ROOT/scripts/columen-image.sh" --smoke-$forward)" || gate_abort "the images did not build"
    boot "$FORWARD" "$LOG.$forward"
    check "a counter set forward after the start ($forward): the run ended through the exit port, stopped" 35 "$code"
    check "the core whose counter it was said so and stopped the machine, once" 1,1,1 \
        "$(has "^columen: STOP a processor's time counter was written after it started, on core 1$"),$(has '^columen: STOP'),$(has '^columen: the machine is stopped by core 1$')"
    # These images watch though hosted, and say what a look costs.
    check "it watched the register, said what a look costs, and every processor had started in step" 1,1,1,0 \
        "$(has '^columen: a write of the time counter is watched for, by the register for its adjustment$'),$(has '^columen: TEST a look at the time counter.s adjustment took [0-9]* counts at least, [0-9]* on average$'),$(has "^columen: $CORES of $CORES processors run; "),$(has 'is left out\|has no register for')"
done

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

# Started cores that never look at what is asked of them: a call
# that waits for them gives up when a core's wait for the lock would
# have, and the machine stops. The control of the answers above.
DEAF="$(sh "$ROOT/scripts/columen-image.sh" --smoke-deaf)" || gate_abort "the images did not build"
boot "$DEAF" "$LOG.deaf"
check "cores that never answer: the run ended through the exit port, stopped" 35 "$code"
check "the call that waited for them gave up, and said so" 1 \
    "$(has '^columen: STOP other cores did not forget what a call took away: vector 256 (call), ')"
check "every processor had started, and the program ran up to that call" 1 \
    "$( [ "$(has "^columen: $CORES of $CORES processors run; ")" = 1 ] && [ "$(has '^COLUMEN-TEST empty-slot ok$')" = 1 ] \
        && [ "$(has '^COLUMEN-TEST unmap-then-touch ok$')" = 0 ] && echo 1 || echo 0)"
check "one stop is one report: the cores that were told said nothing" 1 "$(has '^columen: STOP')"
check "the core that stops says so before it tells the others" 1 \
    "$(has_before '^columen: the machine is stopped by core 0$' '^columen: STOP other cores did not forget')"

# A kernel that asks of its whole state whether it is whole, at every
# sixty-fourth entry from a program and once at the end (core design
# §4w); and the control: one with a bit of the first program's thread
# changed on the way, which the next sweep finds and names (rule 20 of
# the design's table, a level that its time does not give).
SWEEP="$(sh "$ROOT/scripts/columen-image.sh" --smoke-sweep)" || gate_abort "the images did not build"
boot "$SWEEP" "$LOG.sweep"
check "a kernel that checks its whole state: the run ended through the exit port, booted" 33 "$code"
check "it was swept more than nine times, and was whole" 1,0,0 \
    "$(has '^columen: TEST the state was swept [0-9]\{2,\} times and is whole: '),$(has '^columen: the sweep found'),$(has '^columen: STOP')"
DAMAGED="$(sh "$ROOT/scripts/columen-image.sh" --smoke-sweep-damaged)" || gate_abort "the images did not build"
boot "$DAMAGED" "$LOG.damaged"
check "the same with one bit changed: the run ended through the exit port, stopped" 35 "$code"
check "the sweep named the rule, and the machine stopped" 1,1 \
    "$(has '^columen: the sweep found rule 20 broken at [1-9]'),$(has "^columen: STOP the kernel's state is not whole: ")"

# The same kernel has the processor refuse it every floating-point and
# vector register while it runs, but for the save and the load; the
# control is one that uses an x87 instruction at its first entry from
# the program: the processor's fault 7 there, and the machine stops.
TOUCH="$(sh "$ROOT/scripts/columen-image.sh" --smoke-sweep-touch)" || gate_abort "the images did not build"
boot "$TOUCH" "$LOG.touch"
check "a kernel that uses an x87 instruction: the run ended through the exit port, stopped" 35 "$code"
check "the processor stopped it where it did" 1 \
    "$(has '^columen: STOP kernel fault: vector 7 (device not available), error 0x0, at 0xffffffff8[0-9a-f]*$')"

# A started core stops the machine while the boot core is starting
# the next one. The boot core is sent the interrupt nothing holds
# back and halts: the core that stopped waits two seconds before it
# leaves the emulator, and a boot core still running would have
# started the third processor and left for the first program by then.
STOPS="$(sh "$ROOT/scripts/columen-image.sh" --smoke-stop)" || gate_abort "the images did not build"
boot "$STOPS" "$LOG.stop"
check "a started core that stops the machine: the run ended through the exit port, stopped" 35 "$code"
check "it said so" 1 "$(has '^columen: STOP a smoke image stops the machine from core 1$')"
check "and it was the only one to say anything of a stop" 1 "$(has '^columen: STOP')"
check "and said first that it stops the machine" 1 \
    "$(has_before '^columen: the machine is stopped by core 1$' '^columen: STOP a smoke image stops')"
check "the boot core halted where it was: no processor after it, no first program" 0 \
    "$( [ "$(has '^columen: processor 1 runs, ')" = 1 ] && has 'processors run; \|^columen: processor 2 \|^columen: leaving for the first program\|^columen: idle' || echo missing)"

# A processor that is left out: this image leaves the third out
# whatever it is. It says why and is reset, the others go on, and the
# first program reads in its boot information that one does not run:
# the control of its check above, which must fail here and nowhere
# else.
LEFT="$(sh "$ROOT/scripts/columen-image.sh" --smoke-left)" || gate_abort "the images did not build"
boot "$LEFT" "$LOG.left"
check "a processor that is left out: the run ended through the exit port, booted" 33 "$code"
check "it said why, and the boot core counted without it" 1 \
    "$( [ "$(has '^columen: processor 2 is left out: Some(Err(Counter(ffffffff[0-9a-f]\{8\})))$')" = 1 ] \
        && has "^columen: $((CORES - 1)) of $CORES processors run; " || echo 0)"
check "the first program was told which processor does not run, and why" 1 \
    "$( [ "$(has '^COLUMEN-TEST processors-run FAILED$')" = 1 ] && has '^COLUMEN-TEST   saw 3 2 6$' || echo 0)"
check "programs are not told of what one processor says it lacks, and of nothing else less" 1 \
    "$(has '^columen: all processors can do .*; the boot processor 0x100 more$')"
check "nothing else of the program failed, and a call still waited for the core that runs" 1 \
    "$( [ "$(has 'FAILED')" = 1 ] && [ "$(has '^COLUMEN-TEST last-call ok$')" = 1 ] \
        && has '^columen: TEST [0-9]* calls waited for other cores to forget what they took away, for at most [1-9][0-9]* counts; core 1 answered [1-9]' || echo 0)"

# A processor whose time counter is truly out of step (review finding
# C-T-14): the machine has the third processor's counter 2000000
# counts ahead of the others', and then as far behind (not more: a
# counter set back by more than it has counted reads as one near its
# end, which is left out too, but says nothing of the size). The image is
# the plain one, with nothing planted. The processor finds the step,
# with its direction and its size (at least half of it: the exchanges
# stop at the first that shows a step past the bound, and what that
# one took is not counted to the step), says
# so and is left out; the others run and nothing else fails but the
# test that counts the processors.
for step in '+2000000:ffffffffffe[0-9a-f]\{5\}' '-2000000:1[0-9a-f]\{5\}'; do
    EXTRA="--tsc-offset 2:${step%%:*}" boot "$LOADER" "$LOG.step${step%%2*}"
    check "a time counter out of step by ${step%%:*}: the run ended through the exit port, booted" 33 "$code"
    check "the processor found the step, said it and was left out" 1,1 \
        "$(has "^columen: processor 2 is left out: Some(Err(Counter(${step#*:})))\$"),$(has "^columen: $((CORES - 1)) of $CORES processors run; ")"
    check "the first program was told, and nothing else of it failed" 1,1,1 \
        "$(has '^COLUMEN-TEST processors-run FAILED$'),$(has '^COLUMEN-TEST   saw 3 2 6$'),$(has 'FAILED')"
done

# Whether the fences the time counter is read between order (review
# finding C-T-15). On an AMD processor that is a setting: one that
# says they always order is believed; one that does not, on its own,
# has the register written and read back, and where the write does
# not hold reads its counter the other way; under a hypervisor, which
# may refuse the write with a fault, the register is left alone and
# the counter read the other way. The software machine is each of
# the four in turn; under KVM the processor's word is taken away and
# the kernel must go the other way. Everything else passes on each.
fenced() {
    kept="$CPU"
    CPU="$CPU,$1"
    boot "$LOADER" "$LOG.fence$2"
    CPU="$kept"
    check "fences, $1: the run ended through the exit port, booted" 33 "$code"
    check "the boot said how the time counter is read, and nothing failed" 1,0 \
        "$(has "^columen: the time counter is read $3"),$(has 'FAILED\|is left out')"
}
if [ "$ACCEL" = soft ]; then
    fenced 'vendor=amd' .says 'between two fences, which the processor says always order$'
    fenced 'vendor=amd,-lfence-serializing' .hosted 'between two fences, which were set to order: '
    fenced 'vendor=amd,-lfence-serializing,-hypervisor' .set 'between two fences, which were set to order: '
    fenced 'vendor=amd,-lfence-serializing,-hypervisor,-de-cfg-lfence' .other 'by the instruction that waits for what came before it: '
else
    # Under KVM the register is the hypervisor's to give: where it
    # takes the bit the fences are set to order (KVM on an AMD host
    # does), where it does not the counter is read the other way.
    fenced '-lfence-serializing' .other '\(between two fences, which were set to order: \|by the instruction that waits for what came before it: \)'
fi

# A processor without a timer that is set by a count of the time
# counter (review finding C-T-7): this image takes the processor to
# be one whatever it says. The boot measures the timer that counts
# down, says so, and every test that needs a timer passes with it:
# the waits with a deadline, on this core and another, and the
# thread that loses its core when its budget ends.
ONCE="$(sh "$ROOT/scripts/columen-image.sh" --smoke-once)" || gate_abort "the images did not build"
boot "$ONCE" "$LOG.once"
check "a timer that counts down: the run ended through the exit port, booted" 33 "$code"
check "the boot measured it and said how the cores' timers are set" 1,1,0 \
    "$(has "^columen: the processor's timer cannot be set by a count of the time counter: it counts down, [1-9][0-9]* counts for 2^32 of the counter's\$"),$(has "^columen: each core's timer interrupts when its count has run down; none is set yet\$"),$(has "interrupts at a count of the time counter")"
check "the waits with a deadline end by it, on this core and on another" 1,1,1 \
    "$(has '^COLUMEN-TEST wait-times-out ok$'),$(has '^COLUMEN-TEST signal-before-deadline ok$'),$(has '^COLUMEN-TEST other-core-times-out ok$')"
check "a thread that never yields loses its core by it, on this core and on another" 1,1 \
    "$(has '^COLUMEN-TEST budget-ends ok$'),$(has '^COLUMEN-TEST other-core-budget ok$')"
check "nothing of the program failed" 0,1 "$(has 'FAILED'),$(has '^COLUMEN-TEST last-call ok$')"
# Which, if any did: a failure that does not come again is otherwise
# gone with the run's directory.
grep -a -- 'FAILED' "$RUN/serial.log" | head -20 || true
# The rate the boot measured is the timer's: a timer that counts
# faster than the kernel believes interrupts early (C-T-9).
check "no interrupt of the timer that counts down came before the count it was set for by more than a hair" 1 \
    "$(has '^columen: TEST no timer came early by more than a 1024th of its wait and a 50000th of a second$')"
check "and the machine did not stop" 0 "$(has '^columen: STOP')"

# A core that keeps the kernel's lock: the last processor takes it
# and spins. The boot core, which comes for it next, waits as long as
# a core waits, gives up, says which number waited, which was served
# and on which core, and stops the machine: once, with nothing after.
STUCK="$(sh "$ROOT/scripts/columen-image.sh" --smoke-stuck)" || gate_abort "the images did not build"
boot "$STUCK" "$LOG.stuck"
check "a core that keeps the lock: the run ended through the exit port, stopped" 35 "$code"
check "the core that gave up said who waited and who had the lock: core 2" 1 \
    "$(has "^columen: the kernel's lock: number [1-9][0-9]* waited while number [0-9][0-9]* had it, on core 2\$")"
check "and stopped the machine, once, after saying that it does" 1,1 \
    "$(has '^columen: STOP .*the wait for the kernel.s lock was given up'),$(has '^columen: STOP')"
check "nothing went on: no first program" 0 "$(has '^columen: leaving for the first program\|^columen: idle')"
# The control of "no device interrupt arrives": the same test in an
# image whose device tables say no entry has an interrupt table. The
# device's first message passes, and the kernel, which serves no
# device's interrupt, stops at it (review finding C-H5-21).
OPEN="$(sh "$ROOT/scripts/columen-image.sh" --smoke-open)" || gate_abort "the images did not build"
EXTRA="$MACHINE" boot "$OPEN" "$LOG.open"
check "device tables that let interrupts through: the run ended through the exit port, stopped" 35 "$code"
check "the image said what it did to the tables" 1 \
    "$(has '^columen: SMOKE: no entry of the device tables has a valid interrupt table: device interrupts pass$')"
check "the device's interrupt arrived with its vector and the kernel stopped at it, before the test's line" 1,0 \
    "$(has '^columen: STOP an interrupt nothing asked for, while a program ran: vector 177 '),$(has '^COLUMEN-TEST device-interrupt')"
echo "serial log: $LOG"
gate_end
