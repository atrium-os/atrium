//! A program's tables: fixed rows in its static data that one owner
//! takes, once.
//!
//! They are not in the program's file and take no room on a stack. A
//! table that is not taken holds nothing that can be read.

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicBool, Ordering};

/// `N` rows, for a `static`.
pub struct Rows<T, const N: usize> {
    taken: AtomicBool,
    rows: UnsafeCell<[MaybeUninit<T>; N]>,
}

// SAFETY: the rows are reached through `take` alone, which gives them
// to one caller of all threads; that moves them to its thread, which
// `T: Send` allows.
unsafe impl<T: Send, const N: usize> Sync for Rows<T, N> {}

impl<T, const N: usize> Rows<T, N> {
    /// Rows nobody has taken.
    #[must_use]
    #[allow(clippy::new_without_default, reason = "for a `static` alone")]
    pub const fn new() -> Rows<T, N> {
        Rows {
            taken: AtomicBool::new(false),
            rows: UnsafeCell::new([const { MaybeUninit::uninit() }; N]),
        }
    }

    /// The rows, each of them `row`. Nothing for whoever comes second.
    #[must_use]
    #[allow(clippy::mut_from_ref, reason = "given out once")]
    pub fn take(&'static self, row: T) -> Option<&'static mut [T]>
    where
        T: Copy,
    {
        self.take_each(|| row)
    }

    /// The rows, each of them made by `row`. Nothing for whoever comes
    /// second.
    #[must_use]
    #[allow(clippy::mut_from_ref, reason = "given out once")]
    pub fn take_each(&'static self, mut row: impl FnMut() -> T) -> Option<&'static mut [T]> {
        if self.taken.swap(true, Ordering::Relaxed) {
            return None;
        }
        // SAFETY: only the first caller there ever is comes here, and
        // nothing else makes a reference to them.
        let rows = unsafe { &mut *self.rows.get() };
        for place in rows.iter_mut() {
            place.write(row());
        }
        // SAFETY: each of them was just written.
        Some(unsafe { rows.assume_init_mut() })
    }
}

#[cfg(test)]
mod tests {
    use super::Rows;

    #[test]
    fn rows_are_taken_once() {
        static ROWS: Rows<u16, 5> = Rows::new();
        let mut rows = ROWS.take(7);
        assert_eq!(rows.as_deref(), Some(&[7; 5][..]));
        if let Some(last) = rows.as_mut().and_then(|r| r.last_mut()) {
            *last = 9;
        }
        assert!(ROWS.take(7).is_none());
        assert_eq!(rows.as_deref(), Some(&[7, 7, 7, 7, 9][..]));
    }
}
