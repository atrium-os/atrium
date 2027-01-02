//! Apps, two stacks, the filter's own code, and somebody at the other end of
//! the cable who sends everything back.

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
    back, came_back, APP, AROUND, BEGIN, DONE, ECHOES, EXCHANGE, INTERNET, OPEN, ROOM, UDP,
};
use crate::datagrams::{Head, HEAD};
use crate::service::{Answer, Request, Stack};
use crate::tests_datagrams::back as turned;
use crate::tests_service::{badge, stack, Chance, EPOCH};
use crate::work::{Done, Place, Slots, Step, HEARS};
use columen_filter::address::Address;
use columen_filter::calls::{self as lane, About, Fact};
use columen_filter::flows::{Flows, Times, FLOWS};
use columen_filter::judge::World;
use columen_filter::rounds::{self, Lane, Step as Turn, Work};
use columen_filter::service::{self, Filter};
use columen_filter::MOST_LANES;
use columen_net::calls::{give, wakes};
use columen_net::{Back, Give};
use columen_rt::secret::Secret;
use std::boxed::Box;
use std::cell::RefCell;
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

const SLOT: usize = 2048;
const OURS: [u8; 4] = [192, 168, 7, 20];
const CARD: [u8; 6] = [2, 0, 0, 0, 0, 1];
const ROUTER: [u8; 6] = [2, 0, 0, 0, 0, 2];
const STACKS: usize = 2;
const APPS: usize = 2;
const UPLINK: usize = 2;
const ALL: u32 = APP | ECHOES | INTERNET | AROUND;

/// All memory: of the card, of each lane, and of each stack's apps.
#[derive(Clone)]
struct All(Rc<RefCell<Vec<u8>>>);

const LANES_AT: usize = 128;
const APPS_AT: usize = LANES_AT + 3 * 64;
const SLOTS: usize = APPS_AT + STACKS * APPS * 32;

impl All {
    fn read(&self, slot: usize, at: usize, into: &mut [u8]) {
        assert!(at + into.len() <= SLOT);
        let start = slot * SLOT + at;
        into.copy_from_slice(&self.0.borrow()[start..start + into.len()]);
    }

    fn write(&self, slot: usize, at: usize, bytes: &[u8]) {
        assert!(at + bytes.len() <= SLOT);
        let start = slot * SLOT + at;
        self.0.borrow_mut()[start..start + bytes.len()].copy_from_slice(bytes);
    }
}

fn of_filter(place: rounds::Place) -> usize {
    match place {
        rounds::Place::Card(slot) => slot.into(),
        rounds::Place::Lane(lane, slot) => LANES_AT + usize::from(lane) * 64 + usize::from(slot),
    }
}

impl rounds::Slots for All {
    fn read(&self, from: rounds::Place, at: usize, into: &mut [u8]) -> Option<()> {
        All::read(self, of_filter(from), at, into);
        Some(())
    }

    fn write(&mut self, to: rounds::Place, at: usize, bytes: &[u8]) -> Option<()> {
        All::write(self, of_filter(to), at, bytes);
        Some(())
    }

    fn copy(
        &mut self,
        from: rounds::Place,
        to: rounds::Place,
        start: usize,
        end: usize,
    ) -> Option<()> {
        let mut bytes = vec![0; end - start];
        All::read(self, of_filter(from), start, &mut bytes);
        All::write(self, of_filter(to), start, &bytes);
        Some(())
    }
}

/// What one stack sees of it.
struct Of(All, usize);

impl Of {
    fn slot(&self, place: Place) -> usize {
        match place {
            Place::Lane(slot) => LANES_AT + self.1 * 64 + usize::from(slot),
            Place::App(app, slot) => {
                APPS_AT + (self.1 * APPS + usize::from(app)) * 32 + usize::from(slot)
            }
        }
    }
}

impl Slots for Of {
    fn read(&self, from: Place, at: usize, into: &mut [u8]) -> Option<()> {
        self.0.read(self.slot(from), at, into);
        Some(())
    }

    fn write(&mut self, to: Place, at: usize, bytes: &[u8]) -> Option<()> {
        self.0.write(self.slot(to), at, bytes);
        Some(())
    }
}

struct Chain {
    all: All,
    filter: Filter<'static>,
    stacks: Vec<(Stack, u64)>,
    now: u64,
    /// Empty slots that the card has.
    empty: Vec<u8>,
    /// How many packets went over the cable.
    went: usize,
    /// Those that the filter did not send.
    refused: usize,
    /// A bit for each lane that was rung for since it asked last.
    rung: u32,
}

fn leak<T>(one: T) -> &'static mut T {
    Box::leak(Box::new(one))
}

impl Chain {
    fn new() -> Chain {
        let work = leak(Work::new(leak([Lane::NONE; MOST_LANES])));
        let flows =
            [(); MOST_LANES].map(|()| Flows::new(vec![None; FLOWS].leak(), Times::new(1000)));
        let lanes = (0..=UPLINK).map(|entry| (entry, 1 << 16));
        let large = (work, leak(World::NONE));
        let mut filter = Filter::new(large, lanes, flows, (Secret([8, 9]), 1000)).unwrap();
        filter.epoch = 5;
        filter.work.card_begins(CARD, (64, 32, 32), 0).unwrap();
        let apps: Vec<_> = (0..APPS).map(|app| (app, 1 << 16)).collect();
        let stacks = (0..STACKS).map(|_| (stack(&apps).unwrap(), 0));
        let mut chain = Chain {
            all: All(Rc::new(RefCell::new(vec![0; SLOTS * SLOT]))),
            filter,
            stacks: stacks.collect(),
            now: 0,
            empty: vec![],
            went: 0,
            refused: 0,
            rung: 0,
        };
        let uplink = badge(UPLINK, 1, lane::LANE | lane::UPLINK);
        chain.asks(uplink, lane::BEGIN, &[]);
        for n in 0..STACKS {
            chain.asks(Chain::stacks_badge(n), lane::BEGIN, &[]);
        }
        let ours = Address::four(OURS);
        let router = Address::four([192, 168, 7, 1]);
        let facts = [
            Fact::Address(ours, 24, None),
            Fact::Router(router),
            Fact::Neighbour(router, ROUTER),
        ];
        let words: Vec<u64> = facts.iter().flat_map(|fact| fact.words()).collect();
        chain.asks(uplink, lane::NETWORK, &words);
        for n in 0..STACKS {
            chain.stacks[n].1 = 5;
            chain.stacks[n].0.work.lane_begins(32).unwrap();
            chain.learns(n);
            for app in 0..APPS {
                let (answer, _) = chain.says(n, app, BEGIN, &[]);
                assert_eq!(answer, Answer::Bell(app, 3));
            }
        }
        chain
    }

    fn stacks_badge(n: usize) -> u64 {
        badge(n, 1, lane::LANE | lane::INTERNET | lane::AROUND)
    }

    /// Ask the filter: the words of its answer, if there is one now.
    fn asks(&mut self, badge: u64, label: u16, words: &[u64]) -> Vec<u64> {
        let mut room = [0; lane::ROOM];
        room[..words.len()].copy_from_slice(words);
        let count = words.len();
        let request = service::Request {
            badge,
            label,
            count,
        };
        match self.filter.handle(request, &mut room, self.now).answer {
            service::Answer::Now(lane::DONE, count) | service::Answer::Bell(_, count) => {
                room[..count].to_vec()
            }
            service::Answer::Later(_) => vec![],
            no @ service::Answer::Now(..) => panic!("{label}: {no:?}"),
        }
    }

    fn learns(&mut self, n: usize) {
        let words = self.asks(Chain::stacks_badge(n), lane::ABOUT, &[]);
        let about = About::of(words.as_slice().try_into().unwrap());
        self.stacks[n].0.network(&about);
    }

    /// An app says something to its stack.
    fn says(&mut self, n: usize, app: usize, label: u16, words: &[u64]) -> (Answer, Vec<u64>) {
        let mut room = [0; ROOM];
        room[..words.len()].copy_from_slice(words);
        let request = Request {
            badge: badge(app, 1, ALL),
            label,
            count: words.len(),
        };
        let second = (self.now / 1000) as u32;
        let answer = self.stacks[n].0.handle(request, &mut room, second).answer;
        (answer, room[..3].to_vec())
    }

    /// The filter works until it has nothing to do. Everything that goes out
    /// comes back from there.
    fn filters(&mut self) {
        loop {
            let step = self.filter.step(&mut self.all, self.now).unwrap();
            let mut room = [0; lane::ROOM];
            while let Some((lane, count)) = self.filter.answers(&mut room) {
                let n = usize::from(lane);
                for word in &room[2..count] {
                    let (slot, how) = lane::came_back(*word).unwrap();
                    self.refused += usize::from(matches!(how, rounds::Done::Refused(_)));
                    let memory = &mut Of(self.all.clone(), n);
                    self.stacks[n].0.work.back(slot, how, memory).unwrap();
                }
            }
            while let Some(lane) = self.filter.wakes() {
                self.rung |= 1 << lane;
            }
            let mut sent = vec![];
            while let Some((slot, give)) = self.filter.work.give() {
                match give {
                    Give::Fill => self.empty.push(slot),
                    Give::Send(length) => sent.push((slot, length)),
                }
            }
            for (slot, length) in sent {
                let mut frame = vec![0; length.into()];
                self.all.read(slot.into(), 0, &mut frame);
                self.filter.work.back(slot, Back::Sent).unwrap();
                assert_eq!(frame[..14], [&ROUTER[..], &CARD, &[8, 0]].concat());
                self.went += 1;
                let Some(empty) = self.empty.pop() else {
                    continue;
                };
                let frame = [&CARD[..], &ROUTER, &[8, 0], &turned(&frame[14..])].concat();
                self.all.write(empty.into(), 0, &frame);
                let long = frame.len() as u16;
                self.filter.work.back(empty, Back::Filled(long)).unwrap();
            }
            if step == Turn::Nothing {
                return;
            }
        }
    }

    /// Everybody works until nobody has anything to do: the slots that the
    /// apps have back.
    fn rests(&mut self) -> Vec<(usize, u8, u8, Done)> {
        let mut told = vec![];
        for _ in 0..1000 {
            let mut did = false;
            for n in 0..STACKS {
                let memory = &mut Of(self.all.clone(), n);
                let step = self.stacks[n].0.work.step(memory).unwrap();
                did |= step != Step::Nothing;
                let mut room = [0; ROOM];
                while let Some((app, count)) = self.stacks[n].0.answers(&mut room) {
                    for word in &room[2..count] {
                        let (slot, how) = came_back(*word).unwrap();
                        assert_eq!(back(slot, how), *word);
                        told.push((n, app, slot, how));
                    }
                }
                let work = &mut self.stacks[n].0.work;
                let gives: Vec<u64> = core::iter::from_fn(|| work.give())
                    .map(|(slot, what)| give(slot, what))
                    .collect();
                // As the cell does: it asks if it has something, or was rung
                // for.
                let rang = self.rung & 1 << n != 0;
                self.rung &= !(1 << n);
                if gives.is_empty() && !rang {
                    continue;
                }
                let words = [&[self.stacks[n].1, wakes(HEARS)], &gives[..]].concat();
                self.asks(Chain::stacks_badge(n), lane::EXCHANGE, &words);
                self.filters();
                did = true;
            }
            if !did {
                return told;
            }
        }
        panic!("they never rest");
    }
}

#[test]
fn each_app_has_its_own_words_back() {
    let mut chain = Chain::new();
    let mut chance = Chance(99);
    let mut open = vec![];
    for who in 0..STACKS * APPS {
        let (n, app) = (who / APPS, who % APPS);
        for kind in [UDP, 2] {
            let (answer, words) = chain.says(n, app, OPEN, &[EPOCH, kind, 0, 0, 0]);
            assert_eq!(answer, Answer::Now(DONE, 2));
            open.push((who, words[0], words[1]));
        }
    }
    // No port is two ones, of whichever stack.
    let mut ports: Vec<u64> = open.iter().map(|(_, _, port)| *port).collect();
    ports.sort_unstable();
    ports.dedup();
    assert_eq!(ports.len(), open.len());

    let epoch = EPOCH;
    let mut count = 0;
    for round in 0..40u8 {
        chain.now += 500;
        let mut asked = vec![];
        for who in 0..STACKS * APPS {
            let (n, app) = (who / APPS, who % APPS);
            let memory = Of(chain.all.clone(), n);
            let mut words = vec![epoch, 3];
            // All of a stack's together have place in its lane, or some would
            // be lost, as UDP may be.
            for slot in 0..8 {
                let mine: Vec<_> = open.iter().filter(|(whose, ..)| *whose == who).collect();
                let socket = mine[usize::from(slot) % 2].1;
                let head = Head {
                    socket,
                    other: Address::four([9, 8, 7, round]),
                    port: 1 + u16::from(slot),
                    lost: 0,
                };
                let long = chance.below(1473) as usize;
                let bytes: Vec<u8> = (0..long).map(|_| chance.below(256) as u8).collect();
                let at = memory.slot(Place::App(app as u8, slot));
                chain.all.write(at, 0, &head.bytes());
                chain.all.write(at, HEAD, &bytes);
                words.push(give(slot, Give::Send((HEAD + long) as u16)));
                words.push(give(16 + slot, Give::Fill));
                asked.push((who, head, bytes));
            }
            let (answer, _) = chain.says(n, app, EXCHANGE, &words);
            assert_eq!(answer, Answer::Later(app as u8));
        }
        let mut told = chain.rests();
        for who in 0..STACKS * APPS {
            chain.says(who / APPS, who % APPS, EXCHANGE, &[epoch, 3]);
        }
        told.extend(chain.rests());
        assert_eq!(told.len(), 16 * STACKS * APPS);
        for (n, app, slot, how) in told {
            let long = match how {
                Done::Filled(long) => usize::from(long) - HEAD,
                Done::Sent => continue,
                _ => panic!("{how:?}"),
            };
            let at = Of(chain.all.clone(), n).slot(Place::App(app, slot));
            let (mut head, mut bytes) = ([0; HEAD], vec![0; long]);
            chain.all.read(at, 0, &mut head);
            chain.all.read(at, HEAD, &mut bytes);
            let is = (n * APPS + usize::from(app), Head::of(&head).unwrap(), bytes);
            let place = asked.iter().position(|asked| *asked == is);
            asked.swap_remove(place.expect("nobody asked that"));
            count += 1;
        }
        assert!(asked.is_empty());
    }
    assert_eq!((count, chain.went), (40 * 32, 40 * 32));
    assert_eq!(chain.refused, 0);
}

/// Who waits for the slots that the filter holds goes on when they come back,
/// though nothing else happens: they are for somebody who is nowhere.
#[test]
fn what_is_held_comes_back_by_itself() {
    let mut chain = Chain::new();
    let (_, words) = chain.says(0, 0, OPEN, &[EPOCH, UDP, 0, 0, 0]);
    let head = Head {
        socket: words[0],
        other: Address::four([192, 168, 7, 99]),
        port: 7,
        lost: 0,
    };
    let memory = Of(chain.all.clone(), 0);
    let mut words = vec![EPOCH, 3];
    for slot in 0..16 {
        let at = memory.slot(Place::App(0, slot));
        chain.all.write(at, 0, &head.bytes());
        words.push(give(slot, Give::Send(HEAD as u16)));
    }
    chain.says(0, 0, EXCHANGE, &words);
    // It may have half of the lane's.
    let went = |told: Vec<(usize, u8, u8, Done)>| {
        assert!(told.iter().all(|(.., how)| *how == Done::Sent));
        told.len()
    };
    assert_eq!((went(chain.rests()), chain.refused), (8, 0));
    chain.says(0, 0, EXCHANGE, &[EPOCH, 3]);
    assert_eq!((went(chain.rests()), chain.refused), (0, 0));
    chain.now += 1100;
    chain.filter.is_late(chain.now);
    chain.filters();
    chain.rests();
    chain.says(0, 0, EXCHANGE, &[EPOCH, 3]);
    assert_eq!((went(chain.rests()), chain.refused), (8, 8));
}
