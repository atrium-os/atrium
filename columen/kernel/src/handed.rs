//! What the root task is handed of the machine's devices (hardware
//! layer design §5e, H5-8): the ranges of registers of every PCI
//! function, configuration space in pieces, and the list of functions
//! with the group each is in.
//!
//! Found once, on the boot core, when the IOMMUs are on and every
//! device is blocked. Each range becomes an untyped object that only
//! frames are made from and that the kernel never reads or writes
//! again. What is in no range, and so in no object:
//!
//! - the registers and the configuration page of every IOMMU's own
//!   function;
//! - a range the caller's rule refuses: memory, registers the kernel
//!   drives, addresses the processor has not;
//! - a range that lies over one already taken.
//!
//! Each of those is counted and the count is said.

use columen_abi::boot::{Function, Group};
use columen_hal::acpi::{ConfigSpaces, Iommus};
use columen_hal::pci;

/// How the devices of a machine send their interrupts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sends {
    /// No device's interrupt is delivered.
    Nothing,
    /// Every group has a table of its own of `entries` entries, looked
    /// up with the number written to `address`, from nought on.
    Alike {
        /// Where a device writes.
        address: u64,
        /// How many entries each table has.
        entries: u8,
    },
    /// No group's device sends a message; each group has `lines` wires
    /// of its own to the interrupt controller (lines design, L-1): a
    /// test image's group of a device that masters nothing, with no
    /// IOMMU (columen-lines.md §2; never in a kernel that ships).
    Lines {
        /// How many each group has: at most [`Group::MOST_LINES`].
        lines: u8,
    },
}

impl Sends {
    /// What the root task is told of the group with that number.
    #[must_use]
    pub fn of(&self, number: u16) -> Option<Group> {
        match *self {
            Sends::Nothing => None,
            Sends::Alike { address, entries } => Some(Group {
                number,
                entries,
                lines: 0,
                first: 0,
                address,
            }),
            Sends::Lines { lines } => Some(Group {
                number,
                entries: 0,
                lines,
                first: 0,
                address: 0,
            }),
        }
    }
}

/// The most ranges handed out. More are counted as left out.
pub const MOST_RANGES: usize = 96;
/// The most functions listed: every one that is in a group, and every
/// IOMMU's own.
pub const MOST_LISTED: usize = pci::MOST_FUNCTIONS + columen_hal::acpi::MAX_IOMMUS;
/// The largest piece configuration space is cut into: a segment's
/// whole space, 256 buses of a megabyte each.
const MOST_PIECE_BITS: u8 = 28;

/// What a range is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Of {
    /// Registers of a function, by one base address register.
    Registers {
        /// The segment group.
        segment: u16,
        /// Bus, device and function in one number.
        number: u16,
        /// Which register: 0 to 5.
        bar: u8,
    },
    /// Configuration space, a page for each function from `first` on.
    Config {
        /// The segment group.
        segment: u16,
        /// The function its first page is of.
        first: u16,
    },
}

/// A range of device memory to hand out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Range {
    /// Where it begins: a multiple of its size.
    pub base: u64,
    /// Its size as a power of two.
    pub bits: u8,
    /// What it is.
    pub of: Of,
}

/// Everything found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Handed {
    ranges: [Range; MOST_RANGES],
    count: usize,
    functions: [Function; MOST_LISTED],
    listed: usize,
    /// How the devices send their interrupts.
    pub sends: Sends,
    /// Ranges of registers that are in no object: refused by the
    /// rule, over another range, or more than there is room to hand
    /// out.
    pub left_out: u32,
    /// Base address registers the walk itself left out: smaller than
    /// a page, with no address, of a kind nobody defined.
    pub unread: u32,
}

impl Handed {
    /// Nothing.
    #[must_use]
    pub const fn none() -> Handed {
        Handed {
            ranges: [Range {
                base: 0,
                bits: 0,
                of: Of::Config {
                    segment: 0,
                    first: 0,
                },
            }; MOST_RANGES],
            count: 0,
            functions: [Function {
                segment: 0,
                number: 0,
                group: None,
            }; MOST_LISTED],
            listed: 0,
            sends: Sends::Nothing,
            left_out: 0,
            unread: 0,
        }
    }

    /// One range and one function, sent as `sends`: a test image's
    /// device of its own, made in a constant.
    #[must_use]
    pub const fn one(range: Range, function: Function, sends: Sends) -> Handed {
        let mut h = Handed::none();
        if let Some(r) = h.ranges.first_mut() {
            *r = range;
            h.count = 1;
        }
        if let Some(f) = h.functions.first_mut() {
            *f = function;
            h.listed = 1;
        }
        h.sends = sends;
        h
    }

    /// The ranges, configuration space first.
    #[must_use]
    pub fn ranges(&self) -> &[Range] {
        self.ranges.get(..self.count).unwrap_or(&[])
    }

    /// The functions: those in a group as the walk finds them, then
    /// the IOMMUs' own.
    #[must_use]
    pub fn functions(&self) -> &[Function] {
        self.functions.get(..self.listed).unwrap_or(&[])
    }

    fn apart(&self, base: u64, bits: u8) -> bool {
        let end = |base: u64, bits: u8| {
            1u64.checked_shl(u32::from(bits))
                .and_then(|size| base.checked_add(size))
        };
        let Some(to) = end(base, bits) else {
            return false;
        };
        self.ranges()
            .iter()
            .all(|r| end(r.base, r.bits).is_some_and(|r_to| to <= r.base || r_to <= base))
    }

    /// One more range. `false` if there is no room for it. Whether it
    /// may be handed out is for the caller to have looked at.
    pub fn put(&mut self, range: Range) -> bool {
        let Some(place) = self.ranges.get_mut(self.count) else {
            return false;
        };
        *place = range;
        self.count = self.count.saturating_add(1);
        true
    }

    /// One more function in the list. Nothing if there is no room.
    pub fn list(&mut self, function: Function) {
        if let Some(place) = self.functions.get_mut(self.listed) {
            *place = function;
            self.listed = self.listed.saturating_add(1);
        }
    }
}

/// Find what is handed out, into `out`, which must be
/// [`Handed::none`]. `allowed` says whether a range of registers, by
/// its address and size in bytes, may be a driver's at all.
///
/// Reading the size of a range writes to the function's base address
/// registers and sets them back, with the function's decoding off for
/// that moment ([`pci::bars`]). Nothing else is written.
pub fn find<C: pci::Config>(
    config: &mut C,
    spaces: &ConfigSpaces,
    iommus: &Iommus,
    allowed: impl Fn(u64, u64) -> bool,
    out: &mut Handed,
) {
    // Configuration space first: it is where the firmware's table
    // says, and no register of a device may lie over it.
    for space in spaces.ranges() {
        let Some(base) = space.function(space.first_bus, 0, 0) else {
            continue;
        };
        let buses = u64::from(space.last_bus.saturating_sub(space.first_bus)).saturating_add(1);
        let bytes = buses.saturating_mul(1 << 20);
        let mut without = [u64::MAX; columen_hal::acpi::MAX_IOMMUS];
        for (place, unit) in without.iter_mut().zip(iommus.units()) {
            if unit.segment != space.segment {
                continue;
            }
            let [bus, low] = unit.function.to_be_bytes();
            if let Some(at) = space.function(bus, low >> 3, low & 7) {
                *place = at;
            }
        }
        pci::pieces(base, bytes, &without, MOST_PIECE_BITS, |at, bits| {
            let first = at
                .checked_sub(base)
                .map(|offset| offset >> 12)
                .and_then(|pages| pages.checked_add(u64::from(space.first_bus) << 8))
                .and_then(|first| u16::try_from(first).ok());
            let put = first.is_some_and(|first| {
                out.put(Range {
                    base: at,
                    bits,
                    of: Of::Config {
                        segment: space.segment,
                        first,
                    },
                })
            });
            if !put {
                out.left_out = out.left_out.saturating_add(1);
            }
        });
    }
    // The functions, and the group of each.
    let groups = pci::groups(config, spaces, iommus);
    for member in groups.members() {
        out.list(Function {
            segment: member.segment,
            number: member.number,
            group: member.given,
        });
    }
    for unit in iommus.units() {
        out.list(Function {
            segment: unit.segment,
            number: unit.function,
            group: None,
        });
    }
    // The registers of each function that is not an IOMMU's own.
    pci::each(config, spaces, |config, function| {
        let own = iommus
            .units()
            .iter()
            .any(|u| u.segment == function.segment && u.function == function.number);
        if own {
            return;
        }
        let bars = pci::bars(config, &function);
        out.unread = out.unread.saturating_add(u32::from(bars.left_out));
        for bar in bars.ranges() {
            let bytes = 1u64.checked_shl(u32::from(bar.bits));
            let fine = bytes.is_some_and(|bytes| allowed(bar.base, bytes))
                && out.apart(bar.base, bar.bits)
                && out.put(Range {
                    base: bar.base,
                    bits: bar.bits,
                    of: Of::Registers {
                        segment: function.segment,
                        number: function.number,
                        bar: bar.index,
                    },
                });
            if !fine {
                out.left_out = out.left_out.saturating_add(1);
            }
        }
    });
}
