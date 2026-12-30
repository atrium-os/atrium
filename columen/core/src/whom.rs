//! For whom a thread works (kernel spec §4.3c): who called it and for
//! whom, kept beside the message it took last, for whoever has to
//! know after it failed.

use crate::handle::Header;
use crate::kernel::{Kernel, SlotName, Stop};
use crate::layout::thread;
use crate::mem::{Fault, Mem};
use columen_abi::ObjectType;

/// Who called a thread, by the badge of the message it took last, for
/// whom, and whether that message was answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Whom {
    /// The badge; nought while the thread waits for the next message.
    pub called_by: u64,
    /// The number of the first maker's own time; nought for nobody.
    pub works_for: u64,
    /// What the thread does since is its own doing.
    pub answered: bool,
}

impl<M: Mem> Kernel<M> {
    /// `SchedControl.SetNumber`: threads whose own time this is work
    /// for `number` where they work for nobody else; nought for
    /// nobody; of a pair, for both. Needs the write right on the
    /// control and on the context.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn set_number(
        &mut self,
        control: SlotName,
        sched: SlotName,
        number: u64,
    ) -> Result<(), Stop> {
        self.written(control, ObjectType::SchedControl)?;
        let s = self.written(sched, ObjectType::SchedContext)?.object;
        s.set_number(&mut self.mem, number)?;
        // A pair is one maker's time.
        if let Some(other) = s.second(&self.mem, self.keys)? {
            other.set_number(&mut self.mem, number)?;
        }
        Ok(())
    }

    /// Who called the thread, by the badge of the message it took
    /// last, for whom, and whether that message was answered; nought,
    /// nought and no since it last came to wait for the next.
    ///
    /// # Errors
    /// `Corrupt` if `t` is not a thread; `NoMemory`.
    pub fn whom_of(&self, t: Header) -> Result<Whom, Fault> {
        Ok(Whom {
            called_by: self.thread_load(t, thread::CALLED_BY)?,
            works_for: self.thread_load(t, thread::WORKS_FOR)?,
            answered: self.thread_load(t, thread::TOOK)? == thread::ANSWERED,
        })
    }

    /// The thread took a message from `whom`, with that Reply object
    /// if there is an answer to give; or waits for one.
    pub(crate) fn takes_from(
        &mut self,
        t: Header,
        whom: (u64, u64),
        reply: Option<Header>,
    ) -> Result<(), Fault> {
        let took = reply.map_or(Ok(0), |r| r.born(&self.mem))?;
        self.thread_store(t, thread::TOOK, took)?;
        self.thread_store(t, thread::CALLED_BY, whom.0)?;
        self.thread_store(t, thread::WORKS_FOR, whom.1)
    }

    /// The caller the Reply object holds is answered, by whoever: the
    /// thread that took its message is done with it, if it took none
    /// since.
    pub(crate) fn was_answered(&mut self, reply: Header) -> Result<(), Fault> {
        let Some((at, stamp)) = self.taker_of(reply)? else {
            return Ok(());
        };
        let Some(t) = Header::lookup(&self.mem, self.keys, at, stamp)? else {
            return Ok(());
        };
        if t.kind(&self.mem)? == ObjectType::Thread
            && self.thread_load(t, thread::TOOK)? == reply.born(&self.mem)?
        {
            self.thread_store(t, thread::TOOK, thread::ANSWERED)?;
        }
        Ok(())
    }

    /// For whom a message is that `maker` makes: whom it works for
    /// itself, or else the number of its own time. Lent time is not
    /// its own. Asked before the meeting lends anything.
    pub(crate) fn makes_for(&self, maker: Header) -> Result<u64, Fault> {
        let whom = self.whom_of(maker)?.works_for;
        if whom != 0 {
            return Ok(whom);
        }
        let own = match maker.sched(&self.mem, self.keys)? {
            Some(s) if s.lent(&self.mem, self.keys)?.is_none() => Some(s),
            _ => maker.reserve(&self.mem, self.keys)?,
        };
        own.map_or(Ok(0), |s| s.number(&self.mem))
    }
}
