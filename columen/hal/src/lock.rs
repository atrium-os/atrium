//! The kernel's one lock (kernel spec §5.4, hardware layer design §6
//! and §5c H4-2): a ticket lock. Whoever wants it takes the next
//! number and waits until that number is served; whoever has it
//! serves the next number when done. So it is given in the order it
//! was asked for, and a core cannot be passed over.
//!
//! This is the algorithm, over two counters that can be added to by
//! several cores at once. Where the counters are and how a core
//! passes the time while it waits are the caller's: in the kernel's
//! image two words of memory all cores reach and the processor's
//! `pause`; under test two atomics and real threads.

use core::sync::atomic::{AtomicU32, Ordering};

/// A word several cores read and write at once. The three ways it is
/// used say what each must promise on a machine that orders memory
/// less strictly than x86 does:
///
/// - [`Counter::add`] hands out numbers. No two callers may get the
///   same one; it promises nothing about any other memory (relaxed).
/// - [`Counter::put`] is the holder passing the lock on or writing
///   its name. Everything the holder wrote before it must be seen by
///   whoever sees the word (release).
/// - [`Counter::now`] is a look. Whoever sees a word that was put
///   sees all that was written before the put (acquire).
pub trait Counter {
    /// Add one, and say what it was before. It goes round after the
    /// highest number.
    fn add(&self) -> u32;
    /// Write it.
    fn put(&self, word: u32);
    /// What it is now.
    fn now(&self) -> u32;
}

impl Counter for AtomicU32 {
    fn add(&self) -> u32 {
        // Relaxed: a number is all it hands out.
        self.fetch_add(1, Ordering::Relaxed)
    }
    fn put(&self, word: u32) {
        self.store(word, Ordering::Release);
    }
    fn now(&self) -> u32 {
        self.load(Ordering::Acquire)
    }
}

impl<C: Counter> Counter for &C {
    fn add(&self) -> u32 {
        (*self).add()
    }
    fn put(&self, word: u32) {
        (*self).put(word);
    }
    fn now(&self) -> u32 {
        (*self).now()
    }
}

/// The lock: the next number to hand out, the number that has it
/// now, and who that is. Free when the two numbers are equal. The
/// numbers have 32 bits and go round after four thousand million
/// takes; they are only ever compared for being the same, and there
/// are never that many waiters, so going round changes nothing.
#[derive(Debug)]
pub struct Ticket<C> {
    next: C,
    serving: C,
    /// The core that has the lock, and one more; 0 for nobody. Only
    /// the holder writes it, so a core that reads its own name here
    /// has the lock already.
    holder: C,
}

/// The lock, held by a core. Giving it back is the only thing to do
/// with it.
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub struct Held {
    number: u32,
    name: u32,
}

impl Held {
    /// The number it was taken with.
    #[must_use]
    pub const fn number(&self) -> u32 {
        self.number
    }
}

/// Why the lock was not had. Either way the machine stops.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lost {
    /// The core that asks has it already: the kernel came in a second
    /// time on a core that was inside. Found at once, with no wait
    /// and no number taken.
    Again,
    /// The core has no name the lock can write: its number is the
    /// highest a word holds.
    Unnamed,
    /// The wait was given up. The number that waited is never served
    /// now, so the lock is dead: this says who to look at.
    Stuck(Stuck),
}

/// A wait for the lock that was given up.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stuck {
    /// The number that waited.
    pub waited: u32,
    /// The number that held the lock.
    pub serving: u32,
    /// The core that held it, if it had written its name.
    pub holder: Option<u32>,
}

impl<C: Counter> Ticket<C> {
    /// A lock over two counters that are equal and a name that is 0:
    /// nobody has it.
    pub const fn new(next: C, serving: C, holder: C) -> Ticket<C> {
        Ticket {
            next,
            serving,
            holder,
        }
    }

    /// Take the lock for `core`. `wait` is called each time the lock
    /// is found with another number, and says whether to go on
    /// waiting.
    ///
    /// A wait that is given up leaves its number taken, and that
    /// number is never served: the lock is dead from then on. That
    /// is meant. Whoever gives up stops the machine, the way that
    /// stops it never takes this lock, and every other core that
    /// waits gives up in its turn, finds the machine stopping, and
    /// halts.
    ///
    /// # Errors
    /// [`Lost::Again`] when `core` has the lock; [`Lost::Stuck`] when
    /// `wait` says no.
    pub fn take(&self, core: u32, mut wait: impl FnMut() -> bool) -> Result<Held, Lost> {
        let name = core.checked_add(1).ok_or(Lost::Unnamed)?;
        if self.holder.now() == name {
            return Err(Lost::Again);
        }
        let mine = self.next.add();
        loop {
            let serving = self.serving.now();
            if serving == mine {
                self.holder.put(name);
                return Ok(Held { number: mine, name });
            }
            if !wait() {
                return Err(Lost::Stuck(Stuck {
                    waited: mine,
                    serving,
                    holder: self.holder.now().checked_sub(1),
                }));
            }
        }
    }

    /// Give the lock back: the next number has it. `false`, and
    /// nothing done, if `held` is not the number being served or the
    /// name is not its core's, which only a lock written over by
    /// something else can show.
    pub fn give(&self, held: Held) -> bool {
        if self.serving.now() != held.number || self.holder.now() != held.name {
            return false;
        }
        // The name goes first: the next holder writes its own only
        // after it sees its number, which is after this.
        self.holder.put(0);
        self.serving.put(held.number.wrapping_add(1));
        true
    }

    /// Whether `core` has the lock.
    pub fn held_by(&self, core: u32) -> bool {
        core.checked_add(1)
            .is_some_and(|name| self.holder.now() == name)
    }

    /// Whether nobody has it or waits for it, as far as one look can
    /// tell.
    pub fn free(&self) -> bool {
        self.next.now() == self.serving.now()
    }
}

/// How long a core waits for the lock, or for another core's answer,
/// before it stops the machine (hardware layer design §5c, H4-2 and
/// H4-8): one second on a machine, ten under a hypervisor, by the
/// time counter where its rate is known and by a count of looks
/// where it is not.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Patience {
    /// How far the time counter may go, if its rate is known.
    counts: Option<u64>,
    /// How many looks, if not.
    looks: u64,
}

/// One wait, begun.
#[derive(Clone, Copy, Debug)]
pub struct Waiting {
    from: u64,
    counts: Option<u64>,
    looks: u64,
}

impl Patience {
    /// Seconds on a machine.
    pub const SECONDS: u64 = 1;
    /// Seconds where a hypervisor may take the processor away.
    pub const SECONDS_HOSTED: u64 = 10;
    /// Looks that stand for a second where the time counter's rate
    /// is not known. A look is at least a `pause`, some tens of
    /// cycles, so this is seconds on any processor.
    pub const LOOKS: u64 = 1 << 27;

    /// For a time counter of `hz` counts a second, if that is known.
    #[must_use]
    pub const fn new(hz: Option<u64>, hypervisor: bool) -> Patience {
        let seconds = if hypervisor {
            Self::SECONDS_HOSTED
        } else {
            Self::SECONDS
        };
        Patience {
            counts: match hz {
                Some(hz) => Some(hz.saturating_mul(seconds)),
                None => None,
            },
            looks: Self::LOOKS.saturating_mul(seconds),
        }
    }

    /// How many seconds it is.
    #[must_use]
    pub const fn seconds(&self) -> u64 {
        self.looks.wrapping_div(Self::LOOKS)
    }

    /// Whether it goes by the time counter.
    #[must_use]
    pub const fn timed(&self) -> bool {
        self.counts.is_some()
    }

    /// Begin a wait at this reading of the time counter.
    #[must_use]
    pub const fn begin(&self, now: u64) -> Waiting {
        Waiting {
            from: now,
            counts: self.counts,
            looks: self.looks,
        }
    }
}

impl Waiting {
    /// One more look, at this reading of the time counter: whether
    /// to go on waiting.
    pub fn goes_on(&mut self, now: u64) -> bool {
        match self.counts {
            Some(counts) => now.wrapping_sub(self.from) < counts,
            None => {
                self.looks = self.looks.saturating_sub(1);
                self.looks != 0
            }
        }
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use core::sync::atomic::AtomicU64;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::vec::Vec;

    fn lock_from(start: u32) -> Ticket<AtomicU32> {
        Ticket::new(
            AtomicU32::new(start),
            AtomicU32::new(start),
            AtomicU32::new(0),
        )
    }

    /// Eight threads add to a counter in two steps that are not one,
    /// each only while it has the lock: no addition is lost, and the
    /// lock was had in the order of the numbers, none twice and none
    /// left out, also where the numbers go round.
    #[test]
    fn the_lock_is_had_by_one_at_a_time_in_the_order_it_was_asked_for() {
        const THREADS: u64 = 8;
        const EACH: u64 = 5_000;
        for start in [0u32, u32::MAX - 1_000] {
            let lock = Arc::new(lock_from(start));
            let count = Arc::new(AtomicU64::new(0));
            let order = Arc::new(Mutex::new(Vec::new()));
            let threads: Vec<_> = (0..THREADS)
                .map(|core| {
                    let (lock, count, order) = (lock.clone(), count.clone(), order.clone());
                    thread::spawn(move || {
                        for _ in 0..EACH {
                            let held = lock
                                .take(core as u32, || {
                                    thread::yield_now();
                                    true
                                })
                                .unwrap();
                            // Read, give others every chance, write.
                            assert!(lock.held_by(core as u32));
                            let was = count.load(Ordering::SeqCst);
                            order.lock().unwrap().push(held.number());
                            thread::yield_now();
                            count.store(was + 1, Ordering::SeqCst);
                            assert!(lock.give(held));
                        }
                    })
                })
                .collect();
            for t in threads {
                t.join().unwrap();
            }
            assert_eq!(count.load(Ordering::SeqCst), THREADS * EACH);
            let order = order.lock().unwrap();
            assert_eq!(order.len() as u64, THREADS * EACH);
            for (n, number) in order.iter().enumerate() {
                assert_eq!(*number, start.wrapping_add(n as u32), "the {n}th holder");
            }
            assert!(lock.free());
        }
    }

    /// A wait that is given up says who waited and who had the lock,
    /// after exactly as many looks as it was allowed.
    #[test]
    fn a_wait_that_is_given_up_says_who_had_the_lock() {
        let lock = lock_from(7);
        let held = lock
            .take(3, || panic!("a free lock was waited for"))
            .unwrap();
        assert_eq!(held.number(), 7);
        assert!(!lock.free());
        let mut looks = 0;
        let stuck = lock.take(5, || {
            looks += 1;
            looks < 100
        });
        assert_eq!(
            stuck,
            Err(Lost::Stuck(Stuck {
                waited: 8,
                serving: 7,
                holder: Some(3)
            }))
        );
        assert_eq!(looks, 100);
        // The number that gave up is never served: after the holder
        // gives the lock back it is that number's, and nobody else
        // gets it. The machine stops there; the lock does not hide it.
        assert!(lock.give(held));
        assert_eq!(
            lock.take(6, || false),
            Err(Lost::Stuck(Stuck {
                waited: 9,
                serving: 8,
                holder: None
            }))
        );
    }

    /// A lock whose counters were written over does not take back
    /// what it did not give.
    #[test]
    fn giving_back_a_lock_that_is_not_being_served_does_nothing() {
        let lock = lock_from(0);
        let held = lock.take(0, || false).unwrap();
        // Something wrote the counter.
        lock.serving.store(5, Ordering::SeqCst);
        assert!(!lock.give(held));
        assert_eq!(lock.serving.now(), 5);
        // Or the name.
        let lock = lock_from(0);
        let held = lock.take(0, || false).unwrap();
        lock.holder.store(2, Ordering::SeqCst);
        assert!(!lock.give(held));
        assert_eq!(lock.serving.now(), 0);
    }

    /// A wait lasts a second by the time counter, ten under a
    /// hypervisor, and a count of looks where there is no rate.
    #[test]
    fn a_wait_ends_after_a_second_or_ten() {
        let hz = 3_000_000_000u64;
        let p = Patience::new(Some(hz), false);
        assert!(p.timed() && p.seconds() == 1);
        // Begun just before the counter goes round.
        let from = u64::MAX - 5;
        let mut w = p.begin(from);
        assert!(w.goes_on(from));
        assert!(w.goes_on(from.wrapping_add(hz - 1)));
        assert!(!w.goes_on(from.wrapping_add(hz)));
        let p = Patience::new(Some(hz), true);
        assert_eq!(p.seconds(), 10);
        let mut w = p.begin(0);
        assert!(w.goes_on(10 * hz - 1));
        assert!(!w.goes_on(10 * hz));
        // No rate: the counter is not asked, the looks are counted.
        let p = Patience::new(None, false);
        assert!(!p.timed() && p.seconds() == 1);
        let mut w = p.begin(0);
        let mut looks = 0u64;
        while w.goes_on(u64::MAX) {
            looks += 1;
        }
        assert_eq!(looks, Patience::LOOKS - 1);
        assert!(!w.goes_on(0));
    }

    /// A core that has the lock and asks for it again is told so at
    /// once: no wait, no number taken, and the lock goes on as it
    /// was for everybody else.
    #[test]
    fn a_core_that_has_the_lock_is_refused_it_at_once() {
        let lock = lock_from(u32::MAX);
        let held = lock.take(2, || false).unwrap();
        assert!(lock.held_by(2) && !lock.held_by(1));
        assert_eq!(
            lock.take(2, || panic!("it waited for itself")),
            Err(Lost::Again)
        );
        // No number was used up by asking.
        assert_eq!(lock.next.now(), 0);
        assert!(lock.give(held));
        assert!(!lock.held_by(2));
        // The numbers went round, and the lock is as good as before.
        let held = lock.take(2, || false).unwrap();
        assert_eq!(held.number(), 0);
        assert!(lock.give(held));
        assert!(lock.free());
        // A core with no name is not let in as nobody.
        assert_eq!(lock.take(u32::MAX, || false), Err(Lost::Unnamed));
        assert!(lock.free());
    }
}
