# Columen

The Atrium microkernel: a small capability kernel in Rust. **Research track.** Atrium
ships on the FreeBSD kernel; nothing outside this directory depends on anything in it,
and the regular build and gates do not touch it.

- Design: [kernel](../docs/spec/atrium-microkernel.md),
  [system above it](../docs/spec/atrium-microkernel-system.md),
  [drivers](../docs/spec/atrium-microkernel-drivers.md).
- How it is built, verified, tested and reviewed:
  [columen-engineering.md](../docs/spec/columen-engineering.md).
- Findings: [columen-findings.md](../docs/reviews/columen-findings.md).

## Layout

| path | what |
|---|---|
| `abi/` | `columen-abi`: the single list of what user space and kernel share (traps, object types, methods, rights, error codes, message header); its tests hold the spec's tables to it |
| `core/` | `columen-core`: the kernel's capability code, over memory by address; no `unsafe` |
| `elf/` | `columen-elf`: reads a program in an ELF file as input from outside; used by the boot loader, the kernel and the loader cell; no dependencies |
| `hal/` | `columen-hal`: the part of the hardware layer that decides (firmware tables, memory map, IOMMU values, processor features and control registers, the kernel's page tables, the image, the hand-over from the loader); no `unsafe` |
| `kernel/` | `columen-kernel`: the boot, from the loader's jump to the kernel's first objects, as safe code that runs under test on a host |
| `arch-x86_64/` | `columen-arch-x86_64`: the x86-64 primitives, one instruction or one access to memory each. With the two images, the only `unsafe` code |
| `image/` | a second workspace, for what builds for no host: `kernel-x86_64` (the kernel as a program) and `boot-x86_64` (the UEFI loader) |
| `lockstep/` | runs the kernel code beside the model, call by call |
| `model/` | `columen-model`: the executable specification of the capability space, with its invariants as a runnable check |
| `proofs/` | Verus proofs, one file per subject |
| `TRUSTED.md` | everything the proofs and tests take on trust |

The crates still planned (arm64, the root task) are described in the
engineering plan §2.

## Checking

```sh
sh scripts/columen-check.sh            # format, lints as errors, all tests
sh scripts/columen-check.sh --long     # the same with a long random run
sh scripts/columen-check.sh --kani     # also the bounded proofs (needs Kani)
sh scripts/columen-check.sh --verus    # also the Verus proofs (scripts/columen-verus-setup.sh)
sh scripts/columen-image.sh           # build the kernel and the UEFI loader (prints the loader's path)
sh scripts/columen-smoke.sh           # boot three smoke builds under QEMU with OVMF and read their serial lines
```

The script runs Cargo from a clean directory so the tree's cross-compile settings in
`.cargo/config.toml` do not apply.

## Rules in one screen

- No `unsafe` outside the arch crates. No panics, no unchecked arithmetic, no `as`, no
  heap in the kernel, no third-party crates in the kernel. The workspace lints enforce
  most of this as build errors.
- Spec, then model, then proof, then code, then Vaahana, then adversarial review.
- A test that cannot fail is not a test: break the code and watch it fail.
