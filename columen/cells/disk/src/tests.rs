//! The driver over a device in software: one that does what the
//! specification says and holds the driver to it, and one that says
//! whatever it likes.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
extern crate std;

use super::*;
use crate::areas::Areas;
use crate::block::{Buffer, Buffers, Requests};
use crate::calls::*;
use crate::driver::{Disk, Machine};
use crate::pci::{Device, Is, Lacks, Places, Registers};
use crate::queue::{Queue, Shared};
use crate::service::{handle, Clients, Request, With, MOST_SHARED, ROOM};
use columen_rt::badge::InstanceBadge;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::vec;
use std::vec::Vec;

const PAGE: usize = 4096;
/// The places of the four buffers, for the device.
const ORDERS: u64 = 0x10_0000;
const OUT: u64 = 0x10_1000;
const ANSWERS: u64 = 0x10_2000;
const INTO: u64 = 0x1_2345_6000;
/// What is shared with the client.
const REGION: std::ops::Range<u64> = 0x40_0000..0x41_0000;
/// Where the structures are: the range and the place in it.
const COMMON: (u8, u32) = (4, 0x100);
const OWN: (u8, u32) = (4, 0x200);
const BELLS: (u8, u32) = (2, 0x3000);
const EACH: u32 = 4;
const BELL: u32 = 3;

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

/// How the device goes wrong.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Way {
    /// It does as it should.
    Right,
    /// It never answers.
    Silent,
    /// It says that it failed, by this number.
    Says(u8),
    /// It says that it did one more, or that it did another.
    Count(u16),
    Which(u32),
    /// It says that it wrote so many bytes, and that all is well.
    Wrote(u32),
    /// It says that it is done, and not how it went.
    Mute,
    /// It says that it failed, and that it wrote much.
    Much,
    /// It asks for a reset.
    Lost,
    /// It answers this many hints later.
    Late(u32),
}

struct Model {
    // What it is.
    offers: [u32; 2],
    sectors: u64,
    block: u32,
    entries: u16,
    /// It takes no interrupt, no features, or has another size each time.
    deaf: bool,
    stubborn: bool,
    changes: bool,
    way: Way,
    // What it was told.
    status: u8,
    offers_which: u32,
    takes_which: u32,
    takes: [u32; 2],
    generation: u8,
    ring: u16,
    size: u16,
    on: bool,
    places: [u32; 6],
    // What it has.
    pages: BTreeMap<u64, Vec<u8>>,
    region: Vec<u8>,
    disk: BTreeMap<u64, [u8; SECTOR]>,
    kept: BTreeMap<u64, [u8; SECTOR]>,
    did: u16,
    rung: u32,
    /// What was written to the orders since the last barrier.
    loose: Vec<usize>,
    /// The last thing it did, for the tests.
    log: Vec<(u32, u64, usize)>,
    hints: u32,
    begun: u32,
    /// What it writes besides, once it has done its work.
    besides: Option<(u64, u8)>,
}

#[derive(Clone)]
struct Shares(Rc<RefCell<Model>>);

/// A page, for the driver.
#[derive(Clone)]
struct Page(Rc<RefCell<Model>>, u64);

impl Shared for Page {
    fn read(&self, at: usize) -> Option<u32> {
        if at % 4 != 0 || at + 4 > PAGE {
            return None;
        }
        let model = self.0.borrow();
        let bytes = &model.pages[&self.1][at..at + 4];
        Some(u32::from_ne_bytes(bytes.try_into().unwrap()))
    }

    fn write(&self, at: usize, word: u32) -> Option<()> {
        if at % 4 != 0 || at + 4 > PAGE {
            return None;
        }
        let mut model = self.0.borrow_mut();
        if (self.1, at) == (ORDERS, 128) {
            // The ring's count comes after all that it speaks of.
            assert_eq!(model.loose, [], "it is offered too early");
        } else if self.1 != ANSWERS || at >= 0x800 {
            model.loose.push(at);
        }
        let page = model.pages.get_mut(&self.1).unwrap();
        page[at..at + 4].copy_from_slice(&word.to_ne_bytes());
        Some(())
    }
}

impl Model {
    fn sector(&self, n: u64) -> [u8; SECTOR] {
        let kept = self.kept.get(&n).or_else(|| self.disk.get(&n));
        kept.copied().unwrap_or_else(|| pattern(n))
    }

    /// What the device has at that place, which must be in one buffer.
    fn there(&mut self, at: u64, bytes: usize) -> &mut [u8] {
        if REGION.contains(&at) {
            let from = (at - REGION.start) as usize;
            return &mut self.region[from..from + bytes];
        }
        let from = (at % PAGE as u64) as usize;
        let page = self.pages.get_mut(&(at - from as u64)).unwrap();
        &mut page[from..from + bytes]
    }

    fn long(&mut self, at: u64) -> u64 {
        u64::from_le_bytes((*self.there(at, 8)).try_into().unwrap())
    }

    fn word(&mut self, at: u64) -> u32 {
        u32::from_le_bytes((*self.there(at, 4)).try_into().unwrap())
    }

    /// Do what is in the queue.
    fn works(&mut self) {
        let place = |n: usize| u64::from(self.places[n]) | u64::from(self.places[n + 1]) << 32;
        let [table, offers, answers] = [place(0), place(2), place(4)];
        assert_eq!((table % 16, offers % 2, answers % 4), (0, 0, 0));
        let [flags, count] = shorts(self.word(offers));
        assert_eq!(flags, 0);
        if count == self.did {
            return;
        }
        assert_eq!(count, self.did.wrapping_add(1), "one at a time");
        let entry = u64::from(self.did % self.size);
        let head = shorts(self.word((offers + 4 + entry * 2) & !3))[(entry % 2) as usize];
        let mut parts = Vec::new();
        let mut n = u64::from(head);
        loop {
            assert!(n < u64::from(self.size));
            let at = self.long(table + n * 16);
            let bytes = self.word(table + n * 16 + 8) as usize;
            let [flags, next] = shorts(self.word(table + n * 16 + 12));
            assert!(flags & !3 == 0 && bytes != 0);
            let writes = flags & 2 != 0;
            // What the IOMMU lets it do.
            let page = at & !0xfff;
            let may = [ANSWERS, INTO].contains(&page) || writes && REGION.contains(&at);
            assert!(writes == may, "{at:#x}");
            assert!(parts
                .last()
                .is_none_or(|p: &(u64, usize, bool)| !p.2 || writes));
            parts.push((at, bytes, writes));
            if flags & 1 == 0 {
                break;
            }
            n = next.into();
        }
        let (header, how) = (parts[0], *parts.last().unwrap());
        assert_eq!((header.1, header.2, how.1, how.2), (16, false, 1, true));
        let data = &parts[1..parts.len() - 1];
        let kind = self.word(header.0);
        assert!(data.iter().all(|d| d.2 == (kind == 0)), "the other way");
        assert_eq!(self.word(header.0 + 4), 0);
        let first = self.long(header.0 + 8);
        let bytes: usize = data.iter().map(|d| d.1).sum();
        self.log.push((kind, first, bytes));
        assert_eq!(bytes % SECTOR, 0);
        let sectors = first..first + (bytes / SECTOR) as u64;
        assert!(sectors.end <= self.sectors, "beyond the end");
        let mut wrote = 1;
        let fails = matches!(self.way, Way::Says(_) | Way::Much);
        match kind {
            _ if fails => {}
            0 => {
                let all: Vec<u8> = sectors.flat_map(|n| self.sector(n)).collect();
                self.there(data[0].0, bytes).copy_from_slice(&all);
                wrote += bytes as u32;
            }
            1 => {
                assert_eq!(self.takes[0] & 1 << 5, 0, "it can't be written");
                let all = self.there(data[0].0, bytes).to_vec();
                for (n, sector) in sectors.zip(all.chunks(SECTOR)) {
                    self.kept.insert(n, sector.try_into().unwrap());
                }
            }
            4 => {
                assert!(data.is_empty() && self.takes[0] & 1 << 9 != 0);
                let kept = std::mem::take(&mut self.kept);
                self.disk.extend(kept);
            }
            other => panic!("{other}"),
        }
        let mut says = 0;
        let (mut count, mut which) = (self.did.wrapping_add(1), u32::from(head));
        match self.way {
            Way::Says(how) => says = how,
            Way::Count(n) => count = n,
            Way::Which(n) => which = n,
            Way::Wrote(n) => wrote = n,
            _ => {}
        }
        if self.way == Way::Much {
            (says, wrote) = (1, 1 << 20);
        }
        if self.way != Way::Mute {
            self.there(how.0, 1)[0] = says;
        }
        let at = answers + 4 + entry * 8;
        self.there(at, 4).copy_from_slice(&which.to_le_bytes());
        self.there(at + 4, 4).copy_from_slice(&wrote.to_le_bytes());
        self.there(answers + 2, 2)
            .copy_from_slice(&count.to_le_bytes());
        self.did = self.did.wrapping_add(1);
    }

    fn read(&mut self, (range, at): (u8, u32), size: u32) -> Option<u32> {
        assert_eq!(at % size, 0);
        let inside = |s: (u8, u32), long| s.0 == range && (s.1..s.1 + long).contains(&at);
        if inside(COMMON, 0x38) {
            let (value, is) = match at - COMMON.1 {
                0x04 => (self.offers[self.offers_which as usize], 4),
                0x10 => (0xffff, 2),
                0x14 => (self.status.into(), 1),
                0x15 => {
                    self.generation = self.generation.wrapping_add(self.changes.into());
                    (self.generation.into(), 1)
                }
                0x18 => (self.size.into(), 2),
                0x1a => (if self.deaf { 0xffff } else { self.ring.into() }, 2),
                0x1e => (BELL, 2),
                other => panic!("{other:#x} is read"),
            };
            assert_eq!(size, is, "{at:#x}");
            return Some(value);
        }
        if inside(OWN, 0x40) {
            // Nothing of its own before the features are agreed on.
            assert_eq!((size, self.status & 8), (4, 8));
            return Some(match at - OWN.1 {
                0 => self.sectors as u32,
                4 => (self.sectors >> 32) as u32,
                20 if self.takes[0] & 1 << 6 != 0 => self.block,
                other => panic!("{other:#x} is read"),
            });
        }
        None
    }

    fn write(&mut self, (range, at): (u8, u32), size: u32, value: u32) -> Option<()> {
        assert_eq!(at % size, 0);
        if (range, at) == (BELLS.0, BELLS.1 + BELL * EACH) {
            assert_eq!((size, value, self.status), (2, 0, 15));
            assert!(self.on);
            self.rung += 1;
            return Some(());
        }
        if range != COMMON.0 || !(COMMON.1..COMMON.1 + 0x38).contains(&at) {
            return None;
        }
        let at = at - COMMON.1;
        let is = match at {
            0x14 => 1,
            0x10..0x20 => 2,
            _ => 4,
        };
        assert_eq!(size, is, "{at:#x}");
        let queue = |model: &Model| {
            assert!(
                !model.on && model.status == 11,
                "{at:#x} in {}",
                model.status
            );
        };
        match at {
            0x00 => self.offers_which = value,
            0x08 => self.takes_which = value,
            0x0c => {
                assert_eq!(self.status, 3);
                self.takes[self.takes_which as usize] = value;
            }
            0x10 => assert_eq!(value, 0xffff),
            0x14 => {
                let value = value as u8;
                let next = [(0, 1), (1, 3), (3, 11), (11, 15)];
                assert!(value == 0 || next.contains(&(self.status, value)));
                assert!(value != 15 || self.on);
                self.status = value;
                if value == 0 {
                    (self.on, self.did) = (false, 0);
                }
                if value & 8 != 0 && self.stubborn {
                    self.status &= !8;
                }
            }
            0x16 => assert_eq!(value, 0),
            0x18 => {
                queue(self);
                assert!(value.is_power_of_two() && value <= self.entries.into());
                self.size = value as u16;
            }
            0x1a => {
                queue(self);
                self.ring = value as u16;
            }
            0x1c => {
                queue(self);
                assert_eq!((value, self.ring), (1, 0));
                self.on = true;
            }
            0x20..0x38 => {
                queue(self);
                self.places[(at as usize - 0x20) / 4] = value;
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
        self.0.borrow_mut().loose.clear();
    }

    fn begins(&mut self) {
        let mut model = self.0.borrow_mut();
        (model.hints, model.begun) = (0, model.begun + 1);
        model.rung = 0;
    }

    fn waits(&mut self) -> bool {
        let mut model = self.0.borrow_mut();
        assert_eq!(model.rung, 1, "it was not told once");
        model.hints += 1;
        match model.way {
            Way::Silent => {}
            Way::Late(n) if model.hints <= n => {}
            Way::Lost => model.status |= 0x40,
            _ => model.works(),
        }
        if let Some((at, value)) = model.besides {
            model.there(at, 1)[0] = value;
        }
        assert!(model.hints <= 10, "it had its time");
        model.hints < 10
    }
}

/// What is in a sector that nobody wrote.
fn pattern(n: u64) -> [u8; SECTOR] {
    let n = n ^ n >> 8 ^ n >> 30;
    core::array::from_fn(|at| (n as u8).wrapping_mul(31) ^ (at as u8) ^ (at >> 8) as u8 ^ 0x5a)
}

type Whole = Disk<Shares, Page, Shares>;

const FLUSHES: u32 = 1 << 9;
const RIGHT: [u32; 2] = [FLUSHES | 1 << 6 | 1 << 28 | 1 << 1, 3 | 1 << 2];

fn model() -> Model {
    Model {
        offers: RIGHT,
        sectors: 1000,
        block: 512,
        entries: 256,
        deaf: false,
        stubborn: false,
        changes: false,
        way: Way::Right,
        // Somebody left it so.
        status: 7,
        offers_which: 9,
        takes_which: 9,
        takes: [0; 2],
        generation: 0,
        ring: 0xffff,
        size: 256,
        on: false,
        places: [0; 6],
        // Only the answers have to be nought.
        region: vec![0; 0x1_0000],
        pages: [(ORDERS, 0xaa), (OUT, 0xaa), (ANSWERS, 0), (INTO, 0xaa)]
            .map(|(at, byte)| (at, vec![byte; PAGE]))
            .into(),
        disk: BTreeMap::new(),
        kept: BTreeMap::new(),
        did: 0,
        rung: 0,
        loose: Vec::new(),
        log: Vec::new(),
        hints: 0,
        begun: 0,
        besides: None,
    }
}

/// The configuration space of it, with the capabilities one after the
/// other from 0x40 on: which kind each is, how many bytes, and the rest.
fn space(caps: &[Cap]) -> impl Fn(u16) -> Option<u32> {
    let mut words = [0u32; 64];
    words[1] = 0x10 << 16;
    let mut at = 0x40u32;
    words[0x34 / 4] = at;
    for (n, (kind, bytes, more)) in caps.iter().enumerate() {
        let next = if n + 1 == caps.len() { 0 } else { at + 0x18 };
        words[at as usize / 4] = u32::from_le_bytes([9, next as u8, *bytes, *kind]);
        words[at as usize / 4 + 1..][..4].copy_from_slice(more);
        at += 0x18;
    }
    move |at| words.get(usize::from(at / 4)).copied()
}

const CAPS: [Cap; 5] = [
    // One that is a way through configuration space, and one of a later
    // version in a range that there is none of.
    (5, 20, [0, 0, 0, 0]),
    (1, 16, [7, 0, 0x38, 0]),
    (1, 16, [COMMON.0 as u32, COMMON.1, 0x38, 0]),
    (2, 20, [BELLS.0 as u32, BELLS.1, 0x1000, EACH]),
    (4, 16, [OWN.0 as u32, OWN.1, 0x3c, 0]),
];

fn begin(model: Model) -> Result<(Whole, Rc<RefCell<Model>>), Lacks> {
    begin_at(model, &CAPS)
}

type Cap = (u8, u8, [u32; 4]);

fn page(model: &Rc<RefCell<Model>>, there: u64) -> Buffer<Page> {
    Buffer {
        here: Page(model.clone(), there),
        there,
    }
}

fn begin_at(model: Model, caps: &[Cap]) -> Result<(Whole, Rc<RefCell<Model>>), Lacks> {
    begin_with(model, caps, [Some(REGION.start), None, None, None])
}

fn begin_with(
    model: Model,
    caps: &[Cap],
    shared: [Option<u64>; MOST_SHARED],
) -> Result<(Whole, Rc<RefCell<Model>>), Lacks> {
    let model = Rc::new(RefCell::new(model));
    let buffers = Buffers {
        orders: page(&model, ORDERS),
        out: page(&model, OUT),
        answers: page(&model, ANSWERS),
        into: page(&model, INTO),
    };
    let places = Places::find(space(caps)).ok_or(Lacks::Registers)?;
    let reaches = Queue::places(ORDERS, ANSWERS).unwrap();
    let begun = Device::begin(Shares(model.clone()), places, reaches);
    if begun.is_err() {
        assert_eq!(model.borrow().status, 0, "it is left on");
    }
    let (device, queue, is) = begun?;
    let disk = Disk {
        refused: false,
        device,
        requests: Requests::new(queue, buffers, shared),
        is,
        machine: Shares(model.clone()),
    };
    Ok((disk, model))
}

fn sectors(first: u64, count: u64) -> Vec<u64> {
    let bytes: Vec<u8> = (first..first + count).flat_map(pattern).collect();
    let words = bytes.chunks(8);
    words
        .map(|w| u64::from_le_bytes(w.try_into().unwrap()))
        .collect()
}

#[test]
fn a_disk_gives_back_what_was_written() {
    let (mut disk, model) = begin(model()).unwrap();
    let is = Is {
        sectors: 1000,
        read_only: false,
        keeps: true,
    };
    assert_eq!(disk.is, is);
    assert_eq!(model.borrow().takes, [FLUSHES | 1 << 6, 3]);
    let mut random = Random(0x1357_9bdf);
    let mut now: BTreeMap<u64, [u64; SECTOR_WORDS]> = BTreeMap::new();
    // More than the queue's counts have numbers.
    for step in 0..70_000u64 {
        let count = 1 + random.below(3);
        let first = random.below(1000 - count + 1);
        let mut words = vec![0x77; count as usize * SECTOR_WORDS];
        model.borrow_mut().way = Way::Late(random.below(3) as u32);
        match random.below(8) {
            0..=4 => {
                assert_eq!(disk.does(Do::Read, first, Data::Here(&mut words)), Ok(()));
                for (n, is) in (first..).zip(words.chunks(SECTOR_WORDS)) {
                    let other = sectors(n, 1);
                    let must = now.get(&n).map_or(&other[..], |now| &now[..]);
                    assert_eq!(is, must, "step {step}");
                }
            }
            5..=6 => {
                words.fill_with(|| random.next());
                assert_eq!(disk.does(Do::Write, first, Data::Here(&mut words)), Ok(()));
                for (n, is) in (first..).zip(words.chunks(SECTOR_WORDS)) {
                    now.insert(n, is.try_into().unwrap());
                }
            }
            _ => {
                assert_eq!(disk.does(Do::Flush, 0, Data::Here(&mut [])), Ok(()));
                assert!(model.borrow().kept.is_empty());
            }
        }
    }
    assert!(!model.borrow().disk.is_empty());
}

/// As many as the memory has room for, and nothing beside them.
#[test]
fn what_is_shared_is_read_and_written_in_place() {
    let (mut disk, model) = begin(model()).unwrap();
    let mut random = Random(0x5555_1234);
    let mut now: BTreeMap<u64, [u8; SECTOR]> = BTreeMap::new();
    let whole = REGION.end - REGION.start;
    for step in 0..5_000u64 {
        let count = [1 + random.below(128), 1, 128][random.below(3) as usize];
        let first = random.below(1000 - count + 1);
        let bytes = count as usize * SECTOR;
        let at = random.below((whole - bytes as u64) / 512 + 1) * 512;
        let place = at as usize..at as usize + bytes;
        let mut must: Vec<u8> = (0..whole).map(|_| random.next() as u8).collect();
        model.borrow_mut().region.copy_from_slice(&must);
        model.borrow_mut().way = Way::Late(random.below(3) as u32);
        let data = Data::Shared {
            with: 0,
            at,
            bytes: bytes as u32,
        };
        let is = must[place.clone()].chunks(SECTOR);
        let what = if random.below(2) == 0 {
            now.extend((first..).zip(is.map(|is| is.try_into().unwrap())));
            Do::Write
        } else {
            let there = |n| now.get(&n).copied().unwrap_or_else(|| pattern(n));
            let there: Vec<u8> = (first..first + count).flat_map(there).collect();
            must[place].copy_from_slice(&there);
            Do::Read
        };
        assert_eq!(disk.does(what, first, data), Ok(()));
        let model = model.borrow();
        assert!(model.region == must, "step {step}");
        let kind = if what == Do::Read { 0 } else { 1 };
        assert_eq!(model.log.last(), Some(&(kind, first, bytes)));
    }
    assert!(now.len() > 900);
    // Each is its own, and for one that isn't there the device is asked for
    // nothing.
    let second = [None, None, Some(REGION.start), Some(u64::MAX)];
    let (mut disk, model) = begin_with(self::model(), &CAPS, second).unwrap();
    let one = |with| Data::Shared {
        with,
        at: 512,
        bytes: 512,
    };
    for with in [0, 1, 3, 4, usize::MAX] {
        assert_eq!(disk.does(Do::Read, 0, one(with)), Err(Wrong::Broken));
        assert_eq!(disk.does(Do::Write, 0, one(with)), Err(Wrong::Broken));
    }
    assert_eq!(model.borrow().log, []);
    assert_eq!(disk.does(Do::Read, 5, one(2)), Ok(()));
    assert_eq!(model.borrow().region[512..1024], pattern(5));
}

#[test]
fn a_device_that_lacks_something_is_left_alone() {
    type Change = fn(&mut Model);
    let all: [(Change, Lacks); 9] = [
        (|m| m.offers[1] = 2, Lacks::Version),
        (|m| m.offers[1] = 1, Lacks::Guard),
        (|m| m.stubborn = true, Lacks::Features),
        (|m| m.size = 0, Lacks::Queue),
        (|m| m.size = 2, Lacks::Queue),
        (|m| m.deaf = true, Lacks::Interrupt),
        (|m| m.block = 4096, Lacks::Blocks),
        (|m| m.changes = true, Lacks::Changes),
        (|m| m.block = 513, Lacks::Blocks),
    ];
    for (n, (change, lacks)) in all.into_iter().enumerate() {
        let mut model = model();
        change(&mut model);
        assert_eq!(begin(model).err(), Some(lacks), "{n}");
    }
    // One that says nothing of blocks, writes at once, has few entries, or
    // can't be written.
    let with = |change: Change| {
        let mut model = model();
        change(&mut model);
        begin(model).unwrap()
    };
    let (mut disk, model) = with(|m| (m.offers[0], m.block, m.size) = (0, 4096, 4));
    assert_eq!(disk.does(Do::Flush, 0, Data::Here(&mut [])), Ok(()));
    assert_eq!(model.borrow().log, [], "it was asked");
    for n in 0..9 {
        let mut words = [0; SECTOR_WORDS];
        assert_eq!(disk.does(Do::Read, n, Data::Here(&mut words)), Ok(()));
        assert_eq!(words[..], sectors(n, 1));
    }
    // One of more sectors than four bytes can count.
    let (mut disk, _) = with(|m| m.sectors = 1 << 33);
    let far = 5 << 30 | 3;
    let mut words = [0; SECTOR_WORDS];
    assert_eq!(
        disk.does(Do::Write, far, Data::Here(&mut [9; SECTOR_WORDS])),
        Ok(())
    );
    assert_eq!(
        disk.does(Do::Read, 1 << 30 | 3, Data::Here(&mut words)),
        Ok(())
    );
    assert_eq!(words[..], sectors(1 << 30 | 3, 1));
    assert_eq!(disk.does(Do::Read, far, Data::Here(&mut words)), Ok(()));
    assert_eq!(words, [9; SECTOR_WORDS]);
    let (disk, _) = with(|m| m.offers[0] |= 1 << 5);
    assert!(disk.is_read_only());
}

#[test]
fn a_device_that_says_what_can_not_be_is_broken() {
    let bytes = 2 * SECTOR as u32;
    let ways = [
        (Way::Silent, Wrong::Late),
        (Way::Lost, Wrong::Lost),
        (Way::Mute, Wrong::Broken),
        (Way::Much, Wrong::Broken),
        (Way::Says(1), Wrong::Failed),
        (Way::Says(2), Wrong::Failed),
        (Way::Says(3), Wrong::Broken),
        (Way::Says(0xff), Wrong::Broken),
        (Way::Count(3), Wrong::Broken),
        (Way::Count(0xffff), Wrong::Broken),
        (Way::Which(1), Wrong::Broken),
        (Way::Which(u32::MAX), Wrong::Broken),
        (Way::Wrote(bytes + 2), Wrong::Broken),
        (Way::Wrote(u32::MAX), Wrong::Broken),
    ];
    for (way, wrong) in ways {
        for what in [Do::Read, Do::Write, Do::Flush] {
            let (mut disk, model) = begin(model()).unwrap();
            let mut words = vec![
                0;
                if what == Do::Flush {
                    0
                } else {
                    2 * SECTOR_WORDS
                }
            ];
            assert_eq!(disk.does(what, 7, Data::Here(&mut words)), Ok(()));
            model.borrow_mut().way = way;
            assert_eq!(
                disk.does(what, 7, Data::Here(&mut words)),
                Err(wrong),
                "{way:?}"
            );
            // Nobody waits for one that says that it is lost.
            let hints = if way == Way::Silent { 10 } else { 1 };
            assert_eq!(model.borrow().hints, hints);
            // After one that only failed it goes on. But no flush is good
            // any more after one that wasn't, whatever the device says.
            if wrong == Wrong::Failed {
                model.borrow_mut().way = Way::Right;
                let mut words = vec![0; 2 * SECTOR_WORDS];
                for now in [what, Do::Read, Do::Write, Do::Flush] {
                    let count = if now == Do::Flush { 0 } else { words.len() };
                    let is = disk.does(now, 7, Data::Here(&mut words[..count]));
                    let bad = (what, now) == (Do::Flush, Do::Flush);
                    let wanted = if bad { Err(Wrong::Failed) } else { Ok(()) };
                    assert_eq!(is, wanted, "{now:?} after {what:?}");
                }
            }
        }
    }
    // Some count fewer bytes than they wrote.
    for wrote in [0, 1, bytes] {
        let (mut disk, model) = begin(model()).unwrap();
        let mut words = vec![0; 2 * SECTOR_WORDS];
        assert_eq!(disk.does(Do::Read, 7, Data::Here(&mut words)), Ok(()));
        model.borrow_mut().way = Way::Wrote(wrote);
        let mut words = vec![0; 2 * SECTOR_WORDS];
        assert_eq!(disk.does(Do::Read, 7, Data::Here(&mut words)), Ok(()));
        assert_eq!(words, sectors(7, 2));
    }
}

#[test]
fn a_second_request_waits_for_the_first() {
    let (mut disk, model) = begin(model()).unwrap();
    let order = || model.borrow_mut().loose.clear();
    let mut words = [0; SECTOR_WORDS];
    let mut start = |sector| {
        disk.requests
            .start(&order, (Do::Read, sector), &Data::Here(&mut [0; 64]))
    };
    assert_eq!(start(1), Ok(()));
    assert_eq!(start(2), Err(Wrong::Broken));
    let done = disk
        .requests
        .finish(&order, Do::Read, &mut Data::Here(&mut words));
    assert_eq!(done, Ok(false));
    model.borrow_mut().works();
    let done = disk
        .requests
        .finish(&order, Do::Read, &mut Data::Here(&mut words));
    assert_eq!(done, Ok(true));
    assert_eq!(words[..], sectors(1, 1));
}

#[test]
fn nothing_is_left_of_what_was_read_before() {
    let (mut disk, model) = begin(model()).unwrap();
    let mut words = vec![0; 3 * SECTOR_WORDS];
    assert_eq!(disk.does(Do::Read, 0, Data::Here(&mut words)), Ok(()));
    model.borrow_mut().way = Way::Silent;
    let mut words = vec![0; 2 * SECTOR_WORDS];
    let _ = disk.does(Do::Read, 7, Data::Here(&mut words));
    let model = model.borrow();
    assert!(model.pages[&INTO][..2 * SECTOR].iter().all(|b| *b == 0));
}

/// A device that writes at random wherever it may.
#[test]
fn whatever_a_device_writes_nothing_worse_comes_of_it() {
    let mut random = Random(0xfeed_f00d);
    let mut how = [0u32; 3];
    for _ in 0..3_000 {
        let (mut disk, model) = begin(model()).unwrap();
        for _ in 0..8 {
            let mut words = vec![0; SECTOR_WORDS];
            let what = [Do::Read, Do::Write][random.below(2) as usize];
            // Something among the first words of each, or the last byte.
            let page = [ANSWERS, INTO][random.below(2) as usize];
            let at = [random.below(12), 0x800, random.below(4096)][random.below(3) as usize];
            let value = [random.next() as u8, random.below(3) as u8][random.below(2) as usize];
            model.borrow_mut().besides = Some((page + at, value));
            let done = disk.does(what, 3, Data::Here(&mut words));
            how[match done {
                Ok(()) => 0,
                Err(Wrong::Failed) => 1,
                Err(_) => 2,
            }] += 1;
            if done.is_err_and(Wrong::is_the_end) {
                break;
            }
        }
    }
    assert!(how[0] > 1000 && how[2] > 100, "{how:?}");
}

#[test]
fn registers_are_where_the_device_says_or_nowhere() {
    let good = Places::find(space(&CAPS)).unwrap();
    // The first of each kind that can be is the one.
    let mut more = CAPS.to_vec();
    more.push((1, 16, [COMMON.0.into(), 0x800, 0x38, 0]));
    more.push((2, 20, [0, 0x800, 0x38, 64]));
    assert_eq!(Places::find(space(&more)), Some(good));
    for n in [2, 3, 4] {
        let mut without = CAPS.to_vec();
        without.remove(n);
        assert_eq!(Places::find(space(&without)), None);
        // Too short to say it, and at no multiple of four.
        let mut short = CAPS.to_vec();
        short[n].1 -= 1;
        assert_eq!(Places::find(space(&short)), None);
        let mut odd = CAPS.to_vec();
        odd[n].2[1] += 2;
        assert_eq!(Places::find(space(&odd)), None);
    }
    // One that would go beyond the end of the space is passed over, and
    // one without a list has none.
    let words = |at: u16| match at {
        0x34 => Some(0xf0),
        0xf0 => Some(u32::from_le_bytes([9, 0x40, 20, 2])),
        _ => space(&CAPS)(at),
    };
    assert_eq!(Places::find(words), Some(good));
    let none = |at: u16| if at == 4 { Some(0) } else { space(&CAPS)(at) };
    assert_eq!(Places::find(none), None);
    // A structure that is too short for what is in it, one that goes on
    // at the start of all numbers, and a bell at an odd place.
    for (n, more) in [
        (2, [COMMON.0.into(), COMMON.1, 0x34, 0]),
        (3, [BELLS.0.into(), BELLS.1, BELL * EACH + 1, EACH]),
        (3, [BELLS.0.into(), u32::MAX - 3, 0x1000, EACH]),
        (3, [BELLS.0.into(), BELLS.1, 0x1000, 1]),
        (3, [BELLS.0.into(), BELLS.1, 0x1000, u32::MAX]),
        (4, [OWN.0.into(), OWN.1, 0x14, 0]),
    ] {
        let mut caps = CAPS;
        caps[n].2 = more;
        assert_eq!(begin_at(model(), &caps).err(), Some(Lacks::Registers));
    }
    assert_eq!(Places::find(|_| None), None);
    assert_eq!(Places::find(|_| Some(u32::MAX)), None);
    // A list that leads to itself, and nonsense.
    let circle = |at: u16| Some(if at < 0x40 { 0x10_0040 } else { 0x0014_4009 });
    assert_eq!(Places::find(circle), None);
    let mut random = Random(99);
    let mut found = 0;
    for _ in 0..200_000 {
        let mut caps = CAPS.to_vec();
        let n = random.below(5) as usize;
        match random.below(3) {
            0 => caps[n].0 = random.below(8) as u8,
            1 => caps[n].1 = random.next() as u8,
            _ => caps[n].2[random.below(4) as usize] = random.next() as u32,
        }
        let Some(places) = Places::find(space(&caps)) else {
            continue;
        };
        found += 1;
        // Whatever it says, no register is touched that is not there: the
        // model takes no other.
        let model = Rc::new(RefCell::new(model()));
        let reaches = Queue::places(ORDERS, ANSWERS).unwrap();
        let begun = Device::begin(Lost(Shares(model.clone())), places, reaches);
        if let Ok((device, ..)) = begun {
            let _ = device.ring();
        }
    }
    assert!(found > 1000);
}

/// The registers, of which some are nowhere: what is asked of them is not
/// held against what the specification says.
struct Lost(Shares);

impl Lost {
    fn is(range: u8, at: u32) -> bool {
        let is = |s: (u8, u32), long| s.0 == range && (s.1..s.1 + long).contains(&at);
        is(COMMON, 0x38) || is(OWN, 0x3c) || is(BELLS, 0x1000)
    }
}

impl Registers for Lost {
    fn read8(&self, range: u8, at: u32) -> Option<u8> {
        assert!(range < 6);
        Lost::is(range, at).then_some(0)
    }
    fn read16(&self, range: u8, at: u32) -> Option<u16> {
        assert_eq!(at % 2, 0);
        Lost::is(range, at).then_some(0)
    }
    fn read32(&self, range: u8, at: u32) -> Option<u32> {
        assert_eq!(at % 4, 0);
        Lost::is(range, at).then_some(self.0 .0.borrow().offers[1])
    }
    fn write8(&self, range: u8, at: u32, _: u8) -> Option<()> {
        self.read8(range, at).map(drop)
    }
    fn write16(&self, range: u8, at: u32, _: u16) -> Option<()> {
        self.read16(range, at).map(drop)
    }
    fn write32(&self, range: u8, at: u32, _: u32) -> Option<()> {
        self.read32(range, at).map(drop)
    }
}

/// A disk that is an array.
struct Array {
    all: Vec<u64>,
    read_only: bool,
    fails: Option<Wrong>,
    asked: Vec<(Do, u64, usize)>,
    /// The same with which memory is shared, and the place in it in bytes.
    shared: Vec<(Do, u64, usize, u64, u32)>,
}

impl Drive for Array {
    fn sectors(&self) -> u64 {
        (self.all.len() / SECTOR_WORDS) as u64
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn does(&mut self, what: Do, sector: u64, data: Data<'_>) -> Result<(), Wrong> {
        let words = match data {
            Data::Here(words) => words,
            Data::Shared { with, at, bytes } => {
                self.shared.push((what, sector, with, at, bytes));
                return self.fails.map_or(Ok(()), Err);
            }
        };
        self.asked.push((what, sector, words.len()));
        if let Some(wrong) = self.fails {
            return Err(wrong);
        }
        let here = &mut self.all[sector as usize * SECTOR_WORDS..][..words.len()];
        match what {
            Do::Read => words.copy_from_slice(here),
            Do::Write => here.copy_from_slice(words),
            Do::Flush => assert!(words.is_empty()),
        }
        Ok(())
    }
}

const EPOCH: u64 = 6;

type Answers = (u16, Vec<u64>, Option<Wrong>);

/// One client with memory, the entry 3.
const CLIENTS: Clients = Clients {
    epoch: EPOCH,
    with: [
        Some(With {
            entry: 3,
            bytes: 0x1_0000,
        }),
        None,
        None,
        None,
    ],
    areas: Areas::NONE,
};

fn asks(disk: &mut Array, rights: u32, label: u16, words: &[u64]) -> Answers {
    asks_as(disk, &mut { CLIENTS }, (3, rights), label, words)
}

/// As this entry with these rights.
fn asks_as(
    disk: &mut Array,
    clients: &mut Clients,
    (entry, rights): (u64, u32),
    label: u16,
    words: &[u64],
) -> Answers {
    // What was there before is not to be told.
    let mut room = [0xdead; ROOM];
    room[..words.len()].copy_from_slice(words);
    let request = Request {
        badge: InstanceBadge::new(1 << 5 | entry, rights).unwrap().raw(),
        label,
        count: words.len(),
    };
    let answer = handle(disk, clients, request, &mut room);
    (answer.label, room[..answer.count].to_vec(), answer.ends)
}

#[test]
fn a_client_gets_whole_sectors_of_the_disk_and_no_others() {
    let mut random = Random(0xabc_def1);
    let mut disk = Array {
        all: (0..100 * SECTOR_WORDS as u64).collect(),
        read_only: false,
        fails: None,
        asked: Vec::new(),
        shared: Vec::new(),
    };
    let mut model = disk.all.clone();
    let no = (REFUSED, vec![], None);
    let mut done = 0;
    for _ in 0..100_000 {
        let near = [0, 97, u64::MAX - 3, 1 << 32, 1 << 55][random.below(5) as usize];
        let first = near.wrapping_add(random.below(6));
        let count =
            [random.below(5), u64::MAX, 1 << 32 | 1][random.below(3).min(random.below(3)) as usize];
        let rights = random.below(4) as u32;
        let fits = (1..=3).contains(&count) && first < 100 && first + count <= 100;
        let words = count.min(3) as usize * SECTOR_WORDS;
        let place = (first as usize).wrapping_mul(SECTOR_WORDS);
        disk.asked.clear();
        if random.below(2) == 0 {
            let answer = asks(&mut disk, rights, READ, &[first, count]);
            if fits && rights & MAY_READ != 0 {
                let mut must = vec![EPOCH];
                must.extend_from_slice(&model[place..place + words]);
                assert_eq!(answer, (DONE, must, None));
                done += 1;
            } else {
                assert_eq!(answer, no);
                assert_eq!(disk.asked, []);
            }
        } else {
            // As many bytes as it says, or not.
            let odd = random.below(4) == 0;
            let long = if odd {
                random.below(193) as usize
            } else {
                words
            };
            let mut all = vec![first, count];
            all.extend((0..long).map(|_| random.next()));
            let answer = asks(&mut disk, rights, WRITE, &all);
            if fits && rights & MAY_WRITE != 0 && long == words {
                assert_eq!(answer, (DONE, vec![EPOCH], None));
                model[place..place + words].copy_from_slice(&all[2..]);
                done += 1;
            } else {
                assert_eq!(answer, no);
                assert_eq!(disk.asked, []);
            }
        }
        assert_eq!(disk.all, model);
    }
    assert!(done > 3_000);
}

#[test]
fn a_client_is_told_what_it_may_know() {
    let mut disk = Array {
        all: vec![1; 10 * SECTOR_WORDS],
        read_only: false,
        fails: None,
        asked: Vec::new(),
        shared: Vec::new(),
    };
    let no = (REFUSED, vec![], None);
    for (rights, label, words, answer) in [
        (MAY_READ, SIZE, &[][..], (DONE, vec![EPOCH, 10, 0], None)),
        (MAY_WRITE, SIZE, &[], (DONE, vec![EPOCH, 10, 0], None)),
        (0, SIZE, &[], no.clone()),
        (MAY_READ, SIZE, &[1], no.clone()),
        (MAY_WRITE, FLUSH, &[], (DONE, vec![EPOCH], None)),
        (MAY_READ, FLUSH, &[], no.clone()),
        (MAY_WRITE, FLUSH, &[0], no.clone()),
        (3, 0, &[], no.clone()),
        (3, 9, &[0, 1], no.clone()),
        (3, READ, &[0], no.clone()),
        (3, READ, &[0, 1, 1], no.clone()),
        (3, WRITE, &[0, 1], no.clone()),
        (3, WRITE, &[], no.clone()),
    ] {
        assert_eq!(
            asks(&mut disk, rights, label, words),
            answer,
            "{label} {words:?}"
        );
    }
    let one = [[0, 1].to_vec(), vec![5; SECTOR_WORDS]].concat();
    disk.read_only = true;
    assert_eq!(asks(&mut disk, 3, WRITE, &one), no);
    assert_eq!(asks(&mut disk, 3, SIZE, &[]).1, [EPOCH, 10, READ_ONLY]);
    disk.read_only = false;
    // What went wrong is said, with nothing of what was read; and whether
    // it is the end.
    for wrong in [Wrong::Failed, Wrong::Broken, Wrong::Late, Wrong::Lost] {
        let ends = Some(wrong).filter(|wrong| *wrong != Wrong::Failed);
        disk.fails = Some(wrong);
        let failed = (FAILED, vec![EPOCH], ends);
        assert_eq!(asks(&mut disk, 3, READ, &[0, 1]), failed);
        assert_eq!(asks(&mut disk, 3, WRITE, &one), failed);
        assert_eq!(asks(&mut disk, 3, FLUSH, &[]), failed);
    }
    // More words than there is room for.
    let request = Request {
        badge: InstanceBadge::new(1 << 5, 3).unwrap().raw(),
        label: READ,
        count: ROOM + 1,
    };
    assert_eq!(
        handle(&mut disk, &mut { CLIENTS }, request, &mut [0; ROOM]).label,
        REFUSED
    );
}

#[test]
fn a_client_gets_whole_sectors_of_what_is_shared_and_no_others() {
    let mut disk = Array {
        all: vec![0; 1000 * SECTOR_WORDS],
        read_only: false,
        fails: None,
        asked: Vec::new(),
        shared: Vec::new(),
    };
    let no = (REFUSED, vec![], None);
    let good = (DONE, vec![EPOCH], None);
    let mut done = 0;
    let firsts = [
        0,
        1,
        871,
        872,
        873,
        999,
        1000,
        1001,
        u64::MAX,
        u64::MAX - 127,
    ];
    let counts = [
        0,
        1,
        2,
        127,
        128,
        129,
        1 << 23,
        1 << 55,
        1 << 55 | 1,
        u64::MAX,
    ];
    let ats = [
        0,
        1,
        511,
        512,
        513,
        1024,
        0xfc00,
        0xfe00,
        0xfe08,
        0x1_0000,
        1 << 32,
        u64::MAX - 511,
        u64::MAX,
    ];
    for first in firsts {
        for count in counts {
            for at in ats {
                // Larger numbers than any here, so that no sum is wrong.
                let [f, c, a] = [first, count, at].map(u128::from);
                let fits = c != 0 && f + c <= 1000 && a % 512 == 0 && a + c * 512 <= 0x1_0000;
                for (label, what, right) in [
                    (READ_TO, Do::Read, MAY_READ),
                    (WRITE_FROM, Do::Write, MAY_WRITE),
                ] {
                    for rights in 0..4 {
                        disk.shared.clear();
                        let is = asks(&mut disk, rights, label, &[first, count, at]);
                        if fits && rights & right != 0 {
                            assert_eq!(is, good);
                            let must = (what, first, 0, at, count as u32 * 512);
                            assert_eq!(disk.shared, [must]);
                            done += 1;
                        } else {
                            assert_eq!(is, no, "{first} {count} {at:#x}");
                            assert_eq!(disk.shared, []);
                        }
                    }
                }
            }
        }
    }
    assert!(done > 200, "{done}");
    // On a disk of as many sectors as there can be, no product is wrong.
    struct Endless(Vec<(u64, u64, u32)>);
    impl Drive for Endless {
        fn sectors(&self) -> u64 {
            u64::MAX
        }
        fn is_read_only(&self) -> bool {
            false
        }
        fn does(&mut self, _: Do, sector: u64, data: Data<'_>) -> Result<(), Wrong> {
            let Data::Shared { at, bytes, .. } = data else {
                panic!("it has words");
            };
            self.0.push((sector, at, bytes));
            Ok(())
        }
    }
    let mut endless = Endless(Vec::new());
    for count in [1 << 55, 1 << 55 | 1, 1 << 63, 1 << 23 | 1, 1] {
        let mut room = [0; ROOM];
        room[..3].copy_from_slice(&[7, count, 512]);
        let request = Request {
            badge: InstanceBadge::new(1 << 5 | 3, 3).unwrap().raw(),
            label: READ_TO,
            count: 3,
        };
        handle(&mut endless, &mut { CLIENTS }, request, &mut room);
    }
    assert_eq!(endless.0, [(7, 512, 512)]);
    disk.shared.clear();
    for label in [READ_TO, WRITE_FROM] {
        for words in [&[][..], &[0, 1], &[0, 1, 0, 0]] {
            assert_eq!(asks(&mut disk, 3, label, words), no);
        }
        // What is another's, or nobody's.
        let mut nobody = Clients {
            with: [None; MOST_SHARED],
            ..CLIENTS
        };
        let one = [0, 1, 0];
        assert_eq!(
            asks_as(&mut disk, &mut { CLIENTS }, (4, 3), label, &one),
            no
        );
        assert_eq!(asks_as(&mut disk, &mut nobody, (3, 3), label, &one), no);
    }
    disk.read_only = true;
    assert_eq!(asks(&mut disk, 3, WRITE_FROM, &[0, 1, 0]), no);
    assert_eq!(disk.shared, []);
    assert_eq!(asks(&mut disk, 3, READ_TO, &[0, 1, 0]), good);
    disk.read_only = false;
    for wrong in [Wrong::Failed, Wrong::Broken, Wrong::Late, Wrong::Lost] {
        let ends = Some(wrong).filter(|wrong| *wrong != Wrong::Failed);
        disk.fails = Some(wrong);
        for label in [READ_TO, WRITE_FROM] {
            let failed = (FAILED, vec![EPOCH], ends);
            assert_eq!(asks(&mut disk, 3, label, &[0, 1, 0]), failed);
        }
    }
}

/// Clients with places, against an array for each place: whatever they ask
/// for, each has its own sectors and nothing else, in its own memory.
#[test]
fn a_client_with_a_place_reaches_that_one_and_nothing_else() {
    const SECTORS: u64 = 100;
    // At both ends of the disk, beside each other, one that can't be
    // written, one that is not there, and one that nobody says.
    let said = [
        (1, 0, 10, 1),
        (2, 10, 1, 1),
        (3, 11, 20, 0),
        (31, 95, 5, 1),
        (4, 0, 0, 1),
    ];
    let mut disk = Array {
        all: (0..SECTORS * SECTOR_WORDS as u64).collect(),
        read_only: false,
        fails: None,
        asked: Vec::new(),
        shared: Vec::new(),
    };
    let with = |entry, bytes| Some(With { entry, bytes });
    let mut clients = Clients {
        with: [with(9, 512), None, with(5, 2048), with(6, 1024)],
        ..CLIENTS
    };
    for (number, first, count, writable) in said {
        let words = [number, first, count, writable, EPOCH];
        let is = asks_as(&mut disk, &mut clients, (1, MAY_PLACE), PLACE, &words);
        assert_eq!(is, (DONE, vec![EPOCH], None));
    }
    let no = (REFUSED, vec![], None);
    let mut model = disk.all.clone();
    let mut random = Random(0x0bad_cafe);
    let mut done = [0; 4];
    for _ in 0..200_000 {
        let number = [1, 2, 3, 31, 4, 5, 32, 0x800][random.below(8) as usize];
        let rights = random.below(4) as u32;
        let entry = 5 + random.below(3);
        let area = said.iter().find(|(n, ..)| *n == number);
        let near = [0, 0, 8, 18, SECTORS - 4, u64::MAX - 3][random.below(6) as usize];
        let first = near.wrapping_add(random.below(6));
        let count = [random.below(5), u64::MAX][random.below(9) as usize / 8];
        let at = random.below(5) * 512;
        let label = [READ, WRITE, READ_TO, WRITE_FROM, SIZE, FLUSH][random.below(6) as usize];
        let mut words = vec![first, count];
        match label {
            WRITE => words.extend((0..count.min(3) * 64).map(|_| random.next())),
            READ_TO | WRITE_FROM => words.push(at),
            READ => {}
            _ => words.clear(),
        }
        disk.asked.clear();
        disk.shared.clear();
        // `place`, for numbers that it does not take too.
        let who = (entry, (number as u32) << 8 | rights);
        let is = asks_as(&mut disk, &mut clients, who, label, &words);
        let reads = matches!(label, READ | READ_TO);
        let writes = matches!(label, WRITE | WRITE_FROM | FLUSH);
        let Some(&(_, begins, has, writable)) = area else {
            let waits = number == 5 && rights != 0;
            let must = if waits {
                (WAITS, vec![], None)
            } else {
                no.clone()
            };
            assert_eq!(is, must);
            assert!(disk.asked.is_empty() && disk.shared.is_empty());
            continue;
        };
        let may = rights & 1 != 0 && reads || rights & 2 != 0 && writes || label == SIZE;
        let may = may && rights != 0 && has != 0;
        let may = may && (writable == 1 || !matches!(label, WRITE | WRITE_FROM));
        let end = u128::from(first) + u128::from(count);
        let inside = count != 0 && end <= u128::from(has);
        let memory = [2048, 1024, 0][entry as usize - 5];
        let fits = match label {
            READ | WRITE => inside && count <= 3,
            READ_TO | WRITE_FROM => inside && at + count * 512 <= memory,
            _ => true,
        };
        if !(may && fits) {
            assert_eq!(is, no, "{number} {label} {first} {count}");
            assert!(disk.asked.is_empty() && disk.shared.is_empty());
            continue;
        }
        let there = (begins + first.min(SECTORS)) as usize * SECTOR_WORDS;
        let mut must = vec![EPOCH];
        match label {
            SIZE => must.extend([has, 1 - writable]),
            READ => must.extend(&model[there..][..count as usize * SECTOR_WORDS]),
            WRITE => model[there..][..words.len() - 2].copy_from_slice(&words[2..]),
            READ_TO | WRITE_FROM => {
                let what = if reads { Do::Read } else { Do::Write };
                let which = entry as usize - 3;
                let asked = (what, begins + first, which, at, count as u32 * 512);
                assert_eq!(disk.shared, [asked]);
            }
            _ => assert_eq!(disk.asked, [(Do::Flush, 0, 0)]),
        }
        done[match label {
            READ | READ_TO => 0,
            WRITE | WRITE_FROM => 1,
            SIZE => 2,
            _ => 3,
        }] += 1;
        assert_eq!(is, (DONE, must, None));
        assert!(disk.all == model);
    }
    assert!(done.iter().all(|n| *n > 1_000), "{done:?}");
    disk.read_only = true;
    let mut last = |label, words: &[u64]| {
        let who = (5, place(31) | 3);
        asks_as(&mut disk, &mut clients, who, label, words)
    };
    assert_eq!(last(SIZE, &[]).1, [EPOCH, 5, READ_ONLY]);
    assert_eq!(last(WRITE_FROM, &[0, 1, 0]), no);
}

#[test]
fn a_place_is_said_once_and_meets_no_other() {
    let mut disk = Array {
        all: vec![7; 100 * SECTOR_WORDS],
        read_only: false,
        fails: None,
        asked: Vec::new(),
        shared: Vec::new(),
    };
    let mut clients = CLIENTS;
    let no = (REFUSED, vec![], None);
    let good = (DONE, vec![EPOCH], None);
    let placer = MAY_PLACE | MAY_READ;
    // As if nothing had been said at all.
    let one = vec![EPOCH];
    let one = [one, vec![7; SECTOR_WORDS]].concat();
    let is = asks_as(&mut disk, &mut clients, (1, placer), READ, &[20, 1]);
    assert_eq!(is, (DONE, one.clone(), None));
    for (rights, words, is) in [
        // Who may.
        (3, &[1, 20, 10, 1, EPOCH][..], &no),
        (place(1) | 3, &[1, 20, 10, 1, EPOCH], &no),
        (place(1) | MAY_PLACE, &[1, 20, 10, 1, EPOCH], &no),
        // What can't be.
        (placer, &[0, 20, 10, 1, EPOCH], &no),
        (placer, &[32, 20, 10, 1, EPOCH], &no),
        (placer, &[1 << 32 | 1, 20, 10, 1, EPOCH], &no),
        (placer, &[1, 20, 10, 2, EPOCH], &no),
        (placer, &[1, 20, 10, 1], &no),
        (placer, &[1, 20, 10, 1, 0, EPOCH], &no),
        (placer, &[1, 91, 10, 1, EPOCH], &no),
        (placer, &[1, u64::MAX, 2, 1, EPOCH], &no),
        (placer, &[1, 2, u64::MAX, 1, EPOCH], &no),
        // By what was so before the driver was started again.
        (placer, &[1, 20, 10, 1, EPOCH - 1], &good),
        (3, &[1, 20, 10, 1, EPOCH - 1], &no),
        // Once: the one before this did nothing.
        (placer, &[1, 21, 10, 1, EPOCH + 1], &good),
        (placer, &[1, 20, 10, 1, EPOCH], &good),
        (placer, &[1, 20, 10, 1, EPOCH], &good),
        (placer, &[1, 20, 10, 0, EPOCH], &no),
        (placer, &[1, 21, 10, 1, EPOCH], &no),
        (placer, &[1, 20, 9, 1, EPOCH], &no),
        (placer, &[1, 0, 0, 0, EPOCH], &no),
        // Nothing that another one has.
        (placer, &[2, 20, 10, 1, EPOCH], &no),
        (placer, &[2, 10, 11, 1, EPOCH], &no),
        (placer, &[2, 29, 1, 1, EPOCH], &no),
        (placer, &[2, 0, 100, 1, EPOCH], &no),
        (placer, &[2, 22, 2, 1, EPOCH], &no),
        (placer, &[2, 30, 70, 1, EPOCH], &good),
        (placer, &[3, 10, 10, 1, EPOCH], &good),
        // None there is, and it stays so.
        (placer, &[4, 0, 0, 0, EPOCH], &good),
        (placer, &[5, 0, 0, 0, EPOCH], &good),
        (placer, &[4, 0, 5, 0, EPOCH], &no),
    ] {
        let who = (1, rights);
        assert_eq!(
            &asks_as(&mut disk, &mut clients, who, PLACE, words),
            is,
            "{words:?}"
        );
    }
    // Who says them reads nothing that is in one, and never writes.
    let write = [vec![9, 1], vec![1; SECTOR_WORDS]].concat();
    for (first, count, fine) in [(9, 1, true), (9, 2, false), (10, 1, false), (99, 1, false)] {
        for label in [READ, READ_TO] {
            let mut words = vec![first, count];
            words.extend((label == READ_TO).then_some(0));
            let is = asks_as(&mut disk, &mut clients, (3, placer), label, &words);
            assert_eq!(is.0 == DONE, fine, "{label} {first} {count}");
        }
    }
    for rights in [placer | MAY_WRITE, MAY_WRITE] {
        let is = asks_as(&mut disk, &mut clients, (3, rights), WRITE, &write);
        assert_eq!(is, no);
        let is = asks_as(&mut disk, &mut clients, (3, rights), WRITE_FROM, &[9, 1, 0]);
        assert_eq!(is, no);
        let is = asks_as(&mut disk, &mut clients, (3, rights), SIZE, &[]);
        assert_eq!(is.1, [EPOCH, 100, READ_ONLY]);
    }
    // As the only client, without places, one may.
    let mut fresh = CLIENTS;
    let is = asks_as(&mut disk, &mut fresh, (3, MAY_WRITE), WRITE, &write);
    assert_eq!(is, good);
    let is = asks_as(
        &mut disk,
        &mut fresh,
        (3, placer | MAY_WRITE),
        WRITE,
        &write,
    );
    assert_eq!(is, no);
    // The driver that begins anew knows of none.
    let who = (3, place(1) | MAY_READ);
    let is = asks_as(&mut disk, &mut fresh, who, READ, &[0, 1]);
    assert_eq!(is, (WAITS, vec![], None));
    let is = asks_as(&mut disk, &mut clients, who, READ, &[0, 1]);
    assert_eq!(is, (DONE, one, None));
    let is = asks_as(&mut disk, &mut clients, (3, place(4) | 3), SIZE, &[]);
    assert_eq!(is, no);
}
