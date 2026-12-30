//! What is written to a function's configuration space: this and no more
//! (docs/spec/columen-devices.md §12). Nothing else of the manager's
//! writes there, and `Space::write` is called nowhere else.
//!
//! Each write is read back, since a device may do with it what it likes,
//! and since what is read back has arrived.

use crate::pci::{Bad, Function, Reset};
use crate::Space;

/// Where the command is; the two bytes above it are the status, in which
/// a one clears something.
const COMMAND: u16 = 4;
/// Whether it answers at its ports, at its registers, and whether it may
/// reach memory by itself.
const PORTS: u32 = 1;
const REGISTERS: u32 = 1 << 1;
const MASTER: u32 = 1 << 2;
/// The first base address, and where the one of its ROM is.
const BASES: u16 = 0x10;
const ROM: u16 = 0x30;
/// The kind of header.
const HEADER: u16 = 0x0c;

/// The six base addresses, as they are written.
pub type Bases = [u32; 6];

/// One function.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct At {
    /// Its segment.
    pub segment: u16,
    /// Its bus, device and function.
    pub number: u16,
}

impl At {
    pub(crate) fn word(self, space: &impl Space, at: u16) -> u32 {
        let word = space.word(self.segment, self.number, at);
        word.unwrap_or(u32::MAX)
    }

    /// The bits of the command that this looks at.
    fn command(self, space: &impl Space) -> u32 {
        self.word(space, COMMAND) & (PORTS | REGISTERS | MASTER)
    }

    fn set(self, space: &mut impl Space, bits: u32) -> Result<(), Bad> {
        // Two bytes: the status is not touched.
        let short = u16::try_from(bits).map_err(|_| Bad::Command)?;
        let written = space.write_command(self.segment, self.number, short);
        let is = written.is_some() && self.command(space) == bits;
        is.then_some(()).ok_or(Bad::Command)
    }

    fn put(self, space: &mut impl Space, at: u16, word: u32) -> Option<()> {
        space.write(self.segment, self.number, at, word)
    }

    /// It reaches no memory by itself; what it answers is as it was. Not
    /// for a bridge, which would let nothing through from what is behind
    /// it.
    ///
    /// # Errors
    /// [`Bad::Command`] if it does not do it.
    pub fn no_master(self, space: &mut impl Space) -> Result<(), Bad> {
        let kind = self.word(space, HEADER) >> 16 & 0x7f;
        if self.word(space, 0) & 0xffff == 0xffff || kind == 1 {
            return Ok(());
        }
        match self.command(space) {
            is if is & MASTER == 0 => Ok(()),
            is => self.set(space, is & !MASTER),
        }
    }

    /// It answers nobody and reaches nothing.
    ///
    /// # Errors
    /// As [`At::no_master`].
    pub fn off(self, space: &mut impl Space) -> Result<(), Bad> {
        self.set(space, 0)
    }

    /// It answers at its registers, and reaches nothing.
    ///
    /// # Errors
    /// As [`At::no_master`].
    pub fn answers(self, space: &mut impl Space) -> Result<(), Bad> {
        self.set(space, REGISTERS)
    }

    /// Its base addresses.
    pub fn bases(self, space: &impl Space) -> Bases {
        let mut bases = Bases::default();
        for (base, at) in bases.iter_mut().zip((BASES..).step_by(4)) {
            *base = self.word(space, at);
        }
        bases
    }

    /// Whether it is what it was.
    pub fn is(self, space: &impl Space, says: &Function) -> bool {
        crate::pci::read(|at| self.word(space, at)).as_ref() == Ok(says)
    }

    /// Whether it is back: until then it says nothing, or that it is not
    /// ready.
    pub fn is_back(self, space: &impl Space) -> bool {
        !matches!(self.word(space, 0), u32::MAX | 0xffff_0001)
    }

    /// Begin its reset, which is over after 100 ms at the soonest.
    ///
    /// # Errors
    /// [`Bad::Command`] if it can't be written.
    pub fn reset(self, space: &mut impl Space, reset: Reset) -> Result<(), Bad> {
        // Nothing is read back: it says nothing now.
        self.put(space, reset.at, reset.word).ok_or(Bad::Command)
    }

    /// Its registers are where they were, and its ROM nowhere. It has to
    /// be off.
    ///
    /// # Errors
    /// [`Bad::Bases`] if they are not.
    pub fn place(self, space: &mut impl Space, bases: &Bases) -> Result<(), Bad> {
        if self.command(space) != 0 {
            return Err(Bad::Command);
        }
        for (base, at) in bases.iter().zip((BASES..).step_by(4)) {
            self.put(space, at, *base).ok_or(Bad::Bases)?;
        }
        self.put(space, ROM, 0).ok_or(Bad::Bases)?;
        let there = self.bases(space) == *bases && self.word(space, ROM) & 1 == 0;
        there.then_some(()).ok_or(Bad::Bases)
    }
}

/// What a function's base addresses have to be: the kernel says where its
/// ranges of registers are (`place`), and what was `read` says which kind
/// each address is, in bits that can't be written. A function may have
/// forgotten where it was, in a reset that nobody saw to the end.
///
/// Those for I/O ports are left as they are, since nothing ever answers
/// there. Nothing if one that is among memory is none of the kernel's, for
/// nobody could say where it belongs; or if one is of another kind than
/// its range.
#[must_use]
pub fn wanted(read: &Bases, place: impl Fn(u8) -> Option<u64>) -> Option<Bases> {
    let mut all = *read;
    let mut rest = (0u8..).zip(all.iter_mut());
    while let Some((n, low)) = rest.next() {
        let there = place(n);
        if *low & 1 != 0 {
            if there.is_some() {
                return None;
            }
            continue;
        }
        // One of eight bytes takes the next one too, which is no range.
        let high = match *low & 6 {
            0 => None,
            4 => {
                let (n, high) = rest.next()?;
                if place(n).is_some() {
                    return None;
                }
                Some(high)
            }
            _ => return None,
        };
        let Some(base) = there else {
            if *low & !0xf != 0 || high.is_some_and(|high| *high != 0) {
                return None;
            }
            continue;
        };
        let above = u32::try_from(base >> 32).ok()?;
        let below = u32::try_from(base & u64::from(u32::MAX)).ok()?;
        *low = below | *low & 0xf;
        match high {
            Some(high) => *high = above,
            None if above != 0 => return None,
            None => {}
        }
    }
    Some(all)
}
