#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use std::boxed::Box;
use std::vec;
use std::vec::Vec;

use crate::address::Address;
use crate::calls::{
    back, came_back, About, Fact, ABOUT, ABOUT_WORDS, ANOTHER, AROUND, BEGIN, DONE, EXCHANGE, FACT,
    INTERNET, LANE, LOOK, MORE, NETWORK, REFUSED, ROOM, TOLD, UPLINK,
};
use crate::flows::{Flows, FLOWS};
use crate::judge::World;
use crate::packet::Why;
use crate::rounds::{Done, Lane, Place, Step, Work, LONGEST};
use crate::service::{Answer, Filter, Request};
use crate::tests::{address, at, tcp, udp, ACK, FAR, FOUR, SECRET, SIX, SYN};
use crate::tests_rounds::{Memory, CARD, ROUTER, TIMES};
use crate::MOST_LANES;
use columen_net::calls::give;
use columen_net::{Back, Give};
use columen_rt::badge::InstanceBadge;

/// Of which entries the first two lanes are, and the uplink.
pub(crate) const ENTRIES: [usize; 2] = [3, 9];
pub(crate) const THE_UPLINK: usize = 12;
/// Its lane.
pub(crate) const TWO: u8 = 2;
pub(crate) const EPOCH: u64 = 77;

pub(crate) struct Rig {
    pub filter: Filter<'static>,
    pub memory: Memory,
    pub now: u64,
}

fn new(lanes: &[(usize, u64)]) -> Option<Filter<'static>> {
    let rows = vec![None; FLOWS * MOST_LANES].leak();
    let mut rows = rows.chunks_mut(FLOWS);
    let flows = [(); MOST_LANES].map(|()| Flows::again(rows.next().unwrap(), TIMES));
    let large = (
        Box::leak(Box::new(Work::new(Box::leak(Box::new(
            [Lane::NONE; MOST_LANES],
        ))))),
        Box::leak(Box::new(World::NONE)),
    );
    Filter::new(large, lanes.iter().copied(), flows, (SECRET, 1000))
}

/// The `n`th instance of an entry, with these rights.
pub(crate) fn badge(entry: usize, n: u64, rights: u32) -> u64 {
    let badge = InstanceBadge::new(n * 32 + entry as u64, rights);
    badge.unwrap().raw()
}

pub(crate) fn uplink(n: u64) -> u64 {
    badge(THE_UPLINK, n, LANE | UPLINK)
}

impl Rig {
    /// Two lanes, and the uplink, which has begun.
    pub(crate) fn new() -> Rig {
        let lanes = [
            (ENTRIES[0], 1 << 17),
            (ENTRIES[1], 1 << 13),
            (THE_UPLINK, 1 << 14),
        ];
        let mut filter = new(&lanes).unwrap();
        filter.epoch = EPOCH;
        filter.work.card_begins(CARD, (16, 8, 8), 0).unwrap();
        let mut rig = Rig {
            filter,
            memory: Memory::new(),
            now: 0,
        };
        // It rings for all at first.
        while rig.filter.wakes().is_some() {}
        let (answer, words, _) = rig.ask(uplink(1), BEGIN, &[]);
        assert_eq!(answer, Answer::Bell(TWO.into(), 4));
        assert_eq!(words, [EPOCH, 8, LONGEST.into(), 0]);
        rig
    }

    pub(crate) fn ask(
        &mut self,
        badge: u64,
        label: u16,
        words: &[u64],
    ) -> (Answer, Vec<u64>, Option<u8>) {
        let mut room = [0; ROOM];
        room[..words.len()].copy_from_slice(words);
        let request = Request {
            badge,
            label,
            count: words.len(),
        };
        let heard = self.filter.handle(request, &mut room, self.now);
        let count = match heard.answer {
            Answer::Now(_, count) | Answer::Bell(_, count) => count,
            Answer::Later(_) => 0,
        };
        (heard.answer, room[..count].to_vec(), heard.ends)
    }

    fn is_refused(&mut self, badge: u64, label: u16, words: &[u64]) {
        let (answer, ..) = self.ask(badge, label, words);
        assert_eq!(answer, Answer::Now(REFUSED, 0), "{label} {words:x?}");
    }

    pub(crate) fn tell(&mut self, label: u16, facts: &[Fact]) -> bool {
        let words: Vec<u64> = facts.iter().flat_map(|fact| fact.words()).collect();
        let (answer, ..) = self.ask(uplink(1), label, &words);
        assert!(matches!(answer, Answer::Now(DONE | REFUSED, 0)));
        answer == Answer::Now(DONE, 0)
    }

    pub(crate) fn about(&mut self, lane: usize) -> About {
        let (answer, words, _) = self.ask(badge(ENTRIES[lane], 1, LANE), ABOUT, &[]);
        assert_eq!(answer, Answer::Now(DONE, ABOUT_WORDS));
        About::of(words.as_slice().try_into().unwrap())
    }

    /// Until there is nothing to do: who is answered, and what with, and who
    /// is woken.
    pub(crate) fn rest(&mut self) -> (Vec<(u8, Vec<u64>)>, Vec<u8>) {
        let (mut answers, mut woken) = (Vec::new(), Vec::new());
        for _ in 0..1000 {
            let did = self.filter.step(&mut self.memory, self.now).unwrap();
            let mut room = [0; ROOM];
            while let Some((lane, count)) = self.filter.answers(&mut room) {
                answers.push((lane, room[..count].to_vec()));
            }
            woken.extend(core::iter::from_fn(|| self.filter.wakes()));
            if did == Step::Nothing {
                return (answers, woken);
            }
        }
        panic!("it has no end");
    }

    /// One call of this lane's with these packets and so many empty slots
    /// after them: how each packet went.
    pub(crate) fn sends(
        &mut self,
        lane: usize,
        n: u64,
        packets: &[Vec<u8>],
        empty: u8,
    ) -> Vec<Done> {
        let mut words = vec![EPOCH, 3];
        for (slot, packet) in (0u8..).zip(packets) {
            self.memory.put(Place::Lane(lane as u8, slot), 14, packet);
            words.push(give(slot, Give::Send(packet.len() as u16)));
        }
        let first = packets.len() as u8;
        words.extend((first..first + empty).map(|slot| give(slot, Give::Fill)));
        let (answer, ..) = self.ask(badge(ENTRIES[lane], n, LANE), EXCHANGE, &words);
        assert_eq!(answer, Answer::Later(lane as u8));
        let (answers, _) = self.rest();
        assert_eq!(answers.len(), 1);
        let (who, words) = &answers[0];
        assert_eq!((usize::from(*who), words[0]), (lane, EPOCH));
        assert_eq!(words[1], self.about(lane).changes);
        let all = words[2..].iter().map(|word| came_back(*word).unwrap());
        all.map(|(_, how)| how).collect()
    }

    /// A frame comes, in the first slot that the driver has for that.
    pub(crate) fn comes(&mut self, packet: &[u8]) {
        let gives: Vec<_> = core::iter::from_fn(|| self.filter.work.give()).collect();
        for (slot, what) in gives {
            if let Give::Send(_) = what {
                self.filter.work.back(slot, Back::Sent).unwrap();
            }
        }
        let frame = [&CARD[..], &ROUTER, &[8, 0], packet].concat();
        self.memory.put(Place::Card(0), 0, &frame);
        let came = Back::Filled(frame.len() as u16);
        self.filter.work.back(0, came).unwrap();
        self.rest();
    }

    pub(crate) fn begins(&mut self, lane: usize, n: u64, rights: u32) {
        let (answer, words, _) = self.ask(badge(ENTRIES[lane], n, LANE | rights), BEGIN, &[]);
        assert_eq!(answer, Answer::Bell(lane, 4));
        let slots = [64, 4][lane];
        assert_eq!(words[..3], [EPOCH, slots, u64::from(LONGEST)]);
    }
}

pub(crate) fn is(text: &str) -> Address {
    address(at(text))
}

/// A network with a router, and an address for the first lane alone.
pub(crate) fn network() -> [Fact; 4] {
    [
        Fact::Address(is(FOUR), 24, None),
        Fact::Address(is(SIX[0]), 64, Some(0)),
        Fact::Router(is("192.168.7.1")),
        Fact::Neighbour(is("192.168.7.1"), ROUTER),
    ]
}

#[test]
fn words_are_what_they_were() {
    for (n, why) in (0..).zip(Why::ALL) {
        for how in [Done::Sent, Done::Filled(1 + n * 149), Done::Refused(why)] {
            assert_eq!(came_back(back(63, how)), Some((63, how)));
        }
    }
    let good = back(1, Done::Filled(7));
    let refused = back(1, Done::Refused(Why::Broken));
    for bad in [
        good | 1 << 63,
        good + (2 << 32),
        back(64, Done::Sent),
        back(1, Done::Sent) | 1 << 16,
        back(1, Done::Filled(0)),
        back(1, Done::Filled(LONGEST + 1)),
        refused + (Why::ALL.len() as u64) * (1 << 16),
    ] {
        assert_eq!(came_back(bad), None, "{bad:x}");
    }
    let more = [
        Fact::Gone(is(FOUR)),
        Fact::Lasts(3600),
        Fact::Lasts(u32::MAX),
    ];
    for fact in network().into_iter().chain(more) {
        assert_eq!(Fact::of(fact.words()), Some(fact));
        // Each bit says something, or it is no fact.
        for bit in 0..64 * FACT {
            let mut words = fact.words();
            words[bit / 64] ^= 1 << (bit % 64);
            assert_ne!(Fact::of(words), Some(fact));
            if bit < 64 && !matches!(fact, Fact::Neighbour(..)) && bit >= 24 {
                assert_eq!(Fact::of(words), None);
            }
        }
    }
    let mut words: [u64; ABOUT_WORDS] = core::array::from_fn(|n| ((n as u64 + 1) << 40) | n as u64);
    // A third name is half a word.
    (words[3], words[6]) = (24, 7);
    words[8] = 1400;
    assert_eq!(About::of(&words).words(), words);
    let nothing = About::of(&[0; ABOUT_WORDS]);
    assert_eq!((nothing.four, nothing.six), (None, None));
}

#[test]
fn each_may_ask_what_is_its_own() {
    let mut rig = Rig::new();
    let lane = badge(ENTRIES[0], 1, LANE);
    let uplink = uplink(1);
    let fact = network()[0].words();
    // A lane that is none, without the right, or with the uplink's.
    for (who, label, words) in [
        (badge(4, 1, LANE), BEGIN, &[][..]),
        (badge(ENTRIES[0], 1, UPLINK), ABOUT, &[]),
        (badge(ENTRIES[0], 1, INTERNET), BEGIN, &[]),
        // Another entry with the uplink's right, which has no lane.
        (badge(5, 1, LANE | UPLINK), NETWORK, &fact),
        // A stack that has it too, but is not what began as the uplink.
        (badge(ENTRIES[0], 1, LANE | UPLINK), NETWORK, &fact),
        (badge(ENTRIES[0], 1, LANE | UPLINK), LOOK, &[]),
        (badge(ENTRIES[0], 1, LANE | UPLINK), TOLD, &[]),
        (lane, TOLD, &[]),
        (uplink, LOOK, &[0]),
        (uplink, TOLD, &[0]),
        (uplink, 8, &[]),
        (lane, NETWORK, &fact),
        (lane, MORE, &fact),
        (lane, 0, &[]),
        (lane, LOOK, &[]),
        (lane, BEGIN, &[0]),
        (uplink, BEGIN, &[0]),
        (lane, ABOUT, &[0]),
        (lane, EXCHANGE, &[EPOCH]),
        (lane, EXCHANGE, &[]),
    ] {
        rig.is_refused(who, label, words);
    }
    // More lanes than there can be.
    assert!(new(&[(1, 1 << 16); 8]).is_some());
    assert!(new(&[(1, 1 << 16); 9]).is_none());
}

/// A filter rings for every lane when it begins, whatever there was before
/// it: who waits for what the one before had hears of this one by that.
#[test]
fn a_new_one_rings_for_all() {
    let mut filter = new(&[(ENTRIES[0], 1 << 15), (ENTRIES[1], 1 << 15)]).unwrap();
    let mut rung = || core::iter::from_fn(|| filter.wakes()).collect::<Vec<_>>();
    assert_eq!(rung(), (0..8).collect::<Vec<_>>());
    assert!(rung().is_empty());
}

#[test]
fn a_lane_begins_before_it_gives() {
    let mut rig = Rig::new();
    let lane = badge(ENTRIES[0], 1, LANE);
    let another = Answer::Now(ANOTHER, 1);
    let fill = give(0, Give::Fill);
    assert_eq!(rig.ask(lane, EXCHANGE, &[EPOCH, 0, fill]).0, another);
    rig.begins(0, 1, 0);
    let (answer, words, _) = rig.ask(lane, EXCHANGE, &[EPOCH - 1, 0, fill]);
    assert_eq!((answer, words), (another, vec![EPOCH]));
    // All or none.
    for bad in [
        &[EPOCH, 4][..],
        &[EPOCH, 0, fill, fill],
        &[EPOCH, 0, fill, give(64, Give::Fill)],
        &[EPOCH, 0, fill, 1 << 40],
        &[EPOCH, 0, fill, give(1, Give::Send(19))],
    ] {
        rig.is_refused(lane, EXCHANGE, bad);
    }
    let asked = rig.ask(lane, EXCHANGE, &[EPOCH, 0, fill]);
    assert_eq!((asked.0, asked.2), (Answer::Later(0), None));
    // Another thread of it, while it waits.
    rig.is_refused(lane, EXCHANGE, &[EPOCH, 0]);
    let changes = rig.about(0).changes;
    assert_eq!(rig.rest().0, [(0, vec![EPOCH, changes])]);
    let asked = rig.ask(lane, EXCHANGE, &[EPOCH, 0]);
    assert_eq!(asked.0, Answer::Later(0));

    // Another instance: the call of the one before is over, and it has all
    // slots. That one is heard no more.
    let next = badge(ENTRIES[0], 2, LANE);
    assert_eq!(rig.ask(next, EXCHANGE, &[EPOCH, 0]).0, another);
    let (answer, _, ends) = rig.ask(next, BEGIN, &[]);
    assert_eq!((answer, ends), (Answer::Bell(0, 4), Some(0)));
    assert_eq!(rig.rest().0, []);
    assert_eq!(rig.ask(lane, EXCHANGE, &[EPOCH, 0]).0, another);
    let asked = rig.ask(next, EXCHANGE, &[EPOCH, 0, fill]);
    assert_eq!(asked.0, Answer::Later(0));
    assert_eq!(rig.ask(next, BEGIN, &[]).2, Some(0));
    assert_eq!(rig.ask(next, BEGIN, &[]).2, None);
}

#[test]
fn the_uplink_says_who_we_are() {
    let mut rig = Rig::new();
    rig.begins(0, 1, INTERNET);
    rig.begins(1, 1, AROUND);
    assert_eq!(rig.rest().1, []);
    assert_eq!(rig.about(0).four, None);
    assert!(rig.tell(NETWORK, &network()));
    // Everybody hears of it, once.
    assert_eq!(rig.rest().1, (0..8).collect::<Vec<u8>>());
    assert_eq!(rig.rest().1, []);
    let [one, other] = [0, 1].map(|n| rig.about(n));
    assert_eq!((one.changes, other.changes), (1, 1));
    assert_eq!((one.four, other.four), (Some(is(FOUR)), Some(is(FOUR))));
    assert_eq!((one.bits, other.bits), (24, 24));
    assert_eq!((one.six, other.six), (Some(is(SIX[0])), None));
    // All blocks are somebody's, and none is two's.
    assert_eq!(one.blocks & other.blocks, 0);
    assert_eq!(one.blocks | other.blocks, !1);

    // What can't be changes nothing, not even the good before it.
    let more = Fact::Neighbour(is("192.168.7.9"), [2; 6]);
    for bad in [
        Fact::Address(is(SIX[1]), 64, Some(2)),
        Fact::Address(is(SIX[0]), 64, Some(1)),
        Fact::Address(is("10.0.0.1"), 8, None),
        Fact::Router(is("10.0.0.1")),
        Fact::Neighbour(is("192.168.7.10"), [1; 6]),
    ] {
        assert!(!rig.tell(MORE, &[more, bad]), "{bad:?}");
    }
    let mut words = more.words().to_vec();
    words.push(0);
    rig.is_refused(uplink(1), MORE, &words);
    // The first lane's address is not given to the other one, also in
    // another network.
    let mut other = network();
    other[1] = Fact::Address(is(SIX[0]), 64, Some(1));
    assert!(!rig.tell(NETWORK, &other));
    assert_eq!(rig.about(0), one);
    let port = one.blocks.trailing_zeros() as u16 * 1024;
    let near = udp(
        (FOUR, rig.about(1).blocks.trailing_zeros() as u16 * 1024),
        ("192.168.7.9", 9),
    );
    assert_eq!(
        rig.sends(1, 1, core::slice::from_ref(&near), 0),
        [],
        "it waits for a second"
    );
    rig.now += 1000;
    rig.filter.is_late(rig.now);
    rig.rest();
    assert_eq!(rig.sends(1, 1, &[], 0), [Done::Refused(Why::NoWay)]);

    // More of the same network changes no address.
    assert!(rig.tell(MORE, &[more]));
    assert_eq!(rig.sends(1, 1, &[near], 0), [Done::Sent]);
    assert!(rig.tell(NETWORK, &network()));
    assert_eq!(rig.about(0).changes, 1);
    // Another router is another network, with other ports.
    let mut other = network();
    other[2] = Fact::Router(is("192.168.7.2"));
    other[3] = Fact::Neighbour(is("192.168.7.2"), ROUTER);
    let out = tcp((FOUR, port), (FAR, 443), SYN);
    assert_eq!(rig.sends(0, 1, &[out], 1), [Done::Sent]);
    assert!(rig.tell(NETWORK, &other));
    let now = rig.about(0);
    assert_eq!(now.changes, 2);
    assert_ne!(now.blocks, one.blocks);
    // And back: the same ports as before, and nobody who asked.
    assert!(rig.tell(NETWORK, &network()));
    assert_eq!(rig.about(0).blocks, one.blocks);
    rig.comes(&tcp((FAR, 443), (FOUR, port), SYN | ACK));
    assert_eq!((rig.about(0).came, rig.filter.work.strange()), ([0; 2], 1));
    // Each is told of its own packets.
    let no_way = usize::from(Why::NoWay.number());
    assert_eq!([0, 1].map(|n| rig.about(n).refused[no_way]), [0, 1]);

    // An address for one lane alone is a change too, and not of the ports.
    let changes = rig.about(1).changes;
    assert!(rig.tell(MORE, &[Fact::Address(is(SIX[1]), 64, Some(1))]));
    let now = rig.about(1);
    assert_eq!((now.changes, now.six), (changes + 1, Some(is(SIX[1]))));
    assert_eq!(now.blocks, !1 & !one.blocks);
}

/// What a lane may is what its badge says, and what the instance before it
/// asked for is forgotten.
#[test]
fn rights_are_rules() {
    let near = "192.168.7.1";
    for (rights, far_, near_) in [
        (0, false, false),
        (INTERNET, true, false),
        (AROUND, false, true),
        (INTERNET | AROUND, true, true),
    ] {
        let mut rig = Rig::new();
        rig.begins(0, 1, rights);
        assert!(rig.tell(NETWORK, &network()));
        let port = rig.about(0).blocks.trailing_zeros() as u16 * 1024;
        let how = |may| {
            let why = Done::Refused(Why::NoRule);
            if may {
                Done::Sent
            } else {
                why
            }
        };
        for (to, may) in [(FAR, far_), (near, near_)] {
            let all = [
                tcp((FOUR, port), (to, 1), SYN),
                udp((FOUR, port), (to, u16::MAX)),
                crate::tests::echo(FOUR, to, 8, port),
            ];
            assert_eq!(rig.sends(0, 1, &all, 0), [how(may); 3], "{rights} {to}");
        }
        if rights != INTERNET {
            continue;
        }
        let out = tcp((FOUR, port), (FAR, 443), SYN);
        let back = tcp((FAR, 443), (FOUR, port), SYN | ACK);
        rig.sends(0, 1, core::slice::from_ref(&out), 2);
        rig.comes(&back);
        assert_eq!(rig.about(0).came, [1, 40]);
        rig.begins(0, 2, rights);
        rig.sends(0, 2, &[], 2);
        rig.comes(&back);
        assert_eq!((rig.about(0).came, rig.filter.work.strange()), ([1, 40], 1));
        rig.begins(0, 2, 0);
        assert_eq!(rig.sends(0, 2, &[out], 0), [Done::Refused(Why::NoRule)]);
    }
}
