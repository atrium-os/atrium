#!/bin/sh
# Measure how long the longest steps of Columen's memory manager, loader
# and scheduler take: boot a root task that is built for it
# (columen/cells/root/src/measure.rs) and say what it says in
# microseconds. What the servers' reserves are set from.
#
# Usage: sh scripts/columen-cells-measure.sh build IMAGE
#            build it, with nothing booted
#        sh scripts/columen-cells-measure.sh build-loads IMAGE
#            build the root task that runs the loads instead
#            (columen/cells/root/src/loads.rs), for
#            scripts/columen-cells-loads.sh
#        sh scripts/columen-cells-measure.sh build-free IMAGE
#            build the root task that runs cells which do as they like
#            (columen/cells/root/src/free.rs), on the kernel that checks
#            its whole state, for scripts/columen-cells-free.sh
#        sh scripts/columen-cells-measure.sh run IMAGE [BOOTS]
#            boot it, one after the other (3), and say the numbers
#   VAAHANA_BIN, VAAHANA_UEFI_X86   the emulator and its firmware
#                          (else found by scripts/lib/vaahana-env.sh)
#   COLUMEN_ACCEL=kvm      under KVM (default: soft). A time of the
#                          software machine is not one of a processor.
#   COLUMEN_LOADS_MILLIS   build loads that run so many milliseconds each,
#                          a multiple of 200: to try them, not to measure
#   COLUMEN_MEASURE_ARGS   more for Vaahana, as --mem-prealloc
#   COLUMEN_CELLS_DIR      where it builds (default /tmp/columen-cells)
#   COLUMEN_CELLS_LOG      where the lines go, a file for each boot
#                          (default /tmp/columen-cells-measure)
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
. "$ROOT/scripts/lib/vaahana-env.sh"
. "$ROOT/scripts/lib/columen-toolchain.sh"

no() { echo "columen-cells-measure: $*" >&2; exit 1; }
[ $# -ge 2 ] || no "build IMAGE, build-loads IMAGE, build-free IMAGE, or run IMAGE [BOOTS]"
case "$2" in /*) IMAGE="$2" ;; *) IMAGE="$PWD/$2" ;; esac

build() { # what the root task is to do
    export CARGO_TARGET_DIR="${COLUMEN_CELLS_DIR:-${TMPDIR:-/tmp}/columen-cells}"
    mkdir -p "$CARGO_TARGET_DIR"
    LOCK="$CARGO_TARGET_DIR.lock"
    mkdir "$LOCK" 2>/dev/null || no "another run holds $LOCK (remove it if none runs)"
    RUN="$(mktemp -d "${TMPDIR:-/tmp}/columen-cells-measure.XXXXXX")"
    trap 'rm -rf "$RUN"; rmdir "$LOCK" 2>/dev/null' EXIT INT TERM
    KIND=test-cells
    [ "$1" != free ] || KIND="${COLUMEN_FREE_KERNEL:-test-cells-sweep}"
    COLUMEN_IMAGE_DIR="$CARGO_TARGET_DIR" sh "$ROOT/scripts/columen-image.sh" "--$KIND" > "$RUN/image.log" 2>&1 \
        || { cat "$RUN/image.log" >&2; no "the kernel's test image did not build"; }
    cd "$RUN"
    columen_toolchain || no "no toolchain"
    BARE="$CARGO_TARGET_DIR/x86_64-unknown-none/release"
    cells() { # what cargo is told
        RUSTFLAGS="-D warnings -C relocation-model=static" \
            cargo build --quiet --release --locked --manifest-path "$ROOT/columen/cells/Cargo.toml" \
            --target x86_64-unknown-none "$@"
    }
    # The program that the loader starts, and what the root task does with it.
    if [ "$1" = loads ]; then
        cells -p columen-loads --bin columen-loads
        cp "$BARE/columen-loads" "$RUN/started"
    elif [ "$1" = free ]; then
        cells -p columen-probe --bin columen-free
        cp "$BARE/columen-free" "$RUN/started"
    else
        COLUMEN_STAND_IN=large cells -p columen-probe --bin columen-stand-in
        cp "$BARE/columen-stand-in" "$RUN/started"
        [ "$(wc -c < "$RUN/started")" -gt 600000 ] || no "the large program is not large"
    fi
    cells -p columen-memory -p columen-scheduler -p columen-log --bin columen-memory --bin columen-scheduler --bin columen-log
    cp "$BARE/columen-log" "$RUN/log"
    COLUMEN_CELL_LOG="$RUN/log" cells -p columen-supervisor --bin columen-supervisor
    COLUMEN_LOADER_FILES="$RUN/started" cells -p columen-loader
    for cell in memory scheduler supervisor loader; do cp "$BARE/columen-$cell" "$RUN/$cell"; done
    COLUMEN_CELL_PROBE="$RUN/started" COLUMEN_CELL_MEMORY="$RUN/memory" COLUMEN_CELL_LOADER="$RUN/loader" \
        COLUMEN_CELL_SCHEDULER="$RUN/scheduler" COLUMEN_CELL_SUPERVISOR="$RUN/supervisor" cells -p columen-root-task --features "$1"
    cp "$BARE/columen-root-task" "$RUN/root"
    RUSTFLAGS="-D warnings" COLUMEN_KERNEL="$CARGO_TARGET_DIR/columen-kernel-$KIND.inside" COLUMEN_ROOT="$RUN/root" \
        cargo build --quiet --release --manifest-path "$ROOT/columen/image/Cargo.toml" \
        -p columen-image-boot-x86_64 --target x86_64-unknown-uefi
    cp "$CARGO_TARGET_DIR/x86_64-unknown-uefi/release/columen-boot.efi" "$IMAGE"
    sha256sum "$IMAGE"
}

run() {
    ACCEL="${COLUMEN_ACCEL:-soft}"
    case "$ACCEL" in kvm | soft) ;; *) no "COLUMEN_ACCEL is kvm or soft, not $ACCEL" ;; esac
    VAAHANA_BIN="${VAAHANA_BIN:-$(vaahana_resolve_bin)}" || no "no vaahana binary (VAAHANA_BIN)"
    VAAHANA_UEFI_X86="${VAAHANA_UEFI_X86:-$(vaahana_resolve_uefi vaahana-uefi-x86.fd)}" \
        || no "no vaahana-uefi-x86.fd (VAAHANA_UEFI_X86)"
    [ -f "$IMAGE" ] || no "no image at $IMAGE"
    LOG="${COLUMEN_CELLS_LOG:-${TMPDIR:-/tmp}/columen-cells-measure}"
    echo "under $ACCEL: microseconds of the longest call of a kind in a round, of 21 rounds"
    bad=0
    n=0
    while [ "$n" -lt "$1" ]; do
        n=$((n + 1))
        # shellcheck disable=SC2086
        timeout 70 "$VAAHANA_BIN" x86-sys --accel "$ACCEL" --firmware "$VAAHANA_UEFI_X86" \
            --pci --smp 3 --mem 768M --serial stdio --esp "$IMAGE" --exit-port --no-reboot \
            --timeout 60 --cpu=max,-la57 --amd-iommu=pins ${COLUMEN_MEASURE_ARGS:-} \
            < /dev/null > "$LOG.$n.raw" 2>&1 || true
        tr -d '\r' < "$LOG.$n.raw" | sed 's/\x1b\[[0-9;?=]*[a-zA-Z]//g' > "$LOG.$n"
        echo "boot $n: least, middle, most ($LOG.$n)"
        rate=0
        while read -r name one two three; do
            if [ "$name" = rate ]; then rate=$((0x$one)); continue; fi
            [ "$rate" -gt 0 ] || no "no rate before the numbers"
            printf '  %-18s' "$name"
            for counts in "$one" "$two" "$three"; do
                tenths=$((0x$counts * 1000 / (rate / 10000)))
                printf '%9d.%d' $((tenths / 10)) $((tenths % 10))
            done
            echo
        done <<EOF
$(sed -n 's/^COLUMEN-TEST took //p' "$LOG.$n")
EOF
        if [ "$(grep -c '^COLUMEN-TEST measured$' "$LOG.$n")" != 1 ]; then
            bad=1
            echo "  boot $n was not measured to the end: $(grep -a 'not run\|STOP\|PANIC' "$LOG.$n" | head -2 | tr '\n' ' ')"
        fi
    done
    return "$bad"
}

case "$1" in
    build) build measure ;;
    build-loads) build loads ;;
    build-free) build free ;;
    run) run "${3:-3}" ;;
    *) no "build IMAGE, build-loads IMAGE, build-free IMAGE, or run IMAGE [BOOTS]" ;;
esac
