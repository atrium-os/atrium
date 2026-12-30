//! Threads and their time: waits, levels, budgets, reserves, pairs and
//! lent time.

use columen_abi::ObjectType;

use super::{add, must, Check, Rule, Swept};
use crate::handle::Header;
use crate::kernel::Kernel;
use crate::layout::{sched, thread};
use crate::lend::MAX_LEND_DEPTH;
use crate::mem::Mem;
use crate::object::Waiting;

impl<M: Mem> Kernel<M> {
    pub(super) fn sweep_thread(&self, t: Header, swept: &mut Swept) -> Check {
        let wait = t.wait(&self.mem, self.keys)?;
        let time = t.sched(&self.mem, self.keys)?;
        let listens = t.listens(&self.mem, self.keys)?;
        let live = t.caps(&self.mem)? != 0 && !t.is_dying(&self.mem)?;
        let queued = t.ready_on(&self.mem)?;
        let timed = thread::TIMED.get(self.thread_load(t, thread::TIMER)?) != 0;
        if !live {
            // One that nothing names, or that is being destroyed, is a
            // thread no longer.
            let still = wait.is_some() || time.is_some() || listens.is_some() || queued.is_some();
            return must(!still && !timed, Rule::Wait, t.at());
        }
        let started = t.is_started(&self.mem)?;
        // Its slot names it back, or this is no revoke.
        let revoking = t.revoking(&self.mem, self.keys)?;
        if let Some(wait) = wait {
            add(&mut swept.waiting, 1);
            must(started && revoking.is_none(), Rule::Wait, t.at())?;
            self.sweep_wait(t, wait)?;
        }
        let receives = matches!(wait, Some(Waiting::Receiving(..)));
        must(
            listens.is_none() || (receives && listens == self.bound_of(t)?),
            Rule::Wait,
            t.at(),
        )?;
        // A fault's report has no end of its own.
        let fault = thread::FAULT_WAIT.get(self.thread_load(t, thread::FAULTS)?) != 0;
        let asks = matches!(wait, Some(Waiting::Calling(_) | Waiting::Answering(_)));
        must(!fault || (asks && !timed), Rule::Wait, t.at())?;
        must(!timed || wait.is_some(), Rule::Timer, t.at())?;
        if timed {
            add(&mut swept.timed, 1);
            self.sweep_timed(t, self.timer_core(t)?)?;
        }
        let queues = matches!(wait, Some(Waiting::Calling(_) | Waiting::Receiving(..)));
        self.sweep_blank_thread(t, timed, (queues, queued.is_some()))?;
        let (_, most) = self.priority_of(t)?;
        let from = match self.ranks_by(t)? {
            Some(s) => self.priority_of(s)?.1,
            None => 0,
        };
        // Turns are counted for a caller while it waits; then they go
        // with its time.
        let answered = matches!(wait, Some(Waiting::Answering(_)));
        must(
            most == from && (answered || self.turns_lent(t)? == 0),
            Rule::Level,
            t.at(),
        )?;
        // It goes on with a call that was cut on its reserve, until it
        // waits to receive the next (kernel spec §6.2e).
        let stamp = self.thread_load(t, thread::CUT_FOR.saturating_add(1))?;
        let goes_on = self.cut_for(t)?.is_some();
        must(goes_on || stamp == 0, Rule::Pair, t.at())?;
        let may = !receives && t.reserve(&self.mem, self.keys)?.is_some();
        must(!goes_on || may, Rule::Pair, t.at())?;
        // With a reserve it is never left with no time and no wait,
        // and it does not wait to receive on it (kernel spec §6.2b).
        if t.reserve(&self.mem, self.keys)?.is_some() {
            must(
                (time.is_some() || wait.is_some()) && !(receives && self.on_reserve(t)?),
                Rule::Pair,
                t.at(),
            )?;
        }
        self.sweep_ready(t, queued, swept)
    }

    /// A thread's time: the words of its budget, who has it, its other
    /// one, and how it was lent.
    pub(super) fn sweep_sched(&self, s: Header, swept: &mut Swept) -> Check {
        let time = s.has_time(&self.mem)?;
        let bound = s.sched(&self.mem, self.keys)?;
        let slice = self.slice_of(s)?;
        let left = self.sched_load(s, sched::LEFT)?;
        let owes = self.sched_load(s, sched::OWES)?;
        let whole = self.sched_load(s, sched::WHOLE)?;
        let rests = self.rests(s)?;
        let timed = self.sched_flag(s, sched::TIMED)?;
        let runs = self.sched_flag(s, sched::PERIOD_RUNS)?;
        let named = s.caps(&self.mem)? != 0;
        self.priority_of(s)?;
        must(
            match slice {
                Some((budget, period)) => {
                    time == (budget != 0) && budget <= period && left <= whole && whole <= period
                }
                None => {
                    let set =
                        self.sched_load(s, sched::BUDGET)? | self.sched_load(s, sched::PERIOD)?;
                    left == 0 && owes == 0 && whole == 0 && set == 0 && !runs
                }
            },
            Rule::Budget,
            s.at(),
        )?;
        // What is owed, and what nobody owes, was run on it.
        let forgiven = sched::FORGIVEN.get(self.sched_load(s, sched::DEPTH)?);
        let ran = self.sched_load(s, sched::RAN)?;
        must(owes.saturating_add(forgiven) <= ran, Rule::Budget, s.at())?;
        // Only a budget pays for calls cut from it, and owes at all.
        let pays = time && slice.is_some();
        must(
            pays || (owes == 0 && self.cut_left(s)? == 0),
            Rule::Budget,
            s.at(),
        )?;
        let out = time && slice.is_some() && left == 0;
        must(!timed || (out && runs && !rests), Rule::Timer, s.at())?;
        // Out of time it is on its core's timer until its period ends.
        must(timed || !out || rests || !named, Rule::Budget, s.at())?;
        if timed {
            add(&mut swept.timed, 1);
            self.sweep_timed(s, s.sched_core(&self.mem)?)?;
        }
        self.sweep_blank_sched(s, timed)?;
        must(named || bound.is_none(), Rule::Pair, s.at())?;
        let lent = s.lent(&self.mem, self.keys)?;
        if let Some(t) = s.reserve(&self.mem, self.keys)? {
            must(
                time && lent.is_none() && bound.is_none_or(|b| b == t),
                Rule::Pair,
                s.at(),
            )?;
        }
        match self.second_of(s)? {
            None => must(
                !rests && !self.sched_flag(s, sched::FIRST)?,
                Rule::Pair,
                s.at(),
            )?,
            Some((other, first, current)) => {
                let back = self.second_of(other)?;
                must(
                    back.is_some_and(|(b, f, c)| b == s && f != first && c != current)
                        && s.sched_core(&self.mem)? == other.sched_core(&self.mem)?
                        && s.number(&self.mem)? == other.number(&self.mem)?
                        && time
                        && named
                        && (current || (bound.is_none() && lent.is_none())),
                    Rule::Pair,
                    s.at(),
                )?;
            }
        }
        // As long as its depth says, and each Reply object on the way
        // names it and holds the caller that lent it on.
        let mut at = lent;
        for _ in 0..s.lent_depth(&self.mem)? {
            let Some(r) = at else {
                return must(false, Rule::Lent, s.at());
            };
            let held = r.held(&self.mem, self.keys)?;
            let answers = match held {
                Some(t) => t.wait(&self.mem, self.keys)? == Some(Waiting::Answering(r)),
                None => false,
            };
            must(
                answers && r.lent(&self.mem, self.keys)? == Some(s),
                Rule::Lent,
                r.at(),
            )?;
            at = r.lent_outer(&self.mem, self.keys)?;
        }
        must(
            at.is_none() && s.lent_depth(&self.mem)? <= MAX_LEND_DEPTH,
            Rule::Lent,
            s.at(),
        )
    }

    /// A Reply object names the thread that took its caller for as
    /// long as it holds a caller, and lent time only then.
    pub(super) fn sweep_reply(&self, r: Header) -> Check {
        let held = r.held(&self.mem, self.keys)?;
        let caller = match held {
            Some(t) => t.wait(&self.mem, self.keys)? == Some(Waiting::Answering(r)),
            None => false,
        };
        must(
            r.taker(&self.mem)?.is_some() == caller && (held.is_none() || r.caps(&self.mem)? != 0),
            Rule::Wait,
            r.at(),
        )?;
        if let Some((_, born)) = r.taker(&self.mem)? {
            must(born < self.clock(), Rule::Stamp, r.at())?;
        }
        // One caller at a time: only the one it holds has no answer yet.
        let answered = r.counted(&self.mem, true)?;
        must(answered <= r.counted(&self.mem, false)?, Rule::Wait, r.at())?;
        let Some(s) = r.lent(&self.mem, self.keys)? else {
            return must(
                r.lent_outer(&self.mem, self.keys)?.is_none(),
                Rule::Lent,
                r.at(),
            );
        };
        // It is on that context's way.
        let mut at = s.lent(&self.mem, self.keys)?;
        for _ in 0..MAX_LEND_DEPTH {
            match at {
                Some(on) if on != r => at = on.lent_outer(&self.mem, self.keys)?,
                _ => break,
            }
        }
        must(at == Some(r), Rule::Lent, r.at())
    }

    /// Nobody waits at a notification that has bits, and the one it
    /// holds waits there or listens to it.
    pub(super) fn sweep_notification(&self, n: Header) -> Check {
        let waiter = n.waiter(&self.mem, self.keys)?;
        let bits = n.signalled(&self.mem)?;
        must(
            (waiter.is_none() || bits == 0)
                && (n.caps(&self.mem)? != 0 || (waiter.is_none() && bits == 0)),
            Rule::Wait,
            n.at(),
        )
    }

    /// A thread that can run and that no core runs is in the queue of
    /// the core its time is on, and no other is in any; beside it is
    /// a thread that says so too.
    fn sweep_ready(&self, t: Header, queued: Option<u32>, swept: &mut Swept) -> Check {
        if self.queues() {
            let mut due = None;
            if let Some(s) = self.runs_on(t)? {
                if !self.runs_somewhere(self.stamped(t)?)? {
                    due = Some(s.sched_core(&self.mem)?);
                }
            }
            must(queued == due, Rule::Ready, t.at())?;
        }
        if queued.is_none() {
            return Ok(());
        }
        add(&mut swept.ready, 1);
        for after in [false, true] {
            if let Some(n) = t.queued_beside(&self.mem, self.keys, after)? {
                must(
                    n.kind(&self.mem)? == ObjectType::Thread
                        && n.queued_beside(&self.mem, self.keys, !after)? == Some(t)
                        && n.ready_on(&self.mem)? == queued
                        && self.level_of(n)? == self.level_of(t)?,
                    Rule::Ready,
                    t.at(),
                )?;
            }
        }
        Ok(())
    }
}
