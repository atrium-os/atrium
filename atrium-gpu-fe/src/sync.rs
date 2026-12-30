// Synchronization primitives for `atrium-gpu-fe`.
//
// Invariants (docs/spec/atrium-gpu-abi-v3.md §2.3):
//   - Lock hierarchy is strictly:
//     accounts_sx -> leases_sx -> bo.seal_sx -> vm.bind_sx -> bo.state_mtx -> syncobj.mtx -> hw.sc_lock.
//   - Never hold any lock across usercopy (`copyin`/`copyout`) or blocking waits.
//   - Zero `crate::` paths so this module compiles both under Cargo and as a
//     `#[path = "..."]` submodule inside FreeBSD `kmod.rust.mk` crates.
//
// Under `#[cfg(not(atrium_kmod))]`, uses `std::sync::{Mutex, RwLock}` so host
// tests exercise real blocking/contention semantics.
// Under `#[cfg(atrium_kmod)]`, this Step 2b.1 standalone compile-check scaffold
// provides pure `core` lock types; before any FreeBSD `.ko` links `atrium-gpu-fe`
// in Step 2b.3, `imp` MUST bind `kpi::sync::{MtxLock, SxLock}` (never shipping
// busy-spinlocks for sleepable `FeSx` locks inside a kernel module).

#[cfg(not(atrium_kmod))]
mod imp {
    use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

    /// Non-sleepable leaf mutex (`mtx(9)` semantics).
    #[derive(Debug)]
    pub struct FeMtx<T>(Mutex<T>);

    impl<T> FeMtx<T> {
        pub const fn new(val: T) -> Self {
            Self(Mutex::new(val))
        }

        pub fn lock(&self) -> MutexGuard<'_, T> {
            self.0.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    /// Sleepable shared/exclusive lock (`sx(9)` semantics).
    #[derive(Debug)]
    pub struct FeSx<T>(RwLock<T>);

    impl<T> FeSx<T> {
        pub const fn new(val: T) -> Self {
            Self(RwLock::new(val))
        }

        pub fn read(&self) -> RwLockReadGuard<'_, T> {
            self.0.read().unwrap_or_else(|e| e.into_inner())
        }

        pub fn write(&self) -> RwLockWriteGuard<'_, T> {
            self.0.write().unwrap_or_else(|e| e.into_inner())
        }
    }
}

#[cfg(atrium_kmod)]
mod imp {
    use core::cell::UnsafeCell;
    use core::ops::{Deref, DerefMut};
    use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    /// Pure `core`-only exclusive lock for `#![no_std]` builds.
    pub struct FeMtx<T> {
        locked: AtomicBool,
        data: UnsafeCell<T>,
    }

    // SAFETY: Access to `data` is exclusively serialized by `locked` using
    // Acquire on lock and Release on unlock; `T: Send` allows cross-thread access.
    unsafe impl<T: Send> Send for FeMtx<T> {}
    // SAFETY: Same synchronization invariant as `Send`.
    unsafe impl<T: Send> Sync for FeMtx<T> {}

    pub struct FeMtxGuard<'a, T> {
        lock: &'a FeMtx<T>,
    }

    impl<T> FeMtx<T> {
        pub const fn new(val: T) -> Self {
            Self {
                locked: AtomicBool::new(false),
                data: UnsafeCell::new(val),
            }
        }

        pub fn lock(&self) -> FeMtxGuard<'_, T> {
            while self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                core::hint::spin_loop();
            }
            FeMtxGuard { lock: self }
        }
    }

    impl<T> Deref for FeMtxGuard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            // SAFETY: Guard holds exclusive lock on `self.lock`.
            unsafe { &*self.lock.data.get() }
        }
    }

    impl<T> DerefMut for FeMtxGuard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            // SAFETY: Guard holds exclusive lock on `self.lock`.
            unsafe { &mut *self.lock.data.get() }
        }
    }

    impl<T> Drop for FeMtxGuard<'_, T> {
        fn drop(&mut self) {
            self.lock.locked.store(false, Ordering::Release);
        }
    }

    /// Pure `core`-only shared/exclusive lock (`state == 0` unlocked, `> 0` readers, `-1` writer).
    pub struct FeSx<T> {
        state: AtomicI32,
        data: UnsafeCell<T>,
    }

    // SAFETY: Readers hold `state > 0` (shared `&T`) and writers hold `state == -1`
    // (exclusive `&mut T`) with Acquire/Release ordering.
    unsafe impl<T: Send> Send for FeSx<T> {}
    // SAFETY: Same reader-writer invariant as `Send`, requiring `T: Send + Sync`.
    unsafe impl<T: Send + Sync> Sync for FeSx<T> {}

    pub struct FeSxReadGuard<'a, T> {
        lock: &'a FeSx<T>,
    }

    pub struct FeSxWriteGuard<'a, T> {
        lock: &'a FeSx<T>,
    }

    impl<T> FeSx<T> {
        pub const fn new(val: T) -> Self {
            Self {
                state: AtomicI32::new(0),
                data: UnsafeCell::new(val),
            }
        }

        pub fn read(&self) -> FeSxReadGuard<'_, T> {
            loop {
                let s = self.state.load(Ordering::Relaxed);
                if s >= 0 && s < i32::MAX {
                    if self
                        .state
                        .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
                        .is_ok()
                    {
                        return FeSxReadGuard { lock: self };
                    }
                }
                core::hint::spin_loop();
            }
        }

        pub fn write(&self) -> FeSxWriteGuard<'_, T> {
            while self
                .state
                .compare_exchange_weak(0, -1, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
            {
                core::hint::spin_loop();
            }
            FeSxWriteGuard { lock: self }
        }
    }

    impl<T> Deref for FeSxReadGuard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            // SAFETY: Guard holds a shared reader count (`state > 0`).
            unsafe { &*self.lock.data.get() }
        }
    }

    impl<T> Drop for FeSxReadGuard<'_, T> {
        fn drop(&mut self) {
            self.lock.state.fetch_sub(1, Ordering::Release);
        }
    }

    impl<T> Deref for FeSxWriteGuard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            // SAFETY: Guard holds exclusive write lock (`state == -1`).
            unsafe { &*self.lock.data.get() }
        }
    }

    impl<T> DerefMut for FeSxWriteGuard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            // SAFETY: Guard holds exclusive write lock (`state == -1`).
            unsafe { &mut *self.lock.data.get() }
        }
    }

    impl<T> Drop for FeSxWriteGuard<'_, T> {
        fn drop(&mut self) {
            self.lock.state.store(0, Ordering::Release);
        }
    }

    impl<T> core::fmt::Debug for FeMtx<T> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("FeMtx(..)")
        }
    }

    impl<T> core::fmt::Debug for FeSx<T> {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("FeSx(..)")
        }
    }
}

pub use self::imp::{FeMtx, FeSx};
