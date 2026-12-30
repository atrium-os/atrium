#!/bin/sh
# The Fresco window renderer's signed bundle and frescod's own kernels, made on
# the build host for an installer image (docs/spec/conditor.md §5.8):
#
#   sh scripts/fresco-renderer-image-bundle.sh <amd64|arm64> <fresco-renderer> <signing key.pem> <new dir>
#
# Leaves <dir>/org.atrium.fresco.renderer (for build-live-installer.sh --bundle).
# In a running guest, scripts/fresco-renderer-bundle.sh makes and installs one.
#   HOST_OPIFEX, HOST_SEED   host builds of opifex and of
#                            fresco-compute's `seed_kernels` example
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ARCH="${1:-}" BIN="${2:-}" KEY="${3:-}" OUT="${4:-}"
case "$ARCH" in amd64|arm64) ;; *) echo "usage: $0 amd64|arm64 <fresco-renderer> <key.pem> <new dir>" >&2; exit 2 ;; esac
[ -f "$BIN" ] && [ -f "$KEY" ] && [ -n "$OUT" ] || { echo "$0: no renderer, key or output directory" >&2; exit 2; }
HOST_OPIFEX="${HOST_OPIFEX:-$ROOT/portcullis/target/release/opifex}"
HOST_SEED="${HOST_SEED:-$ROOT/fresco-compute/target/release/examples/seed_kernels}"
for x in "$HOST_OPIFEX" "$HOST_SEED"; do [ -x "$x" ] || { echo "$0: not built for this host: $x" >&2; exit 1; }; done
B="$OUT/org.atrium.fresco.renderer"
mkdir -p "$OUT"; mkdir "$B"
mkdir -p "$B/bin" "$B/usr/share/fonts/atrium"
cp "$BIN" "$B/bin/fresco-renderer"; chmod 0755 "$B/bin/fresco-renderer"
# The bundle is the jail's root: fonts where atrium-fonts looks (docs/spec/fonts.md).
cp -R "$ROOT/fonts/." "$B/usr/share/fonts/atrium/"
"$HOST_SEED" "$ARCH" "$B/usr/local/share/fresco-kernels"
cp "$ROOT/frescod/etc/renderer/atrium.toml" "$B/atrium.toml"
"$HOST_OPIFEX" pack "$B" --sign "$KEY"
