//! What the kernel needs of an x86-64 machine beyond what every
//! machine has ([`crate::Platform`]): the processor's own description
//! (CPUID), its model-specific registers, its tables of segments and
//! interrupts, `SYSCALL`'s entries, the old interrupt controllers and
//! the I/O ports of the power management timer.

pub mod boot;
pub mod user;

use columen_hal::x86_64::extended::Extended;
use columen_hal::x86_64::features;
use columen_hal::x86_64::syscall;

/// The x86-64 part of a machine (the note on arm64 §2).
pub trait Platform: crate::Platform + Extended {
    /// The word at a physical address, a multiple of 8, read through
    /// the window ([`columen_hal::x86_64::paging::WINDOW`]). The boot asks only for words
    /// of pages it has mapped there.
    fn through_window(&self, at: u64) -> u64;
    /// Where the entry code of an interrupt table's vector is.
    fn entry(&self, vector: u8) -> u64;
    /// Set the two old interrupt controllers up and mask every line
    /// of both (`columen_hal::x86_64::legacy::quiet`): what the mask of each
    /// reads afterwards.
    fn old_controllers(&mut self) -> [u8; 2];
    /// For a test image alone: the vector to which pins 16 to 23 of
    /// the first I/O interrupt controller are unmasked once the
    /// IOMMUs are on and have answered, so that a device's pin
    /// interrupt is seen to be refused. The kernel proper uses no
    /// pin and says `None`.
    fn opened_pins(&self) -> Option<u8> {
        None
    }
    /// What the processor says of itself.
    fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4];
    /// Tell the processor of its tables: the segment table at
    /// `segments`, with the task state segment it names, and the
    /// interrupt table at `interrupts`. From here on a fault is an
    /// entry and not a reset.
    fn load_tables(&mut self, segments: u64, interrupts: u64);
    /// Where the entry code of `SYSCALL` is, from 64-bit code and
    /// from 32-bit code.
    fn calls(&self) -> syscall::Entries;
    /// The features this build runs without. Empty for the kernel
    /// proper; a smoke build for an emulator names what the emulator
    /// lacks, and the boot says so on every run.
    fn waived(&self) -> &'static [features::Feature] {
        &[]
    }
    /// From now on this core reads its time counter by `RDTSCP`
    /// and not between two `LFENCE`s: on it `LFENCE` does not
    /// order ([`crate::Fence::Other`]). Every core finds that out for
    /// itself.
    fn order_otherwise(&mut self) {}
    /// What a model-specific register holds, or `None` where the
    /// processor refuses the read (it has none, or a hypervisor
    /// does not let it be read): a fault the kernel goes on from
    /// ([`crate::trap::Places::registers`]). Asked only once the kernel's
    /// interrupt table is loaded.
    /// A platform that cannot go on from the fault says `None`
    /// to everything, which is the default.
    fn msr_if_there(&self, number: u32) -> Option<u64> {
        let _ = number;
        None
    }
    /// Write one of the registers the kernel may write and be
    /// refused, or `false` where the processor refuses the write.
    ///
    /// The register is one of a closed list (review finding C-K-3):
    ///
    /// ```
    /// fn set<P: columen_kernel::x86_64::Platform>(p: &mut P) -> bool {
    ///     p.set_msr_if_taken(columen_hal::x86_64::features::Refusable::FenceSetting, 0)
    /// }
    /// ```
    ///
    /// and no number stands in for one, the entry of `SYSCALL` here:
    ///
    /// ```compile_fail,E0308
    /// fn set<P: columen_kernel::x86_64::Platform>(p: &mut P) -> bool {
    ///     p.set_msr_if_taken(0xc000_0082_u32, 0)
    /// }
    /// ```
    fn set_msr_if_taken(&mut self, which: features::Refusable, value: u64) -> bool {
        let _ = (which, value);
        false
    }
    /// The power management timer's count, read at `port`, or none
    /// where the platform reads no ports.
    fn power_timer(&mut self, port: u16) -> Option<u32> {
        let _ = port;
        None
    }
    /// Empty this processor's caches, writing back what they hold.
    /// Asked only around a change of how memory is cached, on a
    /// processor that is being started.
    fn flush_caches(&mut self) {}
}
