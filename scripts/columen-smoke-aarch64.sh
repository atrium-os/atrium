#!/bin/sh
# Columen on arm64, first steps (docs/spec/columen-arm64.md, §7 step 4):
# build the test image and boot it under Vaahana's arm64 board, once
# entered at EL1 and once at EL2 (`--el2`, nested virtualisation: an M3
# or later Mac on macOS 15 or later; skipped where the Mac has none).
# Each run must say every step and end through the test exit with 0.
#
#   sh scripts/columen-smoke-aarch64.sh [path/to/vaahana]
#
# Needs an Apple silicon Mac with Vaahana built and signed for the
# hypervisor (the argument, or VAAHANA, or `vaahana` on the PATH), and
# the Rust target aarch64-unknown-none-softfloat (the kernel has no NEON:
# the image check below, and in a test image `CPACR_EL1.FPEN = 00` while
# the kernel runs) for the toolchain the tree pins.
# Builds from a clean directory, as columen-image.sh does, so the tree's
# Cargo configuration does not apply.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TOOLCHAIN=$(sed -n 's/^channel = "\(.*\)"/\1/p' "$ROOT/rust-toolchain.toml")
VAAHANA=${1:-${VAAHANA:-vaahana}}
WORK=${COLUMEN_SMOKE_WORK:-$(mktemp -d)}
[ -n "${COLUMEN_SMOKE_WORK:-}" ] || trap 'rm -rf "$WORK"' EXIT
TARGET=${COLUMEN_TARGET_DIR:-$WORK/target}

cd "$WORK"
RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET" \
    cargo "+$TOOLCHAIN" build --quiet --release \
    --manifest-path "$ROOT/columen/image/Cargo.toml" \
    -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat --features test
ELF="$TARGET/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64"
# The first program, which the loader carries (`--initrd`) and the
# kernel proper builds the first cell from.
RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET" \
    cargo "+$TOOLCHAIN" build --quiet --release \
    --manifest-path "$ROOT/columen/image/Cargo.toml" \
    -p columen-image-root-aarch64 --target aarch64-unknown-none-softfloat --features test
cp "$TARGET/aarch64-unknown-none-softfloat/release/columen-root-aarch64" "$WORK/root.elf"
OBJCOPY=$(ls "$(rustc "+$TOOLCHAIN" --print sysroot)"/lib/rustlib/*/bin/rust-objcopy 2>/dev/null | head -1)
[ -n "$OBJCOPY" ] || OBJCOPY=llvm-objcopy
"$OBJCOPY" -O binary "$ELF" "$WORK/columen.img"

# No vector or floating-point register in the kernel (A64-11): the image
# is read whole, and a line planted in what was read must be refused.
python3 "$ROOT/scripts/columen-vectors-aarch64.py" "$ELF" || { echo "  FAIL the kernel names a vector register"; exit 1; }
for kind in name data class sysreg gap outside short; do
    if python3 "$ROOT/scripts/columen-vectors-aarch64.py" "$ELF" --planted $kind >/dev/null; then
        echo "  FAIL the vector check passed a planted $kind"
        exit 1
    fi
done

# The stack (C48-3, A64-12): no function's frame too large, no
# recursion, and the deepest path from each entry within three quarters
# of the stack it runs on; each planted fault refused.
python3 "$ROOT/scripts/columen-frames-aarch64.py" "$ELF" 0x20000 >"$WORK/frames.txt" || { echo "  FAIL the kernel's stack"; exit 1; }
cat "$WORK/frames.txt"
FAULT_DEPTH=$(sed -n 's/.*columen_aarch64_fault \([0-9]*\) of.*/\1/p' "$WORK/frames.txt")
for kind in frame cycle move probe gap; do
    if python3 "$ROOT/scripts/columen-frames-aarch64.py" "$ELF" 0x20000 --planted $kind >/dev/null 2>&1; then
        echo "  FAIL the stack check passed a planted $kind"
        exit 1
    fi
done

# A group's wires on the GIC (lines design step 2): the host tests hold,
# and each plant of the order of §3 fails them.
LINES="aarch64::lines"
CARGO_TARGET_DIR="$TARGET/host" cargo "+$TOOLCHAIN" test --quiet --manifest-path "$ROOT/columen/hal/Cargo.toml" \
    --lib "$LINES" >"$WORK/lines.log" 2>&1 || { cat "$WORK/lines.log"; echo "  FAIL the lines' host tests"; exit 1; }
for plant in plant-end-first plant-edge-told; do
    if CARGO_TARGET_DIR="$TARGET/host" cargo "+$TOOLCHAIN" test --quiet --manifest-path "$ROOT/columen/hal/Cargo.toml" \
        --lib --features "$plant" "$LINES" >"$WORK/lines-$plant.log" 2>&1; then
        echo "  FAIL the lines' host tests passed the $plant plant"
        exit 1
    fi
done
echo "  ok a line is held from its arrival to its Ack and switched on unpended, on the host; both plants fail it"

failed=0
run() {
    name=$1
    shift
    status=0
    "$VAAHANA" run --test-exit --timeout 30 --no-net --mem 1G "$@" \
        --kernel "$WORK/columen.img" >"$WORK/$name.log" 2>&1 || status=$?
    missing=""
    for line in "entered at ${name%-again}" "the entry's MMU on" "device tree: 1 ranges of memory" "control registers as decided" "PSCI 1." \
        "the virtual timer fired" "the program's alone in the lower" "to hand out, the image and the tree kept out" "interrupt 27 came through it, and once by the vector" "the direct map walked: 1 ranges, 1024 MiB" "each Order kept" "seed folds to" "core 0x0 boots alone" "the kernel proper booted on arm64" "EL0: EL0 says hello by the trap" "fault 0x100 at 0x80000024, as it expected" "EL0: an SVC outside the trap page came back..." "the tables say yes and the processor no, 3 times in a row" "EL0: the page without AF came back as a fault" \
        "every entry's frame was at the kernel stack's top" "trap path done" "guest stopped: TestExit(0)"; do
        grep -q "$line" "$WORK/$name.log" || missing="$missing [$line]"
    done
    if [ "$status" = 0 ] && [ -z "$missing" ] && ! grep -q "STOP" "$WORK/$name.log"; then
        echo "  ok entered at $name"
        if [ -n "${COLUMEN_SMOKE_SHOW:-}" ]; then grep "columen:" "$WORK/$name.log"; fi
    else
        cat "$WORK/$name.log"
        echo "  FAIL entered at $name (status $status, missing$missing)"
        failed=1
    fi
}

run EL1
if "$VAAHANA" run --help 2>/dev/null | grep -q -- '--el2'; then
    run EL2 --el2
else
    echo "  skipped entered at EL2: this vaahana has no --el2"
fi
# Every start of the machine gives its tree a new rng-seed: two boots,
# two folds of it.
run EL1-again
fold() { sed -n 's/.*seed folds to \(0x[0-9a-f]*\).*/\1/p' "$WORK/$1.log"; }
if [ -n "$(fold EL1)" ] && [ "$(fold EL1)" != "$(fold EL1-again)" ]; then
    echo "  ok two boots, two seeds ($(fold EL1), $(fold EL1-again))"
else
    echo "  FAIL two boots gave one seed: '$(fold EL1)' and '$(fold EL1-again)'"
    failed=1
fi

# The first program, from the loader's file: built into the first cell
# and run by the kernel proper's own calls (first.rs, call.rs), its
# lines said through the test image's call, until it stops itself. On
# one core, on four (the others started by PSCI, each sent the serve
# interrupt once), and on two entered at EL2.
for cores in 1 4 2-el2; do
    case "$cores" in
    1) flags="--smp 1"; others="no other core to run a second thread on" ;;
    4) flags="--smp 4"; others="core 1 started by PSCI: its counter in step with the boot core's|core 3 started by PSCI|3 more cores started|core 1 took the serve interrupt|core 3 took the serve interrupt|waited for other cores to forget what it took away|a second thread ran on another core|it was moved in its wait and timed out|its page went at once when it was unmapped|after a wake, a start, a move, on an idle|core, and with its table taken: each heard|and its table reused: no walk, 8 rounds each|it moved itself to another core, and timed out there" ;;
    2-el2) flags="--smp 2 --el2"; others="entered at EL2|core 1 started by PSCI|core 1 took the serve interrupt|waited for other cores to forget what it took away|a second thread ran on another core|it was moved in its wait and timed out|its page went at once when it was unmapped|after a wake, a start, a move, on an idle|core, and with its table taken: each heard|and its table reused: no walk, 8 rounds each|it moved itself to another core, and timed out there" ;;
    esac
    status=0
    # shellcheck disable=SC2086
    "$VAAHANA" run --test-exit --timeout 30 --no-net --mem 1G $flags --kernel "$WORK/columen.img" \
        --initrd "$WORK/root.elf" >"$WORK/first-$cores.log" 2>&1 || status=$?
    missing=""
    old_ifs=$IFS
    IFS='|'
    for line in "the loader left the first program's file at" "the kernel proper booted on arm64" "first cell built:" \
        "the first program to EL0 at" "EL0: the first program runs on arm64" "EL0: it was told of its trap page, thread and more" \
        "EL0: a yield came back with nothing wrong" "no thread runs on the core: it waits for its timer" \
        "the core waited, and a thread is ready again" "EL0: a wait of 10 ms timed out, as it was to" \
        "no thread runs on any core, and nothing is to wake one" "the timer is off and no interrupt is pending" \
        "EL0: vector registers: all 32, FPCR, FPSR its own" \
        "first program done" "guest stopped: TestExit(0)" $others; do
        grep -q "$line" "$WORK/first-$cores.log" || missing="$missing [$line]"
    done
    IFS=$old_ifs
    # The vector check's call went the short path, and so did the answer:
    # the kernel's first of each comes after the check says it calls.
    order=$(grep -nE "EL0: vector registers: a call to the other thread|the first (call|answer) on the short path|EL0: vector registers: all 32" \
        "$WORK/first-$cores.log" | sed -E 's/^[0-9]+:columen: //; s/, core [0-9]+//' | tr -d '\r' | tr '\n' '|')
    want="EL0: vector registers: a call to the other thread|the first call on the short path|the first answer on the short path|EL0: vector registers: all 32, FPCR, FPSR its own|"
    [ "$order" = "$want" ] || missing="$missing [the vector check's call and answer on the short path, in order: got '$order']"
    if [ "$status" = 0 ] && [ -z "$missing" ] && ! grep -q "STOP" "$WORK/first-$cores.log"; then
        echo "  ok the first program ran in the first cell, by the kernel's calls ($flags)"
        if [ -n "${COLUMEN_SMOKE_SHOW:-}" ]; then grep "columen:" "$WORK/first-$cores.log"; fi
    else
        cat "$WORK/first-$cores.log"
        echo "  FAIL the first program, $flags (status $status, missing$missing)"
        failed=1
    fi
done
# The second thread's unmap, with what the table writer forgets
# planted wrong: nothing (no-forget), the number after the space's
# (wrong-number), a cut table or block by one page (table-by-page). Each
# must be caught where the machine can show it. On the unmapping core
# alone (local-forget), or with a last barrier that waits for it alone
# (nsh), the boot's check of the instructions must stop: under HVF the
# host broadcasts every TLBI, so no window can see those (review of
# 817188c87). And every space as the shared number 0 (all-shared), which
# must hold, and with the wrong number, which must not.
# local-forget,tell-check and nsh,tell-check: the same plants with the
# boot's check told to say and go on, so the windows run against them;
# HVF hides both from the windows, so they are said, not judged.
for plant in no-forget local-forget nsh local-forget,tell-check nsh,tell-check wrong-number table-by-page all-shared all-shared,wrong-number; do
    name=$(echo "$plant" | tr , _)
    RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/$name" \
        cargo "+$TOOLCHAIN" build --quiet --release \
        --manifest-path "$ROOT/columen/image/Cargo.toml" \
        -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat --features "test,$plant"
    "$OBJCOPY" -O binary "$TARGET/$name/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64" "$WORK/$name.img"
    for cores in 2 4; do
        status=0
        "$VAAHANA" run --test-exit --timeout 30 --no-net --mem 1G --smp "$cores" --kernel "$WORK/$name.img" \
            --initrd "$WORK/root.elf" >"$WORK/$name-$cores.log" 2>&1 || status=$?
        failures=$(sed -n 's/.*EL0: the unmap windows that failed: \([-0-9]*\).*/\1/p' "$WORK/$name-$cores.log" | head -1)
        # Each window shows it can fail but the one on an idle core (3):
        # below the guest (Hypervisor.framework, or the host moving the
        # vCPU while it waits) its translations are cleared, which hides
        # it (§6). Window 0 was once seen to pass under no-forget, of
        # fourteen boots.
        case "$plant" in
            # Windows 2, 4 and 5 run eight rounds each, as once each
            # held in some boots (§6); window 0 was once seen to pass,
            # and is told, not required.
            no-forget) echo "$failures" | grep -qE '^[0-]12-45$' && caught=1 || caught= ;;
            local-forget | nsh)
                if grep -q "STOP: what an unmap forgets: " "$WORK/$name-$cores.log" && grep -q "guest stopped: TestExit(1)" "$WORK/$name-$cores.log"; then
                    echo "  ok the plant $plant on $cores cores stops the boot: $(sed -n 's/.*STOP: what an unmap forgets: \(.*\)/\1/p' "$WORK/$name-$cores.log" | head -1 | tr -d '\r')"
                else
                    grep "STOP\|guest stopped" "$WORK/$name-$cores.log" | tail -3
                    echo "  FAIL the plant $plant on $cores cores did not stop the boot (status $status)"
                    failed=1
                fi
                continue
                ;;
            local-forget,tell-check | nsh,tell-check)
                if ! grep -q "the boot's check would stop the boot: [a-z]" "$WORK/$name-$cores.log" \
                    || { [ -z "$failures" ] && ! grep -q "core, and with its table taken" "$WORK/$name-$cores.log"; }; then
                    grep "EL0: \|STOP" "$WORK/$name-$cores.log" | tail -4
                    echo "  FAIL the plant $plant on $cores cores: the check did not say and go on to the windows (status $status)"
                    failed=1
                elif [ -n "$failures" ]; then
                    echo "  ok the plant $plant on $cores cores is caught by the windows after all: $failures"
                else
                    echo "  note the plant $plant on $cores cores: the boot's check says it and goes on; the windows do not see it under HVF, as expected"
                fi
                continue
                ;;
            table-by-page)
                # The boot's check must say it would stop, and the boot
                # goes on for the windows. They cannot see it under HVF
                # (§6): the host broadcasts a core's own TLBI, and a cut
                # table's mappings are each forgotten by page as they
                # go, so only a walk cached through the freed table
                # would show it, which window 5 (the table's memory used
                # again) is for, on a host that keeps one. Said, not
                # judged; a failure would be news, and is told.
                if ! grep -q "the plant table-by-page would stop the boot: [a-z]" "$WORK/$name-$cores.log"; then
                    echo "  FAIL the boot's check did not see the plant table-by-page on $cores cores"
                    failed=1
                elif [ -n "$failures" ]; then
                    echo "  ok the plant $plant on $cores cores is caught after all: the unmap windows that failed: $failures"
                else
                    echo "  note the plant $plant on $cores cores: the boot's check sees it; the windows do not under HVF, as expected (status $status)"
                fi
                continue
                ;;
            all-shared)
                if [ -z "$failures" ] && [ "$status" = 0 ] && grep -q "each heard" "$WORK/$name-$cores.log"; then
                    echo "  ok every space as the shared number on $cores cores: each window heard"
                else
                    grep "EL0: \|STOP" "$WORK/$name-$cores.log" | tail -6
                    echo "  FAIL every space as the shared number on $cores cores (status $status)"
                    failed=1
                fi
                continue
                ;;
            *) [ -n "$failures" ] && caught=1 || caught= ;;
        esac
        if [ -n "$caught" ]; then
            echo "  ok the plant $plant on $cores cores is caught: the unmap windows that failed: $failures"
        else
            grep "EL0: \|STOP" "$WORK/$name-$cores.log" | tail -6
            echo "  FAIL the plant $plant on $cores cores was not caught (status $status)"
            failed=1
        fi
    done
done
# The ASIDs as the entry left them: with sixteen bits TCR_EL1.AS must
# be set, and a plant that reads it clear must stop the boot.
RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/narrow-asid" \
    cargo "+$TOOLCHAIN" build --quiet --release \
    --manifest-path "$ROOT/columen/image/Cargo.toml" \
    -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat --features test,narrow-asid
"$OBJCOPY" -O binary "$TARGET/narrow-asid/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64" "$WORK/narrow-asid.img"
status=0
"$VAAHANA" run --test-exit --timeout 30 --no-net --mem 1G --smp 2 --kernel "$WORK/narrow-asid.img" \
    --initrd "$WORK/root.elf" >"$WORK/narrow-asid.log" 2>&1 || status=$?
if grep -q "ASIDs of 16 bits, TCR_EL1.AS set" "$WORK/first-4.log"; then
    if grep -q "STOP: the ASIDs: TCR_EL1.AS is not what ASIDBits says" "$WORK/narrow-asid.log" && grep -q "guest stopped: TestExit(1)" "$WORK/narrow-asid.log"; then
        echo "  ok ASIDs of 16 bits with TCR_EL1.AS set, and the plant that reads it clear stops the boot"
    else
        tail -5 "$WORK/narrow-asid.log"
        echo "  FAIL the plant narrow-asid did not stop the boot (status $status)"
        failed=1
    fi
elif grep -q "ASIDs of 8 bits, TCR_EL1.AS clear" "$WORK/first-4.log"; then
    echo "  ok ASIDs of 8 bits, TCR_EL1.AS clear (the narrow-asid plant needs sixteen and was not judged)"
else
    echo "  FAIL the boot did not say its ASIDs"
    failed=1
fi
# A thread's vector registers not saved as it leaves the core, or only
# q0 to q15 of them (review A64-14): the first program's check of the
# whole state, two threads on one core, must say so.
for plant in no-vector-save half-vector-save; do
    RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/$plant" \
        cargo "+$TOOLCHAIN" build --quiet --release \
        --manifest-path "$ROOT/columen/image/Cargo.toml" \
        -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat --features "test,$plant"
    "$OBJCOPY" -O binary "$TARGET/$plant/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64" "$WORK/$plant.img"
    for cores in 1 2; do
        status=0
        "$VAAHANA" run --test-exit --timeout 30 --no-net --mem 1G --smp "$cores" --kernel "$WORK/$plant.img" \
            --initrd "$WORK/root.elf" >"$WORK/$plant-$cores.log" 2>&1 || status=$?
        said=$(sed -n 's/.*EL0: vector registers wrong: \(.*\)/\1/p' "$WORK/$plant-$cores.log" | head -1 | tr -d '\r')
        if [ -n "$said" ] && ! grep -q "EL0: vector registers: all 32" "$WORK/$plant-$cores.log"; then
            echo "  ok the plant $plant on $cores cores is caught: $said"
        else
            echo "  FAIL the plant $plant on $cores cores was not caught (said '$said', status $status)"
            failed=1
        fi
    done
done
# The checking build takes the vector registers from EL1 while the
# kernel runs (FPEN 00): a vector instruction of the kernel's (the plant
# kernel-vector, at a program's call) must fault there and stop the boot.
RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/kernel-vector" \
    cargo "+$TOOLCHAIN" build --quiet --release \
    --manifest-path "$ROOT/columen/image/Cargo.toml" \
    -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat --features test,kernel-vector
"$OBJCOPY" -O binary "$TARGET/kernel-vector/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64" "$WORK/kernel-vector.img"
status=0
"$VAAHANA" run --test-exit --timeout 30 --no-net --mem 1G --smp 1 --kernel "$WORK/kernel-vector.img" \
    --initrd "$WORK/root.elf" >"$WORK/kernel-vector.log" 2>&1 || status=$?
if grep -q "STOP: exception .*class 0x7," "$WORK/kernel-vector.log" && grep -q "guest stopped: TestExit(1)" "$WORK/kernel-vector.log"; then
    echo "  ok the plant kernel-vector, a vector instruction at EL1, faults in the checking build"
else
    tail -5 "$WORK/kernel-vector.log"
    echo "  FAIL the plant kernel-vector did not fault (status $status)"
    failed=1
fi
# A space that shares ASID 0 is loaded with the empty root in while
# the number is forgotten; a plant that forgets first must stop the boot.
RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/forget-first" \
    cargo "+$TOOLCHAIN" build --quiet --release \
    --manifest-path "$ROOT/columen/image/Cargo.toml" \
    -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat --features test,forget-first
"$OBJCOPY" -O binary "$TARGET/forget-first/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64" "$WORK/forget-first.img"
status=0
"$VAAHANA" run --test-exit --timeout 30 --no-net --mem 1G --smp 2 --kernel "$WORK/forget-first.img" \
    --initrd "$WORK/root.elf" >"$WORK/forget-first.log" 2>&1 || status=$?
if grep -q "STOP: the ASIDs: a shared number is forgotten with another root in" "$WORK/forget-first.log" && grep -q "guest stopped: TestExit(1)" "$WORK/forget-first.log"; then
    echo "  ok the plant forget-first, a shared ASID forgotten with the old root in, stops the boot"
else
    tail -5 "$WORK/forget-first.log"
    echo "  FAIL the plant forget-first did not stop the boot (status $status)"
    failed=1
fi
# A core whose counter is out of step with the boot core's stops the
# boot, named, before the kernel has it (C-T-14): the `skew` image's
# third core reads its counter a hundredth of a second ahead.
RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/skew" \
    cargo "+$TOOLCHAIN" build --quiet --release \
    --manifest-path "$ROOT/columen/image/Cargo.toml" \
    -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat --features test,skew
"$OBJCOPY" -O binary "$TARGET/skew/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64" "$WORK/skew.img"
status=0
"$VAAHANA" run --test-exit --timeout 30 --no-net --mem 1G --smp 4 --kernel "$WORK/skew.img" \
    --initrd "$WORK/root.elf" >"$WORK/skew.log" 2>&1 || status=$?
if grep -q "core 1 started by PSCI: its counter in step" "$WORK/skew.log" \
    && grep -q "STOP: core 2 (0x2): its counter is not in step with the boot core's" "$WORK/skew.log" \
    && ! grep -q "core 3 started" "$WORK/skew.log" && grep -q "guest stopped: TestExit(1)" "$WORK/skew.log"; then
    echo "  ok a core out of step stops the boot: $(sed -n 's/.*\(core 2 (0x2): .*\)/\1/p' "$WORK/skew.log")"
else
    tail -20 "$WORK/skew.log"
    echo "  FAIL a core out of step (status $status)"
    failed=1
fi
# A stack run over on purpose stops loudly, on the fault stack, and
# not in silence (A64-12).
RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/overflow" \
    cargo "+$TOOLCHAIN" build --quiet --release \
    --manifest-path "$ROOT/columen/image/Cargo.toml" \
    -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat --features test,overflow
"$OBJCOPY" -O binary "$TARGET/overflow/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64" "$WORK/overflow.img"
status=0
"$VAAHANA" run --test-exit --timeout 30 --no-net --mem 1G --kernel "$WORK/overflow.img" >"$WORK/overflow.log" 2>&1 || status=$?
if grep -q "STOP: stack overflow: the stack pointer" "$WORK/overflow.log" && grep -q "guest stopped: TestExit(1)" "$WORK/overflow.log"; then
    echo "  ok a stack run over stops: $(grep -o 'the stack pointer 0x[0-9a-f]* ran below the stack.s bottom 0x[0-9a-f]*' "$WORK/overflow.log")"
    # What the fault's line took of the fault stack, by the marks left
    # on it, within what the frame check measured of the fault path.
    used=$(sed -n 's/.*the fault stack was used to \([0-9]*\) bytes.*/\1/p' "$WORK/overflow.log")
    if [ -n "$used" ] && [ -n "$FAULT_DEPTH" ] && [ "$used" -le "$FAULT_DEPTH" ]; then
        echo "  ok the fault's line used $used bytes of the fault stack, within the $FAULT_DEPTH measured"
    else
        echo "  FAIL the fault's line used [$used] bytes of the fault stack, measured [$FAULT_DEPTH]"
        failed=1
    fi
else
    tail -20 "$WORK/overflow.log"
    echo "  FAIL a stack run over did not stop loudly (status $status)"
    failed=1
fi
# A plain fault at EL1, the longest line: an unmapped address of the
# kernel's read. It must stop with the whole line, within the measure.
RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/fault" \
    cargo "+$TOOLCHAIN" build --quiet --release \
    --manifest-path "$ROOT/columen/image/Cargo.toml" \
    -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat --features test,fault
"$OBJCOPY" -O binary "$TARGET/fault/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64" "$WORK/fault.img"
status=0
"$VAAHANA" run --test-exit --timeout 30 --no-net --mem 1G --kernel "$WORK/fault.img" >"$WORK/fault.log" 2>&1 || status=$?
used=$(sed -n 's/.*the fault stack was used to \([0-9]*\) bytes.*/\1/p' "$WORK/fault.log")
if grep -q "STOP: exception 4 (ESR 0x96.*address 0xffffffffb0000000" "$WORK/fault.log" && grep -q "guest stopped: TestExit(1)" "$WORK/fault.log" \
    && [ -n "$used" ] && [ -n "$FAULT_DEPTH" ] && [ "$used" -le "$FAULT_DEPTH" ]; then
    echo "  ok a fault at EL1 stops with its whole line, using $used bytes of the fault stack, within the $FAULT_DEPTH measured"
else
    tail -20 "$WORK/fault.log"
    echo "  FAIL a fault at EL1 (status $status, used [$used], measured [$FAULT_DEPTH])"
    failed=1
fi
# A device of lines alone (columen-lines.md step 3): Vaahana's second
# PL011 (`--uart2`), its transmit level up while it is unmasked, handed
# to the first program in a group with one line and no IOMMU. Its driver
# hears it once, not again until it acknowledges, then once for each
# `Ack`, and nothing once it is masked. The plant `ack-kept` (an `Ack`
# deactivates nothing) must fail at the first `Ack`. Only a test image
# has such a device: the image that ships must not name it.
if "$VAAHANA" run --help 2>/dev/null | grep -q -- '--uart2'; then
    RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/plain" \
        cargo "+$TOOLCHAIN" build --quiet --release \
        --manifest-path "$ROOT/columen/image/Cargo.toml" \
        -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat
    names() { strings -a "$1/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64" | grep -q "a device of lines alone"; }
    RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/wire" \
        cargo "+$TOOLCHAIN" build --quiet --release \
        --manifest-path "$ROOT/columen/image/Cargo.toml" \
        -p columen-image-root-aarch64 --target aarch64-unknown-none-softfloat --features line-device
    cp "$TARGET/wire/aarch64-unknown-none-softfloat/release/columen-root-aarch64" "$WORK/wire-root.elf"
    for plant in line-device ack-kept; do
        RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/wire" \
            cargo "+$TOOLCHAIN" build --quiet --release \
            --manifest-path "$ROOT/columen/image/Cargo.toml" \
            -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat --features "test,$plant"
        "$OBJCOPY" -O binary "$TARGET/wire/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64" "$WORK/$plant.img"
        # The check below can see the name where it is.
        names "$TARGET/wire" || { echo "  FAIL the test image $plant does not name its device of lines alone"; failed=1; }
        for cores in 1 2; do
            status=0
            "$VAAHANA" run --test-exit --timeout 30 --no-net --mem 1G --smp "$cores" --uart2 --kernel "$WORK/$plant.img" \
                --initrd "$WORK/wire-root.elf" >"$WORK/$plant-$cores.log" 2>&1 || status=$?
            heard=
            grep -q "EL0: for each of 4 Acks; masked, it heard nothing" "$WORK/$plant-$cores.log" && heard=1
            case "$plant" in
            line-device)
                if [ -n "$heard" ] && [ "$status" = 0 ] && grep -q "group 0 has 1 lines of its own" "$WORK/$plant-$cores.log" \
                    && ! grep -q "STOP" "$WORK/$plant-$cores.log"; then
                    echo "  ok a line's driver on $cores cores heard it once, then once for each of 4 Acks, and nothing masked"
                else
                    grep -A1 "EL0: a line's\|STOP" "$WORK/$plant-$cores.log" | tail -4
                    echo "  FAIL a line's driver on $cores cores (status $status)"
                    failed=1
                fi
                ;;
            ack-kept)
                # Step 24 at the first Ack: no second signal.
                if [ -z "$heard" ] && grep -A1 "EL0: a line's driver: wrong at step" "$WORK/$plant-$cores.log" | grep -q "EL0: 00000000018 00000000000"; then
                    echo "  ok the plant ack-kept on $cores cores is caught: no signal after the first Ack"
                else
                    grep -A1 "EL0: a line's\|STOP" "$WORK/$plant-$cores.log" | tail -4
                    echo "  FAIL the plant ack-kept on $cores cores was not caught (status $status)"
                    failed=1
                fi
                ;;
            esac
        done
    done
    # The line let go while another core takes it, and bound again
    # (reviews C-LN-7, C-LN-11), and an interrupt no line is, left
    # pending at the boot. With `late-take` the other core waits a
    # fiftieth of a second between taking the line and the lock: the
    # unbinding must land there (the line is off at its end, which is
    # a drop alone, and the handler let go heard nothing), or the run
    # fails. With `late-read` it waits before it takes it: under HVF
    # the GIC takes back what the unbinding switched off, so the core
    # finds nothing; a late take would be said. Neither may stop.
    RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/wire" \
        cargo "+$TOOLCHAIN" build --quiet --release \
        --manifest-path "$ROOT/columen/image/Cargo.toml" \
        -p columen-image-root-aarch64 --target aarch64-unknown-none-softfloat --features late
    cp "$TARGET/wire/aarch64-unknown-none-softfloat/release/columen-root-aarch64" "$WORK/late-root.elf"
    for knob in late-take late-read pend-ungiven; do
        RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/wire" \
            cargo "+$TOOLCHAIN" build --quiet --release \
            --manifest-path "$ROOT/columen/image/Cargo.toml" \
            -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat --features "test,$knob"
        "$OBJCOPY" -O binary "$TARGET/wire/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64" "$WORK/$knob.img"
        root="$WORK/late-root.elf"
        [ "$knob" = pend-ungiven ] && root="$WORK/wire-root.elf"
        status=0
        "$VAAHANA" run --test-exit --timeout 30 --no-net --mem 1G --smp 2 --uart2 --kernel "$WORK/$knob.img" \
            --initrd "$root" >"$WORK/$knob.log" 2>&1 || status=$?
        log="$WORK/$knob.log"
        ok=
        if [ "$status" = 0 ] && ! grep -q "STOP" "$log" && grep -q "EL0: for each of 4 Acks; masked, it heard nothing" "$log"; then
            case "$knob" in
            late-take)
                grep -q "EL0: let go and bound again while taken: heard once" "$log" \
                    && grep -q "line 38 was taken before it was unbound: its end a drop alone" "$log" && ok=1 ;;
            late-read)
                grep -q "EL0: let go and bound again while taken: heard once" "$log" && ok=1 ;;
            pend-ungiven)
                grep -q "interrupt 40, which no line is, left pending: true" "$log" && ok=1 ;;
            esac
        fi
        if [ -z "$ok" ]; then
            grep -A1 "EL0: a line's\|STOP\|taken late\|unbound" "$log" | tail -6
            echo "  FAIL the line with $knob (status $status)"
            failed=1
            continue
        fi
        case "$knob" in
        late-take) echo "  ok a line taken while another core let it go ends with its drop alone, its old handler hearing nothing, and nothing stops" ;;
        late-read)
            if grep -q "taken late" "$log"; then
                echo "  ok a line taken late, after it was bound again elsewhere, ended whole for nobody: $(grep -c 'taken late' "$log") times"
            else
                echo "  note a line read late: HVF took it back when it was let go, so no core took it late; nothing stopped"
            fi ;;
        pend-ungiven) echo "  ok an interrupt that no line is, left pending at the boot, never came" ;;
        esac
    done
    if names "$TARGET/plain"; then
        echo "  FAIL the image that ships names the test's device of lines alone"
        failed=1
    else
        echo "  ok the image that ships has no device of lines alone"
    fi
else
    echo "  skipped a device of lines alone: this vaahana has no --uart2"
fi
exit $failed
