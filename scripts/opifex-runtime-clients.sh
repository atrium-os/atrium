#!/bin/sh
# Build one cohort for an Atrium release via Fabrica. OUT is a new directory.
set -eu
[ "$#" = 1 ] || { echo "usage: $0 OUT" >&2; exit 2; }
mkdir "$1"
out="$(CDPATH= cd -- "$1" && pwd)"
repo="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)"

. "$repo/scripts/lib/fabrica-build.sh"

target="${TARGET:-aarch64-unknown-freebsd}"
sysroot="$(fabrica_resolve_sysroot "$target" "$repo")"

work="$(mktemp -d "${TMPDIR:-/tmp}/opifex-runtime-clients.XXXXXX")"
chmod 0700 "$work"
trap 'rm -rf "$work"' EXIT INT TERM

mkdir "$out/clients" "$out/tools"

fabrica_build_set "$repo" "$repo/recipes/sets/runtime-clients.toml" \
    "$target" "$sysroot" "$work/out-clients" "$out/clients"

fabrica_build_set "$repo" "$repo/recipes/sets/runtime-host-tools.toml" \
    host "" "$work/out-tools" "$out/tools"

(
    cd "$out"
    if command -v shasum >/dev/null 2>&1; then
        shasum -a 256 clients/* tools/* > SHA256SUMS
    elif command -v sha256sum >/dev/null 2>&1; then
        sha256sum clients/* tools/* > SHA256SUMS
    elif command -v sha256 >/dev/null 2>&1; then
        sha256 -r clients/* tools/* > SHA256SUMS
    else
        echo "opifex-runtime-clients: no SHA-256 tool found (need shasum, sha256sum, or sha256)" >&2
        exit 1
    fi
)
