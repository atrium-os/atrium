//! The rate page's arithmetic and its reading (kernel design §8.1).

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::as_conversions
)]

use columen_abi::rate::{Rate, MOST_READS, MOST_SHIFT, SECOND};

const RATES: [u64; 9] = [
    1,
    1000,
    32_768,
    24_000_000,
    SECOND,
    2_995_200_000,
    4_399_999_000,
    19_200_000_000,
    u64::MAX,
];

#[test]
fn a_rate_makes_a_second_of_a_seconds_counts() {
    for hz in RATES {
        let rate = Rate::of(hz).unwrap();
        assert!(
            rate.shift <= MOST_SHIFT && rate.multiplier >= 1 << 62,
            "{hz}"
        );
        assert_eq!(rate.nanoseconds(0), 0);
        // Short of the true time by less than a nanosecond and a
        // part in 2^62, never over it.
        for seconds in [1u64, 60, 86_400, 365 * 86_400] {
            let Some(count) = hz.checked_mul(seconds) else {
                continue;
            };
            let exact = seconds * SECOND;
            let said = rate.nanoseconds(count);
            assert!(
                said <= exact && exact - said <= 1 + (exact >> 62),
                "{hz} {seconds}"
            );
        }
    }
    assert_eq!(Rate::of(0), None);
}

#[test]
fn the_time_never_goes_back_as_the_counter_goes_on() {
    for hz in RATES {
        let rate = Rate::of(hz).unwrap();
        let mut count = 0u64;
        let mut last = 0u64;
        let mut step = 1u64;
        while let Some(next) = count.checked_add(step) {
            let said = rate.nanoseconds(next);
            // Until the nanoseconds themselves no longer fit.
            let exact = u128::from(next) * u128::from(SECOND) / u128::from(hz);
            if exact > u128::from(u64::MAX) {
                break;
            }
            assert!(said >= last, "{hz} {next}");
            last = said;
            count = next;
            step = step.saturating_mul(3);
        }
    }
}

#[test]
fn an_offset_takes_up_a_jump_of_the_counter() {
    let mut rate = Rate::of(4_399_999_000).unwrap();
    let before = rate.nanoseconds(1 << 40);
    // The counter began again at nought: the offset is what it
    // had counted.
    rate.offset = 1 << 40;
    assert_eq!(rate.nanoseconds(0), before);
    // A deadline is a count of the kernel's time: the counter's and
    // the offset, never past the most.
    assert_eq!(rate.time(5), (1 << 40) + 5);
    assert_eq!(rate.time(u64::MAX - 1), u64::MAX);
    // A count near the counter's end and an offset: the sum is taken
    // in 128 bits and does not wrap to a small one, so time goes on.
    let hz = 4_399_999_000u64;
    rate.offset = 1 << 40;
    let near = u64::MAX - 5;
    let low = rate.nanoseconds(near - (1 << 40) - hz);
    let far = rate.nanoseconds(near);
    let between = ((1u128 << 40) + u128::from(hz)) * u128::from(SECOND) / u128::from(hz);
    let between = u64::try_from(between).unwrap();
    assert!(far > low);
    assert!((between - 2..=between + 2).contains(&(far - low)));
}

#[test]
fn a_page_is_read_as_it_was_written_and_not_while_it_is_written() {
    let rate = Rate::of(2_995_200_000).unwrap();
    let words = rate.words();
    assert_eq!(Rate::read(|n| words[n]), Some(rate));
    // Odd at the first look, then written: read at the second.
    let looks = core::cell::Cell::new(0u32);
    let read = Rate::read(|n| {
        if n == 0 {
            looks.set(looks.get() + 1);
            if looks.get() == 1 {
                return 3;
            }
        }
        words[n]
    });
    assert_eq!(read, Some(rate));
    // Changed between the two looks: started over.
    let looks = core::cell::Cell::new(0u32);
    let read = Rate::read(|n| {
        if n == 0 {
            looks.set(looks.get() + 1);
            if looks.get() == 2 {
                return 4;
            }
        }
        words[n]
    });
    assert_eq!(read, Some(rate));
    assert_eq!(looks.get(), 4);
    // Written for ever: given up, after the readings it has.
    let looks = core::cell::Cell::new(0u32);
    let read = Rate::read(|n| {
        looks.set(looks.get() + 1);
        if n == 0 {
            1
        } else {
            words[n]
        }
    });
    assert_eq!((read, looks.get()), (None, MOST_READS));
    // Words no kernel writes.
    for (place, word) in [(0, 0), (1, 0), (2, 98), (2, 1 << 32), (4, 0)] {
        let mut bad = words;
        bad[place] = word;
        assert_eq!(Rate::read(|n| bad[n]), None, "{place}");
    }
    // A page of nothing.
    assert_eq!(Rate::read(|_| 0), None);
}
