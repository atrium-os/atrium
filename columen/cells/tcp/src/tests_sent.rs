//! What is lost, on a simulated way that says what really was.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use crate::gaps::Piece;
use crate::sent::{Sent, MOST_SENT};
use crate::tests_parts::Chance;
use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

type Answer = (u64, Vec<Option<Piece>>);

const PACKET: u64 = 1000;
const TICK: u64 = 100;
/// One way, in ticks.
const WAY: u64 = 100;
const TRIP: u64 = 2 * WAY * TICK;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Is {
    Away,
    Dropped,
    There,
}

/// How a way went.
#[derive(Default, Debug)]
struct Went {
    /// Sent again though it wasn't lost.
    needless: u64,
    again: u64,
    /// Nothing more to hear of, with something missing.
    stood: u64,
    dropped: u64,
}

/// `packets` over a way that loses `drops` in 1000, and holds `late` in 1000
/// back for `by` ticks; `answers` in 1000 are lost.
fn way(
    chance: &mut Chance,
    packets: u64,
    (drops, answers): (u64, u64),
    (late, by): (u64, u64),
) -> Went {
    let mut sent = Sent::new();
    let mut is = vec![Is::Away; packets as usize];
    let mut there = vec![false; packets as usize];
    // By when it comes: packets, and answers.
    let mut going: BTreeMap<(u64, u64), u64> = BTreeMap::new();
    let mut back: BTreeMap<(u64, u64), Answer> = BTreeMap::new();
    let (mut next, mut count, mut heard) = (0, 0, 0);
    let mut went = Went::default();
    for tick in 0..packets * 200 {
        let now = tick * TICK;
        while let Some(entry) = going.first_entry().filter(|e| e.key().0 <= tick) {
            let packet = entry.remove();
            there[packet as usize] = true;
            is[packet as usize] = Is::There;
            let run = |from: u64| {
                (from..packets)
                    .find(|n| !there[*n as usize])
                    .unwrap_or(packets)
            };
            let upto = run(0);
            let mut pieces = Vec::new();
            // The one that this packet belongs to first, then others.
            let begin = (0..=packet)
                .rev()
                .find(|n| !there[*n as usize])
                .map_or(0, |n| n + 1);
            if begin > upto {
                pieces.push(Some((begin * PACKET, run(packet) * PACKET)));
            }
            let mut at = upto;
            while pieces.len() < 3 {
                let Some(from) = (at..packets).find(|n| there[*n as usize]) else {
                    break;
                };
                at = run(from);
                let piece = Some((from * PACKET, at * PACKET));
                if !pieces.contains(&piece) {
                    pieces.push(piece);
                }
            }
            count += 1;
            if chance.below(1000) >= answers {
                back.insert((tick + WAY, count), (upto * PACKET, pieces));
            }
        }
        while let Some(entry) = back.first_entry().filter(|e| e.key().0 <= tick) {
            let (upto, pieces) = entry.remove();
            sent.arrived(upto, &pieces, (now, TRIP));
            heard = tick;
        }
        if sent.upto() == packets * PACKET {
            return went;
        }
        let _ = sent.looks((now, TRIP), PACKET);
        if tick - heard > 4 * WAY {
            went.stood += 1;
            sent.all_lost(next * PACKET);
            heard = tick;
        }
        if sent.on_the_way(next * PACKET) >= 60 * PACKET {
            continue;
        }
        let (packet, again) = match sent.first_lost() {
            Some((from, _)) => (from / PACKET, true),
            None if next < packets => (next, false),
            None => continue,
        };
        if again {
            went.again += 1;
            went.needless += u64::from(is[packet as usize] != Is::Dropped);
        } else {
            next += 1;
        }
        sent.goes((packet * PACKET, (packet + 1) * PACKET), again, (now, TRIP));
        if chance.below(1000) < drops {
            is[packet as usize] = Is::Dropped;
            went.dropped += 1;
        } else {
            is[packet as usize] = Is::Away;
            let more = if chance.below(1000) < late { by } else { 0 };
            count += 1;
            going.insert((tick + WAY + more, count), packet);
        }
    }
    // It never arrived.
    went.stood = u64::MAX;
    went
}

#[test]
fn only_what_is_lost_goes_again() {
    let mut chance = Chance(11);
    let mut all = Went::default();
    for drops in [0, 1, 10, 50, 100] {
        for _ in 0..8 {
            let went = way(&mut chance, 600, (drops, 0), (0, 0));
            all.stood += went.stood;
            all.dropped += went.dropped;
            if went.stood == 0 {
                assert_eq!((went.needless, went.again), (0, went.dropped), "{drops}");
            }
        }
    }
    // Only where nothing came after it does it need the long wait.
    assert!(all.dropped > 300 && all.stood <= 12, "{all:?}");
}

#[test]
fn lost_answers_cost_little() {
    let mut chance = Chance(12);
    for _ in 0..8 {
        let went = way(&mut chance, 600, (20, 300), (0, 0));
        assert!(went.stood < 10, "{went:?}");
        // After a long wait all goes again, as what was heard may be void.
        assert!(went.needless <= 3 + 60 * went.stood, "{went:?}");
    }
}

#[test]
fn a_way_that_mixes_them_up_is_learnt() {
    let mut chance = Chance(13);
    for _ in 0..8 {
        // Later by less than a quarter of the round trip.
        let went = way(&mut chance, 2000, (0, 0), (50, 40));
        assert!(went.needless <= 12 && went.stood == 0, "{went:?}");
    }
}

#[test]
fn small_packets_need_no_more_memory() {
    // C-TCP-1: 4 MiB in packets of 536 bytes, each other one lost.
    let many = (4 << 20) / 536;
    let mut sent = Sent::new();
    for n in 0..many {
        sent.goes((n * 536, (n + 1) * 536), false, (n * 2000, TRIP));
    }
    assert!(core::mem::size_of::<Sent>() <= 2200);
    let mut lost = 0;
    let mut now = many * 2000;
    // From the last to the first, so that it has as many pieces as it can.
    for n in (1..many).rev().step_by(2) {
        now += 10;
        sent.arrived(0, &[Some((n * 536, (n + 1) * 536))], (now, TRIP));
        let _ = sent.looks((now, TRIP), 536);
        while let Some(piece) = sent.first_lost() {
            let piece = (piece.0, piece.1.min(piece.0 + 536));
            sent.goes(piece, true, (now, TRIP));
            lost += 1;
        }
    }
    assert!(lost >= MOST_SENT, "{lost}");
    let news = sent.arrived(many * 536, &[], (now, TRIP));
    assert!(news.goes_on && sent.on_the_way(many * 536) == 0);
    assert_eq!((sent.first_lost(), sent.last()), (None, None));
}

/// The two oldest become one that spans what went between them: that is not
/// lost before its own time.
#[test]
fn what_went_between_two_has_its_own_time() {
    const ALL: u64 = 100 * PACKET;
    let mut sent = Sent::new();
    let far = 2 * TRIP;
    sent.goes((0, ALL), false, (0, TRIP));
    // The first and the last packet go again, and then one between them.
    let (first, last) = ((0, PACKET), (ALL - PACKET, ALL));
    let middle = (50 * PACKET, 51 * PACKET);
    sent.goes(first, true, (far, TRIP));
    sent.goes(last, true, (2 * far, TRIP));
    sent.goes(middle, true, (3 * far, TRIP));
    // So many others that there are no places left, and one more each time.
    let (mut next, mut now) = (ALL, 3 * far);
    for _ in 0..MOST_SENT {
        now += far;
        // Not one after the other, so that each has a place of its own.
        sent.goes((next, next + PACKET), false, (now, TRIP));
        next += 2 * PACKET;
    }
    // What went after the last of the two has arrived, but not what went
    // after the middle one.
    let came = (20 * PACKET, 21 * PACKET);
    let _ = sent.arrived(0, &[Some(came)], (now, TRIP));
    let _ = sent.looks((now + 100 * TRIP, TRIP), PACKET);
    let lost = sent.first_lost();
    assert!(
        lost.is_none_or(|lost| lost.1 <= middle.0 || middle.1 <= lost.0),
        "{lost:?}"
    );
}

/// Ten packets that went soon one after the other have one place. The time of
/// each is about its own.
#[test]
fn a_part_has_about_its_own_time() {
    let mut sent = Sent::new();
    let gap = TRIP / 1000;
    for n in 0..10 {
        sent.goes((n * PACKET, (n + 1) * PACKET), false, (n * gap, TRIP));
    }
    for (n, upto) in [(4, 5), (9, 10)] {
        let news = sent.arrived(upto * PACKET, &[], (TRIP + n * gap, TRIP));
        let took = news.took.unwrap();
        assert!(took.abs_diff(TRIP) <= gap, "{n}: {took}");
    }
}

/// Once something came after what went after it, it waits a little longer
/// before it says that something is lost.
#[test]
fn who_comes_late_once_is_waited_for() {
    for mixes in [false, true] {
        let mut sent = Sent::new();
        let far = TRIP;
        for n in 0..10 {
            sent.goes((n * PACKET, (n + 1) * PACKET), false, (n * far, TRIP));
        }
        let piece = |n: u64| [Some((n * PACKET, (n + 1) * PACKET))];
        let order = if mixes { [5, 3, 6] } else { [3, 5, 6] };
        let now = 6 * far + TRIP;
        for n in order {
            let _ = sent.arrived(0, &piece(n), (now, TRIP));
        }
        // The fourth would have to come now, if it is as fast as the sixth.
        let at = 4 * far + TRIP;
        let _ = sent.looks((at, TRIP), PACKET);
        let lost = sent.first_lost();
        assert_eq!(lost.map(|lost| lost.0), Some(0));
        let _ = sent.arrived(3 * PACKET, &[], (now, TRIP));
        assert_eq!(sent.first_lost().is_none(), mixes);
    }
}

#[test]
fn nothing_was_lost_after_all() {
    let mut sent = Sent::new();
    sent.goes((0, 9 * PACKET), false, (0, TRIP));
    sent.all_lost(9 * PACKET);
    assert_eq!(sent.first_lost(), Some((0, 9 * PACKET)));
    sent.none_lost(9 * PACKET, TRIP);
    assert_eq!(sent.first_lost(), None);
    assert_eq!(sent.on_the_way(9 * PACKET), 9 * PACKET);
}
