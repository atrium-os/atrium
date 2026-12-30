//! What a driver lets its device reach (docs/spec/columen-devices.md
//! §14): buffers of its own memory, each at one place for the driver and
//! at one for the device, and what it shares with a client.

use columen_abi::{Access, Error as Status, Rights, SlotAddr, PAGE_SIZE};
use columen_rt::cap::{CNode, Cap, DmaDomain, Frame, Kernel};
use columen_rt::ipc::yield_now;
use columen_rt::memory::{Space, Untypeds, BUSY_TRIES};
use columen_rt::slots::Slots;
use columen_rt::start::{Mapped, OwnSpace, Shared};
use columen_rt::{again, Error, Gate};

/// The places for the device: below 4 GiB, since some can say no more, and
/// below what no IOMMU translates.
const FIRST: u64 = 1 << 20;
const END: u64 = 0xc000_0000;
/// The slots for buffers and tables, as a power of two.
const SLOT_BITS: u8 = 7;
const WORDS: usize = 2;

/// Memory that the driver and its device share.
#[derive(Clone, Copy, Debug)]
pub struct Buffer<T = Mapped> {
    /// Where the driver reaches it. What is in it the device may change at
    /// any time: it is read once, and what was read is looked at.
    pub mapped: T,
    /// Where it begins for the device.
    pub at: u64,
    /// How many bytes, as a power of two.
    pub bits: u8,
    /// The capability that it is mapped for the device with.
    theirs: Cap<Frame>,
}

/// The domain that a driver's device reaches memory through, and what is
/// in it: only memory that this makes, and what [`Reach::shared`] is told of.
pub struct Reach {
    domain: Space<Cap<DmaDomain>>,
    /// A mapping belongs to a capability, so each frame needs two, and one
    /// can only be copied within a CNode that the driver may write.
    cnode: Cap<CNode>,
    inside: Slots<WORDS>,
    /// Nothing is there for the device from here on.
    next: u64,
}

impl Reach {
    /// Of this domain, with nothing in it.
    ///
    /// # Errors
    /// As [`Untypeds::make`].
    pub fn over<G: Gate, const N: usize, const S: usize>(
        k: &Kernel<'_, G>,
        (memory, slots): (&Untypeds<N>, &mut Slots<S>),
        domain: Cap<DmaDomain>,
    ) -> Result<Reach, Error> {
        Reach::inside(memory.make(k, slots, SLOT_BITS)?, domain)
    }

    /// With this CNode, which has nothing in it.
    fn inside(cnode: Cap<CNode>, domain: Cap<DmaDomain>) -> Result<Reach, Error> {
        let inside = Slots::of_cnode(cnode.slot().index(), SLOT_BITS);
        Ok(Reach {
            domain: Space::new(domain),
            cnode,
            inside: inside.ok_or(Error::NoSlot)?,
            next: FIRST,
        })
    }

    /// A new buffer of `2^bits` bytes, less than 2 MiB, all nought. The
    /// device may read it, or write it too.
    ///
    /// # Errors
    /// `NoMemory` if there is no place left for the device: none is used
    /// twice. As [`OwnSpace::map`], and `BadArgument` for a device that is
    /// to run it.
    pub fn buffer<G: Gate, const N: usize, const S: usize>(
        &mut self,
        k: &Kernel<'_, G>,
        (space, memory, slots): (&mut OwnSpace<'_>, &Untypeds<N>, &mut Slots<S>),
        bits: u8,
        device: Access,
    ) -> Result<Buffer, Error> {
        self.made(k, memory, (bits, device), |frame| {
            space.map(memory, slots, frame, bits, Access::Write)
        })
    }

    /// Let the device read and write what the driver shares with a client.
    /// Where it begins for the device, which has it until the driver ends:
    /// it can write there at any time.
    ///
    /// That memory outlives the driver and the client (docs/spec/
    /// columen-shared-memory.md §2), so nothing that either does takes it
    /// from under the device.
    ///
    /// # Errors
    /// As [`Reach::buffer`].
    pub fn shared<G: Gate, const N: usize>(
        &mut self,
        k: &Kernel<'_, G>,
        memory: &Untypeds<N>,
        with: Shared,
    ) -> Result<u64, Error> {
        let place = self.place(with.bits)?;
        let (at, _) = place;
        self.show(k, memory, with.frame, (place, Access::Write))?;
        Ok(at)
    }

    /// The same, with what it takes for the driver to reach it. That comes
    /// first and the device last, so that what fails half way is nothing
    /// that the device reaches. It takes its place and its slots with it.
    fn made<G: Gate, const N: usize, T>(
        &mut self,
        k: &Kernel<'_, G>,
        memory: &Untypeds<N>,
        (bits, device): (u8, Access),
        for_driver: impl FnOnce(Cap<Frame>) -> Result<T, Error>,
    ) -> Result<Buffer<T>, Error> {
        if device == Access::Exec {
            return Err(Error::Kernel(Status::BadArgument));
        }
        let place = self.place(bits)?;
        let (at, _) = place;
        let ours: Cap<Frame> = memory.make(k, &mut self.inside, bits)?;
        let mapped = for_driver(ours)?;
        let theirs = self.show(k, memory, ours, (place, device))?;
        Ok(Buffer {
            mapped,
            at,
            bits,
            theirs,
        })
    }

    /// The next place for `2^bits` bytes, and its end.
    fn place(&self, bits: u8) -> Result<(u64, u64), Error> {
        let bad = Error::Kernel(Status::BadArgument);
        let size = 1u64.checked_shl(bits.into()).ok_or(bad)?;
        if size < PAGE_SIZE {
            return Err(bad);
        }
        let place = |next: u64| {
            let at = next.checked_next_multiple_of(size)?;
            let end = at.checked_add(size).filter(|end| *end <= END)?;
            Some((at, end))
        };
        place(self.next).ok_or(Error::Kernel(Status::NoMemory))
    }

    /// This frame is there for the device, through a capability of its own.
    fn show<G: Gate, const N: usize>(
        &mut self,
        k: &Kernel<'_, G>,
        memory: &Untypeds<N>,
        frame: Cap<Frame>,
        ((at, end), device): ((u64, u64), Access),
    ) -> Result<Cap<Frame>, Error> {
        let rights = match device {
            Access::Read => Rights::READ,
            _ => Rights::READ.union(Rights::WRITE),
        };
        let (index, copy) = self.inside.take().ok_or(Error::NoSlot)?;
        self.cnode.copy(k, frame.slot(), index, rights)?;
        let theirs: Cap<Frame> = Cap::at(copy);
        self.next = end;
        self.domain
            .map(k, memory, &mut self.inside, theirs, at, device, None)?;
        Ok(theirs)
    }

    /// The device reaches this one no more, once this is answered. The
    /// driver still does.
    ///
    /// # Errors
    /// The kernel's: `NotMapped` the second time.
    pub fn hide<G: Gate, T>(&self, k: &Kernel<'_, G>, buffer: &Buffer<T>) -> Result<(), Error> {
        let unmap = || buffer.theirs.unmap(k);
        again(BUSY_TRIES, unmap, || yield_now(k))
    }

    /// The domain.
    #[must_use]
    pub fn domain(&self) -> SlotAddr {
        self.domain.cap().slot()
    }
}

#[cfg(test)]
#[path = "reach_tests.rs"]
mod tests;
