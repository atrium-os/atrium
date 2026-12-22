//! PCI configuration space, as far as the kernel itself reads and
//! writes it: finding the functions there are, switching off their
//! right to write to memory before the IOMMU is on, and reading where
//! their registers lie (hardware layer design §5e, H5-2 and H5-8).
//!
//! Everything else in configuration space is the root task's. What is
//! read here is a device's own word about itself: every value is
//! bounded before it is used, and a device that answers nonsense is
//! left out, not believed.

use crate::acpi::{ConfigSpaces, Iommus};

/// Configuration space where the firmware's table says it is, by
/// physical address. A function that is not there reads as all ones
/// and ignores writes.
pub trait Config {
    /// Two bytes; `None` if the address is not configuration space.
    fn read16(&self, at: u64) -> Option<u16>;
    /// Four bytes.
    fn read32(&self, at: u64) -> Option<u32>;
    /// Two bytes. The command register is written this way only: the
    /// status register beside it clears bits that are written as one.
    fn write16(&mut self, at: u64, value: u16);
    /// Four bytes.
    fn write32(&mut self, at: u64, value: u32);
}

/// Offsets in a function's header.
pub mod offset {
    /// The vendor's number; all ones where there is no function.
    pub const VENDOR: u64 = 0x00;
    /// The command register.
    pub const COMMAND: u64 = 0x04;
    /// The class: subclass in the low byte, class in the high.
    pub const CLASS: u64 = 0x0a;
    /// The header's layout, and in bit 7 whether the device has more
    /// functions than the first.
    pub const HEADER: u64 = 0x0e;
    /// The first base address register.
    pub const BARS: u64 = 0x10;
}

/// Bits of the command register.
pub mod command {
    /// The function answers at its I/O ports.
    pub const PORTS: u16 = 1 << 0;
    /// The function answers at its memory addresses.
    pub const MEMORY: u16 = 1 << 1;
    /// The function may start transfers of its own: read and write
    /// memory.
    pub const MASTER: u16 = 1 << 2;
}

/// One function that is there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Function {
    /// Its PCI segment.
    pub segment: u16,
    /// Bus, device and function in one number.
    pub number: u16,
    /// Where its 4 KiB of configuration space are.
    pub at: u64,
    /// The header's layout: 0 a device, 1 a bridge, 2 a CardBus
    /// bridge; anything else is nothing this code reads further.
    pub layout: u8,
}

/// Call `each` for every function there is, bus by bus as the
/// firmware's table lists configuration space. Only reads are made
/// here; `each` gets the configuration space to do more. A device
/// with no first function has none, and one whose header does not say
/// "more functions" has the first only.
pub fn each<C: Config>(
    config: &mut C,
    spaces: &ConfigSpaces,
    mut each: impl FnMut(&mut C, Function),
) {
    for space in spaces.ranges() {
        for bus in space.first_bus..=space.last_bus {
            for device in 0..32u8 {
                for function in 0..8u8 {
                    let Some(at) = space.function(bus, device, function) else {
                        continue;
                    };
                    let word = |c: &C, o: u64| at.checked_add(o).and_then(|a| c.read16(a));
                    let there = word(config, offset::VENDOR).is_some_and(|v| v != 0xffff);
                    if !there {
                        if function == 0 {
                            break;
                        }
                        continue;
                    }
                    let header = word(config, offset::HEADER).unwrap_or(0);
                    each(
                        config,
                        Function {
                            segment: space.segment,
                            number: (u16::from(bus) << 8)
                                | (u16::from(device) << 3)
                                | u16::from(function),
                            at,
                            layout: u8::try_from(header & 0x7f).unwrap_or(0x7f),
                        },
                    );
                    if function == 0 && header & 0x80 == 0 {
                        break;
                    }
                }
            }
        }
    }
}

/// What a walk that switches bus mastering off found.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Quieted {
    /// How many functions there are, the IOMMUs' own not counted.
    pub functions: u32,
    /// How many of them had the bit set, and were written.
    pub cleared: u32,
    /// The first function that still has it set after the write, if
    /// any: its segment and number.
    pub deaf: Option<(u16, u16)>,
}

fn is_unit(iommus: &Iommus, f: &Function) -> bool {
    iommus
        .units()
        .iter()
        .any(|u| (u.segment, u.function) == (f.segment, f.number))
}

/// Take from every function its right to start transfers, bridges
/// included (a bridge without it passes nothing on from below), and
/// read each back. An IOMMU's own function is not touched: it writes
/// to its own logs only, and the kernel has yet to start it.
///
/// For the time between the firmware letting go and the IOMMU being
/// on. It binds a device that obeys the bit; one that does not is
/// what stays trusted for that time.
pub fn quiet<C: Config>(config: &mut C, spaces: &ConfigSpaces, iommus: &Iommus) -> Quieted {
    let mut found = Quieted::default();
    each(config, spaces, |c, f| {
        if is_unit(iommus, &f) {
            return;
        }
        found.functions = found.functions.saturating_add(1);
        let Some(at) = f.at.checked_add(offset::COMMAND) else {
            return;
        };
        let set = |c: &C| c.read16(at).is_none_or(|word| word & command::MASTER != 0);
        if !set(c) {
            return;
        }
        if let Some(word) = c.read16(at) {
            c.write16(at, word & !command::MASTER);
            found.cleared = found.cleared.saturating_add(1);
        }
        if set(c) && found.deaf.is_none() {
            found.deaf = Some((f.segment, f.number));
        }
    });
    found
}

/// The same walk with nothing written: how many functions there are,
/// or the first that may start transfers.
///
/// # Errors
/// The segment and number of a function whose bit is set, or whose
/// command register cannot be read.
pub fn all_quiet<C: Config>(
    config: &mut C,
    spaces: &ConfigSpaces,
    iommus: &Iommus,
) -> Result<u32, (u16, u16)> {
    let mut functions = 0u32;
    let mut loud = None;
    each(config, spaces, |c, f| {
        if is_unit(iommus, &f) {
            return;
        }
        functions = functions.saturating_add(1);
        let word =
            f.at.checked_add(offset::COMMAND)
                .and_then(|at| c.read16(at));
        if word.is_none_or(|word| word & command::MASTER != 0) && loud.is_none() {
            loud = Some((f.segment, f.number));
        }
    });
    match loud {
        Some(which) => Err(which),
        None => Ok(functions),
    }
}

/// Registers of a function in memory: one base address register, or
/// a pair that makes one 64-bit address.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Bar {
    /// Which register, 0 to 5; for a pair, the first.
    pub index: u8,
    /// Where the registers lie.
    pub base: u64,
    /// The size as a power of two.
    pub bits: u8,
}

/// The most base address registers a function has.
pub const MOST_BARS: usize = 6;

/// The smallest range that becomes an object: a page.
pub const LEAST_BITS: u8 = 12;

/// What became of a function's base address registers.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Bars {
    /// The ranges in memory, lowest register first.
    pub found: [Bar; MOST_BARS],
    /// How many of `found` are ranges.
    pub count: usize,
    /// How many registers were left out: ranges smaller than a page,
    /// ranges with no address given, addresses that do not fit their
    /// size or run past the end of all addresses, kinds the
    /// specification reserves. I/O ports are not counted: nothing has
    /// a port.
    pub left_out: u8,
}

impl Bars {
    /// The ranges.
    #[must_use]
    pub fn ranges(&self) -> &[Bar] {
        self.found.get(..self.count).unwrap_or(&[])
    }
}

/// Where the registers of a function lie in memory, and how large
/// each range is. The size is read as the specification has it:
/// all ones are written to the register and what comes back has zeros
/// where the address is the device's to decode. For that moment the
/// function must not answer at any address, so its decoding is
/// switched off and set back as it was; every register is set back as
/// it was. Bus mastering is off already ([`quiet`]) and stays off.
///
/// The expansion ROM's register is not read. Virtual functions have
/// none of their own and are not looked for.
pub fn bars<C: Config>(config: &mut C, f: &Function) -> Bars {
    let mut out = Bars::default();
    let registers: u8 = match f.layout {
        0 => 6,
        1 => 2,
        _ => return out,
    };
    let Some(command_at) = f.at.checked_add(offset::COMMAND) else {
        return out;
    };
    let Some(was) = config.read16(command_at) else {
        return out;
    };
    config.write16(
        command_at,
        was & !(command::PORTS | command::MEMORY | command::MASTER),
    );
    let place = |index: u8| {
        f.at.checked_add(offset::BARS)
            .and_then(|at| at.checked_add(u64::from(index).checked_mul(4)?))
    };
    // The register as it was, and what it says after all ones.
    let sized = |c: &mut C, index: u8| -> Option<(u32, u32)> {
        let at = place(index)?;
        let was = c.read32(at)?;
        c.write32(at, u32::MAX);
        let mask = c.read32(at);
        c.write32(at, was);
        Some((was, mask?))
    };
    let mut index = 0u8;
    while index < registers {
        let this = index;
        index = index.saturating_add(1);
        let Some((low, low_mask)) = sized(config, this) else {
            continue;
        };
        // A register nothing is behind reads zero whatever is written.
        if low_mask == 0 {
            continue;
        }
        // I/O ports.
        if low & 1 != 0 {
            continue;
        }
        let (base, mask) = match low >> 1 & 3 {
            0 => (
                u64::from(low & !0xf),
                u64::from(low_mask & !0xf) | 0xffff_ffff_0000_0000,
            ),
            2 if index < registers => {
                let second = index;
                index = index.saturating_add(1);
                let Some((high, high_mask)) = sized(config, second) else {
                    out.left_out = out.left_out.saturating_add(1);
                    continue;
                };
                (
                    u64::from(high) << 32 | u64::from(low & !0xf),
                    u64::from(high_mask) << 32 | u64::from(low_mask & !0xf),
                )
            }
            _ => {
                out.left_out = out.left_out.saturating_add(1);
                continue;
            }
        };
        // The address bits a device decodes are the upper ones, with
        // no gap: the size is one power of two.
        let size = (!mask).wrapping_add(1);
        let whole = size.is_power_of_two() && mask == !(size.wrapping_sub(1));
        let bits = u8::try_from(size.trailing_zeros()).unwrap_or(u8::MAX);
        let fits = base != 0
            && base & size.wrapping_sub(1) == 0
            && base.checked_add(size).is_some()
            && (LEAST_BITS..64).contains(&bits);
        let slot = out.found.get_mut(out.count);
        match (whole && fits, slot) {
            (true, Some(slot)) => {
                *slot = Bar {
                    index: this,
                    base,
                    bits,
                };
                out.count = out.count.saturating_add(1);
            }
            _ => out.left_out = out.left_out.saturating_add(1),
        }
    }
    config.write16(command_at, was);
    out
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use crate::acpi::tests_support::{iommus_with_unit, one_space};
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    const BASE: u64 = 0xe000_0000;

    /// One function: its header's bytes, the size mask of each base
    /// address register, and whether it obeys a write that clears its
    /// bus mastering.
    #[derive(Clone)]
    struct Card {
        bytes: [u8; 64],
        masks: [u32; 6],
        obeys: bool,
    }

    impl Card {
        fn new(layout: u8, command: u16) -> Card {
            let mut bytes = [0u8; 64];
            bytes[0..2].copy_from_slice(&0x1234u16.to_le_bytes());
            bytes[4..6].copy_from_slice(&command.to_le_bytes());
            bytes[0x0e] = layout;
            Card {
                bytes,
                masks: [0; 6],
                obeys: true,
            }
        }
        /// A register: what it reads, and the bits the device decodes.
        fn bar(mut self, index: usize, value: u32, mask: u32) -> Card {
            self.bytes[0x10 + index * 4..0x14 + index * 4].copy_from_slice(&value.to_le_bytes());
            self.masks[index] = mask;
            self
        }
    }

    /// Configuration space of one segment from bus 0, and every write
    /// that was made to it.
    #[derive(Default)]
    struct Space {
        cards: BTreeMap<u16, Card>,
        writes: RefCell<Vec<(u16, u64, u32)>>,
        /// The command register of each function at each write of one
        /// of its base address registers.
        decoding: Vec<(u16, u16)>,
    }

    impl Space {
        fn place(&self, at: u64) -> Option<(u16, usize)> {
            let offset = at.checked_sub(BASE)?;
            Some((u16::try_from(offset >> 12).ok()?, (offset & 0xfff) as usize))
        }
        fn command(&self, number: u16) -> u16 {
            let c = &self.cards[&number];
            u16::from_le_bytes([c.bytes[4], c.bytes[5]])
        }
    }

    impl Config for Space {
        fn read16(&self, at: u64) -> Option<u16> {
            let (number, o) = self.place(at)?;
            Some(match self.cards.get(&number) {
                Some(c) if o + 2 <= 64 => u16::from_le_bytes([c.bytes[o], c.bytes[o + 1]]),
                Some(_) => 0,
                None => 0xffff,
            })
        }
        fn read32(&self, at: u64) -> Option<u32> {
            let (number, o) = self.place(at)?;
            Some(match self.cards.get(&number) {
                Some(c) if o + 4 <= 64 => {
                    u32::from_le_bytes([c.bytes[o], c.bytes[o + 1], c.bytes[o + 2], c.bytes[o + 3]])
                }
                Some(_) => 0,
                None => u32::MAX,
            })
        }
        fn write16(&mut self, at: u64, value: u16) {
            let Some((number, o)) = self.place(at) else {
                return;
            };
            self.writes
                .borrow_mut()
                .push((number, o as u64, u32::from(value)));
            let Some(c) = self.cards.get_mut(&number) else {
                return;
            };
            assert_eq!(o, 4, "only the command register is written as two bytes");
            let value = if c.obeys {
                value
            } else {
                value | command::MASTER
            };
            c.bytes[4..6].copy_from_slice(&value.to_le_bytes());
        }
        fn write32(&mut self, at: u64, value: u32) {
            let Some((number, o)) = self.place(at) else {
                return;
            };
            self.writes.borrow_mut().push((number, o as u64, value));
            let command = self.cards.get(&number).map(|_| self.command(number));
            let Some(c) = self.cards.get_mut(&number) else {
                return;
            };
            assert!((0x10..0x28).contains(&o) && o % 4 == 0, "{o:#x}");
            self.decoding.push((number, command.unwrap()));
            let index = (o - 0x10) / 4;
            // The bits the device does not decode keep what they
            // were: the kind in the low ones, zeros above.
            let was =
                u32::from_le_bytes([c.bytes[o], c.bytes[o + 1], c.bytes[o + 2], c.bytes[o + 3]]);
            let kept = if c.masks[index] == 0 {
                0
            } else {
                was & !c.masks[index] & 0xf
            };
            let now = (value & c.masks[index]) | kept;
            c.bytes[o..o + 4].copy_from_slice(&now.to_le_bytes());
        }
    }

    fn number(bus: u8, device: u8, function: u8) -> u16 {
        (u16::from(bus) << 8) | (u16::from(device) << 3) | u16::from(function)
    }

    fn found(space: &mut Space) -> Vec<Function> {
        let mut seen = Vec::new();
        each(space, &one_space(BASE, 0, 3), |_, f| seen.push(f));
        seen
    }

    #[test]
    fn the_functions_that_are_there_are_found_and_no_others() {
        let mut space = Space::default();
        // A device with one function; one with three, the second
        // missing; a bridge; a device with no first function, whose
        // others are therefore not looked at; one on the last bus.
        space.cards.insert(number(0, 0, 0), Card::new(0, 0));
        space.cards.insert(number(0, 0, 1), Card::new(0, 0));
        space.cards.insert(number(0, 2, 0), Card::new(0x80, 0));
        space.cards.insert(number(0, 2, 2), Card::new(0x80, 0));
        space.cards.insert(number(0, 3, 0), Card::new(1, 0));
        space.cards.insert(number(1, 4, 1), Card::new(0, 0));
        space.cards.insert(number(3, 31, 0), Card::new(0x7f, 0));
        // Beyond the buses the table lists.
        space.cards.insert(number(4, 0, 0), Card::new(0, 0));
        let seen = found(&mut space);
        let numbers: Vec<u16> = seen.iter().map(|f| f.number).collect();
        assert_eq!(
            numbers,
            [
                number(0, 0, 0),
                number(0, 2, 0),
                number(0, 2, 2),
                number(0, 3, 0),
                number(3, 31, 0)
            ]
        );
        let layouts: Vec<u8> = seen.iter().map(|f| f.layout).collect();
        assert_eq!(layouts, [0, 0, 0, 1, 0x7f]);
        assert_eq!(seen[3].at, BASE + (u64::from(number(0, 3, 0)) << 12));
        assert!(seen.iter().all(|f| f.segment == 0));
        assert!(space.writes.borrow().is_empty());
    }

    #[test]
    fn every_function_loses_its_right_to_write_to_memory_but_the_iommu() {
        let unit = number(0, 0, 2);
        let mut space = Space::default();
        space.cards.insert(number(0, 0, 0), Card::new(0x80, 0x0007));
        space.cards.insert(number(0, 0, 1), Card::new(0x80, 0x0003));
        space.cards.insert(unit, Card::new(0x80, 0x0004));
        space.cards.insert(number(0, 1, 0), Card::new(1, 0x0146));
        let spaces = one_space(BASE, 0, 0);
        let iommus = iommus_with_unit(0, unit);
        assert_eq!(
            all_quiet(&mut space, &spaces, &iommus),
            Err((0, number(0, 0, 0)))
        );
        assert!(space.writes.borrow().is_empty());
        let quieted = quiet(&mut space, &spaces, &iommus);
        assert_eq!(
            quieted,
            Quieted {
                functions: 3,
                cleared: 2,
                deaf: None
            }
        );
        // Nothing but that bit changed, the bridge's included; the
        // function that had it clear was not written; the IOMMU's own
        // was not touched.
        assert_eq!(space.command(number(0, 0, 0)), 0x0003);
        assert_eq!(space.command(number(0, 0, 1)), 0x0003);
        assert_eq!(space.command(number(0, 1, 0)), 0x0142);
        assert_eq!(space.command(unit), 0x0004);
        assert_eq!(
            *space.writes.borrow(),
            [(number(0, 0, 0), 4, 0x0003), (number(0, 1, 0), 4, 0x0142)]
        );
        assert_eq!(all_quiet(&mut space, &spaces, &iommus), Ok(3));
    }

    #[test]
    fn a_function_that_keeps_the_bit_is_named() {
        let mut space = Space::default();
        space.cards.insert(number(0, 0, 0), Card::new(0, 0x0004));
        let mut deaf = Card::new(0, 0x0006);
        deaf.obeys = false;
        space.cards.insert(number(0, 5, 0), deaf);
        space.cards.insert(number(0, 6, 0), Card::new(0, 0x0004));
        let spaces = one_space(BASE, 0, 0);
        let iommus = iommus_with_unit(0, number(0, 31, 7));
        let quieted = quiet(&mut space, &spaces, &iommus);
        assert_eq!(
            quieted,
            Quieted {
                functions: 3,
                cleared: 3,
                deaf: Some((0, number(0, 5, 0)))
            }
        );
        assert_eq!(
            all_quiet(&mut space, &spaces, &iommus),
            Err((0, number(0, 5, 0)))
        );
    }

    fn function(space: &mut Space, which: u16) -> Function {
        found(space)
            .into_iter()
            .find(|f| f.number == which)
            .unwrap()
    }

    #[test]
    fn the_ranges_of_a_function_are_read_with_its_decoding_off_and_everything_set_back() {
        let which = number(0, 1, 0);
        let mut space = Space::default();
        let card = Card::new(0, 0x0003)
            // 16 KiB at 0xfebc_0000, 32-bit.
            .bar(0, 0xfebc_0000, 0xffff_c000)
            // I/O ports.
            .bar(1, 0x0000_c001, 0xffff_ffe0)
            // 1 MiB at 0x8_0000_0000, 64-bit, prefetchable.
            .bar(2, 0x0000_000c, 0xfff0_0000)
            .bar(3, 0x0000_0008, 0xffff_ffff)
            // Nothing behind register 4; 4 KiB at 0xfe00_1000.
            .bar(5, 0xfe00_1000, 0xffff_f000);
        space.cards.insert(which, card.clone());
        let f = function(&mut space, which);
        let got = bars(&mut space, &f);
        assert_eq!(
            got.ranges(),
            [
                Bar {
                    index: 0,
                    base: 0xfebc_0000,
                    bits: 14
                },
                Bar {
                    index: 2,
                    base: 0x8_0000_0000,
                    bits: 20
                },
                Bar {
                    index: 5,
                    base: 0xfe00_1000,
                    bits: 12
                }
            ]
        );
        assert_eq!(got.left_out, 0);
        // Every register and the command are as they were.
        assert_eq!(space.cards[&which].bytes, card.bytes);
        // While any register was written the function answered
        // nowhere and could start nothing.
        assert!(!space.decoding.is_empty());
        for (number, command) in &space.decoding {
            assert_eq!((*number, *command), (which, 0));
        }
        // The expansion ROM's register (0x30) was not written.
        assert!(space.writes.borrow().iter().all(|(_, o, _)| *o != 0x30));
    }

    #[test]
    fn a_bridge_has_two_registers_and_other_layouts_none() {
        let mut space = Space::default();
        let bridge = Card::new(1, 0)
            .bar(0, 0xfd00_0000, 0xffff_0000)
            // Bytes that are bus numbers in a bridge, not a register.
            .bar(2, 0x0001_0100, 0xffff_ffff);
        space.cards.insert(number(0, 1, 0), bridge);
        space.cards.insert(
            number(0, 2, 0),
            Card::new(2, 0).bar(0, 0xfd10_0000, 0xffff_f000),
        );
        let f = function(&mut space, number(0, 1, 0));
        let got = bars(&mut space, &f);
        assert_eq!(
            got.ranges(),
            [Bar {
                index: 0,
                base: 0xfd00_0000,
                bits: 16
            }]
        );
        let writes = space.writes.borrow().len();
        let f = function(&mut space, number(0, 2, 0));
        assert_eq!(bars(&mut space, &f), Bars::default());
        assert_eq!(space.writes.borrow().len(), writes);
    }

    #[test]
    fn a_register_that_says_nonsense_is_left_out_and_not_believed() {
        let which = number(0, 1, 0);
        /// A register: its number, what it reads, what it decodes.
        type Register = (usize, u32, u32);
        let cases: [(&str, [Register; 2]); 7] = [
            (
                "smaller than a page",
                [(0, 0xfe00_0100, 0xffff_ff00), (1, 0, 0)],
            ),
            (
                "no address given",
                [(0, 0x0000_0000, 0xffff_f000), (1, 0, 0)],
            ),
            (
                "a kind that is reserved",
                [(0, 0xfe00_0002, 0xffff_f000), (1, 0, 0)],
            ),
            (
                "another reserved kind",
                [(0, 0xfe00_0006, 0xffff_f000), (1, 0, 0)],
            ),
            (
                "a size with a gap",
                [(0, 0xfe00_0000, 0xff0f_f000), (1, 0, 0)],
            ),
            (
                "past the end of all addresses",
                [(0, 0xffff_f004, 0xffff_e000), (1, 0xffff_ffff, 0xffff_ffff)],
            ),
            (
                "an address that does not fit its size",
                [(0, 0xfe00_1000, 0xffff_e000), (1, 0, 0)],
            ),
        ];
        for (what, registers) in cases {
            let mut space = Space::default();
            let mut card = Card::new(0, 0x0002);
            for (index, value, mask) in registers {
                card = card.bar(index, value, mask);
            }
            // The mock keeps what a register read; a real one would
            // not hold address bits it does not decode, which is the
            // point of one case here.
            space.cards.insert(which, card.clone());
            let f = function(&mut space, which);
            let got = bars(&mut space, &f);
            assert_eq!((got.count, got.left_out), (0, 1), "{what}");
            assert_eq!(space.command(which), 0x0002, "{what}");
        }
        // The second half of a 64-bit pair that is not there: the last
        // register cannot begin one.
        let mut space = Space::default();
        space
            .cards
            .insert(which, Card::new(0, 0).bar(5, 0xfe00_0004, 0xffff_f000));
        let f = function(&mut space, which);
        let got = bars(&mut space, &f);
        assert_eq!((got.count, got.left_out), (0, 1));
    }
}
