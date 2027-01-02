//! Whether a processor that was started is like the one that booted,
//! in what the firmware set up and the kernel relies on being the
//! same everywhere (quirks register §5d, Q-23 and Q-24): how memory
//! is cached, and the microcode's revision. Firmware has been seen to
//! leave a started processor with other memory type ranges than the
//! boot processor's, and to update the microcode of the boot
//! processor only.
//!
//! The memory type ranges of a processor that differs in them and in
//! nothing else are written as the boot processor has them, in the
//! order FreeBSD writes them (`x86_mrstoreone`, which is the
//! processor manuals' order), and compared again (quirks register,
//! Q-28: an emulator that translates clears them when a processor is
//! reset to be started). One that differs in anything else, or still
//! differs, is left out.

use crate::x86_64::features::control::{Registers, PAT};

/// The registers, by number.
pub mod msr {
    /// The microcode's revision.
    pub const REVISION: u32 = 0x8b;
    /// How many variable memory type ranges there are (the low eight
    /// bits) and whether there are fixed ones (bit 8).
    pub const CAPABILITY: u32 = 0xfe;
    /// The first variable range's base; its mask is the next, and
    /// each further range the two after.
    pub const VARIABLE: u32 = 0x200;
    /// The fixed ranges.
    pub const FIXED: [u32; 11] = [
        0x250, 0x258, 0x259, 0x268, 0x269, 0x26a, 0x26b, 0x26c, 0x26d, 0x26e, 0x26f,
    ];
    /// The type of memory no range names, and the two switches.
    pub const DEFAULT: u32 = 0x2ff;
}

/// The most variable ranges that are compared. No processor has had
/// more than ten.
pub const MOST_RANGES: usize = 32;

/// What is compared, as one processor has it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Likeness {
    /// The microcode's revision.
    pub revision: u64,
    /// The page attribute table.
    pub attributes: u64,
    /// The capability word of the memory type ranges, or 0 where the
    /// processor has none.
    pub capability: u64,
    /// The default type and the switches.
    pub default: u64,
    /// The fixed ranges, 0 where there are none.
    pub fixed: [u64; 11],
    /// Base and mask of each variable range.
    pub variable: [(u64, u64); MOST_RANGES],
}

/// A processor says it has more variable ranges than are compared:
/// how many. Nothing can then be said about it being like another.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TooMany(pub u64);

/// The first register in which two processors differ: its number,
/// and what the boot processor and the other hold.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Unlike {
    /// The register.
    pub register: u32,
    /// What the processor that booted holds.
    pub boot: u64,
    /// What the other holds.
    pub own: u64,
}

fn intel<R>(r: &R, cpuid: &impl Fn(&R, u32, u32) -> [u32; 4]) -> bool {
    let [_, b, c, d] = cpuid(r, 0, 0);
    // "GenuineIntel".
    (b, d, c) == (0x756e_6547, 0x4965_6e69, 0x6c65_746e)
}

impl Likeness {
    /// Read it on the processor this runs on.
    ///
    /// On an Intel processor the revision's register is written with
    /// zero and the processor asked for its signature first, as its
    /// manual says the revision is read; on any other the register
    /// is only read (writing it is a fault on AMD's).
    ///
    /// # Errors
    /// [`TooMany`].
    pub fn read<R: Registers>(
        r: &mut R,
        cpuid: impl Fn(&R, u32, u32) -> [u32; 4],
    ) -> Result<Likeness, TooMany> {
        const HAS_RANGES: u32 = 1 << 12;
        const HAS_FIXED: u64 = 1 << 8;
        if intel(r, &cpuid) {
            r.set_msr(msr::REVISION, 0);
            let _ = cpuid(r, 1, 0);
        }
        let mut like = Likeness {
            revision: r.msr(msr::REVISION),
            attributes: r.msr(PAT),
            capability: 0,
            default: 0,
            fixed: [0; 11],
            variable: [(0, 0); MOST_RANGES],
        };
        let [_, _, _, d] = cpuid(r, 1, 0);
        if d & HAS_RANGES == 0 {
            return Ok(like);
        }
        like.capability = r.msr(msr::CAPABILITY);
        like.default = r.msr(msr::DEFAULT);
        if like.capability & HAS_FIXED != 0 {
            for (place, register) in like.fixed.iter_mut().zip(msr::FIXED) {
                *place = r.msr(register);
            }
        }
        let count = like.capability & 0xff;
        let wanted = usize::try_from(count).map_err(|_| TooMany(count))?;
        let places = like.variable.get_mut(..wanted).ok_or(TooMany(count))?;
        let mut register = msr::VARIABLE;
        for place in places {
            let base = r.msr(register);
            let mask = r.msr(register.wrapping_add(1));
            *place = (base, mask);
            register = register.wrapping_add(2);
        }
        Ok(like)
    }

    /// Where `own` is not like this, which is the boot processor's:
    /// the first register that differs, in the order they were read.
    #[must_use]
    pub fn differs(&self, own: &Likeness) -> Option<Unlike> {
        let unlike = |register: u32, boot: u64, own: u64| {
            (boot != own).then_some(Unlike {
                register,
                boot,
                own,
            })
        };
        let first = [
            (msr::REVISION, self.revision, own.revision),
            (PAT, self.attributes, own.attributes),
            (msr::CAPABILITY, self.capability, own.capability),
            (msr::DEFAULT, self.default, own.default),
        ]
        .into_iter()
        .find_map(|(register, a, b)| unlike(register, a, b));
        let fixed = || {
            msr::FIXED
                .into_iter()
                .zip(self.fixed.iter().zip(own.fixed.iter()))
                .find_map(|(register, (a, b))| unlike(register, *a, *b))
        };
        let variable = || {
            let mut register = msr::VARIABLE;
            for (a, b) in self.variable.iter().zip(own.variable.iter()) {
                if let Some(found) = unlike(register, a.0, b.0) {
                    return Some(found);
                }
                if let Some(found) = unlike(register.wrapping_add(1), a.1, b.1) {
                    return Some(found);
                }
                register = register.wrapping_add(2);
            }
            None
        };
        first.or_else(fixed).or_else(variable)
    }
}

/// The switch of the memory type ranges in their default's register.
const RANGES_ON: u64 = 1 << 11;
/// In CR0: the cache is not filled, and (never set here) writes are
/// not passed through.
const CACHE_OFF: u64 = 1 << 30;
const NOT_WRITE_THROUGH: u64 = 1 << 29;
/// In CR4: translations that outlast a change of address space.
const GLOBAL_PAGES: u64 = 1 << 7;

impl Likeness {
    /// Whether `own` differs from this only in what the memory type
    /// ranges hold: it has as many, and the same microcode and page
    /// attributes.
    #[must_use]
    pub fn ranges_only(&self, own: &Likeness) -> bool {
        self.revision == own.revision
            && self.attributes == own.attributes
            && self.capability == own.capability
    }

    /// Write the memory type ranges of the processor this runs on as
    /// this has them, which is the boot processor's. `flush` empties
    /// the processor's caches.
    ///
    /// The order is the one the processors' manuals give and FreeBSD
    /// keeps: global translations off, which forgets every
    /// translation; the cache no longer filled; caches emptied; the
    /// ranges switched off; each written; caches emptied again; the
    /// default and its switches as the boot processor has them; the
    /// two control registers as they were. `forget` has the
    /// processor forget every translation; it is asked only where
    /// global translations were off already, before the change and
    /// after it. Interrupts are off, the processor has not yet said
    /// that it runs, and no other processor is touched: theirs are
    /// as they are to be.
    ///
    /// Only for a processor [`Likeness::ranges_only`] is true of.
    pub fn give<R: Registers>(
        &self,
        r: &mut R,
        mut flush: impl FnMut(&mut R),
        mut forget: impl FnMut(&mut R),
    ) {
        const HAS_FIXED: u64 = 1 << 8;
        let (cr0, cr4) = (r.cr0(), r.cr4());
        // Switching global translations off or on forgets every
        // translation. Where they were off there is no switch to
        // do it, and the processor is told to forget.
        let global = cr4 & GLOBAL_PAGES != 0;
        r.set_cr4(cr4 & !GLOBAL_PAGES);
        if !global {
            forget(r);
        }
        r.set_cr0((cr0 & !NOT_WRITE_THROUGH) | CACHE_OFF);
        flush(r);
        let default = r.msr(msr::DEFAULT);
        r.set_msr(msr::DEFAULT, default & !RANGES_ON);
        if self.capability & HAS_FIXED != 0 {
            for (word, register) in self.fixed.iter().zip(msr::FIXED) {
                r.set_msr(register, *word);
            }
        }
        let count = usize::try_from(self.capability & 0xff).unwrap_or(0);
        let mut register = msr::VARIABLE;
        for (base, mask) in self.variable.iter().take(count) {
            r.set_msr(register, *base);
            r.set_msr(register.wrapping_add(1), *mask);
            register = register.wrapping_add(2);
        }
        flush(r);
        r.set_msr(msr::DEFAULT, self.default);
        r.set_cr0(cr0);
        if !global {
            forget(r);
        }
        r.set_cr4(cr4);
    }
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
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    /// A processor: the registers it has (reading another is a fault,
    /// here a panic), and what was done to it in order.
    struct Processor {
        held: BTreeMap<u32, u64>,
        did: RefCell<Vec<(&'static str, u32)>>,
        intel: bool,
        ranges: bool,
    }

    impl Registers for Processor {
        fn cr0(&self) -> u64 {
            0
        }
        fn set_cr0(&mut self, _: u64) {}
        fn cr4(&self) -> u64 {
            0
        }
        fn set_cr4(&mut self, _: u64) {}
        fn msr(&self, number: u32) -> u64 {
            self.did.borrow_mut().push(("read", number));
            *self
                .held
                .get(&number)
                .unwrap_or_else(|| panic!("no register {number:#x}"))
        }
        fn set_msr(&mut self, number: u32, value: u64) {
            assert!(self.intel && number == msr::REVISION && value == 0);
            self.did.borrow_mut().push(("write", number));
        }
    }

    impl Processor {
        fn cpuid(&self, leaf: u32) -> [u32; 4] {
            self.did.borrow_mut().push(("cpuid", leaf));
            match (leaf, self.intel) {
                (0, true) => [0x1b, 0x756e_6547, 0x6c65_746e, 0x4965_6e69],
                // "AuthenticAMD".
                (0, false) => [0x10, 0x6874_7541, 0x444d_4163, 0x6974_6e65],
                (1, _) => [0, 0, 0, if self.ranges { 1 << 12 } else { 0 }],
                _ => [0; 4],
            }
        }
        fn like(&mut self) -> Result<Likeness, TooMany> {
            self.did.borrow_mut().clear();
            Likeness::read(self, |p, leaf, _| p.cpuid(leaf))
        }
    }

    fn processor(intel: bool, variable: u64, fixed: bool) -> Processor {
        let mut held = BTreeMap::new();
        held.insert(msr::REVISION, if intel { 0x129 << 32 } else { 0x0b40_4023 });
        held.insert(PAT, 0x0007_0406_0007_0406);
        held.insert(
            msr::CAPABILITY,
            variable | if fixed { 1 << 8 } else { 0 } | 1 << 10,
        );
        held.insert(msr::DEFAULT, 0xc06);
        for (n, register) in msr::FIXED.into_iter().enumerate() {
            if fixed {
                held.insert(register, 0x0606_0606_0606_0606 ^ n as u64);
            }
        }
        for n in 0..variable.min(64) as u32 {
            held.insert(msr::VARIABLE + 2 * n, u64::from(n) << 32 | 6);
            held.insert(
                msr::VARIABLE + 2 * n + 1,
                0xf_8000_0800 | u64::from(n) << 36,
            );
        }
        Processor {
            held,
            did: RefCell::new(Vec::new()),
            intel,
            ranges: true,
        }
    }

    #[test]
    fn two_processors_set_up_alike_are_alike() {
        for intel in [false, true] {
            let (mut a, mut b) = (processor(intel, 8, true), processor(intel, 8, true));
            let (a, b) = (a.like().unwrap(), b.like().unwrap());
            assert_eq!(a.differs(&b), None);
            assert_eq!(a.variable[7], (7 << 32 | 6, 0xf_8000_0800 | 7 << 36));
            assert_eq!(a.variable[8], (0, 0));
            assert_eq!(a.fixed[10], 0x0606_0606_0606_0606 ^ 10);
        }
    }

    /// Any one register that differs is found, and it is the first
    /// that differs that is named.
    #[test]
    fn a_processor_the_firmware_left_otherwise_is_unlike_in_that_register() {
        let boot = processor(false, 8, true).like().unwrap();
        let mut registers: Vec<u32> = [msr::REVISION, PAT, msr::CAPABILITY, msr::DEFAULT].to_vec();
        registers.extend(msr::FIXED);
        registers.extend((0..16).map(|n| msr::VARIABLE + n));
        for register in registers.iter().copied() {
            let mut other = processor(false, 8, true);
            let was = other.held[&register];
            // Not the count of ranges: that is another test.
            let now = was ^ 1 << 40;
            other.held.insert(register, now);
            let own = other.like().unwrap();
            assert_eq!(
                boot.differs(&own),
                Some(Unlike {
                    register,
                    boot: was,
                    own: now
                }),
                "{register:#x}"
            );
        }
        // Two differ: the microcode's revision is said before a range.
        let mut other = processor(false, 8, true);
        other.held.insert(msr::REVISION, 0x0b40_4000);
        other.held.insert(msr::VARIABLE + 5, 0);
        let own = other.like().unwrap();
        assert_eq!(boot.differs(&own).unwrap().register, msr::REVISION);
        // One range fewer.
        let own = processor(false, 7, true).like().unwrap();
        assert_eq!(boot.differs(&own).unwrap().register, msr::CAPABILITY);
    }

    /// The revision is read as each maker says: on Intel's after a
    /// write of zero and the signature, on any other with no write.
    /// Registers a processor does not have are not read.
    #[test]
    fn only_registers_that_are_there_are_touched_and_in_the_makers_order() {
        let mut p = processor(true, 2, true);
        p.like().unwrap();
        assert_eq!(
            p.did.borrow()[..4],
            [
                ("cpuid", 0),
                ("write", msr::REVISION),
                ("cpuid", 1),
                ("read", msr::REVISION)
            ]
        );
        let mut p = processor(false, 2, true);
        p.like().unwrap();
        assert!(p.did.borrow().iter().all(|d| d.0 != "write"));
        // No fixed ranges: none of their registers is there.
        let mut p = processor(false, 2, false);
        let like = p.like().unwrap();
        assert_eq!(like.fixed, [0; 11]);
        // No memory type ranges at all: the capability is not read.
        let mut p = processor(false, 0, false);
        p.ranges = false;
        p.held.remove(&msr::CAPABILITY);
        p.held.remove(&msr::DEFAULT);
        let like = p.like().unwrap();
        assert_eq!((like.capability, like.default), (0, 0));
        // More ranges than are compared: said, and none read past
        // the room for them.
        let mut p = processor(false, 33, true);
        assert_eq!(p.like(), Err(TooMany(33)));
        let mut p = processor(false, 32, true);
        assert!(p.like().is_ok());
    }

    /// A processor whose every register can be written, and what was
    /// done to it in order.
    #[derive(Default)]
    struct Written {
        cr0: u64,
        cr4: u64,
        held: BTreeMap<u32, u64>,
        did: Vec<(&'static str, u64, u64)>,
    }

    impl Registers for Written {
        fn cr0(&self) -> u64 {
            self.cr0
        }
        fn set_cr0(&mut self, value: u64) {
            self.did.push(("cr0", 0, value));
            self.cr0 = value;
        }
        fn cr4(&self) -> u64 {
            self.cr4
        }
        fn set_cr4(&mut self, value: u64) {
            self.did.push(("cr4", 0, value));
            self.cr4 = value;
        }
        fn msr(&self, number: u32) -> u64 {
            *self.held.get(&number).unwrap_or(&0)
        }
        fn set_msr(&mut self, number: u32, value: u64) {
            self.did.push(("msr", u64::from(number), value));
            self.held.insert(number, value);
        }
    }

    /// A processor an emulator reset: no range, the switch off. It
    /// gets the boot processor's, in the order the manuals give, and
    /// is then like it.
    #[test]
    fn a_processor_that_lost_its_ranges_is_given_the_boot_processors() {
        let boot = processor(false, 3, true).like().unwrap();
        let mut reset = processor(false, 3, true);
        for register in msr::FIXED {
            reset.held.insert(register, 0);
        }
        for n in 0..6 {
            reset.held.insert(msr::VARIABLE + n, 0);
        }
        reset.held.insert(msr::DEFAULT, 0);
        let own = reset.like().unwrap();
        assert_eq!(boot.differs(&own).unwrap().register, msr::DEFAULT);
        assert!(boot.ranges_only(&own));

        let before = (0x8005_0033u64, 0x0035_06a0u64);
        let mut p = Written {
            cr0: before.0,
            cr4: before.1,
            ..Written::default()
        };
        // Its switch is on with another default, to show it goes
        // off first.
        p.held.insert(msr::DEFAULT, 0x800);
        p.held.insert(msr::CAPABILITY, boot.capability);
        boot.give(
            &mut p,
            |p| p.did.push(("flush", 0, 0)),
            |p| p.did.push(("forget", 0, 0)),
        );
        let did = p.did.clone();
        // Global translations were on: switching them off and on
        // forgets, and nothing else is asked to.
        assert!(did.iter().all(|d| d.0 != "forget"));
        // Global translations off, then the cache, then the flush.
        assert_eq!(did[0], ("cr4", 0, before.1 & !(1 << 7)));
        assert_eq!(did[1], ("cr0", 0, before.0 | 1 << 30));
        assert_eq!(did[2], ("flush", 0, 0));
        // The ranges are switched off before one is written.
        assert_eq!(did[3], ("msr", u64::from(msr::DEFAULT), 0));
        let ranges = &did[4..did.len() - 4];
        assert_eq!(ranges.len(), 11 + 6);
        for (n, register) in msr::FIXED.into_iter().enumerate() {
            assert_eq!(ranges[n], ("msr", u64::from(register), boot.fixed[n]));
        }
        for n in 0..3 {
            let (base, mask) = boot.variable[n];
            let register = u64::from(msr::VARIABLE) + 2 * n as u64;
            assert_eq!(ranges[11 + 2 * n], ("msr", register, base));
            assert_eq!(ranges[12 + 2 * n], ("msr", register + 1, mask));
        }
        // Flushed again, switched on as the boot processor has it,
        // and the control registers as they were, the cache last
        // off and first on.
        let end = &did[did.len() - 4..];
        assert_eq!(end[0], ("flush", 0, 0));
        assert_eq!(end[1], ("msr", u64::from(msr::DEFAULT), boot.default));
        assert_eq!(end[2], ("cr0", 0, before.0));
        assert_eq!(end[3], ("cr4", 0, before.1));
        assert_eq!((p.cr0, p.cr4), before);
        // Read again, it is like the boot processor.
        for (register, value) in &p.held {
            reset.held.insert(*register, *value);
        }
        assert_eq!(boot.differs(&reset.like().unwrap()), None);
    }

    /// No fixed ranges: none of their registers is written. And what
    /// cannot be given is told apart from what can.
    #[test]
    fn only_ranges_that_are_there_are_written_and_nothing_else_is_given() {
        let boot = processor(false, 2, false).like().unwrap();
        let mut p = Written::default();
        boot.give(&mut p, |_| {}, |p| p.did.push(("forget", 0, 0)));
        let written: Vec<u64> = p.did.iter().filter(|d| d.0 == "msr").map(|d| d.1).collect();
        assert_eq!(written, [0x2ff, 0x200, 0x201, 0x202, 0x203, 0x2ff]);
        // Global translations were off on this one: it is told to
        // forget, once before the cache is switched off and once
        // after it is back, and before the last control register.
        let order: Vec<&str> = p.did.iter().filter(|d| d.0 != "msr").map(|d| d.0).collect();
        assert_eq!(order, ["cr4", "forget", "cr0", "cr0", "forget", "cr4"]);
        // Another revision, other page attributes, another count:
        // not a matter of the ranges.
        let mut other = boot;
        other.revision += 1;
        assert!(!boot.ranges_only(&other));
        let mut other = boot;
        other.attributes = 0;
        assert!(!boot.ranges_only(&other));
        let mut other = boot;
        other.capability = 3;
        assert!(!boot.ranges_only(&other));
        let mut other = boot;
        other.variable[1] = (0, 0);
        other.default = 0;
        assert!(boot.ranges_only(&other));
    }
}
