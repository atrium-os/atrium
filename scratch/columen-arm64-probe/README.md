# arm64 probe (throwaway)

Not part of Columen and not in any workspace. A bare program that asks the machine what
the arm64 crate has to know before it is designed: it boots as an arm64 `Image` at EL1,
prints the ID registers on the PL011, turns the MMU on with 4 KiB tables, drops to EL0
through an alias mapped read-only and never-executable at EL1, takes one `SVC` back, and
powers off with PSCI. What it found on the Mac is in
[columen-arm64.md](../../docs/spec/columen-arm64.md) §1.

Build it from a copy outside the tree (the tree's toolchain and Cargo settings are for other targets), with stable Rust and `aarch64-unknown-none`:

```sh
cp -R scratch/columen-arm64-probe /tmp/probe && cd /tmp/probe && cargo build --release
rust-objcopy -O binary target/aarch64-unknown-none/release/probe probe.img
vaahana run --kernel probe.img --mem 1G --no-net
```

It goes when `arch-aarch64` boots the same steps.
