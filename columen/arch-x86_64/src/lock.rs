//! What all cores share, behind the kernel's one lock (hardware layer
//! design §5c, H4-1). The lock's algorithm is
//! `columen_hal::lock::Ticket`, tested there with real threads; here
//! is the one step it cannot take in safe code: a reference that may
//! write, made from a shared one, while the lock is held.

use columen_hal::lock::{Counter, Held, Lost, Ticket};
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::AtomicU32;

/// A value every core can reach and one at a time can use. The
/// lock's three words are `C`: in the kernel, atomics beside the
/// value.
#[derive(Debug)]
pub struct Locked<T, C = AtomicU32> {
    lock: Ticket<C>,
    inner: UnsafeCell<T>,
}

// SAFETY: the value is reached only through a `Guard`, and a guard
// is there only between a take of the ticket lock that succeeded and
// the give that follows it, which one core at a time is between. So
// sharing the `Locked` shares the value no more than sending it from
// core to core does; the lock's words are shared as they are.
unsafe impl<T: Send, C: Sync> Sync for Locked<T, C> {}

/// What a core does when the lock does not take back what the core
/// gave: the lock's words are not what the holder left there, so
/// something wrote them, and the machine stops. Never returns, and
/// never takes the lock.
pub trait Stop {
    /// Stop the machine; `core` is the one that held the lock.
    fn stop(self, core: u32) -> !;
}

impl<T> Locked<T> {
    /// The value, with nobody holding it.
    pub const fn new(inner: T) -> Locked<T> {
        Locked {
            lock: Ticket::new(AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)),
            inner: UnsafeCell::new(inner),
        }
    }
}

impl<T, C: Counter> Locked<T, C> {
    /// The value behind a lock whose words are the caller's.
    pub const fn over(lock: Ticket<C>, inner: T) -> Locked<T, C> {
        Locked {
            lock,
            inner: UnsafeCell::new(inner),
        }
    }

    /// Take the lock for `core`, as [`Ticket::take`] does, and have
    /// the value until what is returned is dropped. `stop` is what
    /// happens if the lock then refuses to be given back.
    ///
    /// # Errors
    /// As [`Ticket::take`]: the machine stops.
    pub fn lock<S: Stop>(
        &self,
        core: u32,
        wait: impl FnMut() -> bool,
        stop: S,
    ) -> Result<Guard<'_, T, S, C>, Lost> {
        let held = self.lock.take(core, wait)?;
        Ok(Guard {
            of: self,
            held: Some((held, stop)),
            core,
            here: PhantomData,
        })
    }

    /// Whether `core` holds the lock. A core asks this of itself on
    /// every way out of the kernel: it must not.
    pub fn held_by(&self, core: u32) -> bool {
        self.lock.held_by(core)
    }
}

/// The value, held. Dropping it gives the lock to the next core that
/// waits.
#[derive(Debug)]
pub struct Guard<'a, T, S: Stop, C: Counter = AtomicU32> {
    of: &'a Locked<T, C>,
    held: Option<(Held, S)>,
    core: u32,
    /// It stays on the core that took it: the lock has that core's
    /// name.
    here: PhantomData<*mut ()>,
}

impl<T, S: Stop, C: Counter> Deref for Guard<'_, T, S, C> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: this guard is the only one between its take and
        // its give, and the reference does not outlive it.
        unsafe { &*self.of.inner.get() }
    }
}

impl<T, S: Stop, C: Counter> DerefMut for Guard<'_, T, S, C> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above, and the guard itself is borrowed for
        // writing, so this is the only reference made from it.
        unsafe { &mut *self.of.inner.get() }
    }
}

impl<T, S: Stop, C: Counter> Drop for Guard<'_, T, S, C> {
    fn drop(&mut self) {
        if let Some((held, stop)) = self.held.take() {
            if !self.of.lock.give(held) {
                stop.stop(self.core);
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::arithmetic_side_effects, clippy::panic)]
mod tests {
    extern crate std;
    use super::*;
    use std::sync::Arc;
    use std::thread;
    use std::vec::Vec;

    struct Never;
    impl Stop for Never {
        fn stop(self, core: u32) -> ! {
            panic!("stopped by core {core}");
        }
    }

    /// Eight threads each add to a plain number through the guard,
    /// in two steps with a pause between: nothing is lost, and the
    /// lock is free at the end.
    #[test]
    fn the_value_is_one_cores_at_a_time() {
        let shared = Arc::new(Locked::new((0u64, 0u64)));
        let threads: Vec<_> = (0..8u32)
            .map(|core| {
                let shared = shared.clone();
                thread::spawn(move || {
                    for _ in 0..5_000 {
                        let mut guard = shared
                            .lock(
                                core,
                                || {
                                    thread::yield_now();
                                    true
                                },
                                Never,
                            )
                            .unwrap();
                        assert!(shared.held_by(core));
                        let was = guard.0;
                        thread::yield_now();
                        guard.0 = was + 1;
                        guard.1 += u64::from(core);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let guard = shared.lock(9, || false, Never).unwrap();
        assert_eq!(*guard, (40_000, 5_000 * 28));
        // Held, it is not had again, by this core or another.
        assert_eq!(shared.lock(9, || false, Never).err(), Some(Lost::Again));
        assert!(matches!(
            shared.lock(1, || false, Never),
            Err(Lost::Stuck(_))
        ));
        drop(guard);
        assert!(!shared.held_by(9));
    }

    /// A lock whose words were written while it was held does not
    /// take back what was given: the core that gives stops the
    /// machine there, and does not leave it to the next that waits.
    #[test]
    fn a_lock_written_over_stops_the_core_that_gives_it_back() {
        let words = [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)];
        let [next, serving, holder] = &words;
        let shared = Locked::over(Ticket::new(next, serving, holder), 0u64);
        let mut guard = shared.lock(4, || false, Never).unwrap();
        *guard += 1;
        serving.store(9, core::sync::atomic::Ordering::SeqCst);
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(guard)));
        let said = stopped.unwrap_err();
        assert_eq!(
            said.downcast_ref::<std::string::String>()
                .map(|s| s.as_str()),
            Some("stopped by core 4")
        );
        // Given back in order, nothing stops.
        let shared = Locked::new(0u64);
        drop(shared.lock(4, || false, Never).unwrap());
        assert!(!shared.held_by(4));
    }
}
