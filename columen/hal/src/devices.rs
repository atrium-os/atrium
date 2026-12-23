//! The registers the kernel drives itself, and how it reaches them
//! (hardware layer design §5e, H5-15): each IOMMU's registers, and
//! PCI configuration space where the firmware's table says it is.
//!
//! One list, [`Driven`], says what they are. The boot maps exactly
//! its ranges into the device region (`paging::DEVICES`), and
//! [`Reach`] lets an access through only if it lies in one of them,
//! is as wide as it says and lies on a multiple of its width. Nothing
//! else in the kernel has a way to a device's registers.
//!
//! The I/O interrupt controllers the firmware names are in the list
//! too: the kernel masks every pin of each before it switches an
//! IOMMU on (review finding C-H5-25), and reaches the two registers
//! of each, and no more of its page.

use crate::acpi::{self, ConfigSpaces, IoApic, Iommus, MAX_IOMMUS, MAX_IO_APICS, MAX_SEGMENTS};
use crate::ioapic;
use crate::paging::PAGE;
use crate::pci::Config;

/// One access to registers at a physical address. Made by the code
/// that touches hardware, through the device region; called by
/// [`Reach`] alone, with addresses of [`Driven`] only.
pub trait Raw {
    /// Two bytes.
    fn read16(&self, at: u64) -> u16;
    /// Four bytes.
    fn read32(&self, at: u64) -> u32;
    /// Eight bytes.
    fn read64(&self, at: u64) -> u64;
    /// Two bytes.
    fn write16(&mut self, at: u64, value: u16);
    /// Four bytes.
    fn write32(&mut self, at: u64, value: u32);
    /// Eight bytes.
    fn write64(&mut self, at: u64, value: u64);
}

/// The registers of an AMD IOMMU: 512 KiB.
pub const UNIT_BYTES: u64 = 1 << 19;

/// What the kernel drives, from the firmware's tables.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Driven {
    units: [u64; MAX_IOMMUS],
    /// Where the 4 KiB of configuration space of each unit's own
    /// function are; all ones if no range of configuration space
    /// holds it.
    own: [u64; MAX_IOMMUS],
    unit_count: usize,
    spaces: [(u64, u64); MAX_SEGMENTS],
    space_count: usize,
    /// Where each I/O interrupt controller's registers are.
    pins: [u64; MAX_IO_APICS],
    pin_count: usize,
}

impl Driven {
    /// The list for what the IVRS and the MCFG say; either may be
    /// missing.
    #[must_use]
    pub fn of(spaces: Option<&ConfigSpaces>, iommus: Option<&Iommus>) -> Driven {
        let mut d = Driven {
            units: [0; MAX_IOMMUS],
            own: [u64::MAX; MAX_IOMMUS],
            unit_count: 0,
            spaces: [(0, 0); MAX_SEGMENTS],
            space_count: 0,
            pins: [0; MAX_IO_APICS],
            pin_count: 0,
        };
        let ranges = spaces.map_or(&[][..], ConfigSpaces::ranges);
        for (space, place) in ranges.iter().zip(d.spaces.iter_mut()) {
            let first = u64::from(space.first_bus) << 20;
            let buses = u64::from(space.last_bus.saturating_sub(space.first_bus)).saturating_add(1);
            *place = (space.base.saturating_add(first), buses << 20);
            d.space_count = d.space_count.saturating_add(1);
        }
        let units = iommus.map_or(&[][..], Iommus::units);
        for ((unit, base), own) in units.iter().zip(d.units.iter_mut()).zip(d.own.iter_mut()) {
            *base = unit.base;
            let [bus, low] = unit.function.to_be_bytes();
            *own = ranges
                .iter()
                .filter(|space| space.segment == unit.segment)
                .find_map(|space| space.function(bus, low >> 3, low & 7))
                .unwrap_or(u64::MAX);
            d.unit_count = d.unit_count.saturating_add(1);
        }
        d
    }

    /// The same list with the I/O interrupt controllers the
    /// firmware names.
    #[must_use]
    pub fn with_pins(mut self, controllers: &[IoApic]) -> Driven {
        self.pin_count = 0;
        for (found, place) in controllers.iter().zip(self.pins.iter_mut()) {
            *place = u64::from(found.address);
            self.pin_count = self.pin_count.saturating_add(1);
        }
        self
    }

    /// Where each I/O interrupt controller's registers are.
    #[must_use]
    pub fn pins(&self) -> &[u64] {
        self.pins.get(..self.pin_count).unwrap_or(&[])
    }

    /// Where each unit's registers begin.
    #[must_use]
    pub fn units(&self) -> &[u64] {
        self.units.get(..self.unit_count).unwrap_or(&[])
    }

    /// Each range of configuration space: where it begins and how
    /// long it is.
    #[must_use]
    pub fn spaces(&self) -> &[(u64, u64)] {
        self.spaces.get(..self.space_count).unwrap_or(&[])
    }

    /// Every range the boot maps: the units' registers, then
    /// configuration space, then the page of each I/O interrupt
    /// controller.
    pub fn ranges(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.units()
            .iter()
            .map(|base| (*base, UNIT_BYTES))
            .chain(self.spaces().iter().copied())
            .chain(self.pins().iter().map(|base| (*base, PAGE)))
    }

    /// How many ranges that is.
    #[must_use]
    pub fn count(&self) -> usize {
        self.unit_count
            .saturating_add(self.space_count)
            .saturating_add(self.pin_count)
    }

    /// Whether `bytes` bytes at `at` lie wholly in one range.
    #[must_use]
    pub fn holds(&self, at: u64, bytes: u64) -> bool {
        self.ranges().any(|range| within(range, at, bytes))
    }

    /// Whether an address is in the configuration space of an
    /// IOMMU's own function.
    #[must_use]
    pub fn own(&self, at: u64) -> bool {
        self.own
            .iter()
            .take(self.unit_count)
            .any(|page| *page != u64::MAX && within((*page, PAGE), at, 1))
    }
}

fn within((base, long): (u64, u64), at: u64, bytes: u64) -> bool {
    at >= base
        && at
            .checked_add(bytes)
            .zip(base.checked_add(long))
            .is_some_and(|(end, last)| end <= last)
}

/// The one way to a device's registers.
#[derive(Clone, Debug)]
pub struct Reach<R> {
    raw: R,
    driven: Driven,
    refused: u32,
}

impl<R: Raw> Reach<R> {
    /// `raw` reaches what the boot has mapped of `driven`: all of it.
    pub const fn new(raw: R, driven: Driven) -> Reach<R> {
        Reach {
            raw,
            driven,
            refused: 0,
        }
    }

    /// What is reached.
    pub const fn driven(&self) -> &Driven {
        &self.driven
    }

    /// How many writes were not made: to configuration space of an
    /// IOMMU's own function, or to no register of the list. Each is
    /// a fault of the kernel's; the boot says the number.
    pub const fn refused(&self) -> u32 {
        self.refused
    }

    fn register_at(&self, unit: u64, offset: u64) -> Option<u64> {
        let listed = self.driven.units().contains(&unit);
        let inside = offset.is_multiple_of(8) && offset.checked_add(8)? <= UNIT_BYTES;
        (listed && inside)
            .then(|| unit.checked_add(offset))
            .flatten()
    }

    /// A register of the unit whose registers begin at `unit`.
    /// `None` for a unit that is not in the list or an offset that
    /// is no register's.
    pub fn register(&self, unit: u64, offset: u64) -> Option<u64> {
        self.register_at(unit, offset).map(|at| self.raw.read64(at))
    }

    /// Write one. `false`, and nothing written, where
    /// [`Self::register`] gives `None`.
    pub fn set_register(&mut self, unit: u64, offset: u64, word: u64) -> bool {
        match self.register_at(unit, offset) {
            Some(at) => {
                self.raw.write64(at, word);
                true
            }
            None => {
                self.refused = self.refused.saturating_add(1);
                false
            }
        }
    }

    fn pin_at(&self, controller: u64, index: u32) -> Option<(u64, u64)> {
        let listed = self.driven.pins().contains(&controller);
        (listed && index <= ioapic::LAST_INDEX)
            .then(|| {
                Some((
                    controller.checked_add(ioapic::CHOOSE)?,
                    controller.checked_add(ioapic::WORD)?,
                ))
            })
            .flatten()
    }

    fn config_at(&self, at: u64, bytes: u64) -> Option<u64> {
        let inside = self
            .driven
            .spaces()
            .iter()
            .any(|space| within(*space, at, bytes));
        (inside && at.is_multiple_of(bytes)).then_some(at)
    }

    /// Whether a write to configuration space is made: inside it,
    /// and not to an IOMMU's own function. The kernel reads such a
    /// function as any other and writes nothing to it: the firmware
    /// set it up, and the unit is driven by its registers alone.
    fn written(&mut self, at: u64, bytes: u64) -> Option<u64> {
        let at = self.config_at(at, bytes).filter(|at| !self.driven.own(*at));
        if at.is_none() {
            self.refused = self.refused.saturating_add(1);
        }
        at
    }
}

/// The two registers of an I/O interrupt controller of the list:
/// the one that chooses a word and the one the word is read and
/// written at. One processor at a time: the boot core, before any
/// other is started.
impl<R: Raw> ioapic::Pins for Reach<R> {
    fn word(&mut self, controller: u64, index: u32) -> Option<u32> {
        let (choose, word) = self.pin_at(controller, index)?;
        self.raw.write32(choose, index);
        Some(self.raw.read32(word))
    }
    fn set_word(&mut self, controller: u64, index: u32, value: u32) -> bool {
        match self.pin_at(controller, index) {
            Some((choose, word)) => {
                self.raw.write32(choose, index);
                self.raw.write32(word, value);
                true
            }
            None => {
                self.refused = self.refused.saturating_add(1);
                false
            }
        }
    }
}

impl<R: Raw> Config for Reach<R> {
    fn read16(&self, at: u64) -> Option<u16> {
        self.config_at(at, 2).map(|at| self.raw.read16(at))
    }
    fn read32(&self, at: u64) -> Option<u32> {
        self.config_at(at, 4).map(|at| self.raw.read32(at))
    }
    fn write16(&mut self, at: u64, value: u16) {
        if let Some(at) = self.written(at, 2) {
            self.raw.write16(at, value);
        }
    }
    fn write32(&mut self, at: u64, value: u32) {
        if let Some(at) = self.written(at, 4) {
            self.raw.write32(at, value);
        }
    }
}

/// Configuration space byte by byte, for the reader of the
/// firmware's tables that asks whether every function is behind an
/// IOMMU: each byte from the two it lies in.
impl<R: Raw> acpi::Bytes for Reach<R> {
    fn read(&self, at: u64, into: &mut [u8]) -> Result<(), acpi::Error> {
        for (i, byte) in (0u64..).zip(into.iter_mut()) {
            let here = at.checked_add(i).ok_or(acpi::Error::NotMemory(at))?;
            let [low, high] = Config::read16(self, here & !1)
                .ok_or(acpi::Error::NotMemory(here))?
                .to_le_bytes();
            *byte = if here & 1 == 0 { low } else { high };
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use crate::acpi::tests::{iommus_with_unit_at, one_space};
    use crate::acpi::Bytes;
    use std::cell::RefCell;
    use std::collections::BTreeMap;
    use std::vec::Vec;

    /// Bytes by address, and every access made.
    #[derive(Default)]
    struct Fake {
        bytes: RefCell<BTreeMap<u64, u8>>,
        made: RefCell<Vec<(char, u64, u64)>>,
    }

    impl Fake {
        fn get(&self, at: u64, n: u64) -> u64 {
            self.made.borrow_mut().push(('r', at, n));
            (0..n).fold(0, |v, i| {
                v | u64::from(*self.bytes.borrow().get(&(at + i)).unwrap_or(&0xff)) << (8 * i)
            })
        }
        fn put(&self, at: u64, n: u64, value: u64) {
            self.made.borrow_mut().push(('w', at, n));
            for i in 0..n {
                self.bytes
                    .borrow_mut()
                    .insert(at + i, (value >> (8 * i)) as u8);
            }
        }
    }

    impl Raw for &Fake {
        fn read16(&self, at: u64) -> u16 {
            self.get(at, 2) as u16
        }
        fn read32(&self, at: u64) -> u32 {
            self.get(at, 4) as u32
        }
        fn read64(&self, at: u64) -> u64 {
            self.get(at, 8)
        }
        fn write16(&mut self, at: u64, value: u16) {
            self.put(at, 2, value.into());
        }
        fn write32(&mut self, at: u64, value: u32) {
            self.put(at, 4, value.into());
        }
        fn write64(&mut self, at: u64, value: u64) {
            self.put(at, 8, value);
        }
    }

    const ECAM: u64 = 0xe000_0000;
    const UNIT: u64 = 0xfeb8_0000;
    /// Function 00:00.2, where these machines have the unit's own.
    const OWN: u64 = ECAM + 0x2000;

    fn driven() -> Driven {
        let spaces = one_space(ECAM, 0, 3);
        let iommus = iommus_with_unit_at(UNIT, 0, 2);
        Driven::of(Some(&spaces), Some(&iommus))
    }

    /// The list is the units' registers and configuration space as
    /// the tables say, and nothing more.
    #[test]
    fn what_is_driven_is_what_the_firmwares_tables_name() {
        let d = driven();
        assert_eq!(
            d.ranges().collect::<Vec<_>>(),
            [(UNIT, UNIT_BYTES), (ECAM, 4 << 20)]
        );
        assert_eq!(d.count(), 2);
        assert!(d.holds(UNIT, UNIT_BYTES) && d.holds(ECAM + (4 << 20) - 4, 4));
        assert!(!d.holds(UNIT - 8, 16) && !d.holds(UNIT + UNIT_BYTES - 4, 8));
        assert!(!d.holds(ECAM + (4 << 20) - 2, 4) && !d.holds(u64::MAX - 1, 4));
        assert!(!d.holds(0xfee0_0000, 8));
        assert!(d.own(OWN) && d.own(OWN + 0xfff));
        assert!(!d.own(OWN - 1) && !d.own(OWN + 0x1000));
        // Buses from the first the table names; a unit whose
        // function is in no range has no page of its own.
        let later = one_space(ECAM, 1, 2);
        let iommus = iommus_with_unit_at(UNIT, 0, 2);
        let d = Driven::of(Some(&later), Some(&iommus));
        assert_eq!(d.spaces(), [(ECAM + (1 << 20), 2 << 20)]);
        assert!(!d.own(OWN) && !d.own(u64::MAX));
        let none = Driven::of(None, None);
        assert_eq!((none.count(), none.ranges().count()), (0, 0));
        assert!(!none.holds(0, 1));
    }

    /// A controller's two registers are reached for a controller of
    /// the list and a word it can have, through the register that
    /// chooses; nothing else of its page is touched, and no other
    /// page.
    #[test]
    fn an_interrupt_controller_is_reached_by_its_two_registers_alone() {
        use crate::ioapic::Pins;
        const PINS: u64 = 0xfec0_0000;
        let controllers = [
            IoApic {
                id: 0,
                address: 0xfec0_0000,
                first: 0,
            },
            IoApic {
                id: 1,
                address: 0xfec0_1000,
                first: 24,
            },
        ];
        let d = driven().with_pins(&controllers);
        assert_eq!(d.pins(), [PINS, PINS + 0x1000]);
        assert_eq!(d.count(), 4);
        assert_eq!(
            d.ranges().skip(2).collect::<Vec<_>>(),
            [(PINS, PAGE), (PINS + 0x1000, PAGE)]
        );
        assert_eq!(driven().pins(), []);
        let fake = Fake::default();
        let mut reach = Reach::new(&fake, d);
        assert!(reach.set_word(PINS + 0x1000, 0x10, 0x1_0000));
        // The fake keeps one word there, whichever is chosen.
        assert_eq!(reach.word(PINS + 0x1000, 0xff), Some(0x1_0000));
        assert_eq!(
            *fake.made.borrow(),
            [
                ('w', PINS + 0x1000, 4),
                ('w', PINS + 0x1010, 4),
                ('w', PINS + 0x1000, 4),
                ('r', PINS + 0x1010, 4)
            ]
        );
        fake.made.borrow_mut().clear();
        assert!(!reach.set_word(PINS + 0x2000, 0x10, 0));
        assert!(!reach.set_word(PINS + 0x10, 0x10, 0));
        assert!(!reach.set_word(PINS, 0x100, 0));
        assert!(!reach.set_word(UNIT, 0x10, 0));
        assert_eq!(reach.word(PINS, 0x100), None);
        assert_eq!(reach.word(ECAM, 1), None);
        assert_eq!(reach.refused(), 4);
        assert!(fake.made.borrow().is_empty());
        // A list without controllers reaches none.
        let mut reach = Reach::new(&fake, driven());
        assert!(!reach.set_word(PINS, 0x10, 0));
        assert_eq!(reach.word(PINS, 1), None);
    }

    /// Only a register of a listed unit, whole and on its place.
    #[test]
    fn a_units_registers_are_reached_word_by_word_and_nothing_beside_them() {
        let fake = Fake::default();
        let mut r = Reach::new(&fake, driven());
        assert!(r.set_register(UNIT, 0x18, 0x1001));
        assert_eq!(r.register(UNIT, 0x18), Some(0x1001));
        assert!(r.set_register(UNIT, UNIT_BYTES - 8, 7));
        assert_eq!(
            *fake.made.borrow(),
            [
                ('w', UNIT + 0x18, 8),
                ('r', UNIT + 0x18, 8),
                ('w', UNIT + UNIT_BYTES - 8, 8)
            ]
        );
        fake.made.borrow_mut().clear();
        for (unit, offset) in [
            (UNIT, UNIT_BYTES),
            (UNIT, UNIT_BYTES - 4),
            (UNIT, 0x1c),
            (UNIT, u64::MAX - 7),
            (UNIT + 8, 0),
            (ECAM, 0),
            (0, UNIT),
        ] {
            assert_eq!(r.register(unit, offset), None, "{unit:#x} {offset:#x}");
            assert!(!r.set_register(unit, offset, 1));
        }
        assert!(fake.made.borrow().is_empty());
        assert_eq!(r.refused(), 7);
    }

    /// Configuration space is read where it is; a write goes to any
    /// function but an IOMMU's own, which is counted and not made.
    #[test]
    fn configuration_space_is_read_everywhere_and_an_iommus_function_is_never_written() {
        let fake = Fake::default();
        fake.put(OWN, 4, 0x1419_1022);
        fake.put(ECAM + 0x8000, 4, 0x1234_8086);
        fake.put(ECAM + 0x8004, 2, 0x0007);
        fake.made.borrow_mut().clear();
        let mut r = Reach::new(&fake, driven());
        assert_eq!(Config::read16(&r, OWN), Some(0x1022));
        assert_eq!(Config::read32(&r, OWN), Some(0x1419_1022));
        assert_eq!(Config::read32(&r, ECAM + 0x8000), Some(0x1234_8086));
        r.write16(ECAM + 0x8004, 0x0003);
        assert_eq!(Config::read16(&r, ECAM + 0x8004), Some(3));
        assert_eq!(r.refused(), 0);
        // Not its own function, at any offset or width.
        let before = fake.made.borrow().len();
        for at in [OWN, OWN + 4, OWN + 0x44, OWN + 0xffc] {
            r.write16(at, 0);
            r.write32(at, 0);
        }
        assert_eq!(fake.made.borrow().len(), before);
        assert_eq!(r.refused(), 8);
        assert_eq!(Config::read32(&r, OWN), Some(0x1419_1022));
        // The functions beside it are written.
        r.write16(OWN - 0x1000 + 4, 1);
        r.write16(OWN + 0x1000 + 4, 1);
        assert_eq!(r.refused(), 8);
        // Nothing outside configuration space, across its end or
        // off its place: not the unit's registers by this way.
        let before = fake.made.borrow().len();
        for at in [ECAM - 4, ECAM + (4 << 20), UNIT, 0, u64::MAX - 1] {
            assert_eq!(Config::read16(&r, at), None, "{at:#x}");
            assert_eq!(Config::read32(&r, at), None);
            r.write32(at, 0);
        }
        assert_eq!(Config::read32(&r, ECAM + (4 << 20) - 2), None);
        assert_eq!(Config::read16(&r, ECAM + 1), None);
        assert_eq!(Config::read32(&r, ECAM + 2), None);
        assert_eq!(fake.made.borrow().len(), before);
        assert_eq!(r.refused(), 13);

        // Byte by byte for the tables' reader, each byte from the
        // two it lies in.
        let mut class = [0u8; 2];
        fake.put(ECAM + 0x800a, 2, 0x0806);
        r.read(ECAM + 0x800a, &mut class).unwrap();
        assert_eq!(class, [0x06, 0x08]);
        let mut one = [0u8; 1];
        r.read(ECAM + 0x800b, &mut one).unwrap();
        assert_eq!(one, [0x08]);
        let mut three = [0u8; 3];
        r.read(ECAM + 0x8001, &mut three).unwrap();
        assert_eq!(three, [0x80, 0x34, 0x12]);
        assert_eq!(
            r.read(ECAM + (4 << 20) - 1, &mut class),
            Err(acpi::Error::NotMemory(ECAM + (4 << 20)))
        );
        assert!(r.read(UNIT, &mut class).is_err());
    }
}
