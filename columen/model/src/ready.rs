//! The queues of threads that are ready to run (kernel code design
//! §4d, note S-1).
//!
//! Each core has a queue for each level, first in first out, and the
//! head of the highest that is not empty runs next (kernel spec
//! §8.3). A thread's core is the core of the SchedContext it is bound
//! to: time is handed out for a core, and nothing else decides where
//! a thread runs.
//!
//! - **A thread that can run is running or in exactly its core's
//!   queue; a thread in a queue can run and is not running.** That is
//!   the rule by which no wake-up is lost. Here it is made true by
//!   one look at every thread after a call ([`State::make_ready`]): the
//!   model says what holds, and the kernel, which may not look at
//!   every thread, has to bring it about where it changes a thread.
//! - **Who is running is not this module's to know**: the cores are
//!   in the joined model, which says so when it settles.
//! - **No policy.** The highest level is run first and within a level
//!   threads take turns; nothing is weighed, nothing is taken from
//!   another core's queue, and who has which level is its holders' to
//!   say ([`State::set_priority`]).

use crate::state::{Error, Kind, ObjId, SlotRef, State};
use crate::wait::Answered;

/// How many threads one look at a queue passes over for a turn they
/// owe. The kernel's own number is larger; its build for tests has
/// this one, so that three threads are a long queue.
pub const MOST_PASSED: usize = 2;

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// The same state, keeping the queues of ready threads from now
    /// on: [`State::make_ready`] is to be called at the end of every
    /// call.
    #[must_use]
    pub const fn with_ready_queues(mut self) -> Self {
        self.queues = true;
        self
    }

    /// `SchedControl.Configure` with the core the time is on: as
    /// [`State::configure_sched`], and the SchedContext's core is
    /// `core` from now on, whether time is put in or taken out.
    ///
    /// # Errors
    /// As [`State::configure_sched`].
    pub fn configure_sched_on(
        &mut self,
        control: SlotRef,
        sched: SlotRef,
        time: bool,
        core: u8,
    ) -> Result<(), Error> {
        self.written(control, Kind::SchedControl)?;
        let scap = self.written(sched, Kind::SchedContext)?;
        // Both of a pair stay on their core.
        let s = self.obj(scap.obj)?;
        let had = !s.is_first || s.rests || s.sched.is_some() || s.lent.is_some();
        if time && s.second.is_some() && had && s.core != core {
            return Err(Error::AlreadyMapped);
        }
        self.configure_sched(control, sched, time)?;
        self.obj_mut(scap.obj)?.core = core;
        Ok(())
    }

    /// The thread that has the SchedContext, named with the stamp it
    /// was made with, if one has; for one of a pair, that has the
    /// pair.
    pub(crate) fn holder_of(&self, (sched, born): (ObjId, u64)) -> Option<ObjId> {
        let s = self.objs.get(usize::from(sched.0))?;
        let at = match s.second {
            Some((other, _)) if s.rests => self.objs.get(usize::from(other.0))?,
            _ => s,
        };
        (s.kind == Some(Kind::SchedContext) && s.born == born)
            .then_some(at.sched)?
            .map(|(t, _)| t)
    }

    /// The core whose queue the thread joins when it is ready: the
    /// core of its SchedContext. `None` for a thread bound to none.
    #[must_use]
    pub fn home_of(&self, thread: ObjId) -> Option<u8> {
        let t = self.objs.get(usize::from(thread.0))?;
        if t.kind != Some(Kind::Thread) {
            return None;
        }
        let (sched, _) = t.sched?;
        self.objs.get(usize::from(sched.0)).map(|s| s.core)
    }

    /// Something happened to the thread that can make it able to run:
    /// it is remembered when, for the order in which threads join a
    /// queue.
    pub(crate) fn woke(&mut self, thread: ObjId) -> Result<(), Error> {
        // A thread with a reserve that has come out of a wait with
        // no time goes on on its reserve.
        self.reserve_fits(thread)?;
        self.stamp_woken(thread)
    }

    /// The turn at which the thread became able to run.
    pub(crate) fn stamp_woken(&mut self, thread: ObjId) -> Result<(), Error> {
        if !self.queues {
            return Ok(());
        }
        let turn = self.turn;
        self.turn = turn.checked_add(1).ok_or(Error::Internal)?;
        self.obj_mut(thread)?.woken = turn;
        Ok(())
    }

    /// A core stopped running the thread: if it can still run it
    /// joins its queue behind whatever the same call made ready.
    ///
    /// # Errors
    /// `Internal` if the turns run out.
    pub fn left_core(&mut self, thread: ObjId) -> Result<(), Error> {
        if self.obj(thread)?.kind == Some(Kind::Thread) {
            self.woke(thread)?;
        }
        Ok(())
    }

    /// The end of every call: each thread that can run and is not
    /// running (`running` says which are) is in its core's queue, at
    /// the tail if it was not there before, and no other thread is in
    /// any. Threads that join in the same call do so in the order in
    /// which the call made them able to run. `keeps` is a thread that
    /// goes on with the turn of a core: if it joins that core's queue
    /// now it joins at the front of its level, unless it owes a turn
    /// ([`State::turns_owed`]). Returns the cores whose
    /// queues gained a thread, a bit each.
    ///
    /// # Errors
    /// `Internal` if the turns run out.
    pub fn make_ready(
        &mut self,
        running: impl Fn(ObjId) -> bool,
        keeps: Option<(u8, ObjId)>,
    ) -> Result<u64, Error> {
        let mut gained = 0u64;
        // Those that leave, and those that stay where they are.
        for i in 0..OBJS {
            let id = ObjId(u16::try_from(i).map_err(|_| Error::Internal)?);
            if self.obj(id)?.kind != Some(Kind::Thread) {
                continue;
            }
            let home = self
                .home_of(id)
                .filter(|_| self.can_run(id) && !running(id));
            let time = self.time;
            let o = self.obj_mut(id)?;
            o.ready_at = home.map(|_| o.ready_at.unwrap_or(time));
            let now = o.queued.map(|(core, _)| core);
            if now.is_some() && now != home {
                self.obj_mut(id)?.queued = None;
            }
        }
        // Those that join, the one made ready earliest first.
        for _ in 0..OBJS {
            let mut next: Option<(u64, u16, u8)> = None;
            for i in 0..OBJS {
                let id = ObjId(u16::try_from(i).map_err(|_| Error::Internal)?);
                let o = self.obj(id)?;
                if o.kind != Some(Kind::Thread) || o.queued.is_some() {
                    continue;
                }
                let Some(core) = self
                    .home_of(id)
                    .filter(|_| self.can_run(id) && !running(id))
                else {
                    continue;
                };
                if next.is_none_or(|n| (o.woken, id.0) < (n.0, n.1)) {
                    next = Some((o.woken, id.0, core));
                }
            }
            let Some((_, id, core)) = next else {
                break;
            };
            let time = self.obj(ObjId(id))?.sched.ok_or(Error::Internal)?.0;
            let owed = self.obj(time)?.turns_owed;
            let turn = if owed == 0 && keeps == Some((core, ObjId(id))) {
                // Before every other: they all move up by one.
                for o in &mut self.objs {
                    if let Some((_, turn)) = o.queued.as_mut() {
                        *turn = turn.checked_add(1).ok_or(Error::Internal)?;
                    }
                }
                0
            } else {
                self.turn
            };
            self.turn = self.turn.checked_add(1).ok_or(Error::Internal)?;
            self.obj_mut(ObjId(id))?.queued = Some((core, turn));
            gained |= 1u64.checked_shl(u32::from(core)).unwrap_or(0);
        }
        self.renumber()?;
        Ok(gained)
    }

    /// Only the order of the turns means anything: they are counted
    /// from nought again, and what happened to a thread in the call
    /// that is over is forgotten, so that two states that differ only
    /// in how long they have run are one state.
    fn renumber(&mut self) -> Result<(), Error> {
        let mut given = 0u64;
        let mut least = 0u64;
        for _ in 0..OBJS {
            let mut next: Option<(u64, u16)> = None;
            for i in 0..OBJS {
                let id = u16::try_from(i).map_err(|_| Error::Internal)?;
                let Some((_, turn)) = self.obj(ObjId(id))?.queued else {
                    continue;
                };
                if turn >= least && next.is_none_or(|n| turn < n.0) {
                    next = Some((turn, id));
                }
            }
            let Some((turn, id)) = next else { break };
            least = turn.checked_add(1).ok_or(Error::Internal)?;
            if let Some(place) = self.obj_mut(ObjId(id))?.queued.as_mut() {
                place.1 = given;
            }
            given = given.checked_add(1).ok_or(Error::Internal)?;
        }
        for i in 0..OBJS {
            let id = ObjId(u16::try_from(i).map_err(|_| Error::Internal)?);
            self.obj_mut(id)?.woken = 0;
        }
        self.turn = given;
        Ok(())
    }

    /// The thread that runs next on `core`, if any is ready: of those
    /// of the highest level the one that has been in that core's
    /// queue longest.
    #[must_use]
    pub fn head_of(&self, core: u8) -> Option<ObjId> {
        self.first_of(core, |_| true)
    }

    /// The first thread in `core`'s queue, in the order in which they
    /// run, that `may` says may be taken.
    pub(crate) fn first_of(&self, core: u8, may: impl Fn(ObjId) -> bool) -> Option<ObjId> {
        (0..OBJS)
            .filter_map(|i| u16::try_from(i).ok().map(ObjId))
            .filter(|id| may(*id))
            .filter_map(|id| {
                let t = self.objs.get(usize::from(id.0))?;
                match t.queued {
                    Some((at, turn)) if at == core => {
                        Some((core::cmp::Reverse(t.level), turn, id.0))
                    }
                    _ => None,
                }
            })
            .min()
            .map(|(_, _, id)| ObjId(id))
    }

    /// The kernel's doing, not a call: which thread of the level of
    /// `first`, whom the core would take next, it runs: the first in the
    /// queue, of those that `may` be taken, that owes no more turns
    /// than the one it gave up by joining at the tail. Each before it
    /// gives that one up and goes behind the others again. If all owe
    /// more, all give up as many as the one that owes the least. `None`
    /// after [`MOST_PASSED`] with more behind them: the core looks on.
    ///
    /// # Errors
    /// `Internal` if the turns run out.
    pub(crate) fn whose_turn(
        &mut self,
        first: ObjId,
        may: impl Fn(ObjId) -> bool,
    ) -> Result<Option<ObjId>, Error> {
        let level = self.obj(first)?.level;
        let (core, _) = self.obj(first)?.queued.ok_or(Error::Internal)?;
        let mut there = [None; MOST_PASSED];
        let room = self.passes;
        let mut long = false;
        for _ in 0..=MOST_PASSED {
            let next = self.first_of(core, |t| {
                let same = self.objs.get(usize::from(t.0));
                same.is_some_and(|o| o.level == level) && !there.contains(&Some(t)) && may(t)
            });
            match (next, there.iter_mut().take(room).find(|p| p.is_none())) {
                (Some(t), Some(place)) => *place = Some(t),
                (Some(_), None) => long = true,
                (None, _) => {}
            }
        }
        let owed = |s: &Self, t: ObjId| {
            let time = s.obj(t)?.sched.ok_or(Error::Internal)?.0;
            Ok(s.obj(time)?.turns_owed)
        };
        if owed(self, first)? == 0 {
            return Ok(Some(first));
        }
        let mut least = if long { 0 } else { u8::MAX };
        for t in there.into_iter().flatten() {
            least = least.min(owed(self, t)?.saturating_sub(1));
        }
        for t in there.into_iter().flatten() {
            self.gives_up_turns(t, least)?;
        }
        for t in there.into_iter().flatten() {
            self.gives_up_turns(t, 1)?;
            if owed(self, t)? == 0 {
                return Ok(Some(t));
            }
            let turn = self.turn;
            self.turn = turn.checked_add(1).ok_or(Error::Internal)?;
            self.obj_mut(t)?.queued = Some((core, turn));
        }
        Ok(None)
    }

    /// From now on one look at a queue passes over no more than this
    /// many, of at most [`MOST_PASSED`].
    pub fn pass_over(&mut self, most: usize) {
        self.passes = most;
    }

    /// The thread gives up this many of the turns it owes: its level's
    /// turns, for a caller of that level further back as well.
    fn gives_up_turns(&mut self, thread: ObjId, turns: u8) -> Result<(), Error> {
        let t = self.obj(thread)?;
        let (level, time) = (t.level, t.sched.ok_or(Error::Internal)?.0);
        let s = self.obj_mut(time)?;
        // Who owes none gives none up.
        let turns = turns.min(s.turns_owed);
        s.turns_owed = s.turns_owed.saturating_sub(turns);
        for caller in self.lenders(time)?.into_iter().flatten() {
            let o = self.obj_mut(caller)?;
            if o.level == level {
                o.turns_owed = o.turns_owed.saturating_sub(turns);
            }
        }
        Ok(())
    }

    /// The kernel's doing, not a call: a thread at the head of a
    /// queue has nowhere to run (no address space, or one with no top
    /// table). It is stopped as `Suspend` stops one, and its owner
    /// finds it so.
    ///
    /// # Errors
    /// `WrongKind` if `thread` is not a thread.
    pub fn stand_down(&mut self, thread: ObjId) -> Result<(), Error> {
        if self.obj(thread)?.kind != Some(Kind::Thread) {
            return Err(Error::WrongKind);
        }
        self.give_up(thread)?;
        self.obj_mut(thread)?.started = false;
        Ok(())
    }

    /// The thread is put on a core: how its last wait ended goes to
    /// its registers, and is not kept. Returns what was delivered.
    ///
    /// # Errors
    /// `WrongKind` if `thread` is not a thread.
    pub fn deliver(&mut self, thread: ObjId) -> Result<Option<Result<u64, Error>>, Error> {
        if self.obj(thread)?.kind != Some(Kind::Thread) {
            return Err(Error::WrongKind);
        }
        let t = self.obj_mut(thread)?;
        let answer = t.answer.take();
        // What it had yet to be told of an answer it made goes with
        // this one.
        if answer.is_some() {
            t.untold = Answered::Whole;
        }
        Ok(answer)
    }

    /// The thread's place in a queue: the core and its turn there
    /// (smaller is earlier). For checkers.
    #[must_use]
    pub fn turn_of(&self, thread: ObjId) -> Option<(u8, u64)> {
        self.objs.get(usize::from(thread.0)).and_then(|t| t.queued)
    }

    /// The queue the thread is in, by its core.
    #[must_use]
    pub fn queued_on(&self, thread: ObjId) -> Option<u8> {
        self.objs
            .get(usize::from(thread.0))
            .and_then(|t| t.queued)
            .map(|(core, _)| core)
    }

    /// Whether the queues are as [`State::make_ready`] leaves them, given
    /// which threads are running: for checkers.
    #[must_use]
    pub fn queues_settled(&self, running: impl Fn(ObjId) -> bool) -> bool {
        (0..OBJS)
            .filter_map(|i| u16::try_from(i).ok().map(ObjId))
            .all(|id| {
                let Some(o) = self.objs.get(usize::from(id.0)) else {
                    return false;
                };
                if o.kind != Some(Kind::Thread) {
                    return o.queued.is_none();
                }
                let home = self
                    .home_of(id)
                    .filter(|_| self.can_run(id) && !running(id));
                o.queued.map(|(core, _)| core) == home
            })
    }
}
