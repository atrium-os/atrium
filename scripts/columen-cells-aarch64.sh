#!/bin/sh
# Columen's cells built for arm64 (docs/spec/columen-arm64.md §7): each
# crate of columen/cells built on its own for
# aarch64-unknown-none-softfloat, and what breaks said, crate by crate,
# with its first error. A report only: it fails nothing, since most of
# what breaks is the cells' own to fix (their thread's), and says what
# still names x86-64.
#
#   sh scripts/columen-cells-aarch64.sh
#
# Builds from a clean directory, as columen-image.sh does, so the tree's
# Cargo configuration (which builds std) does not apply.
set -u

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TOOLCHAIN=$(sed -n 's/^channel = "\(.*\)"/\1/p' "$ROOT/rust-toolchain.toml")
WORK=${COLUMEN_CELLS_ARM_WORK:-$(mktemp -d)}
[ -n "${COLUMEN_CELLS_ARM_WORK:-}" ] || trap 'rm -rf "$WORK"' EXIT
TARGET=${COLUMEN_TARGET_DIR:-$WORK/target}
mkdir -p "$WORK" && cd "$WORK" || exit 2
MANIFEST="$ROOT/columen/cells/Cargo.toml"
# Crates that are the host's tools, std and all, and no cell.
HOST="columen-small"

# What of a crate is a cell's, where some of it is the host's: the
# loads cell, without its report (a host tool).
only() {
    case "$1" in
    columen-loads) echo "--lib --bin columen-loads" ;;
    esac
}

built=0
broke=0
# The log cell first: the supervisor's program carries it
# (`COLUMEN_CELL_LOG`), and the library, which the cells are built with,
# takes in no file.
LOG_CELL="$TARGET/aarch64-unknown-none-softfloat/release/columen-log"
crates=$(for toml in "$ROOT"/columen/cells/*/Cargo.toml; do
    sed -n 's/^name = "\(.*\)"/\1/p' "$toml" | head -1
done | sort | awk '$0 == "columen-log" { print; next } { rest = rest $0 "\n" } END { printf "%s", rest }')
for crate in $crates; do
    case " $HOST " in *" $crate "*)
        echo "  host  $crate: the host's, not a cell"
        continue ;;
    esac
    log="$WORK/$crate.log"
    if [ -f "$LOG_CELL" ]; then
        COLUMEN_CELL_LOG="$LOG_CELL"
        export COLUMEN_CELL_LOG
    fi
    if COLUMEN_LOADER_FILES= RUSTFLAGS="-C relocation-model=static" CARGO_TARGET_DIR="$TARGET" \
        cargo "+$TOOLCHAIN" build --quiet --release --locked --manifest-path "$MANIFEST" \
        -p "$crate" $(only "$crate") --target aarch64-unknown-none-softfloat >"$log" 2>&1; then
        echo "  ok    $crate"
        built=$((built + 1))
    else
        first=$(grep -m1 -E '^error' "$log")
        at=$(grep -m1 -E '^ *--> ' "$log" | sed 's/^ *--> //; s|.*/columen/cells/||')
        echo "  broke $crate: $first${at:+ ($at)}"
        broke=$((broke + 1))
    fi
done
echo "columen-cells-aarch64: $built built, $broke broke"
