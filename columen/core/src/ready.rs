//! The queues of threads that are ready to run (design §4d, note S-1).
//!
//! Each core has a queue for each level, first in first out, linked
//! through the threads; the head of the highest that is not empty runs
//! next (kernel spec §8.3). A thread's core is the core of its SchedContext. The rule
//! the rest of the kernel keeps: **a thread that can run is running
//! or in exactly its core's queue, and a thread in a queue can run
//! and is not running.** Whatever changes one of the things
//! [`Kernel::can_run`] reads, or which core runs what, calls
//! [`Kernel::requeue`] for that thread, in the order in which it
//! happened: that is the order in which threads join.
//!
//! No policy is here: nothing is weighed, nothing is taken from
//! another core's queue, and who has which level is its holders' to
//! say (`rank`).

use columen_abi::{Error, ObjectType};

use crate::cores::{Hardware, Run};
use crate::handle::Header;
use crate::kernel::{Kernel, SlotName, Stop};
use crate::layout::{core_block as cb, sched, thread};
use crate::mem::{within, Fault, Mem, Phys};
use crate::rank::MOST_LEVEL;
use crate::wait::Answered;

/// How many threads one look at a queue passes over for a turn they
/// owe. If all of a level owe one and are no more than this, they give
/// them up alike and one runs; of a longer queue the core looks on
/// after letting the lock go.
pub const MOST_PASSED: usize = 8;

/// How many threads with nowhere to run one look at a queue stops:
/// each is work under the kernel's lock that a program can line up
/// (review finding C-S1-3). The core looks again after letting the
/// lock go.
pub const MOST_STOOD_DOWN: u8 = 2;

impl<M: Mem> Kernel<M> {
    /// Whether the queues are kept: there are cores, and this kernel
    /// was not built to be handed its threads by a test.
    pub(crate) fn queues(&self) -> bool {
        #[cfg(any(test, feature = "free-dispatch"))]
        if self.free {
            return false;
        }
        self.cores.is_some()
    }

    pub(crate) fn bit(core: u32) -> Result<u64, Fault> {
        1u64.checked_shl(core)
            .ok_or(Fault::BadAddress(u64::from(core)))
    }

    pub(crate) fn runs_somewhere(&self, thread: (u64, u64)) -> Result<bool, Fault> {
        for core in self.telling() {
            let block = self.block(core)?;
            if self.run_thread(block)? == Some(thread) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Which word of a core's block names the first thread of the
    /// queue of this level, or the last.
    fn ready_word(block: Phys, level: u8, last: bool) -> Result<u64, Fault> {
        let levels = u64::from(MOST_LEVEL).saturating_add(1);
        within(u64::from(level), levels)
            .ok_or(Fault::Corrupt(block))?
            .checked_mul(2)
            .and_then(|n| n.checked_add(cb::READY_ENDS))
            .and_then(|n| n.checked_add(u64::from(last)))
            .ok_or(Fault::Corrupt(block))
    }

    /// The first thread of a core's queue of this level, or the last.
    pub(crate) fn ready_end(
        &self,
        block: Phys,
        core: u32,
        level: u8,
        last: bool,
    ) -> Result<Option<Header>, Fault> {
        let raw = self.block_word(block, Self::ready_word(block, level, last)?)?;
        if raw == 0 {
            return Ok(None);
        }
        let t = Header::from_link(&self.mem, self.keys, raw)?;
        // Both ends say so: the thread names this core's queue.
        if t.ready_on(&self.mem)? != Some(core) || self.level_of(t)? != level {
            return Err(Fault::Corrupt(block));
        }
        Ok(Some(t))
    }

    /// The first ready thread of the highest level at which the core
    /// has any, of the levels in `among` (a bit each).
    fn ready_highest(&self, block: Phys, core: u32, among: u64) -> Result<Option<Header>, Fault> {
        let Some(level) = (self.block_word(block, cb::READY_LEVELS)? & among).checked_ilog2()
        else {
            return Ok(None);
        };
        let level = u8::try_from(level).map_err(|_| Fault::Corrupt(block))?;
        // A level that is marked has a thread.
        self.ready_end(block, core, level, false)?
            .map(Some)
            .ok_or(Fault::Corrupt(block))
    }

    /// The first of a core's ready threads in the order in which they
    /// are to run, if any is ready: the highest level first, and
    /// within a level in the order in which they joined.
    ///
    /// # Errors
    /// A fault if there is no such core or a link does not verify.
    pub fn ready_head(&self, core: u32) -> Result<Option<Header>, Fault> {
        let block = self.block(core)?;
        self.ready_highest(block, core, u64::MAX)
    }

    /// The ready thread behind this one in that order.
    ///
    /// # Errors
    /// A fault if a link does not verify.
    pub fn ready_after(&self, thread: Header) -> Result<Option<Header>, Fault> {
        let Some(core) = thread.ready_on(&self.mem)? else {
            return Ok(None);
        };
        let level = self.level_of(thread)?;
        if let Some(n) = thread.queued_beside(&self.mem, self.keys, true)? {
            if n.ready_on(&self.mem)? != Some(core) || self.level_of(n)? != level {
                return Err(Fault::Corrupt(thread.at()));
            }
            return Ok(Some(n));
        }
        let below = Self::bit(u32::from(level))?.saturating_sub(1);
        self.ready_highest(self.block(core)?, core, below)
    }

    /// Whether the registers of the thread are loaded on another
    /// core than this one.
    pub(crate) fn registers_elsewhere(&self, core: u32, t: Header) -> Result<bool, Fault> {
        let me = self.stamped(t)?;
        for other in self.telling() {
            if other != core && self.registers_of(self.block(other)?)? == Some(me) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The thread the core takes next: the first of its ready
    /// threads, passing over those whose registers are still on the
    /// core they last ran on, which tells this one when it has saved
    /// them. They keep their places. A core has one thread's
    /// registers at most, so no more are passed over than there are
    /// other cores.
    fn ready_next(&self, core: u32) -> Result<Option<Header>, Fault> {
        let mut at = self.ready_head(core)?;
        for _ in self.telling() {
            match at {
                Some(t) if self.registers_elsewhere(core, t)? => at = self.ready_after(t)?,
                _ => return Ok(at),
            }
        }
        match at {
            Some(t) => Err(Fault::Corrupt(t.at())),
            None => Ok(None),
        }
    }

    /// Whether the core runs a thread of a lower level than the one
    /// it would take next.
    pub(crate) fn outranked(&self, core: u32, block: Phys) -> Result<bool, Fault> {
        let Some(r) = self.run_of(block)? else {
            return Ok(false);
        };
        let t = Header::lookup(&self.mem, self.keys, r.thread.0, r.thread.1)?
            .ok_or(Fault::Corrupt(block))?;
        let level = self.level_of(t)?;
        // Most often no higher level has any, and no thread is read.
        let above = self
            .block_word(block, cb::READY_LEVELS)?
            .checked_shr(u32::from(level))
            .ok_or(Fault::Corrupt(block))?
            > 1;
        if !above {
            return Ok(false);
        }
        match self.ready_next(core)? {
            Some(next) => Ok(self.level_of(next)? > level),
            None => Ok(false),
        }
    }

    /// Whether a core has set its idle word.
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn is_idle(&self, core: u32) -> Result<bool, Fault> {
        let block = self.block(core)?;
        Ok(self.block_word(block, cb::IDLE)? != 0)
    }

    /// The thread joins the queue of its level on the core: at the
    /// front if it goes on with the turn of that core, and at the
    /// tail otherwise.
    /// One that owes turns of its level joins at the tail too. That is
    /// the first of them, and it is given up when the thread comes to
    /// the front, not here: one that leaves the queue before that
    /// owes it still ([`Kernel::whose_turn`]).
    fn ready_join(&mut self, core: u32, t: Header) -> Result<(), Fault> {
        let owed = self.turns_owed(t)?;
        let front = match self.turn {
            Some((of, on)) => owed == 0 && of == core && self.has_of(t, on)?,
            None => false,
        };
        self.ready_insert(core, t, front)
    }

    /// How many turns of its level the thread has yet to give up: it is
    /// its time that owes them, so whoever has that time gives them
    /// up, and stopping the thread or taking the time from it ends none
    /// (review finding C-SC-20).
    ///
    /// # Errors
    /// `Corrupt` if it is no thread; `NoMemory`.
    pub fn turns_owed(&self, t: Header) -> Result<u8, Fault> {
        match t.sched(&self.mem, self.keys)? {
            Some(s) => self.time_owes(s),
            None => Ok(0),
        }
    }

    fn set_turns_owed(&mut self, t: Header, owed: u8) -> Result<(), Fault> {
        match t.sched(&self.mem, self.keys)? {
            Some(s) => self.set_time_owes(s, owed),
            None => Ok(()),
        }
    }

    /// The same of a SchedContext.
    ///
    /// # Errors
    /// `Corrupt` if it is no SchedContext; `NoMemory`.
    pub fn time_owes(&self, s: Header) -> Result<u8, Fault> {
        let owed = sched::TURNS_OWED.get(self.sched_load(s, sched::TIMER)?);
        u8::try_from(owed).map_err(|_| Fault::Corrupt(s.at()))
    }

    pub(crate) fn set_time_owes(&mut self, s: Header, owed: u8) -> Result<(), Fault> {
        let word = self.sched_load(s, sched::TIMER)?;
        let word = sched::TURNS_OWED
            .set(word, u64::from(owed))
            .ok_or(Fault::Corrupt(s.at()))?;
        self.sched_store(s, sched::TIMER, word)
    }

    /// How many turns of the caller's level the time it lent will owe
    /// when it comes back.
    ///
    /// # Errors
    /// `Corrupt` if it is no thread; `NoMemory`.
    pub fn turns_lent(&self, t: Header) -> Result<u8, Fault> {
        let owed = thread::TURNS_OWED.get(self.thread_load(t, thread::RANK)?);
        u8::try_from(owed).map_err(|_| Fault::Corrupt(t.at()))
    }

    pub(crate) fn set_turns_lent(&mut self, t: Header, owed: u8) -> Result<(), Fault> {
        let word = self.thread_load(t, thread::RANK)?;
        let word = thread::TURNS_OWED
            .set(word, u64::from(owed))
            .ok_or(Fault::Corrupt(t.at()))?;
        self.thread_store(t, thread::RANK, word)
    }

    /// Whether a thread of this level was ready on the core when the
    /// step began, for the core whose step it is; for another core,
    /// whether one is now.
    pub(crate) fn waited_at(&self, core: u32, level: u8) -> Result<bool, Fault> {
        let levels = match self.waited {
            Some((of, levels)) if of == core => levels,
            _ => self.block_word(self.block(core)?, cb::READY_LEVELS)?,
        };
        Ok(levels & Self::bit(u32::from(level))? != 0)
    }

    /// The thread gives up this many of the turns it owes. They are
    /// its level's: who waits with the same time further back at the same level
    /// does not give them up as well.
    fn gives_up_turns(&mut self, t: Header, turns: u8) -> Result<(), Fault> {
        let left = self.turns_owed(t)?.saturating_sub(turns);
        self.set_turns_owed(t, left)?;
        let level = self.level_of(t)?;
        let Some(s) = t.sched(&self.mem, self.keys)? else {
            return Ok(());
        };
        self.each_lender(s, |k, caller| {
            let lent = k.turns_lent(caller)?;
            if lent == 0 || k.level_of(caller)? != level {
                return Ok(());
            }
            k.set_turns_lent(caller, lent.saturating_sub(turns))
        })
    }

    /// Which thread of the level of `first` the core runs, `first` being
    /// the one it would take next. Who owes a turn joined the queue at the
    /// tail, so coming to the front has given one up; if it owes
    /// more it goes behind the others again. If all of
    /// them owe more, all give up as many as the one that owes the
    /// least: that is what going round would come to. Those whose
    /// registers are on another core keep their places and are not
    /// counted. `None` after [`MOST_PASSED`] with more behind them: the
    /// core looks on.
    fn whose_turn(&mut self, core: u32, first: Header) -> Result<Option<Header>, Fault> {
        let owed = self.turns_owed(first)?;
        if owed == 0 {
            return Ok(Some(first));
        }
        let mut there: [Option<Header>; MOST_PASSED] = [None; MOST_PASSED];
        let room = self.room_to_pass();
        let (mut n, mut least) = (0usize, u8::MAX);
        let mut at = Some(first);
        // No more are passed by for their registers than there are cores.
        for _ in 0..MOST_PASSED.saturating_add(65) {
            let Some(t) = at else { break };
            if !self.registers_elsewhere(core, t)? {
                // One more than there is room for: a long queue.
                let Some(place) = there.iter_mut().take(room).nth(n) else {
                    least = 0;
                    break;
                };
                *place = Some(t);
                n = n.saturating_add(1);
                least = least.min(self.turns_owed(t)?.saturating_sub(1));
                if least == 0 {
                    break;
                }
            }
            at = t.queued_beside(&self.mem, self.keys, true)?;
        }
        if least != 0 {
            for t in there.into_iter().flatten() {
                self.gives_up_turns(t, least)?;
            }
        }
        for t in there.into_iter().flatten() {
            if self.turns_owed(t)? != 0 {
                self.gives_up_turns(t, 1)?;
            }
            if self.turns_owed(t)? == 0 {
                return Ok(Some(t));
            }
            self.ready_remove(core, t)?;
            self.ready_insert(core, t, false)?;
        }
        Ok(None)
    }

    /// [`MOST_PASSED`], or fewer where a test asked for that.
    fn room_to_pass(&self) -> usize {
        #[cfg(any(test, feature = "free-dispatch"))]
        return self.passes;
        #[cfg(not(any(test, feature = "free-dispatch")))]
        MOST_PASSED
    }

    /// From now on one look passes over no more than this many, of at
    /// most [`MOST_PASSED`]: for a comparison in which few threads are
    /// to be a long queue.
    #[cfg(any(test, feature = "free-dispatch"))]
    pub fn pass_over(&mut self, most: usize) {
        self.passes = most;
    }

    fn ready_insert(&mut self, core: u32, t: Header, front: bool) -> Result<(), Fault> {
        let block = self.block(core)?;
        let level = self.level_of(t)?;
        let raw = t.at().raw();
        match self.ready_end(block, core, level, !front)? {
            None => {
                self.set_block_word(block, Self::ready_word(block, level, front)?, raw)?;
                let levels = self.block_word(block, cb::READY_LEVELS)?;
                let levels = levels | Self::bit(u32::from(level))?;
                self.set_block_word(block, cb::READY_LEVELS, levels)?;
            }
            Some(end) => {
                end.set_queued_beside(&mut self.mem, !front, Some(t))?;
                t.set_queued_beside(&mut self.mem, front, Some(end))?;
            }
        }
        self.set_block_word(block, Self::ready_word(block, level, !front)?, raw)?;
        t.set_ready_on(&mut self.mem, Some(core))?;
        self.thread_store(t, thread::JOINED, self.entry)?;
        let n = self
            .joined
            .get_mut(usize::try_from(core).map_err(|_| Fault::Corrupt(block))?)
            .ok_or(Fault::Corrupt(block))?;
        *n = n.checked_add(1).ok_or(Fault::Corrupt(block))?;
        self.gained |= Self::bit(core)?;
        Ok(())
    }

    fn ready_remove(&mut self, core: u32, t: Header) -> Result<(), Fault> {
        let block = self.block(core)?;
        let level = self.level_of(t)?;
        let before = t.queued_beside(&self.mem, self.keys, false)?;
        let after = t.queued_beside(&self.mem, self.keys, true)?;
        let raw = |t: Option<Header>| t.map_or(0, |t| t.at().raw());
        match before {
            Some(b) => b.set_queued_beside(&mut self.mem, true, after)?,
            None => {
                self.set_block_word(block, Self::ready_word(block, level, false)?, raw(after))?
            }
        }
        match after {
            Some(a) => a.set_queued_beside(&mut self.mem, false, before)?,
            None => {
                self.set_block_word(block, Self::ready_word(block, level, true)?, raw(before))?
            }
        }
        if before.is_none() && after.is_none() {
            let levels = self.block_word(block, cb::READY_LEVELS)?;
            let levels = levels & !Self::bit(u32::from(level))?;
            self.set_block_word(block, cb::READY_LEVELS, levels)?;
        }
        t.set_queued_beside(&mut self.mem, false, None)?;
        t.set_queued_beside(&mut self.mem, true, None)?;
        t.set_ready_on(&mut self.mem, None)
    }

    /// A step of the core begins: whoever has the time the core runs
    /// on when the step ends goes on with its turn.
    pub(crate) fn turn_begins(&mut self, core: u32, block: Phys) -> Result<(), Fault> {
        if self.queues() {
            let on = self.run_of(block)?.and_then(|r| r.sched);
            self.turn = on.map(|on| (core, on));
            self.waited = Some((core, self.block_word(block, cb::READY_LEVELS)?));
        }
        Ok(())
    }

    /// The budget the core ran on has ended, and the turn with it:
    /// the thread that has that time by now, if it joined a queue in
    /// this step, joins it behind whatever else did.
    pub(crate) fn turn_ended(&mut self, on: (u64, u64)) -> Result<(), Fault> {
        if !self.queues() {
            return Ok(());
        }
        let Some(s) = Header::lookup(&self.mem, self.keys, on.0, on.1)? else {
            return Ok(());
        };
        // Of a pair, whichever is current now.
        let s = match s.second(&self.mem, self.keys)? {
            Some(other) if self.rests(s)? => other,
            _ => s,
        };
        let Some(t) = s.sched(&self.mem, self.keys)? else {
            return Ok(());
        };
        match t.ready_on(&self.mem)? {
            Some(core) if self.thread_load(t, thread::JOINED)? == self.entry => {
                self.ready_remove(core, t)?;
                self.ready_insert(core, t, false)
            }
            _ => Ok(()),
        }
    }

    /// One thread fewer joined the core's queues in this step than
    /// was counted. Returns whether none did.
    fn unjoined(&mut self, core: u32) -> Result<bool, Fault> {
        let n = usize::try_from(core)
            .ok()
            .and_then(|c| self.joined.get_mut(c))
            .ok_or(Fault::BadAddress(u64::from(core)))?;
        *n = n.saturating_sub(1);
        Ok(*n == 0)
    }

    /// The thread is of this level from now on: one in a queue of
    /// ready threads goes to the tail of the new level's, one that
    /// waits at an endpoint to its place in that queue, and a core that runs it looks
    /// whether another is above it now.
    pub(crate) fn set_level(&mut self, t: Header, level: u8) -> Result<(), Fault> {
        if self.level_of(t)? == level {
            return Ok(());
        }
        let queued = if self.queues() {
            t.ready_on(&self.mem)?
        } else {
            None
        };
        if let Some(core) = queued {
            self.ready_remove(core, t)?;
            // One that joined in this very step has joined once.
            if self.thread_load(t, thread::JOINED)? == self.entry {
                self.unjoined(core)?;
            }
        }
        let waits = self.unline(t)?;
        let word = self.thread_load(t, thread::RANK)?;
        let word = thread::LEVEL
            .set(word, u64::from(level))
            .ok_or(Fault::Corrupt(t.at()))?;
        self.thread_store(t, thread::RANK, word)?;
        if let Some((endpoint, receivers)) = waits {
            self.line_up(endpoint, t, receivers)?;
        }
        match queued {
            Some(core) => self.ready_join(core, t),
            None => self.runner_lowered(t),
        }
    }

    /// A core that runs the thread has it looked at whether one in
    /// its queue is above it now.
    fn runner_lowered(&mut self, t: Header) -> Result<(), Fault> {
        if !self.queues() {
            return Ok(());
        }
        let me = self.stamped(t)?;
        for core in self.telling() {
            if self
                .run_of(self.block(core)?)?
                .is_some_and(|r| r.thread == me)
            {
                self.lowered |= Self::bit(core)?;
            }
        }
        Ok(())
    }

    /// The thread is going: it is in no queue from here on, whatever
    /// its words still say.
    pub(crate) fn unready(&mut self, t: Header) -> Result<(), Fault> {
        if !self.queues() || t.kind(&self.mem)? != ObjectType::Thread {
            return Ok(());
        }
        match t.ready_on(&self.mem)? {
            Some(core) => self.ready_remove(core, t),
            None => Ok(()),
        }
    }

    /// Something the thread's readiness is read from has changed, or
    /// a core began or stopped running it: it joins its core's queue
    /// of its level if it can run and no core runs it (at the tail,
    /// or at the front if it goes on with the turn of the core whose
    /// step this is), leaves the queue it is in if it cannot or its
    /// core is another now, and stays where it is otherwise. It may
    /// give the thread its reserve, and never changes which of a pair
    /// is current: who has read that may go on by it.
    pub(crate) fn requeue(&mut self, t: Header) -> Result<(), Fault> {
        if t.kind(&self.mem)? != ObjectType::Thread {
            return Ok(());
        }
        // Left with no time and no wait, it goes on on its reserve.
        self.reserve_fits(t)?;
        // The core its time is on may be another now: a deadline of
        // its wait goes there with it.
        self.timer_follows(t)?;
        if !self.queues() {
            return Ok(());
        }
        let now = t.ready_on(&self.mem)?;
        let mut want = None;
        if let Some(s) = self.runs_on(t)? {
            if !self.runs_somewhere(self.stamped(t)?)? {
                want = Some(s.sched_core(&self.mem)?);
            }
        }
        if now == want {
            return Ok(());
        }
        match now {
            Some(core) => self.ready_remove(core, t)?,
            None => self.thread_store(t, thread::READY_AT, self.time)?,
        }
        if let Some(core) = want {
            self.ready_join(core, t)?;
        }
        Ok(())
    }

    /// The thread's budget has ended as its core counted, at the end
    /// of the step: it leaves the queue it is in. Had it joined that
    /// queue in this very step (the core stopped running it), it
    /// counts as never having joined: its budget ended while it ran,
    /// and the queue's core has nothing new to look at for it.
    pub(crate) fn out_of_time(&mut self, t: Header) -> Result<(), Fault> {
        let was = if self.queues() && t.kind(&self.mem)? == ObjectType::Thread {
            t.ready_on(&self.mem)?
        } else {
            None
        };
        let fresh = was.is_some() && self.thread_load(t, thread::JOINED)? == self.entry;
        self.requeue(t)?;
        // The same if it went to another queue: a lender whose time is
        // called back and taken in one step goes on on its reserve,
        // which may be another core's.
        let left = t.ready_on(&self.mem)? != was;
        if let (Some(core), true, true) = (was, fresh, left) {
            if self.unjoined(core)? {
                self.gained &= !Self::bit(core)?;
            }
        }
        Ok(())
    }

    /// A core stopped running the thread it ran.
    pub(crate) fn left_core(&mut self, thread: (u64, u64)) -> Result<(), Fault> {
        match self.thread_named(thread.0, thread.1)? {
            Some(t) => self.requeue(t),
            None => Ok(()),
        }
    }

    /// The registers of a thread have left `core`. If the thread is
    /// in another core's queue, that core could not run it until now
    /// and is to look again (review finding C-S1-2).
    pub(crate) fn registers_left(&mut self, core: u32, owner: (u64, u64)) -> Result<(), Fault> {
        if !self.queues() {
            return Ok(());
        }
        let Some(t) = self.thread_named(owner.0, owner.1)? else {
            return Ok(());
        };
        if let Some(home) = t.ready_on(&self.mem)? {
            if home != core {
                self.gained |= Self::bit(home)?;
            }
        }
        Ok(())
    }

    /// `SchedControl.Configure` with the core the time is on: as
    /// [`Kernel::configure_sched`], and the SchedContext's core is
    /// `core` from now on, whether time is put in or taken out. A
    /// thread bound to it that is in a queue moves to the new core's
    /// in the same step.
    ///
    /// # Errors
    /// As [`Kernel::configure_sched`]; `BadArgument` if there is no
    /// such core.
    pub fn configure_sched_on(
        &mut self,
        control: SlotName,
        sched: SlotName,
        time: bool,
        core: u32,
    ) -> Result<(), Stop> {
        self.written(control, ObjectType::SchedControl)?;
        let s = self.written(sched, ObjectType::SchedContext)?.object;
        if self.cores.is_none_or(|c| core >= u32::from(c.cores)) {
            return Err(Error::BadArgument.into());
        }
        self.time_stays(s, time)?;
        self.pair_stays(s, time, Some(core))?;
        let was = self.endless_of(s)?;
        s.set_sched_core(&mut self.mem, core)?;
        self.sched_time(s, time)?;
        Ok(self.endless_moved(s, was)?)
    }

    /// A core that runs nothing looks at its queues. The first thread
    /// whose registers are on no other core and that owes no turn runs. One with nowhere to run (no address space, or one
    /// with no top table) is stopped as `Suspend` stops one, and the
    /// next is looked at, [`MOST_STOOD_DOWN`] at most: then the core
    /// stays as it is and looks again. With nothing it can run the
    /// core lets go of the registers it has and sets its idle word.
    fn take<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<(), Fault> {
        let block = self.block(core)?;
        let mut stood_down = 0u8;
        while let Some(t) = self.ready_next(core)? {
            if stood_down >= MOST_STOOD_DOWN {
                return Ok(());
            }
            let Some(t) = self.whose_turn(core, t)? else {
                return Ok(());
            };
            let space = self.thread_space(t)?;
            let root = match space {
                Some(space) => space.top(&self.mem, self.keys)?,
                None => None,
            };
            let (Some(space), Some(root)) = (space, root) else {
                self.give_up(t)?;
                t.set_started(&mut self.mem, false)?;
                self.requeue(t)?;
                stood_down = stood_down.saturating_add(1);
                continue;
            };
            let me = self.stamped(t)?;
            let run = Run {
                thread: me,
                space: self.stamped(space)?,
                root: self.stamped(root)?,
                sched: self.bound_to(t)?,
            };
            self.set_run(block, run)?;
            // A period of its budget has started, if none ran, and the
            // core counts from now, by the words it reads here.
            if let Some(s) = t.sched(&self.mem, self.keys)? {
                self.begins(t, s)?;
                // Time that is lent: its lenders' deadlines are kept
                // on the core that runs the thread that has it, so
                // that the timer which ends a lender's call fires
                // where that thread runs (kernel spec §6.2a).
                self.lenders_follow(s, core)?;
            }
            let counted = self.counted(t)?;
            self.set_count(block, counted)?;
            self.counts_cut(block, me)?;
            self.set_block_word(block, cb::SINCE, self.time)?;
            // What the core waited for was another thread's call, or
            // this one's before it had this budget.
            if self.block_word(block, cb::WAITS_FROM)? != 0 {
                return Err(Fault::Corrupt(block));
            }
            self.set_block_word(block, cb::WAITED, 0)?;
            // A core counts before it takes (`settle`), and a count
            // leaves nothing left out: counts left out here would be
            // kept from the budget of the thread it takes (review
            // finding C-B-6).
            if self.block_word(block, cb::UNCOUNTED)? != 0 {
                return Err(Fault::Corrupt(block));
            }
            self.requeue(t)?;
            match self.registers_of(block)? {
                Some(before) if before != me => {
                    hw.unload_registers(&self.mem, core, self.thread_named(before.0, before.1)?);
                    hw.load_registers(&self.mem, core, t);
                    self.set_registers(block, Some(me))?;
                    self.registers_left(core, before)?;
                }
                Some(_) => {}
                None => {
                    hw.load_registers(&self.mem, core, t);
                    self.set_registers(block, Some(me))?;
                }
            }
            hw.load_root(&self.mem, core, Some((space, root)));
            return Ok(());
        }
        // An idle core holds no thread's registers.
        if let Some(owner) = self.registers_of(block)? {
            self.set_registers(block, None)?;
            hw.unload_registers(&self.mem, core, self.thread_named(owner.0, owner.1)?);
            self.registers_left(core, owner)?;
        }
        self.set_block_word(block, cb::IDLE, 1)
    }

    /// The end of everything a core does under the lock: if it has
    /// come to run nothing, waits for no record and has not set its
    /// idle word, it looks at its queue; and every core that has set
    /// its idle word and has something new to look at is told.
    pub(crate) fn settle<H: Hardware>(
        &mut self,
        actor: Option<u32>,
        hw: &mut H,
    ) -> Result<(), Fault> {
        if !self.queues() {
            return Ok(());
        }
        if let Some(core) = actor {
            let block = self.block(core)?;
            self.count(core, hw)?;
            // One of a higher level takes the core at once. The
            // thread that is put off has not ended its turn, and goes
            // on with it when the core is its level's again.
            if !self.has_record(block)? && self.outranked(core, block)? {
                self.turn_begins(core, block)?;
                if let Some(r) = self.run_of(block)? {
                    self.set_count(block, None)?;
                    self.stand_down(core, hw, r)?;
                }
            }
            if self.block_word(block, cb::IDLE)? == 0
                && self.run_of(block)?.is_none()
                && !self.has_record(block)?
            {
                self.take(core, hw)?;
            }
            // How the last wait of the thread the core runs ended
            // goes to its registers, which are this core's, and is
            // kept no longer: of a thread just taken from the queue,
            // and of one whose call did not have to wait.
            if let Some(r) = self.run_of(block)? {
                if let Some(t) = self.thread_named(r.thread.0, r.thread.1)? {
                    if let Some(answer) = t.answer(&self.mem)? {
                        t.set_answer(&mut self.mem, None)?;
                        // The words of a message come with it, read
                        // from the thread by the hardware layer.
                        hw.deliver(&self.mem, core, t, answer);
                        t.set_untold(&mut self.mem, Answered::Whole)?;
                        t.set_message(&mut self.mem, None)?;
                    }
                }
            }
        }
        let gained = self.gained;
        let lowered = self.lowered;
        self.gained = 0;
        self.lowered = 0;
        self.joined = [0; 64];
        self.turn = None;
        self.waited = None;
        self.entry = self.entry.checked_add(1).ok_or(Fault::BadAddress(0))?;
        let mut wake = 0u64;
        for core in self.telling() {
            let bit = Self::bit(core)?;
            if (gained | lowered) & bit == 0 {
                continue;
            }
            let block = self.block(core)?;
            // A core that waits in a call of its own looks when it
            // leaves it.
            if (gained & bit != 0 && self.block_word(block, cb::IDLE)? != 0)
                || (!self.has_record(block)? && self.outranked(core, block)?)
            {
                wake |= bit;
            }
        }
        if wake != 0 {
            hw.wake(wake);
        }
        self.set_timers(actor, hw)
    }

    /// The last step of everything a core does in the kernel, for a
    /// caller of [`Kernel::run_unsettled`] or
    /// [`Kernel::retire_unsettled`]: if the core has come to run
    /// nothing, waits for no record and has not set its idle word, it
    /// looks at its queue of ready threads; and every core that has
    /// set its idle word and has something new to look at is told.
    ///
    /// # Errors
    /// A fault if there is no such core or a link does not verify.
    pub fn settle_core<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<(), Fault> {
        let block = self.block(core)?;
        self.started(block)?;
        self.settle(Some(core), hw)
    }

    /// A core that runs nothing and has not set its idle word looks
    /// at its queue again: what it does after a look that stopped as
    /// many threads as one look may. Returns `false`, with nothing
    /// changed, for a core that runs a thread, waits or is idle.
    ///
    /// # Errors
    /// A fault if there is no such core or a link does not verify.
    pub fn look_again<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<bool, Fault> {
        let block = self.block(core)?;
        self.started(block)?;
        if !self.queues()
            || self.block_word(block, cb::IDLE)? != 0
            || self.run_of(block)?.is_some()
            || self.has_record(block)?
        {
            return Ok(false);
        }
        self.settle(Some(core), hw)?;
        Ok(true)
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]
mod tests {
    use super::MOST_PASSED;
    use crate::check::Keys;
    use crate::cores::{CoreMemory, Never};
    use crate::handle::Header;
    use crate::kernel::{Boot, Kernel, Progress, SlotName};
    use crate::mem::{ArrayMem, Phys};
    use columen_abi::ObjectType;

    /// One core, and as many threads of one level that are ready and
    /// owe this many turns, in this order.
    fn ready<const N: usize>(owed: [u8; N]) -> (Kernel<ArrayMem<21000>>, [Header; N]) {
        let at = |offset: u64| Phys::new(0x10_0000 + offset).unwrap();
        let boot = Boot {
            root_header: at(0x22000),
            root_body: at(0x20000),
            root_slot_bits: 6,
            untyped_header: at(0x22040),
            untyped_base: at(0),
            untyped_bits: 17,
            controls: None,
            sched_control: Some(at(0x22080)),
            devices: &[],
            cores: Some(CoreMemory {
                base: at(0x220c0),
                cores: 1,
                record_full: 2,
                vectors: 2,
            }),
            kernel_half: None,
            irq_control: None,
            io_ports: None,
            published: None,
            groups: None,
            owned: &[],
            more: &[],
        };
        let control = boot.sched_control_index();
        let mem = ArrayMem::new(at(0), 0);
        let (mut k, root) = Kernel::boot(mem, Keys::new(1, 2), boot).unwrap();
        let name = |index: u32| SlotName { cnode: root, index };
        let untyped = name(crate::kernel::BOOT_UNTYPED_INDEX);
        let (space, first) = (name(10), 11u32);
        k.retype(untyped, ObjectType::AddressSpace, 0, &[space])
            .unwrap();
        let table = name(9);
        k.retype(untyped, ObjectType::PageTable, 0, &[table])
            .unwrap();
        k.map_table(table, space, 0, 1).unwrap();
        // Threads first: they are large, and lie where their size divides.
        let n = u32::try_from(owed.len()).unwrap();
        for (kind, after) in [(ObjectType::Thread, 0), (ObjectType::SchedContext, 1)] {
            for i in 0..n {
                let dst = name(first + 2 * i + after);
                k.retype(untyped, kind, 0, &[dst]).unwrap();
            }
        }
        let threads = core::array::from_fn(|i| {
            let (turns, i) = (owed[i], u32::try_from(i).unwrap());
            let (t, s) = (name(first + 2 * i), name(first + 2 * i + 1));
            k.set_space(t, space).unwrap();
            let own = name(crate::kernel::ROOT_CNODE_INDEX);
            assert_eq!(k.set_root(t, own, 5), Ok(Progress::Done));
            k.bind_sched(t, s).unwrap();
            k.configure_sched(name(control), s, true).unwrap();
            let object = |k: &Kernel<_>, at| k.cap(k.slot(at).unwrap()).unwrap().unwrap().object;
            k.set_time_owes(object(&k, s), turns).unwrap();
            k.resume(t).unwrap();
            object(&k, t)
        });
        k.start_core(0).unwrap();
        (k, threads)
    }

    /// Looks once; who runs then, and what each owes.
    fn look<const N: usize>(
        k: &mut Kernel<ArrayMem<21000>>,
        threads: &[Header; N],
    ) -> (Option<usize>, [u8; N]) {
        assert_eq!(k.look_again(0, &mut Never), Ok(true));
        let on = k.thread_on(0).unwrap();
        let on = on.map(|on| threads.iter().position(|t| *t == on).unwrap());
        (on, threads.map(|t| k.turns_owed(t).unwrap()))
    }

    /// As many as one look passes over give up their turns alike in
    /// that look, and the first of those that owe the least runs.
    #[test]
    fn eight_that_owe_turns_give_them_up_in_one_look() {
        let owed = [9, 4, 255, 3, 3, 7, 5, 3];
        assert_eq!(owed.len(), MOST_PASSED);
        let (mut k, threads) = ready(owed);
        let ran = look(&mut k, &threads);
        // Those behind the one that runs have not come to the front.
        assert_eq!(ran, (Some(3), [6, 1, 252, 0, 1, 5, 3, 1]));
        assert_eq!(k.ready_head(0), Ok(Some(threads[4])));
    }

    /// With one more behind them the core passes over the first eight,
    /// and looks on, with the ninth in front.
    #[test]
    fn of_nine_that_owe_turns_the_first_eight_are_passed_and_the_core_looks_on() {
        let (mut k, threads) = ready([2; MOST_PASSED + 1]);
        let mut left = [1; MOST_PASSED + 1];
        left[MOST_PASSED] = 2;
        assert_eq!(look(&mut k, &threads), (None, left));
        assert_eq!(k.ready_head(0), Ok(Some(threads[MOST_PASSED])));
        assert_eq!(k.is_idle(0), Ok(false));
        let mut left = [1; MOST_PASSED + 1];
        left[0] = 0;
        assert_eq!(look(&mut k, &threads), (Some(0), left));
        // One of the nine that owes no more than the turn it gives up
        // by coming to the front runs in the first look.
        let (mut k, threads) = ready([2, 2, 2, 1, 2, 2, 2, 2, 2]);
        let left = [1, 1, 1, 0, 2, 2, 2, 2, 2];
        assert_eq!(look(&mut k, &threads), (Some(3), left));
    }

    /// Looking on ends: each look that runs nobody takes a turn from
    /// every thread it passes over, so there are no more than 255
    /// rounds of the queue, whatever its threads owe.
    #[test]
    fn a_core_that_looks_on_has_somebody_to_run_in_the_end() {
        const N: usize = 11;
        let mut most = 0;
        for seed in 0..40usize {
            let owes = |i: usize| match seed % 4 {
                0 => 255,
                1 => 255 - i % 2 * 200,
                _ => (1 + (seed + 7) * (i + 3) * 37 % 255).max(2),
            };
            let owed: [u8; N] = core::array::from_fn(|i| u8::try_from(owes(i)).unwrap());
            let (mut k, threads) = ready(owed);
            let sum = |owed: &[u8]| owed.iter().map(|o| usize::from(*o)).sum::<usize>();
            let mut left = sum(&owed);
            let mut looks = 1;
            let least = usize::from(*owed.iter().min().unwrap());
            loop {
                let (on, owed) = look(&mut k, &threads);
                if on.is_some() {
                    break;
                }
                assert_eq!(sum(&owed), left - MOST_PASSED, "{seed}: {owed:?}");
                left = sum(&owed);
                looks += 1;
            }
            assert!(
                looks <= (least * N).div_ceil(MOST_PASSED) + 1,
                "{looks}, {least}"
            );
            most = most.max(looks);
        }
        assert!(most > 255);
    }
}
