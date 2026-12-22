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

/// A counter several cores may add to at once.
pub trait Counter {
    /// Add one, and say what it was before. It goes round after the
    /// highest number.
    fn add(&self) -> u32;
    /// What it is now.
    fn now(&self) -> u32;
}

impl Counter for AtomicU32 {
    fn add(&self) -> u32 {
        self.fetch_add(1, Ordering::SeqCst)
    }
    fn now(&self) -> u32 {
        self.load(Ordering::SeqCst)
    }
}

/// The lock: the next number to hand out, and the number that has it
/// now. Free when the two are equal.
#[derive(Debug)]
pub struct Ticket<C> {
    next: C,
    serving: C,
}

/// The lock, held. Giving it back is the only thing to do with it.
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub struct Held(u32);

impl Held {
    /// The number it was taken with.
    #[must_use]
    pub const fn number(&self) -> u32 {
        self.0
    }
}

/// A wait for the lock that was given up: the number that waited and
/// the number that had the lock then. The waiting number is never
/// served now, so the lock is dead and the machine stops; this says
/// who to look at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stuck {
    /// The number that waited.
    pub waited: u32,
    /// The number that held the lock.
    pub serving: u32,
}

impl<C: Counter> Ticket<C> {
    /// A lock over two counters that are equal: nobody has it.
    pub const fn new(next: C, serving: C) -> Ticket<C> {
        Ticket { next, serving }
    }

    /// Take the lock. `wait` is called each time the lock is found
    /// with another number, and says whether to go on waiting.
    ///
    /// # Errors
    /// [`Stuck`] when `wait` says no.
    pub fn take(&self, mut wait: impl FnMut() -> bool) -> Result<Held, Stuck> {
        let mine = self.next.add();
        loop {
            let serving = self.serving.now();
            if serving == mine {
                return Ok(Held(mine));
            }
            if !wait() {
                return Err(Stuck {
                    waited: mine,
                    serving,
                });
            }
        }
    }

    /// Give the lock back: the next number has it. `false`, and
    /// nothing done, if `held` is not the number being served, which
    /// only a lock written over by something else can show.
    pub fn give(&self, held: Held) -> bool {
        if self.serving.now() != held.0 {
            return false;
        }
        self.serving.add();
        true
    }

    /// Whether nobody has it or waits for it, as far as one look can
    /// tell.
    pub fn free(&self) -> bool {
        self.next.now() == self.serving.now()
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
        Ticket::new(AtomicU32::new(start), AtomicU32::new(start))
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
                .map(|_| {
                    let (lock, count, order) = (lock.clone(), count.clone(), order.clone());
                    thread::spawn(move || {
                        for _ in 0..EACH {
                            let held = lock
                                .take(|| {
                                    thread::yield_now();
                                    true
                                })
                                .unwrap();
                            // Read, give others every chance, write.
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
        let held = lock.take(|| panic!("a free lock was waited for")).unwrap();
        assert_eq!(held.number(), 7);
        assert!(!lock.free());
        let mut looks = 0;
        let stuck = lock.take(|| {
            looks += 1;
            looks < 100
        });
        assert_eq!(
            stuck,
            Err(Stuck {
                waited: 8,
                serving: 7
            })
        );
        assert_eq!(looks, 100);
        // The number that gave up is never served: after the holder
        // gives the lock back it is that number's, and nobody else
        // gets it. The machine stops there; the lock does not hide it.
        assert!(lock.give(held));
        assert_eq!(
            lock.take(|| false),
            Err(Stuck {
                waited: 9,
                serving: 8
            })
        );
    }

    /// A lock whose counters were written over does not take back
    /// what it did not give.
    #[test]
    fn giving_back_a_lock_that_is_not_being_served_does_nothing() {
        let lock = lock_from(0);
        let held = lock.take(|| false).unwrap();
        // Something wrote the counter.
        lock.serving.store(5, Ordering::SeqCst);
        assert!(!lock.give(held));
        assert_eq!(lock.serving.now(), 5);
    }
}
