//! For whom a thread works (kernel spec §4.3c): who called it and for
//! whom, kept beside the message it took last, for whoever has to
//! know after it failed.

use crate::state::{Error, Kind, ObjId, SlotRef, State};

/// In place of when the Reply object was made: its caller has its
/// answer.
const ANSWERED: u64 = u64::MAX;

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// `SchedControl.SetNumber`: threads whose own time this is work
    /// for `number` where they work for nobody else; nought for
    /// nobody; of a pair, for both. Needs WRITE on the control and on
    /// the context.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn set_number(
        &mut self,
        control: SlotRef,
        sched: SlotRef,
        number: u64,
    ) -> Result<(), Error> {
        self.written(control, Kind::SchedControl)?;
        let s = self.written(sched, Kind::SchedContext)?.obj;
        self.obj_mut(s)?.number = number;
        // A pair is one maker's time.
        if let Some(other) = self.other_of(s)? {
            self.obj_mut(other)?.number = number;
        }
        Ok(())
    }

    /// The number the holder of the SchedControl gave the
    /// SchedContext.
    #[must_use]
    pub fn number_of(&self, sched: ObjId) -> Option<u64> {
        let s = self.objs.get(usize::from(sched.0))?;
        (s.kind == Some(Kind::SchedContext)).then_some(s.number)
    }

    /// Who called the thread, by the badge of the message it took
    /// last, for whom, and whether that message was answered; nought,
    /// nought and no since it last came to wait for the next.
    #[must_use]
    pub fn whom(&self, thread: ObjId) -> Option<(u64, u64, bool)> {
        let t = self.objs.get(usize::from(thread.0))?;
        (t.kind == Some(Kind::Thread)).then_some((t.whom.0, t.whom.1, t.took == ANSWERED))
    }

    /// The thread took a message from `whom`, with a Reply object made
    /// at `took` if there is an answer to give; or waits for one.
    pub(crate) fn takes_from(
        &mut self,
        thread: ObjId,
        whom: (u64, u64),
        took: Option<u64>,
    ) -> Result<(), Error> {
        let t = self.obj_mut(thread)?;
        t.whom = whom;
        t.took = took.map_or(0, |born| born.saturating_add(1));
        Ok(())
    }

    /// The caller the Reply object holds is answered, by whoever: the
    /// thread that took its message is done with it, if it took none
    /// since.
    pub(crate) fn was_answered(&mut self, reply: ObjId) -> Result<(), Error> {
        let r = self.obj(reply)?;
        let (born, taker) = (r.born, r.taker);
        let Some((taker, stamp)) = taker else {
            return Ok(());
        };
        let there = self.objs.get_mut(usize::from(taker.0));
        if let Some(t) = there.filter(|t| t.kind == Some(Kind::Thread) && t.born == stamp) {
            if t.took == born.saturating_add(1) {
                t.took = ANSWERED;
            }
        }
        Ok(())
    }

    /// For whom a message is that `maker` makes: whom it works for
    /// itself, or else the number of its own time. Lent time is not
    /// its own. Asked before the meeting lends anything.
    pub(crate) fn makes_for(&self, maker: ObjId) -> Result<u64, Error> {
        let t = self.obj(maker)?;
        if t.whom.1 != 0 {
            return Ok(t.whom.1);
        }
        let own = match t.sched {
            Some((s, _)) if self.obj(s)?.lent.is_none() => Some(s),
            _ => t.reserve.map(|(r, _)| r),
        };
        own.map_or(Ok(0), |s| Ok(self.obj(s)?.number))
    }
}
