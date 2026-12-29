//! The other side of the calls: what an asker asks with.
//!
//! Every call has a deadline: the scheduler is trusted to answer, and
//! a fault of its is heard of by whoever started it only while that
//! one does not wait here.

use crate::calls::{self, ANY};
use crate::Class;
use columen_abi::{ObjectType, SlotAddr, Taking};
use columen_rt::cap::{Cap, Endpoint, Kernel};
use columen_rt::ipc::{self, Message};
use columen_rt::{Error, Gate};

/// Why the scheduler did not do it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// The call itself failed: whether it was done is not known.
    Call(Error),
    /// [`calls::REFUSED`]: nothing changed.
    Refused,
    /// [`calls::LIMIT`]: nothing changed, and it may fit later.
    Limit,
    /// [`calls::FAILED`], with why.
    Failed(u64),
    /// An answer this does not know.
    Answer(u16),
    /// The answer came, and the time did not come with it: the slot
    /// for it was not empty. It is to be ended.
    NoTime,
    /// It was not at its end after [`STEPS`] steps.
    NoEnd,
}

/// How many steps an end is given.
pub const STEPS: u32 = 100_000;

/// What there is on a core.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct State {
    /// Its parts in 100 that are the asker's for deadlines.
    pub own: u64,
    /// Its parts that are free for deadlines.
    pub free: u64,
    /// How many times the asker has, on all cores.
    pub times: u64,
    /// How many more there can be in all.
    pub more: u64,
    /// How many cores there are.
    pub cores: u64,
    /// How many slices of shared times the kernel did not take.
    pub untold: u64,
}

/// An asker's way to the scheduler. A time is named with a number of
/// the asker's choice.
#[derive(Clone, Copy, Debug)]
pub struct Way(pub Cap<Endpoint>);

impl Way {
    /// One call: the answer's words, and how many capabilities came.
    fn ask<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (label, words): (u16, &[u64]),
        into: Option<SlotAddr>,
        deadline: u64,
    ) -> Result<([u64; 6], u8), No> {
        let buffer = k.buffer.ok_or(No::Call(Error::NoBuffer))?;
        let (slots, kinds) = match &into {
            Some(slot) => (
                core::slice::from_ref(slot),
                1 << ObjectType::SchedContext.raw(),
            ),
            None => (&[][..], 0),
        };
        let taking = Taking::new(u8::from(into.is_some()), false, false, kinds);
        let taking = taking.ok_or(No::Call(Error::TooLong))?;
        buffer.take_into(slots, taking).map_err(No::Call)?;
        let caps = &[];
        let answer = ipc::call(k, self.0, &Message { label, words, caps }, deadline);
        // The slot is full now, or another's to use: no later message
        // is to name it.
        if let Some(nothing) = Taking::new(0, false, false, 0) {
            buffer.take_into(&[], nothing).map_err(No::Call)?;
        }
        let answer = answer.map_err(No::Call)?;
        match answer.label {
            calls::DONE => Ok((answer.first, answer.caps)),
            calls::REFUSED => Err(No::Refused),
            calls::LIMIT => Err(No::Limit),
            calls::FAILED => Err(No::Failed(answer.first.first().copied().unwrap_or(0))),
            other => Err(No::Answer(other)),
        }
    }

    /// Time for a thread, into the empty slot `into`: a budget out of
    /// every period, on this core or on any. The core it is on. There
    /// is no promise yet: [`calls::ASK`].
    ///
    /// # Errors
    /// The scheduler's. After all but [`No::Refused`] and
    /// [`No::Limit`] it is to be ended.
    pub fn time<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (number, class): (u64, Class),
        (budget, period): (u64, u64),
        core: Option<u32>,
        into: SlotAddr,
        deadline: u64,
    ) -> Result<u32, No> {
        let core = core.map_or(ANY, u64::from);
        let words = [number, class.raw(), budget, period, core];
        let ([core, ..], caps) = self.ask(k, (calls::ASK, &words), Some(into), deadline)?;
        if caps != 1 {
            return Err(No::NoTime);
        }
        u32::try_from(core).map_err(|_| No::Answer(calls::DONE))
    }

    /// Another budget and period for it.
    ///
    /// # Errors
    /// The scheduler's.
    pub fn change<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        number: u64,
        (budget, period): (u64, u64),
        deadline: u64,
    ) -> Result<(), No> {
        let words = [number, budget, period];
        self.ask(k, (calls::CHANGE, &words), None, deadline)
            .map(|_| ())
    }

    /// End all times of the asker with this badge, which is gone, or the
    /// reserves asked for this way, with nought. Only this way without a
    /// badge can.
    ///
    /// # Errors
    /// The scheduler's.
    pub fn leave<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        badge: u64,
        soon: impl Fn() -> u64,
    ) -> Result<(), No> {
        for _ in 0..STEPS {
            if self.leave_step(k, badge, soon())? == 0 {
                return Ok(());
            }
        }
        Err(No::NoEnd)
    }

    /// One call of [`Way::leave`]: how many are left.
    ///
    /// # Errors
    /// The scheduler's.
    pub fn leave_step<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        badge: u64,
        deadline: u64,
    ) -> Result<u64, No> {
        self.ask(k, (calls::LEAVE, &[badge]), None, deadline)
            .map(|([left, ..], _)| left)
    }

    /// One call to end all times of the askers with a number in this
    /// range, as [`Way::leave_step`].
    ///
    /// # Errors
    /// The scheduler's.
    pub fn leave_all_step<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (first, last): (u64, u64),
        deadline: u64,
    ) -> Result<u64, No> {
        self.ask(k, (calls::LEAVE, &[first, last]), None, deadline)
            .map(|([left, ..], _)| left)
    }

    /// End it, whatever thread has it.
    ///
    /// # Errors
    /// The scheduler's; [`No::Refused`] if there is no such time.
    pub fn end<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        number: u64,
        until: impl Fn() -> u64,
    ) -> Result<(), No> {
        for _ in 0..STEPS {
            if self.end_step(k, number, until())? == 0 {
                return Ok(());
            }
        }
        Err(No::NoEnd)
    }

    /// One call of [`Way::end`]: how much is left at least.
    ///
    /// # Errors
    /// As [`Way::end`].
    pub fn end_step<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        number: u64,
        deadline: u64,
    ) -> Result<u64, No> {
        self.ask(k, (calls::END, &[number]), None, deadline)
            .map(|([left, ..], _)| left)
    }

    /// Say which asker is in front, by its badge, or nobody. Whether
    /// it is by now; if not, it will be without another call.
    ///
    /// # Errors
    /// The scheduler's; [`No::Refused`] if this one may not say it, or
    /// that one may not be.
    pub fn front<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        badge: Option<u64>,
        deadline: u64,
    ) -> Result<bool, No> {
        let words = [badge.unwrap_or(0)];
        let ([now, ..], _) = self.ask(k, (calls::FRONT, &words), None, deadline)?;
        Ok(now == 1)
    }

    /// What there is on `core`.
    ///
    /// # Errors
    /// The scheduler's.
    pub fn state<G: Gate>(self, k: &Kernel<'_, G>, core: u32, deadline: u64) -> Result<State, No> {
        let words = [u64::from(core)];
        let (words, _) = self.ask(k, (calls::STATE, &words), None, deadline)?;
        let [own, free, times, more, cores, untold] = words;
        Ok(State {
            own,
            free,
            times,
            more,
            cores,
            untold,
        })
    }
}
