#!/bin/sh
# Build Columen's images for x86-64: the first program, the kernel,
# then the UEFI loader with both inside it. Prints the loader's path.
#
# Usage: sh scripts/columen-image.sh [--test | --test-cells | --test-cells-sweep | --test-pins | --test-no-iommu | --smoke | --smoke-window | --smoke-undefined | --smoke-overflow | --smoke-overflow-other | --smoke-overflow-own | --smoke-early | --smoke-held | --smoke-deaf | --smoke-stop | --smoke-left | --smoke-stuck | --smoke-back | --smoke-forward | --smoke-forward-adjust | --smoke-open | --smoke-once | --smoke-sweep | --smoke-sweep-damaged | --smoke-sweep-touch]
#   --test-cells  the same without the lines a core says at every
#            turn of a thread, one of them on that thread's time: for
#            programs with budgets of their own.
#   --test   a build that after the boot makes exceptions on purpose,
#            says how each went and ends the run through an
#            emulator's exit port. For a machine with every feature
#            the kernel needs (KVM, Vaahana). Never a kernel to run.
#   --smoke  a build for an emulator that translates instructions: it
#            runs without the processor features such an emulator
#            lacks, says so on the serial port, and ends the run
#            through the emulator's exit port. Never a kernel to run.
#   --smoke-window
#            the smoke kernel in a loader that calls the memory of
#            ACPI's tables reserved, so that the kernel reads the
#            firmware's tables through its window.
#   --smoke-held
#            a smoke build whose boot core keeps the kernel's lock
#            when it leaves for the first program: it must stop.
#   --smoke-deaf
#            a smoke build whose started cores never answer what the
#            others ask of them: a call that waits for them must
#            give up and stop.
#   --smoke-stop
#            a smoke build whose first started core stops the
#            machine as soon as it runs: the boot core must halt
#            with nothing more said.
#   --smoke-overflow-other
#            a smoke build whose first started core runs its stack
#            over once it runs: a double fault on that core.
#   --smoke-overflow-own
#            a smoke build that raises the debug exception from the
#            kernel and runs that exception's own stack over: a
#            double fault, on another stack.
#   --smoke-back
#            a smoke build whose first started core sets its time
#            counter back once it runs: the machine must stop.
#   --smoke-forward, --smoke-forward-adjust
#            smoke builds whose first started core sets its time
#            counter forward once it runs, by a write of the counter
#            or of the register for its adjustment: that core must
#            see it at its next entry and stop the machine.
#   --smoke-stuck
#            a smoke build whose third processor keeps the kernel's
#            lock: the boot core comes for it, gives up and stops.
#   --smoke-open
#            a smoke build whose device tables let every device's
#            interrupt through: the test program's device interrupts
#            and the kernel stops at it.
#   --smoke-left
#            a smoke build that leaves the third processor out
#            whatever it is: the boot goes on without it and the
#            first program is told so.
#   --smoke-undefined, --smoke-overflow, --smoke-early
#            smoke builds that after the boot make a fault of the
#            kernel's on purpose: an instruction that is none, a
#            stack that runs over, the first again before the kernel
#            has tables of its own. Each must stop and say where.
#
# COLUMEN_ROOT_PROGRAM=<path to an ELF file> in the environment puts
# that program in as the first one in place of this tree's (it must
# hold no call instruction: calls go through the trap page), and the
# loader is then named columen-boot[-KIND]-own.efi.
#
# Not part of the regular Atrium build. Needs the Rust targets
# x86_64-unknown-none and x86_64-unknown-uefi for the toolchain the
# tree pins in rust-toolchain.toml (rustup target add --toolchain ...).
# Runs Cargo from a clean directory, like columen-check.sh, so that the
# tree's Cargo configuration does not apply; the tree's toolchain file
# does not apply there either, so the toolchain is named here. Every
# machine then builds the image with one compiler: with whatever was
# the default, two machines built kernels whose stack frames differed
# (review finding C-K-1).
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FEATURES=""
LOADER_FEATURES=""
NAME=""
for arg in "$@"; do
    case "$arg" in
        --smoke | --smoke-undefined | --smoke-overflow | --smoke-overflow-other | --smoke-overflow-own | --smoke-early | --smoke-held | --smoke-deaf | --smoke-stop | --smoke-left | --smoke-stuck | --smoke-back | --smoke-forward | --smoke-forward-adjust | --smoke-open | --smoke-once | --smoke-sweep | --smoke-sweep-damaged | --smoke-sweep-touch)
            FEATURES="--features ${arg#--}"
            LOADER_FEATURES="--features smoke"
            NAME="${arg#--}"
            ;;
        --smoke-window)
            # The smoke kernel, in a loader that calls the memory of
            # ACPI's tables reserved.
            FEATURES="--features smoke"
            LOADER_FEATURES="--features smoke-window"
            NAME="smoke-window"
            ;;
        --test)
            FEATURES="--features test,turns"
            NAME="test"
            ;;
        --test-cells)
            FEATURES="--features test"
            NAME="test-cells"
            ;;
        --test-cells-sweep)
            # The same, and it checks its own state as it runs.
            FEATURES="--features sweep"
            NAME="test-cells-sweep"
            ;;
        --test-pins)
            # The test image whose boot unmasks the pins of PCI
            # devices once the IOMMUs are on: for the test of a pin
            # interrupt under a hypervisor.
            FEATURES="--features test,turns,pins"
            NAME="test-pins"
            ;;
        --test-no-iommu)
            # The test image for an emulator that has no IOMMU.
            FEATURES="--features no-iommu,turns"
            NAME="test-no-iommu"
            ;;
        *) echo "usage: sh scripts/columen-image.sh [--test | --test-cells | --test-cells-sweep | --test-pins | --test-no-iommu | --smoke | --smoke-window | --smoke-undefined | --smoke-overflow | --smoke-overflow-other | --smoke-overflow-own | --smoke-early | --smoke-held | --smoke-deaf | --smoke-stop | --smoke-left | --smoke-stuck | --smoke-back | --smoke-forward | --smoke-forward-adjust | --smoke-open | --smoke-once | --smoke-sweep | --smoke-sweep-damaged | --smoke-sweep-touch]" >&2; exit 2 ;;
    esac
done

MANIFEST="$ROOT/columen/image/Cargo.toml"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/columen-image.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT INT TERM
export CARGO_TARGET_DIR="${COLUMEN_IMAGE_DIR:-${TMPDIR:-/tmp}/columen-image}"
cd "$WORK"
. "$ROOT/scripts/lib/columen-toolchain.sh"
columen_toolchain || exit 1

# The first program, which the loader carries beside the kernel and
# the kernel builds the first cell from. A test or smoke kernel gets
# the program that makes faults on purpose; no other kernel answers
# its calls.
case "$NAME" in
    "") ROOT_FEATURES="" ;;
    *) ROOT_FEATURES="--features test" ;;
esac
# COLUMEN_ROOT_PROGRAM names a first program built elsewhere (an ELF
# file for x86_64-unknown-none): it is taken in place of this tree's,
# and the loader with it inside gets a name of its own.
OWN="${COLUMEN_ROOT_PROGRAM:-}"
if [ -n "$OWN" ]; then
    PROGRAM="$OWN"
else
    # shellcheck disable=SC2086
    RUSTFLAGS="-D warnings -C relocation-model=static" \
        cargo build --quiet --release --manifest-path "$MANIFEST" \
        -p columen-image-root-x86_64 --target x86_64-unknown-none $ROOT_FEATURES >&2
    PROGRAM="$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-root"
fi
[ -f "$PROGRAM" ] || { echo "no first program at $PROGRAM" >&2; exit 1; }
# A program makes its calls through the trap page and nowhere else:
# only the test program has the instruction itself, twice, to show
# that the kernel refuses it there.
calls=$(objdump -d --no-show-raw-insn "$PROGRAM" | grep -cE '[[:space:]]syscall[[:space:]]*$' || true)
case "$NAME" in
    "") want_calls=0 ;;
    *) want_calls=2 ;;
esac
# A program from elsewhere never has it, whatever the kernel.
[ -z "$OWN" ] || want_calls=0
if [ "$calls" != "$want_calls" ]; then
    echo "the first program at $PROGRAM has the call instruction $calls times, not $want_calls" >&2; exit 1
fi

# The kernel is linked for fixed addresses (kernel.ld). The prologue
# stays at the entry of every function: see columen-check.sh.
# No jump tables: a program's number would choose a word of one, and a
# processor that guesses past the check jumps where the word beyond it
# says (review finding C-SP-1).
# shellcheck disable=SC2086
RUSTFLAGS="-D warnings -C relocation-model=static -C llvm-args=-enable-shrink-wrap=false -C jump-tables=no" \
    cargo build --quiet --release --manifest-path "$MANIFEST" \
    -p columen-image-kernel-x86_64 --target x86_64-unknown-none $FEATURES >&2
KERNEL="$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-kernel"
[ -f "$KERNEL" ] || { echo "no kernel image at $KERNEL" >&2; exit 1; }
if objdump -d --no-show-raw-insn "$KERNEL" | grep -qE 'jmp +\*[^%]*\(,?%r[a-z0-9]+,'; then
    echo "the kernel has a jump by a table (C-SP-1)" >&2; exit 1
fi
# The kernel never opens program memory to itself (review finding
# C-R-2): the instruction that would is nowhere in the image, whatever
# a dependency brings, and the one that closes it is there once, at
# the entry (which also shows the disassembler names the pair).
opens=$(objdump -d --no-show-raw-insn "$KERNEL" | grep -cE '[[:space:]]stac[[:space:]]*$' || true)
closes=$(objdump -d --no-show-raw-insn "$KERNEL" | grep -cE '[[:space:]]clac[[:space:]]*$' || true)
if [ "$opens" != 0 ] || [ "$closes" != 1 ]; then
    echo "the kernel at $KERNEL opens program memory to itself $opens times and closes it $closes times, not 0 and 1" >&2; exit 1
fi
# There is one way out to a program, and it is IRET: the frame is what
# registers::leave made, so the next instruction in it is one the
# processor takes (review finding C-FW-2). SYSRET with one it does not
# take faults on Intel in the kernel, on the program's stack.
ways=$(objdump -d --no-show-raw-insn "$KERNEL" | grep -cE '[[:space:]]iretq?[[:space:]]*$' || true)
others=$(objdump -d --no-show-raw-insn "$KERNEL" | grep -cE '[[:space:]]sys(ret|exit)[a-z]*[[:space:]]*$' || true)
if [ "$ways" != 1 ] || [ "$others" != 0 ]; then
    echo "the kernel at $KERNEL has $ways returns to a program and $others fast ones, not 1 and 0" >&2; exit 1
fi
# A test image and a smoke image each say so in their own words, and
# no other image has them: a kernel that makes faults on purpose or
# runs without features must not be taken for the kernel.
marked=$(grep -a -c 'SMOKE IMAGE, for an emulator only' "$KERNEL" || true)
tested=$(grep -a -c 'TEST IMAGE, never a kernel to run' "$KERNEL" || true)
# Nor one that boots a machine with no IOMMU: the kernel does not.
bare=$(grep -a -c 'IMAGE FOR A MACHINE WITHOUT AN IOMMU' "$KERNEL" || true)
case "$NAME" in
    "") want_marked=0; want_tested=0; want_bare=0 ;;
    test | test-cells | test-cells-sweep | test-pins) want_marked=0; want_tested=1; want_bare=0 ;;
    test-no-iommu) want_marked=0; want_tested=1; want_bare=1 ;;
    *) want_marked=1; want_tested=1; want_bare=1 ;;
esac
# Only an image that is for it checks its own state (core design §4w).
swept=$(grep -a -c "the kernel's state is not whole" "$KERNEL" || true)
case "$NAME" in
    *-sweep | *-sweep-damaged | *-sweep-touch) want_swept=1 ;;
    *) want_swept=0 ;;
esac
if [ "$( [ "$swept" = 0 ] && echo 0 || echo 1 )" != "$want_swept" ]; then
    echo "the image at $KERNEL checks its own state and is not for it, or the other way round" >&2
    exit 1
fi
if [ "$( [ "$marked" = 0 ] && echo 0 || echo 1 )" != "$want_marked" ] \
    || [ "$( [ "$tested" = 0 ] && echo 0 || echo 1 )" != "$want_tested" ] \
    || [ "$( [ "$bare" = 0 ] && echo 0 || echo 1 )" != "$want_bare" ]; then
    echo "the image at $KERNEL is not the kind that was asked for (smoke words $marked, test words $tested, no-IOMMU words $bare)" >&2
    exit 1
fi

# The trap numbers that only a test image's kernel answers
# (columen_abi::test_image: a line to say, and where to go on after a
# fault) are in a test image's kernel and its program, and in no
# other: the kernel to run sends no program on after a fault because
# the program asked.
numbers() {
    od -An -v -tx1 "$1" | tr '\n' ' ' | tr -s ' ' | grep -c -e ' 01 00 57 7e ' -e ' 02 00 57 7e ' -e ' 03 00 57 7e ' -e ' 40 00 57 7e ' -e ' 41 00 57 7e ' || true
}
for file in "$KERNEL" "$PROGRAM"; do
    found=$(numbers "$file")
    # A program from elsewhere may use a test image's traps or none.
    if [ -n "$OWN" ] && [ -n "$NAME" ] && [ "$file" = "$PROGRAM" ]; then
        continue
    fi
    case "$NAME" in
        "") [ "$found" = 0 ] || { echo "$file has a test image's trap numbers and is no test image" >&2; exit 1; } ;;
        *) [ "$found" != 0 ] || { echo "$file is a test image without its trap numbers: the check for them reads nothing" >&2; exit 1; } ;;
    esac
done

# The code another processor begins in is copied to a page and never
# run where it is linked: it lies among what is only read, it fits
# before the words the page ends with (columen_hal::x86_64::start::TABLE),
# and it reaches its 64-bit part (LONG).
python3 - "$KERNEL" >&2 <<'PY' || exit 1
import subprocess, sys
kernel = sys.argv[1]
names = {}
for line in subprocess.run(["nm", kernel], capture_output=True, text=True, check=True).stdout.splitlines():
    parts = line.split()
    if len(parts) == 3:
        names[parts[2]] = int(parts[0], 16)
begin, finish = names.get("columen_start_code"), names.get("columen_start_code_end")
if begin is None or finish is None:
    sys.exit(f"the image at {kernel} has no start code")
size = finish - begin
if not 0xc0 < size <= 0xf80:
    sys.exit(f"the start code in {kernel} is {size} bytes: not a size a start page holds")
held = []
for line in subprocess.run(["readelf", "-lW", kernel], capture_output=True, text=True, check=True).stdout.splitlines():
    parts = line.split()
    if parts[:1] == ["LOAD"]:
        at, length = int(parts[2], 16), int(parts[5], 16)
        if at <= begin and finish <= at + length:
            held.append(" ".join(parts[6:-1]))
if held != ["R"]:
    sys.exit(f"the start code in {kernel} is in a part of the image that is {held}: it must be read and nothing else")
PY

# No function may take more than a page of a core's 16 KiB stack,
# but the few that only run on the loader's stack while the kernel
# boots (design H3-1; the list and its limits are in the script).
python3 "$ROOT/scripts/columen-frames.py" "$KERNEL" >&2 || {
    echo "the image at $KERNEL has a stack frame that is too large" >&2; exit 1
}
# The same check must refuse the image with a fault added to what it
# read: a frame of 9 KiB, two functions that call each other, a frame
# whose size it cannot read.
for planted in frame cycle move pointer gap; do
    if python3 "$ROOT/scripts/columen-frames.py" "$KERNEL" --planted "$planted" >/dev/null 2>&1; then
        echo "the check of stack frames did not find a planted fault: $planted" >&2; exit 1
    fi
done

# The kernel uses no floating-point or vector register but where it
# saves, loads and sets them up (docs/spec/columen-vectors.md §2), and
# the look for that finds each fault put into what it read. The image
# that uses one on purpose is refused but for that one place.
python3 "$ROOT/scripts/columen-vectors.py" "$KERNEL" ${NAME:+--kind "$NAME"} >&2 || exit 1
for planted in function bytes section gap cr0 cr4 middle; do
    if python3 "$ROOT/scripts/columen-vectors.py" "$KERNEL" --planted "$planted" ${NAME:+--kind "$NAME"} >/dev/null 2>&1; then
        echo "the look for vector registers did not find a planted fault: $planted" >&2; exit 1
    fi
done

# How the extended registers are loaded is one instruction, and
# which one is the image's kind: the compacted form (XRSTORS) in
# every image but a smoke image, the standard form (XRSTOR) only
# there. An image with the other one, or both, is refused: the one
# fault the kernel goes on from would be at an instruction that
# reads a form the kernel does not write.
bytes() { od -An -v -tx1 "$KERNEL" | tr '\n' ' ' | tr -s ' ' | grep -c -- "$1" || true; }
compacted=$(bytes ' 48 0f c7 1f ')
standard=$(bytes ' 48 0f ae 2f ')
case "$NAME" in
    "" | test | test-cells | test-cells-sweep | test-pins | test-no-iommu) want_compacted=1; want_standard=0 ;;
    *) want_compacted=0; want_standard=1 ;;
esac
if [ "$( [ "$compacted" = 0 ] && echo 0 || echo 1 )" != "$want_compacted" ] \
    || [ "$( [ "$standard" = 0 ] && echo 0 || echo 1 )" != "$want_standard" ]; then
    echo "the image at $KERNEL loads extended registers in the wrong form for its kind (compacted $compacted, standard $standard)" >&2
    exit 1
fi

# The loader takes the kernel in from a copy made now, under a name
# of its build's own. Cargo may give back an older build of the
# kernel with its older time, and would then not see that the loader
# holds another: the loader must never hold a kernel other than the
# one just looked at.
INSIDE="$CARGO_TARGET_DIR/columen-kernel${NAME:+-$NAME}.inside"
cp "$KERNEL" "$INSIDE"
KERNEL="$INSIDE"
PROGRAM_INSIDE="$CARGO_TARGET_DIR/columen-root${NAME:+-$NAME}${OWN:+-own}.inside"
cp "$PROGRAM" "$PROGRAM_INSIDE"
PROGRAM="$PROGRAM_INSIDE"
# shellcheck disable=SC2086
RUSTFLAGS="-D warnings" COLUMEN_KERNEL="$KERNEL" COLUMEN_ROOT="$PROGRAM" cargo build --quiet --release --manifest-path "$MANIFEST" \
    -p columen-image-boot-x86_64 --target x86_64-unknown-uefi $LOADER_FEATURES >&2
LOADER="$CARGO_TARGET_DIR/x86_64-unknown-uefi/release/columen-boot.efi"
[ -f "$LOADER" ] || { echo "no loader at $LOADER" >&2; exit 1; }
# The kernel inside the loader is the one that was looked at: the
# loader's build wrote down the SHA-256 of the bytes it took in, and
# it must be that of the kernel built here. (Review of C-H3a-1: the
# smoke image's words alone tell a smoke kernel from an ordinary one
# and nothing more.)
sum=$(sha256sum "$KERNEL" | cut -d' ' -f1)
inside=$(grep -a -c "$sum" "$LOADER" || true)
if [ "${#sum}" != 64 ] || [ "$inside" = 0 ]; then
    echo "the loader at $LOADER does not hold the kernel that was built ($sum)" >&2; exit 1
fi
sum=$(sha256sum "$PROGRAM" | cut -d' ' -f1)
inside=$(grep -a -c "$sum" "$LOADER" || true)
if [ "${#sum}" != 64 ] || [ "$inside" = 0 ]; then
    echo "the loader at $LOADER does not hold the first program that was built ($sum)" >&2; exit 1
fi
if [ -n "$FEATURES" ]; then
    # Under its own name, so that it is never the file a boot disk gets.
    SMOKE="$(dirname "$LOADER")/columen-boot-$NAME.efi"
    rm -f "$SMOKE"
    mv "$LOADER" "$SMOKE"
    LOADER="$SMOKE"
fi
if [ -n "$OWN" ]; then
    # Under its own name too: never the file a boot disk gets, and
    # never taken for the loader that holds this tree's program.
    THEIRS="${LOADER%.efi}-own.efi"
    rm -f "$THEIRS"
    mv "$LOADER" "$THEIRS"
    LOADER="$THEIRS"
fi
echo "$LOADER"
