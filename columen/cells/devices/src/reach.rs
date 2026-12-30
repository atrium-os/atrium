//! What a driver lets its device reach (docs/spec/columen-devices.md
//! §14): buffers of its own memory, each at one place for the driver and
//! at one for the device.

use columen_abi::{Access, Error as Status, Rights, SlotAddr, PAGE_SIZE};
use columen_rt::cap::{CNode, Cap, DmaDomain, Frame, Kernel};
use columen_rt::ipc::yield_now;
use columen_rt::memory::{Space, Untypeds, BUSY_TRIES};
use columen_rt::slots::Slots;
use columen_rt::start::{Mapped, OwnSpace};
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
/// in it. Only memory that this makes ever is.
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
        self.shared(k, memory, (bits, device), |frame| {
            space.map(memory, slots, frame, bits, Access::Write)
        })
    }

    /// The same, with what it takes for the driver to reach it. That comes
    /// first and the device last, so that what fails half way is nothing
    /// that the device reaches. It takes its place and its slots with it.
    fn shared<G: Gate, const N: usize, T>(
        &mut self,
        k: &Kernel<'_, G>,
        memory: &Untypeds<N>,
        (bits, device): (u8, Access),
        for_driver: impl FnOnce(Cap<Frame>) -> Result<T, Error>,
    ) -> Result<Buffer<T>, Error> {
        let bad = Error::Kernel(Status::BadArgument);
        let rights = match device {
            Access::Read => Rights::READ,
            Access::Write => Rights::READ.union(Rights::WRITE),
            Access::Exec => return Err(bad),
        };
        let size = 1u64.checked_shl(bits.into()).ok_or(bad)?;
        if size < PAGE_SIZE {
            return Err(bad);
        }
        let place = |next: u64| {
            let at = next.checked_next_multiple_of(size)?;
            let end = at.checked_add(size).filter(|end| *end <= END)?;
            Some((at, end))
        };
        let full = Error::Kernel(Status::NoMemory);
        let (at, end) = place(self.next).ok_or(full)?;
        let ours: Cap<Frame> = memory.make(k, &mut self.inside, bits)?;
        let mapped = for_driver(ours)?;
        let (index, copy) = self.inside.take().ok_or(Error::NoSlot)?;
        self.cnode.copy(k, ours.slot(), index, rights)?;
        let theirs: Cap<Frame> = Cap::at(copy);
        self.next = end;
        self.domain
            .map(k, memory, &mut self.inside, theirs, at, device, None)?;
        Ok(Buffer {
            mapped,
            at,
            bits,
            theirs,
        })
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
