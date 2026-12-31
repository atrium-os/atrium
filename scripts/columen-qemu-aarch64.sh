#!/bin/sh
# Columen on arm64 under QEMU's pure emulation (TCG), as a reference
# only (docs/spec/columen-arm64.md §6): QEMU keeps a TLB for each
# virtual core, where Vaahana's HVF host broadcasts every TLBI, so a
# forgetting made one core's alone shows here. The test image for
# QEMU's `virt` machine (the kernel's feature `qemu`: its serial line,
# and the end said, then SYSTEM_OFF) runs at two and four cores:
#
# - plain, every window must hold, and the vector check too;
# - `no-forget` and `local-forget` (with its boot check made to tell
#   and go on) must fail windows 0, 1 and 2;
# - `nsh`, `wrong-number` and `table-by-page` are told, not required:
#   each holds under TCG. Inferred from the runs, not read from QEMU:
#   its broadcast is complete at the TLBI itself, it forgets other
#   numbers' entries too, and it keeps no walk. Those three still need
#   a KVM host or a board.
#
#   sh scripts/columen-qemu-aarch64.sh
#
# Run by hand, not by the smoke: QEMU is a reference to compare with,
# never the test machine.
#
# Needs qemu-system-aarch64 on the PATH, and the Rust target
# aarch64-unknown-none-softfloat for the toolchain the tree pins.
set -eu

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TOOLCHAIN=$(sed -n 's/^channel = "\(.*\)"/\1/p' "$ROOT/rust-toolchain.toml")
QEMU=${QEMU:-qemu-system-aarch64}
WORK=${COLUMEN_QEMU_WORK:-$(mktemp -d)}
[ -n "${COLUMEN_QEMU_WORK:-}" ] || trap 'rm -rf "$WORK"' EXIT
TARGET=${COLUMEN_TARGET_DIR:-$WORK/target}
OBJCOPY=$(ls "$(rustc "+$TOOLCHAIN" --print sysroot)"/lib/rustlib/*/bin/rust-objcopy 2>/dev/null | head -1)
[ -n "$OBJCOPY" ] || OBJCOPY=llvm-objcopy
command -v "$QEMU" >/dev/null || { echo "columen-qemu-aarch64: no $QEMU"; exit 2; }

mkdir -p "$WORK" && cd "$WORK"
RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET" \
    cargo "+$TOOLCHAIN" build --quiet --release \
    --manifest-path "$ROOT/columen/image/Cargo.toml" \
    -p columen-image-root-aarch64 --target aarch64-unknown-none-softfloat --features test
cp "$TARGET/aarch64-unknown-none-softfloat/release/columen-root-aarch64" "$WORK/root.elf"

failed=0
for plant in plain no-forget local-forget,tell-check nsh,tell-check wrong-number table-by-page; do
    name=$(echo "$plant" | tr ',' '_')
    features=qemu
    [ "$plant" = plain ] || features="qemu,$plant"
    RUSTFLAGS="-D warnings -C relocation-model=static" CARGO_TARGET_DIR="$TARGET/qemu-$name" \
        cargo "+$TOOLCHAIN" build --quiet --release \
        --manifest-path "$ROOT/columen/image/Cargo.toml" \
        -p columen-image-kernel-aarch64 --target aarch64-unknown-none-softfloat --features "$features"
    "$OBJCOPY" -O binary "$TARGET/qemu-$name/aarch64-unknown-none-softfloat/release/columen-kernel-aarch64" "$WORK/$name.img"
    for cores in 2 4; do
        log="$WORK/$name-$cores.log"
        status=0
        timeout 300 "$QEMU" -M virt,gic-version=3 -cpu max -accel tcg,thread=multi -smp "$cores" -m 1G \
            -nographic -no-reboot -kernel "$WORK/$name.img" -initrd "$WORK/root.elf" >"$log" 2>&1 || status=$?
        mask=$(sed -n 's/.*the unmap windows that failed: \([0-9-]*\).*/\1/p' "$log" | head -1 | tr -d '\r')
        held=$(grep -c "no walk, 8 rounds each" "$log" || true)
        ended=$(grep -c "test status 0" "$log" || true)
        case "$plant" in
        plain)
            if [ "$ended" = 1 ] && [ "$held" = 1 ] && grep -q "EL0: vector registers: all 32, FPCR, FPSR its own" "$log" \
                && ! grep -q "STOP" "$log"; then
                echo "  ok plain under TCG, $cores cores: every window held, the vector check too"
            else
                tail -5 "$log"
                echo "  FAIL plain under TCG, $cores cores (status $status, mask '$mask')"
                failed=1
            fi ;;
        no-forget | local-forget,tell-check)
            if [ "$ended" = 1 ] && echo "$mask" | grep -qE '^012'; then
                echo "  ok the plant $plant under TCG, $cores cores, fails windows 0 to 2: $mask"
            else
                tail -5 "$log"
                echo "  FAIL the plant $plant under TCG, $cores cores (status $status, mask '$mask')"
                failed=1
            fi ;;
        *)
            echo "  note the plant $plant under TCG, $cores cores: ${mask:-every window held}" ;;
        esac
    done
done
exit $failed
