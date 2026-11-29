#!/bin/sh
# Build one cohort for the first arm64 release. OUT is a new directory.
set -eu
[ "$#" = 1 ] || { echo "usage: $0 OUT" >&2; exit 2; }
mkdir "$1"
out=$(cd "$1" && pwd)
cd "$(dirname "$0")/.."
target=aarch64-unknown-freebsd
mkdir "$out/clients" "$out/tools"
build_clients() {
    workspace=$1
    shift
    for bin do
        cargo build --locked --offline --release --target-dir "$workspace/target" --manifest-path "$workspace/Cargo.toml" --target "$target" --bin "$bin"
        cp "$workspace/target/$target/release/$bin" "$out/clients/$bin"
    done
}
build_clients portcullis opifex opifexd opifex-check opifex-fetch portcullis portcullisd atrium-portcullisd-daemon atrium-portcullisd-bootstrap
build_clients frescod frescod fresco-renderer
build_clients curia curia
build_clients opifex-sheet opifex-sheetd
for pair in portcullis/opifex sdk/cargo-atrium; do
    workspace=${pair%/*}
    bin=${pair#*/}
    cargo build --locked --offline --release --target-dir "$workspace/target" --manifest-path "$workspace/Cargo.toml" --bin "$bin"
    cp "$workspace/target/release/$bin" "$out/tools/$bin"
done
(cd "$out" && shasum -a 256 clients/* tools/* > SHA256SUMS)
