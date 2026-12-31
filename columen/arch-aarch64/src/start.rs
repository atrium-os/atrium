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
//! `ERET`s to EL1h. At EL1 it takes the image's stack and vectors and
//! calls the image's `columen_aarch64_main(device_tree, entered)`, where
//! `entered` is `CurrentEL` as the core came in. Every exception goes
//! to the image's `columen_aarch64_fault(syndrome, at, address, kind,
//! number)`, `kind` the vector's number (0 to 15), plus 16 for one taken
//! at EL2, and `number` what `x7` held (a call's number, from EL0).
//!
//! The image's linker script gives `__columen_stack_top`, the end of
//! the boot core's stack, 16-aligned, and `__columen_writable` to
//! `__columen_image_end`, all the image writes before its MMU is on.
//!
//! Only the kernel's image has this code.

use columen_hal::aarch64::el2;
use core::arch::global_asm;

global_asm!(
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
    "ldr x1, ={sctlr_el2}",
    "msr sctlr_el2, x1",
    "b 9f",
    "8:",
    "ldr x1, ={sctlr_el1}",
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
    // At EL2. A vector table that stops on anything, while this runs
    // and after.
    "adrp x1, columen_vectors_el2",
    "add x1, x1, :lo12:columen_vectors_el2",
    "msr vbar_el2, x1",
    "isb",
    // E2H: written 0; where it reads back 1 it is fixed, and the
    // registers below take their VHE layout.
    "ldr x1, ={hcr}",
    "msr hcr_el2, x1",
    "isb",
    "mrs x2, hcr_el2",
    "tbz x2, #{e2h_bit}, 2f",
    "ldr x1, ={hcr_e2h}",
    "msr hcr_el2, x1",
    "isb",
    "ldr x1, ={cnthctl_e2h}",
    "msr cnthctl_el2, x1",
    "ldr x1, ={cptr_e2h}",
    "msr cptr_el2, x1",
    "b 4f",
    "2:",
    "ldr x1, ={cnthctl}",
    "msr cnthctl_el2, x1",
    "ldr x1, ={cptr}",
    "msr cptr_el2, x1",
    "4:",
    "ldr x1, ={cntvoff}",
    "msr cntvoff_el2, x1",
    "ldr x1, ={icc_sre}",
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
    "ldr x2, ={mdcr}",
    "orr x1, x1, x2",
    "msr mdcr_el2, x1",
    "ldr x1, ={vttbr}",
    "msr vttbr_el2, x1",
    "mrs x1, midr_el1",
    "msr vpidr_el2, x1",
    "mrs x1, mpidr_el1",
    "msr vmpidr_el2, x1",
    "ldr x1, ={sctlr_el1}",
    "msr sctlr_el1, x1",
    "adrp x1, 3f",
    "add x1, x1, :lo12:3f",
    "msr elr_el2, x1",
    "ldr x1, ={spsr}",
    "msr spsr_el2, x1",
    "isb",
    "eret",
    // Never run: a barrier only to a core that speculates past the
    // ERET.
    "dsb nsh",
    "isb",
    // At EL1, from the firmware or from the step.
    ".balign 4",
    "3:",
    "adrp x1, __columen_stack_top",
    "add x1, x1, :lo12:__columen_stack_top",
    "mov sp, x1",
    "adrp x1, columen_vectors",
    "add x1, x1, :lo12:columen_vectors",
    "msr vbar_el1, x1",
    "isb",
    "mov x0, x19",
    "mov x1, x20",
    "bl columen_aarch64_main",
    "5:",
    "wfi",
    "b 5b",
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
    "bl columen_aarch64_fault",
    "6:",
    "wfi",
    "b 6b",
    ".endm",
    ".balign 2048",
    ".global columen_vectors",
    "columen_vectors:",
    ".irp kind, 0,1,2,3,4,5,6,7",
    "columen_vector el1, \\kind",
    ".endr",
    // 8: synchronous, from EL0 in AArch64: a trap or a fault of a
    // program's. Its registers are saved whole on the kernel's stack
    // (`Frame`), the image's `columen_aarch64_trap(frame, syndrome,
    // address)` decides, and what the frame then holds goes back.
    ".balign 128",
    "sub sp, sp, #{frame}",
    "stp x0, x1, [sp, #0]",
    "b columen_from_el0",
    ".irp kind, 9,10,11,12,13,14,15",
    "columen_vector el1, \\kind",
    ".endr",
    ".balign 2048",
    "columen_vectors_el2:",
    ".irp kind, 16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31",
    "columen_vector el2, \\kind",
    ".endr",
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
    "mov x0, sp",
    "mrs x1, esr_el1",
    "mrs x2, far_el1",
    "bl columen_aarch64_trap",
    // Back to EL0 with what the frame at `sp` holds, which only
    // `Frame::set` writes, from a `Clean`.
    ".global columen_back_to_el0",
    "columen_back_to_el0:",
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
    ".ltorg",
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
    frame = const core::mem::size_of::<crate::Frame>(),
    x30_at = const 30 * 8,
    stack_at = const columen_abi::aarch64::STACK_WORD * 8,
    instruction_at = const columen_abi::aarch64::INSTRUCTION_WORD * 8,
    state_at = const columen_abi::aarch64::STATE_WORD * 8,
    thread_at = const columen_abi::aarch64::THREAD_WORD * 8,
);
