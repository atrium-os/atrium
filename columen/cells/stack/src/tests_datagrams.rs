#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use crate::datagrams::{came, write, Came, Head, Sum, Way, HEAD, HEADERS};
use columen_filter::address::Address;
use columen_filter::packet::{read, Kind, Packet};
use std::vec;
use std::vec::Vec;

const OURS: [u8; 4] = [192, 168, 7, 20];
const THEM: [u8; 4] = [9, 8, 7, 6];

fn way(kind: Kind) -> Way {
    Way {
        kind,
        ours: OURS,
        port: 40_000,
        other: THEM,
        at: 53,
    }
}

/// By the RFC's own words: one by one, and the end carried round.
pub(crate) fn plain_sum(bytes: &[u8]) -> u16 {
    let mut sum = 0u16;
    for two in bytes.chunks(2) {
        let word = u16::from_be_bytes([two[0], *two.get(1).unwrap_or(&0)]);
        let (next, over) = sum.overflowing_add(word);
        sum = next + u16::from(over);
    }
    !sum
}

fn packet(way: &Way, bytes: &[u8]) -> Vec<u8> {
    let head = write(way, bytes.len(), Sum::NONE.with(bytes)).unwrap();
    [&head[..], bytes].concat()
}

/// The header that only the sum knows.
fn ends(packet: &[u8]) -> Vec<u8> {
    let long = (packet.len() as u16 - 20).to_be_bytes();
    [&packet[12..20], &[0, 17], &long].concat()
}

/// The same packet on its way back.
pub(crate) fn back(packet: &[u8]) -> Vec<u8> {
    let mut back = packet.to_vec();
    back[12..16].copy_from_slice(&packet[16..20]);
    back[16..20].copy_from_slice(&packet[12..16]);
    if packet[9] == 17 {
        back[20..22].copy_from_slice(&packet[22..24]);
        back[22..24].copy_from_slice(&packet[20..22]);
    } else {
        back[20] = 0;
        back[22..24].fill(0);
        let sum = plain_sum(&back[20..]);
        back[22..24].copy_from_slice(&sum.to_be_bytes());
    }
    back
}

#[test]
fn a_head_says_what_it_did() {
    let head = Head {
        socket: 0x0102_0304_0506_0708,
        other: Address::four(THEM),
        port: 0x1234,
        lost: 77,
    };
    let bytes = head.bytes();
    assert_eq!(Head::of(&bytes), Some(head));
    for bit in 0..8 * HEAD {
        let mut bad = bytes;
        bad[bit / 8] ^= 1 << (bit % 8);
        let zero = (26..28).contains(&(bit / 8));
        assert_eq!(Head::of(&bad).is_none(), zero);
        assert_ne!(Head::of(&bad), Some(head));
    }
}

#[test]
fn a_datagram_is_as_the_rfcs_have_it() {
    for long in [0, 1, 2, 3, 100, 101, 1472] {
        let bytes: Vec<u8> = (0..long).map(|n| (n * 7 + 250) as u8).collect();
        let all = packet(&way(Kind::Udp), &bytes);
        let lengths = [
            ((28 + long) as u16).to_be_bytes(),
            ((8 + long) as u16).to_be_bytes(),
        ];
        assert_eq!(
            all[..10],
            [0x45, 0, lengths[0][0], lengths[0][1], 0, 0, 0x40, 0, 64, 17]
        );
        assert_eq!(all[12..20], [OURS, THEM].concat());
        assert_eq!(all[20..24], [0x9c, 0x40, 0, 53]);
        assert_eq!((&all[24..26], &all[28..]), (&lengths[1][..], &bytes[..]));
        assert_eq!(plain_sum(&all[..20]), 0);
        assert_eq!(plain_sum(&[ends(&all), all[20..].to_vec()].concat()), 0);
        // The filter reads the same in it.
        let (Packet::Plain(is, _), says) = read(&all, all.len()).unwrap() else {
            panic!("{all:?}");
        };
        assert_eq!(
            (is.kind, is.from_port, is.to_port, says),
            (Kind::Udp, 40_000, 53, all.len())
        );

        let all = packet(&way(Kind::Echo), &bytes);
        assert_eq!(all[9], 1);
        assert_eq!(
            (&all[20..22], &all[24..28]),
            (&[8, 0][..], &[0x9c, 0x40, 0, 53][..])
        );
        assert_eq!((plain_sum(&all[..20]), plain_sum(&all[20..])), (0, 0));
        let (Packet::Plain(is, _), _) = read(&all, all.len()).unwrap() else {
            panic!("{all:?}");
        };
        assert_eq!((is.kind, is.from_port), (Kind::Echo, 40_000));
    }
    assert_eq!(write(&way(Kind::Tcp), 1, Sum::NONE), None);
    assert!(write(&way(Kind::Udp), 65_507, Sum::NONE).is_some());
    assert_eq!(write(&way(Kind::Udp), 65_508, Sum::NONE), None);
}

#[test]
fn a_sum_of_nought_is_said_otherwise() {
    // The two bytes that make it come out as nought.
    let all = packet(&way(Kind::Udp), &[0, 0]);
    let two = [all[26], all[27]];
    let all = packet(&way(Kind::Udp), &two);
    assert_eq!(all[26..28], [0xff, 0xff]);
    assert_eq!(plain_sum(&[ends(&all), all[20..].to_vec()].concat()), 0);
    // An echo has no such rule.
    let all = packet(&way(Kind::Echo), &[0, 0]);
    let all = packet(&way(Kind::Echo), &[all[22], all[23]]);
    assert_eq!(all[22..24], [0, 0]);
}

#[test]
fn sums_come_out_right_in_any_pieces() {
    let bytes: Vec<u8> = (0..1473u32).map(|n| (n * n % 251) as u8 | 0x80).collect();
    for at in (0..bytes.len()).step_by(2) {
        let (one, other) = bytes.split_at(at);
        assert_eq!(Sum::NONE.with(one).with(other).ends(), plain_sum(&bytes));
    }
    assert_eq!(Sum::NONE.with(&vec![0xff; 65_534]).ends(), 0);
    assert_eq!(Sum::NONE.ends(), 0xffff);
}

#[test]
fn what_comes_back_is_whole_or_nothing() {
    for kind in [Kind::Udp, Kind::Echo] {
        for bytes in [&b""[..], b"x", b"an answer"] {
            let whole = back(&packet(&way(kind), bytes));
            // Short frames are filled up.
            for filled in [0, 18] {
                let all = [&whole[..], &vec![9; filled]].concat();
                let Some(Came::Bytes(is, long, Some(sum))) = came(&all, all.len(), OURS) else {
                    panic!("{all:?}");
                };
                assert_eq!((is, long), (way(kind), bytes.len()));
                assert_eq!(sum.with(&all[HEADERS..][..long]).ends(), 0);
            }
            // Whatever else is in it: nothing, or another sum, or another one.
            for bit in 0..8 * whole.len() {
                let mut bad = whole.clone();
                bad[bit / 8] ^= 1 << (bit % 8);
                let good = match came(&bad, bad.len(), OURS) {
                    Some(Came::Bytes(_, long, Some(sum))) => {
                        sum.with(&bad[HEADERS..][..long]).ends() == 0
                    }
                    Some(_) => true,
                    None => false,
                };
                assert!(!good, "{bit} of {kind:?}");
            }
            for length in 0..whole.len() {
                assert_eq!(came(&whole[..length], length, OURS), None);
            }
            assert_eq!(came(&whole, whole.len(), THEM), None);
        }
    }
    // Our own questions are no answers, and a sum can be left out.
    let asks = packet(&way(Kind::Echo), b"x");
    assert_eq!(came(&asks, asks.len(), THEM), None);
    let mut none = back(&packet(&way(Kind::Udp), b"x"));
    none[26..28].fill(0);
    let said = Some(Came::Bytes(way(Kind::Udp), 1, None));
    assert_eq!(came(&none, none.len(), OURS), said);
}

/// What a router at 1.1.1.1 says of this packet.
pub(crate) fn error(of: &[u8], what: [u8; 2], more: [u8; 4]) -> Vec<u8> {
    let quoted = &of[..28];
    let mut next = [&what[..], &[0, 0], &more, quoted].concat();
    let sum = plain_sum(&next).to_be_bytes();
    next[2..4].copy_from_slice(&sum);
    let mut all = packet(
        &Way {
            ours: [1; 4],
            other: OURS,
            ..way(Kind::Echo)
        },
        &next[8..],
    );
    all[20..28].copy_from_slice(&next[..8]);
    all
}

#[test]
fn an_error_is_told_of_what_it_quotes() {
    for kind in [Kind::Udp, Kind::Echo] {
        let sent = packet(&way(kind), b"a question");
        // An echo's is not read.
        let is = Way {
            at: if kind == Kind::Udp { 53 } else { 0 },
            ..way(kind)
        };
        for what in [[3, 0], [3, 1], [3, 3], [11, 0]] {
            let all = error(&sent, what, [0; 4]);
            assert_eq!(came(&all, all.len(), OURS), Some(Came::Unreachable(is)));
        }
        for (says, longest) in [(0u16, 1280), (1279, 1280), (1400, 1400)] {
            let [a, b] = says.to_be_bytes();
            let all = error(&sent, [3, 4], [0, 0, a, b]);
            let told = Some(Came::TooLong(is, longest));
            assert_eq!(came(&all, all.len(), OURS), told);
        }
        // Of a packet that we didn't send.
        let theirs = packet(&Way { ours: THEM, ..is }, b"");
        let all = error(&theirs, [3, 1], [0; 4]);
        assert_eq!(came(&all, all.len(), OURS), None);
    }
}
