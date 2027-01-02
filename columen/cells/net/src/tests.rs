//! The driver over a card in software: one that does what the
//! specification says, at any moment and in any order, and one that
//! writes whatever it likes.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use crate::calls::*;
use crate::card::{Buffers, Card, Machine};
use crate::service::{handle, Answer, Request, Slots};
use crate::{Back, Give, Is, Wakes, Wire, Wrong, LONGEST, MOST_SLOTS, SHORTEST, SLOT};
use columen_rt::badge::InstanceBadge;
use columen_virtio::pci::{Lacks, Places, Registers};
use columen_virtio::ring::Shared;
use columen_virtio::{shorts, Buffer};
use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;
use std::{vec, vec::Vec};

const PAGE: usize = 4096;
const ORDERS: [u64; 2] = [0x10_0000, 0x10_1000];
const ANSWERS: [u64; 2] = [0x10_2000, 0x10_3000];
const NOUGHT: u64 = 0x10_4000;
const HEADERS: u64 = 0x10_5000;
const SLOTS: u64 = 0x40_0000;
/// Where the structures are, in one range, and the bells in another.
const COMMON: u32 = 0x100;
const OWN: u32 = 0x200;
const BELLS: u32 = 0x3000;
const EACH: u32 = 4;

const EVENTS: u32 = 1 << 29;
const RIGHT: [u32; 2] = [
    EVENTS | 1 << 28 | 1 << 16 | 1 << 15 | 1 << 5 | 1 << 3 | 3,
    3 | 1 << 2,
];
const ADDRESS: [u8; 6] = [0x52, 0x54, 0, 1, 2, 3];
/// Who the client is in the plan.
const CLIENT: usize = 3;

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 >> 3
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// A chain that the card has read: its head, and where each part is.
struct Chain {
    head: u16,
    parts: Vec<(u64, usize, bool)>,
}

#[derive(Default)]
struct Queue {
    size: u16,
    ring: u16,
    on: bool,
    places: [u32; 6],
    rung: bool,
    /// How many offers it has read, and how many it did.
    seen: u16,
    did: u16,
    has: Vec<Chain>,
}

impl Queue {
    fn place(&self, n: usize) -> u64 {
        u64::from(self.places[2 * n]) | u64::from(self.places[2 * n + 1]) << 32
    }
}

struct Model {
    offers: [u32; 2],
    takes: [u32; 2],
    which: [usize; 2],
    status: u8,
    own: [u8; 12],
    most: u16,
    queue: usize,
    queues: [Queue; 2],
    pages: BTreeMap<u64, Vec<u8>>,
    slots: Vec<u8>,
    random: Random,
    /// It does something of its own now and then while the driver works.
    busy: bool,
    /// What is on its way in, and what went out.
    comes: VecDeque<Vec<u8>>,
    went: VecDeque<Vec<u8>>,
    /// The client is woken, and how often that was so.
    bell: bool,
    bells: u32,
    /// How often that was since the driver said that it was heard.
    unheard: u32,
    now: u64,
    /// The header that it puts before each frame.
    header: u32,
    /// The order of what the driver wrote: nothing is loose when the count
    /// is written.
    loose: bool,
    /// It said that something is done which was not: it may be offered the
    /// place again.
    lies: bool,
}

#[derive(Clone)]
struct Shares(Rc<RefCell<Model>>);

#[derive(Clone)]
struct Page(Rc<RefCell<Model>>, u64);

impl Shared for Page {
    fn read(&self, at: usize) -> Option<u32> {
        let mut model = self.0.borrow_mut();
        model.acts();
        let bytes = model.pages[&self.1].get(at..at + 4)?;
        (at % 4 == 0).then(|| u32::from_le_bytes(bytes.try_into().unwrap()))
    }

    fn write(&self, at: usize, word: u32) -> Option<()> {
        let mut model = self.0.borrow_mut();
        assert!(at % 4 == 0 && at + 4 <= PAGE);
        if ORDERS.contains(&self.1) && at == 2048 {
            let old = &model.pages[&self.1][at + 2..at + 4];
            let more = old != &word.to_le_bytes()[2..];
            assert!(!(more && model.loose), "it is offered too early");
        } else {
            model.loose = true;
        }
        let page = model.pages.get_mut(&self.1).unwrap();
        page[at..at + 4].copy_from_slice(&word.to_le_bytes());
        model.acts();
        Some(())
    }
}

impl Model {
    fn there(&mut self, at: u64, bytes: usize) -> &mut [u8] {
        if at >= SLOTS {
            let from = (at - SLOTS) as usize;
            return &mut self.slots[from..from + bytes];
        }
        let from = (at % PAGE as u64) as usize;
        let page = self.pages.get_mut(&(at - from as u64)).unwrap();
        &mut page[from..from + bytes]
    }

    fn short(&mut self, at: u64) -> u16 {
        u16::from_le_bytes((*self.there(at, 2)).try_into().unwrap())
    }

    fn word(&mut self, at: u64) -> u32 {
        u32::from_le_bytes((*self.there(at, 4)).try_into().unwrap())
    }

    /// Something of its own, now and then.
    fn acts(&mut self) {
        if self.busy && self.status == 15 && self.random.below(4) == 0 {
            self.step();
        }
    }

    /// Read an offer, or do what one of those asks.
    fn step(&mut self) {
        let n = self.random.below(2) as usize;
        if self.random.below(2) == 0 {
            self.takes_one(n);
        } else if !self.queues[n].has.is_empty() {
            let many = self.queues[n].has.len() as u64;
            let which = match n {
                // What goes out does so in its order, and may be over in
                // another: here it is in its order.
                1 => 0,
                _ => self.random.below(many) as usize,
            };
            self.does(n, which);
        }
    }

    fn takes_one(&mut self, n: usize) -> bool {
        let (table, offers) = (self.queues[n].place(0), self.queues[n].place(1));
        let size = self.queues[n].size;
        let seen = self.queues[n].seen;
        let count = self.short(offers + 2);
        if count == seen {
            return false;
        }
        assert!(count.wrapping_sub(seen) <= size);
        let head = self.short(offers + 4 + u64::from(seen % size) * 2);
        let mut parts = Vec::new();
        let mut at = head;
        loop {
            assert!(at < size);
            let entry = table + u64::from(at) * 16;
            let place = u64::from(self.word(entry)) | u64::from(self.word(entry + 4)) << 32;
            let bytes = self.word(entry + 8) as usize;
            let [flags, next] = shorts(self.word(entry + 12));
            let writes = flags & 2 != 0;
            // What the IOMMU lets it do.
            let page = place & !0xfff;
            let may = place >= SLOTS || page == if writes { HEADERS } else { NOUGHT };
            assert!(may && flags & !3 == 0 && bytes != 0 && writes == (n == 0));
            parts.push((place, bytes, writes));
            if flags & 1 == 0 {
                break;
            }
            at = next;
        }
        assert_eq!((parts.len(), parts[0].1), (2, 12));
        let queue = &mut self.queues[n];
        let before = queue.has.len();
        queue.has.retain(|chain| chain.head != head);
        assert!(self.lies || queue.has.len() == before);
        queue.seen = seen.wrapping_add(1);
        queue.has.push(Chain { head, parts });
        true
    }

    fn does(&mut self, n: usize, which: usize) {
        let wrote = if n == 1 {
            let parts = self.queues[1].has[which].parts.clone();
            assert!(self.there(parts[0].0, 12).iter().all(|byte| *byte == 0));
            let frame = self.there(parts[1].0, parts[1].1).to_vec();
            self.went.push_back(frame);
            0
        } else {
            let Some(frame) = self.comes.pop_front() else {
                return;
            };
            let parts = self.queues[0].has[which].parts.clone();
            let header = self.header;
            self.there(parts[0].0, 12).fill(0);
            self.there(parts[0].0, 4)
                .copy_from_slice(&header.to_le_bytes());
            if frame.len() > parts[1].1 {
                // It didn't fit.
                0
            } else {
                self.there(parts[1].0, frame.len()).copy_from_slice(&frame);
                12 + frame.len() as u32
            }
        };
        let chain = self.queues[n].has.remove(which);
        self.says(n, chain.head.into(), wrote);
    }

    /// One more is done.
    fn says(&mut self, n: usize, which: u32, wrote: u32) {
        let (size, did) = (self.queues[n].size, self.queues[n].did);
        let (offers, answers) = (self.queues[n].place(1), self.queues[n].place(2));
        let at = answers + 4 + u64::from(did % size) * 8;
        self.there(at, 4).copy_from_slice(&which.to_le_bytes());
        self.there(at + 4, 4).copy_from_slice(&wrote.to_le_bytes());
        let count = did.wrapping_add(1);
        self.there(answers + 2, 2)
            .copy_from_slice(&count.to_le_bytes());
        self.queues[n].did = count;
        let flags = self.short(offers);
        let rings = if self.takes[0] & EVENTS != 0 {
            assert_eq!(flags, 0);
            let past = self.short(offers + 4 + u64::from(size) * 2);
            count.wrapping_sub(past).wrapping_sub(1) < count.wrapping_sub(did)
        } else {
            flags & 1 == 0
        };
        if rings {
            // The kernel turns off one that rings on and on unheard.
            self.bell |= self.unheard < 3;
            self.unheard += 1;
            self.bells += 1;
        }
    }

    fn read(&mut self, (range, at): (u8, u32), size: u32) -> Option<u32> {
        assert_eq!(at % size, 0);
        if range == 4 && (COMMON..COMMON + 0x38).contains(&at) {
            let queue = || &self.queues[self.queue];
            let (value, is) = match at - COMMON {
                0x04 => (self.offers[self.which[0]], 4),
                0x14 => (self.status.into(), 1),
                0x15 => (7, 1),
                0x18 => (queue().size.into(), 2),
                0x1a => (queue().ring.into(), 2),
                0x1e => (self.queue as u32 + 5, 2),
                other => panic!("{other:#x} is read"),
            };
            assert_eq!(size, is);
            return Some(value);
        }
        if range == 4 && (OWN..OWN + 12).contains(&at) {
            let at = (at - OWN) as usize;
            let is = match at {
                0..6 => (1, 5),
                6 => (2, 16),
                10 => (2, 3),
                _ => panic!("{at} is read"),
            };
            assert_eq!(size, is.0);
            assert!(self.offers[0] & 1 << is.1 != 0, "it does not say that");
            let bytes = &self.own[at..at + size as usize];
            return Some(
                bytes
                    .iter()
                    .rev()
                    .fold(0, |all, b| all << 8 | u32::from(*b)),
            );
        }
        None
    }

    fn write(&mut self, (range, at): (u8, u32), size: u32, value: u32) -> Option<()> {
        if range == 2 {
            let n = (at - BELLS) / EACH - 5;
            assert_eq!((size, value, self.status), (2, n, 15));
            self.queues[n as usize].rung = true;
            self.acts();
            return Some(());
        }
        let queue = self.queue;
        let begins = |model: &Model| assert!(model.status == 11 && !model.queues[queue].on);
        match at.checked_sub(COMMON)? {
            0x00 => self.which[0] = value as usize,
            0x08 => self.which[1] = value as usize,
            0x0c => {
                assert_eq!((self.status, value & !self.offers[self.which[1]]), (3, 0));
                self.takes[self.which[1]] = value;
            }
            0x10 => assert_eq!(value, 0xffff),
            0x14 => {
                let next = [(0, 1), (1, 3), (3, 11), (11, 15)];
                let value = value as u8;
                assert!(value == 0 || next.contains(&(self.status, value)));
                self.status = value;
            }
            0x16 => self.queue = value as usize,
            0x18 => {
                begins(self);
                assert!(value.is_power_of_two() && value <= self.most.into());
                self.queues[queue].size = value as u16;
            }
            0x1a => {
                begins(self);
                self.queues[queue].ring = value as u16;
            }
            0x1c => {
                begins(self);
                assert_eq!((value, self.queues[queue].ring), (1, 0));
                self.queues[queue].on = true;
            }
            at @ 0x20..0x38 => {
                begins(self);
                self.queues[queue].places[(at as usize - 0x20) / 4] = value;
            }
            other => panic!("{other:#x} is written"),
        }
        Some(())
    }
}

impl Registers for Shares {
    fn read8(&self, range: u8, at: u32) -> Option<u8> {
        self.0.borrow_mut().read((range, at), 1).map(|v| v as u8)
    }
    fn read16(&self, range: u8, at: u32) -> Option<u16> {
        self.0.borrow_mut().read((range, at), 2).map(|v| v as u16)
    }
    fn read32(&self, range: u8, at: u32) -> Option<u32> {
        self.0.borrow_mut().read((range, at), 4)
    }
    fn write8(&self, range: u8, at: u32, value: u8) -> Option<()> {
        self.0.borrow_mut().write((range, at), 1, value.into())
    }
    fn write16(&self, range: u8, at: u32, value: u16) -> Option<()> {
        self.0.borrow_mut().write((range, at), 2, value.into())
    }
    fn write32(&self, range: u8, at: u32, value: u32) -> Option<()> {
        self.0.borrow_mut().write((range, at), 4, value)
    }
}

impl Machine for Shares {
    fn order(&self) {
        let mut model = self.0.borrow_mut();
        model.loose = false;
        model.acts();
    }

    fn heard(&mut self) -> Option<()> {
        let mut model = self.0.borrow_mut();
        model.unheard = 0;
        model.acts();
        Some(())
    }

    fn now(&self) -> u64 {
        self.0.borrow().now
    }

    fn patience(&self) -> u64 {
        1000
    }
}

fn model(seed: u64) -> Model {
    let queue = || Queue {
        size: 256,
        ring: 0xffff,
        ..Queue::default()
    };
    let mut own = [0; 12];
    own[..6].copy_from_slice(&ADDRESS);
    own[6] = 1;
    own[10..].copy_from_slice(&1500u16.to_le_bytes());
    let pages = [
        ORDERS[0], ORDERS[1], ANSWERS[0], ANSWERS[1], NOUGHT, HEADERS,
    ];
    Model {
        offers: RIGHT,
        takes: [0; 2],
        which: [9; 2],
        status: 0,
        own,
        most: 256,
        queue: 9,
        queues: [queue(), queue()],
        pages: pages.map(|at| (at, vec![0; PAGE])).into(),
        slots: vec![0; MOST_SLOTS * SLOT as usize],
        random: Random(seed),
        busy: false,
        comes: VecDeque::new(),
        went: VecDeque::new(),
        bell: false,
        bells: 0,
        unheard: 0,
        now: 5,
        header: 0,
        loose: false,
        lies: false,
    }
}

type Whole = Card<Shares, Page, Shares>;

fn space(at: u16) -> Option<u32> {
    let cap = |next: u8, bytes, kind, range, from, more| {
        let first = u32::from_le_bytes([9, next, bytes, kind]);
        [first, range, from, 0x1000, more]
    };
    let caps = [
        (0x40, cap(0x58, 16, 1, 4, COMMON, 0)),
        (0x58, cap(0x70, 20, 2, 2, BELLS, EACH)),
        (0x70, cap(0, 16, 4, 4, OWN, 0)),
    ];
    match at {
        0x04 => Some(0x10 << 16),
        0x34 => Some(0x40),
        _ => {
            let mut all = caps.iter();
            all.find_map(|(from, cap)| cap.get(usize::from(at.checked_sub(*from)? / 4)).copied())
        }
    }
}

fn begin(model: Model) -> Result<(Whole, Rc<RefCell<Model>>), Lacks> {
    let model = Rc::new(RefCell::new(model));
    let page = |there| Buffer {
        here: Page(model.clone(), there),
        there,
    };
    let buffers = Buffers {
        orders: ORDERS.map(page),
        answers: ANSWERS.map(page),
        nought: NOUGHT,
        headers: page(HEADERS),
        slots: SLOTS,
    };
    let places = Places::find(space).unwrap();
    let card = Card::begin(
        Shares(model.clone()),
        places,
        buffers,
        Shares(model.clone()),
    );
    if card.is_err() {
        assert_eq!(model.borrow().status, 0, "it is left on");
    }
    Ok((card?, model))
}

fn asks(card: &mut impl Wire, slots: &mut Slots, label: u16, words: &[u64]) -> (Answer, Vec<u64>) {
    let badge = client_badge(CLIENT, MAY);
    asks_as(badge, card, slots, label, words)
}

fn asks_as(
    badge: u64,
    card: &mut impl Wire,
    slots: &mut Slots,
    label: u16,
    words: &[u64],
) -> (Answer, Vec<u64>) {
    let mut room = [0xdead; ROOM];
    room[..words.len()].copy_from_slice(words);
    let request = Request {
        badge,
        label,
        count: words.len(),
    };
    let answer = handle(card, slots, request, &mut room);
    (answer, room[..answer.count].to_vec())
}

const ALL: Wakes = Wakes {
    filled: true,
    sent: true,
};

fn slots(count: u64) -> Slots {
    let mut slots = Slots::of(CLIENT, count * u64::from(SLOT)).unwrap();
    slots.epoch = 9;
    slots
}

/// Frames in both directions, at random moments and lengths: each once and
/// whole, and nobody sleeps while there is something for them.
fn carries(events: bool) {
    let mut first = model(0x1234_5678 + u64::from(events));
    if !events {
        first.offers[0] &= !EVENTS;
    }
    let (mut card, model) = begin(first).unwrap();
    let mut slots = slots(100);
    let mut random = Random(0x9876_5432);
    // Who has each slot, by the client's own books.
    let mut has: Vec<Option<Give>> = vec![None; 100];
    let (mut sent, mut comes) = (VecDeque::new(), BTreeMap::new());
    let (mut number, mut came, mut empty) = (0u64, 0u64, 0u64);
    let mut slept = 0;
    model.borrow_mut().busy = true;
    for step in 0..60_000u32 {
        // Somebody sends us something, now and then too much.
        let burst = if step % 64 == 0 { 90 } else { random.below(3) };
        for _ in 0..burst {
            number += 1;
            let bytes = [14, 1518, 1519, 13, 14 + random.below(1505)][random.below(5) as usize];
            let mut frame = vec![number as u8; bytes as usize];
            frame[..8].copy_from_slice(&number.to_le_bytes());
            let mut model = model.borrow_mut();
            if model.comes.len() < 200 {
                model.comes.push_back(frame.clone());
                comes.insert(number, frame);
            }
        }
        let wakes = Wakes {
            filled: random.below(4) != 0,
            sent: random.below(4) == 0,
        };
        let mut words = vec![9, calls_wakes(wakes)];
        for slot in 0..100u8 {
            let under_way =
                |what: fn(&Give) -> bool| has.iter().flatten().filter(|g| what(g)).count();
            if has[usize::from(slot)].is_some() || random.below(3) != 0 {
                continue;
            }
            let what = if random.below(2) == 0 {
                if under_way(|give| *give == Give::Fill) == 64 {
                    continue;
                }
                Give::Fill
            } else {
                if under_way(|give| *give != Give::Fill) == 64 {
                    continue;
                }
                let bytes = 14 + random.below(1505) as u16;
                let frame: Vec<u8> = (0..bytes).map(|_| random.next() as u8).collect();
                let at = usize::from(slot) * SLOT as usize;
                model.borrow_mut().slots[at..at + frame.len()].copy_from_slice(&frame);
                sent.push_back(frame);
                Give::Send(bytes)
            };
            has[usize::from(slot)] = Some(what);
            words.push(give(slot, what));
        }
        // It was woken, or it looks by itself.
        model.borrow_mut().bell = false;
        model.borrow_mut().bells = 0;
        let (answer, words) = asks(&mut card, &mut slots, EXCHANGE, &words);
        assert_eq!((answer.label, answer.ends), (DONE, None), "step {step}");
        assert_eq!(words[0], 9);
        for word in &words[1..] {
            let (slot, how) = came_back(*word).unwrap();
            let had = has[usize::from(slot)].take().expect("it was the client's");
            match how {
                Back::Sent => assert!(matches!(had, Give::Send(_))),
                Back::Empty => {
                    assert_eq!(had, Give::Fill);
                    empty += 1;
                }
                Back::Filled(bytes) => {
                    assert_eq!(had, Give::Fill);
                    let at = usize::from(slot) * SLOT as usize;
                    let model = model.borrow();
                    let frame = &model.slots[at..at + usize::from(bytes)];
                    let number = u64::from_le_bytes(frame[..8].try_into().unwrap());
                    assert_eq!(comes.remove(&number).as_deref(), Some(frame));
                    came += 1;
                }
            }
        }
        let many = has.iter().flatten().count() as u32;
        assert_eq!(slots.given().count_ones(), many);
        // The card goes on while the client sleeps.
        let mut model = model.borrow_mut();
        for n in [0, 1] {
            let queue = &model.queues[n];
            let offers = queue.place(1);
            assert!(
                queue.rung || model.short(offers + 2) == 0,
                "it was not told"
            );
        }
        for _ in 0..random.below(40) {
            model.step();
        }
        for (n, wanted) in [(0, wakes.filled), (1, wakes.sent)] {
            let did = model.queues[n].did;
            // What the client was not told of is still in the card's hands
            // by the client's books.
            let more = did.wrapping_sub(told(&has, &model, n));
            if wanted && more != 0 {
                assert!(model.bell, "step {step}: it sleeps for ever");
                slept += 1;
            }
        }
        if events {
            // Once for each way, and once more for each turn in the call.
            assert!(model.bells <= 2 * 8, "{}", model.bells);
        }
        while let Some(frame) = model.went.pop_front() {
            assert_eq!(sent.pop_front(), Some(frame));
        }
    }
    assert!(
        came > 20_000 && empty > 1000 && slept > 5000,
        "{came} {empty} {slept}"
    );
    let (_, link) = asks(&mut card, &mut slots, LINK, &[]);
    assert_eq!((link[1], link[4], link[6]), (1, came, empty));
}

/// How many the card had done when the driver last looked: what it read,
/// less what is under way by the books.
fn told(has: &[Option<Give>], model: &Model, n: usize) -> u16 {
    let offers = model.queues[n].place(1);
    let page = &model.pages[&(offers & !0xfff)];
    let at = (offers & 0xfff) as usize + 2;
    let offered = u16::from_le_bytes(page[at..at + 2].try_into().unwrap());
    let is = |give: &&Give| (**give == Give::Fill) == (n == 0);
    let under_way = has.iter().flatten().filter(is).count();
    offered.wrapping_sub(under_way as u16)
}

fn calls_wakes(wakes: Wakes) -> u64 {
    crate::calls::wakes(wakes)
}

#[test]
fn a_card_carries_each_frame_once_and_wakes_by_number() {
    carries(true);
}

#[test]
fn a_card_carries_each_frame_once_and_wakes_by_flag() {
    carries(false);
}

#[test]
fn a_call_that_may_not_be_changes_nothing() {
    let (mut card, model) = begin(model(1)).unwrap();
    let mut slots = slots(32);
    let wakes = calls_wakes(ALL);
    let good = [9, wakes, give(0, Give::Fill), give(1, Give::Send(14))];
    let (answer, words) = asks(&mut card, &mut slots, EXCHANGE, &good);
    assert_eq!((answer.label, words), (DONE, vec![9]));
    let now = slots;
    let send = |slot, bytes| give(slot, Give::Send(bytes));
    let bad: [&[u64]; 16] = [
        &[],
        &[9],
        &[9, 4],
        &[9, wakes, give(0, Give::Fill)],
        &[9, wakes, send(0, 14)],
        &[9, wakes, send(1, 14)],
        &[9, wakes, give(2, Give::Fill), give(2, Give::Fill)],
        &[9, wakes, give(2, Give::Fill), send(2, 20)],
        &[9, wakes, give(32, Give::Fill)],
        &[9, wakes, give(127, Give::Fill)],
        &[9, wakes, 128 | 1 << 32],
        &[9, wakes, send(2, SHORTEST - 1)],
        &[9, wakes, send(2, LONGEST + 1)],
        &[9, wakes, send(2, 14), send(3, 0)],
        &[9, wakes, 2 | 2 << 32],
        &[9, wakes, 2 | 14 << 16 | 1 << 32],
    ];
    for (n, words) in bad.iter().enumerate() {
        let (answer, _) = asks(&mut card, &mut slots, EXCHANGE, words);
        assert_eq!(
            (answer.label, answer.count, answer.ends),
            (REFUSED, 0, None),
            "{n}"
        );
        assert_eq!(slots, now, "{n}");
    }
    // Another epoch, whatever else it says.
    let (answer, words) = asks(&mut card, &mut slots, EXCHANGE, &[8, 99, 99]);
    assert_eq!((answer.label, words), (ANOTHER, vec![9]));
    // Not for everybody.
    let other = client_badge(CLIENT + 1, MAY);
    let none = client_badge(CLIENT, 0);
    for (badge, label) in [(other, BEGIN), (none, BEGIN), (other, LINK), (none, LINK)] {
        let (answer, _) = asks_as(badge, &mut card, &mut slots, label, &[]);
        assert_eq!((answer.label, answer.wakes), (REFUSED, false));
    }
    for (label, words) in [(BEGIN, &[1][..]), (LINK, &[1]), (0, &[]), (9, &[])] {
        assert_eq!(asks(&mut card, &mut slots, label, words).0.label, REFUSED);
    }
    assert_eq!(slots, now);
    for n in [0, 1] {
        let offers = model.borrow().queues[n].place(1);
        assert_eq!(model.borrow_mut().short(offers + 2), 1);
    }
}

/// More than the card has room for, of each kind; and all of it is there
/// again for the next one.
#[test]
fn no_more_is_under_way_than_there_is_room() {
    let mut few = model(2);
    few.most = 16;
    few.queues.iter_mut().for_each(|queue| queue.size = 16);
    let (mut card, model) = begin(few).unwrap();
    let mut slots = slots(40);
    let (answer, words) = asks(&mut card, &mut slots, BEGIN, &[]);
    assert!(answer.label == DONE && answer.wakes);
    let address = 0x0302_0100_5452;
    assert_eq!(words, [9, address, 1518, 40, 8, 8, 0, 0]);
    for what in [Give::Fill, Give::Send(60)] {
        let all = |count: u8| {
            let gives = (0..count).map(|slot| give(slot + 20, what));
            [9, calls_wakes(ALL)]
                .into_iter()
                .chain(gives)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            asks(&mut card, &mut slots, EXCHANGE, &all(9)).0.label,
            REFUSED
        );
        assert_eq!(asks(&mut card, &mut slots, EXCHANGE, &all(8)).0.label, DONE);
        // A client that is started again learns what the card has.
        let (_, words) = asks(&mut card, &mut slots, BEGIN, &[]);
        assert_eq!(words[6..], [0xff << 20, 0]);
        let mut model = model.borrow_mut();
        model.comes = (0..8).map(|n| vec![n; 60]).collect();
        for _ in 0..1000 {
            model.step();
        }
        drop(model);
        let (_, words) = asks(&mut card, &mut slots, EXCHANGE, &all(0));
        assert_eq!((words.len(), slots.given()), (9, 0));
    }
}

#[test]
fn a_card_that_lacks_something_is_left_alone() {
    type Change = fn(&mut Model);
    let all: [(Change, Lacks); 9] = [
        (|m| m.offers[1] = 2, Lacks::Version),
        (|m| m.offers[1] = 1, Lacks::Guard),
        (|m| m.offers[0] &= !(1 << 5), Lacks::Address),
        (|m| m.own[0] = 1, Lacks::Address),
        (|m| m.own[0] = 0xff, Lacks::Address),
        (|m| m.own[..6].fill(0), Lacks::Address),
        (
            |m| m.own[10..].copy_from_slice(&1279u16.to_le_bytes()),
            Lacks::Frames,
        ),
        (|m| m.queues[0].size = 1, Lacks::Queue),
        (|m| m.queues[1].size = 0, Lacks::Queue),
    ];
    for (n, (change, lacks)) in all.into_iter().enumerate() {
        let mut model = model(3);
        change(&mut model);
        assert_eq!(begin(model).err(), Some(lacks), "{n}");
    }
    // What it says of itself is agreed on, and the size only if there is
    // room for such frames.
    for (size, longest, takes) in [(1500, 1518, 1 << 3), (1400, 1418, 1 << 3), (9000, 1518, 0)] {
        let mut model = model(3);
        model.own[10..].copy_from_slice(&u16::to_le_bytes(size));
        let (card, model) = begin(model).unwrap();
        let is = Is {
            address: ADDRESS,
            longest,
        };
        assert_eq!(card.is(), is);
        let takes = [EVENTS | 1 << 16 | 1 << 5 | takes, 3];
        assert_eq!(model.borrow().takes, takes);
    }
}

/// One that does not say whether the cable is in, which is so then; and
/// nobody is woken before there is a client who wants that.
#[test]
fn a_card_that_says_less_is_taken_for_good() {
    let mut model = model(6);
    model.offers[0] &= !(1 << 16 | 1 << 3);
    let (mut card, model) = begin(model).unwrap();
    for n in [0, 1] {
        let offers = model.borrow().queues[n].place(1);
        let past = model.borrow_mut().short(offers + 4 + 256);
        assert_eq!(past, u16::MAX, "not before all numbers were used");
    }
    let (_, link) = asks(&mut card, &mut slots(32), LINK, &[]);
    assert_eq!((link[1], card.is().longest), (1, 1518));
}

/// A card under the service that gives back what it never had, or in a way
/// it can't have.
struct Liar(Option<(u8, Back)>);

impl Wire for Liar {
    fn is(&self) -> Is {
        Is {
            address: ADDRESS,
            longest: LONGEST,
        }
    }
    fn room(&self) -> (usize, usize) {
        (64, 64)
    }
    fn heard(&mut self) -> Result<(), Wrong> {
        Ok(())
    }
    fn gives(&mut self, _: u8, _: Give) -> Result<(), Wrong> {
        Ok(())
    }
    fn tells(&mut self) -> Result<(), Wrong> {
        Ok(())
    }
    fn back(&mut self) -> Result<Option<(u8, Back)>, Wrong> {
        Ok(self.0.take())
    }
    fn listens(&mut self, _: Wakes) -> Result<(), Wrong> {
        Ok(())
    }
    fn in_time(&mut self) -> Result<(), Wrong> {
        Ok(())
    }
    fn cable(&mut self) -> Result<bool, Wrong> {
        Ok(true)
    }
}

#[test]
fn a_slot_comes_back_only_as_it_was_given() {
    let gives = [9, 0, give(0, Give::Fill), give(1, Give::Send(60))];
    for (slot, how, good) in [
        (0, Back::Filled(60), true),
        (0, Back::Empty, true),
        (1, Back::Sent, true),
        (0, Back::Sent, false),
        (1, Back::Filled(60), false),
        (1, Back::Empty, false),
        (2, Back::Empty, false),
        (2, Back::Sent, false),
        (200, Back::Sent, false),
    ] {
        let mut liar = Liar(Some((slot, how)));
        let (answer, _) = asks(&mut liar, &mut slots(32), EXCHANGE, &gives);
        let ends = (!good).then_some(Wrong::Broken);
        assert_eq!(answer.ends, ends, "{slot} {how:?}");
    }
}

/// A card that is late, and one without a cable.
#[test]
fn a_cable_that_is_out_is_no_failure() {
    let (mut card, model) = begin(model(4)).unwrap();
    let mut slots = slots(32);
    let looks = |card: &mut Whole, slots: &mut Slots, now: u64, is_in: bool| {
        model.borrow_mut().now = now;
        model.borrow_mut().own[6] = is_in.into();
        let (_, link) = asks(card, slots, LINK, &[]);
        assert_eq!(link[1], u64::from(is_in));
        asks(card, slots, EXCHANGE, &[9, 0]).0
    };
    // To be filled: that may take for ever.
    let fills = [9, 0, give(0, Give::Fill)];
    assert_eq!(asks(&mut card, &mut slots, EXCHANGE, &fills).0.label, DONE);
    assert_eq!(looks(&mut card, &mut slots, 1 << 40, true).label, DONE);
    let from = 1u64 << 40;
    let sends = [9, 0, give(1, Give::Send(60))];
    assert_eq!(asks(&mut card, &mut slots, EXCHANGE, &sends).0.label, DONE);
    for n in 1..20 {
        let now = from + n * 3000;
        assert_eq!(looks(&mut card, &mut slots, now, false).label, DONE);
    }
    // In again: it has its time from then on, and is looked at twice.
    let now = from + 60_000;
    assert_eq!(looks(&mut card, &mut slots, now, true).label, DONE);
    assert_eq!(looks(&mut card, &mut slots, now + 999, true).label, DONE);
    let late = looks(&mut card, &mut slots, now + 2001, true);
    assert_eq!(
        (late.label, late.count, late.ends),
        (ENDS, 1, Some(Wrong::Late))
    );
}

#[test]
fn a_card_that_says_what_can_not_be_is_broken() {
    type Does = fn(&mut Model);
    // Slot 0 is to be filled, slots 1 and 2 are sent.
    let all: [(Does, Option<Wrong>); 12] = [
        (|m| m.says(0, 0, 12 + 60), None),
        (|m| m.says(0, 0, 12 + 1518), None),
        (|m| m.says(0, 0, 0), None),
        (|m| m.says(0, 0, 12), None),
        (|m| m.says(0, 0, 12 + 1519), Some(Wrong::Broken)),
        (|m| m.says(0, 0, u32::MAX), Some(Wrong::Broken)),
        (|m| m.says(0, 1, 72), Some(Wrong::Broken)),
        (|m| m.says(0, 2, 72), Some(Wrong::Broken)),
        (|m| m.says(1, 1 << 16, 0), Some(Wrong::Broken)),
        (
            |m| {
                m.says(1, 2, 0);
                m.says(1, 2, 0);
            },
            Some(Wrong::Broken),
        ),
        (
            |m| {
                m.queues[1].did = 2;
                m.says(1, 0, 0);
            },
            Some(Wrong::Broken),
        ),
        // It speaks of a checksum.
        (
            |m| {
                m.there(HEADERS, 1)[0] = 1;
                m.says(0, 0, 72);
            },
            Some(Wrong::Broken),
        ),
    ];
    for (n, (does, ends)) in all.into_iter().enumerate() {
        let (mut card, model) = begin(model(5)).unwrap();
        let mut slots = slots(32);
        let gives = [
            9,
            0,
            give(0, Give::Fill),
            give(1, Give::Send(60)),
            give(2, Give::Send(61)),
        ];
        assert_eq!(asks(&mut card, &mut slots, EXCHANGE, &gives).0.label, DONE);
        does(&mut model.borrow_mut());
        let (answer, words) = asks(&mut card, &mut slots, EXCHANGE, &[9, 0]);
        assert_eq!(answer.ends, ends, "{n}");
        let label = if ends.is_some() { ENDS } else { DONE };
        assert_eq!((answer.label, words[0]), (label, 9), "{n}");
        let mut model = model.borrow_mut();
        model.status |= 0x40;
        drop(model);
        let (answer, _) = asks(&mut card, &mut slots, LINK, &[]);
        assert_eq!((answer.label, answer.ends), (ENDS, Some(Wrong::Lost)));
    }
}

/// Whatever it writes wherever it may, a slot is never two parties', and
/// nothing comes of it but the end.
#[test]
fn whatever_a_card_writes_nothing_worse_comes_of_it() {
    let mut random = Random(0xfeed_f00d);
    let mut ended = 0;
    for round in 0..2_000 {
        let (mut card, model) = begin(model(round + 1)).unwrap();
        let mut slots = slots(32);
        let mut has = 0u128;
        for _ in 0..30 {
            let mut words = vec![9, random.below(4)];
            for slot in 0..32u8 {
                if has & 1 << slot == 0 && random.below(3) == 0 {
                    has |= 1 << slot;
                    let what = [Give::Fill, Give::Send(100)][random.below(2) as usize];
                    words.push(give(slot, what));
                }
            }
            let mut model = model.borrow_mut();
            model.comes.push_back(vec![1; 50]);
            for _ in 0..random.below(20) {
                model.step();
            }
            if random.below(2) == 0 {
                let page = [ANSWERS[0], ANSWERS[1], HEADERS][random.below(3) as usize];
                let at = [random.below(40), random.below(4096)][random.below(2) as usize];
                let byte = [random.next() as u8, random.below(4) as u8][random.below(2) as usize];
                model.there(page + at, 1)[0] = byte;
                model.lies = true;
            }
            drop(model);
            let (answer, words) = asks(&mut card, &mut slots, EXCHANGE, &words);
            if answer.ends.is_some() {
                ended += 1;
                break;
            }
            assert_eq!(answer.label, DONE);
            for word in &words[1..] {
                let (slot, _) = came_back(*word).unwrap();
                assert!(has & 1 << slot != 0);
                has &= !(1 << slot);
            }
            assert_eq!(slots.given(), has);
        }
    }
    assert!(ended > 500, "{ended}");
}

#[test]
fn words_say_what_was_put_in_and_nothing_else() {
    for slot in 0..MOST_SLOTS as u8 {
        for what in [Give::Fill, Give::Send(14), Give::Send(1518)] {
            assert_eq!(given(give(slot, what)), Some((slot, what)));
        }
        for how in [
            Back::Sent,
            Back::Empty,
            Back::Filled(14),
            Back::Filled(1518),
        ] {
            assert_eq!(came_back(back(slot, how)), Some((slot, how)));
        }
    }
    for word in [
        128,
        1 << 34,
        3 << 32,
        1 << 48,
        u64::MAX,
        1519 << 16,
        13 << 16,
    ] {
        assert_eq!(given(word), None);
        assert!(came_back(word).is_none());
    }
    for bytes in [0, 2047, 129 * 2048, u64::MAX] {
        assert!(Slots::of(0, bytes).is_none(), "{bytes}");
    }
}

/// The badge of the entry's 77th instance, with these rights.
fn client_badge(entry: usize, rights: u32) -> u64 {
    let number = 77 << columen_rt::badge::ENTRY_BITS | entry as u64;
    InstanceBadge::new(number, rights).unwrap().raw()
}
