#![allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use crate::calls::{
    came_back, About, ABOUT, ABOUT_WORDS, ANOTHER, APP, AROUND, BEGIN, CLOSE, DONE, ECHO, ECHOES,
    EXCHANGE, FULL, INTERNET, LATER, NAMES, OPEN, REFUSED, ROOM, UDP,
};
use crate::datagrams::{Head, HEAD, LONGEST};
use crate::service::{Answer, Request, Stack};
use crate::tests_datagrams::{back, error, plain_sum};
use crate::tests_sockets::sockets;
use crate::work::{App, Done, Network, Not, Place, Slots, Step, Tables, Work, EACH, SHARE};
use crate::MOST_APPS;
use columen_filter::address::{Address, Prefix};
use columen_filter::calls::{halves, About as Lane};
use columen_filter::judge::{Own, Remote, Rule, Way, World};
use columen_filter::packet::{Kind, Why};
use columen_filter::ports::Ports;
use columen_filter::rounds::Done as Went;
use columen_net::calls::give;
use columen_net::Give;
use columen_rt::badge::InstanceBadge;
use columen_rt::secret::Secret;
use std::boxed::Box;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

const SLOT: usize = 2048;
pub(crate) const EPOCH: u64 = 1234;
const OURS: [u8; 4] = [192, 168, 7, 20];
const FAR: [u8; 4] = [9, 8, 7, 6];
const NEAR: [u8; 4] = [192, 168, 7, 9];
const ALL: u32 = APP | ECHOES | INTERNET | AROUND;
/// As many as the lane has in 64 KiB.
const SLOTS: u8 = 32;
/// Which lane of the filter it is.
const LANE: u8 = 1;

pub(crate) struct Chance(pub u64);

impl Chance {
    pub(crate) fn below(&mut self, below: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d) % below
    }
}

/// Memory, to which others write meanwhile if they are bad.
pub(crate) struct Memory {
    bytes: RefCell<Vec<u8>>,
    bad: RefCell<Option<Chance>>,
}

impl Memory {
    fn new() -> Memory {
        Memory {
            bytes: RefCell::new(vec![0; (64 + MOST_APPS * 32) * SLOT]),
            bad: RefCell::new(None),
        }
    }

    fn place(at: Place) -> usize {
        SLOT * match at {
            Place::Lane(slot) => usize::from(slot),
            Place::App(app, slot) => 64 + usize::from(app) * 32 + usize::from(slot),
        }
    }

    pub(crate) fn get(&self, from: Place, at: usize, bytes: usize) -> Vec<u8> {
        assert!(at + bytes <= SLOT);
        let start = Memory::place(from) + at;
        self.bytes.borrow()[start..start + bytes].to_vec()
    }

    pub(crate) fn put(&self, to: Place, at: usize, bytes: &[u8]) {
        assert!(at + bytes.len() <= SLOT);
        let start = Memory::place(to) + at;
        self.bytes.borrow_mut()[start..start + bytes.len()].copy_from_slice(bytes);
    }
}

impl Slots for Memory {
    fn read(&self, from: Place, at: usize, into: &mut [u8]) -> Option<()> {
        into.copy_from_slice(&self.get(from, at, into.len()));
        if let Some(chance) = &mut *self.bad.borrow_mut() {
            for _ in 0..chance.below(3) {
                let byte = chance.below(256) as u8;
                self.put(from, chance.below(70) as usize, &[byte]);
            }
        }
        Some(())
    }

    fn write(&mut self, to: Place, at: usize, bytes: &[u8]) -> Option<()> {
        self.put(to, at, bytes);
        Some(())
    }
}

fn leak<T>(one: T) -> &'static mut T {
    Box::leak(Box::new(one))
}

pub(crate) fn stack(apps: &[(usize, u64)]) -> Option<Stack> {
    let work = Work::new(Tables {
        apps: leak([App::NONE; MOST_APPS]),
        sockets: sockets(1, 0),
        network: leak(Network::NONE),
    });
    Stack::new(work, apps.iter().copied(), EPOCH)
}

/// The network of whoever has this number.
fn lane(network: u8) -> (Lane, World) {
    let [a, b, c, d] = OURS;
    let ours = Address::four([a, b, c + network, d]);
    let secret = Secret([3, 4]);
    let parts = [1, 1, 1, 0, 0, 0, 0, 0];
    let ports = Ports::drawn(&secret, [network.into(); 4], parts, [None; 16]);
    let about = Lane {
        changes: network.into(),
        four: Some(ours),
        bits: 24,
        six: None,
        names: [[1; 4], [0; 4], [0; 4]],
        longest: 1500,
        cable: (1, true),
        blocks: ports.blocks_of(LANE),
        single: [0; 16],
        sent: [0; 2],
        came: [0; 2],
        lost: 0,
        refused: [0; Why::ALL.len()],
    };
    let mut world = World::NONE;
    world.own[0] = Some(Own {
        address: ours,
        near: Prefix::of(ours, 24).unwrap(),
        lane: None,
    });
    world.ports = ports;
    let places = [Remote::Internet, Remote::Around];
    let all = places.map(|remote| [(Kind::Udp, remote), (Kind::Echo, remote)]);
    let to = world.rules[usize::from(LANE)].iter_mut();
    for (to, (kind, remote)) in to.zip(all.into_iter().flatten()) {
        *to = Some(Rule {
            way: Way::Out,
            kind,
            remote,
            ports: if kind == Kind::Udp {
                (1, 65535)
            } else {
                (0, 0)
            },
        });
    }
    (about, world)
}

/// A slot that came back, and for one that has any its head and its bytes.
type Back = (u8, Done, Option<(Head, Vec<u8>)>);

struct Rig {
    stack: Stack,
    memory: Memory,
    world: World,
    second: u32,
    /// Empty slots that the filter has.
    empty: Vec<u8>,
    /// Packets that wait there for somebody to be found.
    held: Vec<(u8, Vec<u8>)>,
    /// What each app was told, when it was answered.
    told: BTreeMap<u8, Vec<Back>>,
    woken: Vec<u8>,
    /// The number of changes that the last answer had.
    heard: u64,
}

pub(crate) fn badge(app: usize, n: u64, rights: u32) -> u64 {
    let badge = InstanceBadge::new(n * 32 + app as u64, rights);
    badge.unwrap().raw()
}

impl Rig {
    /// A network, and apps with all rights that have begun.
    fn new(apps: usize) -> Rig {
        let plan: Vec<_> = (0..apps).map(|app| (app, 1 << 16)).collect();
        let (about, world) = lane(0);
        let mut rig = Rig {
            stack: stack(&plan).unwrap(),
            memory: Memory::new(),
            world,
            second: 0,
            empty: vec![],
            held: vec![],
            told: BTreeMap::new(),
            woken: vec![],
            heard: 0,
        };
        rig.stack.work.lane_begins(SLOTS).unwrap();
        rig.stack.network(&about);
        for app in 0..apps {
            let (answer, words) = rig.ask(app, 1, ALL, BEGIN, &[]);
            assert_eq!(answer, Answer::Bell(app, 3));
            assert_eq!(words, [EPOCH, 32, 1]);
        }
        while rig.stack.wakes().is_some() {}
        rig
    }

    fn ask(
        &mut self,
        app: usize,
        n: u64,
        rights: u32,
        label: u16,
        words: &[u64],
    ) -> (Answer, Vec<u64>) {
        let mut room = [0; ROOM];
        room[..words.len()].copy_from_slice(words);
        let request = Request {
            badge: badge(app, n, rights),
            label,
            count: words.len(),
        };
        let heard = self.stack.handle(request, &mut room, self.second);
        let count = match heard.answer {
            Answer::Now(_, count) | Answer::Bell(_, count) => count,
            Answer::Later(_) => 0,
        };
        (heard.answer, room[..count].to_vec())
    }

    fn open(&mut self, app: usize, kind: u64) -> (u64, u16) {
        let (answer, words) = self.ask(app, 1, ALL, OPEN, &[EPOCH, kind, 0, 0, 0]);
        assert_eq!(answer, Answer::Now(DONE, 2));
        (words[0], words[1] as u16)
    }

    fn exchange(&mut self, app: usize, wakes: u64, gives: &[(u8, Give)]) -> Answer {
        let gives = gives.iter().map(|(slot, what)| give(*slot, *what));
        let words: Vec<u64> = [EPOCH, wakes].into_iter().chain(gives).collect();
        self.ask(app, 1, ALL, EXCHANGE, &words).0
    }

    /// Put a datagram in a slot, to be given.
    fn puts(&self, app: u8, slot: u8, to: (u64, [u8; 4], u16), bytes: &[u8]) -> (u8, Give) {
        let (socket, other, port) = to;
        let head = Head {
            socket,
            other: Address::four(other),
            port,
            lost: 0,
        };
        let place = Place::App(app, slot);
        self.memory.put(place, 0, &head.bytes());
        self.memory.put(place, HEAD, bytes);
        (slot, Give::Send((HEAD + bytes.len()) as u16))
    }

    /// The filter takes what there is for it, and has the packets to be sent.
    /// It would let each of them go.
    fn filter(&mut self) -> Vec<(u8, Vec<u8>)> {
        let mut packets = vec![];
        while let Some((slot, give)) = self.stack.work.give() {
            match give {
                Give::Fill => self.empty.push(slot),
                Give::Send(length) => {
                    let all = self.memory.get(Place::Lane(slot), 14, length.into());
                    let judged = self.world.out(LANE, &all[..all.len().min(128)], all.len());
                    assert!(judged.is_ok(), "{judged:?} {all:?}");
                    assert_eq!(plain_sum(&all[..20]), 0);
                    packets.push((slot, all));
                }
            }
        }
        packets
    }

    fn gives_back(&mut self, slot: u8, how: Went) {
        let went = self.stack.work.back(slot, how, &mut self.memory);
        went.unwrap();
    }

    /// The answers and the bells.
    fn hears(&mut self) {
        let mut room = [0; ROOM];
        while let Some((app, count)) = self.stack.answers(&mut room) {
            assert_eq!(room[0], EPOCH);
            self.told.entry(app).or_default();
            self.heard = room[1];
            for word in &room[2..count] {
                let (slot, how) = came_back(*word).unwrap();
                let place = Place::App(app, slot);
                let head = |long| {
                    let head = self.memory.get(place, 0, HEAD);
                    let head = Head::of(head.as_slice().try_into().unwrap()).unwrap();
                    Some((head, self.memory.get(place, HEAD, long)))
                };
                let more = match how {
                    Done::Filled(long) => head(usize::from(long) - HEAD),
                    Done::Unreachable | Done::TooLong(_) => head(0),
                    _ => None,
                };
                self.told.entry(app).or_default().push((slot, how, more));
            }
        }
        self.woken
            .extend(core::iter::from_fn(|| self.stack.wakes()));
    }

    /// Until there is nothing to do. What goes to these waits in the filter.
    fn rest(&mut self, nobody: &[[u8; 4]]) -> Vec<Vec<u8>> {
        let mut all = vec![];
        for _ in 0..10_000 {
            let step = self.stack.work.step(&mut self.memory).unwrap();
            self.hears();
            if step == Step::Did {
                continue;
            }
            let gives = self.stack.work.gives();
            for (slot, packet) in self.filter() {
                if nobody.iter().any(|nobody| packet[16..20] == nobody[..]) {
                    self.held.push((slot, packet));
                } else {
                    all.push(packet);
                    self.gives_back(slot, Went::Sent);
                }
            }
            if step == Step::Nothing && !gives {
                return all;
            }
        }
        panic!("it never rests");
    }

    /// A packet comes: whether the filter had a slot for it.
    fn comes(&mut self, packet: &[u8]) -> bool {
        let Some(slot) = self.empty.pop() else {
            return false;
        };
        self.memory.put(Place::Lane(slot), 14, packet);
        self.gives_back(slot, Went::Filled(packet.len() as u16));
        true
    }

    fn told(&mut self, app: u8) -> Vec<Back> {
        self.told.remove(&app).unwrap_or_default()
    }

    /// The same with others that wait on.
    fn looks_of(&mut self, app: u8) -> Vec<Back> {
        self.exchange(app.into(), 3, &[]);
        self.rest(&[NEAR]);
        self.told(app)
    }

    /// Give nothing, and have what there is.
    fn looks(&mut self, app: u8) -> Vec<Back> {
        assert_eq!(self.exchange(app.into(), 3, &[]), Answer::Later(app));
        self.rest(&[]);
        self.told(app)
    }
}

#[test]
fn a_question_goes_and_its_answer_comes() {
    for (kind, port) in [(UDP, 53), (ECHO, 7)] {
        let mut rig = Rig::new(2);
        let (socket, ours) = rig.open(1, kind);
        let (_, others) = rig.open(0, kind);
        assert_ne!(ours, others);
        let asks = rig.puts(1, 5, (socket, FAR, port), b"who is it?");
        let gives = [asks, (6, Give::Fill), (7, Give::Fill)];
        assert_eq!(rig.exchange(1, 3, &gives), Answer::Later(1));
        let sent = rig.rest(&[]);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0][28..], *b"who is it?");
        assert_eq!(rig.told(1), [(5, Done::Sent, None)]);
        assert!(rig.woken.is_empty());

        assert!(rig.comes(&back(&sent[0])));
        assert_eq!(rig.rest(&[]), Vec::<Vec<u8>>::new());
        // It is woken once, and then it looks.
        assert!(rig.comes(&back(&sent[0])));
        rig.rest(&[]);
        assert_eq!(rig.woken, [1]);
        let all = rig.looks(1);
        let head = Head {
            socket,
            other: Address::four(FAR),
            port,
            lost: 0,
        };
        let is = Some((head, b"who is it?".to_vec()));
        let filled = Done::Filled(42);
        assert_eq!(all, [(6, filled, is.clone()), (7, filled, is)]);
        assert!(rig.looks(0).is_empty());
        assert_eq!(rig.stack.work.strange(), 0);
    }
}

#[test]
fn nobody_gets_what_is_not_for_them() {
    let mut rig = Rig::new(1);
    let only = halves(Address::four(FAR));
    let (_, words) = rig.ask(0, 1, ALL, OPEN, &[EPOCH, UDP, only[0], only[1], 53]);
    let (socket, asked) = (words[0], rig.puts(0, 0, (words[0], FAR, 53), b"?"));
    let gives: Vec<_> = (1..32).map(|slot| (slot, Give::Fill)).collect();
    rig.exchange(0, 3, &[&[asked], &gives[..]].concat());
    let sent = rig.rest(&[]).remove(0);
    rig.told(0);
    let good = back(&sent);
    // By another one, from another port, to another of ours, and damaged.
    let change = |at: usize, by: u8| {
        let mut bad = good.clone();
        bad[at] ^= by;
        // Both sums are right all the same.
        bad[26..28].fill(0);
        bad[10..12].fill(0);
        let sum = plain_sum(&bad[..20]).to_be_bytes();
        bad[10..12].copy_from_slice(&sum);
        bad
    };
    let mut damaged = good.clone();
    damaged[28] ^= 1;
    for bad in [change(15, 1), change(21, 1), change(23, 1), damaged] {
        assert!(rig.comes(&bad));
        rig.rest(&[]);
        assert!(rig.looks(0).is_empty());
    }
    assert_eq!(rig.stack.work.strange(), 4);
    // The slot that was written to for the sum is not lost.
    for _ in 1..32 {
        assert!(rig.comes(&change(28, 1)));
        rig.rest(&[]);
    }
    assert_eq!(rig.looks(0).len(), 31);
    // And it is for the socket no more once that is closed.
    let closed = rig.ask(0, 1, ALL, CLOSE, &[EPOCH, socket]);
    assert_eq!(closed.0, Answer::Now(DONE, 0));
    rig.exchange(0, 3, &gives);
    assert!(rig.comes(&good));
    rig.rest(&[]);
    assert_eq!((rig.told(0), rig.stack.work.strange()), (vec![], 5));
}

#[test]
fn what_an_app_may_not_is_refused() {
    let mut rig = Rig::new(2);
    let (udp, _) = rig.open(0, UDP);
    let (echo, _) = rig.open(0, ECHO);
    let (theirs, _) = rig.open(1, UDP);
    let (theirs, closed) = (theirs + (1 << 6) + 3, {
        let (closed, _) = rig.open(0, UDP);
        rig.ask(0, 1, ALL, CLOSE, &[EPOCH, closed]);
        closed
    });
    let only = halves(Address::four(FAR));
    let (_, words) = rig.ask(0, 1, ALL, OPEN, &[EPOCH, UDP, only[0], only[1], 53]);
    let only = words[0];
    let (_, words) = rig.ask(
        0,
        1,
        ALL,
        OPEN,
        &[
            EPOCH,
            ECHO,
            halves(Address::four(FAR))[0],
            halves(Address::four(FAR))[1],
            0,
        ],
    );
    let echoes = words[0];
    let (is, no) = (Done::Sent, Done::Refused);
    for (to, how) in [
        ((udp, FAR, 53), is),
        ((udp, NEAR, 53), is),
        ((echo, FAR, 0), is),
        ((only, FAR, 53), is),
        ((echoes, FAR, 9), is),
        ((theirs, FAR, 53), no(Not::Socket)),
        ((closed, FAR, 53), no(Not::Socket)),
        ((0, FAR, 53), no(Not::Socket)),
        ((udp, FAR, 0), no(Not::Place)),
        ((only, FAR, 54), no(Not::Place)),
        ((only, NEAR, 53), no(Not::Place)),
        ((echoes, NEAR, 9), no(Not::Place)),
        // Ourselves, everybody here, everybody, a group, and nobody.
        ((udp, OURS, 53), no(Not::Place)),
        ((udp, [192, 168, 7, 255], 53), no(Not::Place)),
        ((udp, [255; 4], 53), no(Not::Place)),
        ((udp, [224, 0, 0, 1], 53), no(Not::Place)),
        ((udp, [0; 4], 53), no(Not::Place)),
        ((udp, [127, 0, 0, 1], 53), no(Not::Place)),
    ] {
        let gives = [rig.puts(0, 0, to, b"?")];
        rig.exchange(0, 3, &gives);
        let sent = rig.rest(&[]);
        assert_eq!(rig.told(0), [(0, how, None)], "{to:?}");
        assert_eq!(sent.len(), usize::from(how == is));
    }
    // One that isn't of IPv4, and a head with more in it.
    for (at, byte) in [(8, 0x20), (26, 1)] {
        let gives = [rig.puts(0, 0, (udp, FAR, 53), b"?")];
        rig.memory.put(Place::App(0, 0), at, &[byte]);
        rig.exchange(0, 3, &gives);
        assert!(rig.rest(&[]).is_empty());
        assert!(matches!(
            rig.told(0)[..],
            [(0, Done::Refused(Not::Place | Not::Broken), _)]
        ));
    }
}

#[test]
fn rights_are_what_the_badge_says() {
    for rights in 0..16 {
        let mut rig = Rig::new(1);
        let mut ask = |label, words: &[u64]| rig.ask(0, 2, rights, label, words).0;
        if rights & APP == 0 {
            for (label, words) in [
                (BEGIN, &[][..]),
                (ABOUT, &[]),
                (OPEN, &[EPOCH, UDP, 0, 0, 0]),
            ] {
                assert_eq!(ask(label, words), Answer::Now(REFUSED, 0));
            }
            continue;
        }
        assert_eq!(ask(BEGIN, &[]), Answer::Bell(0, 3));
        let anywhere = rights & (INTERNET | AROUND) != 0;
        for (kind, right, may) in [(UDP, 0, anywhere), (ECHO, ECHOES, rights & ECHOES != 0)] {
            let (answer, words) = rig.ask(0, 2, rights, OPEN, &[EPOCH, kind, 0, 0, 0]);
            assert_eq!(answer == Answer::Now(DONE, 2), may);
            if !may {
                continue;
            }
            for (to, needs) in [(FAR, INTERNET), (NEAR, AROUND), ([10, 1, 1, 1], AROUND)] {
                let (slot, give_) = rig.puts(0, 0, (words[0], to, 53), b"?");
                let words = [EPOCH, 3, give(slot, give_)];
                rig.ask(0, 2, rights, EXCHANGE, &words);
                let sent = rig.rest(&[]).len() == 1;
                assert_eq!(sent, rights & (needs | right) == needs | right);
                let how = if sent {
                    Done::Sent
                } else {
                    Done::Refused(Not::Right)
                };
                assert_eq!(rig.told(0), [(0, how, None)]);
            }
        }
    }
}

/// Who may ask for names may go to whom the network named for that, and to
/// nobody else.
#[test]
fn who_asks_for_names_goes_to_their_servers_alone() {
    const SERVER: [u8; 4] = [1; 4];
    for rights in [APP | NAMES, APP | AROUND, APP | AROUND | NAMES] {
        let names = rights & NAMES != 0;
        let mut rig = Rig::new(1);
        rig.ask(0, 2, rights, BEGIN, &[]);
        let echo = rig.ask(0, 2, rights, OPEN, &[EPOCH, ECHO, 0, 0, 0]).0;
        assert_eq!(echo, Answer::Now(REFUSED, 0));
        let (answer, words) = rig.ask(0, 2, rights, OPEN, &[EPOCH, UDP, 0, 0, 0]);
        assert_eq!(answer, Answer::Now(DONE, 2));
        let may = |rig: &mut Rig, to, port| {
            let (slot, give_) = rig.puts(0, 0, (words[0], to, port), b"?");
            rig.ask(0, 2, rights, EXCHANGE, &[EPOCH, 3, give(slot, give_)]);
            rig.rest(&[]);
            let (_, how, _) = rig.told(0)[0];
            assert!(
                matches!(how, Done::Sent | Done::Refused(Not::Right)),
                "{how:?}"
            );
            how == Done::Sent
        };
        assert_eq!(may(&mut rig, SERVER, 53), names);
        for (to, port) in [(SERVER, 54), ([1, 1, 1, 2], 53), (FAR, 53)] {
            assert!(!may(&mut rig, to, port), "{to:?} {port}");
        }
        assert_eq!(may(&mut rig, NEAR, 53), rights & AROUND != 0);
        // The network names another, and is the same else.
        let (mut about, _) = lane(0);
        about.names = [[0; 4], FAR, [0; 4]];
        about.changes += 1;
        rig.stack.network(&about);
        assert!(!may(&mut rig, SERVER, 53));
        assert_eq!(may(&mut rig, FAR, 53), names);
    }
}

/// A stack rings for every app when it begins: who listens from its start hears
/// of it by that.
#[test]
fn a_new_one_rings_for_all() {
    let mut stack = stack(&[(0, 1 << 16)]).unwrap();
    let mut rung = || core::iter::from_fn(|| stack.wakes()).collect::<Vec<_>>();
    assert_eq!(rung(), (0..32).collect::<Vec<_>>());
    assert!(rung().is_empty());
}

#[test]
fn calls_that_say_nothing_change_nothing() {
    let mut rig = Rig::new(1);
    let (socket, _) = rig.open(0, UDP);
    let refused = Answer::Now(REFUSED, 0);
    let fill = give(0, Give::Fill);
    let [high, low] = halves(Address::four(FAR));
    for (label, words) in [
        (BEGIN, &[0][..]),
        (ABOUT, &[0]),
        (0, &[]),
        (6, &[EPOCH]),
        (EXCHANGE, &[]),
        (EXCHANGE, &[EPOCH]),
        (EXCHANGE, &[EPOCH, 4]),
        (EXCHANGE, &[EPOCH, 3, fill, fill]),
        (EXCHANGE, &[EPOCH, 3, fill, give(32, Give::Fill)]),
        (EXCHANGE, &[EPOCH, 3, fill, give(1, Give::Send(31))]),
        (EXCHANGE, &[EPOCH, 3, fill, give(1, Give::Send(1600))]),
        (OPEN, &[EPOCH, UDP, 0, 0]),
        (OPEN, &[EPOCH, UDP, 0, 0, 1]),
        (OPEN, &[EPOCH, 3, 0, 0, 0]),
        (OPEN, &[EPOCH, UDP, high, low, 0]),
        (OPEN, &[EPOCH, UDP, high, low, 65536]),
        (OPEN, &[EPOCH, ECHO, high, low, 1]),
        (OPEN, &[EPOCH, UDP, 1, low, 1]),
        (CLOSE, &[EPOCH]),
        (CLOSE, &[EPOCH, socket, 0]),
        (CLOSE, &[EPOCH, socket + 1]),
    ] {
        assert_eq!(
            rig.ask(0, 1, ALL, label, words).0,
            refused,
            "{label} {words:x?}"
        );
    }
    // Slot 0 is the app's still.
    assert_eq!(rig.exchange(0, 3, &[(0, Give::Fill)]), Answer::Later(0));
    // Its second thread is refused, and then it has given that one.
    assert_eq!(rig.exchange(0, 3, &[]), refused);
    rig.rest(&[]);
    assert_eq!(rig.exchange(0, 3, &[(0, Give::Fill)]), refused);
    for (n, epoch) in [(1, EPOCH + 1), (2, EPOCH)] {
        for (label, words) in [(EXCHANGE, &[epoch, 3][..]), (OPEN, &[epoch, UDP, 0, 0, 0])] {
            let (answer, words) = rig.ask(0, n, ALL, label, words);
            assert_eq!((answer, words), (Answer::Now(ANOTHER, 1), vec![EPOCH]));
        }
    }
    // Who isn't in the plan has nothing here.
    assert_eq!(rig.ask(1, 1, ALL, BEGIN, &[]).0, refused);
    // And nobody has slots that their memory hasn't.
    let mut small = stack(&[(0, 4 * SLOT as u64 + 2047)]).unwrap();
    for (label, words, answer) in [
        (BEGIN, vec![], Answer::Bell(0, 3)),
        (EXCHANGE, vec![EPOCH, 3, give(4, Give::Fill)], refused),
        (
            EXCHANGE,
            vec![EPOCH, 3, give(3, Give::Fill)],
            Answer::Later(0),
        ),
    ] {
        let mut room = [0; ROOM];
        room[..words.len()].copy_from_slice(&words);
        let request = Request {
            badge: badge(0, 1, ALL),
            label,
            count: words.len(),
        };
        let heard = small.handle(request, &mut room, 0);
        assert_eq!((heard.answer, heard.ends), (answer, None));
        assert!(label != BEGIN || room[1] == 4);
    }
    let many: Vec<_> = (0..=MOST_APPS).map(|n| (n, 1 << 16)).collect();
    assert!(stack(&many).is_none() && stack(&many[1..]).is_some());
}

#[test]
fn a_word_says_one_thing_or_nothing() {
    let all = Not::ALL.map(Done::Refused);
    let more = [
        Done::Sent,
        Done::Unreachable,
        Done::Filled(32),
        Done::Filled(1504),
        Done::TooLong(0),
        Done::TooLong(1472),
    ];
    let mut words = vec![];
    for how in all.into_iter().chain(more) {
        for slot in [0, 31] {
            let word = crate::calls::back(slot, how);
            assert_eq!(came_back(word), Some((slot, how)));
            assert!(!words.contains(&word));
            words.push(word);
        }
        assert_eq!(came_back(crate::calls::back(32, how)), None);
    }
    for (kind, with) in [
        (0u64, 1u64),
        (1, 31),
        (1, 1505),
        (2, 5),
        (3, 1473),
        (4, 1),
        (5, 0),
    ] {
        assert_eq!(came_back(kind << 32 | with << 16), None, "{kind} {with}");
    }
}

#[test]
fn so_long_and_no_longer() {
    let mut rig = Rig::new(1);
    let (socket, _) = rig.open(0, UDP);
    let bytes = vec![7; 1482];
    let sends = |rig: &mut Rig, long: usize| {
        let gives = [rig.puts(0, 0, (socket, FAR, 53), &bytes[..long])];
        rig.exchange(0, 3, &gives);
        let sent = rig.rest(&[]);
        (sent.first().map(Vec::len), rig.told(0)[0].1)
    };
    assert_eq!(sends(&mut rig, 0), (Some(28), Done::Sent));
    assert_eq!(sends(&mut rig, LONGEST), (Some(1500), Done::Sent));
    assert_eq!(sends(&mut rig, LONGEST + 1), (None, Done::TooLong(1472)));
    let (mut about, _) = lane(0);
    about.longest = 1400;
    rig.stack.network(&about);
    assert_eq!(sends(&mut rig, 1372), (Some(1400), Done::Sent));
    assert_eq!(sends(&mut rig, 1373), (None, Done::TooLong(1372)));
    // And the longest comes in.
    rig.exchange(0, 3, &[(1, Give::Fill)]);
    let long = rig.puts(0, 0, (socket, FAR, 53), &bytes[..1372]);
    rig.rest(&[]);
    rig.exchange(0, 3, &[long]);
    let mut came = back(&rig.rest(&[]).remove(0));
    came.extend([7; 100]);
    came[2..4].copy_from_slice(&1500u16.to_be_bytes());
    came[10..12].fill(0);
    let sum = plain_sum(&came[..20]).to_be_bytes();
    came[10..12].copy_from_slice(&sum);
    came[24..26].copy_from_slice(&1480u16.to_be_bytes());
    came[26..28].fill(0);
    rig.told(0);
    assert!(rig.comes(&came));
    rig.rest(&[]);
    let told = rig.looks(0);
    let (_, Done::Filled(1504), Some((_, is))) = &told[0] else {
        panic!("{told:?}");
    };
    assert_eq!(is[..], bytes[..1472]);
}

#[test]
fn what_finds_no_slot_is_counted() {
    let mut rig = Rig::new(1);
    let (socket, _) = rig.open(0, UDP);
    let gives = [rig.puts(0, 0, (socket, FAR, 53), b"?")];
    rig.exchange(0, 3, &gives);
    let good = back(&rig.rest(&[]).remove(0));
    for _ in 0..40 {
        assert!(rig.comes(&good));
        rig.rest(&[]);
    }
    assert!(rig.woken.is_empty());
    rig.told(0);
    rig.exchange(0, 3, &[(1, Give::Fill), (2, Give::Fill)]);
    rig.rest(&[]);
    assert!(rig.comes(&good) && rig.comes(&good));
    rig.rest(&[]);
    let told = rig.looks(0);
    let lost = told
        .iter()
        .map(|(_, _, more)| more.as_ref().unwrap().0.lost);
    assert_eq!(lost.collect::<Vec<_>>(), [40, 0]);
}

#[test]
fn an_app_hears_why_nobody_answers() {
    let mut rig = Rig::new(1);
    let (socket, _) = rig.open(0, UDP);
    let is = |told: &[Back], how: Done, to: [u8; 4], port: u16| {
        let [(_, was, Some((head, _)))] = told else {
            panic!("{told:?}");
        };
        let whose = (head.socket, head.other, head.port);
        assert_eq!((*was, whose), (how, (socket, Address::four(to), port)));
    };
    // By somebody on the way.
    let fills: Vec<_> = (1..5).map(|slot| (slot, Give::Fill)).collect();
    let asks = rig.puts(0, 0, (socket, FAR, 53), b"?");
    rig.exchange(0, 3, &[&[asks], &fills[..]].concat());
    let sent = rig.rest(&[]).remove(0);
    rig.told(0);
    assert!(rig.comes(&error(&sent, [3, 1], [0; 4])));
    rig.rest(&[]);
    assert_eq!(rig.woken, [0]);
    is(&rig.looks(0), Done::Unreachable, FAR, 53);
    for (says, longest) in [(0, 1252), (1400, 1372), (9000, 1472)] {
        let [a, b] = u16::to_be_bytes(says);
        assert!(rig.comes(&error(&sent, [3, 4], [0, 0, a, b])));
        rig.rest(&[]);
        is(&rig.looks(0), Done::TooLong(longest), FAR, 53);
    }
    // And by the filter. It waits there, and the app is woken for the end.
    for closed in [false, true] {
        let asks = rig.puts(0, 0, (socket, NEAR, 9), b"?");
        rig.exchange(0, 3, &[asks, (1, Give::Fill)]);
        rig.rest(&[NEAR]);
        assert!(matches!(rig.told(0)[..], [(0, Done::Sent, None)]));
        if closed {
            rig.ask(0, 1, ALL, CLOSE, &[EPOCH, socket]);
        }
        rig.woken.clear();
        let (slot, _) = rig.held.remove(0);
        rig.gives_back(slot, Went::Refused(Why::NoWay));
        rig.hears();
        assert_eq!(rig.woken.is_empty(), closed);
        let told = rig.looks(0);
        if closed {
            assert_eq!(told, []);
        } else {
            is(&told, Done::Unreachable, NEAR, 9);
        }
    }
}

#[test]
fn another_network_ends_what_was_open() {
    let mut rig = Rig::new(2);
    let (socket, _) = rig.open(0, UDP);
    let about = |rig: &mut Rig| {
        let (answer, words) = rig.ask(0, 1, ALL, ABOUT, &[]);
        assert_eq!(answer, Answer::Now(DONE, ABOUT_WORDS));
        About::of(words.as_slice().try_into().unwrap())
    };
    let was = About {
        changes: 1,
        networks: 1,
        four: Some(OURS),
        bits: 24,
        names: [[1; 4], [0; 4], [0; 4]],
        longest: 1472,
        is_in: true,
    };
    assert_eq!(about(&mut rig), was);
    // The same once more is nothing, and other names end nothing.
    let (mut is, _) = lane(0);
    is.changes = 7;
    rig.stack.network(&is);
    rig.hears();
    assert_eq!(rig.woken, []);
    is.names = [[2; 4]; 3];
    rig.stack.network(&is);
    rig.hears();
    assert_eq!(rig.woken, (0..32).collect::<Vec<_>>());
    let names = [[2; 4]; 3];
    let now = About {
        changes: 2,
        names,
        ..was
    };
    assert_eq!(about(&mut rig), now);
    let sends = |rig: &mut Rig, socket| {
        let gives = [rig.puts(0, 0, (socket, FAR, 53), b"?")];
        rig.exchange(0, 3, &gives);
        (rig.rest(&[]), rig.told(0)[0].1)
    };
    let (sent, how) = sends(&mut rig, socket);
    assert_eq!(rig.heard, 2);
    assert_eq!(how, Done::Sent);

    let mut socket = socket;
    for network in [1, 2] {
        let (is, world) = lane(network);
        rig.world = world;
        rig.stack.network(&is);
        assert_eq!(about(&mut rig).networks, 1 + u64::from(network));
        assert_eq!(
            sends(&mut rig, socket),
            (vec![], Done::Refused(Not::Elsewhere))
        );
        // What comes for the old address is for nobody.
        rig.exchange(0, 3, &[(1, Give::Fill)]);
        assert!(rig.comes(&back(&sent[0])));
        rig.rest(&[]);
        assert!(rig.looks(0).is_empty());
        let (anew, _) = rig.open(0, UDP);
        assert_eq!(sends(&mut rig, anew).1, Done::Sent);
        socket = anew;
    }
    // The same address with other ports is another network as well.
    let mut is = lane(2).0;
    is.blocks = lane(1).0.blocks;
    rig.stack.network(&is);
    assert_eq!(about(&mut rig).networks, 4);
    assert_eq!(sends(&mut rig, socket).1, Done::Refused(Not::Elsewhere));
    // And without any network nothing can be opened.
    let mut is = lane(0).0;
    is.four = None;
    rig.stack.network(&is);
    let later = Answer::Now(LATER, 0);
    assert_eq!(rig.ask(0, 1, ALL, OPEN, &[EPOCH, UDP, 0, 0, 0]).0, later);
    assert_eq!(about(&mut rig).four, None);
}

#[test]
fn the_next_instance_has_nothing_of_the_last() {
    let mut rig = Rig::new(1);
    let (socket, _) = rig.open(0, UDP);
    for _ in 1..64 {
        rig.open(0, UDP);
    }
    let full = Answer::Now(FULL, 0);
    assert_eq!(rig.ask(0, 1, ALL, OPEN, &[EPOCH, UDP, 0, 0, 0]).0, full);
    let gives = [rig.puts(0, 0, (socket, NEAR, 53), b"?"), (1, Give::Fill)];
    rig.exchange(0, 3, &gives);
    rig.rest(&[NEAR]);
    rig.told(0);
    // One call waits still, as does a datagram.
    let gives = [rig.puts(0, 2, (socket, FAR, 53), b"?")];
    rig.exchange(0, 3, &gives);
    let request = Request {
        badge: badge(0, 2, ALL),
        label: BEGIN,
        count: 0,
    };
    let heard = rig.stack.handle(request, &mut [0; ROOM], 0);
    assert_eq!((heard.answer, heard.ends), (Answer::Bell(0, 3), Some(0)));
    assert!(rig.rest(&[]).is_empty());
    let (slot, _) = rig.held.remove(0);
    rig.gives_back(slot, Went::Refused(Why::NoWay));
    rig.rest(&[]);
    assert!(rig.told.is_empty() && rig.woken.is_empty());
    // The old one is nobody now, the new one has all its slots, and the
    // ports of the old one wait on its account.
    let word = give(0, Give::Fill);
    let (answer, _) = rig.ask(0, 1, ALL, EXCHANGE, &[EPOCH, 3, word]);
    assert_eq!(answer, Answer::Now(ANOTHER, 1));
    let words: Vec<u64> = (0..32).map(|slot| give(slot, Give::Fill)).collect();
    let words = [&[EPOCH, 3], &words[..]].concat();
    assert_eq!(rig.ask(0, 2, ALL, EXCHANGE, &words).0, Answer::Later(0));
    // An answer and a bell that nobody was given yet are for nobody, too.
    for _ in 0..2 {
        let words = [EPOCH, 3, give(0, Give::Fill)];
        rig.ask(0, 3, ALL, BEGIN, &[]);
        rig.ask(0, 3, ALL, EXCHANGE, &words);
        rig.rest(&[]);
        rig.told(0);
        let (number, _) = {
            let (_, words) = rig.ask(0, 3, ALL, OPEN, &[EPOCH, UDP, 0, 0, 0]);
            (words[0], words[1])
        };
        let (slot, what) = rig.puts(0, 1, (number, FAR, 53), b"?");
        rig.ask(0, 3, ALL, EXCHANGE, &[EPOCH, 3, give(slot, what)]);
        let sent = rig.rest(&[]).remove(0);
        rig.told(0);
        rig.comes(&back(&sent));
        rig.stack.work.step(&mut rig.memory).unwrap();
        rig.ask(0, 2, ALL, BEGIN, &[]);
        rig.hears();
        assert!(rig.woken.is_empty());
        rig.ask(0, 2, ALL, EXCHANGE, &[EPOCH, 3]);
        rig.stack.work.step(&mut rig.memory).unwrap();
        rig.ask(0, 2, ALL, BEGIN, &[]);
        rig.hears();
        assert!(rig.told.is_empty());
    }
    rig.second += 120;
    for left in [true, true, true, false] {
        for _ in 0..64 {
            let (answer, _) = rig.ask(0, 2, ALL, OPEN, &[EPOCH, UDP, 0, 0, 0]);
            let now = if left { Answer::Now(DONE, 2) } else { full };
            assert!(answer == now || !left);
        }
        rig.ask(0, 2, ALL, BEGIN, &[]);
    }
}

#[test]
fn another_filter_has_all_slots() {
    let mut rig = Rig::new(1);
    let (socket, port) = rig.open(0, UDP);
    let gives: Vec<_> = (0..20)
        .map(|slot| rig.puts(0, slot, (socket, NEAR, 53), b"?"))
        .collect();
    rig.exchange(0, 3, &[&gives[..], &[(20, Give::Fill)]].concat());
    rig.rest(&[NEAR]);
    // Half of the sixteen: it waits for more.
    assert_eq!((rig.held.len(), rig.told(0).len()), (8, 8));
    rig.held.clear();
    rig.empty.clear();
    rig.stack.work.lane_begins(SLOTS).unwrap();
    rig.stack.network(&lane(0).0);
    let sent = rig.rest(&[]);
    assert_eq!((sent.len(), rig.empty.len()), (12, 16));
    // The port is the same, so that an answer comes.
    assert_eq!(sent[0][20..22], port.to_be_bytes());
    assert!(rig.comes(&back(&sent[0])));
    rig.rest(&[]);
    assert_eq!(rig.looks(0).len(), 13);
    for slots in [0, 1, 65] {
        assert!(rig.stack.work.lane_begins(slots).is_err());
    }
    assert!(rig.stack.work.lane_begins(64).is_ok());
}

#[test]
fn a_filter_that_lies_is_noticed() {
    let mut rig = Rig::new(1);
    let (socket, _) = rig.open(0, UDP);
    let gives = [rig.puts(0, 0, (socket, NEAR, 53), b"?")];
    rig.exchange(0, 3, &gives);
    rig.rest(&[NEAR]);
    let (sent, empty) = (rig.held[0].0, rig.empty[0]);
    for (slot, how) in [
        (sent, Went::Filled(100)),
        (empty, Went::Sent),
        (empty, Went::Refused(Why::NoWay)),
        (sent + 1, Went::Sent),
        (64, Went::Sent),
    ] {
        let mut rig = Rig::new(1);
        let (socket, _) = rig.open(0, UDP);
        let gives = [rig.puts(0, 0, (socket, NEAR, 53), b"?")];
        rig.exchange(0, 3, &gives);
        rig.rest(&[NEAR]);
        let back = rig.stack.work.back(slot, how, &mut rig.memory);
        assert!(back.is_err(), "{slot} {how:?}");
    }
    // Nor does it give one back twice.
    rig.gives_back(sent, Went::Sent);
    let back = rig.stack.work.back(sent, Went::Sent, &mut rig.memory);
    assert!(back.is_err());
}

#[test]
fn who_is_woken_is_woken_once() {
    for (wakes, woken) in [(0, 0), (1, 0), (2, 1), (3, 1)] {
        let mut rig = Rig::new(1);
        let (socket, _) = rig.open(0, UDP);
        // It is answered when its turn is over for want of slots, and the
        // others go after that.
        let gives: Vec<_> = (0..32)
            .map(|slot| rig.puts(0, slot, (socket, FAR, 53), b"?"))
            .collect();
        rig.exchange(0, wakes, &gives);
        assert_eq!(rig.rest(&[]).len(), 32);
        assert_eq!(rig.woken.len(), woken, "{wakes}");
    }
    // Something in an empty slot is another matter than a slot that was sent.
    for (wakes, woken) in [(0, 0), (1, 1), (2, 0), (3, 1)] {
        for error_ in [false, true] {
            let mut rig = Rig::new(1);
            let (socket, _) = rig.open(0, UDP);
            let asks = rig.puts(0, 0, (socket, FAR, 53), b"?");
            rig.exchange(0, wakes, &[asks, (1, Give::Fill), (2, Give::Fill)]);
            let sent = rig.rest(&[]).remove(0);
            assert!(rig.woken.is_empty());
            for _ in 0..2 {
                rig.comes(&if error_ {
                    error(&sent, [3, 1], [0; 4])
                } else {
                    back(&sent)
                });
                rig.rest(&[]);
            }
            assert_eq!(rig.woken.len(), woken, "{wakes} {error_}");
        }
    }
}

#[test]
fn who_sends_to_nowhere_stops_nobody() {
    let mut rig = Rig::new(4);
    let open: Vec<_> = (0..4).map(|app| rig.open(app, UDP).0).collect();
    for app in 0..3u8 {
        let to = (open[usize::from(app)], NEAR, 53);
        let gives: Vec<_> = (0..32).map(|slot| rig.puts(app, slot, to, b"?")).collect();
        rig.exchange(app.into(), 3, &gives);
    }
    assert!(rig.rest(&[NEAR]).is_empty());
    assert!(rig.held.len() < 16, "{}", rig.held.len());
    // Who has others goes on, as often as it wants.
    let to = (open[3], FAR, 53);
    for _ in 0..3 {
        let gives: Vec<_> = (0..32).map(|slot| rig.puts(3, slot, to, b"?")).collect();
        rig.exchange(3, 3, &gives);
        assert_eq!(rig.rest(&[NEAR]).len(), 32);
        assert_eq!(rig.told(3).len() + rig.looks(3).len(), 32);
    }
}

#[test]
fn a_step_is_one_turn_and_says_what_it_did() {
    let mut rig = Rig::new(6);
    let open: Vec<_> = (0..6).map(|app| rig.open(app, UDP).0).collect();
    let many = |rig: &mut Rig, app: u8, to: [u8; 4], many: u8| {
        let to = (open[usize::from(app)], to, 53);
        let gives: Vec<_> = (0..many)
            .map(|slot| rig.puts(app, slot, to, b"?"))
            .collect();
        let answer = rig.exchange(app.into(), 3, &gives);
        assert_eq!(answer, Answer::Later(app));
    };
    let step = |rig: &mut Rig| rig.stack.work.step(&mut rig.memory).unwrap();
    for app in 0..2 {
        many(&mut rig, app, FAR, 1);
    }
    assert_eq!(step(&mut rig), Step::Did);
    assert_eq!(step(&mut rig), Step::Did);
    rig.hears();
    many(&mut rig, 0, FAR, 1);
    // The lane had its turn in between.
    assert_eq!(step(&mut rig), Step::Round);
    assert_eq!(step(&mut rig), Step::Nothing);
    rig.rest(&[]);

    // One after the other, as often as slots are missing.
    rig.told.clear();
    for app in 0..2 {
        many(&mut rig, app, FAR, 32);
    }
    let mut did = vec![];
    for _ in 0..30 {
        let how = step(&mut rig);
        rig.hears();
        let packets = rig.filter();
        let mut whose = |packet: &[u8]| {
            let port = u16::from_be_bytes([packet[20], packet[21]]);
            rig.stack.work.sockets().at(port).unwrap().0
        };
        let mut whose: Vec<_> = packets.iter().map(|(_, packet)| whose(packet)).collect();
        for (slot, _) in packets {
            rig.gives_back(slot, Went::Sent);
        }
        let count = whose.len();
        whose.dedup();
        assert!(whose.len() <= 1);
        // Nothing is said of nothing, or the cell would never rest.
        assert_eq!(how == Step::Nothing, count == 0);
        did.push((whose.first().copied(), count));
    }
    let all: usize = did.iter().map(|(_, count)| count).sum();
    assert_eq!(all, 64);

    // Nobody can send: nothing is done, but for what comes, and for those
    // that call.
    for app in 0..2 {
        rig.looks(app);
    }
    rig.told.clear();
    for app in 0..6 {
        many(&mut rig, app, NEAR, 9);
    }
    rig.rest(&[NEAR]);
    assert_eq!(rig.held.len(), 16);
    assert_eq!(step(&mut rig), Step::Nothing);
    let packet = back(&rig.held[0].1);
    rig.comes(&packet);
    assert_eq!(step(&mut rig), Step::Round);
    assert_eq!(step(&mut rig), Step::Nothing);
    rig.told.clear();
    rig.exchange(5, 3, &[]);
    assert_eq!(step(&mut rig), Step::Round);
    rig.hears();
    assert!(rig.told.contains_key(&5));
    assert_eq!(step(&mut rig), Step::Nothing);
}

#[test]
fn who_had_to_wait_by_its_own_fault_gets_no_more_for_it() {
    let mut rig = Rig::new(2);
    let (bad, port) = rig.open(0, UDP);
    let (good, _) = rig.open(1, UDP);
    let bytes = [0; LONGEST];
    let gives: Vec<_> = (0..32)
        .map(|slot| rig.puts(0, slot, (bad, NEAR, 53), &bytes))
        .collect();
    rig.exchange(0, 3, &gives);
    rig.rest(&[NEAR]);
    let sends = |rig: &mut Rig| {
        let gives: Vec<_> = (0..32)
            .map(|slot| rig.puts(1, slot, (good, FAR, 53), &bytes))
            .collect();
        rig.exchange(1, 3, &gives);
    };
    for _ in 0..30 {
        sends(&mut rig);
        rig.rest(&[NEAR]);
        rig.looks_of(1);
    }
    for (slot, _) in core::mem::take(&mut rig.held) {
        rig.gives_back(slot, Went::Sent);
    }
    sends(&mut rig);
    let whose = rig.rest(&[]);
    let whose = whose
        .iter()
        .map(|packet| packet[20..22] == port.to_be_bytes());
    let whose: Vec<bool> = whose.collect();
    let turns = whose.chunk_by(|one, other| one == other);
    let longest = turns.filter(|turn| turn[0]).map(<[bool]>::len).max();
    // So many cost a share, and one more what was left.
    let most = SHARE / (HEAD + LONGEST + EACH) + 1;
    assert!(longest.unwrap() <= most, "{whose:?}");
}

#[test]
fn each_gets_as_many_bytes_as_the_others() {
    let mut rig = Rig::new(3);
    let open: Vec<_> = (0..3).map(|app| rig.open(app, UDP).0).collect();
    let long = [0, 500, LONGEST];
    let mut costs = [0usize; 3];
    let bytes = [0; LONGEST];
    let mut free = vec![(0..32u8).collect::<Vec<_>>(); 3];
    let mut waits = [false; 3];
    for _ in 0..600 {
        for app in 0..3u8 {
            let n = usize::from(app);
            if let Some(told) = rig.told.remove(&app) {
                free[n].extend(told.iter().map(|(slot, ..)| *slot));
                waits[n] = false;
            }
            if !waits[n] {
                let to = (open[n], FAR, 53);
                let gives: Vec<_> = (free[n].drain(..))
                    .map(|slot| rig.puts(app, slot, to, &bytes[..long[n]]))
                    .collect();
                rig.exchange(n, 3, &gives);
                waits[n] = true;
            }
        }
        let step = rig.stack.work.step(&mut rig.memory).unwrap();
        rig.hears();
        if step == Step::Did {
            continue;
        }
        for (slot, packet) in rig.filter() {
            let port = [packet[20], packet[21]];
            let sockets = rig.stack.work.sockets();
            let (app, _) = sockets.at(u16::from_be_bytes(port)).unwrap();
            costs[app] += packet.len() - 28 + HEAD + EACH;
            rig.gives_back(slot, Went::Sent);
        }
    }
    let (least, most) = (costs.iter().min().unwrap(), costs.iter().max().unwrap());
    assert!(
        *least > 20 * SHARE && most - least <= 2 * SHARE,
        "{costs:?}"
    );
}

/// Random apps, a filter that holds what it likes, and packets from
/// everywhere, over memory that is written to meanwhile or not.
#[test]
fn whatever_they_do_each_slot_is_somebodys_once() {
    for seed in 1..=12 {
        let mut chance = Chance(seed * 77_777);
        let mut rig = Rig::new(5);
        let bad = seed % 3 == 0;
        if bad {
            rig.memory.bad = RefCell::new(Some(Chance(seed)));
        }
        let mut free: Vec<Vec<u8>> = vec![(0..32).collect(); 5];
        let mut waits = [false; 5];
        // Each with its port.
        let mut open: Vec<Vec<(u64, u16)>> = vec![vec![]; 5];
        let mut seen: Vec<Vec<u8>> = vec![];
        let (mut came, mut network) = ([0; 3], 0);
        for _ in 0..6000 {
            let app = chance.below(5) as u8;
            let n = usize::from(app);
            match chance.below(40) {
                0..=2 => {
                    let kind = 1 + chance.below(2);
                    let (answer, words) = rig.ask(n, 1, ALL, OPEN, &[EPOCH, kind, 0, 0, 0]);
                    if answer == Answer::Now(DONE, 2) {
                        open[n].push((words[0], words[1] as u16));
                    }
                }
                3 if !open[n].is_empty() => {
                    let at = chance.below(open[n].len() as u64) as usize;
                    let (number, _) = open[n].swap_remove(at);
                    let (answer, _) = rig.ask(n, 1, ALL, CLOSE, &[EPOCH, number]);
                    assert_eq!(answer, Answer::Now(DONE, 0));
                }
                4 if chance.below(40) == 0 => {
                    network ^= 1;
                    let (about, world) = lane(network);
                    // What the filter has by then it judges by the new one.
                    rig.rest(&[]);
                    rig.stack.network(&about);
                    rig.world = world;
                    rig.hears();
                    open.iter_mut().flatten().for_each(|open| open.1 = 0);
                    seen.clear();
                }
                5..=18 if !waits[n] => {
                    let many = chance.below(free[n].len() as u64 + 1) as usize;
                    let gives: Vec<_> = (free[n].drain(..many))
                        .map(|slot| {
                            if chance.below(3) == 0 || open[n].is_empty() {
                                return (slot, Give::Fill);
                            }
                            let at = chance.below(open[n].len() as u64) as usize;
                            let to = [FAR, NEAR, [1, 2, 3, 4]][chance.below(3) as usize];
                            let long = [0, 1, 77, 1472][chance.below(4) as usize];
                            let port = chance.below(3) as u16;
                            rig.puts(app, slot, (open[n][at].0, to, port), &vec![app; long])
                        })
                        .collect();
                    assert_eq!(rig.exchange(n, 3, &gives), Answer::Later(app));
                    waits[n] = true;
                }
                19..=24 if !seen.is_empty() => {
                    let at = chance.below(seen.len() as u64) as usize;
                    let packet = match chance.below(4) {
                        0 => error(&seen[at], [3, chance.below(5) as u8], [0; 4]),
                        1 => {
                            let mut bytes = back(&seen[at]);
                            let at = chance.below(bytes.len() as u64) as usize;
                            bytes[at] ^= chance.below(256) as u8;
                            bytes
                        }
                        _ => back(&seen[at]),
                    };
                    rig.comes(&packet);
                }
                25 if !rig.held.is_empty() => {
                    let (slot, _) = rig.held.swap_remove(0);
                    rig.gives_back(slot, Went::Refused(Why::NoWay));
                }
                _ => {
                    let step = rig.stack.work.step(&mut rig.memory).unwrap();
                    rig.hears();
                    if step != Step::Did {
                        for (slot, packet) in rig.filter() {
                            if chance.below(5) == 0 {
                                rig.held.push((slot, packet));
                            } else {
                                seen.push(packet);
                                rig.gives_back(slot, Went::Sent);
                            }
                        }
                    }
                }
            }
            for app in 0..5u8 {
                let n = usize::from(app);
                let Some(told) = rig.told.remove(&app) else {
                    continue;
                };
                waits[n] = false;
                for (slot, how, more) in told {
                    assert!(!free[n].contains(&slot), "{slot} twice");
                    free[n].push(slot);
                    if let (Done::Filled(_), Some((head, bytes)), false) = (how, more, bad) {
                        // Its own words back, and by its own socket.
                        came[0] += 1;
                        assert!(bytes.iter().all(|byte| *byte == app));
                        assert!(head.socket != 0);
                    } else if let Done::Refused(_) = how {
                        came[1] += 1;
                    } else if let Done::Unreachable = how {
                        came[2] += 1;
                    }
                }
            }
        }
        assert!(came[1] > 5 && came[2] > 5, "{came:?}");
        assert!(bad || came[0] > 15, "{came:?}");
        // In the end everybody has all that they didn't give to be filled.
        for (slot, _) in core::mem::take(&mut rig.held) {
            rig.gives_back(slot, Went::Sent);
        }
        for app in 0..5u8 {
            let n = usize::from(app);
            rig.rest(&[]);
            let mut all = rig.told(app);
            all.extend(rig.looks(app));
            let mut all: Vec<u8> = all.iter().map(|(slot, ..)| *slot).collect();
            all.extend(&free[n]);
            all.sort_unstable();
            let empty = rig.stack.work.empty(app);
            let twice = all.windows(2).any(|two| two[0] == two[1]);
            assert!(!twice && all.len() + empty == 32, "{all:?} {empty}");
        }
    }
}
