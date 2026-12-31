# Columen on arm64: where x86-64 shows (notes of the kernel's thread, 2026-12-31)

Written for the thread that brings Columen up on an arm64 Mac (Vaahana on HVF), from reading main at c5e1f9969. It is a list to start from, not a design:
where the line between the architectures goes is still to be written and reviewed.

## Already neutral

- `columen-model`, and `columen-core` with its trait `Hardware` (`core/src/cores.rs`) as the line to the machine. That line is to stay.
- `cells/rt` has its architecture part in `src/arch`.

## Where x86-64 shows

1. **`core/src/pte.rs`** has x86-64's entry bits; its header says that arm64 gets its own functions, chosen when it is built. The upper half of every top table is
   the kernel's (`KERNEL_HALF`, with a mark, copied into each). arm64 has a root of its own for that, so the rule belongs to the architecture,
   in the sweep and the lockstep test too. AMD's format for devices is in the same file.
2. **The registers.** The saved image of x86-64 is 20 words, asserted in `kernel/src/call.rs`; arm64 needs about 35. `call.rs` and `first.rs` name x86 registers.
   The registers of a call on arm64 are drafted in the kernel spec (`SVC`, the trap's number in `x7`).
3. **The crate `columen-kernel`** has the most: `Platform` stands on x86's extended control register, and `lib.rs`, `others.rs`, `trap.rs` and `call.rs` use CPUID, model-specific registers, both interrupt controllers, AMD's IOMMU and
   `columen_hal::x86_64::Machine` directly. The order of the boot, the hand-over of memory and the first cell in there are general and should be shared.
4. **`columen-hal`** is mostly x86. General: `lock`, `ram`, `memory`, `time`, `pci`, and `uart` but for its port I/O.
5. **The ABI:** the I/O ports, the bases of FS and GS, x86's fault codes, the names in `columen_abi::x86_64`, and boot information that speaks of ACPI and the interrupt controller's numbers.
6. **Around it:** the loader, the scripts and the image checks (`columen-frames.py`, `columen-vectors.py`) name x86 targets and instructions.

## What x86 hides and arm64 will show

- **The order of memory.** x86 keeps stores in order and arm64 does not. To check first: the rate page, whose version, words and version again are written and read
  with no barrier written down (`Kernel::publish`, `Rate::read`, `Processors::read`); the words that cores leave for each other; a table's entry before the invalidate that follows it.
- **A live entry that is changed** needs break-before-make, and a broadcast invalidate needs its `DSB ISH`. The kernel counts on each core answering an interrupt; that protocol is right for arm64 as well and simplest to keep at first.
- **Code pages.** The data cache is to be cleaned and the instruction cache invalidated before a page is run (kernel spec, memory). No code does it yet.
- **No IOMMU.** The kernel stops without one. Only the image kind `--test-no-iommu` goes on. Where the virtual machine has no SMMU that kind is the one to use, and no cell gets a device there that writes memory by itself.
- **Vectors:** [columen-vectors.md](columen-vectors.md) §8. NEON is saved at each switch, SVE and SME stay off, the kernel uses none.
- **The granule.** Tables here are 4 KiB with four levels. Whether the Mac's processor and HVF give a guest that granule is the first thing to ask of the machine.

## How to go about it

- First a short design note for the line between the architectures, read by the kernel's thread and the reviewer, before kernel code moves.
- Then moves that change nothing on x86-64, in small commits, each with `scripts/columen-check.sh` and the kernel's smoke passing. Then a hardware layer and an `arch-aarch64` crate for arm64.
- Numbers in the ABI and changes in `core`, `model` or `lockstep` are agreed with the kernel's thread first. `unsafe` is only in the architecture crate and the images, counted in `columen/TRUSTED.md`. No code is copied from FreeBSD, Linux or QEMU.
- A first goal: one core, the serial line, the tables, a program at EL0, one `SVC` and back.
