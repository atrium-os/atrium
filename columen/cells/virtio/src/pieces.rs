//! The registers that a driver has from the device manager.

use crate::pci::{Places, Registers};
use columen_abi::Access;
use columen_devices::client::{Devices, No};
use columen_rt::arch::own::counter;
use columen_rt::cap::Kernel;
use columen_rt::memory::Untypeds;
use columen_rt::slots::Slots;
use columen_rt::start::{Mapped, OwnSpace};
use columen_rt::Gate;

/// How many pieces of registers it looks at, and has mapped at most.
const PIECES: u64 = 32;
const MAPPED: usize = 8;

/// A piece of the device's registers.
#[derive(Clone, Copy, Debug)]
struct Piece {
    range: u8,
    from: u64,
    at: Mapped,
}

/// The device's registers, as far as there are any for a driver.
#[derive(Debug)]
pub struct Pieces([Option<Piece>; MAPPED]);

impl Pieces {
    /// Those that are needed at these places, mapped.
    pub fn of<G: Gate, const N: usize, const S: usize>(
        k: &Kernel<'_, G>,
        (space, memory, slots): (&mut OwnSpace<'_>, &Untypeds<N>, &mut Slots<S>),
        devices: Devices,
        places: &Places,
    ) -> Option<Pieces> {
        let mut pieces = [None; MAPPED];
        let mut to = pieces.iter_mut();
        for n in 0..PIECES {
            let into = slots.take()?.1;
            let piece = match devices.registers(k, n, into, counter()) {
                Ok(piece) => piece,
                Err(No::Refused) => return Some(Pieces(pieces)),
                Err(No::Call(_)) => return None,
            };
            let range = u8::try_from(piece.range).ok()?;
            if !places.needs(range) {
                continue;
            }
            let at = space.map(memory, slots, piece.frame, piece.bits, Access::Write);
            *to.next()? = Some(Piece {
                range,
                from: piece.from,
                at: at.ok()?,
            });
        }
        // There may be more, which it does without.
        Some(Pieces(pieces))
    }

    /// Do this in the piece that has this place.
    fn at<T>(
        &self,
        (range, at): (u8, u32),
        mut does: impl FnMut(&Mapped, usize) -> Option<T>,
    ) -> Option<T> {
        self.0.iter().flatten().find_map(|piece| {
            let inside = u64::from(at).checked_sub(piece.from)?;
            let inside = usize::try_from(inside).ok()?;
            (piece.range == range).then(|| does(&piece.at, inside))?
        })
    }
}

impl Registers for Pieces {
    fn read8(&self, range: u8, at: u32) -> Option<u8> {
        self.at((range, at), Mapped::read8)
    }
    fn read16(&self, range: u8, at: u32) -> Option<u16> {
        self.at((range, at), Mapped::read16)
    }
    fn read32(&self, range: u8, at: u32) -> Option<u32> {
        self.at((range, at), Mapped::read32)
    }
    fn write8(&self, range: u8, at: u32, value: u8) -> Option<()> {
        self.at((range, at), |piece, at| piece.write8(at, value))
    }
    fn write16(&self, range: u8, at: u32, value: u16) -> Option<()> {
        self.at((range, at), |piece, at| piece.write16(at, value))
    }
    fn write32(&self, range: u8, at: u32, value: u32) -> Option<()> {
        self.at((range, at), |piece, at| piece.write32(at, value))
    }
}
