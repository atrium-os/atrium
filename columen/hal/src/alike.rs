//! Whether a processor that was started is like the one that booted,
//! in what the firmware set up and the kernel relies on being the
//! same everywhere (quirks register §5d, Q-23 and Q-24): how memory
//! is cached, and the microcode's revision. Firmware has been seen to
//! leave a started processor with other memory type ranges than the
//! boot processor's, and to update the microcode of the boot
//! processor only. One that differs is left out; nothing is copied
//! from one processor to another.

use crate::features::control::{Registers, PAT};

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

fn intel(cpuid: &impl Fn(u32, u32) -> [u32; 4]) -> bool {
    let [_, b, c, d] = cpuid(0, 0);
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
    pub fn read(
        r: &mut impl Registers,
        cpuid: impl Fn(u32, u32) -> [u32; 4],
    ) -> Result<Likeness, TooMany> {
        const HAS_RANGES: u32 = 1 << 12;
        const HAS_FIXED: u64 = 1 << 8;
        if intel(&cpuid) {
            r.set_msr(msr::REVISION, 0);
            let _ = cpuid(1, 0);
        }
        let mut like = Likeness {
            revision: r.msr(msr::REVISION),
            attributes: r.msr(PAT),
            capability: 0,
            default: 0,
            fixed: [0; 11],
            variable: [(0, 0); MOST_RANGES],
        };
        let [_, _, _, d] = cpuid(1, 0);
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
            let held = self.held.clone();
            let (intel, ranges) = (self.intel, self.ranges);
            let did = RefCell::new(Vec::new());
            let ask = Processor {
                held,
                did,
                intel,
                ranges,
            };
            Likeness::read(self, |leaf, _| ask.cpuid(leaf))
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
            p.did.borrow()[..2],
            [("write", msr::REVISION), ("read", msr::REVISION)]
        );
        let mut p = processor(false, 2, true);
        p.like().unwrap();
        assert!(p.did.borrow().iter().all(|d| d.0 == "read"));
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
}
