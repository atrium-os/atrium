#!/bin/sh
# Build Columen's images for x86-64: the kernel, then the UEFI loader
# with the kernel inside it. Prints the loader's path.
#
# Usage: sh scripts/columen-image.sh [--smoke | --smoke-undefined | --smoke-overflow]
#   --smoke  a build for an emulator that translates instructions: it
#            runs without the processor features such an emulator
#            lacks, says so on the serial port, and ends the run
#            through the emulator's exit port. Never a kernel to run.
#   --smoke-undefined, --smoke-overflow
#            smoke builds that after the boot make a fault of the
#            kernel's on purpose: an instruction that is none, a
#            stack that runs over. Each must stop and say where.
#
# Not part of the regular Atrium build. Needs the Rust targets
# x86_64-unknown-none and x86_64-unknown-uefi for the toolchain that
# is the default outside the tree (rustup target add ...). Runs Cargo
# from a clean directory, like columen-check.sh.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FEATURES=""
LOADER_FEATURES=""
NAME=""
for arg in "$@"; do
    case "$arg" in
        --smoke | --smoke-undefined | --smoke-overflow)
            FEATURES="--features ${arg#--}"
            LOADER_FEATURES="--features smoke"
            NAME="${arg#--}"
            ;;
        *) echo "usage: sh scripts/columen-image.sh [--smoke | --smoke-undefined | --smoke-overflow]" >&2; exit 2 ;;
    esac
done

MANIFEST="$ROOT/columen/image/Cargo.toml"
WORK="$(mktemp -d "${TMPDIR:-/tmp}/columen-image.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT INT TERM
export CARGO_TARGET_DIR="${COLUMEN_IMAGE_DIR:-${TMPDIR:-/tmp}/columen-image}"
cd "$WORK"

# The kernel is linked for fixed addresses (kernel.ld). The prologue
# stays at the entry of every function: see columen-check.sh.
# shellcheck disable=SC2086
RUSTFLAGS="-D warnings -C relocation-model=static -C llvm-args=-enable-shrink-wrap=false" \
    cargo build --quiet --release --manifest-path "$MANIFEST" \
    -p columen-image-kernel-x86_64 --target x86_64-unknown-none $FEATURES >&2
KERNEL="$CARGO_TARGET_DIR/x86_64-unknown-none/release/columen-kernel"
[ -f "$KERNEL" ] || { echo "no kernel image at $KERNEL" >&2; exit 1; }
# A smoke image says so in its own words, and no other image has
# them: a kernel that runs without features must not be taken for
# the kernel.
marked=$(grep -a -c 'SMOKE IMAGE, for an emulator only' "$KERNEL" || true)
if [ -n "$FEATURES" ] && [ "$marked" = 0 ]; then
    echo "the smoke image does not say what it is" >&2; exit 1
fi
if [ -z "$FEATURES" ] && [ "$marked" != 0 ]; then
    echo "the kernel image at $KERNEL is a smoke image" >&2; exit 1
fi

# The loader takes the kernel in from a copy made now, under a name
# of its build's own. Cargo may give back an older build of the
# kernel with its older time, and would then not see that the loader
# holds another: the loader must never hold a kernel other than the
# one just looked at.
INSIDE="$CARGO_TARGET_DIR/columen-kernel${NAME:+-$NAME}.inside"
cp "$KERNEL" "$INSIDE"
KERNEL="$INSIDE"
# shellcheck disable=SC2086
RUSTFLAGS="-D warnings" COLUMEN_KERNEL="$KERNEL" cargo build --quiet --release --manifest-path "$MANIFEST" \
    -p columen-image-boot-x86_64 --target x86_64-unknown-uefi $LOADER_FEATURES >&2
LOADER="$CARGO_TARGET_DIR/x86_64-unknown-uefi/release/columen-boot.efi"
[ -f "$LOADER" ] || { echo "no loader at $LOADER" >&2; exit 1; }
# The kernel inside the loader is the one that was looked at.
inside=$(grep -a -c 'SMOKE IMAGE, for an emulator only' "$LOADER" || true)
if [ "$inside" != "$marked" ]; then
    echo "the loader at $LOADER does not hold the kernel that was built" >&2; exit 1
fi
if [ -n "$FEATURES" ]; then
    # Under its own name, so that it is never the file a boot disk gets.
    SMOKE="$(dirname "$LOADER")/columen-boot-$NAME.efi"
    rm -f "$SMOKE"
    mv "$LOADER" "$SMOKE"
    LOADER="$SMOKE"
fi
echo "$LOADER"
