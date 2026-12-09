#!/bin/sh
# Host-only cross-build for the desktop IPPS gate (shipping binaries via Fabrica).
set -eu
[ "$#" -eq 2 ] || { echo "usage: $0 REPO OUT" >&2; exit 2; }
repo="$(CDPATH= cd -- "$1" && pwd -P)"
out="$2"

if [ -n "${TARGET:-}" ]; then
    target="$TARGET"
else
    case "${ARCH:-arm64}" in
        arm64|aarch64) target="aarch64-unknown-freebsd" ;;
        amd64|x86_64)  target="x86_64-unknown-freebsd" ;;
        *) echo "prelum-r7-build: unsupported ARCH='$ARCH' (expected arm64 or amd64)" >&2; exit 2 ;;
    esac
fi

. "$repo/scripts/lib/fabrica-build.sh"
sysroot="$(fabrica_resolve_sysroot "$target" "$repo")"

sha256_file() {
    if command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 <"$1" | awk '{print $NF}'
    elif command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        echo "prelum-r7-build: no SHA-256 tool found" >&2
        return 1
    fi
}

mkdir -p "$out/bin" "$out/build"
: > "$out/built.sha256"

# 1. Cross-build all shipping binaries via Fabrica (recipes/sets/prelum-r7.toml).
printf 'Cross-building prelum-r7 shipping set via Fabrica (%s)\n' "$target"
fabrica_log="$out/build/fabrica-set.log"
if ! fabrica_build_set "$repo" "$repo/recipes/sets/prelum-r7.toml" \
    "$target" "$sysroot" "$out/build/fabrica-out" "$out/bin" >"$fabrica_log" 2>&1; then
    tail -60 "$fabrica_log" >&2
    exit 1
fi

for req_bin in \
    scrinium atrium-sheets atrium-slides atrium-mail mail-parse-jail \
    officina-convert navigator-page atrium-pdf frescod limend \
    atrium-prelum-sheet atrium-prelumd prelumctl atrium-prelum-ipp \
    atrium-prelum-render arcad; do
    if [ ! -x "$out/bin/$req_bin" ]; then
        echo "prelum-r7-build: Fabrica did not stage expected binary: $req_bin" >&2
        exit 1
    fi
done

for bin_path in "$out/bin"/*; do
    [ -f "$bin_path" ] || continue
    bin_name="$(basename "$bin_path")"
    digest="$(sha256_file "$bin_path")"
    printf '%s  %s\n' "$digest" "$bin_name" >>"$out/built.sha256"
done

# 2. Test-only --example fixtures (NOT shipping Atrium binaries; intentionally
#    outside Fabrica recipes). Built with the same resolved FreeBSD sysroot.
fabrica_resolve_cc_and_ar || exit 1
case "$target" in
    aarch64-unknown-freebsd)
        : "${CC_aarch64_unknown_freebsd:=$FABRICA_CLANG}"
        : "${CFLAGS_aarch64_unknown_freebsd:=--target=$target --sysroot=$sysroot -isystem $sysroot/usr/include}"
        : "${AR_aarch64_unknown_freebsd:=$FABRICA_AR}"
        export CC_aarch64_unknown_freebsd CFLAGS_aarch64_unknown_freebsd AR_aarch64_unknown_freebsd
        ;;
    x86_64-unknown-freebsd)
        : "${CC_x86_64_unknown_freebsd:=$FABRICA_CLANG}"
        : "${CFLAGS_x86_64_unknown_freebsd:=--target=$target --sysroot=$sysroot -isystem $sysroot/usr/include}"
        : "${AR_x86_64_unknown_freebsd:=$FABRICA_AR}"
        export CC_x86_64_unknown_freebsd CFLAGS_x86_64_unknown_freebsd AR_x86_64_unknown_freebsd
        ;;
    *)
        echo "prelum-r7-build: unsupported target '$target'" >&2
        exit 2
        ;;
esac

fixture_rustflags="-C linker=rust-lld -C link-arg=--sysroot=$sysroot -C link-arg=-L$sysroot/lib -C link-arg=-L$sysroot/usr/lib -C link-arg=--dynamic-linker=/libexec/ld-elf.so.1 -C link-arg=$sysroot/usr/lib/Scrt1.o -C link-arg=$sysroot/usr/lib/crti.o -C link-arg=$sysroot/usr/lib/crtbeginS.o -C link-arg=-lc -C link-arg=$sysroot/usr/lib/crtendS.o -C link-arg=$sysroot/usr/lib/crtn.o"

build_test_fixture() {
    crate="$1"
    name="$2"
    log="$out/build/$name.log"
    printf 'Cross-building test-only fixture %s\n' "$name"
    if ! (cd "$repo/$crate" && RUSTFLAGS="$fixture_rustflags" \
        cargo build --locked --release --target "$target" \
        --target-dir "$out/target" --example "$name") >"$log" 2>&1; then
        tail -60 "$log" >&2
        return 1
    fi
    cp "$out/target/$target/release/examples/$name" "$out/bin/$name"
    chmod 0755 "$out/bin/$name"
    digest="$(sha256_file "$out/bin/$name")"
    printf '%s  %s\n' "$digest" "$name" >>"$out/built.sha256"
}

build_test_fixture mail/atrium-mail prelum-print-fixture
build_test_fixture prelum/prelum-proto r7-pin-fixture
