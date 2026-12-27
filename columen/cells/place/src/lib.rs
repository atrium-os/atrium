//! A program into a cell that is being built (design:
//! `docs/spec/columen-memory-manager.md` §5).
//!
//! This reads no file format. An image is what is left when one has
//! been read: for each segment an address, its bytes, and what may be
//! done there. A wrong one harms the cell it is for: the kernel
//! refuses an address that is no page's and a second mapping over a
//! first, and nothing here is written that may be run.
#![no_std]

pub mod making;

use columen_abi::{Access, Error as Status, PAGE_SIZE};
use columen_rt::cap::{Cap, Frame, Kernel, Ticket};
use columen_rt::memory::{frame_bits, Space, Untypeds, BUSY_TRIES};
use columen_rt::slots::Slots;
use columen_rt::window::{Fill, WINDOW_BITS};
use columen_rt::{again, ipc, Error, Gate};

/// One part of a program.
#[derive(Clone, Copy, Debug)]
pub struct Segment<'a> {
    /// The address it is linked for, a page's.
    pub at: u64,
    /// How many bytes it has in memory: those beyond `bytes` are
    /// nought.
    pub size: u64,
    /// What it begins with.
    pub bytes: &'a [u8],
    /// What may be done there.
    pub access: Access,
}

/// A program.
#[derive(Clone, Copy, Debug)]
pub struct Image<'a> {
    /// The address of its first instruction.
    pub entry: u64,
    /// Its parts.
    pub segments: &'a [Segment<'a>],
}

/// The cell it goes into, as far as this is concerned with it.
pub struct Into<'a, const N: usize, const S: usize> {
    /// What the frames and the tables are made from.
    pub memory: &'a Untypeds<N>,
    /// Where their capabilities go.
    pub slots: &'a mut Slots<S>,
    /// The cell's address space.
    pub space: &'a mut Space,
}

/// Put every segment of `image` into frames of its own and map them.
/// What is not to be written is sealed first, so that it is what was
/// put there for as long as it exists; for what is to be run, `vouch`
/// makes the ticket for each frame, sealed by then.
///
/// # Errors
/// `BadArgument` for a segment with more bytes than its size, or one
/// that runs past the last address; those of [`Fill::frame`],
/// [`Space::map`] and `vouch`. What was placed until
/// then stays, in the cell's memory.
pub fn place<G: Gate, W: Fill, const N: usize, const S: usize>(
    k: &Kernel<'_, G>,
    image: &Image<'_>,
    into: &mut Into<'_, N, S>,
    window: &mut W,
    mut vouch: impl FnMut(&mut Slots<S>, Cap<Frame>) -> Result<Ticket, Error>,
) -> Result<(), Error> {
    for segment in image.segments {
        let bad = Error::Kernel(Status::BadArgument);
        let size = segment
            .size
            .checked_next_multiple_of(PAGE_SIZE)
            .ok_or(bad)?;
        let end = segment.at.checked_add(size).ok_or(bad)?;
        if u64::try_from(segment.bytes.len()).map_err(|_| bad)? > segment.size {
            return Err(bad);
        }
        let mut at = segment.at;
        let mut bytes = segment.bytes;
        while at < end {
            let piece = Piece::next(at, end, segment.access).ok_or(bad)?;
            let length = piece.length();
            let here = usize::try_from(length).map_err(|_| bad)?.min(bytes.len());
            let (now, later) = bytes.split_at_checked(here).ok_or(bad)?;
            piece.put(k, now, into, window, &mut vouch)?;
            bytes = later;
            at = at.checked_add(length).ok_or(bad)?;
        }
    }
    Ok(())
}

/// What goes into one frame: a part of a segment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Piece {
    /// Where it is mapped, a multiple of its size.
    pub at: u64,
    /// The frame's size, as a power of two of bytes.
    pub bits: u8,
    /// What may be done there.
    pub access: Access,
}

impl Piece {
    /// The first of a segment that has yet to be put at `at` up to
    /// `end`, both pages'. Nothing if there is nothing left.
    #[must_use]
    pub fn next(at: u64, end: u64, access: Access) -> Option<Piece> {
        let left = end.checked_sub(at).filter(|left| *left != 0)?;
        let bits = frame_bits(at, left, WINDOW_BITS);
        Some(Piece { at, bits, access })
    }

    /// How many bytes it has.
    #[must_use]
    pub fn length(&self) -> u64 {
        1u64.checked_shl(u32::from(self.bits)).unwrap_or(0)
    }

    /// Put it into a frame of its own, with `bytes` at its start and
    /// noughts behind, and map that.
    ///
    /// # Errors
    /// As [`place()`].
    pub fn put<G: Gate, W: Fill, const N: usize, const S: usize>(
        &self,
        k: &Kernel<'_, G>,
        bytes: &[u8],
        into: &mut Into<'_, N, S>,
        window: &mut W,
        mut vouch: impl FnMut(&mut Slots<S>, Cap<Frame>) -> Result<Ticket, Error>,
    ) -> Result<(), Error> {
        let Piece { at, bits, access } = *self;
        let frame = window.frame(into.memory, into.slots, bits, bytes)?;
        if access != Access::Write {
            again(BUSY_TRIES, || frame.seal(k), || ipc::yield_now(k))?;
        }
        let ticket = match access {
            Access::Exec => Some(vouch(into.slots, frame)?),
            Access::Read | Access::Write => None,
        };
        into.space
            .map(k, into.memory, into.slots, frame, at, access, ticket)
    }
}
