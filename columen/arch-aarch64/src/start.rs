//! The code the processor enters at: the image's first instruction,
//! the step from EL2 (the note on arm64 §4, "Entry at EL2") and the
//! vector tables.
//!
//! The image is a Linux arm64 `Image` (its 64-byte header), which a
//! UEFI loader, U-Boot and Vaahana alike start at EL2 or EL1 with the
//! MMU off and the device tree's address in `x0`. The code finds its
//! own addresses by `ADRP`, so it runs where it is linked, and holds no
//! writable static: nothing needs zeroing.
//!
//! At EL2 it writes the values `columen_hal::aarch64::el2` decides and
//! `ERET`s to EL1h. At EL1 it makes the boot's tables (the image's
//! 2 MiB at itself and at its link address in the upper half,
//! `columen_hal::aarch64::tables::KERNEL`; the first GiB of devices; a
//! read-only window on the device tree), turns the MMU on, takes the
//! image's stack and vectors at their link addresses and calls the
//! image's `columen_aarch64_main(device_tree, entered, image,
//! tree_bytes)`, where `entered` is `CurrentEL` as the core came in,
//! `image` where the image is in memory and `tree_bytes` the device
//! tree's size (0, and `device_tree` 0, where there is none). Every exception goes
//! to the image's `columen_aarch64_fault(syndrome, at, address, kind,
//! number)`, `kind` the vector's number (0 to 15), plus 16 for one taken
//! at EL2, and `number` what `x7` held (a call's number, from EL0).
//!
//! The image's linker script gives `__columen_stack_top`, the end of
//! the boot core's stack, 16-aligned, and `__columen_writable` to
//! `__columen_image_end`, all the image writes before its MMU is on.
//!
//! `TPIDR_EL1` is set here, before any vector can be taken, to the
//! core's state page (`__columen_core_state` on the boot core): the
//! vectors take the fault stack's top from it. Every other core starts
//! at `columen_secondary_start` (PSCI `CPU_ON`), takes the same step
//! from EL2 (`columen_el2_step`, which `ERET`s to x23), turns its MMU on
//! with the kernel's tables and calls the image's
//! `columen_aarch64_secondary(state, entered)` on its own stack.
//!
//! Only the kernel's image has this code.

use columen_hal::aarch64::{control, el2, tables};
use core::arch::global_asm;

/// The byte offset in its table of the entry for `at` at the level
/// whose index begins at bit `shift`.
const fn index(at: u64, shift: u32) -> u64 {
    // At most 511 * 8: no overflow.
    ((at >> shift) & 0x1ff).wrapping_mul(8)
}

unsafe extern "C" {
    safe static columen_replace_kernel_root: u8;
    safe static __columen_boot: u8;
    safe static columen_secondary_start: u8;
}

/// Where a core started by PSCI begins, at its link address: less the
/// image's delta, the entry point `CPU_ON` is given.
#[must_use]
pub fn secondary_start() -> u64 {
    u64::try_from((&raw const columen_secondary_start).addr()).unwrap_or(0)
}

/// Where the routine `Core::load_kernel_root` runs is linked.
pub(crate) fn replace_kernel_root() -> *const u8 {
    &raw const columen_replace_kernel_root
}

/// Where the boot's pages are linked: the eighth is a page of zeros.
#[must_use]
pub fn boot_pages() -> *const u8 {
    &raw const __columen_boot
}

global_asm!(
    // No literal pool: every constant and address is made by `MOVZ`
    // and `MOVK`, so the code holds no word that is not an instruction
    // but the Image header's (`scripts/columen-vectors-aarch64.py`).
    ".macro columen_imm reg, value",
    "movz \\reg, #(((\\value) >> 48) & 0xffff), lsl #48",
    "movk \\reg, #(((\\value) >> 32) & 0xffff), lsl #32",
    "movk \\reg, #(((\\value) >> 16) & 0xffff), lsl #16",
    "movk \\reg, #((\\value) & 0xffff)",
    ".endm",
    ".macro columen_addr reg, symbol",
    "movz \\reg, #:abs_g3:\\symbol",
    "movk \\reg, #:abs_g2_nc:\\symbol",
    "movk \\reg, #:abs_g1_nc:\\symbol",
    "movk \\reg, #:abs_g0_nc:\\symbol",
    ".endm",
    ".pushsection .text.columen_head, \"ax\"",
    ".global columen_image_start",
    "columen_image_start:",
    // The Image header: a branch, the load offset, the size, flags
    // (little-endian, 4 KiB pages, at the start of RAM: the image is linked where it runs), the magic.
    "b 1f",
    ".word 0",
    ".quad 0x80000",
    ".quad __columen_image_end - columen_image_start",
    ".quad 0x2",
    ".quad 0, 0, 0",
    ".word 0x644d5241",
    ".word 0",
    "1:",
    "msr daifset, #0xf",
    "mov x19, x0",
    "mrs x20, CurrentEL",
    // The MMU and caches off at the level entered: a UEFI loader
    // enters with them on (review of ee86b8b4c). The image is linked
    // where it runs, so what runs next is where it was.
    "cmp x20, #8",
    "b.ne 8f",
    "columen_imm x1, {sctlr_el2}",
    "msr sctlr_el2, x1",
    "b 9f",
    "8:",
    "columen_imm x1, {sctlr_el1}",
    "msr sctlr_el1, x1",
    "9:",
    "isb",
    // Every cached line of what the image writes with the caches off
    // (its stack and the frames of its first tables) is forgotten
    // before it is written: the firmware ran with the caches on and
    // may have left lines there, dirty or clean, that would later be
    // written back over it or read in its place. Again before the MMU
    // goes on (`Core::mmu_on`).
    "adrp x1, __columen_writable",
    "add x1, x1, :lo12:__columen_writable",
    "adrp x2, __columen_image_end",
    "add x2, x2, :lo12:__columen_image_end",
    "mrs x3, ctr_el0",
    "ubfx x3, x3, #16, #4",
    "mov x4, #4",
    "lsl x4, x4, x3",
    "sub x3, x4, #1",
    "bic x1, x1, x3",
    "10:",
    "dc ivac, x1",
    "add x1, x1, x4",
    "cmp x1, x2",
    "b.lo 10b",
    "dsb sy",
    "adrp x1, __columen_stack_top",
    "add x1, x1, :lo12:__columen_stack_top",
    "mov sp, x1",
    "cmp x20, #8",
    "b.ne 3f",
    // At EL2, the step to EL1: from here to its `ERET`, which goes to
    // x23. A core started by PSCI takes it too
    // (`columen_secondary_start`). A vector table that stops on
    // anything, while this runs and after.
    "adrp x23, 3f",
    "add x23, x23, :lo12:3f",
    "columen_el2_step:",
    "adrp x1, columen_vectors_el2",
    "add x1, x1, :lo12:columen_vectors_el2",
    "msr vbar_el2, x1",
    "isb",
    // E2H: written 0; where it reads back 1 it is fixed, and the
    // registers below take their VHE layout.
    "columen_imm x1, {hcr}",
    "msr hcr_el2, x1",
    "isb",
    "mrs x2, hcr_el2",
    "tbz x2, #{e2h_bit}, 2f",
    "columen_imm x1, {hcr_e2h}",
    "msr hcr_el2, x1",
    "isb",
    "columen_imm x1, {cnthctl_e2h}",
    "msr cnthctl_el2, x1",
    "columen_imm x1, {cptr_e2h}",
    "msr cptr_el2, x1",
    "b 4f",
    "2:",
    "columen_imm x1, {cnthctl}",
    "msr cnthctl_el2, x1",
    "columen_imm x1, {cptr}",
    "msr cptr_el2, x1",
    "4:",
    "columen_imm x1, {cntvoff}",
    "msr cntvoff_el2, x1",
    "columen_imm x1, {icc_sre}",
    "msr icc_sre_el2, x1",
    // MDCR_EL2: HPMN is every counter there is (PMCR_EL0.N), none
    // where there are no performance monitors (DFR0.PMUVer 0 or 0xf),
    // whose PMCR_EL0 is an undefined instruction.
    "mov x1, xzr",
    "mrs x2, id_aa64dfr0_el1",
    "ubfx x2, x2, #8, #4",
    "cbz x2, 7f",
    "cmp x2, #0xf",
    "b.eq 7f",
    "mrs x1, pmcr_el0",
    "ubfx x1, x1, #11, #5",
    "7:",
    "columen_imm x2, {mdcr}",
    "orr x1, x1, x2",
    "msr mdcr_el2, x1",
    "columen_imm x1, {vttbr}",
    "msr vttbr_el2, x1",
    "mrs x1, midr_el1",
    "msr vpidr_el2, x1",
    "mrs x1, mpidr_el1",
    "msr vmpidr_el2, x1",
    "columen_imm x1, {sctlr_el1}",
    "msr sctlr_el1, x1",
    "msr elr_el2, x23",
    "columen_imm x1, {spsr}",
    "msr spsr_el2, x1",
    "isb",
    "eret",
    // Never run: a barrier only to a core that speculates past the
    // ERET.
    "dsb nsh",
    "isb",
    // At EL1, from the firmware or from the step. Nothing in Rust runs
    // before the MMU (A64-11): the boot's tables are made here, the MMU
    // goes on, and the image goes on at its link address in the upper
    // half. x21: where the image is in memory, 0x80000 into a 2 MiB
    // block, as its header asks; anywhere else it waits.
    ".balign 4",
    "3:",
    "adrp x21, columen_image_start",
    "and x1, x21, #0x1fffff",
    "cmp x1, #0x80000",
    "b.ne 99f",
    // The boot's eight pages, zeroed: x10 the lower half's top table,
    // x11 and x12 below it, x13 the upper half's top table, x14 below
    // it, x15 the image's 2 MiB, x16 the device tree's, then a page of
    // zeros for `Core::load_kernel_root`.
    "adrp x10, __columen_boot",
    "add x10, x10, :lo12:__columen_boot",
    "add x2, x10, #0x8000",
    "mov x1, x10",
    "11:",
    "stp xzr, xzr, [x1], #16",
    "cmp x1, x2",
    "b.lo 11b",
    "add x11, x10, #0x1000",
    "add x12, x10, #0x2000",
    "add x13, x10, #0x3000",
    "add x14, x10, #0x4000",
    "add x15, x10, #0x5000",
    "add x16, x10, #0x6000",
    "and x17, x21, #~0x1fffff",
    "columen_imm x3, {image_block}",
    "orr x3, x17, x3",
    // The lower half: the image's 2 MiB at itself, for the few
    // instructions between the MMU going on and the jump.
    "ubfx x1, x21, #39, #9",
    "orr x2, x11, #3",
    "str x2, [x10, x1, lsl #3]",
    "ubfx x1, x21, #30, #9",
    "orr x2, x12, #3",
    "str x2, [x11, x1, lsl #3]",
    "ubfx x1, x21, #21, #9",
    "str x3, [x12, x1, lsl #3]",
    // The upper half: the image at its link address, the first GiB of
    // devices, the device tree's window.
    "orr x2, x14, #3",
    "str x2, [x13, #{top}]",
    "orr x2, x15, #3",
    "str x2, [x14, #{image_index}]",
    "str x3, [x15, #{image_low}]",
    "columen_imm x2, {device_block}",
    "str x2, [x14, #{devices_index}]",
    // The device tree, if it is one: 8-aligned, its magic, at most
    // 2 MiB. Read with the MMU off, as device memory: aligned words.
    // The loader cleaned it to memory (the boot protocol). x22: its
    // size, 0 for no tree.
    "mov x22, xzr",
    "cbz x19, 13f",
    "tst x19, #7",
    "b.ne 13f",
    "ldr w1, [x19]",
    "rev w1, w1",
    "movz w4, #0xfeed",
    "movk w4, #0xd00d, lsl #16",
    "cmp w1, w4",
    "b.ne 13f",
    "ldr w1, [x19, #4]",
    "rev w1, w1",
    "mov x5, #0x200000",
    "cmp x1, x5",
    "b.hi 13f",
    "cmp x1, #40",
    "b.lo 13f",
    "mov x22, x1",
    "and x6, x19, #0x1fffff",
    "add x6, x6, x1",
    "and x8, x19, #~0x1fffff",
    "columen_imm x2, {tree_block}",
    "orr x2, x8, x2",
    "str x2, [x16]",
    "cmp x6, x5",
    "b.ls 14f",
    "add x2, x2, x5",
    "str x2, [x16, #8]",
    "14:",
    "orr x2, x16, #3",
    "str x2, [x14, #{tree_index}]",
    "b 12f",
    "13:",
    "mov x19, xzr",
    "12:",
    "columen_imm x1, {mair}",
    "msr mair_el1, x1",
    "mrs x2, id_aa64mmfr0_el1",
    "and x2, x2, #0xf",
    "mov x3, #6",
    "cmp x2, x3",
    "csel x2, x2, x3, ls",
    "columen_imm x1, {tcr}",
    "orr x1, x1, x2, lsl #32",
    // TCR_EL1.AS where the ASIDs have sixteen bits (ASIDBits 0b0010):
    // without it the top eight are ignored and two spaces alias.
    "mrs x2, id_aa64mmfr0_el1",
    "ubfx x2, x2, #4, #4",
    "cmp x2, #2",
    "cset x3, eq",
    "orr x1, x1, x3, lsl #36",
    "msr tcr_el1, x1",
    "msr ttbr0_el1, x10",
    "msr ttbr1_el1, x13",
    "isb",
    // What was written with the caches off (the tables, the stack) is
    // forgotten from the caches again before they go on (A64-7), then
    // every translation and instruction line.
    "adrp x1, __columen_writable",
    "add x1, x1, :lo12:__columen_writable",
    "adrp x2, __columen_image_end",
    "add x2, x2, :lo12:__columen_image_end",
    "mrs x3, ctr_el0",
    "ubfx x3, x3, #16, #4",
    "mov x4, #4",
    "lsl x4, x4, x3",
    "sub x3, x4, #1",
    "bic x1, x1, x3",
    "15:",
    "dc ivac, x1",
    "add x1, x1, x4",
    "cmp x1, x2",
    "b.lo 15b",
    "dsb sy",
    "tlbi vmalle1",
    "dsb nsh",
    "ic iallu",
    "dsb nsh",
    "isb",
    "columen_imm x1, {sctlr_boot}",
    "msr sctlr_el1, x1",
    "isb",
    // The MMU is on: to the upper half, its stack and vectors, and the
    // image's `columen_aarch64_main(tree, entered, image, tree_bytes)`.
    "columen_addr x1, __columen_stack_top",
    "mov sp, x1",
    // This core's state page, by which the vectors find its fault
    // stack and `Core::to_el0` its call stack, before any vector can
    // be taken.
    "columen_addr x1, __columen_core_state",
    "msr tpidr_el1, x1",
    "columen_addr x1, columen_vectors",
    "msr vbar_el1, x1",
    "isb",
    "mov x0, x19",
    "mov x1, x20",
    "mov x2, x21",
    "mov x3, x22",
    "columen_addr x4, columen_aarch64_main",
    "blr x4",
    "5:",
    "wfi",
    "b 5b",
    "99:",
    "wfi",
    "b 99b",
    // Where PSCI's `CPU_ON` starts every other core, with the MMU off
    // at EL2 or EL1 and the physical address of its state page in x0.
    // The boot core wrote in that page, and cleaned to memory, the
    // page's link address (`STATE_SELF`) and the kernel's top table
    // (`STATE_ROOT`). Nothing here writes memory: the caches' lines the
    // firmware may have left are the boot core's to mind, and it
    // invalidated the image's at its own entry.
    ".balign 4",
    ".global columen_secondary_start",
    "columen_secondary_start:",
    "msr daifset, #0xf",
    "mov x19, x0",
    "mrs x20, CurrentEL",
    "cmp x20, #8",
    "b.ne 16f",
    "columen_imm x1, {sctlr_el2}",
    "msr sctlr_el2, x1",
    "isb",
    "adrp x23, 17f",
    "add x23, x23, :lo12:17f",
    "b columen_el2_step",
    "16:",
    "columen_imm x1, {sctlr_el1}",
    "msr sctlr_el1, x1",
    "isb",
    // At EL1, the MMU off: the kernel's tables in TTBR1, the boot's
    // identity map of the image's 2 MiB in TTBR0 for the instructions
    // up to the jump, as at the boot core's entry; then its stacks by
    // its state page, its vectors, and the image's
    // `columen_aarch64_secondary(state, entered)`.
    ".balign 4",
    "17:",
    "ldr x21, [x19, #{state_self}]",
    "ldr x22, [x19, #{state_root}]",
    "columen_imm x1, {mair}",
    "msr mair_el1, x1",
    "mrs x2, id_aa64mmfr0_el1",
    "and x2, x2, #0xf",
    "mov x3, #6",
    "cmp x2, x3",
    "csel x2, x2, x3, ls",
    "columen_imm x1, {tcr}",
    "orr x1, x1, x2, lsl #32",
    // TCR_EL1.AS where the ASIDs have sixteen bits (ASIDBits 0b0010):
    // without it the top eight are ignored and two spaces alias.
    "mrs x2, id_aa64mmfr0_el1",
    "ubfx x2, x2, #4, #4",
    "cmp x2, #2",
    "cset x3, eq",
    "orr x1, x1, x3, lsl #36",
    "msr tcr_el1, x1",
    "adrp x10, __columen_boot",
    "add x10, x10, :lo12:__columen_boot",
    "msr ttbr0_el1, x10",
    "msr ttbr1_el1, x22",
    "isb",
    "tlbi vmalle1",
    "dsb nsh",
    "ic iallu",
    "dsb nsh",
    "isb",
    "columen_imm x1, {sctlr_boot}",
    "msr sctlr_el1, x1",
    "isb",
    "sub x1, x21, #{call_below}",
    "mov sp, x1",
    "msr tpidr_el1, x21",
    "columen_addr x1, columen_vectors",
    "msr vbar_el1, x1",
    "isb",
    "mov x0, x21",
    "mov x1, x20",
    "columen_addr x4, columen_aarch64_secondary",
    "blr x4",
    "18:",
    "wfi",
    "b 18b",
    // `Core::load_kernel_root`: run at its physical address, through
    // the boot's identity map. x0 the kernel's top table, x1 a page of
    // zeros. No memory, no stack.
    ".balign 4",
    ".global columen_replace_kernel_root",
    "columen_replace_kernel_root:",
    "msr ttbr1_el1, x1",
    "isb",
    "tlbi vmalle1",
    "dsb nsh",
    "isb",
    "msr ttbr1_el1, x0",
    "isb",
    "ret",
    // The vectors. Each of the sixteen reads the syndrome, the
    // address it came from and the fault address, and calls the
    // image's function with its number. Nothing returns.
    ".macro columen_vector level, kind",
    ".balign 128",
    "mrs x0, esr_\\level",
    "mrs x1, elr_\\level",
    "mrs x2, far_\\level",
    "mov x3, #\\kind",
    // x7: the number of a call from EL0.
    "mov x4, x7",
    // x5: the stack pointer it came with, which may have run over.
    "mov x5, sp",
    // At EL1 the fault is told of on a stack of its own (A64-12), unless
    // it is that stack's: a fault while one is told of stops here.
    ".ifc \\level, el1",
    // The fault stack's top is the core's state page.
    "mrs x6, tpidr_el1",
    "sub x7, x6, x5",
    "cmp x7, #{fault_stack}",
    "b.lo 6f",
    "mov sp, x6",
    ".endif",
    "bl columen_aarch64_fault",
    "6:",
    "wfi",
    "b 6b",
    ".endm",
    ".balign 2048",
    ".global columen_vectors",
    "columen_vectors:",
    ".irp kind, 0,1,2,3,4",
    "columen_vector el1, \\kind",
    ".endr",
    // 5: an interrupt at EL1 with SP_EL1. The registers a call may
    // change are saved, the image's `columen_aarch64_irq()` takes it,
    // and what ran goes on.
    ".balign 128",
    "sub sp, sp, #{irq_frame}",
    "stp x0, x1, [sp, #0]",
    "b columen_irq_el1",
    ".irp kind, 6,7",
    "columen_vector el1, \\kind",
    ".endr",
    // 8: synchronous, from EL0 in AArch64: a trap or a fault of a
    // program's. Its registers are saved whole on the kernel's stack
    // (`Frame`), the image's `columen_aarch64_trap(frame, syndrome,
    // address)` decides, and what the frame then holds goes back.
    ".balign 128",
    "sub sp, sp, #{frame}",
    "stp x0, x1, [sp, #0]",
    "mov x1, xzr",
    "b columen_from_el0",
    // 9: an interrupt from EL0 in AArch64: saved whole as a trap is,
    // and handed to the same `columen_aarch64_trap` with a syndrome no
    // exception has (`ESR_EL1`'s top bits are RES0): `INTERRUPTED`.
    ".balign 128",
    "sub sp, sp, #{frame}",
    "stp x0, x1, [sp, #0]",
    "mov x1, #1",
    "b columen_from_el0",
    ".irp kind, 10,11,12,13,14,15",
    "columen_vector el1, \\kind",
    ".endr",
    ".balign 2048",
    "columen_vectors_el2:",
    ".irp kind, 16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31",
    "columen_vector el2, \\kind",
    ".endr",
    "columen_irq_el1:",
    "stp x2, x3, [sp, #16]",
    "stp x4, x5, [sp, #32]",
    "stp x6, x7, [sp, #48]",
    "stp x8, x9, [sp, #64]",
    "stp x10, x11, [sp, #80]",
    "stp x12, x13, [sp, #96]",
    "stp x14, x15, [sp, #112]",
    "stp x16, x17, [sp, #128]",
    "stp x18, x29, [sp, #144]",
    "mrs x0, elr_el1",
    "mrs x1, spsr_el1",
    "stp x30, x0, [sp, #160]",
    "str x1, [sp, #176]",
    "bl columen_aarch64_irq",
    "ldr x1, [sp, #176]",
    "ldp x30, x0, [sp, #160]",
    "msr elr_el1, x0",
    "msr spsr_el1, x1",
    "ldp x18, x29, [sp, #144]",
    "ldp x16, x17, [sp, #128]",
    "ldp x14, x15, [sp, #112]",
    "ldp x12, x13, [sp, #96]",
    "ldp x10, x11, [sp, #80]",
    "ldp x8, x9, [sp, #64]",
    "ldp x6, x7, [sp, #48]",
    "ldp x4, x5, [sp, #32]",
    "ldp x2, x3, [sp, #16]",
    "ldp x0, x1, [sp, #0]",
    "add sp, sp, #{irq_frame}",
    "eret",
    "dsb nsh",
    "isb",
    "columen_from_el0:",
    "stp x2, x3, [sp, #16]",
    "stp x4, x5, [sp, #32]",
    "stp x6, x7, [sp, #48]",
    "stp x8, x9, [sp, #64]",
    "stp x10, x11, [sp, #80]",
    "stp x12, x13, [sp, #96]",
    "stp x14, x15, [sp, #112]",
    "stp x16, x17, [sp, #128]",
    "stp x18, x19, [sp, #144]",
    "stp x20, x21, [sp, #160]",
    "stp x22, x23, [sp, #176]",
    "stp x24, x25, [sp, #192]",
    "stp x26, x27, [sp, #208]",
    "stp x28, x29, [sp, #224]",
    "str x30, [sp, #{x30_at}]",
    "mrs x0, sp_el0",
    "str x0, [sp, #{stack_at}]",
    "mrs x0, elr_el1",
    "str x0, [sp, #{instruction_at}]",
    "mrs x0, spsr_el1",
    "str x0, [sp, #{state_at}]",
    "mrs x0, tpidr_el0",
    "str x0, [sp, #{thread_at}]",
    // None of the program's values stays in a register while the
    // kernel runs, so none is speculated on.
    ".irp n, 3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30",
    "mov x\\n, xzr",
    ".endr",
    // A checking build (`vector-guard`) takes the vector registers from
    // EL1 too while the kernel runs (`FPEN = 00`), so that one of the
    // kernel's would fault (the kernel thread's guard, review A64-14);
    // the plain build leaves `FPEN` at `11` and pays nothing.
    ".if {guard}",
    "mov x3, #{cpacr_guarded}",
    "msr cpacr_el1, x3",
    "isb",
    "mov x3, xzr",
    ".endif",
    "mov x0, sp",
    "cbnz x1, 1f",
    "mrs x1, esr_el1",
    "mrs x2, far_el1",
    "b 2f",
    "1:",
    "movn x1, #0",
    "mov x2, xzr",
    "2:",
    "bl columen_aarch64_trap",
    // Back to EL0 with what the frame at `sp` holds, which only
    // `Frame::set` writes, from a `Clean`.
    ".global columen_back_to_el0",
    "columen_back_to_el0:",
    // And gives them back to the program as it goes.
    ".if {guard}",
    "mov x0, #{cpacr}",
    "msr cpacr_el1, x0",
    "isb",
    ".endif",
    "ldr x0, [sp, #{instruction_at}]",
    "msr elr_el1, x0",
    "ldr x0, [sp, #{state_at}]",
    "msr spsr_el1, x0",
    "ldr x0, [sp, #{stack_at}]",
    "msr sp_el0, x0",
    "ldr x0, [sp, #{thread_at}]",
    "msr tpidr_el0, x0",
    "ldr x30, [sp, #{x30_at}]",
    "ldp x2, x3, [sp, #16]",
    "ldp x4, x5, [sp, #32]",
    "ldp x6, x7, [sp, #48]",
    "ldp x8, x9, [sp, #64]",
    "ldp x10, x11, [sp, #80]",
    "ldp x12, x13, [sp, #96]",
    "ldp x14, x15, [sp, #112]",
    "ldp x16, x17, [sp, #128]",
    "ldp x18, x19, [sp, #144]",
    "ldp x20, x21, [sp, #160]",
    "ldp x22, x23, [sp, #176]",
    "ldp x24, x25, [sp, #192]",
    "ldp x26, x27, [sp, #208]",
    "ldp x28, x29, [sp, #224]",
    "ldp x0, x1, [sp, #0]",
    "add sp, sp, #{frame}",
    "eret",
    // Never run: a barrier only to a core that speculates past the
    // ERET.
    "dsb nsh",
    "isb",
    ".popsection",
    hcr = const el2::hcr(false),
    hcr_e2h = const el2::hcr(true),
    e2h_bit = const el2::HCR_E2H.trailing_zeros(),
    cnthctl = const el2::CNTHCTL,
    cnthctl_e2h = const el2::CNTHCTL_E2H,
    cptr = const el2::CPTR,
    cptr_e2h = const el2::CPTR_E2H,
    cntvoff = const el2::CNTVOFF,
    icc_sre = const el2::ICC_SRE,
    mdcr = const el2::MDCR_TRAPS,
    vttbr = const el2::VTTBR,
    sctlr_el1 = const el2::SCTLR_EL1,
    sctlr_el2 = const el2::SCTLR_EL2,
    spsr = const el2::SPSR,
    image_block = const tables::BOOT_IMAGE_BLOCK,
    device_block = const tables::BOOT_DEVICE_BLOCK,
    tree_block = const tables::BOOT_TREE_BLOCK,
    mair = const tables::MAIR,
    tcr = const tables::TCR,
    sctlr_boot = const control::BOOT,
    top = const 511 * 8,
    image_index = const index(tables::KERNEL, 30),
    image_low = const index(tables::KERNEL, 21),
    devices_index = const index(tables::DEVICES, 30),
    tree_index = const index(tables::TREE, 30),
    frame = const core::mem::size_of::<crate::Frame>(),
    irq_frame = const 192,
    fault_stack = const 0x3000,
    state_self = const crate::STATE_SELF,
    state_root = const crate::STATE_ROOT,
    call_below = const crate::CALL_BELOW,
    x30_at = const 30 * 8,
    stack_at = const columen_abi::aarch64::STACK_WORD * 8,
    instruction_at = const columen_abi::aarch64::INSTRUCTION_WORD * 8,
    state_at = const columen_abi::aarch64::STATE_WORD * 8,
    thread_at = const columen_abi::aarch64::THREAD_WORD * 8,
    guard = const if cfg!(feature = "vector-guard") { 1 } else { 0 },
    cpacr = const control::CPACR,
    cpacr_guarded = const control::CPACR_GUARDED,
);
