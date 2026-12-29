//! Time (kernel spec §8.1): the count the kernel was last told, the
//! deadlines of waits, and each core's timer.
//!
//! A wait with a deadline is in the tree of the core its thread's
//! time is on (for a thread that has lost its SchedContext, the core
//! that was on), ordered by deadline and then by the number of the
//! wait; the earliest is remembered beside the root. The tree is
//! [`crate::tree`]: a wait begun, ended or timed out costs a bounded
//! number of steps however many threads wait (review findings C-T-1
//! and C-T-4). A core leaves the kernel with its timer set for its
//! earliest deadline; a core whose earliest deadline a call of
//! another core made earlier is told ([`Hardware::retime`]).
//!
//! **Budgets (kernel spec §8.2).** A SchedContext may have a budget
//! and a period ([`Kernel::configure_budget`]). A core that takes a
//! thread remembers the SchedContext it read and counts from then;
//! whenever it is in the kernel, what the thread ran since it last
//! counted is taken from that context's budget, whatever the thread
//! is bound to by then. A thread whose budget has ended leaves the
//! core. A context whose budget ended before its period is out of
//! time: it is in its core's tree of deadlines beside the waits, by
//! the count at which its period ends, and the look that finds it
//! there fills it. A core's timer is set for the earliest of what
//! its tree holds and the end of the budget of the thread it runs.

use columen_abi::Error;

use crate::cores::Hardware;
use columen_abi::{ObjectType, Rights};

use crate::handle::Header;
use crate::kernel::{Kernel, SlotName, Stop};
use crate::layout::{core_block as cb, sched, thread};
use crate::mem::{Fault, Mem, Phys};
use crate::tree::{self, Links};

/// The deadline of a wait that has none.
pub const FOREVER: u64 = u64::MAX;

/// How many waits one look at a timer ends: each is work under the
/// kernel's lock that programs can line up. A timer that still stands
/// at a count that has passed fires again at once.
pub const MOST_EXPIRED: u8 = 2;

/// The longest period of a budget, in counts: a period's end is a
/// count that is reached.
pub const MOST_PERIOD: u64 = 1 << 62;

/// Where a node of a tree of deadlines keeps its words: a thread
/// (the deadline of its wait) or a SchedContext (the end of the
/// period it is out of time in). The words are laid out alike from
/// here on.
fn node_base<M: Mem>(k: &Kernel<M>, n: Header) -> Result<Phys, Fault> {
    match n.kind(&k.mem)? {
        ObjectType::Thread => n.thread_word(&k.mem, thread::UNTIL),
        ObjectType::SchedContext => n.sched_word(&k.mem, sched::UNTIL),
        _ => Err(Fault::Corrupt(n.at())),
    }
}

/// A node's word, named as a thread's.
fn node_load<M: Mem>(k: &Kernel<M>, n: Header, word: u64) -> Result<u64, Fault> {
    let corrupt = Fault::Corrupt(n.at());
    let at = word.checked_sub(thread::UNTIL).ok_or(corrupt)?;
    k.mem.load(node_base(k, n)?.word(at).ok_or(corrupt)?)
}

fn node_store<M: Mem>(k: &mut Kernel<M>, n: Header, word: u64, to: u64) -> Result<(), Fault> {
    let corrupt = Fault::Corrupt(n.at());
    let at = word.checked_sub(thread::UNTIL).ok_or(corrupt)?;
    let at = node_base(k, n)?.word(at).ok_or(corrupt)?;
    k.mem.store(at, to)
}

/// One core's tree of deadlines, in the words of the threads and
/// SchedContexts in it.
struct Timers<'a, M: Mem> {
    k: &'a mut Kernel<M>,
    block: Phys,
}

/// The thread or SchedContext a link word names.
fn linked<M: Mem>(k: &Kernel<M>, raw: u64) -> Result<Option<Header>, Fault> {
    if raw == 0 {
        return Ok(None);
    }
    let t = Header::from_link(&k.mem, k.keys, raw)?;
    node_base(k, t)?;
    Ok(Some(t))
}

fn raw(t: Option<Header>) -> u64 {
    t.map_or(0, |t| t.at().raw())
}

const fn side(right: bool) -> u64 {
    if right {
        thread::TIMER_RIGHT
    } else {
        thread::TIMER_LEFT
    }
}

impl<M: Mem> Links for Timers<'_, M> {
    type Node = Header;

    fn key(&self, n: Header) -> Result<(u64, u64), Fault> {
        Ok((
            node_load(self.k, n, thread::UNTIL)?,
            node_load(self.k, n, thread::UNTIL_NUMBER)?,
        ))
    }
    fn child(&self, n: Header, right: bool) -> Result<Option<Header>, Fault> {
        linked(self.k, node_load(self.k, n, side(right))?)
    }
    fn set_child(&mut self, n: Header, right: bool, to: Option<Header>) -> Result<(), Fault> {
        node_store(self.k, n, side(right), raw(to))
    }
    fn up(&self, n: Header) -> Result<Option<Header>, Fault> {
        linked(self.k, node_load(self.k, n, thread::TIMER_UP)?)
    }
    fn set_up(&mut self, n: Header, to: Option<Header>) -> Result<(), Fault> {
        node_store(self.k, n, thread::TIMER_UP, raw(to))
    }
    fn height(&self, n: Header) -> Result<u8, Fault> {
        let w = node_load(self.k, n, thread::TIMER)?;
        u8::try_from(thread::TIMER_HEIGHT.get(w)).map_err(|_| Fault::Corrupt(n.at()))
    }
    fn set_height(&mut self, n: Header, to: u8) -> Result<(), Fault> {
        let w = node_load(self.k, n, thread::TIMER)?;
        let w = thread::TIMER_HEIGHT
            .set(w, u64::from(to))
            .ok_or(Fault::Corrupt(n.at()))?;
        node_store(self.k, n, thread::TIMER, w)
    }
    fn root(&self) -> Result<Option<Header>, Fault> {
        linked(self.k, self.k.block_word(self.block, cb::TIMER_ROOT)?)
    }
    fn set_root(&mut self, to: Option<Header>) -> Result<(), Fault> {
        self.k.set_block_word(self.block, cb::TIMER_ROOT, raw(to))
    }
    fn broken(&self, at: Header) -> Fault {
        Fault::Corrupt(at.at())
    }
}

/// The part of its wait by which a timer's interrupt may come early
/// and be no sign of a wrong rate ([`Kernel::early_far`]).
pub const EARLY_PART: u64 = 1024;

/// A period's budget where `owed` was run too much before it: the
/// budget, what is left of it, and what is owed still. Where more
/// than half of it would go the period goes by, and the thread has
/// none: with a sliver of time it could lose its core again before it
/// did anything, and never do anything.
const fn repaid(budget: u64, owed: u64) -> (u64, u64, u64) {
    if owed > budget / 2 {
        (budget, 0, owed.saturating_sub(budget))
    } else {
        (budget, budget.saturating_sub(owed), 0)
    }
}

/// Of a budget, the part by which it is kept how much more reserves
/// may charge for calls cut from it: a whole budget is no more than
/// 2^16 of them.
const fn cut_unit(budget: u64) -> u64 {
    (budget >> 16).saturating_add(1)
}

impl<M: Mem> Kernel<M> {
    /// The count of the time counter the kernel was last told.
    #[must_use]
    pub const fn now(&self) -> u64 {
        self.time
    }

    /// The time counter stands at `to`: what the hardware layer read
    /// when the kernel was entered, with the kernel's lock held. Time
    /// does not go back: a count below the last one told (a core
    /// whose counter is behind another's) changes nothing, and is
    /// kept account of ([`Kernel::went_back`]).
    pub fn advance(&mut self, to: u64) {
        self.back = self.back.max(self.time.saturating_sub(to));
        self.time = self.time.max(to);
    }

    /// By how many counts at most the kernel was told a count below
    /// one it had been told before. Every count is read by a core
    /// that holds the kernel's lock, one after the other: on a
    /// machine whose counters are in step none lies below an
    /// earlier one, and one that does says that the core that read
    /// it is behind the one that read the earlier, by that much at
    /// least (review finding C-T-14: a step that appears after the
    /// processors started).
    #[must_use]
    pub const fn went_back(&self) -> u64 {
        self.back
    }

    /// The deadline of the wait the thread is in, if that has one.
    ///
    /// # Errors
    /// `Corrupt` if it is not a thread; `NotAnObject`, `NoMemory`.
    pub fn deadline_of(&self, t: Header) -> Result<Option<u64>, Fault> {
        let w = self.thread_load(t, thread::TIMER)?;
        if thread::TIMED.get(w) == 0 {
            return Ok(None);
        }
        self.thread_load(t, thread::UNTIL).map(Some)
    }

    /// The core whose timer a deadline of the thread's is on: the
    /// core its time is on, and for a thread bound to no SchedContext
    /// the core of the last one it had.
    ///
    /// # Errors
    /// `Corrupt` if it is not a thread or its links do not verify;
    /// `NotAnObject`, `NoMemory`.
    pub fn timer_core(&self, t: Header) -> Result<u32, Fault> {
        if let Some(s) = t.sched(&self.mem, self.keys)? {
            return s.sched_core(&self.mem);
        }
        let w = self.thread_load(t, thread::TIMER)?;
        u32::try_from(thread::LAST_CORE.get(w)).map_err(|_| Fault::Corrupt(t.at()))
    }

    /// The thread or SchedContext whose count is the earliest on the
    /// core's timer.
    fn timer_first(&self, core: u32) -> Result<Option<Header>, Fault> {
        linked(self, self.block_word(self.block(core)?, cb::TIMER_FIRST)?)
    }

    /// Where the core's timer stands: the earliest deadline on it,
    /// or the earliest count at which a SchedContext out of time on
    /// the core has its budget again.
    ///
    /// # Errors
    /// A fault if there is no such core or a link does not verify.
    pub fn timer_of(&self, core: u32) -> Result<Option<u64>, Fault> {
        match self.timer_first(core)? {
            Some(t) => node_load(self, t, thread::UNTIL).map(Some),
            None => Ok(None),
        }
    }

    /// What the core's timer was last set for, as the kernel keeps
    /// it; none for a timer that will not fire.
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn armed(&self, core: u32) -> Result<Option<u64>, Fault> {
        Ok(self
            .block_word(self.block(core)?, cb::ARMED)?
            .checked_sub(1))
    }

    /// How many interrupts of the core's timer came before every
    /// count the timer had been set for since it last fired.
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn early(&self, core: u32) -> Result<u64, Fault> {
        self.block_word(self.block(core)?, cb::EARLY)
    }

    /// By how many counts the earliest of them came before its
    /// count. A hypervisor's timer may come a little early; one that
    /// runs at another rate than the kernel was told comes early by
    /// a part of what it was set for.
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn early_by(&self, core: u32) -> Result<u64, Fault> {
        self.block_word(self.block(core)?, cb::EARLY_BY)
    }

    /// The same of those that came early by more than one part in
    /// [`EARLY_PART`] of what lay between the setting of the timer
    /// and its count: nought on a timer that runs at the rate the
    /// kernel was told, unless a hypervisor delivers one early, which
    /// is by a small amount whatever the wait.
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn early_far(&self, core: u32) -> Result<u64, Fault> {
        self.block_word(self.block(core)?, cb::EARLY_FAR)
    }

    /// By how many counts the latest was late of the waits and
    /// budgets the core's timer has ended: the kernel's time when it
    /// ended one, less the count it was to end at. What a core that
    /// was in the kernel, or had its interrupts off, or was not run
    /// by a hypervisor adds to a deadline shows here.
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn late_by(&self, core: u32) -> Result<u64, Fault> {
        self.block_word(self.block(core)?, cb::LATE_BY)
    }

    /// By how many counts the furthest ran past its budget of the
    /// SchedContexts whose core this is: the counts a charge took
    /// less what the budget had left.
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn overrun(&self, core: u32) -> Result<u64, Fault> {
        self.block_word(self.block(core)?, cb::OVERRUN)
    }

    /// From here on what one run past a budget adds to what is owed
    /// is `counts` at most: the longest the kernel itself keeps a
    /// core from ending a budget in time. What is more was no work of
    /// the thread's, which had no way to make it: a hypervisor or
    /// the firmware had the processor (review finding C-B-14). It is
    /// counted ([`Kernel::forgiven`]) and nobody pays it back.
    pub const fn owe_at_most(&mut self, counts: u64) {
        self.most_owed = counts;
    }

    /// The bound set by [`Kernel::owe_at_most`]: none to begin with.
    #[must_use]
    pub const fn most_owed(&self) -> u64 {
        self.most_owed
    }

    /// The counts run past the budgets of the SchedContexts whose
    /// core this is that nobody owes ([`Kernel::owe_at_most`]).
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn forgiven(&self, core: u32) -> Result<u64, Fault> {
        self.block_word(self.block(core)?, cb::FORGIVEN)
    }

    /// The counts run past the budgets of this SchedContext that
    /// nobody owes, since it was made.
    ///
    /// # Errors
    /// As [`Kernel::slice_of`].
    pub fn forgiven_on(&self, s: Header) -> Result<u64, Fault> {
        Ok(sched::FORGIVEN.get(self.sched_load(s, sched::DEPTH)?))
    }

    /// `more` counts are owed by nobody: they are counted for the
    /// context and for its core.
    fn forgive(&mut self, s: Header, own: Phys, more: u64) -> Result<(), Fault> {
        let gone = self.block_word(own, cb::FORGIVEN)?.saturating_add(more);
        self.set_block_word(own, cb::FORGIVEN, gone)?;
        let word = self.sched_load(s, sched::DEPTH)?;
        let sum = sched::FORGIVEN.get(word).saturating_add(more);
        let full = sched::FORGIVEN.set(word, sum.min(u64::MAX >> sched::FORGIVEN.lo()));
        self.sched_store(s, sched::DEPTH, full.ok_or(Fault::Corrupt(s.at()))?)
    }

    fn timer_insert(&mut self, core: u32, t: Header) -> Result<(), Fault> {
        let block = self.block(core)?;
        let mut timers = Timers { k: self, block };
        let key = timers.key(t)?;
        let earlier = match timers.k.timer_first(core)? {
            Some(first) => key < timers.key(first)?,
            None => true,
        };
        tree::insert(&mut timers, t)?;
        if earlier {
            self.set_block_word(block, cb::TIMER_FIRST, raw(Some(t)))?;
        }
        let w = node_load(self, t, thread::TIMER)?;
        let w = thread::TIMED
            .set(w, 1)
            .and_then(|w| thread::TIMER_CORE.set(w, u64::from(core)))
            .ok_or(Fault::Corrupt(t.at()))?;
        node_store(self, t, thread::TIMER, w)
    }

    /// Out of the tree it is in, if it is in one; its deadline stays
    /// in its words.
    pub(crate) fn timer_remove(&mut self, t: Header) -> Result<(), Fault> {
        let w = node_load(self, t, thread::TIMER)?;
        if thread::TIMED.get(w) == 0 {
            return Ok(());
        }
        let core = u32::try_from(thread::TIMER_CORE.get(w)).map_err(|_| Fault::Corrupt(t.at()))?;
        let block = self.block(core)?;
        let first = self.timer_first(core)?;
        let mut timers = Timers { k: self, block };
        if first == Some(t) {
            let next = tree::after_least(&timers, t)?;
            timers.k.set_block_word(block, cb::TIMER_FIRST, raw(next))?;
        }
        tree::remove(&mut timers, t)?;
        let w = node_load(self, t, thread::TIMER)?;
        let w = thread::TIMED
            .set(w, 0)
            .and_then(|w| thread::TIMER_CORE.set(w, 0))
            .ok_or(Fault::Corrupt(t.at()))?;
        node_store(self, t, thread::TIMER, w)
    }

    /// The wait the thread has just begun has this deadline.
    pub(crate) fn timer_begin(&mut self, t: Header, until: u64) -> Result<(), Fault> {
        if until == FOREVER {
            return Ok(());
        }
        let number = self.timed_waits;
        self.timed_waits = number.checked_add(1).ok_or(Fault::Corrupt(t.at()))?;
        self.thread_store(t, thread::UNTIL, until)?;
        self.thread_store(t, thread::UNTIL_NUMBER, number)?;
        self.timer_insert(self.timer_core(t)?, t)
    }

    /// The thread's wait is over, however it ended: so is its
    /// deadline.
    pub(crate) fn timer_end(&mut self, t: Header) -> Result<(), Fault> {
        self.timer_remove(t)?;
        self.thread_store(t, thread::UNTIL, 0)?;
        self.thread_store(t, thread::UNTIL_NUMBER, 0)
    }

    /// The core the thread's time is on may have changed: a deadline
    /// it has moves to that core's timer.
    pub(crate) fn timer_follows(&mut self, t: Header) -> Result<(), Fault> {
        let w = self.thread_load(t, thread::TIMER)?;
        if thread::TIMED.get(w) == 0 {
            return Ok(());
        }
        let core = self.timer_core(t)?;
        if thread::TIMER_CORE.get(w) == u64::from(core) {
            return Ok(());
        }
        self.timer_remove(t)?;
        self.timer_insert(core, t)
    }

    /// The thread is losing its SchedContext, whose time is on
    /// `core`: a deadline it has, or comes to have, stays there.
    pub(crate) fn timer_stays(&mut self, t: Header, core: u32) -> Result<(), Fault> {
        let w = self.thread_load(t, thread::TIMER)?;
        let w = thread::LAST_CORE
            .set(w, u64::from(core))
            .ok_or(Fault::Corrupt(t.at()))?;
        self.thread_store(t, thread::TIMER, w)
    }

    /// The core's own timer is set for `want`, one more than the count
    /// or nought for none, if it is set for something else.
    pub(crate) fn arm<H: Hardware>(
        &mut self,
        core: u32,
        block: Phys,
        want: u64,
        hw: &mut H,
    ) -> Result<(), Fault> {
        if self.block_word(block, cb::ARMED)? == want {
            return Ok(());
        }
        self.set_block_word(block, cb::ARMED, want)?;
        // An interrupt of a timer set earlier may be on its way
        // still: the earliest it was set for since it fired is what
        // "early" is judged by.
        let floor = self.block_word(block, cb::FLOOR)?;
        if want != 0 && (floor == 0 || want < floor) {
            self.set_block_word(block, cb::FLOOR, want)?;
            self.set_block_word(block, cb::FLOOR_SET, self.time)?;
        }
        hw.timer(core, want.checked_sub(1));
        Ok(())
    }

    /// What the timer of the core is to be set for, one more than the
    /// count or nought for none.
    fn wanted(&self, core: u32, block: Phys) -> Result<u64, Fault> {
        Ok(match self.wants(core)? {
            Some(until) => until.checked_add(1).ok_or(Fault::Corrupt(block))?,
            None => 0,
        })
    }

    /// Whether another core has gained a deadline earlier than its
    /// timer is set for, and is not waiting in a call, after which it
    /// sets it anyway.
    fn is_late(&self, block: Phys, want: u64) -> Result<bool, Fault> {
        let armed = self.block_word(block, cb::ARMED)?;
        Ok(want != 0 && (armed == 0 || want < armed) && !self.has_record(block)?)
    }

    /// The one deadline a step has set, if another core than `core`
    /// keeps it: that core is told if its timer is late for it.
    pub(crate) fn tell_keeper<H: Hardware>(
        &self,
        t: Header,
        core: u32,
        hw: &mut H,
    ) -> Result<(), Fault> {
        let w = self.thread_load(t, thread::TIMER)?;
        let keeper =
            u32::try_from(thread::TIMER_CORE.get(w)).map_err(|_| Fault::Corrupt(t.at()))?;
        if thread::TIMED.get(w) == 0 || keeper == core {
            return Ok(());
        }
        let block = self.block(keeper)?;
        if self.is_late(block, self.wanted(keeper, block)?)? {
            let bit = 1u64.checked_shl(keeper);
            hw.retime(bit.ok_or(Fault::BadAddress(u64::from(keeper)))?);
        }
        Ok(())
    }

    /// The end of everything a core does under the lock, for the
    /// timers: the core that was in the kernel and leaves it sets
    /// its own for the earliest deadline it keeps, and every other
    /// core whose
    /// earliest deadline is earlier than its timer is set for is
    /// told.
    pub(crate) fn set_timers<H: Hardware>(
        &mut self,
        actor: Option<u32>,
        hw: &mut H,
    ) -> Result<(), Fault> {
        let mut retime = 0u64;
        for core in self.telling() {
            let block = self.block(core)?;
            let want = self.wanted(core, block)?;
            if actor == Some(core) {
                // A core that stays in the kernel, waiting in its
                // call for the others, sets its timer when it leaves.
                if !self.has_record(block)? {
                    self.arm(core, block, want, hw)?;
                }
            } else if self.is_late(block, want)? {
                retime |= 1u64
                    .checked_shl(core)
                    .ok_or(Fault::BadAddress(u64::from(core)))?;
            }
        }
        if retime != 0 {
            hw.retime(retime);
        }
        Ok(())
    }

    /// The core's timer has interrupted it. The waits on it whose
    /// deadline the time has reached end with `TimedOut` and the
    /// SchedContexts whose period has ended have their budget again,
    /// the earliest first, [`MOST_EXPIRED`] of both at most; the core, if it had
    /// set its idle word, looks at its queue; and its timer is set
    /// for what is left, which fires at once if that has passed too.
    /// Returns how many waits ended. Tell the kernel the time first
    /// ([`Kernel::advance`]).
    ///
    /// # Errors
    /// A fault if there is no such core, it has not started, it
    /// waits in a call (it takes no interrupt there), or a link does
    /// not verify.
    pub fn expire<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<u8, Fault> {
        let own = self.entered(core)?;
        // It has fired: it fires again only when it is set. Before
        // every count it was set for is early, and is counted: a
        // timer that runs at another rate than the kernel was told
        // shows here (review finding C-T-9).
        let floor = self.block_word(own, cb::FLOOR)?;
        if let Some(by) = floor
            .checked_sub(1)
            .and_then(|first| first.checked_sub(self.time))
            .filter(|by| *by != 0)
        {
            let early = self.block_word(own, cb::EARLY)?.saturating_add(1);
            self.set_block_word(own, cb::EARLY, early)?;
            if by > self.block_word(own, cb::EARLY_BY)? {
                self.set_block_word(own, cb::EARLY_BY, by)?;
            }
            // What it was set for lay `wait` ahead when it was set
            // (more, if it was set earlier for something later: the
            // judgment is then the stricter one).
            let wait = self
                .time
                .saturating_add(by)
                .saturating_sub(self.block_word(own, cb::FLOOR_SET)?);
            if by > wait / EARLY_PART && by > self.block_word(own, cb::EARLY_FAR)? {
                self.set_block_word(own, cb::EARLY_FAR, by)?;
            }
        }
        // Set again since, for a later count: that count may pass
        // before the timer is set anew below, and then a second
        // interrupt is on its way, which is not early either (review
        // finding C-T-18).
        let armed = self.block_word(own, cb::ARMED)?;
        let again = if armed == floor { 0 } else { armed };
        self.set_block_word(own, cb::FLOOR, again)?;
        self.set_block_word(own, cb::FLOOR_SET, self.time)?;
        self.set_block_word(own, cb::ARMED, 0)?;
        // It is on still, if this was the interrupt of an earlier
        // setting, and nothing may be wanted of it at the end of
        // this step (review finding C-T-19).
        if again != 0 || armed.checked_sub(1).is_some_and(|at| at > self.time) {
            hw.timer(core, None);
        }
        let mut ended = 0u8;
        while ended < MOST_EXPIRED {
            let Some(t) = self.timer_first(core)? else {
                break;
            };
            let until = node_load(self, t, thread::UNTIL)?;
            if until > self.time {
                break;
            }
            let late = self.time.saturating_sub(until);
            if late > self.block_word(own, cb::LATE_BY)? {
                self.set_block_word(own, cb::LATE_BY, late)?;
            }
            if t.kind(&self.mem)? == ObjectType::SchedContext {
                self.fill(t)?;
            } else {
                self.cancel_wait(t, Error::TimedOut)?;
            }
            ended = ended.saturating_add(1);
        }
        self.own_stops(core, hw)?;
        self.settle(Some(core), hw)?;
        Ok(ended)
    }

    /// The core has heard that it is to set its timer again
    /// ([`Hardware::retime`]): it does, as every core does that
    /// leaves the kernel.
    ///
    /// # Errors
    /// As [`Kernel::expire`].
    pub fn retimed<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<(), Fault> {
        self.entered(core)?;
        self.settle(Some(core), hw)
    }

    /// A core is in the kernel for an interrupt of its timer's kind:
    /// it has started, waits in no call, and is idle no longer.
    fn entered(&mut self, core: u32) -> Result<Phys, Fault> {
        let own = self.block(core)?;
        self.started(own)?;
        if self.has_record(own)? {
            return Err(Fault::Corrupt(own));
        }
        if self.queues() && self.block_word(own, cb::IDLE)? != 0 {
            self.set_block_word(own, cb::IDLE, 0)?;
        }
        self.turn_begins(core, own)?;
        Ok(own)
    }

    pub(crate) fn sched_load(&self, s: Header, n: u64) -> Result<u64, Fault> {
        self.mem.load(s.sched_word(&self.mem, n)?)
    }

    pub(crate) fn sched_store(&mut self, s: Header, n: u64, to: u64) -> Result<(), Fault> {
        let at = s.sched_word(&self.mem, n)?;
        self.mem.store(at, to)
    }

    pub(crate) fn sched_flag(&self, s: Header, flag: crate::layout::Field) -> Result<bool, Fault> {
        Ok(flag.get(self.sched_load(s, sched::TIMER)?) != 0)
    }

    pub(crate) fn set_sched_flag(
        &mut self,
        s: Header,
        flag: crate::layout::Field,
        on: bool,
    ) -> Result<(), Fault> {
        let w = self.sched_load(s, sched::TIMER)?;
        let w = flag.set(w, u64::from(on)).ok_or(Fault::Corrupt(s.at()))?;
        self.sched_store(s, sched::TIMER, w)
    }

    /// The budget and the period of the SchedContext, if it has a
    /// budget.
    ///
    /// # Errors
    /// `Corrupt` if it is not a SchedContext; `NotAnObject`,
    /// `NoMemory`.
    pub fn slice_of(&self, s: Header) -> Result<Option<(u64, u64)>, Fault> {
        if !self.sched_flag(s, sched::SLICED)? {
            return Ok(None);
        }
        Ok(Some((
            self.sched_load(s, sched::BUDGET)?,
            self.sched_load(s, sched::PERIOD)?,
        )))
    }

    /// What is left of the SchedContext's budget; none for one
    /// without a budget.
    ///
    /// # Errors
    /// As [`Kernel::slice_of`].
    pub fn left_of(&self, s: Header) -> Result<Option<u64>, Fault> {
        if !self.sched_flag(s, sched::SLICED)? {
            return Ok(None);
        }
        self.sched_load(s, sched::LEFT).map(Some)
    }

    /// How much more than its budget threads have run on the
    /// SchedContext, as far as no later budget has been cut by it
    /// yet. `None` for one without a budget.
    ///
    /// # Errors
    /// As [`Kernel::slice_of`].
    pub fn owes(&self, s: Header) -> Result<Option<u64>, Fault> {
        if !self.sched_flag(s, sched::SLICED)? {
            return Ok(None);
        }
        self.sched_load(s, sched::OWES).map(Some)
    }

    /// How many counts the SchedContext was charged since it was
    /// made, and how many times nothing was left of its budget.
    ///
    /// # Errors
    /// `Corrupt` if it is not a SchedContext; `NoMemory`.
    pub fn ran_on(&self, s: Header) -> Result<(u64, u64), Fault> {
        let emptied = sched::EMPTIED.get(self.sched_load(s, sched::RANK)?);
        Ok((self.sched_load(s, sched::RAN)?, emptied))
    }

    /// `SchedContext.Consumed` (kernel spec §8.3): how many counts
    /// threads have run on it since it was made, what is left of its
    /// budget now, how many times nothing was left of one, and how
    /// many counts were run past its budgets that nobody owes. What a
    /// thread that a core runs on it now has used since that core
    /// last counted is in the first two; an interrupt that core is in
    /// comes off again when it is over, so that a later answer can be
    /// less by what interrupts took since, and never by more. A
    /// context whose time has no end is not counted. Then whether it
    /// is the first of a pair, and nothing if it is in none (kernel
    /// spec §8.4). Needs the read right.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`, `NoRights`.
    pub fn consumed(&self, sched: SlotName) -> Result<(u64, u64, u64, u64, Option<bool>), Stop> {
        let s = self
            .held(sched, ObjectType::SchedContext, Rights::READ)?
            .object;
        let me = self.stamped(s)?;
        let mut since = 0u64;
        for core in self.telling() {
            let block = self.block(core)?;
            if self.count_of(core, block)?.is_some_and(|c| c.sched == me) {
                since = since.saturating_add(self.run_since(block)?);
            }
        }
        let (ran, emptied) = self.ran_on(s)?;
        let left = self.sched_load(s, sched::LEFT)?.saturating_sub(since);
        let forgiven = self.forgiven_on(s)?;
        let first = self.second_of(s)?.map(|(_, first, _)| first);
        Ok((ran.saturating_add(since), left, emptied, forgiven, first))
    }

    /// What the core's thread has run since the core last counted,
    /// less what was left out.
    pub(crate) fn run_since(&self, block: Phys) -> Result<u64, Fault> {
        let since = self.block_word(block, cb::SINCE)?;
        let spent = self.block_word(block, cb::UNCOUNTED)?;
        Ok(self.time.saturating_sub(since).saturating_sub(spent))
    }

    /// The count at which the period of the SchedContext that runs
    /// ends, with `true`, or at which its last one ended, with
    /// `false`. `None` for one without a budget.
    ///
    /// # Errors
    /// As [`Kernel::slice_of`].
    pub fn period_of(&self, s: Header) -> Result<Option<(bool, u64)>, Fault> {
        if !self.sched_flag(s, sched::SLICED)? {
            return Ok(None);
        }
        let runs = self.sched_flag(s, sched::PERIOD_RUNS)?;
        Ok(Some((runs, self.sched_load(s, sched::UNTIL)?)))
    }

    /// The count at which the SchedContext, which is out of time,
    /// has its budget again.
    ///
    /// # Errors
    /// As [`Kernel::slice_of`].
    pub fn filled_at(&self, s: Header) -> Result<Option<u64>, Fault> {
        if !self.sched_flag(s, sched::TIMED)? {
            return Ok(None);
        }
        self.sched_load(s, sched::UNTIL).map(Some)
    }

    /// Whether the SchedContext has a budget of which nothing is
    /// left: a thread bound to it cannot run.
    pub(crate) fn spent(&self, s: Header) -> Result<bool, Fault> {
        Ok(self.sched_flag(s, sched::SLICED)? && self.sched_load(s, sched::LEFT)? == 0)
    }

    /// The SchedContext has no budget and no period from here on,
    /// and is on no timer: what [`Kernel::configure_sched`] leaves,
    /// and what `Configure` with other words starts from.
    pub(crate) fn unslice(&mut self, s: Header) -> Result<(), Fault> {
        self.timer_remove(s)?;
        for word in [
            sched::BUDGET,
            sched::PERIOD,
            sched::LEFT,
            sched::UNTIL,
            sched::UNTIL_NUMBER,
            sched::WHOLE,
            sched::OWES,
        ] {
            self.sched_store(s, word, 0)?;
        }
        self.set_cut_left(s, 0)?;
        self.set_sched_flag(s, sched::SLICED, false)?;
        self.set_sched_flag(s, sched::PERIOD_RUNS, false)
    }

    /// The core on which the SchedContext has time without an end,
    /// if it has such time: time and no budget.
    pub(crate) fn endless_of(&self, s: Header) -> Result<Option<u32>, Fault> {
        if !s.has_time(&self.mem)? || self.sched_flag(s, sched::SLICED)? {
            return Ok(None);
        }
        let core = s.sched_core(&self.mem)?;
        // A context whose core was never named has none to keep.
        Ok(self
            .cores
            .is_some_and(|c| core < u32::from(c.cores))
            .then_some(core))
    }

    /// The SchedContext had time without an end on `was`, or none,
    /// before what was just done to it: the cores' counts follow.
    pub(crate) fn endless_moved(&mut self, s: Header, was: Option<u32>) -> Result<(), Fault> {
        let is = self.endless_of(s)?;
        if was == is {
            return Ok(());
        }
        if let Some(core) = was {
            let block = self.block(core)?;
            let n = self.block_word(block, cb::ENDLESS)?;
            let n = n.checked_sub(1).ok_or(Fault::Corrupt(block))?;
            self.set_block_word(block, cb::ENDLESS, n)?;
        }
        if let Some(core) = is {
            let block = self.block(core)?;
            let n = self.block_word(block, cb::ENDLESS)?;
            let n = n.checked_add(1).ok_or(Fault::Corrupt(block))?;
            self.set_block_word(block, cb::ENDLESS, n)?;
        }
        Ok(())
    }

    /// How many SchedContexts have time without an end on the core,
    /// bound to a thread or not. Each can keep the core for good:
    /// whoever holds `SchedControl` answers for every one.
    ///
    /// # Errors
    /// A fault of the kernel's own.
    pub fn endless_on(&self, core: u32) -> Result<u64, Fault> {
        self.block_word(self.block(core)?, cb::ENDLESS)
    }

    /// `SchedControl.Configure` with a budget (kernel spec §8.2): the
    /// SchedContext has `budget` counts of every `period` on `core`.
    /// Nought takes its time. The same words again change nothing.
    /// Other words are no new budget: a period that runs goes on to
    /// where it was to end. A larger budget and another length count
    /// from the next period on; of a smaller budget what was used is
    /// taken at once, and with none of it left (it is no more than
    /// what was used) the context is out of time until that end
    /// (review finding C-B-10). Where no period
    /// runs the budget is whole: also after its time was taken, which
    /// forgets the period, or where it had no end. Other words reach a
    /// core that runs the thread before the call is over: that core
    /// stops running it, as for a `Suspend`, and takes it again by the
    /// new words.
    ///
    /// # Errors
    /// As [`Kernel::configure_sched`]; `BadArgument` for a budget
    /// above its period, a period above [`MOST_PERIOD`], and a core
    /// there is not; `AlreadyBound` for no time in a SchedContext
    /// that is a thread's reserve.
    pub fn configure_budget(
        &mut self,
        control: SlotName,
        sched: SlotName,
        budget: u64,
        period: u64,
        core: u32,
    ) -> Result<(), Stop> {
        self.written(control, ObjectType::SchedControl)?;
        let s = self.written(sched, ObjectType::SchedContext)?.object;
        if budget > period || period > MOST_PERIOD {
            return Err(Error::BadArgument.into());
        }
        if self.cores.is_none_or(|c| core >= u32::from(c.cores)) {
            return Err(Error::BadArgument.into());
        }
        self.pair_stays(s, budget != 0, Some(core))?;
        let same = s.has_time(&self.mem)? == (budget != 0)
            && self.slice_of(s)? == Some((budget, period))
            && s.sched_core(&self.mem)? == core;
        if same {
            return Ok(());
        }
        self.time_stays(s, budget != 0)?;
        let was = self.endless_of(s)?;
        if budget == 0 {
            s.set_sched_core(&mut self.mem, core)?;
            self.sched_time(s, false)?;
            self.sched_store(s, sched::PERIOD, period)?;
            self.set_sched_flag(s, sched::SLICED, true)?;
            return Ok(self.endless_moved(s, was)?);
        }
        // The period that runs, if one does, and what it counts by
        // and has left: what was used of it is counted against the
        // smaller of the budget it began with and the new one.
        // Where none runs only what is owed is counted, which came
        // off the budget if that was filled since. (A budget of
        // nought and time without an end have none of these.)
        let had = self.sched_load(s, sched::WHOLE)?;
        let used = had.saturating_sub(self.sched_load(s, sched::LEFT)?);
        let owed = self.sched_load(s, sched::OWES)?;
        let mut runs = None;
        let (whole, left, owes) = if self.sched_flag(s, sched::PERIOD_RUNS)? {
            let end = self.sched_load(s, sched::UNTIL)?;
            if self.time < end {
                runs = Some(end);
                let whole = had.min(budget);
                (whole, whole.saturating_sub(used), owed)
            } else {
                repaid(budget, owed)
            }
        } else {
            repaid(budget, used.saturating_add(owed))
        };
        if left == 0 && runs.is_none() {
            runs = Some(self.time.saturating_add(period));
        }
        let bound = s.sched(&self.mem, self.keys)?;
        // The one that runs, or when the last one ended.
        let end = runs.unwrap_or(self.sched_load(s, sched::UNTIL)?);
        self.unslice(s)?;
        s.set_sched_core(&mut self.mem, core)?;
        s.set_time(&mut self.mem, true)?;
        self.sched_store(s, sched::BUDGET, budget)?;
        self.sched_store(s, sched::PERIOD, period)?;
        self.set_sched_flag(s, sched::SLICED, true)?;
        self.sched_store(s, sched::WHOLE, whole)?;
        self.sched_store(s, sched::LEFT, left)?;
        self.sched_store(s, sched::OWES, owes)?;
        self.sched_store(s, sched::UNTIL, end)?;
        self.set_sched_flag(s, sched::PERIOD_RUNS, runs.is_some())?;
        if let Some(other) = s.second(&self.mem, self.keys)? {
            if left == 0 {
                self.emptied(s)?;
            }
            // Whichever of the two is current now has less or more.
            let at = if self.rests(s)? { other } else { s };
            self.timer_remove(at)?;
            self.go_on(at)?;
        } else if left == 0 {
            // Out of time as one whose budget ended while it ran
            // (review finding C-B-3).
            if let Some(t) = bound {
                self.give_up(t)?;
            }
            self.wait_for_period(s)?;
        }
        self.endless_moved(s, was)?;
        if let Some(t) = bound {
            self.requeue(t)?;
        }
        Ok(())
    }

    /// A core takes the thread from its queue and begins to run it on
    /// this SchedContext. Where that has a budget and no period runs,
    /// or the one that ran has ended, there is a new one with one
    /// budget, less what was owed as it was filled: a thread that did
    /// not run through periods never has theirs summed. It started
    /// when the thread became ready, so that what the thread waited
    /// for its core puts no later period off (review finding C-SC-1),
    /// but not before the last one ended; and it starts now if it
    /// would be over by now.
    ///
    /// A budget as long as its period is a slice, and only its end
    /// ([`Kernel::charge`]) gives the next one, with a turn for the
    /// others: the period goes by with what the kernel takes as well,
    /// which is in nobody's budget, and a thread that calls without a
    /// pause would have a new slice in the middle of each turn.
    pub(crate) fn begins(&mut self, t: Header, s: Header) -> Result<(), Fault> {
        let Some((budget, period)) = self.slice_of(s)? else {
            return Ok(());
        };
        let runs = self.sched_flag(s, sched::PERIOD_RUNS)?;
        let ended = self.sched_load(s, sched::UNTIL)?;
        if runs {
            if self.time < ended || budget == period {
                return Ok(());
            }
            // What is owed for calls it was cut from comes off, but
            // never more than half: the thread is on its way.
            let owes = self.sched_load(s, sched::OWES)?;
            let pays = owes.min(budget / 2);
            self.sched_store(s, sched::OWES, owes.saturating_sub(pays))?;
            self.sched_store(s, sched::LEFT, budget.saturating_sub(pays))?;
            self.sched_store(s, sched::WHOLE, budget)?;
        }
        let from = self.thread_load(t, thread::READY_AT)?.max(ended);
        let over = from.saturating_add(period) <= self.time;
        self.period_begins(s, if over { self.time } else { from }, period)
    }

    /// `used` counts more were run on the SchedContext, ever.
    fn ran_more(&mut self, s: Header, used: u64) -> Result<(), Fault> {
        let ran = self.sched_load(s, sched::RAN)?.saturating_add(used);
        self.sched_store(s, sched::RAN, ran)
    }

    /// `used` counts of a budget that has more than that left.
    pub(crate) fn spend(&mut self, s: Header, used: u64) -> Result<(), Fault> {
        self.ran_more(s, used)?;
        let left = self.sched_load(s, sched::LEFT)?;
        let left = left.checked_sub(used).filter(|left| *left != 0);
        self.sched_store(s, sched::LEFT, left.ok_or(Fault::Corrupt(s.at()))?)
    }

    /// A core ran a thread for `used` counts on the SchedContext it
    /// read when it took the thread, whatever the thread is bound to
    /// by now (review finding C-B-2). The counts are taken from what
    /// is left of the budget, and what is more than that is owed, up
    /// to a bound ([`Kernel::owe_at_most`]) and the `waited` counts for
    /// which the thread's own call kept the core waiting.
    /// Returns whether the budget has ended,
    /// and the thread is to leave the core. If the period has ended
    /// as well the budget is filled; otherwise the context is
    /// out of time until the period ends, on its core's timer.
    /// Nothing is done for a context that is gone or has no budget
    /// any more.
    pub(crate) fn charge(
        &mut self,
        sched: (u64, u64),
        used: u64,
        waited: u64,
    ) -> Result<bool, Fault> {
        let Some(s) = Header::lookup(&self.mem, self.keys, sched.0, sched.1)? else {
            return Ok(false);
        };
        if s.kind(&self.mem)? != ObjectType::SchedContext {
            return Ok(false);
        }
        self.ran_more(s, used)?;
        // A budget of nought: its time was taken while the thread ran.
        let Some((_, period)) = self.slice_of(s)?.filter(|(budget, _)| *budget != 0) else {
            return Ok(false);
        };
        let had = self.sched_load(s, sched::LEFT)?;
        let left = had.saturating_sub(used);
        self.sched_store(s, sched::LEFT, left)?;
        let over = used.saturating_sub(had);
        if over != 0 {
            let owed = over.min(self.most_owed.saturating_add(waited));
            let owes = self.sched_load(s, sched::OWES)?.saturating_add(owed);
            self.sched_store(s, sched::OWES, owes)?;
            let own = self.block(s.sched_core(&self.mem)?)?;
            if over > owed {
                self.forgive(s, own, over.saturating_sub(owed))?;
            }
            if over > self.block_word(own, cb::OVERRUN)? {
                self.set_block_word(own, cb::OVERRUN, over)?;
            }
        }
        if left != 0 {
            return Ok(false);
        }
        // Out of time already: another core ran it out. (A core that
        // is asked to stop a thread runs it until it answers; the
        // context may have gone to another thread on another core
        // by then, and that one may have run it out.)
        if self.sched_flag(s, sched::TIMED)? {
            return Ok(true);
        }
        // Used up before a period began, by a core that still counted
        // on it: one begins, and it is out of time for that.
        if !self.sched_flag(s, sched::PERIOD_RUNS)? {
            self.period_begins(s, self.time, period)?;
        }
        if self.time < self.sched_load(s, sched::UNTIL)? {
            self.runs_out(s)?;
        } else {
            self.emptied(s)?;
            self.fill(s)?;
        }
        Ok(true)
    }

    /// The SchedContext is out of time until the period that runs
    /// ends, and the thread bound to it with it.
    fn runs_out(&mut self, s: Header) -> Result<(), Fault> {
        // One of a pair: the other goes on, or the thread is held
        // until the earlier of the two is filled. One that rests by
        // now is looked at when it is asked for (kernel spec §8.4).
        if s.second(&self.mem, self.keys)?.is_some() {
            self.emptied(s)?;
            return if self.rests(s)? {
                Ok(())
            } else {
                self.go_on(s)
            };
        }
        self.wait_for_period(s)?;
        // A thread bound to it cannot run from here on.
        // And gives its revoke up, as one that is suspended
        // does (review finding C-B-3).
        // (`out_of_time` takes the thread out of a queue it is
        // in. `stand_down` counts before the thread leaves its
        // core, where `requeue` judges it by this budget: each
        // of the two alone keeps a thread out of time out of the
        // queues, and neither is to go because the other is
        // there.)
        if let Some(t) = s.sched(&self.mem, self.keys)? {
            self.give_up(t)?;
            self.out_of_time(t)?;
        }
        Ok(())
    }

    /// The SchedContext is out of time until its period ends: that
    /// count goes on the timer of the core its time is on.
    fn wait_for_period(&mut self, s: Header) -> Result<(), Fault> {
        self.emptied(s)?;
        self.on_timer(s)
    }

    /// The end of the period of the SchedContext, of which nothing is
    /// left, goes on the timer of the core its time is on.
    pub(crate) fn on_timer(&mut self, s: Header) -> Result<(), Fault> {
        let number = self.timed_waits;
        self.timed_waits = number.checked_add(1).ok_or(Fault::Corrupt(s.at()))?;
        self.sched_store(s, sched::UNTIL_NUMBER, number)?;
        let core = s.sched_core(&self.mem)?;
        self.timer_insert(core, s)
    }

    /// Nothing is left of a budget of the SchedContext: one time
    /// more. At the most the field holds the count stands still.
    ///
    /// Who has the time goes behind the others of its level. Whoever
    /// waits in a call with it, at another level, owes a turn of that
    /// level, or one that calls without a pause would never let another
    /// have the core; one for each budget that ends while others of the
    /// level wait for the core, or a long call would be as cheap as a
    /// short one (kernel spec §8.3).
    pub(crate) fn emptied(&mut self, s: Header) -> Result<(), Fault> {
        if self.queues() {
            let holder = s.sched(&self.mem, self.keys)?;
            let behind = holder.map(|t| self.level_of(t)).transpose()?;
            let core = s.sched_core(&self.mem)?;
            self.each_lender(s, |k, caller| {
                let level = k.level_of(caller)?;
                if Some(level) == behind {
                    return Ok(());
                }
                let owed = k.turns_lent(caller)?;
                let more = if k.waited_at(core, level)? {
                    owed.saturating_add(1)
                } else {
                    owed.max(1)
                };
                k.set_turns_lent(caller, more)
            })?;
        }
        let word = self.sched_load(s, sched::RANK)?;
        let more = sched::EMPTIED.get(word).saturating_add(1);
        match sched::EMPTIED.set(word, more) {
            Some(word) => self.sched_store(s, sched::RANK, word),
            None => Ok(()),
        }
    }

    /// A period began at this count.
    fn period_begins(&mut self, s: Header, from: u64, period: u64) -> Result<(), Fault> {
        self.sched_store(s, sched::UNTIL, from.saturating_add(period))?;
        self.set_sched_flag(s, sched::PERIOD_RUNS, true)
    }

    /// The SchedContext has its budget again, less what it owes; the
    /// next period starts when a thread is next ready to run on it. One that
    /// owes more than half a budget has none of this one: its period
    /// starts now and goes by without the thread.
    fn fill(&mut self, s: Header) -> Result<(), Fault> {
        if !self.filled(s)? {
            return self.runs_out(s);
        }
        match s.sched(&self.mem, self.keys)? {
            Some(t) => self.requeue(t),
            None => Ok(()),
        }
    }

    /// The books of [`Kernel::fill`], and no more: whoever has the
    /// SchedContext is the caller's matter. Returns whether there is
    /// anything in the budget; if not, a period of none has begun.
    pub(crate) fn filled(&mut self, s: Header) -> Result<bool, Fault> {
        let (budget, period) = self.slice_of(s)?.ok_or(Fault::Corrupt(s.at()))?;
        self.timer_remove(s)?;
        let (whole, left, owes) = repaid(budget, self.sched_load(s, sched::OWES)?);
        self.sched_store(s, sched::WHOLE, whole)?;
        self.sched_store(s, sched::LEFT, left)?;
        self.sched_store(s, sched::OWES, owes)?;
        if left == 0 {
            self.period_begins(s, self.time, period)?;
            return Ok(false);
        }
        self.sched_store(s, sched::UNTIL_NUMBER, 0)?;
        self.set_sched_flag(s, sched::PERIOD_RUNS, false)?;
        Ok(true)
    }

    /// The SchedContext with a budget that a thread runs on, as a
    /// core reads it when it takes the thread: the context, its
    /// budget and period, and the core its time is on.
    pub(crate) fn counted(&self, t: Header) -> Result<Option<Counted>, Fault> {
        let Some(s) = t.sched(&self.mem, self.keys)? else {
            return Ok(None);
        };
        let Some((budget, period)) = self.slice_of(s)? else {
            return Ok(None);
        };
        Ok(Some(Counted {
            sched: self.stamped(s)?,
            budget,
            period,
            core: s.sched_core(&self.mem)?,
        }))
    }

    /// What the core read when it took the thread it runs.
    pub(crate) fn count_of(&self, core: u32, block: Phys) -> Result<Option<Counted>, Fault> {
        let at = self.block_word(block, cb::COUNT_SCHED)?;
        if at == 0 {
            return Ok(None);
        }
        Ok(Some(Counted {
            sched: (
                at,
                self.block_word(block, cb::COUNT_SCHED.saturating_add(1))?,
            ),
            budget: self.block_word(block, cb::COUNT_BUDGET)?,
            period: self.block_word(block, cb::COUNT_PERIOD)?,
            core,
        }))
    }

    pub(crate) fn set_count(&mut self, block: Phys, to: Option<Counted>) -> Result<(), Fault> {
        let (sched, budget, period) = to.map_or(((0, 0), 0, 0), |c| (c.sched, c.budget, c.period));
        self.set_block_word(block, cb::COUNT_SCHED, sched.0)?;
        self.set_block_word(block, cb::COUNT_SCHED.saturating_add(1), sched.1)?;
        self.set_block_word(block, cb::COUNT_BUDGET, budget)?;
        self.set_block_word(block, cb::COUNT_PERIOD, period)?;
        self.set_pair(block, cb::COUNT_CUT, None)
    }

    /// What the core's timer is to be set for: the earliest of the
    /// counts its tree holds and the count at which the budget of
    /// the thread it runs ends. None for neither. A thread that the
    /// core runs by words that are its SchedContext's no longer has
    /// no end here: the core has been told and stops running it.
    ///
    /// # Errors
    /// A fault if there is no such core or a link does not verify.
    pub fn wants(&self, core: u32) -> Result<Option<u64>, Fault> {
        let block = self.block(core)?;
        let kept = self.timer_of(core)?;
        let mut ends = None;
        if let (Some(r), Some(c)) = (self.run_of(block)?, self.count_of(core, block)?) {
            let t = Header::lookup(&self.mem, self.keys, r.thread.0, r.thread.1)?;
            let now = match t {
                Some(t) if t.kind(&self.mem)? == ObjectType::Thread => self.counted(t)?,
                _ => None,
            };
            if now == Some(c) {
                let s = Header::lookup(&self.mem, self.keys, c.sched.0, c.sched.1)?
                    .ok_or(Fault::Corrupt(block))?;
                let since = self.block_word(block, cb::SINCE)?;
                ends = Some(since.saturating_add(self.sched_load(s, sched::LEFT)?));
            }
        }
        Ok(match (kept, ends) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        })
    }

    /// The core goes back to its thread from an interrupt, on which
    /// the kernel spent `counts`. That was for whoever the interrupt
    /// was for, not for the thread that happened to run: the counts
    /// are left out of what is next taken from the budget the core
    /// took the thread with. Never more than the time since the core
    /// last counted; nothing on a core that counts for no budget or
    /// waits in a call. The timer is left as it is: it fires where
    /// the budget would have ended, the core finds some of it left
    /// and sets the timer for that, which is one interrupt more in a
    /// period and no write to the timer on the way out of every
    /// interrupt (review finding C-B-5).
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn uncount(&mut self, core: u32, counts: u64) -> Result<(), Fault> {
        let block = self.block(core)?;
        if self.has_record(block)? || self.count_of(core, block)?.is_none() {
            return Ok(());
        }
        let most = self.time.saturating_sub(self.block_word(block, cb::SINCE)?);
        let spent = self
            .block_word(block, cb::UNCOUNTED)?
            .saturating_add(counts)
            .min(most);
        self.set_block_word(block, cb::UNCOUNTED, spent)
    }

    /// Of the time since the core last counted, the counts that are
    /// not its thread's ([`Kernel::uncount`]).
    ///
    /// # Errors
    /// A fault if there is no such core.
    pub fn uncounted(&self, core: u32) -> Result<u64, Fault> {
        self.block_word(self.block(core)?, cb::UNCOUNTED)
    }

    /// What the core's thread has run since the core last counted,
    /// less what was left out, is taken from the budget the core
    /// took the thread with. The SchedContext, if that ended its
    /// budget: the core's turn is over with it.
    fn charge_core(&mut self, core: u32, block: Phys) -> Result<Option<(u64, u64)>, Fault> {
        let Some(c) = self.count_of(core, block)? else {
            return Ok(None);
        };
        let used = self.run_since(block)?;
        let since = self.block_word(block, cb::SINCE)?;
        let whole = self.time.saturating_sub(since);
        self.set_block_word(block, cb::SINCE, self.time)?;
        self.set_block_word(block, cb::UNCOUNTED, 0)?;
        // What the thread's call waited, also of a wait that goes on.
        // It lies in the time that is counted here: a number that does
        // not would be a debt nobody made (review finding C-SC-15).
        if self.block_word(block, cb::WAITS_FROM)? != 0 {
            self.count_wait(block, true)?;
        }
        let waited = self.block_word(block, cb::WAITED)?;
        if waited > whole {
            return Err(Fault::Corrupt(block));
        }
        self.set_block_word(block, cb::WAITED, 0)?;
        let ended = self.charge(c.sched, used, waited)?;
        if let Some(owner) = self.pair(block, cb::COUNT_CUT)? {
            self.owes_for_cut(owner, c.sched, used)?;
        }
        if !ended {
            return Ok(None);
        }
        self.turn = None;
        Ok(Some(c.sched))
    }

    /// `server` had the time of `s`, or waits further along for one
    /// that had, and the call was cut off. What its reserve spends
    /// until it comes to receive again is owed by `s`, up to one
    /// budget of either (kernel spec §6.2e). Time without an end owes
    /// nothing.
    pub(crate) fn cut_off(&mut self, server: Header, s: Header) -> Result<(), Fault> {
        let Some(reserve) = server.reserve(&self.mem, self.keys)? else {
            return Ok(());
        };
        let whole = self.slice_of(s)?.map_or(0, |(budget, _)| budget);
        let most = self.slice_of(reserve)?.map_or(0, |(budget, _)| budget);
        if whole == 0 || most == 0 {
            return Ok(());
        }
        let parts = whole.min(most).div_ceil(cut_unit(whole));
        let more = self.cut_left(s)?.saturating_add(parts);
        self.set_cut_left(s, more.min(u64::from(u16::MAX)))?;
        let owner = self.stamped(s)?;
        self.set_cut_for(server, Some(owner))
    }

    /// The time the call was cut from that the thread goes on with on
    /// its reserve, by address and birth stamp.
    ///
    /// # Errors
    /// `Corrupt` if it is no thread; `NoMemory`.
    pub fn cut_for(&self, t: Header) -> Result<Option<(u64, u64)>, Fault> {
        let at = self.thread_load(t, thread::CUT_FOR)?;
        let born = self.thread_load(t, thread::CUT_FOR.saturating_add(1))?;
        Ok((at != 0).then_some((at, born)))
    }

    pub(crate) fn set_cut_for(
        &mut self,
        t: Header,
        owner: Option<(u64, u64)>,
    ) -> Result<(), Fault> {
        let (at, born) = owner.unwrap_or((0, 0));
        self.thread_store(t, thread::CUT_FOR, at)?;
        self.thread_store(t, thread::CUT_FOR.saturating_add(1), born)
    }

    /// How much more reserves may charge the SchedContext for calls cut
    /// from it, in parts of its budget.
    ///
    /// # Errors
    /// `Corrupt` if it is none; `NoMemory`.
    pub fn cut_left(&self, s: Header) -> Result<u64, Fault> {
        Ok(sched::CUT_LEFT.get(self.sched_load(s, sched::TIMER)?))
    }

    fn set_cut_left(&mut self, s: Header, parts: u64) -> Result<(), Fault> {
        let word = self.sched_load(s, sched::TIMER)?;
        let word = sched::CUT_LEFT
            .set(word, parts)
            .ok_or(Fault::Corrupt(s.at()))?;
        self.sched_store(s, sched::TIMER, word)
    }

    /// The time that owes what a core counts that runs the thread and
    /// counts on `counted`: the one a call was cut from, if the thread
    /// goes on with that call and `counted` is its reserve.
    pub(crate) fn cut_owner(
        &self,
        thread: (u64, u64),
        counted: Option<(u64, u64)>,
    ) -> Result<Option<(u64, u64)>, Fault> {
        let Some(t) = Header::lookup(&self.mem, self.keys, thread.0, thread.1)? else {
            return Ok(None);
        };
        let owner = self.cut_for(t)?;
        let Some(r) = t.reserve(&self.mem, self.keys)?.filter(|_| owner.is_some()) else {
            return Ok(None);
        };
        let on = self.stamped(r)?;
        Ok(owner.filter(|_| counted == Some(on)))
    }

    /// Who owes what the core counts from here on.
    pub(crate) fn counts_cut(&mut self, block: Phys, thread: (u64, u64)) -> Result<(), Fault> {
        let counted = self.pair(block, cb::COUNT_SCHED)?;
        let owner = self.cut_owner(thread, counted)?;
        self.set_pair(block, cb::COUNT_CUT, owner)
    }

    /// The reserve was charged `used` counts, run for a call that was
    /// cut from the time `owner` names: that time owes them, as far as
    /// it is there and has not paid enough for such calls. Its next
    /// budgets repay it. Once it has, the server goes on for nobody.
    fn owes_for_cut(
        &mut self,
        owner: (u64, u64),
        reserve: (u64, u64),
        used: u64,
    ) -> Result<(), Fault> {
        let Some(s) = Header::lookup(&self.mem, self.keys, owner.0, owner.1)? else {
            return Ok(());
        };
        if s.kind(&self.mem)? != ObjectType::SchedContext {
            return Ok(());
        }
        let budget = self.slice_of(s)?.map_or(0, |(budget, _)| budget);
        if budget == 0 {
            return Ok(());
        }
        let unit = cut_unit(budget);
        let may = self.cut_left(s)?;
        let owed = used.min(may.saturating_mul(unit));
        let owes = self.sched_load(s, sched::OWES)?.saturating_add(owed);
        self.sched_store(s, sched::OWES, owes)?;
        let ran = self.sched_load(s, sched::RAN)?.saturating_add(owed);
        self.sched_store(s, sched::RAN, ran)?;
        let may = may.saturating_sub(owed.div_ceil(unit));
        self.set_cut_left(s, may)?;
        if may != 0 {
            return Ok(());
        }
        let Some(r) = Header::lookup(&self.mem, self.keys, reserve.0, reserve.1)? else {
            return Ok(());
        };
        if r.kind(&self.mem)? != ObjectType::SchedContext {
            return Ok(());
        }
        if let Some(server) = self.reserve_of(r)? {
            if self.cut_for(server)? == Some(owner) {
                self.set_cut_for(server, None)?;
            }
        }
        Ok(())
    }

    /// A core that stops running its thread while it waits in a call
    /// of its own counts there and then, and counts for nothing from
    /// then on: the rest of its call is no thread's time (review
    /// finding C-B-6). Returns the SchedContext if its budget ended.
    pub(crate) fn count_out(
        &mut self,
        core: u32,
        block: Phys,
    ) -> Result<Option<(u64, u64)>, Fault> {
        let ended = self.charge_core(core, block)?;
        self.set_count(block, None)?;
        Ok(ended)
    }

    /// The first thing a core does at the end of everything it does
    /// under the lock: what the thread it ran has run since the core
    /// last counted is taken from the budget the core took it with,
    /// and a thread whose budget has ended leaves the core as by
    /// `Yield`.
    pub(crate) fn count<H: Hardware>(&mut self, core: u32, hw: &mut H) -> Result<(), Fault> {
        let block = self.block(core)?;
        // A core that waits in a call counts when it leaves.
        if self.has_record(block)? {
            return Ok(());
        }
        let ended = self.charge_core(core, block)?;
        match self.run_of(block)? {
            Some(r) if ended.is_some() => {
                self.set_count(block, None)?;
                self.stand_down(core, hw, r)?;
            }
            Some(r) => self.counts_cut(block, r.thread)?,
            // It stopped running the thread in this entry.
            None => self.set_count(block, None)?,
        }
        match ended {
            Some(on) => self.turn_ended(on),
            None => Ok(()),
        }
    }
}

/// A SchedContext with a budget as a core read it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Counted {
    pub(crate) sched: (u64, u64),
    pub(crate) budget: u64,
    pub(crate) period: u64,
    pub(crate) core: u32,
}
