//! The queues of threads that are ready to run (kernel code design
//! §4d, note S-1).
//!
//! Each core has one queue, first in first out. A thread's core is
//! the core of the SchedContext it is bound to: time is handed out
//! for a core, and nothing else decides where a thread runs.
//!
//! - **A thread that can run is running or in exactly its core's
//!   queue; a thread in a queue can run and is not running.** That is
//!   the rule by which no wake-up is lost. Here it is made true by
//!   one look at every thread after a call ([`State::make_ready`]): the
//!   model says what holds, and the kernel, which may not look at
//!   every thread, has to bring it about where it changes a thread.
//! - **Who is running is not this module's to know**: the cores are
//!   in the joined model, which says so when it settles.
//! - **No policy.** The head of a core's queue runs next on that
//!   core; nothing is weighed and nothing is taken from another
//!   core's queue.

use crate::state::{Error, Kind, ObjId, SlotRef, State};

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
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
        self.configure_sched(control, sched, time)?;
        let scap = self.written(sched, Kind::SchedContext)?;
        self.obj_mut(scap.obj)?.core = core;
        Ok(())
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

    /// The end of every call: each thread that can run and is not
    /// running (`running` says which are) is in its core's queue, at
    /// the tail if it was not there before, and no other thread is in
    /// any. Threads that join in the same call do so in the order of
    /// their objects. Returns the cores whose queues gained a thread,
    /// a bit each.
    ///
    /// # Errors
    /// `Internal` if the turns run out.
    pub fn make_ready(&mut self, running: impl Fn(ObjId) -> bool) -> Result<u64, Error> {
        let mut gained = 0u64;
        for i in 0..OBJS {
            let id = ObjId(u16::try_from(i).map_err(|_| Error::Internal)?);
            if self.obj(id)?.kind != Some(Kind::Thread) {
                continue;
            }
            let home = self
                .home_of(id)
                .filter(|_| self.can_run(id) && !running(id));
            let now = self.obj(id)?.queued;
            match (home, now) {
                (None, None) => {}
                (None, Some(_)) => self.obj_mut(id)?.queued = None,
                (Some(core), Some((at, _))) if core == at => {}
                (Some(core), _) => {
                    let turn = self.turn;
                    self.turn = turn.checked_add(1).ok_or(Error::Internal)?;
                    self.obj_mut(id)?.queued = Some((core, turn));
                    gained |= 1u64.checked_shl(u32::from(core)).unwrap_or(0);
                }
            }
        }
        Ok(gained)
    }

    /// The thread that runs next on `core`, if any is ready: the one
    /// that has been in that core's queue longest.
    #[must_use]
    pub fn head_of(&self, core: u8) -> Option<ObjId> {
        (0..OBJS)
            .filter_map(|i| u16::try_from(i).ok().map(ObjId))
            .filter_map(|id| match self.objs.get(usize::from(id.0))?.queued {
                Some((at, turn)) if at == core => Some((turn, id.0)),
                _ => None,
            })
            .min()
            .map(|(_, id)| ObjId(id))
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
        Ok(self.obj_mut(thread)?.answer.take())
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
