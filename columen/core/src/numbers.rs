//! The numbers of address spaces: what a processor tags its
//! translations with (arm64's ASID), so that loading another space's tables need not
//! forget anything.
//!
//! A space gets one when it is made and gives it back when its memory
//! goes ([`Kernel::release`]): not before every core has answered the
//! record that names it, so a number that is given out again finds no
//! translation of who had it before (review finding C29, kernel spec
//! §5.5). When none is free a space is made all the same, with number
//! 0, which all such spaces share (review finding A64-13): a core
//! forgets that number each time it loads one of them, and whoever
//! makes many spaces makes those slower and keeps nobody from a space.

use crate::handle::Header;
use crate::kernel::Kernel;
use crate::layout::space;
use crate::mem::{Fault, Mem};
use columen_abi::ObjectType;

/// The highest number a space is given. Every processor of arm64 has
/// eight bits of them at least.
#[cfg(test)]
const MOST_NUMBERS: u8 = u8::MAX;

/// A bit for each number that is given out. That of 0 is never set.
pub(crate) type Numbers = [u64; 4];

/// The word of a number's bit, and the bit.
fn place(numbers: &mut Numbers, number: u8) -> Option<(&mut u64, u64)> {
    let bit = 1u64.checked_shl(u32::from(number % 64))?;
    Some((numbers.get_mut(usize::from(number / 64))?, bit))
}

/// Set the bit of a number other than 0; `false` if it was set.
pub(crate) fn take(numbers: &mut Numbers, number: u8) -> bool {
    match place(numbers, number) {
        Some((word, bit)) if number != 0 && *word & bit == 0 => {
            *word |= bit;
            true
        }
        _ => false,
    }
}

/// The lowest number that is free, not 0: a look at four words, under
/// the lock.
fn lowest(numbers: &Numbers) -> Option<u8> {
    let mut before = 0u32;
    for (n, word) in numbers.iter().enumerate() {
        let word = if n == 0 { *word | 1 } else { *word };
        if word != u64::MAX {
            return u8::try_from(before.checked_add(word.trailing_ones())?).ok();
        }
        before = before.checked_add(u64::BITS)?;
    }
    None
}

impl Header {
    /// Address space: its number, 0 for the one that spaces share.
    ///
    /// # Errors
    /// `Corrupt` if it is no address space or has no such number;
    /// `NoMemory`.
    pub fn space_number<M: Mem>(self, m: &M) -> Result<u8, Fault> {
        let corrupt = Fault::Corrupt(self.at());
        if self.kind(m)? != ObjectType::AddressSpace {
            return Err(corrupt);
        }
        let word = m.load(self.body(m)?.word(space::NUMBER).ok_or(corrupt)?)?;
        u8::try_from(word).map_err(|_| corrupt)
    }
}

impl<M: Mem> Kernel<M> {
    /// Give a space that is being made the lowest number that is free,
    /// or leave it the shared one, which its zeroed memory says.
    pub(crate) fn give_number(&mut self, h: Header) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(h.at());
        let Some(number) = lowest(&self.numbers) else {
            return Ok(());
        };
        if !take(&mut self.numbers, number) {
            return Err(corrupt);
        }
        let at = h.body(&self.mem)?.word(space::NUMBER).ok_or(corrupt)?;
        self.mem.store(at, u64::from(number))
    }

    /// The object's memory goes: if it is a space, its number is free.
    pub(crate) fn free_number(&mut self, h: Header) -> Result<(), Fault> {
        if h.kind(&self.mem)? != ObjectType::AddressSpace {
            return Ok(());
        }
        let number = h.space_number(&self.mem)?;
        if number == 0 {
            return Ok(());
        }
        match place(&mut self.numbers, number) {
            Some((word, bit)) if *word & bit != 0 => {
                *word &= !bit;
                Ok(())
            }
            _ => Err(Fault::Corrupt(h.at())),
        }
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
    use crate::check::Keys;
    use crate::kernel::{Boot, Progress, SlotName, BOOT_UNTYPED_INDEX};
    use crate::mem::{ArrayMem, Phys};

    /// Where one maker of spaces has all the numbers but three, spaces
    /// past the last share 0 and none is refused; each that goes frees
    /// its own number, and one without a number frees none (review
    /// finding A64-13).
    #[test]
    fn spaces_past_the_last_number_share_one_and_none_is_refused() {
        let at = |offset: u64| Phys::new(0x10_0000 + offset).unwrap();
        let boot = Boot {
            root_header: at(0x22000),
            root_body: at(0x20000),
            root_slot_bits: 6,
            untyped_header: at(0x22040),
            untyped_base: at(0),
            untyped_bits: 17,
            controls: None,
            sched_control: None,
            devices: &[],
            cores: None,
            kernel_half: None,
            irq_control: None,
            io_ports: None,
            published: None,
            groups: None,
            owned: &[],
            more: &[],
        };
        let mem = ArrayMem::<21000>::new(at(0), 0);
        let (mut k, root) = Kernel::boot(mem, Keys::new(1, 2), boot).unwrap();
        for number in 1..=MOST_NUMBERS - 3 {
            assert!(take(&mut k.numbers, number));
        }
        let name = |index: u32| SlotName { cnode: root, index };
        let make = |k: &mut Kernel<_>, i: u32| {
            let made = k.retype(
                name(BOOT_UNTYPED_INDEX),
                ObjectType::AddressSpace,
                0,
                &[name(i)],
            );
            assert_eq!(made, Ok(Progress::Done));
            let slot = k.validate(name(i)).unwrap();
            let space = k.cap(slot).unwrap().unwrap().object;
            space.space_number(k.mem()).unwrap()
        };
        let gone = |k: &mut Kernel<_>, i: u32| {
            assert_eq!(k.delete(name(i), 100), Ok(Progress::Done));
        };
        for (i, number) in (10..).zip([253, 254, 255, 0, 0, 0]) {
            assert_eq!(make(&mut k, i), number, "space {i}");
        }
        gone(&mut k, 15);
        assert_eq!(make(&mut k, 15), 0);
        gone(&mut k, 12);
        gone(&mut k, 10);
        assert_eq!(make(&mut k, 10), 253);
        assert_eq!(make(&mut k, 12), 255);
        assert_eq!(k.numbers, [u64::MAX - 1, u64::MAX, u64::MAX, u64::MAX]);
    }
}
