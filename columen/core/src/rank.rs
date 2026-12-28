//! The levels of threads (kernel spec §8.3): which queue of its core
//! a thread joins, and how high a level its authority gives.
//!
//! Both are its SchedContext's: they go to a thread with its time and
//! leave it with its time, and lending a SchedContext over a call
//! changes nobody's. The queues are in `ready`.

use columen_abi::{Error, ObjectType};

use crate::handle::Header;
use crate::kernel::{Kernel, SlotName, Stop};
use crate::layout::{sched, thread};
use crate::mem::{Fault, Mem};
use crate::object::Waiting;

/// The highest level a thread can have.
pub const MOST_LEVEL: u8 = 63;

impl<M: Mem> Kernel<M> {
    /// The level and the most of a thread, or those a SchedContext
    /// gives.
    ///
    /// # Errors
    /// `Corrupt` if it is neither or the word is not the kernel's;
    /// `NotAnObject`, `NoMemory`.
    pub fn priority_of(&self, h: Header) -> Result<(u8, u8), Fault> {
        let corrupt = Fault::Corrupt(h.at());
        let word = if h.kind(&self.mem)? == ObjectType::SchedContext {
            self.mem.load(h.sched_word(&self.mem, sched::RANK)?)?
        } else {
            self.thread_load(h, thread::RANK)?
        };
        let level = u8::try_from(thread::LEVEL.get(word)).map_err(|_| corrupt)?;
        let most = u8::try_from(thread::MOST.get(word)).map_err(|_| corrupt)?;
        if level > MOST_LEVEL || most > MOST_LEVEL {
            return Err(corrupt);
        }
        Ok((level, most))
    }

    pub(crate) fn level_of(&self, t: Header) -> Result<u8, Fault> {
        self.priority_of(t).map(|(level, _)| level)
    }

    /// `Thread.SetPriority`: the thread's level, until the time it has
    /// its level from is another or is given another. Needs the write
    /// right on the thread and on `authority`, a thread whose most
    /// bounds the level: whoever sets levels for others says on whose
    /// behalf, and is not talked into using its own (review finding
    /// C-P-1). The thread's own most stays what its time gave it.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`, also for a
    /// level above the authority's most; `BadArgument` for a level
    /// above [`MOST_LEVEL`].
    pub fn set_priority(
        &mut self,
        thread: SlotName,
        level: u8,
        authority: SlotName,
    ) -> Result<(), Stop> {
        let t = self.written(thread, ObjectType::Thread)?.object;
        let a = self.written(authority, ObjectType::Thread)?.object;
        if level > MOST_LEVEL {
            return Err(Error::BadArgument.into());
        }
        let (_, most) = self.priority_of(a)?;
        if level > most {
            return Err(Error::NoRights.into());
        }
        Ok(self.set_level(t, level)?)
    }

    /// `SchedControl.SetPriority`: the level and the most that go with
    /// the SchedContext. Whoever is given that time is given them with
    /// it ([`Kernel::bind_sched`], [`Kernel::set_reserve`]), and a
    /// thread that has the time already has them at once. Of time that
    /// is lent that is the caller it was first lent by: a lend changes
    /// no level. Needs the write right on both.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`;
    /// `BadArgument` for a level above the most, or a most above
    /// [`MOST_LEVEL`].
    pub fn set_sched_priority(
        &mut self,
        control: SlotName,
        sched: SlotName,
        level: u8,
        most: u8,
    ) -> Result<(), Stop> {
        self.written(control, ObjectType::SchedControl)?;
        let s = self.written(sched, ObjectType::SchedContext)?.object;
        if level > most || most > MOST_LEVEL {
            return Err(Error::BadArgument.into());
        }
        self.set_sched_rank(s, level, most)?;
        if let Some(t) = self.ranked_by(s)? {
            self.ranks(t)?;
        }
        Ok(())
    }

    /// The two in the SchedContext's word. What else is there stays.
    pub(crate) fn set_sched_rank(&mut self, s: Header, level: u8, most: u8) -> Result<(), Fault> {
        let at = s.sched_word(&self.mem, sched::RANK)?;
        let word = thread::LEVEL
            .set(self.mem.load(at)?, u64::from(level))
            .and_then(|w| thread::MOST.set(w, u64::from(most)))
            .ok_or(Fault::Corrupt(s.at()))?;
        self.mem.store(at, word)
    }

    /// The SchedContext a thread has its level and its most from: the
    /// one it was bound to, also while that is lent; without one its
    /// reserve; `None` for neither.
    pub(crate) fn ranks_by(&self, t: Header) -> Result<Option<Header>, Fault> {
        let reserve = t.reserve(&self.mem, self.keys)?;
        // Time it holds of its own, not lent to it.
        if let Some(s) = t
            .sched(&self.mem, self.keys)?
            .filter(|s| Some(*s) != reserve)
        {
            if s.lent(&self.mem, self.keys)?.is_none() {
                return Ok(Some(s));
            }
        }
        // Time of its own that it has lent.
        if let Some(Waiting::Answering(reply)) = t.wait(&self.mem, self.keys)? {
            if let Some(s) = reply.lent(&self.mem, self.keys)? {
                if self.first_lender(s)? == Some(t) {
                    return Ok(Some(s));
                }
            }
        }
        Ok(reserve)
    }

    /// The thread that has its level and its most from the
    /// SchedContext, if one has.
    pub(crate) fn ranked_by(&self, s: Header) -> Result<Option<Header>, Fault> {
        let had = match self.first_lender(s)? {
            Some(caller) => Some(caller),
            None => match s.reserve(&self.mem, self.keys)? {
                Some(t) => Some(t),
                None => s.sched(&self.mem, self.keys)?,
            },
        };
        match had {
            Some(t) if self.ranks_by(t)? == Some(s) => Ok(Some(t)),
            _ => Ok(None),
        }
    }

    /// The thread has the level and the most of the SchedContext it
    /// has them from, which is another now or has others: nought and
    /// nought without one, so that none is left over (review finding
    /// C-P-2).
    pub(crate) fn ranks(&mut self, t: Header) -> Result<(), Fault> {
        let (level, most) = match self.ranks_by(t)? {
            Some(s) => self.priority_of(s)?,
            None => (0, 0),
        };
        let word = self.thread_load(t, thread::RANK)?;
        let word = thread::MOST
            .set(word, u64::from(most))
            .ok_or(Fault::Corrupt(t.at()))?;
        self.thread_store(t, thread::RANK, word)?;
        self.set_level(t, level)
    }
}
