//! The I/O interrupt controllers (I/O APICs), of which the kernel
//! uses no pin and masks every one.
//!
//! It does so on the boot core before it switches an IOMMU on
//! (review finding C-H5-25). The firmware leaves pins unmasked, and
//! an interrupt a pin asked for while the unit was off was judged by
//! nobody; under a hypervisor a route made then can go on being
//! used after the unit is on (quirk Q-37). With every pin masked
//! first, the first interrupt a pin can ask for is one the unit
//! judges, and its table refuses it.
//!
//! A controller has two registers: one chooses a word, the other is
//! that word. Word 1 says how many pins it has; each pin has two
//! words from word 16 on.

/// Where in a controller's page a word is chosen.
pub const CHOOSE: u64 = 0;
/// Where the chosen word is read and written.
pub const WORD: u64 = 0x10;
/// The highest word there is.
pub const LAST_INDEX: u32 = 0xff;
/// The most pins one controller can have: two words each from
/// [`FIRST`] up to [`LAST_INDEX`].
pub const MOST_PINS: u32 = 120;

/// The word that says, in bits 16 to 23, the number of the last pin.
const VERSION: u32 = 1;
/// The first word of the first pin.
const FIRST: u32 = 0x10;
/// A pin's first word: masked, and nothing else set.
pub const MASKED: u32 = 1 << 16;
/// What a pin's first word says of itself and is not written: an
/// interrupt on its way, and one a processor has not finished.
const SAYS: u32 = 1 << 12 | 1 << 14;

/// Why a controller's pins are not known to be masked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// No way to this controller's registers: a fault of the
    /// kernel's.
    NotReached(u64),
    /// It says it has more pins than a controller can.
    Pins(u64, u32),
    /// This pin read back with these two words after it was masked.
    Open(u64, u32, u32, u32),
}

/// The two registers of the controllers, a word at a time.
pub trait Pins {
    /// Word `index` of the controller whose registers are at
    /// `controller`; `None` where there is no way to it.
    fn word(&mut self, controller: u64, index: u32) -> Option<u32>;
    /// Write one; `false`, and nothing written, where there is no
    /// way to it.
    fn set_word(&mut self, controller: u64, index: u32, value: u32) -> bool;
}

fn words(pin: u32) -> Option<(u32, u32)> {
    let low = pin.checked_mul(2)?.checked_add(FIRST)?;
    Some((low, low.checked_add(1)?)).filter(|(_, high)| *high <= LAST_INDEX)
}

fn count(pins: &mut impl Pins, controller: u64) -> Result<u32, Refused> {
    let version = pins
        .word(controller, VERSION)
        .ok_or(Refused::NotReached(controller))?;
    let count = (version >> 16 & 0xff).saturating_add(1);
    if count > MOST_PINS {
        return Err(Refused::Pins(controller, count));
    }
    Ok(count)
}

/// Mask every pin of the controller at `controller` and read each
/// back: the masked word first, so that a pin is closed from its
/// first write on, then the word that says where it would go.
///
/// # Errors
/// [`Refused`]; pins before the one named are masked.
pub fn mask_all(pins: &mut impl Pins, controller: u64) -> Result<u32, Refused> {
    let count = count(pins, controller)?;
    for pin in 0..count {
        let (low, high) = words(pin).ok_or(Refused::Pins(controller, count))?;
        if !(pins.set_word(controller, low, MASKED) && pins.set_word(controller, high, 0)) {
            return Err(Refused::NotReached(controller));
        }
        let read = pins.word(controller, low).zip(pins.word(controller, high));
        let (is, to) = read.ok_or(Refused::NotReached(controller))?;
        if is & !SAYS != MASKED || to != 0 {
            return Err(Refused::Open(controller, pin, is, to));
        }
    }
    Ok(count)
}

/// Unmask one pin: to the processor numbered 0, with `vector`, on
/// an edge. The kernel proper never does this, it uses no pin; a
/// test image does, after the IOMMUs are on, to see the interrupt
/// refused.
///
/// # Errors
/// [`Refused`], and the pin stays masked.
pub fn open(pins: &mut impl Pins, controller: u64, pin: u32, vector: u8) -> Result<(), Refused> {
    let count = count(pins, controller)?;
    let (low, high) = words(pin)
        .filter(|_| pin < count)
        .ok_or(Refused::Pins(controller, pin))?;
    if pins.set_word(controller, high, 0) && pins.set_word(controller, low, u32::from(vector)) {
        Ok(())
    } else {
        Err(Refused::NotReached(controller))
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const AT: u64 = 0xfec0_0000;

    /// A controller as its data sheet has it, with what the
    /// firmware left in it.
    struct Chip {
        words: [u32; 256],
        /// Bits of a pin's first word that stay set whatever is
        /// written: a pin that cannot be masked.
        stuck: Option<(u32, u32)>,
        writes: Vec<(u32, u32)>,
    }

    impl Chip {
        fn with_pins(count: u32) -> Chip {
            let mut words = [0u32; 256];
            words[1] = (count - 1) << 16 | 0x20;
            for pin in 0..count.min(MOST_PINS) {
                // Unmasked, to a processor, level-triggered.
                words[(0x10 + 2 * pin) as usize] = 0x8000 | (0x30 + pin);
                words[(0x11 + 2 * pin) as usize] = 1 << 24;
            }
            Chip {
                words,
                stuck: None,
                writes: Vec::new(),
            }
        }
    }

    impl Pins for Chip {
        fn word(&mut self, controller: u64, index: u32) -> Option<u32> {
            (controller == AT).then(|| self.words[index as usize])
        }
        fn set_word(&mut self, controller: u64, index: u32, value: u32) -> bool {
            if controller != AT {
                return false;
            }
            self.writes.push((index, value));
            let mut value = value;
            if let Some((at, bits)) = self.stuck {
                if at == index {
                    value |= bits;
                }
            }
            self.words[index as usize] = value;
            true
        }
    }

    /// Every pin the controller says it has is masked, the masked
    /// word of each written before its other word, and nothing but
    /// pins is written.
    #[test]
    fn every_pin_of_a_controller_is_masked_and_read_back() {
        let mut chip = Chip::with_pins(24);
        assert_eq!(mask_all(&mut chip, AT), Ok(24));
        for pin in 0..24u32 {
            assert_eq!(chip.words[(0x10 + 2 * pin) as usize], MASKED);
            assert_eq!(chip.words[(0x11 + 2 * pin) as usize], 0);
        }
        let wanted: Vec<(u32, u32)> = (0..24u32)
            .flat_map(|pin| [(0x10 + 2 * pin, MASKED), (0x11 + 2 * pin, 0)])
            .collect();
        assert_eq!(chip.writes, wanted);
        // The largest a controller can be, and one pin.
        let mut chip = Chip::with_pins(120);
        assert_eq!(mask_all(&mut chip, AT), Ok(120));
        assert_eq!(chip.words[0xfe], MASKED);
        let mut chip = Chip::with_pins(1);
        assert_eq!(mask_all(&mut chip, AT), Ok(1));
        assert_eq!(chip.writes.len(), 2);
    }

    /// What a pin says of itself is not held against it; a pin that
    /// stays open, or keeps a place to go, is.
    #[test]
    fn a_pin_that_does_not_read_back_masked_is_refused() {
        let mut chip = Chip::with_pins(24);
        chip.stuck = Some((0x10 + 2 * 5, 1 << 12 | 1 << 14));
        assert_eq!(mask_all(&mut chip, AT), Ok(24));
        let mut chip = Chip::with_pins(24);
        chip.stuck = Some((0x10 + 2 * 5, 0x31));
        assert_eq!(
            mask_all(&mut chip, AT),
            Err(Refused::Open(AT, 5, MASKED | 0x31, 0))
        );
        let mut chip = Chip::with_pins(24);
        chip.stuck = Some((0x11 + 2 * 23, 1 << 24));
        assert_eq!(
            mask_all(&mut chip, AT),
            Err(Refused::Open(AT, 23, MASKED, 1 << 24))
        );
        // A masked word that reads back unmasked.
        struct Deaf(Chip);
        impl Pins for Deaf {
            fn word(&mut self, controller: u64, index: u32) -> Option<u32> {
                self.0.word(controller, index)
            }
            fn set_word(&mut self, _: u64, _: u32, _: u32) -> bool {
                true
            }
        }
        let mut deaf = Deaf(Chip::with_pins(2));
        assert_eq!(
            mask_all(&mut deaf, AT),
            Err(Refused::Open(AT, 0, 0x8030, 1 << 24))
        );
    }

    /// More pins than there are words for, and a controller there
    /// is no way to: nothing is written.
    #[test]
    fn a_controller_that_cannot_be_is_refused_before_a_write() {
        let mut chip = Chip::with_pins(121);
        assert_eq!(mask_all(&mut chip, AT), Err(Refused::Pins(AT, 121)));
        let mut chip = Chip::with_pins(256);
        assert_eq!(mask_all(&mut chip, AT), Err(Refused::Pins(AT, 256)));
        assert!(chip.writes.is_empty());
        let mut chip = Chip::with_pins(24);
        assert_eq!(
            mask_all(&mut chip, AT + 0x1000),
            Err(Refused::NotReached(AT + 0x1000))
        );
        assert!(chip.writes.is_empty());
    }

    /// The test image's unmasking: where the pin goes first, then
    /// the word that opens it; no pin the controller does not have.
    #[test]
    fn a_pin_is_opened_last_word_first() {
        let mut chip = Chip::with_pins(24);
        mask_all(&mut chip, AT).unwrap();
        chip.writes.clear();
        assert_eq!(open(&mut chip, AT, 16, 0x56), Ok(()));
        assert_eq!(chip.writes, [(0x31, 0), (0x30, 0x56)]);
        assert_eq!(open(&mut chip, AT, 24, 0x56), Err(Refused::Pins(AT, 24)));
        assert_eq!(
            open(&mut chip, AT, u32::MAX, 0x56),
            Err(Refused::Pins(AT, u32::MAX))
        );
        assert_eq!(chip.writes.len(), 2);
    }
}
