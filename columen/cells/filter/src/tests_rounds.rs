#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use std::boxed::Box;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

use crate::flows::{Flow, Flows, Times, FLOWS};
use crate::judge::World;
use crate::packet::Why;
use crate::queue::Queue;
use crate::rounds::{Broken, Done, Ground, Lane, Place, Slots, Step, Work, EACH, LONGEST, SHARE};
use crate::tests::{
    address, at, echo, icmp, port, second_out, tcp, udp, world, Chance, ACK, FAR, FAR_SIX, FOUR,
    SECRET, SIX, SYN,
};
use crate::uplink::{Not, Told};
use crate::MOST_LANES;
use columen_net::{Back, Give, Wakes};

pub(crate) const CARD: [u8; 6] = [2, 0, 0, 0, 0, 1];
pub(crate) const ROUTER: [u8; 6] = [2, 0, 0, 0, 0, 2];
const PRINTER: [u8; 6] = [2, 0, 0, 0, 0, 3];
const SLOT: usize = 2048;
const ALL: Wakes = Wakes {
    filled: true,
    sent: true,
};

/// Memory, to which others write meanwhile if they are bad.
pub(crate) struct Memory {
    card: RefCell<Vec<u8>>,
    lanes: RefCell<Vec<u8>>,
    bad: RefCell<Option<Chance>>,
}

impl Memory {
    pub(crate) fn new() -> Memory {
        Memory {
            card: RefCell::new(vec![0; 128 * SLOT]),
            lanes: RefCell::new(vec![0; MOST_LANES * 64 * SLOT]),
            bad: RefCell::new(None),
        }
    }

    fn place(at: Place) -> (bool, usize) {
        match at {
            Place::Card(slot) => (true, usize::from(slot) * SLOT),
            Place::Lane(lane, slot) => (false, (usize::from(lane) * 64 + usize::from(slot)) * SLOT),
        }
    }

    pub(crate) fn get(&self, from: Place, at: usize, bytes: usize) -> Vec<u8> {
        let (card, start) = Memory::place(from);
        let all = if card { &self.card } else { &self.lanes };
        all.borrow()[start + at..start + at + bytes].to_vec()
    }

    pub(crate) fn put(&self, to: Place, at: usize, bytes: &[u8]) {
        assert!(at + bytes.len() <= SLOT);
        let (card, start) = Memory::place(to);
        let all = if card { &self.card } else { &self.lanes };
        all.borrow_mut()[start + at..start + at + bytes.len()].copy_from_slice(bytes);
    }

    /// Somebody changes what was just read, in its headers.
    fn meanwhile(&self, at: Place) {
        if let Some(chance) = &mut *self.bad.borrow_mut() {
            for _ in 0..chance.below(4) {
                self.put(at, 14 + chance.below(60), &[chance.next() as u8]);
            }
        }
    }
}

impl Slots for Memory {
    fn read(&self, from: Place, at: usize, into: &mut [u8]) -> Option<()> {
        into.copy_from_slice(&self.get(from, at, into.len()));
        self.meanwhile(from);
        Some(())
    }

    fn write(&mut self, to: Place, at: usize, bytes: &[u8]) -> Option<()> {
        self.put(to, at, bytes);
        Some(())
    }

    fn copy(&mut self, from: Place, to: Place, start: usize, end: usize) -> Option<()> {
        self.put(to, start, &self.get(from, start, end - start));
        self.meanwhile(from);
        Some(())
    }
}

fn told() -> Told {
    let mut told = Told::NOTHING;
    told.address(address(at(FOUR)), 24, None).unwrap();
    told.address(address(at(SIX[0])), 64, Some(0)).unwrap();
    told.address(address(at(SIX[1])), 64, Some(1)).unwrap();
    for router in ["192.168.7.1", "2001:db8:7::1"] {
        told.router(address(at(router))).unwrap();
        told.neighbour(address(at(router)), ROUTER).unwrap();
    }
    told.neighbour(address(at("192.168.7.9")), PRINTER).unwrap();
    told
}

/// Everything around the rounds.
struct Rig {
    work: Work,
    world: World,
    told: Told,
    rows: Vec<Vec<Option<Flow>>>,
    memory: Memory,
    now: u64,
}

pub(crate) const TIMES: Times = Times::new(1000);
const SLOTS: u8 = 64;

impl Rig {
    /// With so many of the card's slots for each way.
    fn with(each: u8) -> Rig {
        let mut work = Work::new(Box::leak(Box::new([Lane::NONE; MOST_LANES])));
        let given = 0;
        work.card_begins(CARD, (each * 2, each, each), given)
            .unwrap();
        for lane in 0..MOST_LANES as u8 {
            work.begin(lane, SLOTS).unwrap();
        }
        Rig {
            work,
            world: world(),
            told: told(),
            rows: vec![vec![None; FLOWS]; MOST_LANES],
            memory: Memory::new(),
            now: 0,
        }
    }

    fn step(&mut self) -> Result<Step, Broken> {
        let mut rows = self.rows.iter_mut();
        // They are forgotten at each step but for these.
        let mut flows = [(); MOST_LANES].map(|()| Flows::again(rows.next().unwrap(), TIMES));
        self.work.step(&mut Ground {
            world: &self.world,
            told: &self.told,
            secret: &SECRET,
            flows: &mut flows,
            slots: &mut self.memory,
            now: self.now,
        })
    }

    /// Until there is nothing to do: who was answered and who was woken, in
    /// that order.
    fn rest(&mut self) -> (Vec<u8>, Vec<u8>) {
        let (mut answers, mut woken) = (Vec::new(), Vec::new());
        for _ in 0..1000 {
            let did = self.step().unwrap();
            answers.extend(core::iter::from_fn(|| self.work.answers()));
            woken.extend(core::iter::from_fn(|| self.work.wakes()));
            if did == Step::Nothing {
                return (answers, woken);
            }
        }
        panic!("it has no end");
    }

    /// The driver gets all that there is for it.
    fn gives(&mut self) -> Vec<(u8, Give)> {
        core::iter::from_fn(|| self.work.give()).collect()
    }

    /// The same, and only the frames to be sent, which are done with.
    fn wire(&mut self) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        for (slot, what) in self.gives() {
            if let Give::Send(length) = what {
                frames.push(self.memory.get(Place::Card(slot), 0, length.into()));
                self.work.back(slot, Back::Sent).unwrap();
            }
        }
        frames
    }

    fn puts(&self, lane: u8, slot: u8, packet: &[u8]) -> Option<(u8, Give)> {
        self.memory.put(Place::Lane(lane, slot), 14, packet);
        Some((slot, Give::Send(packet.len() as u16)))
    }

    fn done(&mut self, lane: u8) -> Vec<(u8, Done)> {
        core::iter::from_fn(|| self.work.done(lane)).collect()
    }

    /// A frame comes in this slot.
    fn comes(&mut self, slot: u8, to: [u8; 6], packet: &[u8]) {
        let kind = if packet[0] >> 4 == 4 {
            [8, 0]
        } else {
            [0x86, 0xdd]
        };
        let frame = [&to[..], &ROUTER, &kind, packet].concat();
        self.memory.put(Place::Card(slot), 0, &frame);
        self.work
            .back(slot, Back::Filled(frame.len() as u16))
            .unwrap();
    }
}

/// A packet of this length with other bytes behind its headers.
fn long(packet: Vec<u8>, length: usize, seed: u64) -> Vec<u8> {
    let mut chance = Chance(seed + 1);
    let mut packet = packet;
    packet.resize_with(length, || chance.next() as u8);
    let long = length as u16;
    if packet[0] == 0x45 {
        packet = crate::tests::with(packet, 2, (long >> 8) as u8);
        packet = crate::tests::with(packet, 3, long as u8);
        if packet[9] == 17 {
            packet[24..26].copy_from_slice(&(long - 20).to_be_bytes());
        }
    } else {
        packet[4..6].copy_from_slice(&(long - 40).to_be_bytes());
        if packet[6] == 17 {
            packet[44..46].copy_from_slice(&(long - 40).to_be_bytes());
        }
    }
    packet
}

/// A packet goes out as it was put there, with a frame around it, and the
/// answer finds its way back.
#[test]
fn packets_go_out_and_come_in() {
    let mut rig = Rig::with(8);
    let own = port(&rig.world, 0);
    let long_ = long(tcp((FOUR, own), (FAR, 443), SYN), 1500, 3);
    let printer = tcp((FOUR, port(&rig.world, 1)), ("192.168.7.9", 631), SYN);
    let six = long(tcp((SIX[0], 9), (FAR_SIX, 443), SYN), 129, 4);
    let bad = tcp((FOUR, own), ("192.168.7.9", 631), SYN);
    let gives = [
        rig.puts(0, 5, &long_),
        rig.puts(0, 6, &bad),
        rig.puts(0, 7, &six),
        Some((8, Give::Fill)),
        Some((9, Give::Fill)),
    ];
    rig.work.exchange(0, ALL, gives.into_iter()).unwrap();
    let gives = [rig.puts(1, 5, &printer), Some((6, Give::Fill))];
    rig.work.exchange(1, ALL, gives.into_iter()).unwrap();
    assert_eq!(rig.rest(), (vec![0, 1], vec![]));
    let refused = Done::Refused(Why::NoRule);
    assert_eq!(
        rig.done(0),
        [(5, Done::Sent), (6, refused), (7, Done::Sent)]
    );
    assert_eq!(rig.done(1), [(5, Done::Sent)]);
    let frame =
        |to: [u8; 6], kind: [u8; 2], packet: &[u8]| [&to[..], &CARD, &kind, packet].concat();
    let wire = rig.wire();
    let four = [8, 0];
    assert_eq!(wire.len(), 3);
    assert!(wire.contains(&frame(ROUTER, four, &long_)));
    assert!(wire.contains(&frame(ROUTER, [0x86, 0xdd], &six)));
    assert!(wire.contains(&frame(PRINTER, four, &printer)));

    // Answers, of which one is nobody's and one isn't for us.
    let good = long(tcp((FAR, 443), (FOUR, own), SYN | ACK), 1500, 8);
    let other = tcp((FAR, 444), (FOUR, own), SYN | ACK);
    rig.comes(0, CARD, &good);
    rig.comes(1, CARD, &other);
    rig.comes(2, PRINTER, &good);
    let mut wrong = good.clone();
    wrong[0] = 0x65;
    rig.comes(3, CARD, &wrong);
    rig.comes(
        4,
        CARD,
        &tcp(("192.168.7.9", 631), (FOUR, port(&rig.world, 1)), ACK),
    );
    rig.memory.put(Place::Lane(0, 8), 0, &[9; 14]);
    assert_eq!(rig.rest(), (vec![], vec![0, 1]));
    assert_eq!(rig.done(0), [(8, Done::Filled(1500))]);
    assert_eq!(rig.done(1), [(6, Done::Filled(40))]);
    let whole = [vec![0; 14], good.clone()].concat();
    assert_eq!(rig.memory.get(Place::Lane(0, 8), 0, 1514), whole);
    let counts = rig.work.counts(0);
    assert_eq!(
        (counts.sent, counts.came, counts.lost),
        ([2, 1629], [1, 1500], 0)
    );
    assert_eq!(counts.refused[usize::from(Why::NoRule.number())], 1);
    assert_eq!(counts.refused.iter().sum::<u64>(), 1);
    assert_eq!(rig.work.strange(), 3);
    // Whole, but the frame says that it is another kind. And errors: one of
    // what was sent, and one of what nobody sent.
    let none = Done::Filled(0);
    for (n, (far, is)) in [(443, true), (444, false)].into_iter().enumerate() {
        rig.gives();
        rig.work
            .exchange(0, ALL, [Some((8 + n as u8, Give::Fill))].into_iter())
            .unwrap();
        rig.rest();
        let quoted = tcp((FOUR, own), (FAR, far), ACK);
        let error = icmp("10.0.0.1", FOUR, (3, 4), [0; 4], &quoted);
        rig.comes(0, CARD, &error);
        rig.rest();
        assert_eq!(
            rig.done(0).first().map_or(none, |(_, how)| *how) != none,
            is
        );
    }
    rig.gives();
    rig.comes(0, CARD, &good);
    rig.memory.put(Place::Card(0), 12, &[0x86, 0xdd]);
    rig.rest();
    assert_eq!(rig.work.strange(), 5);
    // Of a frame that was filled up only the packet comes.
    let short = tcp((FAR, 443), (FOUR, own), ACK);
    rig.comes(1, CARD, &[&short[..], &[7; 100]].concat());
    rig.memory.put(Place::Lane(0, 8), 0, &[9; 200]);
    rig.rest();
    assert_eq!(rig.done(0), [(8, Done::Filled(40))]);
    assert_eq!(rig.memory.get(Place::Lane(0, 8), 54, 146), [9; 146]);
    // All of the card's slots are there again.
    assert_eq!(rig.gives().len(), 2);
    assert!(!rig.work.card_wakes().sent);
}

/// A lane that asks for nobody that we know is told.
#[test]
fn no_way_there() {
    let mut rig = Rig::with(8);
    let own = port(&rig.world, 1);
    let gives = [
        rig.puts(1, 0, &udp((FOUR, own), ("192.168.7.77", 53))),
        rig.puts(1, 1, &udp((SIX[1], own), ("2001:db8:7::9", 53))),
    ];
    rig.work.exchange(1, ALL, gives.into_iter()).unwrap();
    rig.rest();
    let no = Done::Refused(Why::NoWay);
    assert_eq!(rig.done(1), [(0, no), (1, no)]);
    assert!(rig.wire().is_empty());
}

/// A lane is woken once for what it wants, and for nothing else, and not at
/// all if it is to be answered anyway.
#[test]
fn who_is_woken() {
    let mut rig = Rig::with(8);
    let own = port(&rig.world, 0);
    let ask = udp((FOUR, own), (FAR, 53));
    let answer = udp((FAR, 53), (FOUR, own));
    for (filled, sent) in [(true, true), (true, false), (false, false)] {
        rig.work.begin(0, SLOTS).unwrap();
        let gives = [
            rig.puts(0, 0, &ask),
            Some((1, Give::Fill)),
            Some((2, Give::Fill)),
        ];
        rig.work
            .exchange(0, Wakes { filled, sent }, gives.into_iter())
            .unwrap();
        // That it is sent the answer says.
        assert_eq!(rig.rest(), (vec![0], vec![]));
        assert_eq!(rig.done(0), [(0, Done::Sent)]);
        rig.wire();
        let woken: Vec<u8> = if filled { vec![0] } else { vec![] };
        rig.comes(0, CARD, &answer);
        assert_eq!(rig.rest(), (vec![], woken));
        rig.comes(1, CARD, &answer);
        assert_eq!(rig.rest(), (vec![], vec![]));
        assert_eq!(rig.done(0).len(), 2);
        // And now there is no slot.
        rig.wire();
        rig.comes(0, CARD, &answer);
        assert_eq!(rig.rest(), (vec![], vec![]));
        rig.wire();
    }
    assert_eq!(rig.work.counts(0).lost, 3);
}

/// What a lane may not give is refused, and nothing of it done.
#[test]
fn a_lane_gives_what_is_its_own() {
    let mut rig = Rig::with(8);
    rig.work.begin(2, 10).unwrap();
    let fill = |slot| Some((slot, Give::Fill));
    let send = |slot, length| Some((slot, Give::Send(length)));
    let bad = [
        vec![fill(0), fill(10)],
        vec![fill(0), fill(64)],
        vec![fill(0), fill(255)],
        vec![fill(0), fill(0)],
        vec![fill(0), send(0, 100)],
        vec![fill(0), send(1, 19)],
        vec![fill(0), send(1, LONGEST + 1)],
        vec![fill(0), None],
    ];
    for gives in bad {
        assert_eq!(rig.work.exchange(2, ALL, gives.into_iter()), None);
        assert_eq!(rig.rest(), (vec![], vec![]));
    }
    let good = [fill(0), send(1, 20), send(9, LONGEST)];
    rig.work.exchange(2, ALL, good.into_iter()).unwrap();
    assert_eq!(rig.work.exchange(2, ALL, [fill(0)].into_iter()), None);
    assert_eq!(rig.rest().0, [2]);
    assert_eq!(rig.done(2).len(), 2);
    // Those are its own again, and the third isn't.
    assert_eq!(rig.work.exchange(2, ALL, [fill(0)].into_iter()), None);
    rig.work
        .exchange(2, ALL, [fill(1), fill(9)].into_iter())
        .unwrap();
    // Until it begins anew.
    rig.work.begin(2, 10).unwrap();
    assert_eq!(rig.rest(), (vec![], vec![]));
    rig.work
        .exchange(2, ALL, [fill(0), fill(1)].into_iter())
        .unwrap();
    // No such lane.
    assert_eq!(rig.work.exchange(8, ALL, [fill(0)].into_iter()), None);
    assert_eq!(rig.work.begin(8, 1), None);
}

/// The driver gives back what it has, and nothing else.
#[test]
fn the_driver_gives_back_what_it_has() {
    let mut rig = Rig::with(4);
    assert_eq!(rig.work.back(0, Back::Empty), Err(Broken));
    assert_eq!(rig.gives().len(), 4);
    assert!(!rig.work.gives() && rig.work.awaits());
    assert_eq!(rig.work.back(4, Back::Sent), Err(Broken));
    assert_eq!(rig.work.back(200, Back::Sent), Err(Broken));
    rig.work.back(0, Back::Empty).unwrap();
    assert_eq!(rig.work.back(0, Back::Empty), Err(Broken));
    assert_eq!(rig.work.back(1, Back::Sent), Err(Broken));
    for how in [Back::Empty, Back::Filled(60)] {
        let ask = udp((FOUR, port(&rig.world, 0)), (FAR, 53));
        let gives = [rig.puts(0, 0, &ask)];
        rig.work.begin(0, 64).unwrap();
        rig.work.exchange(0, ALL, gives.into_iter()).unwrap();
        rig.rest();
        let (slot, _) = rig.gives().into_iter().find(|g| g.1 != Give::Fill).unwrap();
        assert!(slot >= 4);
        assert_eq!(rig.work.back(slot, how), Err(Broken));
    }
    // It still has two from before we were started, one of each kind.
    let mut work = Work::new(Box::leak(Box::new([Lane::NONE; MOST_LANES])));
    work.card_begins(CARD, (8, 64, 64), 0b0010_0001).unwrap();
    assert_eq!(core::iter::from_fn(|| work.give()).count(), 3);
    work.back(0, Back::Filled(60)).unwrap();
    work.back(5, Back::Sent).unwrap();
    for (slots, sends, fills) in [(0, 9, 9), (1, 9, 9), (8, 0, 9), (8, 9, 0), (200, 200, 200)] {
        let all = work.card_begins(CARD, (slots, sends, fills), 0);
        assert_eq!(all, Err(Broken), "{slots} {sends} {fills}");
    }
}

/// Lanes that always have something to send get as much of the card as each
/// other, whatever the length of their packets and however few slots the
/// card has; and one of them that sends what is forbidden gets no more.
#[test]
fn each_lane_gets_its_part() {
    for each in [1, 3, 32] {
        let mut rig = Rig::with(each);
        for lane in 0..3 {
            // All have everything here.
            rig.world.rules[lane] = rig.world.rules[0];
            rig.world.own[10 + lane] = rig.world.own[1];
            let own = rig.world.own[10 + lane].as_mut().unwrap();
            own.address.0 += 0x100 * (lane as u128 + 1);
            own.lane = Some(lane as u8);
        }
        let lengths = [60u16, 1500, 700];
        let mut cost = [0usize; 3];
        for _ in 0..3000 {
            for lane in 0..3u8 {
                let n = usize::from(lane);
                let from = std::format!("2001:db8:7::{}", ["10a", "20a", "30a"][n]);
                let port = if lane == 2 { 7 } else { 443 };
                let packet = udp((&from, 1), (FAR_SIX, port));
                let packet = long(packet, lengths[n].into(), 1);
                let back = rig.done(lane);
                let gives: Vec<_> = if rig.now == 0 {
                    (0..64).map(|slot| rig.puts(lane, slot, &packet)).collect()
                } else {
                    for (_, how) in &back {
                        assert_eq!(*how == Done::Sent, lane != 2, "{how:?}");
                        cost[n] += EACH + usize::from(lengths[n]);
                    }
                    back.iter()
                        .map(|(slot, _)| Some((*slot, Give::Send(lengths[n]))))
                        .collect()
                };
                rig.work.exchange(lane, ALL, gives.into_iter()).unwrap();
            }
            rig.now += 1;
            rig.step().unwrap();
            while rig.work.answers().is_some() {}
            rig.wire();
        }
        let (least, most) = (cost.iter().min().unwrap(), cost.iter().max().unwrap());
        assert!(most - least < 4 * SHARE, "{each}: {cost:?}");
        assert!(*least > 50 * SHARE, "{each}: {cost:?}");
    }
}

/// One that wants to send a single packet waits for no more than a share of
/// each other one and of the card.
#[test]
fn who_sends_little_waits_little() {
    let mut rig = Rig::with(32);
    let flood = udp((SIX[1], 7), ("2001:db8:7::1", 9));
    let own = port(&rig.world, 0);
    for start in 0..40 {
        let gives: Vec<_> = (0..64).map(|slot| rig.puts(1, slot, &flood)).collect();
        rig.work.begin(1, 64).unwrap();
        rig.work.begin(0, 64).unwrap();
        rig.work.exchange(1, ALL, gives.into_iter()).unwrap();
        for _ in 0..start % 3 {
            rig.step().unwrap();
        }
        let _ = rig.done(1);
        // The card has all that it can have.
        rig.wire();
        for slot in 0..32 {
            if rig.work.card_gave(slot) {
                rig.comes(slot, CARD, &long(udp((FAR, 53), (FOUR, own)), 1500, 1));
            }
        }
        let strange = rig.work.strange();
        let one = rig.puts(0, 0, &echo(FOUR, FAR, 8, own));
        rig.work.exchange(0, ALL, [one].into_iter()).unwrap();
        let before = rig.work.counts(1).sent[0];
        let mut steps = 0;
        while rig.work.answers != 1 {
            rig.work.answers = 0;
            // The card is quick here.
            rig.wire();
            rig.step().unwrap();
            steps += 1;
            assert!(steps <= 3, "{start}");
        }
        rig.work.answers = 0;
        assert_eq!(rig.done(0), [(0, Done::Sent)]);
        let most = 2 * SHARE / (EACH + flood.len());
        assert!(rig.work.counts(1).sent[0] - before <= most as u64);
        let most = 2 * SHARE / (EACH + 1514);
        assert!(rig.work.strange() - strange <= most as u64);
        rig.wire();
    }
}

/// What is kept of a share is never more than one.
#[test]
fn no_share_is_saved_up() {
    let mut rig = Rig::with(32);
    let packet = udp((SIX[1], 7), ("2001:db8:7::1", 9));
    for _ in 0..50 {
        // It calls often, and sends little.
        let one = rig.puts(1, 0, &packet);
        rig.work.exchange(1, ALL, [one].into_iter()).unwrap();
        assert_eq!(rig.rest().0, [1]);
        assert_eq!(rig.done(1).len(), 1);
        rig.wire();
    }
    let gives: Vec<_> = (0..64).map(|slot| rig.puts(1, slot, &packet)).collect();
    rig.work.exchange(1, ALL, gives.into_iter()).unwrap();
    rig.step().unwrap();
    let most = SHARE / (EACH + packet.len());
    assert_eq!(rig.work.counts(1).sent[0], 50 + most as u64);
    // The card's turn the same.
    let mut rig = Rig::with(64);
    rig.gives();
    let frame = udp((FAR, 53), (FOUR, 3));
    for _ in 0..50 {
        rig.comes(0, CARD, &frame);
        rig.rest();
        rig.gives();
    }
    for slot in 0..64 {
        rig.comes(slot, CARD, &frame);
    }
    rig.step().unwrap();
    let most = SHARE / (EACH + 14 + frame.len());
    assert_eq!(rig.work.strange(), 50 + most as u64);
}

/// When the card has no room, who calls is answered all the same, and the
/// turn stays with whom it was.
#[test]
fn a_full_card_holds_nobody_up() {
    let mut rig = Rig::with(1);
    let packet = udp((SIX[1], 7), ("2001:db8:7::1", 9));
    let gives: Vec<_> = (0..3).map(|slot| rig.puts(1, slot, &packet)).collect();
    rig.work.exchange(1, ALL, gives.into_iter()).unwrap();
    assert_eq!(rig.rest().0, [1]);
    assert_eq!(rig.done(1), [(0, Done::Sent)]);
    assert!(rig.work.card_wakes().sent);
    let own = port(&rig.world, 0);
    let one = rig.puts(0, 0, &udp((FOUR, own), (FAR, 53)));
    rig.work.exchange(0, ALL, [one].into_iter()).unwrap();
    assert_eq!(rig.step(), Ok(Step::Round));
    assert_eq!(rig.work.answers(), Some(0));
    assert_eq!(rig.rest(), (vec![], vec![]));
    assert!(rig.done(0).is_empty());
    // The other goes on with its share, and then it is this one's turn.
    for slot in [1, 2] {
        assert_eq!(rig.wire().len(), 1);
        assert_eq!(
            rig.rest(),
            (vec![], if slot == 1 { vec![1] } else { vec![] })
        );
    }
    assert_eq!(rig.done(1), [(1, Done::Sent), (2, Done::Sent)]);
    assert_eq!(rig.wire().len(), 1);
    assert_eq!(rig.rest(), (vec![], vec![0]));
    // The card is full, and nobody waits for it.
    assert!(!rig.work.card_wakes().sent);
    // What was to be told to one that is started again isn't.
    rig.work.begin(1, 64).unwrap();
    rig.work
        .exchange(1, ALL, [Some((0, Give::Fill))].into_iter())
        .unwrap();
    rig.step().unwrap();
    rig.work.begin(1, 64).unwrap();
    assert_eq!(rig.work.answers(), None);
    rig.work
        .exchange(1, ALL, [Some((0, Give::Fill))].into_iter())
        .unwrap();
    rig.rest();
    rig.wire();
    rig.world.rules[1][5] = rig.world.rules[0][1];
    let own = port(&rig.world, 1);
    let gives = [rig.puts(1, 1, &udp((FOUR, own), (FAR, 53)))];
    rig.work.exchange(1, ALL, gives.into_iter()).unwrap();
    rig.rest();
    rig.wire();
    rig.comes(0, CARD, &udp((FAR, 53), (FOUR, own)));
    rig.step().unwrap();
    assert_eq!(rig.work.counts(1).came[0], 1);
    rig.work.begin(1, 64).unwrap();
    assert_eq!(rig.work.wakes(), None);
}

/// What waits comes in its order, and what has no place is refused.
#[test]
fn a_queue_keeps_the_order() {
    let mut queue: Queue<usize, 3> = Queue::NONE;
    assert_eq!(queue.take(), None);
    for n in 0..20 {
        queue.put(n * 2).unwrap();
        queue.put(n * 2 + 1).unwrap();
        if n == 0 {
            queue.put(9).unwrap();
            assert_eq!(queue.put(10), None);
            assert_eq!(queue.len(), 3);
        }
        assert_eq!(queue.take(), Some(n * 2));
        assert_eq!(queue.first(), Some(n * 2 + 1));
        assert_eq!(queue.take(), Some(n * 2 + 1));
        if n == 0 {
            assert_eq!(queue.take(), Some(9));
        }
        assert!(queue.is_empty());
    }
}

/// What the lanes, the card and the clock do by chance, and everybody who
/// shares memory writes to it between any two reads. Nothing gets out that
/// may not, and no slot is lost or given twice.
#[test]
fn nothing_gets_out_that_may_not() {
    let mut chance = Chance(99);
    let (mut sent, mut came, mut refused) = (0, 0, 0);
    for round in 0..90u64 {
        let mut rig = Rig::with(chance.one(&[1, 2, 5, 16, 64]));
        let bad = round % 3 > 0;
        *rig.memory.bad.borrow_mut() = bad.then(|| Chance(round + 1));
        let mut lanes: [BTreeMap<u8, ()>; 2] =
            core::array::from_fn(|_| (0..SLOTS).map(|s| (s, ())).collect());
        let mut calls = [false; 2];
        let mut driver: BTreeMap<u8, Give> = BTreeMap::new();
        for _ in 0..3000 {
            rig.now += chance.next() % 500;
            let n = chance.below(2);
            let lane = n as u8;
            match chance.below(10) {
                0..=3 if !calls[n] => {
                    let many = chance.below(12);
                    let some: Vec<u8> = lanes[n].keys().copied().take(many).collect();
                    let mut gives = Vec::new();
                    for slot in some {
                        lanes[n].remove(&slot);
                        let packet = crate::tests::by_chance(&rig.world, &mut chance);
                        gives.push(if chance.below(3) == 0 {
                            Some((slot, Give::Fill))
                        } else {
                            rig.puts(lane, slot, &packet)
                        });
                    }
                    rig.work.exchange(lane, ALL, gives.into_iter()).unwrap();
                    calls[n] = true;
                }
                4 if chance.below(20) == 0 => {
                    rig.work.begin(lane, SLOTS).unwrap();
                    lanes[n] = (0..SLOTS).map(|s| (s, ())).collect();
                    calls[n] = false;
                }
                5 => {
                    while let Some((slot, what)) = rig.work.give() {
                        assert!(driver.insert(slot, what).is_none());
                        let Give::Send(length) = what else {
                            continue;
                        };
                        // Judged by the other judgement, as it is now.
                        let frame = rig.memory.get(Place::Card(slot), 0, length.into());
                        let packet = &frame[14..];
                        let may = |lane| second_out(&rig.world, lane, packet).is_some();
                        assert!(may(0) || may(1), "{frame:02x?}");
                        assert_eq!(frame[6..12], CARD);
                        sent += 1;
                    }
                }
                6 | 7 => {
                    let slot = driver.keys().copied().nth(chance.below(driver.len() + 1));
                    match slot.and_then(|slot| Some((slot, driver.remove(&slot)?))) {
                        Some((slot, Give::Send(_))) => rig.work.back(slot, Back::Sent).unwrap(),
                        Some((slot, Give::Fill)) => {
                            let packet = crate::tests::by_chance(&rig.world, &mut chance);
                            rig.comes(slot, CARD, &packet);
                        }
                        None => {}
                    }
                }
                8 if chance.below(50) == 0 => {
                    // The driver is started again.
                    driver.clear();
                    let each = chance.one(&[1, 2, 5, 16, 64]);
                    rig.work
                        .card_begins(CARD, (each * 2, each, each), 0)
                        .unwrap();
                }
                _ => {
                    rig.step().unwrap();
                }
            }
            while let Some(lane) = rig.work.answers() {
                let n = usize::from(lane);
                assert!(core::mem::take(&mut calls[n]));
                for (slot, how) in rig.done(lane) {
                    assert!(lanes[n].insert(slot, ()).is_none());
                    match how {
                        Done::Filled(_) => came += 1,
                        Done::Refused(_) => refused += 1,
                        Done::Sent => {}
                    }
                }
            }
        }
        // In the end everybody has what is theirs.
        *rig.memory.bad.borrow_mut() = None;
        for (slot, what) in driver {
            if matches!(what, Give::Send(_)) {
                rig.work.back(slot, Back::Sent).unwrap();
            }
        }
        for _ in 0..200 {
            rig.rest();
            rig.wire();
        }
        for (n, lane) in [0u8, 1].into_iter().enumerate() {
            let back = rig.done(lane).len();
            let empty = rig.work.empty(lane);
            assert_eq!(lanes[n].len() + back + empty, usize::from(SLOTS));
        }
    }
    assert!(
        sent > 2000 && came > 150 && refused > 2000,
        "{sent} {came} {refused}"
    );
}

/// What the uplink says is believed only if it can be so.
#[test]
fn what_the_uplink_tells() {
    let a = |text: &str| address(at(text));
    let next = |told: &Told, to: &str| Some(told.card(told.hop(a(to))?)?.1);
    let mut new = Told::NOTHING;
    for bits in [0, 7, 31, 32, 33] {
        assert_eq!(new.address(a("10.1.2.3"), bits, None), Err(Not::Size));
    }
    for bits in [0, 16, 31, 65, 128] {
        assert_eq!(new.address(a(SIX[0]), bits, Some(0)), Err(Not::Size));
    }
    let bad = [
        "0.0.0.0",
        "0.1.2.3",
        "127.0.0.1",
        "224.1.1.1",
        "255.255.255.255",
        "10.255.255.255",
    ];
    for text in bad {
        assert_eq!(new.address(a(text), 8, None), Err(Not::Address), "{text}");
    }
    assert_eq!(new.address(a("10.0.0.0"), 8, None), Err(Not::Address));
    for text in [
        "::",
        "::1",
        "ff02::1",
        "64:ff9b::101:101",
        "2002:101:101::1",
    ] {
        assert_eq!(
            new.address(a(text), 64, Some(0)),
            Err(Not::Address),
            "{text}"
        );
    }
    // IPv4 is everybody's, and IPv6 somebody's.
    assert_eq!(new.address(a("10.1.2.3"), 8, Some(1)), Err(Not::Address));
    assert_eq!(new.address(a(SIX[0]), 64, None), Err(Not::Address));
    assert_eq!(new, Told::NOTHING);
    assert_eq!(new.router(a("10.1.2.1")), Err(Not::Elsewhere));

    let mut told = told();
    let same = told;
    assert_eq!(told.address(a("10.1.2.3"), 8, None), Err(Not::Address));
    assert_eq!(told.address(a(SIX[0]), 64, Some(2)), Err(Not::Address));
    assert_eq!(told.router(a("192.168.7.2")), Err(Not::Full));
    for text in [FOUR, "127.0.0.1", "224.0.0.1", SIX[1]] {
        assert_eq!(told.router(a(text)), Err(Not::Address), "{text}");
        assert_eq!(told.neighbour(a(text), PRINTER), Err(Not::Address));
    }
    for text in ["192.168.8.1", "192.168.7.255", "192.168.7.0", FAR_SIX] {
        assert_eq!(told.router(a(text)), Err(Not::Elsewhere), "{text}");
        assert_eq!(told.neighbour(a(text), PRINTER), Err(Not::Elsewhere));
    }
    for hardware in [[0; 6], [1, 0, 0, 0, 0, 1], [255; 6]] {
        assert_eq!(
            told.neighbour(a("192.168.7.3"), hardware),
            Err(Not::Hardware)
        );
    }
    assert_eq!(told, same);
    assert_eq!(next(&told, "192.168.7.3"), None);
    assert_eq!(next(&told, FAR), Some(ROUTER));
    assert_eq!(next(&told, "2001:db8:7::9"), None);
    assert_eq!(next(&told, FAR_SIX), Some(ROUTER));
    // Who is known already has the newer one.
    told.neighbour(a("192.168.7.9"), ROUTER).unwrap();
    assert_eq!(next(&told, "192.168.7.9"), Some(ROUTER));
    for n in 10..71 {
        let text = std::format!("2001:db8:7::1:{n}");
        told.neighbour(a(&text), PRINTER).unwrap();
    }
    assert_eq!(told.neighbour(a("192.168.7.3"), PRINTER), Err(Not::Full));
    assert_eq!(told.network(), [0xc0a8_0700, 24, 0xc0a8_0701, 0]);
    // A router of the other kind is none.
    let mut six = Told::NOTHING;
    six.address(a(SIX[0]), 64, Some(0)).unwrap();
    six.router(a("2001:db8:7::1")).unwrap();
    six.neighbour(a("2001:db8:7::1"), ROUTER).unwrap();
    assert_eq!(next(&six, FAR), None);
    assert_eq!(next(&six, FAR_SIX), Some(ROUTER));
}
