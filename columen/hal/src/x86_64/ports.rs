//! The I/O ports the kernel keeps for itself, whatever a capability to
//! the machine's ports says (kernel spec §7.4).
//!
//! It is a list of what is known to be dangerous: what resets or stops
//! the processors, what runs the firmware's own code, what reaches
//! memory with no IOMMU in front of it, what holds interrupts back, and
//! what the kernel drives itself. Part of it is the same on every
//! machine built as a PC, and part of it the firmware's fixed
//! description table says. It is not a list of all that is dangerous on
//! a machine: whoever hands out ranges hands out those it knows.

use crate::acpi::{Bytes, Error, Table};
use columen_abi::ports::{Ports, Width};

/// Those of every PC: the first port, how many, and what is there.
pub const ALWAYS: [(u16, u32, &str); 17] = [
    (0x00, 0x20, "the old DMA controller"),
    (0x20, 2, "the old interrupt controller"),
    (0x2e, 2, "the board's configuration"),
    (0x40, 4, "the old timer"),
    (0x4e, 2, "the board's configuration"),
    (0x61, 1, "what raises an NMI"),
    (0x70, 8, "what holds NMIs back, and the firmware's settings"),
    (0x80, 0x10, "the old DMA controller's pages"),
    (0x92, 1, "reset"),
    (0xa0, 2, "the old interrupt controller"),
    (0xb2, 2, "what runs the firmware's code"),
    (0xc0, 0x20, "the old DMA controller"),
    (0x40b, 1, "the old DMA controller"),
    (0x4d0, 2, "the old interrupt controller"),
    (0x4d6, 1, "the old DMA controller"),
    (0xcd6, 2, "the board's power management"),
    (0xcf8, 8, "configuration space, and reset"),
];

/// The most ranges besides those that are always kept: the firmware's
/// table names 18 at most, and an image keeps two.
const MOST: usize = 24;

/// The ports the kernel keeps on this machine.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Kept {
    /// Each by its first port and its last, a form that is small: this
    /// is part of what the boot's stack and the image keep.
    more: [(u16, u16); MOST],
    /// How many of them there are, or more than there is room for:
    /// then every port is kept.
    used: u8,
}

/// Where a block of the fixed description table is said: the short
/// form's address and the long form's, and the byte that says how many
/// ports the block has, each by its place in the table, nought for a
/// form the table does not have for it.
const BLOCKS: [(u32, u32, u32); 11] = [
    // The port that calls the firmware.
    (48, 0, 0),
    // The two event blocks, the two control blocks (sleep is entered
    // there), the second control block.
    (56, 148, 88),
    (60, 160, 88),
    (64, 172, 89),
    (68, 184, 89),
    (72, 196, 90),
    // The two blocks of general events.
    (80, 220, 92),
    (84, 232, 93),
    // Reset; sleep on machines without the blocks above.
    (0, 116, 0),
    (0, 244, 0),
    (0, 256, 0),
];

impl Kept {
    /// Those every machine has.
    pub const ALWAYS: Kept = Kept {
        more: [(0, 0); MOST],
        used: 0,
    };

    /// Those and the ones the fixed description table (`FACP`) names.
    /// A field the table is too short for names none, and neither does
    /// an address that is nought or no port's.
    ///
    /// # Errors
    /// [`Error::NotMemory`] and the others of reading a table.
    pub fn read(mem: &impl Bytes, t: &Table) -> Result<Kept, Error> {
        /// The space of the I/O ports, in the long form.
        const PORTS: u8 = 1;
        let mut kept = Kept::ALWAYS;
        for (short, long, length) in BLOCKS {
            let said: u32 = match length {
                0 => 0,
                at => t.byte(mem, at)?.unwrap_or(0).into(),
            };
            if short != 0 {
                let at = t.word(mem, short)?.unwrap_or(0);
                kept.name(u64::from(at), said);
            }
            if long == 0 {
                continue;
            }
            if let Some((PORTS, bits, address)) = t.address(mem, long)? {
                kept.name(address, said.max(u32::from(bits).div_ceil(8)));
            }
        }
        Ok(kept)
    }

    /// Keep `count` ports from `address`, one at least, as far as they
    /// are ports.
    fn name(&mut self, address: u64, count: u32) {
        let Some(first) = u16::try_from(address).ok().filter(|p| *p != 0) else {
            return;
        };
        let room = columen_abi::ports::ALL_PORTS.saturating_sub(first.into());
        if let Some(range) = Ports::new(first, count.clamp(1, room)) {
            self.keep(range);
        }
    }

    /// Keep these ports too.
    pub fn keep(&mut self, range: Ports) {
        if self.ranges().any(|k| k.holds(range)) {
            return;
        }
        let last = u32::from(range.first())
            .saturating_add(range.count())
            .saturating_sub(1);
        let last = u16::try_from(last).unwrap_or(u16::MAX);
        if let Some(free) = self.more.get_mut(usize::from(self.used)) {
            *free = (range.first(), last);
        }
        self.used = self.used.saturating_add(1);
    }

    /// Those that are kept besides the ones that always are.
    fn ranges(&self) -> impl Iterator<Item = Ports> + '_ {
        self.more
            .iter()
            .take(self.used.into())
            .filter_map(|(first, last)| {
                let count = u32::from(*last).checked_sub(u32::from(*first))?;
                Ports::new(*first, count.saturating_add(1))
            })
    }

    /// Whether an access of `width` at `port` touches a port that is
    /// kept, or one past the last.
    #[must_use]
    pub fn touches(&self, port: u16, width: Width) -> bool {
        let Some(touched) = width.at(port) else {
            return true;
        };
        usize::from(self.used) > MOST
            || ALWAYS.iter().any(|(first, count, _)| {
                Ports::new(*first, *count).is_none_or(|k| k.meets(touched))
            })
            || self.ranges().any(|k| k.meets(touched))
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
    fn an_access_that_touches_a_kept_port_with_any_byte_is_seen() {
        let kept = Kept::ALWAYS;
        let ports = |(first, count, _): &(u16, u32, &str)| {
            let first = u32::from(*first);
            first..first + *count
        };
        for port in 0..=u16::MAX {
            for width in Width::ALL {
                let mine = u32::from(port)..u32::from(port) + u32::from(width.raw());
                let any = mine
                    .clone()
                    .any(|p| p > 0xffff || ALWAYS.iter().any(|k| ports(k).contains(&p)));
                assert_eq!(kept.touches(port, *width), any, "{port:#x} {width:?}");
            }
        }
        // Four bytes from 0xcf5 reach the first of configuration space.
        assert!(!kept.touches(0xcf4, Width::Four));
        assert!(kept.touches(0xcf5, Width::Four));
        // What the first drivers are for.
        for port in [0x60, 0x62, 0x64, 0x66, 0x3f8, 0x3ff] {
            assert!(!kept.touches(port, Width::One), "{port:#x}");
        }
    }

    #[test]
    fn with_no_room_to_say_more_everything_is_kept() {
        let mut kept = Kept::ALWAYS;
        for n in 0..24u16 {
            // The same again takes no room.
            for _ in 0..2 {
                kept.keep(Ports::new(0x1000 + 0x10 * n, 4).unwrap());
            }
            assert!(!kept.touches(0x8000, Width::One));
        }
        assert!(kept.touches(0x1173, Width::One) && !kept.touches(0x1174, Width::One));
        kept.keep(Ports::new(0x9000, 1).unwrap());
        assert!(kept.touches(0x9000, Width::One) && kept.touches(0x8000, Width::One));
    }
}
