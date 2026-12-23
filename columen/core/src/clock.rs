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

use columen_abi::Error;

use crate::cores::Hardware;
use crate::handle::Header;
use crate::kernel::Kernel;
use crate::layout::{core_block as cb, thread};
use crate::mem::{Fault, Mem, Phys};
use crate::tree::{self, Links};

/// The deadline of a wait that has none.
pub const FOREVER: u64 = u64::MAX;

/// How many waits one look at a timer ends: each is work under the
/// kernel's lock that programs can line up. A timer that still stands
/// at a count that has passed fires again at once.
pub const MOST_EXPIRED: u8 = 2;

/// One core's tree of deadlines, in the words of the threads in it.
struct Timers<'a, M: Mem> {
    k: &'a mut Kernel<M>,
    block: Phys,
}

/// The thread a link word names.
fn linked<M: Mem>(k: &Kernel<M>, raw: u64) -> Result<Option<Header>, Fault> {
    if raw == 0 {
        return Ok(None);
    }
    let t = Header::from_link(&k.mem, k.keys, raw)?;
    t.thread_word(&k.mem, thread::TIMER)?;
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
            self.k.thread_load(n, thread::UNTIL)?,
            self.k.thread_load(n, thread::UNTIL_NUMBER)?,
        ))
    }
    fn child(&self, n: Header, right: bool) -> Result<Option<Header>, Fault> {
        linked(self.k, self.k.thread_load(n, side(right))?)
    }
    fn set_child(&mut self, n: Header, right: bool, to: Option<Header>) -> Result<(), Fault> {
        self.k.thread_store(n, side(right), raw(to))
    }
    fn up(&self, n: Header) -> Result<Option<Header>, Fault> {
        linked(self.k, self.k.thread_load(n, thread::TIMER_UP)?)
    }
    fn set_up(&mut self, n: Header, to: Option<Header>) -> Result<(), Fault> {
        self.k.thread_store(n, thread::TIMER_UP, raw(to))
    }
    fn height(&self, n: Header) -> Result<u8, Fault> {
        let w = self.k.thread_load(n, thread::TIMER)?;
        u8::try_from(thread::TIMER_HEIGHT.get(w)).map_err(|_| Fault::Corrupt(n.at()))
    }
    fn set_height(&mut self, n: Header, to: u8) -> Result<(), Fault> {
        let w = self.k.thread_load(n, thread::TIMER)?;
        let w = thread::TIMER_HEIGHT
            .set(w, u64::from(to))
            .ok_or(Fault::Corrupt(n.at()))?;
        self.k.thread_store(n, thread::TIMER, w)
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

impl<M: Mem> Kernel<M> {
    /// The count of the time counter the kernel was last told.
    #[must_use]
    pub const fn now(&self) -> u64 {
        self.time
    }

    /// The time counter stands at `to`: what the hardware layer read
    /// when the kernel was entered. Time does not go back: a count
    /// below the last one told (two cores read theirs and then took
    /// the lock the other way round) changes nothing.
    pub fn advance(&mut self, to: u64) {
        self.time = self.time.max(to);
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

    /// The thread whose deadline is the earliest on the core's timer.
    fn timer_first(&self, core: u32) -> Result<Option<Header>, Fault> {
        linked(self, self.block_word(self.block(core)?, cb::TIMER_FIRST)?)
    }

    /// Where the core's timer stands: the earliest deadline on it.
    ///
    /// # Errors
    /// A fault if there is no such core or a link does not verify.
    pub fn timer_of(&self, core: u32) -> Result<Option<u64>, Fault> {
        match self.timer_first(core)? {
            Some(t) => self.thread_load(t, thread::UNTIL).map(Some),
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
        let w = self.thread_load(t, thread::TIMER)?;
        let w = thread::TIMED
            .set(w, 1)
            .and_then(|w| thread::TIMER_CORE.set(w, u64::from(core)))
            .ok_or(Fault::Corrupt(t.at()))?;
        self.thread_store(t, thread::TIMER, w)
    }

    /// Out of the tree it is in, if it is in one; its deadline stays
    /// in its words.
    fn timer_remove(&mut self, t: Header) -> Result<(), Fault> {
        let w = self.thread_load(t, thread::TIMER)?;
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
        let w = self.thread_load(t, thread::TIMER)?;
        let w = thread::TIMED
            .set(w, 0)
            .and_then(|w| thread::TIMER_CORE.set(w, 0))
            .ok_or(Fault::Corrupt(t.at()))?;
        self.thread_store(t, thread::TIMER, w)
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
            let want = match self.timer_of(core)? {
                Some(until) => until.checked_add(1).ok_or(Fault::Corrupt(block))?,
                None => 0,
            };
            let armed = self.block_word(block, cb::ARMED)?;
            if actor == Some(core) {
                // A core that stays in the kernel, waiting in its
                // call for the others, sets its timer when it leaves.
                if armed != want && !self.has_record(block)? {
                    self.set_block_word(block, cb::ARMED, want)?;
                    hw.timer(core, want.checked_sub(1));
                }
            } else if want != 0 && (armed == 0 || want < armed) {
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
    /// deadline the time has reached end with `TimedOut`, the
    /// earliest first, [`MOST_EXPIRED`] at most; the core, if it had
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
        // It has fired: it fires again only when it is set.
        self.set_block_word(own, cb::ARMED, 0)?;
        let mut ended = 0u8;
        while ended < MOST_EXPIRED {
            let Some(t) = self.timer_first(core)? else {
                break;
            };
            if self.thread_load(t, thread::UNTIL)? > self.time {
                break;
            }
            self.cancel_wait(t, Error::TimedOut)?;
            ended = ended.saturating_add(1);
        }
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
        Ok(own)
    }
}
