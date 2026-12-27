//! A program into a cell that is being built (design:
//! `docs/spec/columen-memory-manager.md` §5).
//!
//! This reads no file format. An image is what is left when one has
//! been read: for each segment an address, its bytes, and what may be
//! done there. A wrong one harms the cell it is for: the kernel
//! refuses an address that is no page's and a second mapping over a
//! first, and nothing here is written that may be run.
#![no_std]

use columen_abi::{Access, Error as Status, PAGE_SIZE};
use columen_rt::cap::{Cap, Frame, Kernel, Ticket};
use columen_rt::memory::{Space, Untypeds, BUSY_TRIES};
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
/// that runs past the last address; those of [`Untypeds::make`],
/// [`Fill::fill`], [`Space::map`] and `vouch`. What was placed until
/// then stays, in the cell's memory.
pub fn place<G: Gate, W: Fill<G>, const N: usize, const S: usize>(
    k: &Kernel<'_, G>,
    image: &Image<'_>,
    into: &mut Into<'_, N, S>,
    window: &mut W,
    mut vouch: impl FnMut(Cap<Frame>) -> Result<Ticket, Error>,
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
            let bits = frame_bits(at, end.saturating_sub(at));
            let length = 1u64.checked_shl(u32::from(bits)).ok_or(bad)?;
            let here = usize::try_from(length).map_err(|_| bad)?.min(bytes.len());
            let (now, later) = bytes.split_at_checked(here).ok_or(bad)?;
            let frame: Cap<Frame> = into.memory.make(k, into.slots, bits)?;
            window.fill(k, frame, bits, now)?;
            if segment.access != Access::Write {
                again(BUSY_TRIES, || frame.seal(k), || ipc::yield_now(k))?;
            }
            let ticket = match segment.access {
                Access::Exec => Some(vouch(frame)?),
                Access::Read | Access::Write => None,
            };
            into.space.map(
                k,
                into.memory,
                into.slots,
                frame,
                at,
                segment.access,
                ticket,
            )?;
            bytes = later;
            at = at.checked_add(length).ok_or(bad)?;
        }
    }
    Ok(())
}

/// The largest frame for what begins at `at` and has `left` bytes to
/// go, as a power of two: a frame is mapped at a multiple of its
/// size, and few large ones take fewer slots and tickets.
fn frame_bits(at: u64, left: u64) -> u8 {
    let page = PAGE_SIZE.trailing_zeros();
    let fits = left.checked_ilog2().unwrap_or(page);
    let bits = at
        .trailing_zeros()
        .min(fits)
        .min(u32::from(WINDOW_BITS))
        .max(page);
    u8::try_from(bits).unwrap_or(WINDOW_BITS)
}
