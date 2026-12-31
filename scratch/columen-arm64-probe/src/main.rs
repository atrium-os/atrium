#![no_std]
#![no_main]
use core::arch::{asm, global_asm};
use core::fmt::Write;

global_asm!(r#"
.section .text.head, "ax"
.global _start
_start:
    b 1f
    .word 0
    .quad 0x80000          // text_offset
    .quad __end - _start   // image_size
    .quad 2                // flags: LE, 4K pages
    .quad 0, 0, 0
    .word 0x644d5241       // ARM\x64
    .word 0
1:  ldr x1, =__stack_top
    mov sp, x1
    ldr x1, =vectors
    msr vbar_el1, x1
    isb
    bl kmain
2:  wfe
    b 2b

.balign 2048
.global vectors
vectors:
    .rept 8              // current EL: SP0 x4, SPx x4
    b fault_el1
    .balign 128
    .endr
    // lower EL, AArch64: sync, irq, fiq, serror
    b from_el0
    .balign 128
    .rept 3
    b fault_el1
    .balign 128
    .endr
    .rept 4
    b fault_el1
    .balign 128
    .endr

from_el0:
    mov x0, x7
    mrs x1, esr_el1
    mrs x2, elr_el1
    ldr x3, =__stack_top
    mov sp, x3
    b svc_from_el0

fault_el1:
    mrs x0, esr_el1
    mrs x1, elr_el1
    mrs x2, far_el1
    b el1_fault

// EL0 code, run through the user alias (EL0 read-only, EL1 never executes).
.balign 4096
.global user_code
user_code:
    mov x7, #42
    mov x0, #7
    svc #0
3:  b 3b
"#);

const UART: usize = 0x0b00_0000;
struct Uart;
impl Write for Uart {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for b in s.bytes() {
            unsafe {
                while core::ptr::read_volatile((UART + 0x18) as *const u32) & (1 << 5) != 0 {}
                core::ptr::write_volatile(UART as *mut u32, b as u32);
            }
        }
        Ok(())
    }
}
macro_rules! say { ($($t:tt)*) => { let _ = writeln!(Uart, $($t)*); } }
macro_rules! sysreg { ($r:literal) => {{ let v: u64; unsafe { asm!(concat!("mrs {}, ", $r), out(reg) v) }; v }} }

#[repr(C, align(4096))]
struct Table([u64; 512]);
static mut L1: Table = Table([0; 512]);
static mut L2_RAM: Table = Table([0; 512]);

const USER_ALIAS: u64 = 0x8000_0000; // VA alias of RAM for EL0

fn psci_off() -> ! {
    unsafe { asm!("hvc #0", in("x0") 0x8400_0008u64, options(noreturn)) }
}

#[no_mangle]
extern "C" fn kmain(dtb: u64) -> ! {
    say!("columen-probe: hello from EL{}", (sysreg!("CurrentEL") >> 2) & 3);
    let mmfr0 = sysreg!("ID_AA64MMFR0_EL1");
    let tg4 = (mmfr0 >> 28) & 0xf;
    let tg16 = (mmfr0 >> 20) & 0xf;
    let tg64 = (mmfr0 >> 24) & 0xf;
    say!("dtb={dtb:#x} MIDR={:#x} MPIDR={:#x}", sysreg!("MIDR_EL1"), sysreg!("MPIDR_EL1"));
    say!("MMFR0={mmfr0:#x} PARange={} TGran4={} ({}) TGran16={} TGran64={}",
        mmfr0 & 0xf, tg4, if tg4 == 0 || tg4 == 1 { "supported" } else { "NOT supported" }, tg16, tg64);
    say!("MMFR1={:#x} MMFR2={:#x} PFR0={:#x} PFR1={:#x}",
        sysreg!("ID_AA64MMFR1_EL1"), sysreg!("ID_AA64MMFR2_EL1"),
        sysreg!("ID_AA64PFR0_EL1"), sysreg!("ID_AA64PFR1_EL1"));
    say!("ISAR2={:#x} MMFR3={:#x} DFR0={:#x}", sysreg!("ID_AA64ISAR2_EL1"), sysreg!("ID_AA64MMFR3_EL1"), sysreg!("ID_AA64DFR0_EL1"));
    say!("ISAR0={:#x} ISAR1={:#x} CNTFRQ={} CTR={:#x}",
        sysreg!("ID_AA64ISAR0_EL1"), sysreg!("ID_AA64ISAR1_EL1"), sysreg!("CNTFRQ_EL0"), sysreg!("CTR_EL0"));
    if tg4 == 0xf { say!("no 4K granule; stopping"); psci_off(); }

    // MAIR: attr0 = device nGnRE, attr1 = normal WB.
    let mair: u64 = 0x04 | (0xff << 8);
    unsafe {
        let l1 = &raw mut L1;
        let l2 = &raw mut L2_RAM;
        // L1[0]: 0..1GiB device block, EL1 RW, never executable.
        (*l1).0[0] = 0x0 | (1 << 10) | (0 << 2) | (1 << 54) | (1 << 53) | 0b01;
        // L1[1]: RAM 1..2GiB as 2MiB blocks, EL1 RWX (EL0 no access), inner shareable.
        for i in 0..512u64 {
            (*l2).0[i as usize] = (0x4000_0000 + (i << 21)) | (1 << 10) | (3 << 8) | (1 << 2) | (1 << 54) | 0b01;
        }
        (*l1).0[0x4000_0000 >> 30] = (l2 as u64) | 0b11;
        // L1[2]: user alias of RAM, 1GiB block, AP=11 (RO at EL0 and EL1), PXN, nG.
        (*l1).0[(USER_ALIAS >> 30) as usize] =
            0x4000_0000 | (1 << 11) | (1 << 10) | (3 << 8) | (3 << 6) | (1 << 2) | (1 << 53) | 0b01;
        // TCR: T0SZ=25 (39-bit, start at L1), 4K granule, WB caches, inner shareable, IPS from PARange.
        let ips = (mmfr0 & 0x7).min(5);
        let tcr: u64 = 25 | (1 << 8) | (1 << 10) | (3 << 12) | (0 << 14) | (1 << 23) | (ips << 32);
        asm!(
            "dsb ish",
            "msr mair_el1, {mair}",
            "msr tcr_el1, {tcr}",
            "msr ttbr0_el1, {ttbr}",
            "isb",
            "tlbi vmalle1",
            "dsb ish",
            "isb",
            "mrs {t}, sctlr_el1",
            "orr {t}, {t}, #1",        // M
            "orr {t}, {t}, #(1 << 2)", // C
            "orr {t}, {t}, #(1 << 12)",// I
            "msr sctlr_el1, {t}",
            "isb",
            mair = in(reg) mair, tcr = in(reg) tcr, ttbr = in(reg) l1 as u64, t = out(reg) _,
        );
    }
    say!("MMU on with 4 KiB granule, 39-bit VA; SCTLR={:#x}", sysreg!("SCTLR_EL1"));

    extern "C" { static user_code: u8; }
    let entry = &raw const user_code as u64 - 0x4000_0000 + USER_ALIAS;
    say!("to EL0 at {entry:#x}");
    unsafe {
        asm!(
            "msr elr_el1, {e}",
            "msr spsr_el1, xzr",   // EL0t, interrupts unmasked
            "eret",
            e = in(reg) entry, options(noreturn),
        );
    }
}

#[no_mangle]
extern "C" fn svc_from_el0(x7: u64, esr: u64, elr: u64) -> ! {
    say!("back in EL1: SVC from EL0, EC={:#x} imm={} x7={x7} elr={elr:#x}", esr >> 26, esr & 0xffff);
    say!("columen-probe: PASS");
    psci_off();
}

#[no_mangle]
extern "C" fn el1_fault(esr: u64, elr: u64, far: u64) -> ! {
    say!("EL1 fault: ESR={esr:#x} EC={:#x} ELR={elr:#x} FAR={far:#x}", esr >> 26);
    psci_off();
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! { psci_off() }
