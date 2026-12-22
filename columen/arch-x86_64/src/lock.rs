//! What all cores share, behind the kernel's one lock (hardware layer
//! design §5c, H4-1). The lock's algorithm is
//! `columen_hal::lock::Ticket`, tested there with real threads; here
//! is the one step it cannot take in safe code: a reference that may
//! write, made from a shared one, while the lock is held.

use columen_hal::lock::{Held, Lost, Ticket};
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::AtomicU32;

/// A value every core can reach and one at a time can use.
#[derive(Debug)]
pub struct Locked<T> {
    lock: Ticket<AtomicU32>,
    inner: UnsafeCell<T>,
}

// SAFETY: the value is reached only through a `Guard`, and a guard
// is there only between a take of the ticket lock that succeeded and
// the give that follows it, which one core at a time is between. So
// sharing the `Locked` shares the value no more than sending it from
// core to core does.
unsafe impl<T: Send> Sync for Locked<T> {}

impl<T> Locked<T> {
    /// The value, with nobody holding it.
    pub const fn new(inner: T) -> Locked<T> {
        Locked {
            lock: Ticket::new(AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)),
            inner: UnsafeCell::new(inner),
        }
    }

    /// Take the lock for `core`, as [`Ticket::take`] does, and have
    /// the value until what is returned is dropped.
    ///
    /// # Errors
    /// As [`Ticket::take`]: the machine stops.
    pub fn lock(&self, core: u32, wait: impl FnMut() -> bool) -> Result<Guard<'_, T>, Lost> {
        let held = self.lock.take(core, wait)?;
        Ok(Guard {
            of: self,
            held: Some(held),
            here: PhantomData,
        })
    }

    /// Whether `core` holds the lock.
    pub fn held_by(&self, core: u32) -> bool {
        self.lock.held_by(core)
    }
}

/// The value, held. Dropping it gives the lock to the next core that
/// waits.
#[derive(Debug)]
pub struct Guard<'a, T> {
    of: &'a Locked<T>,
    held: Option<Held>,
    /// It stays on the core that took it: the lock has that core's
    /// name.
    here: PhantomData<*mut ()>,
}

impl<T> Deref for Guard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: this guard is the only one between its take and
        // its give, and the reference does not outlive it.
        unsafe { &*self.of.inner.get() }
    }
}

impl<T> DerefMut for Guard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as above, and the guard itself is borrowed for
        // writing, so this is the only reference made from it.
        unsafe { &mut *self.of.inner.get() }
    }
}

impl<T> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        if let Some(held) = self.held.take() {
            // A lock that does not take back what it gave was
            // written over. Nothing more is done to it here: it is
            // not served again, and the next core to ask stops the
            // machine after its wait, with the numbers.
            let _ = self.of.lock.give(held);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]
mod tests {
    extern crate std;
    use super::*;
    use std::sync::Arc;
    use std::thread;
    use std::vec::Vec;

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
                            .lock(core, || {
                                thread::yield_now();
                                true
                            })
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
        let guard = shared.lock(9, || false).unwrap();
        assert_eq!(*guard, (40_000, 5_000 * 28));
        // Held, it is not had again, by this core or another.
        assert_eq!(shared.lock(9, || false).err(), Some(Lost::Again));
        assert!(matches!(shared.lock(1, || false), Err(Lost::Stuck(_))));
    }
}
