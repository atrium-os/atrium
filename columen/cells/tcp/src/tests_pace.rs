//! The window against the formulas, and the round trip's time.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::cast_precision_loss,
    clippy::float_arithmetic
)]

extern crate std;

use crate::pace::Pace;
use crate::tests_parts::Chance;
use crate::trip::Trip;

const PACKET: u64 = 1460;

/// A window that was full for one round trip.
fn round(pace: &mut Pace, (upto, now): (&mut u64, &mut u64), trip: u64) {
    let window = pace.window();
    let next = *upto + 2 * window;
    let (mut left, packets) = (window, window.div_ceil(PACKET));
    while left > 0 {
        let bytes = left.min(PACKET);
        left -= bytes;
        *upto += bytes;
        *now += trip / packets;
        pace.grows(bytes, (*upto, next), (*now, Some(trip), trip));
    }
}

#[test]
fn it_doubles_and_then_follows_the_curve() {
    for trip in [20_000, 100_000] {
        let (mut upto, mut now) = (0, 0);
        let mut pace = Pace::new(PACKET);
        assert_eq!(pace.window(), 10 * PACKET);
        round(&mut pace, (&mut upto, &mut now), trip);
        assert_eq!(pace.window(), 20 * PACKET);
        while pace.window() < 1000 * PACKET {
            round(&mut pace, (&mut upto, &mut now), trip);
        }
        let top = pace.window() as f64 / PACKET as f64;
        pace.loses(pace.window());
        pace.is_repaired();
        let after = pace.window() as f64 / PACKET as f64;
        assert!((after - 0.7 * top).abs() < 1.0);
        let began = now;
        let k = (top * 0.3 / 0.4).cbrt();
        while (now - began) as f64 / 1e6 < 2.0 * k {
            round(&mut pace, (&mut upto, &mut now), trip);
            let time = (now - began) as f64 / 1e6;
            let plain = 0.4 * (time - k).powi(3) + top;
            // Reno is faster where round trips are short.
            let trips = time / (trip as f64 / 1e6);
            let back = (top - after) / 0.529;
            let reno = after + 0.529 * trips.min(back) + (trips - back).max(0.0);
            let want = plain.max(reno);
            let is = pace.window() as f64 / PACKET as f64;
            assert!(
                (is - want).abs() < 0.04 * want,
                "{trip}: {time} {is} {want}"
            );
        }
    }
}

#[test]
fn it_stops_doubling_when_trips_become_longer() {
    let (mut upto, mut now) = (0, 0);
    let mut pace = Pace::new(PACKET);
    for _ in 0..4 {
        round(&mut pace, (&mut upto, &mut now), 40_000);
    }
    let before = pace.window();
    for _ in 0..12 {
        round(&mut pace, (&mut upto, &mut now), 60_000);
    }
    // Twelve times double would be 4096 times.
    assert!(pace.window() < before * 12, "{} {before}", pace.window());
}

/// RFC 9406: eight trips of a round say it, if the shortest is longer than the
/// shortest before by an eighth.
#[test]
fn eight_longer_trips_slow_it_down() {
    for (trip, slow) in [(44_999, false), (45_000, true)] {
        let mut pace = Pace::new(PACKET);
        let (mut upto, mut now) = (0, 0);
        round(&mut pace, (&mut upto, &mut now), 40_000);
        // A round ends here, and the next one does not.
        upto += pace.window();
        pace.grows(0, (upto, u64::MAX), (now, None, 40_000));
        for n in 1..12 {
            let before = pace.window();
            pace.grows(PACKET, (upto + n, u64::MAX), (now, Some(trip), 40_000));
            let more = if slow && n > 8 { PACKET / 4 } else { PACKET };
            assert_eq!(pace.window() - before, more, "{trip} {n}");
        }
        // With a new beginning that is forgotten.
        pace.stops(true, 0);
        pace.grows(PACKET, (upto + 20, u64::MAX), (now, None, 40_000));
        assert_eq!(pace.window(), 2 * PACKET);
    }
}

/// RFC 9293 and 2861: after a silence it begins anew, up to most of where it
/// was.
#[test]
fn a_silence_is_followed_by_a_beginning() {
    let mut pace = Pace::new(PACKET);
    let (mut upto, mut now) = (0, 0);
    while pace.window() < 200 * PACKET {
        round(&mut pace, (&mut upto, &mut now), 20_000);
    }
    pace.loses(pace.window());
    pace.is_repaired();
    for _ in 0..200 {
        round(&mut pace, (&mut upto, &mut now), 20_000);
    }
    let was = pace.window();
    pace.was_quiet();
    assert_eq!(pace.window(), 10 * PACKET);
    for _ in 0..3 {
        round(&mut pace, (&mut upto, &mut now), 20_000);
    }
    assert_eq!(pace.window(), 80 * PACKET);
    while pace.window() < was * 3 / 4 {
        let before = pace.window();
        round(&mut pace, (&mut upto, &mut now), 20_000);
        let want = (2 * before).min(was * 3 / 4);
        assert!(pace.window() >= want, "{before} {}", pace.window());
    }
}

#[test]
fn repairs_keep_to_the_lower_window() {
    let mut pace = Pace::new(PACKET);
    let (mut upto, mut now) = (0, 0);
    while pace.window() < 100 * PACKET {
        round(&mut pace, (&mut upto, &mut now), 20_000);
    }
    let window = pace.window();
    let mut way = window - PACKET;
    pace.loses(way);
    assert!(pace.room(way) >= PACKET);
    let (mut arrived, mut sent) = (0, 0);
    while arrived < window - 2 * PACKET {
        way -= PACKET;
        arrived += PACKET;
        pace.repaired(PACKET);
        while pace.room(way) >= PACKET {
            pace.went(PACKET);
            way += PACKET;
            sent += PACKET;
            assert!(sent <= arrived + PACKET);
        }
    }
    let want = window * 7 / 10;
    assert!(way.abs_diff(want) <= 3 * PACKET, "{way} {want}");
    pace.is_repaired();
    assert!(pace.window().abs_diff(want) <= PACKET);
    // If most was lost, each answer brings at most one packet more.
    pace.loses(pace.window());
    let mut way = 5 * PACKET;
    for n in 0..5 {
        way -= PACKET;
        pace.repaired(PACKET);
        let mut went = 0;
        while pace.room(way) >= PACKET {
            pace.went(PACKET);
            (way, went) = (way + PACKET, went + 1);
        }
        assert_eq!(went, 2, "{n}");
    }
}

#[test]
fn a_loss_that_was_none_is_taken_back() {
    let mut pace = Pace::new(PACKET);
    let (mut upto, mut now) = (0, 0);
    for _ in 0..5 {
        round(&mut pace, (&mut upto, &mut now), 20_000);
    }
    let window = pace.window();
    pace.stops(true, window);
    assert_eq!(pace.window(), PACKET);
    pace.stops(false, PACKET);
    pace.was_none();
    assert_eq!(pace.window(), window);
    pace.loses(window);
    pace.was_none();
    assert!(!pace.repairs() && pace.window() == window);
    pace.was_quiet();
    assert_eq!(pace.window(), 10 * PACKET);
}

#[test]
fn whatever_comes_it_stays_within_bounds() {
    let mut chance = Chance(21);
    for longest in [1, 536, 1460, 65_535] {
        let mut pace = Pace::new(longest);
        let mut now = 0;
        for n in 0..20_000 {
            let bits = chance.below(40);
            now += chance.below(1 << bits);
            let any = chance.next() >> chance.below(64);
            match chance.below(40) {
                0 => pace.loses(any),
                1 => pace.stops(any % 2 == 0, any),
                2 => pace.was_none(),
                3 => pace.was_quiet(),
                4 | 5 => pace.is_repaired(),
                6 => pace.repaired(any),
                7 => pace.went(any),
                _ => pace.grows(any, (any, any), (now, Some(any), any)),
            }
            let _ = pace.room(any);
            assert!(pace.window() >= longest && pace.window() <= 1 << 30, "{n}");
        }
    }
}

#[test]
fn how_long_to_wait() {
    let mut trip = Trip::default();
    assert_eq!(
        (trip.long(0), trip.long(2), trip.probe(false)),
        (1_000_000, 4_000_000, 1_000_000)
    );
    trip.took(100_000);
    // RFC 6298: the mean and four times the spread, which is half at first.
    assert_eq!((trip.mean(), trip.long(0)), (100_000, 300_000));
    for _ in 0..200 {
        trip.took(100_000);
    }
    assert_eq!(trip.long(0), 200_000);
    assert_eq!(
        (trip.long(1), trip.long(40), trip.long(200)),
        (400_000, 64_000_000, 64_000_000)
    );
    trip.took(30_000);
    assert_eq!(trip.shortest(), 30_000);
    assert!(trip.mean() < 100_000 && trip.mean() > 90_000);
    for _ in 0..100 {
        trip.took(20);
    }
    assert!(trip.probe(false) < 3_000 && trip.probe(true) == 200_000);
}
