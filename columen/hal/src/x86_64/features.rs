//! What the processor must have, and what its control registers are
//! set to (hardware layer design, decision H-D2).
//!
//! The kernel does not run on a processor that lacks one of the
//! features below: it says which on the serial port and stops. There
//! is no second code path for an older machine. The values of CR0,
//! CR4 and EFER are constants here; the kernel writes them once on
//! each core, reads them back and stops if they did not take.
//!
//! Leaves and bits: Intel SDM volume 2, CPUID; AMD APM volume 3,
//! appendix E.

/// One thing the processor must have.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Feature {
    /// Model-specific registers, the time stamp counter, a local APIC.
    Basics,
    /// Global pages.
    GlobalPages,
    /// The page attribute table.
    Pat,
    /// The local APIC's register interface by MSR.
    X2Apic,
    /// A timer that fires at a value of the time stamp counter.
    TscDeadline,
    /// Saving extended state by `XSAVE`.
    Xsave,
    /// The compact, supervisor form of it.
    Xsaves,
    /// Random numbers from the processor: `RDRAND` or `RDSEED`.
    Random,
    /// `RDFSBASE` and its kin.
    FsGsBase,
    /// No execution of user pages by the kernel.
    Smep,
    /// No access to user pages by the kernel.
    Smap,
    /// No reading of descriptor tables by user code.
    Umip,
    /// `SYSCALL`.
    Syscall,
    /// Pages that cannot be executed.
    NoExecute,
    /// Pages of 1 GiB.
    HugePages,
    /// `RDTSCP`.
    Rdtscp,
    /// Long mode.
    LongMode,
    /// A time stamp counter that runs at one rate in every state.
    InvariantTsc,
    /// A command that has the indirect branch predictor forget what
    /// it learned (IBPB), given before a core runs another address
    /// space.
    Barrier,
}

/// Every feature, in the order the bits of [`Missing`] are in.
pub const ALL: [Feature; 19] = [
    Feature::Basics,
    Feature::GlobalPages,
    Feature::Pat,
    Feature::X2Apic,
    Feature::TscDeadline,
    Feature::Xsave,
    Feature::Xsaves,
    Feature::Random,
    Feature::FsGsBase,
    Feature::Smep,
    Feature::Smap,
    Feature::Umip,
    Feature::Syscall,
    Feature::NoExecute,
    Feature::HugePages,
    Feature::Rdtscp,
    Feature::LongMode,
    Feature::InvariantTsc,
    Feature::Barrier,
];

/// What every build runs without, another way: a processor whose
/// timer cannot be set by a count of the time counter has one that
/// counts down, and the kernel uses that (review finding C-T-7; a
/// Ryzen 9 9900X is such a processor, though a hypervisor on it
/// lends its guests the other kind).
pub const UNASKED: [Feature; 1] = [Feature::TscDeadline];

/// What a smoke build does without: the features an emulator that
/// translates instructions lacks (QEMU from 9.0 on, the first that
/// has the interrupt controller's register mode, which is not
/// waived: other processors are started through it). Each needs the
/// real thing from the step that uses it on (the timer, extended
/// state).
pub const SMOKE_WAIVED: [Feature; 3] = [Feature::Xsaves, Feature::InvariantTsc, Feature::Barrier];

impl Feature {
    /// A name for the boot log.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Feature::Basics => "msr+tsc+apic",
            Feature::GlobalPages => "pge",
            Feature::Pat => "pat",
            Feature::X2Apic => "x2apic",
            Feature::TscDeadline => "tsc-deadline",
            Feature::Xsave => "xsave",
            Feature::Xsaves => "xsaves",
            Feature::Random => "rdrand|rdseed",
            Feature::FsGsBase => "fsgsbase",
            Feature::Smep => "smep",
            Feature::Smap => "smap",
            Feature::Umip => "umip",
            Feature::Syscall => "syscall",
            Feature::NoExecute => "nx",
            Feature::HugePages => "pdpe1gb",
            Feature::Rdtscp => "rdtscp",
            Feature::LongMode => "long-mode",
            Feature::InvariantTsc => "invariant-tsc",
            Feature::Barrier => "ibpb",
        }
    }

    /// Where it is reported: the leaf, the subleaf, which of the four
    /// registers (0 EAX to 3 EDX), and the bits that must all be set
    /// or, for [`Feature::Random`] alone, any of which.
    const fn place(self) -> (u32, u32, usize, u32) {
        const EAX: usize = 0;
        const EBX: usize = 1;
        const ECX: usize = 2;
        const EDX: usize = 3;
        match self {
            Feature::Basics => (1, 0, EDX, 1 << 4 | 1 << 5 | 1 << 9),
            Feature::GlobalPages => (1, 0, EDX, 1 << 13),
            Feature::Pat => (1, 0, EDX, 1 << 16),
            Feature::X2Apic => (1, 0, ECX, 1 << 21),
            Feature::TscDeadline => (1, 0, ECX, 1 << 24),
            Feature::Xsave => (1, 0, ECX, 1 << 26),
            Feature::Xsaves => (0xd, 1, EAX, 1 << 3),
            // RDRAND is in leaf 1; RDSEED, in leaf 7, is looked for
            // beside it in `missing`.
            Feature::Random => (1, 0, ECX, 1 << 30),
            Feature::FsGsBase => (7, 0, EBX, 1 << 0),
            Feature::Smep => (7, 0, EBX, 1 << 7),
            Feature::Smap => (7, 0, EBX, 1 << 20),
            Feature::Umip => (7, 0, ECX, 1 << 2),
            Feature::Syscall => (0x8000_0001, 0, EDX, 1 << 11),
            Feature::NoExecute => (0x8000_0001, 0, EDX, 1 << 20),
            Feature::HugePages => (0x8000_0001, 0, EDX, 1 << 26),
            Feature::Rdtscp => (0x8000_0001, 0, EDX, 1 << 27),
            Feature::LongMode => (0x8000_0001, 0, EDX, 1 << 29),
            Feature::InvariantTsc => (0x8000_0007, 0, EDX, 1 << 8),
            // As AMD reports it; as Intel does, in leaf 7, is looked
            // for beside it in `missing`.
            Feature::Barrier => (0x8000_0008, 0, EBX, 1 << 12),
        }
    }
}

/// The registers the kernel writes where the processor may refuse
/// the write: all of them, by name. The write that is gone on from
/// when it is refused takes one of these and no number, so that no
/// later caller can aim it at a register the kernel's own entries
/// rest on (review finding C-K-3).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusable {
    /// The register of an AMD or Hygon processor that has the bit
    /// which makes `LFENCE` order (0xc001_1029).
    FenceSetting,
    /// The register of an Intel processor that has the bit which
    /// makes the time of the plain instructions independent of the
    /// data they work on (0x1b01, `IA32_UARCH_MISC_CTL`).
    SecretTiming,
    /// A register no processor has, for a test image.
    #[cfg(any(test, feature = "refusable-test"))]
    Absent,
}

/// Whether this build has the test image's register among
/// [`Refusable`]. A kernel image holds this equal to its own test
/// feature when it is compiled, and says so when it boots.
pub const REFUSABLE_TEST: bool = cfg!(feature = "refusable-test");

impl Refusable {
    /// The register's number.
    #[must_use]
    pub const fn number(self) -> u32 {
        match self {
            Refusable::FenceSetting => 0xc001_1029,
            Refusable::SecretTiming => 0x1b01,
            #[cfg(any(test, feature = "refusable-test"))]
            Refusable::Absent => 0x8000_0000,
        }
    }
}

/// Whether the processor says it runs under a hypervisor, which may
/// take it away for longer than any machine does.
#[must_use]
pub fn hypervisor(cpuid: impl Fn(u32, u32) -> [u32; 4]) -> bool {
    let [_, _, c, _] = cpuid(1, 0);
    c & (1 << 31) != 0
}

/// The rate of the time counter as a hypervisor says it (quirks
/// register, Q-8): KVM, VMware and Hyper-V give it in kHz in leaf
/// 0x4000_0010, where the highest hypervisor leaf reaches that far.
/// None on a machine, and where the hypervisor does not say.
#[must_use]
pub fn hypervisor_hz(cpuid: impl Fn(u32, u32) -> [u32; 4]) -> Option<u64> {
    const FIRST: u32 = 0x4000_0000;
    const TIMING: u32 = 0x4000_0010;
    if !hypervisor(&cpuid) {
        return None;
    }
    let [highest, ..] = cpuid(FIRST, 0);
    // A highest leaf far from the first is not a count of leaves.
    if !(TIMING..FIRST.saturating_add(0x1_0000)).contains(&highest) {
        return None;
    }
    let [khz, ..] = cpuid(TIMING, 0);
    u64::from(khz).checked_mul(1000).filter(|hz| *hz != 0)
}

/// How many bits an address of memory has for this processor. A
/// page-table entry with a bit above them is a fault wherever it is
/// used (quirks register, Q-31c), so nothing above is memory or a
/// device's registers to this kernel.
///
/// Where the processor can encrypt memory, the bits that takes from
/// an address are taken off whether or not it is switched on: the
/// bound is then never too wide.
///
/// None where the processor does not say, or says what cannot be:
/// every processor with a 64-bit mode has the leaf, so that is a
/// processor or a hypervisor not to be believed, and nothing is
/// guessed in its place.
#[must_use]
pub fn physical_bits(cpuid: impl Fn(u32, u32) -> [u32; 4]) -> Option<u32> {
    const LEAF: u32 = 0x8000_0008;
    const ENCRYPTION: u32 = 0x8000_001f;
    const FEWEST: u32 = 36;
    const MOST: u32 = 52;
    let [highest, ..] = cpuid(0x8000_0000, 0);
    if !(LEAF..0x8001_0000).contains(&highest) {
        return None;
    }
    let [sizes, ..] = cpuid(LEAF, 0);
    let bits = sizes & 0xff;
    if !(FEWEST..=MOST).contains(&bits) {
        return None;
    }
    let taken = if highest >= ENCRYPTION {
        let [can, how, ..] = cpuid(ENCRYPTION, 0);
        // Encryption of the machine's memory, or of a guest's.
        if can & 3 != 0 {
            (how >> 6) & 0x3f
        } else {
            0
        }
    } else {
        0
    };
    bits.checked_sub(taken).filter(|left| *left >= FEWEST)
}

/// The number the processor that is asked has at its interrupt
/// controller: the 32 bits of the topology leaf where there is one,
/// else the 8 of the first leaf.
#[must_use]
pub fn controller_id(cpuid: impl Fn(u32, u32) -> [u32; 4]) -> u32 {
    const TOPOLOGY: u32 = 0xb;
    let [highest, ..] = cpuid(0, 0);
    if highest >= TOPOLOGY {
        // The leaf is there when its first level says anything.
        let [_, levels, _, id] = cpuid(TOPOLOGY, 0);
        if levels != 0 {
            return id;
        }
    }
    let [_, b, _, _] = cpuid(1, 0);
    b >> 24
}

/// The features a processor lacks: one bit for each of [`ALL`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Missing(u32);

impl Missing {
    /// Whether nothing is missing.
    #[must_use]
    pub const fn none(self) -> bool {
        self.0 == 0
    }

    /// The same without the features named: for a build that runs
    /// under an emulator that lacks them and says so with every line
    /// (see [`SMOKE_WAIVED`]). The kernel proper is never built so.
    #[must_use]
    pub fn without(self, waived: &[Feature]) -> Missing {
        let mut left = self.0;
        let mut bit = 1u32;
        for f in ALL {
            if waived.contains(&f) {
                left &= !bit;
            }
            bit = bit.wrapping_shl(1);
        }
        Missing(left)
    }

    /// The missing ones, in the order of [`ALL`].
    pub fn iter(self) -> impl Iterator<Item = Feature> {
        ALL.into_iter()
            .enumerate()
            .filter(move |(i, _)| {
                u32::try_from(*i)
                    .ok()
                    .and_then(|i| 1u32.checked_shl(i))
                    .is_some_and(|bit| self.0 & bit != 0)
            })
            .map(|(_, f)| f)
    }
}

/// What the processor lacks. `cpuid(leaf, subleaf)` gives EAX, EBX,
/// ECX and EDX in that order. A leaf beyond the highest the processor
/// reports is not asked for (its answer would be another leaf's): the
/// features in it are missing.
pub fn missing(cpuid: impl Fn(u32, u32) -> [u32; 4]) -> Missing {
    let highest = |leaf: u32| {
        let first = leaf & 0x8000_0000;
        cpuid(first, 0).first().copied().unwrap_or(0)
    };
    let has = |(leaf, subleaf, register, bits): (u32, u32, usize, u32)| {
        // The highest leaf of the extended range is a number of that
        // range; one below it means there is none.
        leaf <= highest(leaf)
            && cpuid(leaf, subleaf)
                .get(register)
                .is_some_and(|r| r & bits == bits)
    };
    let mut lacks = 0u32;
    let mut bit = 1u32;
    for f in ALL {
        let there = match f {
            Feature::Random => has(f.place()) || has((7, 0, 1, 1 << 18)),
            Feature::Barrier => has(f.place()) || has((7, 0, 3, 1 << 26)),
            _ => has(f.place()),
        };
        if !there {
            lacks |= bit;
        }
        bit = bit.wrapping_shl(1);
    }
    Missing(lacks)
}

/// The control registers' values, the same on every core.
pub mod control {
    /// CR0: protected mode, paging, write protection in the kernel
    /// too, native x87 errors, and the bits a 64-bit processor needs
    /// set. Caches on. No trap on the first use of extended state:
    /// registers are switched eagerly (decision H-D2).
    pub const CR0: u64 = 1 << 0 | 1 << 1 | 1 << 4 | 1 << 5 | 1 << 16 | 1 << 31;
    /// CR4: physical address extension, global pages, the two bits
    /// that say the kernel handles SSE state and its exceptions,
    /// UMIP, FSGSBASE, OSXSAVE, SMEP, SMAP. Nothing else: no
    /// virtual-8086 extensions, no user `RDTSC` restriction, no
    /// PCID (decision H-D2), no machine-check exception until there
    /// is a stack for it (step H3).
    pub const CR4: u64 =
        1 << 5 | 1 << 7 | 1 << 9 | 1 << 10 | 1 << 11 | 1 << 16 | 1 << 18 | 1 << 20 | 1 << 21;
    /// The number of the extended feature enable register.
    pub const EFER: u32 = 0xc000_0080;
    /// What is written to it: `SYSCALL`, long mode, no-execute.
    pub const EFER_VALUE: u64 = 1 << 0 | 1 << 8 | 1 << 11;
    /// What it reads back as: the processor adds "long mode active".
    pub const EFER_READS: u64 = EFER_VALUE | 1 << 10;
    /// The bits of EFER the comparison looks at: the four above. The
    /// others are the processor's, or come with later steps
    /// (automatic IBRS, step H3).
    pub const EFER_MASK: u64 = 1 << 0 | 1 << 8 | 1 << 10 | 1 << 11;

    /// Whether a control register took its value: every bit that
    /// must be set is set, and of the bits this kernel knows, no
    /// other. `known` is every bit the kernel has an opinion on.
    #[must_use]
    pub const fn took(read: u64, wanted: u64, known: u64) -> bool {
        read & known == wanted & known
    }

    /// The bits of CR0 the kernel has an opinion on: those it sets,
    /// and emulation, task-switched, the alignment mask,
    /// not-write-through and cache-disable, which must be clear.
    /// With the alignment mask clear no program can have its
    /// accesses checked for alignment, whatever it does with its
    /// flag for that, which is also the flag that opens program
    /// memory to the kernel.
    pub const CR0_KNOWN: u64 = CR0 | 1 << 2 | 1 << 3 | 1 << 18 | 1 << 29 | 1 << 30;
    /// The bits of CR4 the kernel has an opinion on: those it sets,
    /// and the virtual-8086 pair, the time stamp restriction, the
    /// reading of performance counters by programs (the time counter
    /// is all a program reads: kernel design §8.1), five levels of
    /// tables, PCID and the two kinds of protection keys, which must
    /// be clear.
    pub const CR4_KNOWN: u64 =
        CR4 | 1 << 0 | 1 << 1 | 1 << 2 | PCE | LEVELS_5 | 1 << 17 | 1 << 22 | 1 << 24;
    /// CR4: programs may read the performance counters.
    pub const PCE: u64 = 1 << 8;
    /// CR4: five levels of page tables. It cannot be changed while
    /// paging is on; the kernel's tables have four, so a machine
    /// handed over with it set is refused.
    pub const LEVELS_5: u64 = 1 << 12;

    /// The control registers of one core, as the architecture crate
    /// gives them.
    pub trait Registers {
        /// Read CR0.
        fn cr0(&self) -> u64;
        /// Write CR0.
        fn set_cr0(&mut self, value: u64);
        /// Read CR4.
        fn cr4(&self) -> u64;
        /// Write CR4.
        fn set_cr4(&mut self, value: u64);
        /// Read a model-specific register.
        fn msr(&self, number: u32) -> u64;
        /// Write one.
        fn set_msr(&mut self, number: u32, value: u64);
    }

    /// The number of the page attribute table's register.
    pub const PAT: u32 = 0x277;
    /// What the processor has there after a reset.
    pub const PAT_RESET: u64 = 0x0007_0406_0007_0406;

    /// Whether the page attribute table says what the kernel's page
    /// tables rely on: its entry 0, which a page with neither cache
    /// bit set gets, is write-back (6), and its entry 3, which a page
    /// with both gets, is uncacheable (0). That is how every processor
    /// starts and how firmware leaves it. The kernel does not write
    /// the register: changing what the entries mean under mappings
    /// that are in use is not a thing to do in passing, so a machine
    /// handed over with another table is refused.
    #[must_use]
    pub const fn pat_ok(read: u64) -> bool {
        read & 7 == 6 && (read >> 24) & 7 == 0
    }

    /// A register that did not take its value, and what it read.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum Refused {
        /// The machine was handed over with five levels of tables.
        FiveLevels,
        /// The page attribute table is not as the kernel's page
        /// tables need it ([`pat_ok`]).
        Pat(u64),
        /// EFER.
        Efer(u64),
        /// CR4.
        Cr4(u64),
        /// CR0.
        Cr0(u64),
    }

    /// Set the control registers of this core and read them back.
    /// The bits the kernel has no opinion on stay as they were found.
    /// EFER goes first: the kernel's page tables use the no-execute
    /// bit, which is a reserved bit until EFER allows it. Call it
    /// only on a processor that lacks no feature.
    ///
    /// # Errors
    /// The register that did not read back as written; the ones
    /// after it are not touched.
    pub fn apply(r: &mut impl Registers) -> Result<(), Refused> {
        if r.cr4() & LEVELS_5 != 0 {
            return Err(Refused::FiveLevels);
        }
        let pat = r.msr(PAT);
        if !pat_ok(pat) {
            return Err(Refused::Pat(pat));
        }
        let efer = r.msr(EFER) | EFER_VALUE;
        r.set_msr(EFER, efer);
        let read = r.msr(EFER);
        if !took(read, EFER_READS, EFER_MASK) {
            return Err(Refused::Efer(read));
        }
        r.set_cr4(r.cr4() & !CR4_KNOWN | CR4);
        let read = r.cr4();
        if !took(read, CR4, CR4_KNOWN) {
            return Err(Refused::Cr4(read));
        }
        r.set_cr0(r.cr0() & !CR0_KNOWN | CR0);
        let read = r.cr0();
        if !took(read, CR0, CR0_KNOWN) {
            return Err(Refused::Cr0(read));
        }
        Ok(())
    }
}

/// How often the time counter counts in a second, where the
/// processor says so exactly: leaf 0x15 with all three of its numbers
/// (the crystal's rate and the ratio of the counter to it). Nothing
/// otherwise. Leaf 0x16 is not used: its rates are the ones printed on
/// the box, in MHz, and the kernel hands on no guess (hardware layer
/// design §5b, H3-7). No AMD processor has leaf 0x15 as of Zen 5;
/// whoever needs the rate there measures it against another clock.
#[must_use]
pub fn time_hz(cpuid: impl Fn(u32, u32) -> [u32; 4]) -> Option<u64> {
    let [highest, ..] = cpuid(0, 0);
    if highest < 0x15 {
        return None;
    }
    let [below, above, crystal, _] = cpuid(0x15, 0);
    if below == 0 || above == 0 || crystal == 0 {
        return None;
    }
    let rate = u64::from(crystal)
        .checked_mul(u64::from(above))?
        .checked_div(u64::from(below))?;
    (rate != 0).then_some(rate)
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    /// A processor with everything, as leaves.
    fn full(leaf: u32, subleaf: u32) -> [u32; 4] {
        match (leaf, subleaf) {
            (0, _) => [0xd, 0, 0, 0],
            (1, _) => [
                0,
                0,
                1 << 21 | 1 << 24 | 1 << 26 | 1 << 30,
                1 << 4 | 1 << 5 | 1 << 9 | 1 << 13 | 1 << 16,
            ],
            (7, 0) => [0, 1 << 0 | 1 << 7 | 1 << 18 | 1 << 20, 1 << 2, 0],
            (0xd, 1) => [1 << 3, 0, 0, 0],
            (0x8000_0000, _) => [0x8000_0008, 0, 0, 0],
            (0x8000_0001, _) => [0, 0, 0, 1 << 11 | 1 << 20 | 1 << 26 | 1 << 27 | 1 << 29],
            (0x8000_0007, _) => [0, 0, 0, 1 << 8],
            (0x8000_0008, _) => [0, 1 << 12, 0, 0],
            // A leaf that is not there answers with all ones here, so
            // that asking for one is seen.
            _ => [u32::MAX; 4],
        }
    }

    #[test]
    fn a_processor_says_its_number_in_the_topology_leaf_or_the_first() {
        let old = |leaf: u32, _: u32| match leaf {
            0 => [0xa, 0, 0, 0],
            1 => [0, 0x2a << 24 | 0x0080_0800, 0, 0],
            _ => [u32::MAX; 4],
        };
        assert_eq!(controller_id(old), 0x2a);
        let new = |leaf: u32, _: u32| match leaf {
            0 => [0xd, 0, 0, 0],
            1 => [0, 0x2a << 24, 0, 0],
            0xb => [1, 2, 0x100, 0x1_0005],
            _ => [u32::MAX; 4],
        };
        assert_eq!(controller_id(new), 0x1_0005);
        // The leaf is counted but says nothing: the first leaf's.
        let empty = |leaf: u32, _: u32| match leaf {
            0 => [0xd, 0, 0, 0],
            1 => [0, 7 << 24, 0, 0],
            _ => [0; 4],
        };
        assert_eq!(controller_id(empty), 7);
    }

    #[test]
    fn a_processor_with_everything_lacks_nothing() {
        let m = missing(full);
        assert!(m.none(), "{:?}", m.iter().collect::<Vec<_>>());
    }

    /// Each bit that is looked at, cleared alone, is one feature
    /// missing and no other; so no feature rests on a bit that is not
    /// looked at, and none on another's.
    #[test]
    fn each_bit_cleared_alone_is_one_feature_missing() {
        let mut seen = Vec::new();
        for (leaf, subleaf) in [
            (1, 0),
            (7, 0),
            (0xd, 1),
            (0x8000_0001, 0),
            (0x8000_0007, 0),
            (0x8000_0008, 0),
        ] {
            for register in 0..4 {
                for bit in 0..32 {
                    if full(leaf, subleaf)[register] & 1 << bit == 0 {
                        continue;
                    }
                    let without = |l: u32, s: u32| {
                        let mut r = full(l, s);
                        if (l, s) == (leaf, subleaf) {
                            r[register] &= !(1 << bit);
                        }
                        r
                    };
                    let lacks: Vec<Feature> = missing(without).iter().collect();
                    // Either source of random numbers is enough.
                    let random =
                        (leaf, register, bit) == (1, 2, 30) || (leaf, register, bit) == (7, 1, 18);
                    if random {
                        assert!(lacks.is_empty());
                    } else {
                        assert_eq!(lacks.len(), 1, "{leaf:x} {register} {bit}");
                        seen.push(lacks[0]);
                    }
                }
            }
        }
        // Basics is three bits; every other feature but Random was
        // seen once.
        for f in ALL {
            let n = seen.iter().filter(|s| **s == f).count();
            let want = match f {
                Feature::Basics => 3,
                Feature::Random => 0,
                _ => 1,
            };
            assert_eq!(n, want, "{f:?}");
        }
        let neither = |l: u32, s: u32| {
            let mut r = full(l, s);
            if l == 1 {
                r[2] &= !(1 << 30);
            }
            if l == 7 {
                r[1] &= !(1 << 18);
            }
            r
        };
        assert_eq!(
            missing(neither).iter().collect::<Vec<_>>(),
            [Feature::Random]
        );
        // The barrier as an Intel processor reports it is as good.
        let other = |l: u32, s: u32| {
            let mut r = full(l, s);
            if l == 0x8000_0008 {
                r[1] = 0;
            }
            if l == 7 {
                r[3] |= 1 << 26;
            }
            r
        };
        assert!(missing(other).none());
    }

    /// A leaf beyond the highest reported is not believed, whatever
    /// asking for it returns.
    #[test]
    fn a_leaf_the_processor_does_not_report_is_not_asked() {
        let short = |l: u32, s: u32| match l {
            0 => [6, 0, 0, 0],
            _ => full(l, s),
        };
        let lacks: Vec<Feature> = missing(short).iter().collect();
        assert_eq!(
            lacks,
            [
                Feature::Xsaves,
                Feature::FsGsBase,
                Feature::Smep,
                Feature::Smap,
                Feature::Umip
            ]
        );
        let no_extended = |l: u32, s: u32| match l {
            0x8000_0000 => [0x8000_0001, 0, 0, 0],
            _ => full(l, s),
        };
        assert_eq!(
            missing(no_extended).iter().collect::<Vec<_>>(),
            [Feature::InvariantTsc, Feature::Barrier]
        );
        // A processor with no extended range at all answers the
        // question for its highest leaf with some other leaf's
        // numbers.
        let none = |l: u32, s: u32| match l {
            0x8000_0000 => [0xd, 0, 0, 0],
            _ => full(l, s),
        };
        assert_eq!(missing(none).iter().count(), 7);
        let nothing = missing(|_, _| [0; 4]);
        assert_eq!(nothing.iter().count(), ALL.len());
    }

    #[test]
    fn every_feature_has_its_own_name() {
        for (i, a) in ALL.iter().enumerate() {
            assert!(!a.name().is_empty());
            for b in &ALL[i + 1..] {
                assert_ne!(a.name(), b.name());
            }
        }
    }

    /// The constants against the manuals' bit names, written out a
    /// second time, and the comparison that reads them back.
    #[test]
    fn the_control_registers_values_are_what_the_design_says() {
        use control::*;
        assert_eq!(CR0, 0x8001_0033);
        assert_eq!(CR4, 0x0035_0ea0);
        assert_eq!(EFER_VALUE, 0x901);
        assert_eq!(EFER_READS, 0xd01);
        assert_eq!(CR0 & CR0_KNOWN, CR0);
        assert_eq!(CR4 & CR4_KNOWN, CR4);
        assert!(took(CR0, CR0, CR0_KNOWN));
        // A bit the kernel has no opinion on does not matter.
        assert!(took(CR0 | 1 << 28, CR0, CR0_KNOWN));
        // The alignment mask is wanted clear.
        assert!(!took(CR0 | 1 << 18, CR0, CR0_KNOWN));
        // One it wants and did not get, or wants clear and found set.
        assert!(!took(CR0 & !(1 << 16), CR0, CR0_KNOWN));
        assert!(!took(CR0 | 1 << 30, CR0, CR0_KNOWN));
        assert!(!took(CR4 & !(1 << 21), CR4, CR4_KNOWN));
        assert!(!took(CR4 | 1 << 17, CR4, CR4_KNOWN));
        assert!(!took(CR4 | LEVELS_5, CR4, CR4_KNOWN));
        assert!(took(EFER_READS | 1 << 12, EFER_READS, EFER_MASK));
        assert!(!took(EFER_VALUE, EFER_READS, EFER_MASK));
    }

    /// Registers that keep what is written, but for bits that are
    /// stuck at a value.
    #[derive(Default)]
    struct Fake {
        cr0: u64,
        cr4: u64,
        efer: u64,
        stuck_clear: [u64; 3],
        stuck_set: [u64; 3],
        /// The bits of the page attribute table that are not as
        /// after a reset.
        pat_changed: u64,
        writes: Vec<(&'static str, u64)>,
    }

    impl control::Registers for Fake {
        fn cr0(&self) -> u64 {
            self.cr0
        }
        fn set_cr0(&mut self, value: u64) {
            self.writes.push(("cr0", value));
            self.cr0 = value & !self.stuck_clear[0] | self.stuck_set[0];
        }
        fn cr4(&self) -> u64 {
            self.cr4
        }
        fn set_cr4(&mut self, value: u64) {
            self.writes.push(("cr4", value));
            self.cr4 = value & !self.stuck_clear[1] | self.stuck_set[1];
        }
        fn msr(&self, number: u32) -> u64 {
            if number == control::PAT {
                return control::PAT_RESET ^ self.pat_changed;
            }
            assert_eq!(number, control::EFER);
            self.efer
        }
        fn set_msr(&mut self, number: u32, value: u64) {
            assert_eq!(number, control::EFER);
            self.writes.push(("efer", value));
            // Long mode active follows long mode enabled and paging.
            let active = if value & 1 << 8 != 0 { 1 << 10 } else { 0 };
            self.efer = (value & !(1 << 10) | active) & !self.stuck_clear[2] | self.stuck_set[2];
        }
    }

    /// A machine as firmware leaves one: long mode, paging, caches
    /// on, some bits the kernel wants and some it does not.
    fn firmware() -> Fake {
        Fake {
            cr0: 0x8001_0033 | 1 << 18 | 1 << 3,
            cr4: 1 << 5 | 1 << 6 | 1 << 9 | 1 << 10 | 1 << 13 | 1 << 3,
            efer: 1 << 8 | 1 << 10,
            ..Fake::default()
        }
    }

    #[test]
    fn the_registers_are_set_in_order_and_keep_what_is_not_the_kernels() {
        use control::*;
        let mut f = firmware();
        assert_eq!(apply(&mut f), Ok(()));
        let names: Vec<&str> = f.writes.iter().map(|w| w.0).collect();
        assert_eq!(names, ["efer", "cr4", "cr0"]);
        assert_eq!(f.efer, EFER_READS);
        // Machine check, VMX enable and debugging extensions (bit 3)
        // were on and are no business of this step: they stay.
        assert_eq!(f.cr4, CR4 | 1 << 6 | 1 << 13 | 1 << 3);
        // The alignment mask and task-switched go.
        assert_eq!(f.cr0, CR0);
        // Again changes nothing.
        let (cr0, cr4, efer) = (f.cr0, f.cr4, f.efer);
        assert_eq!(apply(&mut f), Ok(()));
        assert_eq!((f.cr0, f.cr4, f.efer), (cr0, cr4, efer));
    }

    #[test]
    fn a_register_that_does_not_take_its_value_stops_the_rest() {
        use control::*;
        // Each bit the kernel sets, stuck clear; each it clears,
        // stuck set.
        for (which, wanted, known) in [(0, CR0, CR0_KNOWN), (1, CR4, CR4_KNOWN & !LEVELS_5)] {
            for bit in 0..64 {
                if known & 1 << bit == 0 {
                    continue;
                }
                let mut f = firmware();
                if wanted & 1 << bit != 0 {
                    f.stuck_clear[which] = 1 << bit;
                } else {
                    f.stuck_set[which] = 1 << bit;
                }
                let refused = apply(&mut f).unwrap_err();
                if which == 0 {
                    assert!(matches!(refused, Refused::Cr0(_)), "{bit}");
                } else {
                    assert!(matches!(refused, Refused::Cr4(_)), "{bit}");
                    assert!(f.writes.iter().all(|w| w.0 != "cr0"), "cr0 after {bit}");
                }
            }
        }
        for bit in [0, 11] {
            let mut f = firmware();
            f.stuck_clear[2] = 1 << bit;
            assert!(matches!(apply(&mut f), Err(Refused::Efer(_))));
            assert_eq!(f.writes.len(), 1);
        }
        // Five levels of tables: nothing is written at all.
        let mut f = firmware();
        f.cr4 |= LEVELS_5;
        assert_eq!(apply(&mut f), Err(Refused::FiveLevels));
        assert!(f.writes.is_empty());
        // A page attribute table whose entry 0 is not write-back or
        // whose entry 3 is not uncacheable: the same. The other
        // entries are nobody's business here.
        for bit in 0..64 {
            let mut f = firmware();
            f.pat_changed = 1 << bit;
            let matters = (0..3).contains(&bit) || (24..27).contains(&bit);
            let result = apply(&mut f);
            if matters {
                assert_eq!(result, Err(Refused::Pat(PAT_RESET ^ 1 << bit)), "{bit}");
                assert!(f.writes.is_empty());
            } else {
                assert_eq!(result, Ok(()), "{bit}");
            }
        }
        // Linux's table (entry 3 uncacheable still) passes; one with
        // write-combining at entry 3 does not.
        assert!(pat_ok(0x0407_0106_0407_0106 & !(7 << 24)));
        assert!(!pat_ok(0x0007_0406_0107_0406));
    }

    #[test]
    fn waiving_takes_out_the_features_named_and_no_others() {
        let nothing = missing(|_, _| [0; 4]);
        let left: Vec<Feature> = nothing.without(&SMOKE_WAIVED).iter().collect();
        assert_eq!(left.len(), ALL.len() - 3);
        assert!(SMOKE_WAIVED.iter().all(|f| !left.contains(f)));
        assert_eq!(nothing.without(&[]), nothing);
        assert!(missing(full).without(&SMOKE_WAIVED).none());
        // What an emulator lacks, and one thing more.
        let emulator = |l: u32, s: u32| {
            let mut r = full(l, s);
            match l {
                1 => r[2] &= !(1 << 24),
                7 => r[1] &= !(1 << 20),
                0xd => r[0] = 0,
                0x8000_0007 => r[3] = 0,
                _ => {}
            }
            r
        };
        assert_eq!(missing(emulator).iter().count(), 4);
        assert_eq!(
            missing(emulator)
                .without(&SMOKE_WAIVED)
                .iter()
                .collect::<Vec<_>>(),
            [Feature::TscDeadline, Feature::Smap]
        );
        assert_eq!(
            missing(emulator)
                .without(&SMOKE_WAIVED)
                .without(&UNASKED)
                .iter()
                .collect::<Vec<_>>(),
            [Feature::Smap]
        );
    }

    #[test]
    fn the_width_of_an_address_is_what_the_processor_says_or_nothing() {
        let with = |highest: u32, sizes: u32, encryption: [u32; 2]| {
            physical_bits(move |l, _| match l {
                0x8000_0000 => [highest, 0, 0, 0],
                0x8000_0008 => [sizes, 0, 0, 0],
                0x8000_001f => [encryption[0], encryption[1], 0, 0],
                _ => [u32::MAX; 4],
            })
        };
        let none = [0, 0];
        assert_eq!(with(0x8000_0008, 0x3030, none), Some(48));
        assert_eq!(with(0x8000_0021, 0x3934, none), Some(52));
        assert_eq!(with(0x8000_0008, 0x3027, none), Some(39));
        // Only the lowest byte is the width.
        assert_eq!(with(0x8000_0008, 0xffff_ff28, none), Some(40));
        // No such leaf, or a width no processor has: nothing, and
        // no guess.
        assert_eq!(with(0x8000_0007, 0x3030, none), None);
        assert_eq!(with(0, 0x3030, none), None);
        assert_eq!(with(u32::MAX, 0x3030, none), None);
        for sizes in [0, 35, 53, 0xff] {
            assert_eq!(with(0x8000_0008, sizes, none), None);
        }
        // A processor that can encrypt memory: the bits that takes
        // are off, switched on or not; the leaf of one that cannot
        // is not believed for them, and one too short to have the
        // leaf is not asked.
        let five = 5 << 6 | 51;
        assert_eq!(with(0x8000_001f, 0x3030, [1, five]), Some(43));
        assert_eq!(with(0x8000_0021, 0x3030, [2, five]), Some(43));
        assert_eq!(with(0x8000_0021, 0x3030, [0, five]), Some(48));
        assert_eq!(with(0x8000_001e, 0x3030, [1, five]), Some(48));
        // What is left is no width: nothing.
        assert_eq!(with(0x8000_001f, 0x3028, [1, five]), None);
        assert_eq!(with(0x8000_001f, 0x3030, [1, 0x3f << 6]), None);
    }

    #[test]
    fn a_hypervisor_says_the_time_counters_rate_in_its_own_leaf() {
        let with = |hosted: bool, highest: u32, khz: u32| {
            hypervisor_hz(move |l, _| match l {
                1 => [0, 0, if hosted { 1 << 31 } else { 0 }, 0],
                0x4000_0000 => [highest, 0, 0, 0],
                0x4000_0010 => [khz, 1_000_000, 0, 0],
                _ => [0; 4],
            })
        };
        assert_eq!(with(true, 0x4000_0010, 4_400_000), Some(4_400_000_000));
        assert_eq!(with(true, 0x4000_0020, 2_100_001), Some(2_100_001_000));
        // On a machine those leaves are whatever the processor
        // answers for a leaf it does not have: not read.
        assert_eq!(with(false, 0x4000_0010, 4_400_000), None);
        // The hypervisor's leaves do not reach it, or say nothing,
        // or the highest leaf is no hypervisor's count.
        assert_eq!(with(true, 0x4000_000f, 4_400_000), None);
        assert_eq!(with(true, 0x4000_0001, 4_400_000), None);
        assert_eq!(with(true, 0x4000_0010, 0), None);
        assert_eq!(with(true, 0, 4_400_000), None);
        assert_eq!(with(true, u32::MAX, 4_400_000), None);
    }

    #[test]
    fn the_time_counters_rate_is_what_the_processor_says_or_nothing() {
        let with = |highest: u32, leaf: [u32; 4]| {
            time_hz(move |l, _| match l {
                0 => [highest, 0, 0, 0],
                0x15 => leaf,
                // The printed rates: never read.
                0x16 => [3000, 4000, 100, 0],
                _ => [0; 4],
            })
        };
        // A 24 MHz crystal and 250/2: 3 GHz.
        assert_eq!(with(0x16, [2, 250, 24_000_000, 0]), Some(3_000_000_000));
        assert_eq!(with(0x15, [2, 250, 24_000_000, 0]), Some(3_000_000_000));
        // Rounded down, and wider than 32 bits on the way.
        assert_eq!(with(0x15, [3, 1000, 38_400_000, 0]), Some(12_800_000_000));
        assert_eq!(with(0x15, [3, 100, 25_000_000, 0]), Some(833_333_333));
        assert_eq!(
            with(0x15, [1, u32::MAX, u32::MAX, 0]),
            Some(u64::from(u32::MAX) * u64::from(u32::MAX))
        );
        // The leaf is not there, or any of the three is missing.
        assert_eq!(with(0x14, [2, 250, 24_000_000, 0]), None);
        assert_eq!(with(0xd, [2, 250, 24_000_000, 0]), None);
        assert_eq!(with(0x16, [0, 250, 24_000_000, 0]), None);
        assert_eq!(with(0x16, [2, 0, 24_000_000, 0]), None);
        assert_eq!(with(0x16, [2, 250, 0, 0]), None);
        // A rate below one count a second is none.
        assert_eq!(with(0x16, [u32::MAX, 1, 1, 0]), None);
    }
}
