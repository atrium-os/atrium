//! Columen on arm64: the primitives (hardware layer design, decision
//! H-D1; the note on arm64, `docs/spec/columen-arm64.md`).
//!
//! With `columen-arch-x86_64`, the only crates of the kernel with
//! `unsafe` code. Each `unsafe` block is one instruction or one access
//! to memory, has a `SAFETY:` comment, and is counted in
//! `columen/TRUSTED.md`. Nothing here decides anything: which value goes
//! into a control register is in `columen_hal::aarch64`, in safe code
//! under test on a host.
//!
//! What the type system cannot say is said once, at `Core::take`:
//! whoever calls it promises the machine is in the state the
//! primitives need. Everything else is a safe method on the values
//! made there.
#![no_std]
#![cfg(target_arch = "aarch64")]

use columen_hal::aarch64::asid::{self, Step};
use columen_hal::aarch64::control::{self, Sctlr};
use columen_hal::aarch64::el2::Conduit;
use columen_hal::aarch64::fdt::Ranges;
use columen_hal::aarch64::order::{self, Domain, Kind, Plan, Tlbi};
use columen_hal::aarch64::registers::{Clean, Registers, WORDS};
#[cfg(feature = "entry")]
use columen_hal::aarch64::tables::KernelRoot;
use columen_hal::aarch64::tables::{Mair, Memory, Root, Tcr};
use columen_hal::aarch64::{gic, lines};
use columen_hal::ram::{Order, Words};
use core::arch::asm;

#[cfg(feature = "entry")]
pub mod start;

/// The syndrome `columen_aarch64_trap` is given for an interrupt taken
/// from EL0, in place of `ESR_EL1`, whose top byte no exception sets.
pub const INTERRUPTED: u64 = u64::MAX;
// The vector writes it as `MOVN x1, #0`.
const _: () = assert!(INTERRUPTED == !0);

/// One processor core, in the kernel's hands, at EL1.
#[derive(Debug)]
pub struct Core(());

/// A system register this crate writes, each one the hardware layer
/// decides the value of (`columen_hal::aarch64::control`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sys {
    /// `CNTKCTL_EL1`: what EL0 may do with the counter and timers.
    Cntkctl,
    /// `PMUSERENR_EL0`: what EL0 may do with the performance monitors.
    Pmuserenr,
    /// `MDSCR_EL1`: the debug controls.
    Mdscr,
    /// `CPACR_EL1`: who may use the vector registers.
    Cpacr,
    /// `CNTV_CTL_EL0`: the virtual timer's control.
    CntvCtl,
    /// `CNTV_TVAL_EL0`: the virtual timer's count down.
    CntvTval,
    /// `CNTV_CVAL_EL0`: the count the virtual timer fires at.
    CntvCval,
    /// `TPIDRRO_EL0`: EL0 reads it and cannot write it. Not one of a
    /// thread's words, so written 0 at boot: its reset value is
    /// unknown (review of 23e455d41).
    Tpidrro,
}

/// A register this crate only reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Id {
    /// `CurrentEL`.
    CurrentEl,
    /// `SCTLR_EL1`, written only as `control::Sctlr` ([`Core::write_sctlr`]).
    Sctlr,
    /// `MIDR_EL1`.
    Midr,
    /// `MPIDR_EL1`.
    Mpidr,
    /// `ID_AA64PFR0_EL1`.
    Pfr0,
    /// `ID_AA64PFR1_EL1`.
    Pfr1,
    /// `ID_AA64MMFR0_EL1`.
    Mmfr0,
    /// `ID_AA64DFR0_EL1`.
    Dfr0,
    /// `CNTFRQ_EL0`: the counter's rate.
    Cntfrq,
    /// `CNTVCT_EL0`: the virtual count.
    Cntvct,
    /// `ID_AA64ISAR0_EL1`, for `RNDR` (`columen_hal::aarch64::features`).
    Isar0,
    /// `DAIF`: which exceptions are masked now.
    Daif,
    /// `TTBR0_EL1`: the program's tables, as `Core::load_root` loaded
    /// them.
    Ttbr0,
    /// `TTBR1_EL1`: the kernel's tables.
    Ttbr1,
    /// `TCR_EL1`, as the entry wrote it.
    Tcr,
    /// `TPIDR_EL1`: where this core's state page is, at its link
    /// address ([`STATE_SELF`]). Written only by the entry
    /// (`start`), as the vectors and [`Core::to_el0`] find the core's
    /// stacks by it.
    Own,
}

/// Where this core's state page is ([`Id::Own`]), without a [`Core`]:
/// for what reads the core's own words.
#[must_use]
pub fn own() -> u64 {
    let value: u64;
    // SAFETY: reading a system register at EL1 changes nothing.
    unsafe { asm!("mrs {}, tpidr_el1", out(reg) value, options(nomem, nostack)) };
    value
}

/// A core's stacks and state page lie together, in this order: a guard
/// page, the call stack, a guard page, the fault stack of
/// [`FAULT_STACK`] bytes, then the state page, at `TPIDR_EL1`. Its call
/// stack's top is this far below the state page.
pub const CALL_BELOW: u64 = 0x3000;
/// The fault stack's bytes, below the state page.
pub const FAULT_STACK: u64 = 0x2000;
/// Where in a core's state page the entry of a core started by PSCI
/// finds the page's own link address ([`Id::Own`] from then on), and
/// the kernel's top table for `TTBR1_EL1`: read with the MMU off, so
/// written to memory first (`Core::clean`).
pub const STATE_SELF: u64 = 0xff0;
/// The kernel's top table, as above.
pub const STATE_ROOT: u64 = 0xff8;

/// The bytes of a thread's vector registers as [`Core::save_vectors`]
/// keeps them: 32 of 16, then `FPCR` and `FPSR`
/// (`columen_abi::aarch64::NEON_SAVED`).
pub const VECTORS: u64 = 528;
/// `CPACR_EL1` while the kernel runs: closed to EL1 as well in a
/// checking build (`vector-guard`).
pub const AT_REST: u64 = if cfg!(feature = "vector-guard") {
    control::CPACR_GUARDED
} else {
    control::CPACR
};
const _: () = assert!(VECTORS == columen_abi::aarch64::NEON_SAVED);

impl Core {
    /// The core this code runs on.
    ///
    /// # Safety
    /// The caller runs at EL1 on this core with `DAIF` masked, and no
    /// other value made here for this core is in use.
    #[must_use]
    pub const unsafe fn take() -> Core {
        Core(())
    }

    /// Write a control register, then `ISB`, so what follows runs
    /// under the new value. `PMUSERENR_EL0` only where the processor has
    /// the performance monitors (`columen_hal::aarch64::control::has_pmu`):
    /// elsewhere it is an undefined instruction.
    pub fn write(&mut self, register: Sys, value: u64) {
        match register {
            // SAFETY: what EL0 may read of the counter; nothing of the
            // kernel's changes.
            Sys::Cntkctl => unsafe {
                asm!("msr cntkctl_el1, {}", "isb", in(reg) value, options(nostack))
            },
            // SAFETY: what EL0 may do with the performance monitors.
            Sys::Pmuserenr => unsafe {
                asm!("msr pmuserenr_el0, {}", "isb", in(reg) value, options(nostack))
            },
            // SAFETY: debug controls; the kernel does not debug itself.
            Sys::Mdscr => unsafe {
                asm!("msr mdscr_el1, {}", "isb", in(reg) value, options(nostack))
            },
            // SAFETY: who may use the vector registers. The kernel is
            // built without them, so taking them from EL1 changes
            // nothing it runs.
            Sys::Cpacr => unsafe {
                asm!("msr cpacr_el1, {}", "isb", in(reg) value, options(nostack))
            },
            // SAFETY: the virtual timer's control; it interrupts only
            // where the interrupt controller lets it, and DAIF is masked.
            Sys::CntvCtl => unsafe {
                asm!("msr cntv_ctl_el0, {}", "isb", in(reg) value, options(nostack))
            },
            // SAFETY: the virtual timer's count; as above.
            Sys::CntvTval => unsafe {
                asm!("msr cntv_tval_el0, {}", "isb", in(reg) value, options(nostack))
            },
            // SAFETY: the virtual timer's count; as above.
            Sys::CntvCval => unsafe {
                asm!("msr cntv_cval_el0, {}", "isb", in(reg) value, options(nostack))
            },
            // SAFETY: a word EL0 may read; nothing of the kernel's.
            Sys::Tpidrro => unsafe {
                asm!("msr tpidrro_el0, {}", "isb", in(reg) value, options(nostack))
            },
        }
    }

    /// Read a control register back.
    #[must_use]
    pub fn read(&self, register: Sys) -> u64 {
        let value: u64;
        match register {
            // SAFETY: reading a system register at EL1 changes nothing.
            Sys::Cntkctl => unsafe {
                asm!("mrs {}, cntkctl_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Sys::Pmuserenr => unsafe {
                asm!("mrs {}, pmuserenr_el0", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Sys::Mdscr => unsafe {
                asm!("mrs {}, mdscr_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Sys::Cpacr => unsafe {
                asm!("mrs {}, cpacr_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Sys::CntvCtl => unsafe {
                asm!("mrs {}, cntv_ctl_el0", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Sys::CntvTval => unsafe {
                asm!("mrs {}, cntv_tval_el0", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Sys::CntvCval => unsafe {
                asm!("mrs {}, cntv_cval_el0", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Sys::Tpidrro => unsafe {
                asm!("mrs {}, tpidrro_el0", out(reg) value, options(nomem, nostack))
            },
        }
        value
    }

    /// Read an identification or status register.
    #[must_use]
    pub fn id(&self, register: Id) -> u64 {
        let value: u64;
        match register {
            // SAFETY: reading a system register at EL1 changes nothing.
            Id::CurrentEl => unsafe {
                asm!("mrs {}, CurrentEL", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Id::Sctlr => unsafe {
                asm!("mrs {}, sctlr_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Id::Midr => unsafe {
                asm!("mrs {}, midr_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Id::Mpidr => unsafe {
                asm!("mrs {}, mpidr_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Id::Pfr0 => unsafe {
                asm!("mrs {}, id_aa64pfr0_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Id::Pfr1 => unsafe {
                asm!("mrs {}, id_aa64pfr1_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Id::Mmfr0 => unsafe {
                asm!("mrs {}, id_aa64mmfr0_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Id::Dfr0 => unsafe {
                asm!("mrs {}, id_aa64dfr0_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Id::Cntfrq => unsafe {
                asm!("mrs {}, cntfrq_el0", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above; `ISB` first, so the count is not read
            // ahead of what came before it.
            // Not `nomem`: the read stays where it is among atomics, the
            // lock's and the words another core wrote, which the
            // exchange of counters and the time told under the lock
            // depend on.
            Id::Cntvct => unsafe {
                asm!("isb", "mrs {}, cntvct_el0", out(reg) value, options(nostack))
            },
            // SAFETY: as above.
            Id::Isar0 => unsafe {
                asm!("mrs {}, id_aa64isar0_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Id::Daif => unsafe { asm!("mrs {}, daif", out(reg) value, options(nomem, nostack)) },
            // SAFETY: as above.
            Id::Ttbr0 => unsafe {
                asm!("mrs {}, ttbr0_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Id::Ttbr1 => unsafe {
                asm!("mrs {}, ttbr1_el1", out(reg) value, options(nomem, nostack))
            },
            // SAFETY: as above.
            Id::Tcr => unsafe { asm!("mrs {}, tcr_el1", out(reg) value, options(nomem, nostack)) },
            // SAFETY: as above.
            Id::Own => unsafe {
                asm!("mrs {}, tpidr_el1", out(reg) value, options(nomem, nostack))
            },
        }
        value
    }

    /// A call to the firmware by the given conduit (SMC Calling
    /// Convention, fast call): `x0` to `x3` in, `x0` out.
    ///
    /// The caller has checked, as `columen_hal::aarch64::el2` decides,
    /// that the conduit reaches firmware from where the kernel runs: a
    /// conduit that reaches nothing is an undefined instruction, which
    /// the kernel stops at.
    pub fn firmware(&mut self, conduit: Conduit, x: [u64; 4]) -> u64 {
        let [mut x0, x1, x2, x3] = x;
        match conduit {
            // SAFETY: the firmware's fast calls keep every register but
            // x0 to x17, which are named as clobbered; it changes no
            // memory of the kernel's. A call that powers the core off
            // or the machine down does not return.
            Conduit::Hvc => unsafe {
                asm!("hvc #0", inout("x0") x0, inout("x1") x1 => _, inout("x2") x2 => _, inout("x3") x3 => _,
                    out("x4") _, out("x5") _, out("x6") _, out("x7") _, out("x8") _, out("x9") _,
                    out("x10") _, out("x11") _, out("x12") _, out("x13") _, out("x14") _, out("x15") _,
                    out("x16") _, out("x17") _, options(nostack))
            },
            // SAFETY: as above, by SMC.
            Conduit::Smc => unsafe {
                asm!("smc #0", inout("x0") x0, inout("x1") x1 => _, inout("x2") x2 => _, inout("x3") x3 => _,
                    out("x4") _, out("x5") _, out("x6") _, out("x7") _, out("x8") _, out("x9") _,
                    out("x10") _, out("x11") _, out("x12") _, out("x13") _, out("x14") _, out("x15") _,
                    out("x16") _, out("x17") _, options(nostack))
            },
        }
        x0
    }

    /// What was written to tables is seen by the walker and every
    /// translation of this core's is forgotten: `DSB ISH`, `TLBI
    /// VMALLE1`, `DSB ISH`, `ISB`.
    pub fn tables_changed(&mut self) {
        // SAFETY: barriers and an invalidation of this core's
        // translations change no memory; what is mapped after it is
        // what the tables say, which the caller made.
        unsafe {
            asm!(
                "dsb ish",
                "tlbi vmalle1",
                "dsb ish",
                "isb",
                options(nostack, preserves_flags)
            )
        }
    }

    /// Write `SCTLR_EL1` with a value the hardware layer made
    /// (`control::sctlr`), then `ISB`, and forget every translation, as
    /// `WXN` may be held with them. Only a value with the MMU on: the
    /// entry turned it on (`start`) and the kernel runs in the upper
    /// half, which is nothing with it off. False, and nothing written,
    /// for one without.
    #[must_use]
    pub fn write_sctlr(&mut self, value: Sctlr) -> bool {
        if !value.mmu() {
            return false;
        }
        let value = value.value();
        // SAFETY: a `Sctlr` is made only by `control::sctlr`, whose every
        // bit is decided; with the MMU on, as it already is, what runs
        // next runs where it did.
        unsafe { asm!("msr sctlr_el1, {}", "isb", in(reg) value, options(nostack)) }
        self.tables_changed();
        true
    }

    /// Write `MAIR_EL1` with the hardware layer's attributes, then `ISB`.
    pub fn write_mair(&mut self, value: Mair) {
        let value = value.value();
        // SAFETY: the one value `tables::mair` makes, the attributes every
        // table's entries are made for; nothing in memory changes.
        unsafe { asm!("msr mair_el1, {}", "isb", in(reg) value, options(nostack)) }
    }

    /// Write `TCR_EL1` with the hardware layer's table format, then `ISB`.
    pub fn write_tcr(&mut self, value: Tcr) {
        let value = value.value();
        // SAFETY: a `Tcr` is made only by `tables::tcr`, the format every
        // table `tables::kernel` and `tables::user` write is in, the one
        // the entry loaded; nothing in memory changes.
        unsafe { asm!("msr tcr_el1, {}", "isb", in(reg) value, options(nostack)) }
    }

    /// Load `TTBR0_EL1` with a program's top table the hardware layer
    /// made ([`Root`]: only `tables::user` makes one), ASID 0, and forget
    /// every translation: the boot's identity map goes with it.
    pub fn load_root(&mut self, root: &Root) {
        let value = root.address();
        // SAFETY: the kernel runs in the upper half (`TTBR1_EL1`), so
        // what runs goes on running; the lower half then holds the
        // program's pages alone, as `tables::user` decides.
        unsafe { asm!("msr ttbr0_el1, {}", "isb", in(reg) value, options(nostack)) }
        self.tables_changed();
    }

    /// Load `TTBR0_EL1` with a program's top table that the kernel
    /// proper built from its objects (`Hardware::load_root`), by the
    /// steps `columen_hal::aarch64::asid::load` decided, in their order:
    /// for a space that shares ASID 0, the empty root, `ISB`, `TLBI
    /// ASIDE1`, `DSB NSH`, the space's root, `ISB`. Nothing else runs
    /// between them, and the kernel touches no program's address until
    /// it returns to one.
    ///
    /// # Safety
    /// Every root in `steps` is the physical address of a top table
    /// that the kernel's objects hold, whose entries map only memory
    /// the kernel gave the program, as user pages (the core's rules for
    /// tables), or a table of zeros.
    pub unsafe fn load_program_root(&mut self, steps: &asid::Steps) {
        for step in steps.iter().flatten() {
            match *step {
                // SAFETY: the kernel runs in the upper half
                // (`TTBR1_EL1`), so what runs goes on running; what the
                // lower half holds is the caller's to answer for.
                Step::Root(value) => unsafe {
                    asm!("msr ttbr0_el1, {}", in(reg) value, options(nostack, preserves_flags))
                },
                // SAFETY: a barrier; nothing in memory changes.
                Step::Isb => unsafe { asm!("isb", options(nostack, preserves_flags)) },
                // SAFETY: forgetting this core's translations for a
                // number only makes it walk the tables again.
                Step::Forget(number) => unsafe {
                    asm!(
                        "tlbi aside1, {}",
                        in(reg) u64::from(number) << 48,
                        options(nostack, preserves_flags)
                    )
                },
                // SAFETY: a barrier; nothing in memory changes.
                Step::Dsb => unsafe { asm!("dsb nsh", options(nostack, preserves_flags)) },
            }
        }
    }

    /// A plant's [`Core::load_program_root`] that forgets nothing, even
    /// of a shared number: `root` is `TTBR0_EL1`'s value, the table with
    /// its number (`asid::ttbr0`). Only what is forgotten for the core
    /// then clears its translations.
    ///
    /// # Safety
    /// As for [`Core::load_program_root`], and translations of the
    /// program's from before are still the tables' or the plant's to
    /// answer for.
    #[cfg(feature = "plant-no-forget")]
    pub unsafe fn load_program_root_keeping(&mut self, root: u64) {
        // SAFETY: as for `load_program_root`.
        unsafe { asm!("msr ttbr0_el1, {}", "isb", in(reg) root, options(nostack)) }
    }

    /// Load `TTBR1_EL1` with the kernel's top table ([`KernelRoot`]:
    /// only `tables::kernel` makes one) in place of the entry's: by the
    /// entry's `columen_replace_kernel_root`, which runs at its physical
    /// address through the boot's identity map, loads an empty table,
    /// forgets every translation, then loads `root`, so the image's
    /// 2 MiB block and its pages are never in the TLB together.
    ///
    /// # Safety
    /// The boot's identity map is still `TTBR0_EL1`'s (nothing has
    /// called [`Core::load_root`]), `delta` is the image's link address
    /// less its physical one, `empty` is the physical address of a page
    /// of zeros, and `root` maps the image at its link address as the
    /// entry's tables did.
    #[cfg(feature = "entry")]
    pub unsafe fn load_kernel_root(&mut self, root: &KernelRoot, empty: u64, delta: u64) {
        let place: *const u8 = start::replace_kernel_root();
        let physical = u64::try_from(place.addr()).unwrap_or(0).wrapping_sub(delta);
        // SAFETY: as the caller promises: the routine is reached through
        // the identity map, touches no memory and no stack, and returns
        // to the upper half, which `root` maps as it was.
        unsafe {
            asm!(
                "blr {at}",
                at = in(reg) physical,
                in("x0") root.address(),
                in("x1") empty,
                lateout("x30") _,
                options(nostack)
            )
        }
    }

    /// Go to EL0 with `registers`, every one of them: the kernel's stack
    /// starts again at its top, with a [`Frame`] of them there, and the
    /// way back from a trap (`columen_back_to_el0`) takes them. Comes
    /// back only by an exception, to the vectors.
    #[cfg(feature = "entry")]
    pub fn to_el0(&mut self, registers: &Clean) -> ! {
        let words = registers.registers().words();
        let from: *const u64 = words.as_ptr();
        // SAFETY: `Clean` is made only by
        // `columen_hal::aarch64::registers::clean` or `resume`, which keep
        // only what a program sets itself of the state, so the `ERET`
        // lands at EL0t with nothing masked; what EL0 can reach is what
        // the loaded tables give it, as the hardware layer decides
        // (`tables::leaf`). Nothing on the kernel's stack is used again:
        // this does not return. The words are copied from the last, as
        // the frame at the stack's top may be above them and overlap.
        unsafe {
            asm!(
                // x0: the words; x1 to x3 are free, never coming back.
                // The core's call stack, by its state page.
                "mrs x1, tpidr_el1",
                "sub x1, x1, #{below}",
                "sub sp, x1, #{frame}",
                "mov x2, #{words}",
                "2:",
                "sub x2, x2, #1",
                "ldr x3, [x0, x2, lsl #3]",
                "str x3, [sp, x2, lsl #3]",
                "cbnz x2, 2b",
                "b columen_back_to_el0",
                in("x0") from,
                below = const CALL_BELOW,
                frame = const core::mem::size_of::<Frame>(),
                words = const WORDS,
                options(noreturn),
            )
        }
    }

    /// Turn this core's GIC CPU interface on, with the values
    /// `columen_hal::aarch64::gic` decides: system registers, the
    /// priority mask, one group of priorities, one write to end an
    /// interrupt, Group 1 on. Interrupts still come only where `DAIF`
    /// lets them.
    pub fn interrupt_interface_on(&mut self) {
        // SAFETY: the CPU interface's own registers; with DAIF masked
        // no interrupt is taken, and the values are the hardware layer's.
        unsafe {
            asm!(
                "msr icc_sre_el1, {sre}",
                "isb",
                "msr icc_pmr_el1, {pmr}",
                "msr icc_bpr1_el1, {bpr}",
                "msr icc_ctlr_el1, {ctlr}",
                "msr icc_igrpen1_el1, {grp}",
                "isb",
                sre = in(reg) gic::SRE,
                pmr = in(reg) gic::PMR,
                bpr = in(reg) gic::BPR1,
                ctlr = in(reg) gic::CTLR,
                grp = in(reg) gic::IGRPEN1,
                options(nostack)
            )
        }
    }

    /// Whether an interrupt is pending at this core (`ISR_EL1.I`),
    /// masked or not.
    #[must_use]
    pub fn interrupt_pending(&self) -> bool {
        let isr: u64;
        // SAFETY: reading a status register changes nothing.
        unsafe { asm!("mrs {}, isr_el1", out(reg) isr, options(nomem, nostack)) };
        isr & 1 << 7 != 0
    }

    /// Take the interrupt pending at this core, if one is
    /// (`ICC_IAR1_EL1`, `gic::taken`): it is active until [`Core::ended`].
    pub fn take_interrupt(&mut self) -> Option<u32> {
        let iar: u64;
        // SAFETY: acknowledging an interrupt makes it active at this
        // core; nothing in memory changes.
        unsafe { asm!("mrs {}, icc_iar1_el1", out(reg) iar, options(nostack)) };
        gic::taken(iar)
    }

    /// The interrupt the CPU interface would give this core next
    /// (`ICC_HPPIR1_EL1`), taking nothing; none for a spurious one. For
    /// a test image's delays.
    #[must_use]
    pub fn highest_pending(&self) -> Option<u32> {
        let hppir: u64;
        // SAFETY: reading the highest priority pending interrupt changes
        // nothing.
        unsafe { asm!("mrs {}, icc_hppir1_el1", out(reg) hppir, options(nostack, nomem)) };
        gic::taken(hppir)
    }

    /// A random number from the processor's generator (`RNDR`), if it
    /// gave one. Asked only where `ID_AA64ISAR0_EL1.RNDR` says the
    /// processor has it: elsewhere it is an undefined instruction.
    #[must_use]
    pub fn random(&mut self) -> Option<u64> {
        let (value, failed): (u64, u64);
        // SAFETY: reads the generator; `NZCV.Z` says whether it gave a
        // number. Nothing in memory changes.
        unsafe {
            asm!(
                "mrs {v}, s3_3_c2_c4_0",
                "cset {f}, eq",
                v = out(reg) value,
                f = out(reg) failed,
                options(nomem, nostack)
            )
        };
        (failed == 0).then_some(value)
    }

    /// `ICC_CTLR_EL1`, for its `PRIbits` (`gic::priorities_fit`).
    #[must_use]
    pub fn interrupt_control(&self) -> u64 {
        let ctlr: u64;
        // SAFETY: reading a control register changes nothing.
        unsafe { asm!("mrs {}, icc_ctlr_el1", out(reg) ctlr, options(nomem, nostack)) };
        ctlr
    }

    /// Write `ICC_CTLR_EL1`, for a test image's probe of the GIC
    /// (`gic-probe`): its `EOImode` alone.
    #[cfg(feature = "gic-probe")]
    pub fn set_interrupt_control(&mut self, value: u64) {
        // SAFETY: the CPU interface's control; with DAIF masked no
        // interrupt is taken while it changes, and the probe writes the
        // value read back after it.
        unsafe { asm!("msr icc_ctlr_el1, {}", "isb", in(reg) value, options(nostack)) }
    }

    /// Deactivate an interrupt this core took whose priority was
    /// dropped (`ICC_DIR_EL1`; `EOImode = 1`).
    pub fn deactivate(&mut self, number: u32) {
        // SAFETY: deactivates the interrupt this core took; nothing in
        // memory changes.
        unsafe { asm!("msr icc_dir_el1, {}", "isb", in(reg) u64::from(number), options(nostack)) }
    }

    /// Let interrupts in (`DAIF.I` clear): the vector at EL1 takes them
    /// as the image says (`columen_aarch64_irq`).
    pub fn open_interrupts(&mut self) {
        // SAFETY: the vectors are loaded and the image's handler saves
        // what it may change; nothing in memory changes here.
        unsafe { asm!("msr daifclr, #2", options(nomem, nostack)) }
    }

    /// Keep interrupts out again (`DAIF.I` set).
    pub fn close_interrupts(&mut self) {
        // SAFETY: masking interrupts changes nothing else.
        unsafe { asm!("msr daifset, #2", options(nomem, nostack)) }
    }

    /// End an interrupt this core took as `ends` says, in order
    /// (`lines::End`): its priority dropped, then, unless it is a line
    /// held until `Ack`, deactivated. Deactivated, a level interrupt
    /// whose condition still holds is pending again at once, so its
    /// source is quieted first (`gic::TIMER_END` for the timer).
    pub fn end(&mut self, number: u32, ends: [Option<lines::End>; 2]) {
        for end in ends.into_iter().flatten() {
            match end {
                lines::End::Drop => self.dropped(number),
                lines::End::Deactivate => self.deactivate(number),
            }
        }
    }

    /// Drop the priority of an interrupt this core took
    /// (`ICC_EOIR1_EL1`); with `EOImode = 1` it stays active.
    pub fn dropped(&mut self, number: u32) {
        // SAFETY: ends the interrupt this core took; nothing in memory
        // changes.
        unsafe { asm!("msr icc_eoir1_el1, {}", "isb", in(reg) u64::from(number), options(nostack)) }
    }

    /// Send the software interrupt `ICC_SGI1R_EL1` names
    /// (`columen_hal::aarch64::gic::sgi`), after every write this core
    /// made is seen by the others (`DSB ISHST`): what the interrupt
    /// asks the other core to look at is there when it looks.
    pub fn sgi(&mut self, value: u64) {
        // SAFETY: a barrier, then an interrupt to another core, which
        // the kernel there takes as any other; nothing in memory changes.
        unsafe {
            asm!(
                "dsb ishst",
                "msr icc_sgi1r_el1, {}",
                "isb",
                in(reg) value,
                options(nostack, preserves_flags)
            )
        }
    }

    /// Save this core's vector registers, `q0` to `q31`, then `FPCR`
    /// and `FPSR`, into the area at virtual address `at`
    /// ([`VECTORS`] bytes), with `CPACR_EL1.FPEN` open (`11`) only
    /// around it (review A64-14). Each block is one instruction: four
    /// registers to a store, the pointer going on by 64.
    ///
    /// # Safety
    /// `at` is a multiple of 16 at which [`VECTORS`] bytes of the
    /// kernel's memory are mapped writable, hold no Rust object, and
    /// are the area of the thread whose registers these are.
    #[inline(never)]
    pub unsafe fn save_vectors(&mut self, at: u64) {
        self.write(Sys::Cpacr, control::CPACR_SAVING);
        let mut p = at;
        // SAFETY: (each block) by the contract, 64 bytes at `p` of the area;
        // the kernel is built without the vector registers, so nothing
        // it runs between these blocks changes one.
        unsafe {
            asm!(".arch_extension simd", "st1 {{v0.2d, v1.2d, v2.2d, v3.2d}}, [{p}], #64", p = inout(reg) p, options(nostack, preserves_flags))
        };
        // SAFETY: as above.
        unsafe {
            asm!(".arch_extension simd", "st1 {{v4.2d, v5.2d, v6.2d, v7.2d}}, [{p}], #64", p = inout(reg) p, options(nostack, preserves_flags))
        };
        // SAFETY: as above.
        unsafe {
            asm!(".arch_extension simd", "st1 {{v8.2d, v9.2d, v10.2d, v11.2d}}, [{p}], #64", p = inout(reg) p, options(nostack, preserves_flags))
        };
        // SAFETY: as above.
        unsafe {
            asm!(".arch_extension simd", "st1 {{v12.2d, v13.2d, v14.2d, v15.2d}}, [{p}], #64", p = inout(reg) p, options(nostack, preserves_flags))
        };
        // SAFETY: as above.
        #[cfg(not(feature = "plant-half-vector-save"))]
        unsafe {
            asm!(".arch_extension simd", "st1 {{v16.2d, v17.2d, v18.2d, v19.2d}}, [{p}], #64", p = inout(reg) p, options(nostack, preserves_flags))
        };
        // SAFETY: as above.
        #[cfg(not(feature = "plant-half-vector-save"))]
        unsafe {
            asm!(".arch_extension simd", "st1 {{v20.2d, v21.2d, v22.2d, v23.2d}}, [{p}], #64", p = inout(reg) p, options(nostack, preserves_flags))
        };
        // SAFETY: as above.
        #[cfg(not(feature = "plant-half-vector-save"))]
        unsafe {
            asm!(".arch_extension simd", "st1 {{v24.2d, v25.2d, v26.2d, v27.2d}}, [{p}], #64", p = inout(reg) p, options(nostack, preserves_flags))
        };
        // SAFETY: as above.
        #[cfg(not(feature = "plant-half-vector-save"))]
        unsafe {
            asm!(".arch_extension simd", "st1 {{v28.2d, v29.2d, v30.2d, v31.2d}}, [{p}], #64", p = inout(reg) p, options(nostack, preserves_flags))
        };
        // The plant `plant-half-vector-save` saves `q0` to `q15` alone.
        #[cfg(feature = "plant-half-vector-save")]
        {
            p = p.wrapping_add(256);
        }
        let (fpcr, fpsr): (u64, u64);
        // SAFETY: reading the vector unit's control and status, open
        // above, changes nothing.
        unsafe {
            asm!(".arch_extension fp", "mrs {}, fpcr", out(reg) fpcr, options(nomem, nostack, preserves_flags))
        };
        // SAFETY: as above.
        unsafe {
            asm!(".arch_extension fp", "mrs {}, fpsr", out(reg) fpsr, options(nomem, nostack, preserves_flags))
        };
        // SAFETY: the last 16 bytes of the area, by the contract.
        unsafe {
            asm!("stp {}, {}, [{}]", in(reg) fpcr, in(reg) fpsr, in(reg) p, options(nostack, preserves_flags))
        };
        self.write(Sys::Cpacr, AT_REST);
    }

    /// Load this core's vector registers from the area at virtual
    /// address `at`, as [`Core::save_vectors`] wrote it: every one of
    /// them, so that nothing of whoever ran here before is left. An
    /// area of zeros is a thread's first state (`FPCR` 0: round to
    /// nearest, no traps; `FPSR` 0).
    ///
    /// # Safety
    /// `at` is a multiple of 16 at which [`VECTORS`] bytes of the
    /// kernel's memory are mapped readable, the area of the thread
    /// about to run.
    #[inline(never)]
    pub unsafe fn load_vectors(&mut self, at: u64) {
        self.write(Sys::Cpacr, control::CPACR_SAVING);
        let mut p = at;
        // SAFETY: (each block) by the contract, 64 bytes at `p` of the area;
        // the registers written are the thread's, which the kernel
        // does not use.
        unsafe {
            asm!(".arch_extension simd", "ld1 {{v0.2d, v1.2d, v2.2d, v3.2d}}, [{p}], #64", p = inout(reg) p, out("v0") _, out("v1") _, out("v2") _, out("v3") _, options(readonly, nostack, preserves_flags))
        };
        // SAFETY: as above.
        unsafe {
            asm!(".arch_extension simd", "ld1 {{v4.2d, v5.2d, v6.2d, v7.2d}}, [{p}], #64", p = inout(reg) p, out("v4") _, out("v5") _, out("v6") _, out("v7") _, options(readonly, nostack, preserves_flags))
        };
        // SAFETY: as above.
        unsafe {
            asm!(".arch_extension simd", "ld1 {{v8.2d, v9.2d, v10.2d, v11.2d}}, [{p}], #64", p = inout(reg) p, out("v8") _, out("v9") _, out("v10") _, out("v11") _, options(readonly, nostack, preserves_flags))
        };
        // SAFETY: as above.
        unsafe {
            asm!(".arch_extension simd", "ld1 {{v12.2d, v13.2d, v14.2d, v15.2d}}, [{p}], #64", p = inout(reg) p, out("v12") _, out("v13") _, out("v14") _, out("v15") _, options(readonly, nostack, preserves_flags))
        };
        // SAFETY: as above.
        unsafe {
            asm!(".arch_extension simd", "ld1 {{v16.2d, v17.2d, v18.2d, v19.2d}}, [{p}], #64", p = inout(reg) p, out("v16") _, out("v17") _, out("v18") _, out("v19") _, options(readonly, nostack, preserves_flags))
        };
        // SAFETY: as above.
        unsafe {
            asm!(".arch_extension simd", "ld1 {{v20.2d, v21.2d, v22.2d, v23.2d}}, [{p}], #64", p = inout(reg) p, out("v20") _, out("v21") _, out("v22") _, out("v23") _, options(readonly, nostack, preserves_flags))
        };
        // SAFETY: as above.
        unsafe {
            asm!(".arch_extension simd", "ld1 {{v24.2d, v25.2d, v26.2d, v27.2d}}, [{p}], #64", p = inout(reg) p, out("v24") _, out("v25") _, out("v26") _, out("v27") _, options(readonly, nostack, preserves_flags))
        };
        // SAFETY: as above.
        unsafe {
            asm!(".arch_extension simd", "ld1 {{v28.2d, v29.2d, v30.2d, v31.2d}}, [{p}], #64", p = inout(reg) p, out("v28") _, out("v29") _, out("v30") _, out("v31") _, options(readonly, nostack, preserves_flags))
        };
        let (fpcr, fpsr): (u64, u64);
        // SAFETY: the last 16 bytes of the area, by the contract.
        unsafe {
            asm!("ldp {}, {}, [{}]", out(reg) fpcr, out(reg) fpsr, in(reg) p, options(readonly, nostack, preserves_flags))
        };
        // SAFETY: the vector unit's control, the thread's own; the
        // kernel does no floating point. Its RES0 bits are written as
        // the save read them, or as zeros.
        unsafe {
            asm!(".arch_extension fp", "msr fpcr, {}", in(reg) fpcr, options(nomem, nostack, preserves_flags))
        };
        // SAFETY: as above, the status.
        unsafe {
            asm!(".arch_extension fp", "msr fpsr, {}", in(reg) fpsr, options(nomem, nostack, preserves_flags))
        };
        self.write(Sys::Cpacr, AT_REST);
    }

    /// Forget on this core alone what `columen_hal::aarch64::asid`
    /// decided a record's answer forgets (`TLBI VAE1` or `ASIDE1`), then
    /// `DSB NSH` and `ISB`, before the core returns to a program. The
    /// table writes the record answers were made visible to every
    /// walker at the order (`DSB ISHST`).
    pub fn forget_number(&mut self, what: asid::Forgets) {
        match what {
            // SAFETY: forgetting translations of this core's only makes
            // it walk the tables again; nothing in memory changes.
            asid::Forgets::Page(operand) => unsafe {
                asm!(
                    "tlbi vae1, {}",
                    "dsb nsh",
                    "isb",
                    in(reg) operand,
                    options(nostack, preserves_flags)
                )
            },
            // SAFETY: as above.
            asid::Forgets::Number(operand) => unsafe {
                asm!(
                    "tlbi aside1, {}",
                    "dsb nsh",
                    "isb",
                    in(reg) operand,
                    options(nostack, preserves_flags)
                )
            },
        }
    }

    /// Write every cached line of `bytes` bytes at `at` (a link address
    /// of the kernel's) back to memory (`DC CVAC`, to the point of
    /// coherency), and wait until it is there: for what a core reads
    /// with its MMU off.
    pub fn clean(&mut self, at: u64, bytes: u64) {
        let ctr: u64;
        // SAFETY: reading the cache type changes nothing.
        unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };
        let line = 4u64 << ((ctr >> 16) & 0xf);
        let end = at.saturating_add(bytes);
        let mut line_at = at & !line.wrapping_sub(1);
        while line_at < end {
            // SAFETY: a clean writes back what the cache holds of the
            // line and changes no value; the address is mapped (the
            // caller's), so it does not fault.
            unsafe { asm!("dc cvac, {}", in(reg) line_at, options(nostack, preserves_flags)) };
            line_at = line_at.saturating_add(line);
        }
        // SAFETY: a barrier.
        unsafe { asm!("dsb sy", options(nostack, preserves_flags)) };
    }

    /// Wait for an interrupt or an event.
    pub fn wait(&mut self) {
        // SAFETY: `WFI` waits and changes nothing; with DAIF masked a
        // pending interrupt ends it all the same.
        unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) }
    }
}

/// A thread's registers as an entry from EL0 saved them on the kernel's
/// stack, in `columen_abi::aarch64`'s order, and as they go back: only
/// [`Frame::set`] writes them, from a `Clean`.
#[derive(Debug)]
#[repr(C, align(16))]
pub struct Frame {
    words: [u64; WORDS],
    rest: u64,
}

// The vector's offsets are the ABI's: x0 to x30 by number, then its
// four words (`start.rs` takes their places from `columen_abi`).
const _: () = assert!(
    core::mem::size_of::<Frame>() == 288
        && WORDS == 35
        && columen_abi::aarch64::STACK_WORD == 31
        && columen_abi::aarch64::THREAD_WORD == 34
        && core::mem::offset_of!(Frame, words) == 0
);

impl Frame {
    /// Where the frame of an entry from EL0 always is: the stack's top
    /// less one frame, as `to_el0` and every way to EL0 start it there.
    #[must_use]
    pub fn at_top(&self, stack_top: u64) -> bool {
        let here: *const Frame = self;
        u64::try_from(here.addr())
            .ok()
            .and_then(|a| a.checked_add(288))
            .is_some_and(|end| end == stack_top)
    }
}

impl Frame {
    /// What was saved.
    #[must_use]
    pub const fn saved(&self) -> Registers {
        Registers::from_words(&self.words)
    }

    /// What goes back.
    pub const fn set(&mut self, registers: &Clean) {
        self.words = registers.registers().words();
    }
}

/// A PL011 serial port's registers, at a physical address the kernel
/// reaches as it is (the MMU off, or the address mapped to itself as a
/// device).
#[derive(Debug)]
pub struct Pl011 {
    base: usize,
}

/// Data register.
const DR: usize = 0x000;
/// Flag register.
const FR: usize = 0x018;
/// `FR`: the transmit queue is full.
const TXFF: u32 = 1 << 5;

impl Pl011 {
    /// The port at `base`.
    ///
    /// # Safety
    /// A PL011's 4 KiB of registers are at `base`, reached as device
    /// memory, and nothing else writes them while this value is used.
    #[must_use]
    pub const unsafe fn at(base: usize) -> Pl011 {
        Pl011 { base }
    }

    /// Send one byte, once there is room.
    pub fn put(&mut self, byte: u8) {
        let flags = self.base.wrapping_add(FR);
        let data = self.base.wrapping_add(DR);
        loop {
            let place: *const u32 = core::ptr::with_exposed_provenance(flags);
            // SAFETY: the flag register, inside the port's registers by
            // the contract of `at`; reading it changes nothing.
            let read = unsafe { place.read_volatile() };
            if read & TXFF == 0 {
                break;
            }
        }
        let place: *mut u32 = core::ptr::with_exposed_provenance_mut(data);
        // SAFETY: the data register, by the contract of `at`; writing
        // it sends the byte and changes no memory.
        unsafe { place.write_volatile(u32::from(byte)) }
    }
}

impl core::fmt::Write for Pl011 {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        for byte in text.bytes() {
            if byte == b'\n' {
                self.put(b'\r');
            }
            self.put(byte);
        }
        Ok(())
    }
}

/// A frame of device registers reached at a virtual address as device
/// memory: the GIC's distributor or a redistributor, 32-bit and 64-bit
/// words at offsets inside it.
#[derive(Debug)]
pub struct DeviceFrame {
    base: usize,
    bytes: u64,
}

impl DeviceFrame {
    /// The `bytes` of registers at `base`.
    ///
    /// # Safety
    /// They are mapped there as device memory for as long as this value
    /// is used, and the one who holds it alone writes them.
    #[must_use]
    pub const unsafe fn at(base: usize, bytes: u64) -> DeviceFrame {
        DeviceFrame { base, bytes }
    }

    fn place(&self, offset: u64, size: u64) -> Option<usize> {
        let end = offset.checked_add(size)?;
        if end > self.bytes || !offset.is_multiple_of(size) {
            return None;
        }
        self.base.checked_add(usize::try_from(offset).ok()?)
    }

    /// The 32-bit register at `offset`; all ones for one outside.
    #[must_use]
    pub fn read(&self, offset: u64) -> u32 {
        let Some(place) = self.place(offset, 4) else {
            return u32::MAX;
        };
        let place: *const u32 = core::ptr::with_exposed_provenance(place);
        // SAFETY: inside the frame and aligned (`place`), mapped as
        // device memory (`at`).
        unsafe { place.read_volatile() }
    }

    /// The 64-bit register at `offset`; all ones for one outside.
    #[must_use]
    pub fn read64(&self, offset: u64) -> u64 {
        let Some(place) = self.place(offset, 8) else {
            return u64::MAX;
        };
        let place: *const u64 = core::ptr::with_exposed_provenance(place);
        // SAFETY: as for `read`.
        unsafe { place.read_volatile() }
    }

    /// Write the 32-bit register at `offset`; false, and nothing
    /// written, for one outside.
    pub fn write(&mut self, offset: u64, value: u32) -> bool {
        let Some(place) = self.place(offset, 4) else {
            return false;
        };
        let place: *mut u32 = core::ptr::with_exposed_provenance_mut(place);
        // SAFETY: as for `read`; this value's holder alone writes them.
        unsafe { place.write_volatile(value) };
        true
    }

    /// Write the 64-bit register at `offset` in one access (as
    /// `GICD_IROUTER<n>` is); false, and nothing written, for one
    /// outside.
    pub fn write64(&mut self, offset: u64, value: u64) -> bool {
        let Some(place) = self.place(offset, 8) else {
            return false;
        };
        let place: *mut u64 = core::ptr::with_exposed_provenance_mut(place);
        // SAFETY: as for `read`; this value's holder alone writes them.
        unsafe { place.write_volatile(value) };
        true
    }
}

/// Memory the image's linker set aside for the tables, by physical
/// address, reached at its link address: it holds nothing of the
/// running program's.
#[derive(Debug)]
pub struct Frames {
    base: u64,
    end: u64,
    delta: u64,
}

impl Frames {
    /// The bytes from physical `base` to `end`, reached at each address
    /// plus `delta`.
    ///
    /// # Safety
    /// `base` to `end` is RAM that the image's linker set aside, mapped
    /// writable at `base + delta` on, that no Rust value lives in and
    /// that nothing else writes while this value is used.
    #[must_use]
    pub const unsafe fn reserved(base: u64, end: u64, delta: u64) -> Frames {
        Frames { base, end, delta }
    }

    /// Where the memory begins.
    #[must_use]
    pub const fn base(&self) -> u64 {
        self.base
    }

    /// Where it ends.
    #[must_use]
    pub const fn end(&self) -> u64 {
        self.end
    }

    fn place(&self, at: u64) -> Option<*mut u64> {
        let inside = at >= self.base && at.checked_add(8).is_some_and(|end| end <= self.end);
        let place = usize::try_from(at.wrapping_add(self.delta))
            .ok()
            .filter(|_| inside && at.is_multiple_of(8))?;
        Some(core::ptr::with_exposed_provenance_mut(place))
    }
}

impl Memory for Frames {
    /// False, and nothing written, for an address outside the memory
    /// or no multiple of 8.
    fn write(&mut self, at: u64, word: u64) -> bool {
        let Some(place) = self.place(at) else {
            return false;
        };
        // SAFETY: inside the set-aside memory, mapped, and aligned, by
        // the checks of `place` and the contract of `reserved`; nothing
        // else reads or writes it as a Rust value.
        unsafe { place.write_volatile(word) };
        true
    }

    fn read(&self, at: u64) -> Option<u64> {
        let place = self.place(at)?;
        // SAFETY: as for `write`.
        Some(unsafe { place.read_volatile() })
    }
}

/// Physical memory by its address, through a mapping that puts each
/// physical address `at` of the memory's ranges at `at + offset`: the
/// kernel's direct map (`tables::DIRECT`). What `columen_hal::ram::Ram`
/// reaches memory with.
#[derive(Clone, Debug)]
pub struct Direct {
    offset: u64,
    ranges: Ranges,
    refused: core::cell::Cell<u64>,
    stop: fn(&'static str) -> !,
}

impl Direct {
    /// The mapping. `stop` says why and stops the machine, for what
    /// cannot be done and must not be skipped.
    ///
    /// # Safety
    /// Every physical address of `ranges` is mapped at it plus
    /// `offset`, readable as normal memory, for as long as this value is
    /// used, and writable but for the image's pages, which the kernel
    /// does not write through it; the words the kernel writes through it
    /// hold no Rust object (as for x86-64's `Direct`).
    #[must_use]
    pub const unsafe fn mapped(offset: u64, ranges: Ranges, stop: fn(&'static str) -> !) -> Direct {
        Direct {
            offset,
            ranges,
            refused: core::cell::Cell::new(0),
            stop,
        }
    }

    /// How many loads and stores were refused so far, each an address
    /// not under the mapping: a wrong link the kernel's data holds. Said
    /// by whoever holds this (review of 0538375d5, Low).
    #[must_use]
    pub fn refused(&self) -> u64 {
        self.refused.get()
    }

    fn place(&self, at: u64) -> Option<*mut u64> {
        let place = self.inside(at);
        if place.is_none() {
            self.refused.set(self.refused.get().saturating_add(1));
        }
        place
    }

    /// The end of the range `at` is in, if it is in one.
    fn end_of(&self, at: u64) -> Option<u64> {
        self.ranges
            .iter()
            .find(|&(base, bytes)| {
                at >= base && base.checked_add(bytes).is_some_and(|end| at < end)
            })
            .and_then(|(base, bytes)| base.checked_add(bytes))
    }

    /// The virtual address of the `bytes` from physical `at` on, if all
    /// of them are in one range under the mapping and `at` is a multiple
    /// of 16: a thread's vector area, for [`Core::save_vectors`].
    #[must_use]
    pub fn virtual_of(&self, at: u64, bytes: u64) -> Option<u64> {
        let last = at.checked_add(bytes)?;
        if !at.is_multiple_of(16) || last > self.end_of(at)? {
            return None;
        }
        at.checked_add(self.offset)
    }

    fn inside(&self, at: u64) -> Option<*mut u64> {
        let last = at.checked_add(8)?;
        if !at.is_multiple_of(8) || last > self.end_of(at)? {
            return None;
        }
        let address = usize::try_from(at.checked_add(self.offset)?).ok()?;
        Some(core::ptr::with_exposed_provenance_mut(address))
    }
}

/// One step of a forgetting (`columen_hal::aarch64::order::Step`), as
/// one instruction. Not `nomem`: each stays where it is among the
/// stores of the tables before it and the accesses after.
fn forget_step(step: order::Step) {
    match step {
        // SAFETY: a barrier; nothing in memory changes.
        order::Step::Dsb(Domain::Inner, Kind::Stores) => unsafe {
            asm!("dsb ishst", options(nostack, preserves_flags))
        },
        // SAFETY: as above.
        order::Step::Dsb(Domain::Inner, Kind::All) => unsafe {
            asm!("dsb ish", options(nostack, preserves_flags))
        },
        // SAFETY: as above.
        order::Step::Dsb(Domain::Local, Kind::Stores) => unsafe {
            asm!("dsb nshst", options(nostack, preserves_flags))
        },
        // SAFETY: as above.
        order::Step::Dsb(Domain::Local, Kind::All) => unsafe {
            asm!("dsb nsh", options(nostack, preserves_flags))
        },
        // SAFETY: forgetting translations only makes the cores walk the
        // tables again; nothing in memory changes.
        order::Step::Tlbi(Tlbi::Vae1is, operand) => unsafe {
            asm!("tlbi vae1is, {}", in(reg) operand, options(nostack, preserves_flags))
        },
        // SAFETY: as above.
        order::Step::Tlbi(Tlbi::Aside1is, operand) => unsafe {
            asm!("tlbi aside1is, {}", in(reg) operand, options(nostack, preserves_flags))
        },
        // SAFETY: as above, on this core alone (a plant's).
        order::Step::Tlbi(Tlbi::Vae1, operand) => unsafe {
            asm!("tlbi vae1, {}", in(reg) operand, options(nostack, preserves_flags))
        },
        // SAFETY: as above.
        order::Step::Tlbi(Tlbi::Aside1, operand) => unsafe {
            asm!("tlbi aside1, {}", in(reg) operand, options(nostack, preserves_flags))
        },
        // SAFETY: a barrier of this core's instructions; nothing in
        // memory changes.
        order::Step::Isb => unsafe { asm!("isb", options(nostack, preserves_flags)) },
    }
}

impl Words for Direct {
    type Arch = columen_hal::ram::Aarch64;

    /// As `columen_hal::aarch64::order::plan` decides.
    fn order(&mut self, what: Order) {
        match order::plan(what) {
            // SAFETY: a barrier; nothing in memory changes.
            Plan::Stores => unsafe { asm!("dsb ishst", options(nostack, preserves_flags)) },
            // SAFETY: as above.
            Plan::Entries => unsafe { asm!("dsb ishst", "isb", options(nostack, preserves_flags)) },
            // A plant: nothing forgotten.
            Plan::Forget(_) if cfg!(feature = "plant-no-forget") => {}
            // Each step one instruction, as `order::steps` says and the
            // boot checked (`order::wrong`).
            Plan::Forget(f) => {
                for step in order::steps(f) {
                    forget_step(step);
                }
            }
            // SAFETY: a barrier; nothing in memory changes.
            Plan::InTurn => unsafe { asm!("dmb ish", options(nostack, preserves_flags)) },
            Plan::Code { at, bytes } => {
                let ctr: u64;
                // SAFETY: reading the cache type changes nothing.
                unsafe { asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack)) };
                let Ok(plan) =
                    order::code(ctr, at, bytes, self.offset, self.end_of(at).unwrap_or(0))
                else {
                    (self.stop)("code to run lies outside the direct map: not cleaned")
                };
                if let Some((from, to)) = plan.clean {
                    // SAFETY: cleaning lines to the point of unification
                    // writes back what is already there and changes no
                    // value; the addresses are mapped (`mapped`).
                    unsafe {
                        asm!(
                            "ubfx {step}, {ctr}, #16, #4",
                            "mov {mask}, #4",
                            "lsl {step}, {mask}, {step}",
                            "sub {mask}, {step}, #1",
                            "bic {at}, {at}, {mask}",
                            "2:",
                            "dc cvau, {at}",
                            "add {at}, {at}, {step}",
                            "cmp {at}, {to}",
                            "b.lo 2b",
                            "dsb ish",
                            at = inout(reg) from => _,
                            to = in(reg) to,
                            ctr = in(reg) ctr,
                            step = out(reg) _,
                            mask = out(reg) _,
                            options(nostack)
                        )
                    }
                }
                if plan.forget {
                    // SAFETY: every core's instruction caches forget all
                    // they hold, which only makes them read again.
                    unsafe {
                        asm!(
                            "dsb ish",
                            "ic ialluis",
                            "dsb ish",
                            options(nostack, preserves_flags)
                        )
                    }
                }
                // SAFETY: a barrier.
                unsafe { asm!("isb", options(nostack, preserves_flags)) }
            }
        }
    }

    /// A word that is not under the mapping reads as all ones, as
    /// memory that is not there does.
    fn load(&self, at: u64) -> u64 {
        let Some(place) = self.place(at) else {
            return u64::MAX;
        };
        // SAFETY: aligned and mapped readable (`mapped`); volatile, as
        // another core or a device may change it.
        unsafe { place.read_volatile() }
    }

    /// A word that is not under the mapping is not written.
    fn store(&mut self, at: u64, word: u64) {
        let Some(place) = self.place(at) else {
            return;
        };
        // SAFETY: aligned and mapped writable, and no Rust object lives
        // there (`mapped`).
        unsafe { place.write_volatile(word) }
    }
}
