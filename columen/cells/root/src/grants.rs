//! What the root task gave to whom, and how it takes it back
//! (docs/spec/columen-cells.md §4.3).
//!
//! Everything a cell gets from the root task comes through a
//! capability of that one grant's own, in a CNode kept for them:
//! the root task's capability, the grant's, then what the cell has.
//! Taking a grant back is a `Revoke` and a `Delete` of the grant's
//! and touches no other cell's.

use columen_abi::{Rights, SlotAddr};
use columen_rt::cap::{CNode, Cap, ExecGrant, Frame, Kernel, Kind, Ticket, Untyped};
use columen_rt::ipc::{Message, Served};
use columen_rt::memory::{Untypeds, BUSY_TRIES};
use columen_rt::slots::Slots;
use columen_rt::{again, ipc, Error, Gate};

/// The most grants there are at once.
pub const MOST_GRANTS: usize = 64;
/// The slots of the CNode they are in, as a power of two: one is the
/// kernel's own.
pub const GRANT_SLOT_BITS: u8 = 7;
const _: () = assert!(MOST_GRANTS < 1 << GRANT_SLOT_BITS);

/// What was given.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum What {
    /// A copy of the root task's capability in this slot.
    Copy(SlotAddr),
    /// An untyped object of `2^bits` bytes, made for the cell alone:
    /// never a copy of one that others make objects from.
    Memory(u8),
    /// The right to run the frame in this slot.
    Ticket(SlotAddr),
}

/// A grant.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Row {
    /// The cell's number: the badge it is known by.
    pub cell: u64,
    /// What.
    pub what: What,
    /// The grant's own slot, in the CNode for them.
    pub slot: u32,
    /// The rights the cell can have from it.
    pub rights: Rights,
}

/// The ledger, with the capabilities it is about.
pub struct Grants {
    cnode: Cap<CNode>,
    slots: Slots,
    rows: [Option<Row>; MOST_GRANTS],
}

impl Grants {
    /// Over an empty CNode of `2^`[`GRANT_SLOT_BITS`] slots, whose
    /// capability is in slot `cnode` of the root CNode.
    #[must_use]
    pub fn over(cnode: u32) -> Option<Grants> {
        Some(Grants {
            cnode: Cap::at(SlotAddr::root(cnode)),
            slots: Slots::of_cnode(cnode, GRANT_SLOT_BITS)?,
            rows: [None; MOST_GRANTS],
        })
    }

    /// What a cell was given and has not been taken back.
    pub fn of(&self, cell: u64) -> impl Iterator<Item = Row> + '_ {
        self.rows
            .iter()
            .flatten()
            .filter(move |r| r.cell == cell)
            .copied()
    }

    /// Give `cell` what is in `from`, with at most `rights`: the
    /// answer is the grant's own capability, from which the cell's is
    /// to be copied or minted.
    ///
    /// # Errors
    /// [`Error::NoSlot`] when the ledger is full, before any trap;
    /// the kernel's. Nothing is given then.
    pub fn give<K: Kind, G: Gate>(
        &mut self,
        k: &Kernel<'_, G>,
        cell: u64,
        from: Cap<K>,
        rights: Rights,
    ) -> Result<Cap<K>, Error> {
        let cnode = self.cnode;
        // The owner's right is the root task's, to take the grant
        // back with. The cell's copy cannot have it: `Copy` and
        // `Mint` leave it out.
        let own = rights.union(Rights::REVOKE);
        self.enter(cell, What::Copy(from.slot()), rights, |index, _| {
            cnode.copy_owner(k, from.slot(), index, own)
        })
        .map(Cap::at)
    }

    /// Give `cell` memory of its own: `2^bits` bytes out of `memory`.
    ///
    /// # Errors
    /// As [`Grants::give`] and [`Untypeds::make_at`].
    pub fn give_memory<G: Gate, const N: usize>(
        &mut self,
        k: &Kernel<'_, G>,
        cell: u64,
        memory: &Untypeds<N>,
        bits: u8,
    ) -> Result<Cap<Untyped>, Error> {
        self.enter(cell, What::Memory(bits), Rights::ALL, |_, slot| {
            memory.make_at::<Untyped, G>(k, slot, bits).map(|_| ())
        })
        .map(Cap::at)
    }

    /// Vouch for `frame`, which is sealed, so that it can be run once
    /// more in `cell`.
    ///
    /// # Errors
    /// As [`Grants::give`]; `NotSealed`.
    pub fn give_ticket<G: Gate>(
        &mut self,
        k: &Kernel<'_, G>,
        cell: u64,
        grant: Cap<ExecGrant>,
        frame: Cap<Frame>,
    ) -> Result<Ticket, Error> {
        let mut ticket = None;
        self.enter(cell, What::Ticket(frame.slot()), Rights::READ, |_, slot| {
            ticket = Some(grant.endorse(k, frame, slot)?);
            Ok(())
        })?;
        ticket.ok_or(Error::NoSlot)
    }

    /// Write a row for what `make` puts in a free slot. The row is
    /// there only if it did.
    fn enter(
        &mut self,
        cell: u64,
        what: What,
        rights: Rights,
        make: impl FnOnce(u32, SlotAddr) -> Result<(), Error>,
    ) -> Result<SlotAddr, Error> {
        let place = self
            .rows
            .iter_mut()
            .find(|r| r.is_none())
            .ok_or(Error::NoSlot)?;
        let (slot, address) = self.slots.take().ok_or(Error::NoSlot)?;
        if let Err(e) = make(slot, address) {
            self.slots.give_back(slot);
            return Err(e);
        }
        *place = Some(Row {
            cell,
            what,
            slot,
            rights,
        });
        Ok(address)
    }

    /// Take back everything `cell` was given; how many grants that
    /// was. Its memory goes last, and with it every object made from
    /// it, so nothing of the cell's is left to reach what was shared
    /// with it while that is taken.
    ///
    /// # Errors
    /// The kernel's, at the first grant that could not be taken. That
    /// row and those not reached stay, so it can be tried again.
    pub fn take_back<G: Gate>(&mut self, k: &Kernel<'_, G>, cell: u64) -> Result<usize, Error> {
        let mut taken = 0usize;
        for memory in [false, true] {
            for place in &mut self.rows {
                let Some(row) =
                    place.filter(|r| r.cell == cell && matches!(r.what, What::Memory(_)) == memory)
                else {
                    continue;
                };
                end(k, self.cnode, &row)?;
                self.slots.give_back(row.slot);
                *place = None;
                taken = taken.saturating_add(1);
            }
        }
        Ok(taken)
    }

    /// Take back the one grant whose own capability is in `slot`: what
    /// an answer was to hand over and did not. Whether there was one.
    ///
    /// # Errors
    /// The kernel's; the row stays then.
    pub fn undo<G: Gate>(&mut self, k: &Kernel<'_, G>, slot: SlotAddr) -> Result<bool, Error> {
        let named = |r: &Row| self.slots.address(r.slot) == Some(slot);
        let Some(place) = self.rows.iter_mut().find(|r| r.as_ref().is_some_and(named)) else {
            return Ok(false);
        };
        if let Some(row) = *place {
            end(k, self.cnode, &row)?;
            self.slots.give_back(row.slot);
            *place = None;
        }
        Ok(true)
    }

    /// After an answer: where the kernel says that its capabilities
    /// stayed here, or that the answer was not delivered at all, the
    /// grants it was to hand over were never given.
    ///
    /// # Errors
    /// As [`Grants::undo`], at the first that could not be undone.
    pub fn settle<G: Gate>(
        &mut self,
        k: &Kernel<'_, G>,
        answer: &Message<'_>,
        served: &Served,
    ) -> Result<(), Error> {
        let delivered = served.heard.is_ok() || served.replied;
        if delivered && !served.caps_kept {
            return Ok(());
        }
        for (slot, _) in answer.caps {
            self.undo(k, *slot)?;
        }
        Ok(())
    }
}

/// End what a row stands for.
fn end<G: Gate>(k: &Kernel<'_, G>, cnode: Cap<CNode>, row: &Row) -> Result<(), Error> {
    // A ticket has no owner's right to revoke with, and nothing is
    // under it: nobody can name its slot to copy it (`Ticket`).
    if !matches!(row.what, What::Ticket(_)) {
        remove(k, || cnode.revoke(k, row.slot))?;
    }
    remove(k, || cnode.delete(k, row.slot))
}

/// How often a call that takes something apart is made again: a step
/// a call, of a cell that has at most this many things.
const REMOVE_TRIES: u32 = BUSY_TRIES.saturating_mul(10);

/// Make a removing call until it is done.
///
/// # Errors
/// The call's; [`Error::Spent`] if it goes on asking.
pub fn remove<G: Gate>(
    k: &Kernel<'_, G>,
    call: impl FnMut() -> Result<(), Error>,
) -> Result<(), Error> {
    again(REMOVE_TRIES, call, || ipc::yield_now(k))
}
