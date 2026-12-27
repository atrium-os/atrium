//! The slot account and the clock.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    missing_docs
)]

use columen_abi::rate::Rate;
use columen_abi::SlotAddr;
use columen_rt::clock::{Clock, WORDS};
use columen_rt::slots::Slots;
use std::sync::atomic::{AtomicU64, Ordering};

#[test]
fn slots_are_handed_out_once_and_never_the_kernels() {
    assert!(Slots::new(None, 0, 8).is_none());
    assert!(Slots::new(None, 8, 8).is_none());
    assert!(Slots::new(None, 9, 8).is_none());
    assert!(Slots::new(None, 1, (1 << 14) + 1).is_none());
    assert!(Slots::new(Some(u32::MAX), 1, 8).is_none());

    let mut slots = Slots::new(None, 60, 70).unwrap();
    assert_eq!(slots.free(), 10);
    let mut seen = Vec::new();
    while let Some((index, address)) = slots.take() {
        assert_eq!(address, SlotAddr::root(index));
        assert!((60..70).contains(&index) && !seen.contains(&index));
        seen.push(index);
    }
    assert_eq!(seen.len(), 10);
    assert_eq!(slots.free(), 0);
    assert!(slots.take().is_none());
    // Given back, a slot is handed out again; one never handed out,
    // or outside the range, or given back twice, is not.
    assert!(slots.give_back(63));
    assert!(!slots.give_back(63));
    assert!(!slots.give_back(59));
    assert!(!slots.give_back(70));
    assert_eq!(slots.free(), 1);
    assert_eq!(slots.take().map(|(i, _)| i), Some(63));
    assert!(slots.take().is_none());

    // A second-level CNode's slots carry its place in the root CNode.
    let mut slots = Slots::new(Some(12), 1, 1 << 14).unwrap();
    assert_eq!(slots.free(), (1 << 14) - 1);
    assert_eq!(slots.take(), Some((1, SlotAddr::within(12, 1).unwrap())));
    let mut count = 1;
    while slots.take().is_some() {
        count += 1;
    }
    assert_eq!(count, (1 << 14) - 1);
}

fn page(rate: Rate) -> [AtomicU64; WORDS] {
    rate.words().map(AtomicU64::new)
}

#[test]
fn a_deadline_is_a_count_of_the_kernels_time() {
    let hz = 3_000_000_000;
    let mut rate = Rate::of(hz).unwrap();
    let words = page(rate);
    let clock = Clock::over(&words);
    assert_eq!(clock.rate(), Some(rate));
    // One millisecond is three million counts, after now.
    assert_eq!(clock.after(1000, 1_000_000), Some(1000 + 3_000_000));
    // A part of a count is a whole count: never early.
    assert_eq!(clock.after(1000, 1), Some(1000 + 3));
    // Never the two values that are no deadline.
    assert_eq!(clock.after(0, 0), Some(1));
    assert_eq!(clock.after(u64::MAX - 5, 1_000_000), Some(u64::MAX - 1));
    assert_eq!(clock.after(5, u64::MAX), Some(u64::MAX - 1));

    // The kernel's offset is in the deadline: it counts the time the
    // machine ran.
    rate.offset = 500;
    rate.version = 4;
    let words = page(rate);
    assert_eq!(
        Clock::over(&words).after(1000, 1_000_000),
        Some(1500 + 3_000_000)
    );

    // A page being written, or none, gives no deadline.
    words[0].store(5, Ordering::Relaxed);
    assert_eq!(Clock::over(&words).rate(), None);
    assert_eq!(Clock::over(&words).after(1000, 1), None);
    let none: [AtomicU64; WORDS] = std::array::from_fn(|_| AtomicU64::new(0));
    assert_eq!(Clock::over(&none).rate(), None);
}
