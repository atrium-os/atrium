#!/bin/sh
# Cross-build the Tessera userspace tools (mkfs-tessera, tessera-fsck,
# tessera-stat, ...) for an arm64 or amd64 FreeBSD guest.
#
#   sh scripts/tessera-tools-cross.sh            # Rust on-disk decoders (default)
#   TESSERA_C_DECODE=1 sh scripts/tessera-tools-cross.sh   # all-C reference
#   ARCH=amd64 SYSROOT=/path/to/amd64/sysroot sh scripts/tessera-tools-cross.sh
#
# The tools link the C core as a prebuilt archive (tessera-sys build.rs, the
# FreeBSD branch). The Mac builds that archive in bootstrap-atrium.sh's
# corelib phase with bmake; here it is compiled straight from core/Makefile's
# SRCS with clang, against the sysroot scripts/cloud-vm.sh setup pulled from
# the guest (on the Mac, LLVMBIN=$(brew --prefix llvm)/bin and the
# ~/atrium-vm/sysroot the VM setup left). -DTESSERA_RUST_DECODE makes the core's decoders forward to
# tessera-decode (D3, atrium-tessera/docs/rust-decoders.md), which tessera-sys
# always links. Output: atrium-tessera/rs/target/<target>/release/.
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CORE="$ROOT/atrium-tessera/core"
RS="$ROOT/atrium-tessera/rs"
LLVM="${LLVM:-18}"
# LLVMBIN: a directory with clang (and optionally llvm-ar / llvm-nm; defaults
# to the distro's llvm-$LLVM or Homebrew llvm on macOS).
if [ -z "${LLVMBIN:-}" ]; then
    if [ -x "/usr/lib/llvm-$LLVM/bin/clang" ]; then
        LLVMBIN="/usr/lib/llvm-$LLVM/bin"
    elif command -v brew >/dev/null 2>&1 && [ -x "$(brew --prefix llvm 2>/dev/null)/bin/clang" ]; then
        LLVMBIN="$(brew --prefix llvm)/bin"
    else
        LLVMBIN="$(dirname "$(command -v clang)")"
    fi
fi
CLANG="$LLVMBIN/clang"
if [ -x "$LLVMBIN/llvm-ar" ]; then
    AR_BIN="$LLVMBIN/llvm-ar"
else
    AR_BIN="$(command -v llvm-ar 2>/dev/null || command -v ar)"
fi
if [ -x "$LLVMBIN/llvm-nm" ]; then
    NM="$LLVMBIN/llvm-nm"
else
    NM="$(command -v llvm-nm 2>/dev/null || command -v nm)"
fi

. "$ROOT/scripts/lib/fabrica-build.sh"

case "${ARCH:-arm64}" in
    arm64|aarch64) ARCH_NORM=arm64; TRIPLE=aarch64-unknown-freebsd ;;
    amd64|x86_64)  ARCH_NORM=amd64; TRIPLE=x86_64-unknown-freebsd ;;
    *) echo "unsupported FreeBSD architecture: $ARCH" >&2; exit 1 ;;
esac
SYSROOT="$(fabrica_resolve_sysroot "$ARCH_NORM" "$ROOT")"
[ -d "$SYSROOT/usr/include" ] || { echo "no sysroot headers at $SYSROOT/usr/include (scripts/cloud-vm.sh setup)" >&2; exit 1; }

DEFS="-D__libtessera_core__"
OUT="$CORE/build-cross-rs"
if [ "${TESSERA_C_DECODE:-}" = 1 ]; then
    OUT="$CORE/build-cross-c"
else
    DEFS="$DEFS -DTESSERA_RUST_DECODE"
fi
if [ "$ARCH_NORM" = amd64 ]; then
    DEFS="$DEFS -DBLAKE3_USE_X86=1"
    OUT="$OUT-amd64"
fi

# SRCS from the Makefile (backslash-continued), never a copy.
SRCS=$(sed -n '/^SRCS=/,/[^\\]$/p' "$CORE/Makefile" | sed 's/^SRCS=//; s/\\$//' | tr -s ' \t' '\n' | grep '\.c$')
[ -n "$SRCS" ] || { echo "no SRCS in $CORE/Makefile" >&2; exit 1; }

rm -rf "$OUT"
mkdir -p "$OUT"
for f in $SRCS; do
    set --
    if [ "$ARCH_NORM" = amd64 ]; then
        case "$f" in
            b3_blake3_sse41.c) set -- -msse4.1 ;;
            b3_blake3_avx2.c) set -- -mavx2 ;;
        esac
    fi
    "$CLANG" --target="${TRIPLE}16.0" --sysroot="$SYSROOT" "$@" \
        -isystem "$SYSROOT/usr/include" -O2 -fPIC -fno-strict-aliasing \
        -I"$CORE/include" -I"$CORE/src" $DEFS -c "$CORE/src/$f" -o "$OUT/${f%.c}.o"
done
"$AR_BIN" rcs "$OUT/libtessera_core.a" "$OUT"/*.o
echo "core: $(ls "$OUT"/*.o | wc -l) objects -> $OUT/libtessera_core.a ($DEFS)"

if [ "${TESSERA_C_DECODE:-}" != 1 ]; then
    core_u=$("$NM" -u "$OUT/libtessera_core.a" 2>/dev/null | grep -c ' tessera_rs_' || true)
    if [ "$core_u" -eq 0 ]; then
        echo "libtessera_core.a has no tessera_rs_ references (-DTESSERA_RUST_DECODE failed)" >&2
        exit 1
    fi
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/tessera-tools-fabrica.XXXXXX")"
chmod 0700 "$WORK"
trap 'rm -rf "$WORK"' EXIT INT TERM

BIN="$RS/target/$TRIPLE/release"
mkdir -p "$BIN"
fabrica_build_recipe "$ROOT" \
    "$ROOT/recipes/org.atrium.system.tessera-tools/recipe.toml" \
    "$TRIPLE" "$SYSROOT" "$WORK/out" "$BIN" "" "$OUT"

CACHE_REL_DIR="${FABRICA_CARGO_CACHE:-$HOME/.cache/fabrica-cargo-cache}/$TRIPLE/release"
rlib_defs=0
for rlib in \
    "$CACHE_REL_DIR/deps"/libtessera_decode-*.rlib \
    "$CACHE_REL_DIR/build/tessera-decode"/*/out/libtessera_decode-*.rlib; do
    [ -f "$rlib" ] || continue
    c=$("$NM" "$rlib" 2>/dev/null | grep -c ' [tT] tessera_rs_' || true)
    if [ "$c" -gt "$rlib_defs" ]; then
        rlib_defs="$c"
    fi
done

for b in mkfs-tessera tessera-fsck; do
    [ -x "$BIN/$b" ] || { echo "Fabrica did not stage $BIN/$b" >&2; exit 1; }
    # Fabrica strips staged release binaries (`strip = true` -> `-C strip=symbols`),
    # removing .symtab. Check .symtab first (unstripped builds), then verify
    # stripped binaries linked cleanly against libtessera_core.a's U tessera_rs_*
    # references with zero unresolved tessera_rs_* symbols in .dynsym.
    n=$("$NM" "$BIN/$b" 2>/dev/null | grep -c ' [tT] tessera_rs_' || true)
    if [ "$n" -gt 0 ]; then
        echo "$b: $n Rust decoder entry points"
    elif [ "${TESSERA_C_DECODE:-}" != 1 ]; then
        undef_dyn=$("$NM" -D -u "$BIN/$b" 2>/dev/null | grep -c ' tessera_rs_' || true)
        if [ "$undef_dyn" -ne 0 ]; then
            echo "$b has $undef_dyn unresolved tessera_rs_ dynamic symbols" >&2
            exit 1
        fi
        if [ "$core_u" -eq 0 ]; then
            echo "$b has no Rust decoders" >&2
            exit 1
        fi
        echo "$b: stripped FreeBSD ELF (resolved $core_u tessera_rs_ refs from libtessera_core.a; tessera-decode defines $rlib_defs)"
    else
        echo "$b: 0 Rust decoder entry points (TESSERA_C_DECODE=1)"
    fi
done
