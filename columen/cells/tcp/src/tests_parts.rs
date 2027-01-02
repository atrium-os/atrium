//! Numbers, pieces and heads, each against a plainer account.

#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use crate::gaps::{Full, Piece, Pieces};
use crate::numbers::Start;
use crate::rings::Ring;
use crate::segment::{Options, Segment, LEAST, MOST};
use std::collections::BTreeSet;
use std::vec::Vec;

pub(crate) struct Chance(pub u64);

impl Chance {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub(crate) fn below(&mut self, below: u64) -> u64 {
        (self.next() >> 8) % below
    }
}

#[test]
fn a_number_is_the_nearest_count() {
    let mut chance = Chance(7);
    let half = 1u64 << 31;
    for start in [0, 1, 1 << 31, u32::MAX, 0x1234_5678] {
        let start = Start(start);
        assert_eq!((start.number(0), start.number(1 << 32)), (start.0, start.0));
        for _ in 0..1000 {
            let near = chance.below(1 << 40);
            let by = chance.below(half);
            let (ahead, behind) = (near + by, near.checked_sub(by));
            assert_eq!(start.count(start.number(ahead), near), Some(ahead));
            if let Some(behind) = behind {
                assert_eq!(start.count(start.number(behind), near), Some(behind));
            }
        }
        // Just the half is behind, and what is before the beginning is none.
        let far = start.number(half);
        assert_eq!(start.count(far, 0), None);
        assert_eq!(start.count(far, half * 2), Some(half));
        assert_eq!(start.count(start.number(0).wrapping_sub(1), 0), None);
        assert_eq!(
            start.count(start.number(u64::MAX).wrapping_add(1), u64::MAX),
            None
        );
    }
}

/// Against a set of all counts that are there.
#[test]
fn pieces_are_what_was_put() {
    let mut chance = Chance(0x1357_9bdf);
    let mut full = 0;
    for _ in 0..400 {
        let mut pieces = Pieces::<5>::NONE;
        let mut plain: BTreeSet<u64> = BTreeSet::new();
        for _ in 0..40 {
            let from = chance.below(90);
            let piece = (from, from + chance.below(12));
            let before = pieces;
            let mut next = plain.clone();
            next.extend(piece.0..piece.1);
            match pieces.put(piece) {
                Ok(new) => {
                    assert_eq!(new, (next.len() - plain.len()) as u64);
                    plain = next;
                }
                Err(Full) => {
                    full += 1;
                    assert!(runs(&next).len() > 5);
                    assert_eq!(pieces, before);
                }
            }
            assert_eq!(pieces.all(), runs(&plain));
            assert_eq!(pieces.sum(), plain.len() as u64);
            let (a, b) = (chance.below(100), chance.below(100));
            let lacks: Vec<u64> = (a..b).filter(|n| !plain.contains(n)).collect();
            let first = lacks.first().map(|first| {
                let many = lacks.iter().zip(*first..).take_while(|(a, b)| **a == *b);
                (*first, first + many.count() as u64)
            });
            assert_eq!(pieces.lacks((a, b)), first, "{a}..{b} of {plain:?}");
            assert_eq!(pieces.with(a).is_some(), plain.contains(&a));
            if chance.below(8) == 0 {
                let count = chance.below(40);
                pieces.drops(count);
                plain = plain.split_off(&count);
                assert_eq!(pieces.all(), runs(&plain));
                let count = chance.below(40);
                let reached = (count..).find(|n| !plain.contains(n)).unwrap();
                assert_eq!(pieces.up_to(count), reached);
                plain = plain.split_off(&reached);
                assert_eq!(pieces.all(), runs(&plain));
            }
        }
    }
    assert!(full > 50);
}

fn runs(set: &BTreeSet<u64>) -> Vec<Piece> {
    let mut all: Vec<Piece> = Vec::new();
    for n in set {
        match all.last_mut() {
            Some(last) if last.1 == *n => last.1 += 1,
            _ => all.push((*n, n + 1)),
        }
    }
    all
}

/// By hand, from the RFCs' drawings.
#[test]
fn a_head_is_as_the_rfcs_have_it() {
    let segment = Segment {
        from: 0x1234,
        to: 443,
        number: 0x0102_0304,
        begins: true,
        window: 0xfffe,
        options: Options {
            longest: Some(1460),
            shift: Some(7),
            knows_pieces: true,
            times: Some((0x0a0b_0c0d, 0)),
            ..Options::default()
        },
        ..Segment::default()
    };
    let mut to = [0xff; MOST];
    assert_eq!(segment.write(&mut to), Some(44));
    let is = [
        0x12, 0x34, 0x01, 0xbb, 1, 2, 3, 4, 0, 0, 0, 0, 0xb0, 0x02, 0xff, 0xfe, 0, 0, 0, 0, 2, 4,
        5, 0xb4, 1, 3, 3, 7, 1, 1, 4, 2, 1, 1, 8, 10, 10, 11, 12, 13, 0, 0, 0, 0,
    ];
    assert_eq!(to[..44], is);
    assert_eq!(Segment::read(&is), Some((segment, 44)));

    let more = Segment {
        from: 1,
        to: 2,
        number: 5,
        wants: Some(9),
        ends: true,
        pushes: true,
        options: Options {
            pieces: [Some((20, 30)), Some((1, 2)), None, None],
            ..Options::default()
        },
        ..Segment::default()
    };
    let length = more.write(&mut to).unwrap();
    assert_eq!((length, to[13]), (40, 0x19));
    assert_eq!(to[20..24], [1, 1, 5, 18]);
    assert_eq!(Segment::read(&to[..length]), Some((more, 40)));
}

#[test]
fn a_head_comes_back_as_it_was() {
    let mut chance = Chance(99);
    let (mut fits, mut longer) = (0, 0);
    for _ in 0..3000 {
        let mut some = |many: u64| chance.below(many) == 0;
        let (a, b, c, d) = (some(2), some(2), some(2), some(2));
        let (e, f, g, h) = (some(2), some(2), some(2), some(2));
        let many = chance.below(5) as usize;
        let mut pieces = [None; 4];
        for place in pieces.iter_mut().take(many) {
            *place = Some((chance.next() as u32, chance.next() as u32));
        }
        let segment = Segment {
            from: chance.next() as u16,
            to: chance.next() as u16,
            number: chance.next() as u32,
            wants: a.then(|| chance.next() as u32),
            begins: b,
            ends: c,
            resets: d,
            pushes: e,
            window: chance.next() as u16,
            options: Options {
                longest: f.then(|| chance.next() as u16),
                shift: g.then(|| chance.below(15) as u8),
                knows_pieces: h,
                pieces,
                times: a.then(|| (chance.next() as u32, chance.next() as u32)),
            },
        };
        let mut to = [0; MOST];
        let size = LEAST + 4 * (usize::from(f) + usize::from(g) + usize::from(h));
        let size = size + if a { 12 } else { 0 };
        let size = size + if many == 0 { 0 } else { 4 + 8 * many };
        let Some(length) = segment.write(&mut to) else {
            assert!(size > MOST);
            longer += 1;
            continue;
        };
        assert_eq!(length, size);
        assert_eq!(Segment::read(&to[..length]), Some((segment, length)));
        assert_eq!(Segment::read(&to[..length - 1]), None);
        fits += 1;
    }
    assert!(fits > 1000 && longer > 100);
}

/// Anything at all in the place of the options: what was before one that can't
/// be counts, and nothing behind it.
#[test]
fn options_that_cannot_be() {
    let read = |options: &[u8]| {
        let mut bytes = [0; MOST];
        bytes[12] = ((LEAST + options.len()).div_ceil(4) as u8) << 4;
        bytes[LEAST..LEAST + options.len()].copy_from_slice(options);
        Segment::read(&bytes).unwrap().0.options
    };
    let longest = Options {
        longest: Some(0x0102),
        ..Options::default()
    };
    for more in [
        &[][..],
        &[3],
        &[3, 0, 3, 3, 7],
        &[3, 1, 3, 3, 7],
        &[3, 200, 1, 1],
        &[0, 3, 3, 7],
        // Of the wrong length, and unknown.
        &[3, 4, 1, 1],
        &[4, 3, 1],
        &[8, 9, 1, 2, 3, 4, 5, 6, 7],
        &[5, 9, 1, 2, 3, 4, 5, 6, 7],
        &[77, 2],
    ] {
        let mut options = std::vec![2, 4, 1, 2];
        options.extend(more);
        assert_eq!(read(&options), longest, "{more:?}");
    }
    assert_eq!(read(&[3, 3, 200]).shift, Some(14));
    assert_eq!(read(&[77, 4, 9, 9, 3, 3, 5]).shift, Some(5));
    let mut chance = Chance(5);
    for length in 0..=MOST {
        for _ in 0..200 {
            let bytes: Vec<u8> = (0..length).map(|_| chance.next() as u8).collect();
            if let Some((_, at)) = Segment::read(&bytes) {
                assert!((LEAST..=length).contains(&at));
            }
        }
    }
}

#[test]
fn a_ring_is_as_if_it_had_no_end() {
    let mut chance = Chance(51);
    assert!(Ring::new(0, 11, 1 << 20).is_none() && Ring::new(0, 23, 1 << 30).is_none());
    assert!(Ring::new(100, 12, 1 << 20).is_none());
    assert!(Ring::new(4096, 12, 8191).is_none() && Ring::new(4096, 12, 8192).is_some());
    assert!(Ring::new(usize::MAX & !0xfff, 12, usize::MAX).is_none());
    for _ in 0..2000 {
        let bits = 12 + chance.below(3) as u8;
        let at = chance.below(4) as usize * 4096;
        let Some(ring) = Ring::new(at, bits, 1 << 15) else {
            assert!(at + (1 << bits) > 1 << 15);
            continue;
        };
        let length = u64::from(ring.length());
        assert_eq!(length, 1 << bits);
        let from = chance.next() >> chance.below(40);
        let many = chance.below(length + 1);
        let Some(end) = from.checked_add(many) else {
            continue;
        };
        let runs = ring.runs((from, end)).unwrap();
        let named = runs.iter().flat_map(|(at, many)| *at..*at + *many);
        let plain = (from..end).map(|n| at + (n % length) as usize);
        assert!(named.eq(plain));
        assert_eq!(
            ring.runs((from, from.saturating_add(length + 1))).is_some(),
            from > u64::MAX - length - 1
        );
        let other = Ring::new(chance.below(8) as usize * 4096, 12, 1 << 15).unwrap();
        let (mine, theirs) = (
            ring.runs((0, length)).unwrap()[0].0,
            other.runs((0, 1)).unwrap()[0].0,
        );
        let inside = (mine..mine + length as usize).contains(&theirs);
        assert_eq!((ring.meets(&other), other.meets(&ring)), (inside, inside));
    }
}
