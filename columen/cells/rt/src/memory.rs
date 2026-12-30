//! Objects out of untyped memory, and mappings with the page tables
//! they need.
//!
//! Neither keeps an account the kernel keeps better. Whether a block
//! has room, and whether a table is installed, is asked by making the
//! call; what is remembered here is only which capabilities there are
//! to ask with.

use crate::cap::{Cap, DmaDomain, Frame, Kernel, Kind, PageTable, Ticket, Untyped};
use crate::record::{Given, Record};
use crate::slots::Slots;
use crate::{again, ipc, retype_tries, Error, Gate};
use columen_abi::boot::{Info, Memory};
use columen_abi::{Access, ObjectType, SlotAddr};

/// The most blocks the kernel hands the root task
/// (`columen_kernel::MOST_BLOCKS`).
pub const MOST_BLOCKS: usize = 64;

/// The untyped memory a cell makes objects from, smallest block
/// first, so that the large blocks stay whole for what needs them. At most
/// `N`; most cells have one.
pub struct Untypeds<const N: usize = 1> {
    blocks: [(SlotAddr, u8); N],
    count: usize,
}

impl Untypeds {
    /// One block of `2^bits` bytes.
    #[must_use]
    pub const fn of(block: Cap<Untyped>, bits: u8) -> Untypeds {
        Untypeds {
            blocks: [(block.slot(), bits)],
            count: 1,
        }
    }
}

impl<const N: usize> Untypeds<N> {
    /// None yet.
    #[must_use]
    pub const fn none() -> Untypeds<N> {
        Untypeds {
            blocks: [(SlotAddr::root(0), 0); N],
            count: 0,
        }
    }

    /// One more, of `2^bits` bytes. `false`, and nothing changes, if
    /// there are `N` already.
    pub fn add(&mut self, block: Cap<Untyped>, bits: u8) -> bool {
        let Some(place) = self.blocks.get_mut(self.count) else {
            return false;
        };
        *place = (block.slot(), bits);
        self.count = self.count.saturating_add(1);
        // Smallest first, as they are looked through.
        if let Some(blocks) = self.blocks.get_mut(..self.count) {
            blocks.sort_unstable_by_key(|(_, bits)| *bits);
        }
        true
    }

    /// Every block the kernel handed the root task. Nothing if there
    /// is none, or more than `N`: none is left out
    /// unsaid.
    #[must_use]
    pub fn of_boot(info: &Info<'_>) -> Option<Untypeds<N>> {
        let blocks = info.entries::<Memory>();
        Untypeds::sorted(blocks.map(|b| Some((SlotAddr::root(b.slot), b.bits))))
    }

    /// Every block a cell's start record says is `what`. Nothing as
    /// for [`Untypeds::of_boot`].
    #[must_use]
    pub fn of_record(record: &Record<'_>, what: Given) -> Option<Untypeds<N>> {
        let blocks = record.all(what);
        Untypeds::sorted(blocks.map(|(slot, bits)| Some((slot, u8::try_from(bits).ok()?))))
    }

    fn sorted(blocks: impl Iterator<Item = Option<(SlotAddr, u8)>>) -> Option<Untypeds<N>> {
        let mut all = Untypeds::none();
        for block in blocks {
            *all.blocks.get_mut(all.count)? = block?;
            all.count = all.count.saturating_add(1);
        }
        all.blocks
            .get_mut(..all.count)?
            .sort_unstable_by_key(|(_, bits)| *bits);
        (all.count != 0).then_some(all)
    }

    /// Keep the smallest block of at least `2^bits` bytes and every
    /// smaller one, and take the others out, for somebody else.
    /// Nothing, and no change, if no block is as large.
    ///
    /// Two holders of a block share how far it is used, and neither
    /// could get it back alone: what is handed on is not made from
    /// here again because it is no longer here.
    pub fn split(&mut self, bits: u8) -> Option<Untypeds<N>> {
        let blocks = self.blocks.get(..self.count)?;
        // Smallest first.
        let kept = blocks
            .iter()
            .position(|(_, size)| *size >= bits)?
            .saturating_add(1);
        let mut rest = Untypeds::none();
        for (to, from) in rest.blocks.iter_mut().zip(blocks.get(kept..)?) {
            *to = *from;
            rest.count = rest.count.saturating_add(1);
        }
        self.count = kept;
        Some(rest)
    }

    /// The blocks, smallest first: where each is and its size as a
    /// power of two.
    pub fn blocks(&self) -> impl Iterator<Item = (Cap<Untyped>, u8)> + '_ {
        let blocks = self.blocks.iter().take(self.count);
        blocks.map(|(slot, bits)| (Cap::at(*slot), *bits))
    }

    /// Make one object of kind `K` in a free slot of `slots`. `bits`
    /// is the size of a frame or an untyped object, the number of a
    /// CNode's slots, each as a power of two, and nought for the
    /// rest.
    ///
    /// # Errors
    /// [`Error::NoSlot`], before any trap; `NoMemory` when no block
    /// has room; else the kernel's, [`Error::Spent`] for a block that
    /// goes on asking to be called again beyond what its size
    /// explains. The slot is free again.
    pub fn make<K: Kind, G: Gate, const S: usize>(
        &self,
        k: &Kernel<'_, G>,
        slots: &mut Slots<S>,
        bits: u8,
    ) -> Result<Cap<K>, Error> {
        let (index, slot) = slots.take().ok_or(Error::NoSlot)?;
        match self.make_at(k, slot, bits) {
            Ok(made) => Ok(made),
            Err(e) => {
                slots.give_back(index);
                Err(e)
            }
        }
    }

    /// As [`Untypeds::make`], into the empty slot `slot`.
    ///
    /// # Errors
    /// As [`Untypeds::make`].
    pub fn make_at<K: Kind, G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        slot: SlotAddr,
        bits: u8,
    ) -> Result<Cap<K>, Error> {
        let full = Error::Kernel(columen_abi::Error::NoMemory);
        for (block, size) in self.blocks.iter().take(self.count) {
            // An untyped object is made from a larger one: of a block
            // that is not, the kernel says the argument is wrong and
            // not that there is no room.
            if K::TYPE == ObjectType::Untyped && bits >= *size {
                continue;
            }
            let block: Cap<Untyped> = Cap::at(*block);
            let made = again(
                retype_tries(*size),
                || block.retype(k, K::TYPE, bits, &[slot]),
                || ipc::yield_now(k),
            );
            match made {
                Ok(()) => return Ok(Cap::at(slot)),
                Err(e) if e == full => {}
                Err(e) => return Err(e),
            }
        }
        Err(full)
    }
}

/// The largest frame for what begins at `at` and has `left` bytes to
/// go, as a power of two and at most `most`: a frame is mapped at a
/// multiple of its size, and few large ones take fewer slots. At
/// least a page.
///
/// Bytes cut this way from the front are cut the same way again when
/// fewer of them are left at the end, up to a cut that was there.
#[must_use]
pub fn frame_bits(at: u64, left: u64, most: u8) -> u8 {
    let page = columen_abi::PAGE_SIZE.trailing_zeros();
    let fits = left.checked_ilog2().unwrap_or(page);
    let bits = at.trailing_zeros().min(fits).min(u32::from(most));
    u8::try_from(bits.max(page)).unwrap_or(most)
}

/// How much of the address space one table of each level stands for,
/// as a power of two, the top table first. (`MapTable` takes the
/// first address of what a table stands for; the top table's is
/// nought.)
const STANDS_FOR: [(u8, u32); 4] = [(1, 64), (2, 39), (3, 30), (4, 21)];
const _: () = assert!(columen_abi::MAX_TABLE_LEVELS == 4 && columen_abi::MAX_FRAME_BITS == 21);

/// What frames are mapped in through tables: an address space, or a domain
/// of a device's.
pub trait Tables: Copy {
    /// Map a frame there.
    ///
    /// # Errors
    /// The kernel's.
    fn frame<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        frame: Cap<Frame>,
        address: u64,
        access: Access,
        run: Option<Ticket>,
    ) -> Result<(), Error>;

    /// Install a table there.
    ///
    /// # Errors
    /// The kernel's.
    fn table<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        table: Cap<PageTable>,
        address: u64,
        level: u8,
    ) -> Result<(), Error>;
}

impl Tables for Cap<crate::cap::Space> {
    fn frame<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        frame: Cap<Frame>,
        address: u64,
        access: Access,
        run: Option<Ticket>,
    ) -> Result<(), Error> {
        frame.map(k, self, address, access, run)
    }

    fn table<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        table: Cap<PageTable>,
        address: u64,
        level: u8,
    ) -> Result<(), Error> {
        self.map_table(k, table, address, level)
    }
}

impl Tables for Cap<DmaDomain> {
    fn frame<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        frame: Cap<Frame>,
        address: u64,
        access: Access,
        run: Option<Ticket>,
    ) -> Result<(), Error> {
        if run.is_some() {
            return Err(Error::Kernel(columen_abi::Error::BadArgument));
        }
        frame.map_for_device(k, self, address, access)
    }

    fn table<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        table: Cap<PageTable>,
        address: u64,
        level: u8,
    ) -> Result<(), Error> {
        self.map_table(k, table, address, level)
    }
}

/// An address space, or a device's domain, that is mapped into.
pub struct Space<T = Cap<crate::cap::Space>> {
    space: T,
    /// A table made and not needed: for the next that is.
    spare: Option<Cap<PageTable>>,
}

impl<T: Tables> Space<T> {
    /// The address space, with whatever is mapped in it.
    #[must_use]
    pub const fn new(space: T) -> Space<T> {
        Space { space, spare: None }
    }

    /// The capability to it.
    #[must_use]
    pub const fn cap(&self) -> T {
        self.space
    }

    /// Map `frame` at `address`, which is not for a frame of 2 MiB
    /// (that goes in a table of the level above). The tables that are
    /// missing on the way are made from `memory` and installed.
    ///
    /// # Errors
    /// The kernel's; as [`Untypeds::make`] for the tables. Tables
    /// installed before an error stay.
    #[allow(clippy::too_many_arguments)]
    pub fn map<G: Gate, const N: usize, const S: usize>(
        &mut self,
        k: &Kernel<'_, G>,
        memory: &Untypeds<N>,
        slots: &mut Slots<S>,
        frame: Cap<Frame>,
        address: u64,
        access: Access,
        run: Option<Ticket>,
    ) -> Result<(), Error> {
        let lacking = Error::Kernel(columen_abi::Error::NotConfigured);
        let there = Error::Kernel(columen_abi::Error::AlreadyMapped);
        let space = self.space;
        let mapped = || {
            again(
                BUSY_TRIES,
                || space.frame(k, frame, address, access, run),
                || ipc::yield_now(k),
            )
        };
        match mapped() {
            Err(e) if e == lacking => {}
            other => return other,
        }
        for (level, bits) in STANDS_FOR {
            let table = match self.spare.take() {
                Some(table) => table,
                None => memory.make(k, slots, 0)?,
            };
            let from = u64::MAX.checked_shl(bits).unwrap_or(0) & address;
            let installed = again(
                BUSY_TRIES,
                || space.table(k, table, from, level),
                || ipc::yield_now(k),
            );
            match installed {
                Ok(()) => {}
                // One is there already: this one is for the next.
                Err(e) if e == there => self.spare = Some(table),
                Err(e) => {
                    self.spare = Some(table);
                    return Err(e);
                }
            }
        }
        mapped()
    }
}

/// How often a call answered `Busy` is made again, with a `Yield`
/// between: another core has yet to forget something, which takes an
/// interrupt's round trip and the call that core may be in.
pub const BUSY_TRIES: u32 = 10_000;
