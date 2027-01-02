#!/bin/sh
# Boot Columen with its root task (columen/cells/root) in Vaahana's
# software machine and hold what it says against what it must say.
#
# Usage: sh scripts/columen-cells-smoke.sh
#   VAAHANA_BIN, VAAHANA_UEFI_X86   the emulator and its firmware
#                          (else found by scripts/lib/vaahana-env.sh)
#   COLUMEN_ACCEL=kvm      under KVM (default: soft)
#   COLUMEN_CELLS_DIR      where it builds (default /tmp/columen-cells)
#   COLUMEN_CELLS_SOURCE   another copy of columen/cells to build the
#                          root task from, for a planted fault; it
#                          stands where its paths to ../abi hold
#   COLUMEN_CELLS_TIMEOUT  how many seconds the boot may take (2400; the
#                          software machine takes about 450)
#   COLUMEN_CELLS_SWEPT_TIMEOUT  the same with the kernel that checks its
#                          whole state (4500)
#   COLUMEN_VAAHANA_EXTRA  words added to the emulator's command line
#   COLUMEN_CELLS_BOOTS    how many times the test image boots, one at a
#                          time (1; nine before a push)
#   COLUMEN_CELLS_LOG      where the serial port's lines go
#   COLUMEN_CELLS_KEEP     a directory for the test image, the maker of the
#                          volume and its checker (columen-cells-cuts.sh)
#   TESSERA_FSCK           Atrium's checker of volumes (else it is built)
#
# The kernel and the loader are the tree's, unchanged: a test image's
# kernel, the only one with a way for a program to say a line, and
# the loader built once more around it with the root task in place of
# the kernel's own test program. Not part of the regular Atrium build.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/gate.sh"
. "$ROOT/scripts/lib/vaahana-env.sh"
. "$ROOT/scripts/lib/columen-toolchain.sh"

# What the root task must say, each once, in this order: every line
# is a check of its own (columen/cells/root/src/tour.rs).
WANTED="begun seed
second-started clock second-sent second-heard second-held second-called second-asked late-gift-is-not-given second-faulted
gift-not-taken-is-not-given second-fault-is-its-own second-faults-read second-has-no-time
second-taken-down second-is-gone endpoint-still-there nobody-lost seed-is-its-own
memory-started memory-has-room memory-state no-more-than-there-is account-opened no-pages-without-a-space account-space
pages-come-nought limit-is-met pages-let-go chunk-is-the-cells nonsense-is-refused account-not-taken-is-not-there
account-closed accounts-come-and-go a-row-of-chunks-uses-no-reserve every-chunk-can-be-had a-row-of-calls-waits-for-no-period who-takes-nothing-holds-nobody-up two-cut-callers-wait-a-period moved-in-a-call-and-all-is-kept cell-with-an-account cell-has-pages pages-are-taken-from-it all-is-back
loader-started loader-has-room loader-state program-loaded loaded-cell-is-whole loaded-cells-fault-is-heard loaded-cell-ended
loaded-cell-has-pages ended-while-it-runs one-bit-changed-is-refused written-and-run-is-refused loaded-cells-come-and-go time-taken-in-the-middle
other-time-though-cut-short budget-changed-to-and-fro
three-cores-at-least scheduler-started scheduler-has-room scheduler-state time-is-given cell-on-a-given-time budget-is-kept time-is-changed time-is-taken time-is-free-again
cell-on-another-core ended-on-another-core times-outlast-the-scheduler scheduler-starts-again
cell-goes-on-with-another-time time-ends-with-the-cell who-shares-waits-for-the-root-task
goes-on-past-its-small-budget nobody-puts-itself-in-front quick-in-front-and-not-before only-who-is-chosen-is-in-front an-app-has-one-share
who-calls-two-servers-has-its-share who-calls-a-server-has-its-share who-calls-and-works-has-its-share who-starts-again-has-its-share who-breaks-off-pays-for-it
deadline-is-kept-beside-busy-ones a-late-one-is-seen
supervisor-started supervisor-has-room whoever-asks-is-served-by-the-next who-made-it-stop-is-let-go who-stops-each-time-is-given-up who-says-too-much-is-ended its-times-end-with-a-cell a-driver-has-its-device a-disk-is-read-and-written partitions-are-reached files-are-read files-are-changed a-program-comes-from-the-store frames-are-carried a-cell-says-at-whose-work-it-is
a-manager-is-told-what-there-is a-manager-is-told-who-was-cut-off a-manager-is-told-what-happened who-is-stopped-stays-down who-is-started-runs-anew who-asks-without-a-pause-waits
last-words-are-kept a-damaged-file-is-in-the-log who-says-too-much-pushes-out-its-own who-says-may-not-read log-starts-again
a-device-that-is-not-there-is-said a-device-goes-to-the-next-driver drivers-start-again-with-who-manages a-device-is-no-other-entrys a-disk-goes-on-in-another-epoch places-are-said-to-each-driver what-two-share-outlives-both frames-go-on-in-another-epoch slots-outlast-who-gave-them frames-outlast-their-driver files-outlast-their-disks-driver files-outlast-the-store a-device-that-strays-is-told-of
a-changed-file-never-runs a-file-that-is-not-there-is-said who-waits-for-its-program-is-seen a-program-comes-again-from-the-store
supervisor-stops supervisor-starts-again served-again let-go-again given-up-again ended-again times-end-again device-again disk-again partitions-again files-again changes-again program-again frames-again no-number-twice
another-plan-is-started each-lane-has-its-own-ports each-lane-has-its-own-packets a-neighbour-is-found a-flood-leaves-the-other-its-turn apps-ask-by-a-stack a-name-has-its-addresses lanes-go-on-over-another-driver another-filter-gives-the-same-ports apps-go-on-over-another-filter another-stack-is-begun-with-anew names-go-on-over-another-stack another-cell-for-names-is-asked-anew another-app-has-sockets-of-its-own nobody-notices-another-uplink another-in-a-lane-has-its-ports what-was-refused-is-in-the-log
all-it-started-is-ended
cells-outlast-the-loader ended-without-the-loader
cell-started cell-is-whole cell-ends cell-started-again cell-begins-afresh cell-ends-again
half-a-cell-leaves-nothing
frame-unmap frame-seal sealed-is-not-written table-unmap
no-table-no-map map-with-tables copy-owner mint no-second-badge move copy signal wait
wait-is-over a-copy-owns-nothing revoke revoked delete deleted
send-to-nobody reply-holds-nobody thread-space thread-root
thread-listens reserve-needs-time thread-reserve nobody-ran-on-it levels-up-to-the-most a-second-time time-has-a-number thread-registers thread-registers-read
thread-had-no-fault grant-bind interrupt-time domain-made
device-issued domain-table device-attached device-detached device-refused device-refused-address
handler-issued handler-bell handler-ack port-range port-read-back port-outside tour-taken-back every-method
every-trap"
COUNT=$(printf '%s\n' $WANTED | wc -l)
ACCEL="${COLUMEN_ACCEL:-soft}"
if [ "$ACCEL" = kvm ]; then MORE=28; else MORE=26; fi
gate_begin columen-cells-smoke $((COUNT + MORE))
case "$ACCEL" in
    kvm | soft) ;;
    *) gate_abort "COLUMEN_ACCEL is kvm or soft, not $ACCEL" ;;
esac
VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}" || gate_abort "no vaahana binary found (VAAHANA_BIN, VAAHANA_HOME)"
[ -x "$VAAHANA_BIN" ] || gate_abort "no vaahana binary at $VAAHANA_BIN"
VAAHANA_UEFI_X86="${VAAHANA_UEFI_X86:-$(vaahana_resolve_uefi vaahana-uefi-x86.fd)}" \
    || gate_abort "no vaahana-uefi-x86.fd found (VAAHANA_UEFI_X86, VAAHANA_UEFI_DIR)"
[ -f "$VAAHANA_UEFI_X86" ] || gate_abort "no firmware at $VAAHANA_UEFI_X86"

# A build directory of its own: the kernel's scripts have theirs and
# hold one run at a time to it.
export CARGO_TARGET_DIR="${COLUMEN_CELLS_DIR:-${TMPDIR:-/tmp}/columen-cells}"
SOURCE="${COLUMEN_CELLS_SOURCE:-$ROOT/columen/cells}"
LOG="${COLUMEN_CELLS_LOG:-${TMPDIR:-/tmp}/columen-cells-smoke.log}"
mkdir -p "$CARGO_TARGET_DIR"
LOCK="$CARGO_TARGET_DIR.lock"
mkdir "$LOCK" 2>/dev/null || gate_abort "another run holds $LOCK (remove it if none runs)"
RUN="$(mktemp -d "${TMPDIR:-/tmp}/columen-cells-smoke.XXXXXX")"
trap 'rm -rf "$RUN"; rmdir "$LOCK" 2>/dev/null' EXIT INT TERM

COLUMEN_IMAGE_DIR="$CARGO_TARGET_DIR" sh "$ROOT/scripts/columen-image.sh" --test-cells > /dev/null 2> "$RUN/image.log" \
    || { cat "$RUN/image.log" >&2; gate_abort "the kernel's test image did not build"; }
KERNEL="$CARGO_TARGET_DIR/columen-kernel-test-cells.inside"
[ -f "$KERNEL" ] || gate_abort "no kernel at $KERNEL"
# And one that asks of its whole state, as it runs, whether it is whole.
COLUMEN_IMAGE_DIR="$CARGO_TARGET_DIR" sh "$ROOT/scripts/columen-image.sh" --test-cells-sweep > /dev/null 2> "$RUN/image.log" \
    || { cat "$RUN/image.log" >&2; gate_abort "the checking kernel did not build"; }
SWEEPS="$CARGO_TARGET_DIR/columen-kernel-test-cells-sweep.inside"
[ -f "$SWEEPS" ] || gate_abort "no kernel at $SWEEPS"

cd "$RUN"
columen_toolchain || gate_abort "no toolchain"
root_task() { # features, where to
    # shellcheck disable=SC2086
    RUSTFLAGS="-D warnings -C relocation-model=static" \
        cargo build --quiet --release --locked --manifest-path "$SOURCE/Cargo.toml" \
        -p columen-root-task --target x86_64-unknown-none $1 >&2 \
        || gate_abort "the root task did not build ($1)"
    cp "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-root-task" "$2"
}
RUSTFLAGS="-D warnings -C relocation-model=static" \
    cargo build --quiet --release --locked --manifest-path "$SOURCE/Cargo.toml" \
    -p columen-memory -p columen-scheduler -p columen-log -p columen-devices -p columen-disk -p columen-net -p columen-filter -p columen-uplink -p columen-stack -p columen-names -p columen-tessera -p columen-fetch -p columen-parts -p columen-fat --target x86_64-unknown-none >&2 \
    || gate_abort "the root task's cells did not build"
# The first cell of the system's plan, and in the trial's too.
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-log" "$RUN/log"
export COLUMEN_CELL_LOG="$RUN/log"
# The probe has cells begun by the name of that file.
RUSTFLAGS="-D warnings -C relocation-model=static" \
    cargo build --quiet --release --locked --manifest-path "$SOURCE/Cargo.toml" \
    -p columen-probe --target x86_64-unknown-none >&2 \
    || gate_abort "the cells of the tests did not build"
# Whoever manages the devices: the root task holds its hash, and gives the
# device box to no cell of another file.
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-devices" "$RUN/devices"
export COLUMEN_CELL_DEVICES="$RUN/devices"
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-disk" "$RUN/disk"
export COLUMEN_CELL_DISK="$RUN/disk"
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-net" "$RUN/net"
export COLUMEN_CELL_NET="$RUN/net"
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-filter" "$RUN/filter"
export COLUMEN_CELL_FILTER="$RUN/filter"
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-uplink" "$RUN/uplink"
export COLUMEN_CELL_UPLINK="$RUN/uplink"
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-stack" "$RUN/stack"
export COLUMEN_CELL_STACK="$RUN/stack"
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-names" "$RUN/names"
export COLUMEN_CELL_NAMES="$RUN/names"
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-parts" "$RUN/parts"
export COLUMEN_CELL_PARTS="$RUN/parts"
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-fat" "$RUN/fat"
export COLUMEN_CELL_FAT="$RUN/fat"
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-tessera" "$RUN/store"
export COLUMEN_CELL_STORE="$RUN/store"
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-fetch" "$RUN/fetch"
export COLUMEN_CELL_FETCH="$RUN/fetch"
# A program that is on the volume and not in the image; the same and one
# byte, which there is another one, though nobody ever reads it: it would run;
# and the same and another byte, which is not there.
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-stored" "$RUN/stored"
{ cat "$RUN/stored"; printf 1; } > "$RUN/spoiled"
{ cat "$RUN/stored"; printf 2; } > "$RUN/absent"
export COLUMEN_CELL_STORED="$RUN/stored" COLUMEN_CELL_SPOILED="$RUN/spoiled" COLUMEN_CELL_ABSENT="$RUN/absent"
mkdir "$RUN/programs"
sha_of() { sha256sum "$1" | cut -d' ' -f1; }
cp "$RUN/stored" "$RUN/programs/$(sha_of "$RUN/stored")"
{ cat "$RUN/stored"; printf 3; } > "$RUN/programs/$(sha_of "$RUN/spoiled")"
RUSTFLAGS="-D warnings -C relocation-model=static" \
    cargo build --quiet --release --locked --manifest-path "$SOURCE/Cargo.toml" \
    -p columen-supervisor --target x86_64-unknown-none >&2 \
    || gate_abort "the supervisor did not build"
cp "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-probe" "$RUN/probe"
cp "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-memory" "$RUN/memory"
cp "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-scheduler" "$RUN/scheduler"
cp "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-supervisor" "$RUN/supervisor"
# Without its symbols: the trial starts it forty times, on a tenth of a
# core of a machine that is itself a program.
objcopy -S "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-trial" "$RUN/trial"
# The supervisor whose plan is the trial's: cells of one file.
COLUMEN_CELL_TRIAL="$RUN/trial" RUSTFLAGS="-D warnings -C relocation-model=static" \
    cargo build --quiet --release --locked --manifest-path "$SOURCE/Cargo.toml" \
    -p columen-supervisor --features trial --target x86_64-unknown-none >&2 \
    || gate_abort "the supervisor of the trial did not build"
cp "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-supervisor" "$RUN/supervisor-trial"
# And the one of its second part, whose cells share the network card.
COLUMEN_CELL_TRIAL="$RUN/trial" RUSTFLAGS="-D warnings -C relocation-model=static" \
    cargo build --quiet --release --locked --manifest-path "$SOURCE/Cargo.toml" \
    -p columen-supervisor --features trial-network --target x86_64-unknown-none >&2 \
    || gate_abort "the supervisor of the trial's second part did not build"
cp "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-supervisor" "$RUN/supervisor-network"
# The loader with a list of the probe, and of the probe with its first
# segment to be written and run (the byte the tour changes), and of the
# trial, the log, the device manager, the disk driver, the network driver, whoever shares the card out and whoever finds out its address, a network stack and who asks for names by one, whoever reads tables of partitions, FAT volumes, the store of files,
# whoever brings programs from there and the three of those; and the loader to run, whose list is of what the system's plan has:
# the log.
cp "$RUN/probe" "$RUN/both"
printf '\007' | dd of="$RUN/both" bs=1 seek=68 conv=notrunc 2>/dev/null
cells_loader() { # the files on its list, where to
    COLUMEN_LOADER_FILES="$1" RUSTFLAGS="-D warnings -C relocation-model=static" \
        cargo build --quiet --release --locked --manifest-path "$SOURCE/Cargo.toml" \
        -p columen-loader --target x86_64-unknown-none >&2 \
        || gate_abort "the cells' loader did not build"
    cp "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-loader" "$2"
}
cells_loader "$RUN/log" "$RUN/loader-to-run"
cells_loader "$RUN/probe:$RUN/both:$RUN/trial:$RUN/log:$RUN/devices:$RUN/disk:$RUN/net:$RUN/filter:$RUN/uplink:$RUN/stack:$RUN/names:$RUN/parts:$RUN/fat:$RUN/store:$RUN/fetch:$RUN/stored:$RUN/spoiled:$RUN/absent" "$RUN/loader"
bytes_of() { od -An -v -tx1 "$1" | tr -d ' \n'; }
listed() { # loader
    has=""
    for file in probe both trial log devices disk net filter uplink stack names parts fat store fetch stored spoiled absent; do
        bytes_of "$1" | grep -q "$(sha256sum "$RUN/$file" | cut -d' ' -f1)" && has="$has $file"
    done
    echo "$has"
}
check "the loader holds the hashes of its eighteen files, and the one to run that of the log alone" " probe both trial log devices disk net filter uplink stack names parts fat store fetch stored spoiled absent, log" \
    "$(listed "$RUN/loader"),$(listed "$RUN/loader-to-run")"
export COLUMEN_CELL_PROBE="$RUN/probe" COLUMEN_CELL_MEMORY="$RUN/memory" COLUMEN_CELL_LOADER="$RUN/loader-to-run" COLUMEN_CELL_SCHEDULER="$RUN/scheduler" COLUMEN_CELL_SUPERVISOR="$RUN/supervisor"
# The same root tasks with something in the memory manager's place that
# is late, says nothing, or stops.
for how in late silent stops; do
    COLUMEN_STAND_IN=$how RUSTFLAGS="-D warnings -C relocation-model=static" \
        cargo build --quiet --release --locked --manifest-path "$SOURCE/Cargo.toml" \
        -p columen-probe --bin columen-stand-in --target x86_64-unknown-none >&2 \
        || gate_abort "the stand-in did not build ($how)"
    cp "$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-stand-in" "$RUN/$how"
done
COLUMEN_CELL_MEMORY="$RUN/late" root_task "--features test-kernel" "$RUN/root-late"
COLUMEN_CELL_MEMORY="$RUN/silent" root_task "" "$RUN/root-silent"
COLUMEN_CELL_MEMORY="$RUN/stops" root_task "" "$RUN/root-stops"
root_task "" "$RUN/ordinary"
COLUMEN_CELL_LOADER="$RUN/loader" COLUMEN_CELL_SUPERVISOR="$RUN/supervisor-trial" COLUMEN_CELL_SUPERVISOR_NETWORK="$RUN/supervisor-network" \
    root_task "--features test-kernel" "$RUN/test"

# The trap instruction is in the trap page and nowhere in a program;
# the test kernel's trap number is in no root task to run.
calls() { objdump -d --no-show-raw-insn "$1" | grep -cE '[[:space:]]syscall[[:space:]]*$' || true; }
says() { od -An -v -tx1 "$1" | tr '\n' ' ' | tr -s ' ' | grep -c ' 01 00 57 7e ' || true; }
check "no program has a trap instruction of its own" 0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0 \
    "$(calls "$RUN/ordinary"),$(calls "$RUN/test"),$(calls "$RUN/probe"),$(calls "$RUN/memory"),$(calls "$RUN/loader"),$(calls "$RUN/scheduler"),$(calls "$RUN/supervisor"),$(calls "$RUN/trial"),$(calls "$RUN/log"),$(calls "$RUN/devices"),$(calls "$RUN/disk"),$(calls "$RUN/net"),$(calls "$RUN/store"),$(calls "$RUN/fetch"),$(calls "$RUN/stored"),$(calls "$RUN/parts"),$(calls "$RUN/fat"),$(calls "$RUN/filter"),$(calls "$RUN/uplink"),$(calls "$RUN/stack"),$(calls "$RUN/names"),$(calls "$RUN/supervisor-network")"
check "the root task to run cannot say a line, and the one here can" 0,1 "$(says "$RUN/ordinary"),$(says "$RUN/test")"
# Whoever could write there could move a device's registers over another's.
check "what is written to a device's configuration space is written in one place" "devices/src/writes.rs" \
    "$(cd "$ROOT/columen/cells" && grep -rlE '\.write(_command)?\((self|segment|at)' --include=*.rs devices/src | grep -v tests | tr '\n' ' ' | sed 's/ $//')"
check "no part of it is both written and run" 0 \
    "$(readelf -lW "$RUN/ordinary" "$RUN/test" "$RUN/probe" "$RUN/memory" "$RUN/loader" "$RUN/scheduler" "$RUN/supervisor" "$RUN/trial" "$RUN/log" "$RUN/devices" "$RUN/disk" "$RUN/net" "$RUN/store" "$RUN/fetch" "$RUN/stored" "$RUN/parts" "$RUN/fat" "$RUN/filter" "$RUN/uplink" "$RUN/stack" "$RUN/names" "$RUN/supervisor-network" | awk '$1 == "LOAD"' | grep -cE ' RWE ' || true)"

loader() { # root task, where to, kernel
    RUSTFLAGS="-D warnings" COLUMEN_KERNEL="${3:-$KERNEL}" COLUMEN_ROOT="$1" \
        cargo build --quiet --release --manifest-path "$ROOT/columen/image/Cargo.toml" \
        -p columen-image-boot-x86_64 --target x86_64-unknown-uefi >&2 \
        || gate_abort "the loader did not build"
    cp "$CARGO_TARGET_DIR/x86_64-unknown-uefi/release/columen-boot.efi" "$2"
}
loader "$RUN/ordinary" "$RUN/ordinary.efi"
loader "$RUN/test" "$RUN/test.efi"
for how in late silent stops; do loader "$RUN/root-$how" "$RUN/$how.efi"; done
loader "$RUN/test" "$RUN/swept.efi" "$SWEEPS"
# The loader's build wrote down what it took in.
held=0
for pair in "$KERNEL $RUN/test.efi" "$RUN/test $RUN/test.efi" "$KERNEL $RUN/ordinary.efi" "$RUN/ordinary $RUN/ordinary.efi"; do
    sum=$(sha256sum "${pair% *}" | cut -d' ' -f1)
    [ "${#sum}" = 64 ] && grep -a -q "$sum" "${pair#* }" && held=$((held + 1))
done
check "each loader holds this kernel and its root task" 4 "$held"
# Every byte of it, one after the other, as those of the others are there.
inside() { python3 -c 'import sys; print(int(open(sys.argv[1], "rb").read() in open(sys.argv[2], "rb").read()))' "$1" "$RUN/test.efi"; }
check "the program from the store is not in the image, and who brings it is" 0,1 "$(inside "$RUN/stored"),$(inside "$RUN/fetch")"

# A volume of files, by the C code that Atrium writes them with.
sh "$SOURCE/tessera/volume/build.sh" "$RUN/volume-maker" && \
    python3 "$ROOT/scripts/columen-cells-volume.py" make "$RUN/volume-maker" "$RUN/volume" \
    || gate_abort "the volume of files was not made"
# And Atrium's own checker, for what the cells leave there.
if [ -z "${TESSERA_FSCK:-}" ]; then
    cargo build --quiet --release --manifest-path "$ROOT/atrium-tessera/rs/tessera-tools/Cargo.toml" --bin tessera-fsck >&2 \
        || gate_abort "the checker of volumes did not build"
    TESSERA_FSCK="$CARGO_TARGET_DIR/release/tessera-fsck"
fi
[ -x "$TESSERA_FSCK" ] || gate_abort "no checker of volumes at $TESSERA_FSCK"
if [ -n "${COLUMEN_CELLS_KEEP:-}" ]; then
    mkdir -p "$COLUMEN_CELLS_KEEP"
    cp -R "$RUN/test.efi" "$RUN/volume-maker" "$RUN/programs" "$TESSERA_FSCK" "$COLUMEN_CELLS_KEEP/"
fi
# Whether the volume of a boot is whole and as its cells say: all the rounds
# of changes that the changer had an answer for are there, and nothing else is
# other than it was made.
kept() { # log
    told=$(sed -n 's/^COLUMEN-TEST root changed \([0-9a-f]*\)$/\1/p' "$1" | tail -1)
    there=$(python3 "$ROOT/scripts/columen-cells-volume.py" look "$RUN/volume-maker" "$1.volume" "$TESSERA_FSCK" 2>&1) \
        || { echo "$there"; return; }
    rounds=$(echo "$there" | sed -n 's/^good after \([0-9]*\) rounds$/\1/p')
    if [ -n "$told" ] && [ -n "$rounds" ] && [ $((0x$told)) -gt 0 ] && [ "$rounds" -ge $((0x$told)) ]; then
        echo whole
    else
        echo "told of ${told:-none}, $there"
    fi
}

# Boot a loader for so many seconds at most; the serial port's lines
# go to a file, the way the run ended beside it, and beside that three disks
# made for this boot alone, as they are afterwards, and what the peer saw at
# the other end of the network cable.
boot() { # loader, seconds, lines
    code=0
    python3 "$ROOT/scripts/columen-cells-disk.py" make "$3.disk"
    python3 "$ROOT/scripts/columen-cells-parts.py" make "$3.parts"
    cp --sparse=always "$RUN/volume" "$3.volume"
    rm -f "$3.ports" "$3.peer"
    python3 "$ROOT/scripts/columen-cells-peer.py" "$3.ports" "$3.peer" &
    peer=$!
    for _ in $(seq 100); do [ -e "$3.ports" ] && break; sleep 0.1; done
    read -r card_port peer_port < "$3.ports" || gate_abort "there is no peer for the network"
    timeout $(($2 + 10)) "$VAAHANA_BIN" x86-sys --accel "$ACCEL" --firmware "$VAAHANA_UEFI_X86" \
        --pci --smp 3 --mem "${COLUMEN_CELLS_MEM:-768M}" --serial stdio --esp "$1" --disk "$3.disk" --disk "$3.volume" --disk "$3.parts" --nic "socket:local=127.0.0.1:$card_port,peer=127.0.0.1:$peer_port,mac=02:43:4f:4c:00:01" --exit-port ${COLUMEN_VAAHANA_EXTRA:-} --no-reboot \
        --timeout "$2" --cpu=max,-la57 --amd-iommu=pins --edu dma_mask=0xffffffff \
        < /dev/null > "$3.raw" 2>&1 || code=$?
    tr -d '\r' < "$3.raw" | sed 's/\x1b\[[0-9;?=]*[a-zA-Z]//g' > "$3"
    echo "$code" > "$3.code"
    kill "$peer"
    wait "$peer" || true
}
# How many tries the two cut callers took, and how many of them had a
# second wait of under a period and a quarter.
cut_waits() { # log
    tries=0
    short=0
    while read -r second period; do
        [ -n "$second" ] || continue
        tries=$((tries + 1))
        if [ $((0x$second * 4)) -lt $((0x$period * 5)) ]; then short=$((short + 1)); fi
    done << LINES
$(sed -n 's/^COLUMEN-TEST root cut waits [0-9a-f]* \([0-9a-f]*\) of \([0-9a-f]*\)$/\1 \2/p' "$1")
LINES
    echo "$tries,$short"
}
# How many of the tries gave a cell the quarter of the core it has, by the
# kernel's count.
quarters() { # log
    whole=0
    while read -r part; do
        [ -n "$part" ] || continue
        if [ $((0x$part)) -ge 200 ] && [ $((0x$part)) -lt 270 ]; then whole=$((whole + 1)); fi
    done << LINES
$(sed -n 's/^COLUMEN-TEST root away [0-9a-f]* \([0-9a-f]*\) of 3e8$/\1/p' "$1")
LINES
    echo "$whole"
}
IN_PARTS="written 2249-2251,71881-71883; neither none; 0 bytes more; volumes are good and went on"
# One after the other: the first is judged by its times too.
boot "$RUN/test.efi" "${COLUMEN_CELLS_TIMEOUT:-2400}" "$RUN/test.log"
boot "$RUN/ordinary.efi" 10 "$RUN/ordinary.log"
code=$(cat "$RUN/test.log.code")
cp "$RUN/test.log" "$LOG"
cp "$RUN/ordinary.log" "$LOG.ordinary"
grep -a '^COLUMEN-TEST root' "$LOG" || true

check "the run ended through the exit port, the root task gone from its core" 33 "$code"
for name in $WANTED; do
    check "$name" 1 "$(grep -a -c "^COLUMEN-TEST root $name ok\$" "$LOG" || true)"
done
# Nothing it said failed, nothing was said that is not in the list,
# and what was said came in the list's order.
check "nothing failed" "0,1" \
    "$(grep -a -c '^COLUMEN-TEST root .* FAILED' "$LOG" || true),$(grep -a -c '^COLUMEN-TEST root failed 0$' "$LOG" || true)"
printf '%s\n' $WANTED > "$RUN/wanted"
sed -n 's/^COLUMEN-TEST root \([a-z-]*\) ok$/\1/p' "$LOG" > "$RUN/said"
if cmp -s "$RUN/wanted" "$RUN/said"; then ok "the lines came in order, and no others"; else bad "the lines are not the list's: $(diff "$RUN/wanted" "$RUN/said" | grep '^[<>]' | head -3 | tr '\n' ' ')"; fi
# The boot does not know what it runs on and allows a few tries, for a
# call that ran long in the software machine. A processor needs one.
if [ "$ACCEL" = kvm ]; then
    check "the second of two cut callers waits for one period, at the first try" 1,1 "$(cut_waits "$LOG")"
    # The boot is content with one whole quarter in three tries, since the
    # software machine can take time away. Here none may be lost.
    check "a cell whose time was changed by cut calls has a whole quarter, three times of three" 3 "$(quarters "$LOG")"
    # The boot makes these again when the host took time away.
    check "nobody waits for one that takes nothing, and an app has one share, at the first try" 1,1 \
        "$(grep -a -c '^COLUMEN-TEST root hog ' "$LOG" || true),$(grep -a -c '^COLUMEN-TEST root by app' "$LOG" || true)"
fi
# The sectors that the boot's cell writes once, one for each of the three
# epochs, and the last; and every other as it was made.
check "on the disk is what was written, and nothing else" "written 100-102,201-203,2047; neither none; 0 bytes more" \
    "$(python3 "$ROOT/scripts/columen-cells-disk.py" look "$RUN/test.log.disk")"
# In each of the two partitions the sector of each epoch, and the tables as
# they were; and what was changed on the two volumes is there.
check "on the disk with partitions is what was written, and nothing else" "$IN_PARTS" \
    "$(python3 "$ROOT/scripts/columen-cells-parts.py" look "$RUN/test.log.parts")"
# What the checks below judge, as it is gone with the rest at the end.
sed 's/^/  the peer: /' "$RUN/test.log.peer" || true
# The peer had each frame as the cell wrote it, the longest and the shortest
# that say what they are among them.
check "the peer at the other end of the cable had whole frames, and no others" 1 \
    "$(grep -c '^asked [0-9][0-9][0-9]*; wrong 0; lengths 24-1518$' "$RUN/test.log.peer" || true)"
# And each packet of the two lanes, and none that no lane may send.
check "the peer had whole packets of the lanes, and nothing that was refused" 1 \
    "$(grep -c '^packets [0-9][0-9][0-9]*; odd 0; taken [0-9][0-9]*$' "$RUN/test.log.peer" || true)"
# So are those that came of the apps' datagrams, by both stacks.
check "the peer had echoes to answer, and was asked where nobody is" 1 \
    "$(grep -c '^echoes [0-9][0-9]*; closed [0-9][0-9]*$' "$RUN/test.log.peer" || true)"
# The questions for names had large letters drawn by chance, and the word that
# was given for the next one came back.
check "the peer was asked for names as it has to be" 1 \
    "$(grep -c '^names [1-9][0-9][0-9]*; words [1-9][0-9]*; large [1-9][0-9]*$' "$RUN/test.log.peer" || true)"
# It gave the address, was asked for it again by the next instance and for
# longer by each, was told whose the address is when it asked, and was asked
# who is there. Nothing else came of these.
check "the peer gave an address, which was kept, and nobody asked for what may not be" 1 \
    "$(grep -c '^given [1-9][0-9]*; again [1-9][0-9]*; longer [1-9][0-9]*; ours [1-9][0-9]*; who [1-9][0-9]*; strange 0$' "$RUN/test.log.peer" || true)"
# The third line of these is of who tidies up, and its last number the least
# room that was ever seen free: near nought the writers were close to waiting.
least=$(sed -n 's/^COLUMEN-TEST root files \(.*\)$/\1/p' "$RUN/test.log" | sed -n '3s/.* //p')
echo "the least room on the volume was $((0x${least:-0} / 1024)) KiB"
check "the volume of files is good, with every change that was answered and no other" whole "$(kept "$RUN/test.log")"
check "what the short path takes for granted was so at every call" 1 \
    "$(grep -a -c "^columen: TEST short path: no: the kernel's own 0\$" "$LOG" || true)"
check "the kernel found nothing wrong" 0 "$(grep -a -c '^columen.*\(STOP\|PANIC\|is stopped by\)' "$LOG" || true)"
# A miss of a deadline can be a pause of the machine, and the boot tries
# again. One boot of a run may do so in the software machine, and none
# on a processor. The last of the lines is of the check after it.
# So is one that was quick though it was not in front: noise shows in one
# boot, and a level that somebody has who should not in several.
BOOTS="${COLUMEN_CELLS_BOOTS:-1}"
clean=0
strayed=0
again=0
boot_no=1
while [ "$boot_no" -le "$BOOTS" ]; do
    [ "$boot_no" -eq 1 ] || boot "$RUN/test.efi" "${COLUMEN_CELLS_TIMEOUT:-2400}" "$RUN/test.log"
    cp "$RUN/test.log" "$LOG.$boot_no"
    paced=$(grep -a -c '^COLUMEN-TEST root paced ' "$RUN/test.log" || true)
    if [ "$paced" -ge 2 ] && grep -a -q '^COLUMEN-TEST root failed 0$' "$RUN/test.log" \
        && python3 "$ROOT/scripts/columen-cells-disk.py" look "$RUN/test.log.disk" | grep -q '^written 100-102,201-203,2047; neither none;' \
        && [ "$(python3 "$ROOT/scripts/columen-cells-parts.py" look "$RUN/test.log.parts" 2> /dev/null)" = "$IN_PARTS" ] \
        && [ "$(kept "$RUN/test.log")" = whole ] \
        && [ "$(grep -c 'wrong 0; lengths\|odd 0; taken\|strange 0$' "$RUN/test.log.peer")" = 3 ] \
        && [ "$(cat "$RUN/test.log.code")" = 33 ]; then clean=$((clean + 1)); fi
    if [ "$paced" -gt 2 ]; then again=$((again + 1)); fi
    if ! grep -a -q '^COLUMEN-TEST root chosen strays 0 of ' "$RUN/test.log"; then strayed=$((strayed + 1)); fi
    boot_no=$((boot_no + 1))
done
if [ "$ACCEL" = kvm ]; then allowed=0; else allowed=1; fi
if [ "$clean" -eq "$BOOTS" ] && [ "$again" -le "$allowed" ]; then
    ok "each of $BOOTS boots is clean, and $again tried a deadline again (at most $allowed)"
else
    bad "$clean of $BOOTS boots are clean, and $again tried a deadline again (at most $allowed)"
fi
if [ "$strayed" -le "$allowed" ]; then
    ok "in $strayed of $BOOTS boots somebody was quick who was not in front (at most $allowed)"
else
    bad "in $strayed of $BOOTS boots somebody was quick who was not in front (at most $allowed)"
fi
# The root task to run starts its four cells, and waits. It has no way to
# say so: were it to give up, its fault would stop the machine, and
# were it to leave its core, the run would end through the exit port.
trouble='^columen.*\(STOP\|PANIC\|is stopped by\|left the core\)'
check "the root task to run, with nobody to serve, waits" 124,1,0 \
    "$(cat "$RUN/ordinary.log.code"),$(grep -a -c '^columen: leaving for the first program' "$LOG.ordinary" || true),$(grep -a -c "$trouble" "$LOG.ordinary" || true)"
# It has five seconds to say that it is ready, and the root task does
# not go on without it.
# One after another: Vaahana lets one machine have a network address.
for how in late silent stops; do boot "$RUN/$how.efi" 12 "$RUN/$how.log"; done
# The kernel that checks itself takes its time over it, so of this run
# only the kernel is asked: that it went to its end, and that every
# sweep on the way and the last one found the state whole.
boot "$RUN/swept.efi" "${COLUMEN_CELLS_SWEPT_TIMEOUT:-4500}" "$RUN/swept.log"
cp "$RUN/swept.log" "$LOG.swept"
grep -a '^columen: TEST the state was swept' "$RUN/swept.log" || true
swept=$(sed -n 's/^columen: TEST the state was swept \([0-9]*\) times and is whole: .*/\1/p' "$RUN/swept.log")
check "with a kernel that checks its whole state the run ends as well, and no sweep finds a fault" 33,0,0 \
    "$(cat "$RUN/swept.log.code"),$(grep -a -c '^columen: the sweep found' "$RUN/swept.log" || true),$(grep -a -c '^columen.*\(STOP\|PANIC\|is stopped by\)' "$RUN/swept.log" || true)"
check "it was swept more than a thousand times" 1 "$([ "${swept:-0}" -gt 1000 ] && echo 1 || echo 0)"
cp "$RUN/silent.log" "$LOG.silent"
cp "$RUN/stops.log" "$LOG.stops"
says_that() { grep -a -c "$2" "$RUN/$1.log" || true; }
check "a memory manager that needs four and a half seconds is waited for" 1 "$(says_that late '^COLUMEN-TEST root memory-started ok$')"
# The root task's step and error are the registers the kernel writes
# down: 2, the start, and TimedOut; 3, serving, and PeerGone.
stopped() { # which
    says_that "$1" "^columen: STOP the first program's fault, and nobody to hear of it"
    sed -n 's/^columen:   *rax .* rsi \(0x[0-9a-f]*\) rdi \(0x[0-9a-f]*\).*/\2 \1/p' "$RUN/$1.log"
}
check "one that says nothing is not: the machine stops, and says that time ran out" "1 0x2 0x13" "$(stopped silent | tr '\n' ' ' | sed 's/ $//')"
check "when it stops, the machine stops, and says that it is gone" "1 0x3 0x16" "$(stopped stops | tr '\n' ' ' | sed 's/ $//')"
gate_end
