#!/bin/sh
# Build Verus, the proof tool Columen uses, from source at a pinned commit.
#
# Usage: sh scripts/columen-verus-setup.sh [DIR]     (default ~/verus-lang/verus)
# Written from the steps run by hand in a cloud session on 2026-12-18; the
# script as a whole has not yet been run end to end.
# Afterwards: sh scripts/columen-check.sh --verus
#
# Verus is MIT-licensed and is a development tool only; nothing of it ships.
# It needs its own Rust toolchain (installed by rustup from its
# rust-toolchain.toml) and Z3 4.16.0. Z3 comes from Verus's own script, or,
# where GitHub release downloads are blocked (cloud sessions), from the
# `z3-solver` wheel on PyPI, which contains the same binary.
set -eu

DIR=${1:-"$HOME/verus-lang/verus"}
COMMIT=e6c7e5995b479fcc716f465c28dfaa04ca05f489
Z3_VERSION=4.16.0

if [ ! -d "$DIR/.git" ]; then
    mkdir -p "$(dirname "$DIR")"
    GIT_LFS_SKIP_SMUDGE=1 git clone https://github.com/verus-lang/verus "$DIR"
fi
git -C "$DIR" fetch --depth 1 origin "$COMMIT" 2>/dev/null || git -C "$DIR" fetch origin
git -C "$DIR" checkout --detach "$COMMIT"

cd "$DIR/source"
rustup toolchain install

if [ ! -x ./z3 ] || ! ./z3 --version | grep -q "$Z3_VERSION"; then
    if ! ./tools/get-z3.sh; then
        echo "get-z3.sh failed; taking Z3 $Z3_VERSION from the z3-solver wheel" >&2
        tmp=$(mktemp -d)
        python3 -m pip download "z3-solver==$Z3_VERSION.0" --no-deps -d "$tmp"
        (cd "$tmp" && python3 -I -m zipfile -e ./*.whl .)
        cp "$tmp"/z3_solver-*.data/data/bin/z3 ./z3
        chmod +x ./z3
        rm -rf "$tmp"
    fi
fi
./z3 --version | grep -q "$Z3_VERSION" || { echo "wrong Z3 version" >&2; exit 1; }

# vargo builds the verifier and verifies vstd, Verus's own library.
bash -c '. ../tools/activate && vargo build --release'
echo "Verus is at $DIR/source/target-verus/release/verus"
