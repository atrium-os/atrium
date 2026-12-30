//! The cells the root task makes itself, from programs that are linked
//! into it (docs/spec/columen-memory-manager.md §5).
//!
//! Everything a cell is made of comes out of one grant of memory, so
//! that taking the cell down is taking its grants back.

use crate::grants::Grants;
use crate::{Cell, Root};
use columen_abi::{Error as Status, Rights};
use columen_place::making::{Making, Program, Ready, Shares, PARENT, PARTS_BITS};
use columen_place::Image;
use columen_rt::cap::{Cap, ExecGrant, Frame, Kernel, Sched, Ticket};
use columen_rt::memory::Untypeds;
use columen_rt::record::Entry;
use columen_rt::slots::Slots;
use columen_rt::window::Window;
use columen_rt::{Error, Gate};

/// The time a cell's first thread has: so many counts of every so
/// many.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Time {
    /// To run on.
    Own(u64, u64),
    /// Only for when it is left with work and no time: a server's,
    /// which runs on that of whoever calls it.
    Reserve(u64, u64),
    /// To run on, from the scheduler. It is bound to no thread, stays
    /// where it is, and outlives the cell.
    Given(Cap<Sched>),
}

/// What a cell is started with.
#[derive(Clone, Copy, Debug)]
pub struct Plan<'a> {
    /// Its number, which no other cell has.
    pub number: u64,
    /// Its program.
    pub image: &'a Image<'a>,
    /// The memory everything of it is made from, as a power of two of
    /// bytes.
    pub memory_bits: u8,
    /// Its first thread's stack, likewise: from a page to 64 KiB.
    pub stack_bits: u8,
    /// The slots of its CNode, as a power of two.
    pub slot_bits: u8,
    /// Its time.
    pub time: Time,
    /// What its start record names besides the way to the root task.
    /// Whoever starts it puts that there.
    pub given: &'a [Entry],
}

impl<'a> Plan<'a> {
    /// What of it goes into the cell.
    pub(crate) const fn program(&self) -> Program<'a> {
        Program {
            image: self.image,
            stack_bits: self.stack_bits,
            number: self.number,
            given: self.given,
        }
    }
}

/// What a cell gets from the root task: each a row in the ledger.
pub struct Ledger<'a> {
    grants: &'a mut Grants,
    exec: Cap<ExecGrant>,
    cell: u64,
}

impl<G: Gate> Shares<G> for Ledger<'_> {
    fn share<const S: usize>(
        &mut self,
        k: &Kernel<'_, G>,
        _: &mut Slots<S>,
        frame: Cap<Frame>,
    ) -> Result<Cap<Frame>, Error> {
        self.grants.give(k, self.cell, frame, Rights::READ)
    }

    fn vouch<const S: usize>(
        &mut self,
        k: &Kernel<'_, G>,
        _: &mut Slots<S>,
        frame: Cap<Frame>,
    ) -> Result<Ticket, Error> {
        self.grants.give_ticket(k, self.cell, self.exec, frame)
    }
}

impl<G: Gate> Root<'_, G> {
    /// The ledger, as `cell` gets things from it.
    pub fn ledger(&mut self, cell: u64) -> Ledger<'_> {
        Ledger {
            grants: &mut self.grants,
            exec: self.own.exec,
            cell,
        }
    }

    /// Put in what the plan says, with the start record, the stack
    /// and the message buffer of its first thread.
    ///
    /// # Errors
    /// As [`Making::images`] and [`Making::beside`].
    pub fn fill(&mut self, new: &mut Making, plan: &Plan<'_>) -> Result<(Ready, Time), Error> {
        let k = self.k;
        // SAFETY: the gate and the address space are those
        // `Root::begin` was given, the real ones by its contract, and
        // nothing else is ever mapped or used at `WINDOW_AT`.
        let window = unsafe {
            Window::over(
                k,
                crate::WINDOW_AT,
                &mut self.space,
                &self.memory,
                &mut self.slots,
            )
        };
        let mut window = window.ok_or(Error::Kernel(Status::BadArgument))?;
        let mut ledger = Ledger {
            grants: &mut self.grants,
            exec: self.own.exec,
            cell: plan.number,
        };
        let program = plan.program();
        new.images(&k, &mut ledger, &mut window, &program)?;
        let trap_page = self.own.trap_page;
        let ready = new.beside(&k, &mut ledger, trap_page, &program)?;
        Ok((ready, plan.time))
    }

    /// Start a cell from a program that is linked into this one.
    ///
    /// # Errors
    /// As [`Root::make_cell`].
    pub fn start(&mut self, plan: &Plan<'_>) -> Result<(), Error> {
        self.make_cell(
            plan.number,
            plan.memory_bits,
            plan.slot_bits,
            |root, new| root.fill(new, plan),
        )
    }

    /// Make a cell out of `2^memory_bits` bytes of its own, with a
    /// CNode of `2^slot_bits` slots. `fill` puts into its address
    /// space what it is to run; then it runs.
    ///
    /// # Errors
    /// [`Error::NoSlot`] before anything is made if a cell has the
    /// number or there are as many as there can be; `fill`'s; the
    /// kernel's. Nothing is left of the cell then, unless
    /// [`Root::unsettled`] went up: its rows are still in the ledger.
    pub fn make_cell(
        &mut self,
        number: u64,
        memory_bits: u8,
        slot_bits: u8,
        fill: impl FnOnce(&mut Self, &mut Making) -> Result<(Ready, Time), Error>,
    ) -> Result<(), Error> {
        if !self.room_for(number) {
            return Err(Error::NoSlot);
        }
        let (parts, _) = self.slots.take().ok_or(Error::NoSlot)?;
        let Some((own, _)) = self.slots.take() else {
            self.slots.give_back(parts);
            return Err(Error::NoSlot);
        };
        let made = (|| {
            let k = self.k;
            let block = self
                .grants
                .give_memory(&k, number, &self.memory, memory_bits)?;
            let memory = Untypeds::of(block, memory_bits);
            let mut new = Making::begin(&k, memory, (parts, PARTS_BITS), (own, slot_bits))?;
            let of_its_own: Cap<Sched> = new.memory.make(&k, &mut new.slots, 0)?;
            let (ready, time) = fill(self, &mut new)?;
            // The one capability it begins with: to call the root
            // task, and to be heard of when it faults, with its
            // number.
            let way = self.grants.give(&k, number, self.endpoint, Rights::WRITE)?;
            new.cnode
                .mint(&k, way.slot(), PARENT, Rights::WRITE, number)?;
            let sched = match time {
                Time::Own(budget, period) | Time::Reserve(budget, period) => {
                    self.give_time(of_its_own, (budget, period))?;
                    of_its_own
                }
                Time::Given(sched) => sched,
            };
            new.thread(&k, &ready, sched, matches!(time, Time::Reserve(..)))?;
            new.thread.resume(&k)?;
            self.look_after(Cell {
                number,
                thread: new.thread,
                sched,
                parts,
                cnode: own,
                stopped: None,
            })
        })();
        if made.is_err() {
            // Everything of it was made from the first of its grants
            // or came through another: with them it is gone, and the
            // two slots are empty.
            match self.grants.take_back(&self.k, number) {
                Ok(_) => {
                    self.slots.give_back(own);
                    self.slots.give_back(parts);
                }
                Err(_) => self.unsettled = self.unsettled.saturating_add(1),
            }
        }
        made
    }
}
