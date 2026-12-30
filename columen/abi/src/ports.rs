//! A range of I/O ports, as the badge of a capability to the machine's
//! ports says it (kernel spec §7.4), and the width of one access.
//!
//! This is the one badge the kernel reads. It says the first port in
//! bits 0 to 15 and how many there are in bits 16 to 32, one at least,
//! so it is never nought, and no bit beyond those is set. A capability
//! made from another has a range inside the other's.

/// How many ports there are.
pub const ALL_PORTS: u32 = 1 << 16;

/// A range of ports: at least one, and none past the last.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ports {
    first: u16,
    count: u32,
}

impl Ports {
    /// Every port: what the capability made at boot has.
    pub const ALL: Ports = Ports {
        first: 0,
        count: ALL_PORTS,
    };

    /// `count` ports from `first`, or nothing where that is none or
    /// reaches past the last port.
    #[must_use]
    pub fn new(first: u16, count: u32) -> Option<Ports> {
        let end = u32::from(first).checked_add(count)?;
        (count != 0 && end <= ALL_PORTS).then_some(Ports { first, count })
    }

    /// The range a badge says, or nothing for a word that says none.
    #[must_use]
    pub fn from_raw(raw: u64) -> Option<Ports> {
        let first = u16::try_from(raw & 0xffff).ok()?;
        Ports::new(first, u32::try_from(raw >> 16).ok()?)
    }

    /// The badge that says this range.
    #[must_use]
    pub fn raw(self) -> u64 {
        u64::from(self.first) | u64::from(self.count) << 16
    }

    /// The first port.
    #[must_use]
    pub const fn first(self) -> u16 {
        self.first
    }

    /// How many ports there are in it.
    #[must_use]
    pub const fn count(self) -> u32 {
        self.count
    }

    /// The first port after it: 65,536 after the last.
    fn end(self) -> u32 {
        u32::from(self.first).saturating_add(self.count)
    }

    /// Whether every port of `other` is in this range.
    #[must_use]
    pub fn holds(self, other: Ports) -> bool {
        self.first <= other.first && other.end() <= self.end()
    }

    /// Whether this range and `other` have a port in common.
    #[must_use]
    pub fn meets(self, other: Ports) -> bool {
        u32::from(self.first) < other.end() && u32::from(other.first) < self.end()
    }
}

numbered! {
    /// How many bytes one access to the ports moves, each at a port of
    /// its own, the lowest at the port named.
    pub enum Width: u8 {
        /// One byte.
        One = 1, "1";
        /// Two.
        Two = 2, "2";
        /// Four.
        Four = 4, "4";
    }
}

impl Width {
    /// The ports an access of this width at `port` touches, or nothing
    /// where it would reach past the last.
    #[must_use]
    pub fn at(self, port: u16) -> Option<Ports> {
        Ports::new(port, u32::from(self.raw()))
    }

    /// `value`, where it is one this many bytes can say.
    #[must_use]
    pub fn fits(self, value: u64) -> Option<u32> {
        let most = match self {
            Width::One => 0xff,
            Width::Two => 0xffff,
            Width::Four => u32::MAX,
        };
        u32::try_from(value).ok().filter(|v| *v <= most)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    #[test]
    fn a_badge_says_a_range_or_none() {
        let com = Ports::new(0x3f8, 8).unwrap();
        assert_eq!(com.raw(), 0x0008_03f8);
        assert_eq!(Ports::ALL.raw(), 1 << 32);
        for range in [com, Ports::ALL, Ports::new(0xffff, 1).unwrap()] {
            assert_eq!(Ports::from_raw(range.raw()), Some(range));
            assert_ne!(range.raw(), 0);
        }
        // None, past the last, and bits that say nothing.
        for raw in [
            0,
            0x3f8,
            0x0002_ffff,
            (1 << 32) | 1,
            (1 << 32) | (1 << 16),
            1 << 33,
            1 << 63 | com.raw(),
            1 << 48 | com.raw(),
            u64::MAX,
        ] {
            assert_eq!(Ports::from_raw(raw), None, "{raw:#x}");
        }
    }

    #[test]
    fn a_range_holds_what_lies_in_it_and_nothing_past_either_end() {
        let com = Ports::new(0x3f8, 8).unwrap();
        for first in 0x3e0..0x410u16 {
            for count in 1..0x20u32 {
                let other = Ports::new(first, count).unwrap();
                let ports = |r: Ports| {
                    let first = u32::from(r.first());
                    first..first + r.count()
                };
                let inside = ports(other).all(|p| ports(com).contains(&p));
                let common = ports(other).any(|p| ports(com).contains(&p));
                assert_eq!(com.holds(other), inside, "{first:#x} {count}");
                assert_eq!(com.meets(other), common, "{first:#x} {count}");
                assert_eq!(other.meets(com), common, "{first:#x} {count}");
            }
        }
        assert!(Ports::ALL.holds(Ports::ALL));
        assert!(!com.holds(Ports::ALL));
    }

    #[test]
    fn an_access_is_one_two_or_four_ports_and_reaches_none_past_the_last() {
        assert_eq!(Width::from_raw(3), None);
        assert_eq!(Width::from_raw(8), None);
        assert_eq!(Width::Four.at(0xfffc), Ports::new(0xfffc, 4));
        assert_eq!(Width::Four.at(0xfffd), None);
        assert_eq!(Width::Two.at(0xffff), None);
        assert_eq!(Width::One.at(0xffff), Ports::new(0xffff, 1));
        assert_eq!(Width::One.fits(0xff), Some(0xff));
        assert_eq!(Width::One.fits(0x100), None);
        assert_eq!(Width::Two.fits(0x1_0000), None);
        assert_eq!(Width::Four.fits(0xffff_ffff), Some(u32::MAX));
        assert_eq!(Width::Four.fits(1 << 32), None);
    }
}
