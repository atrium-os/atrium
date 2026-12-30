//! Configuration spaces as devices could write them, and the manager
//! against a plain model: whatever is asked in whatever order, a group is
//! one instance's or nobody's.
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
use crate::contents::{Contents, MOST_RANGES, RANGES, WORDS};
use crate::pci::{Interrupts, Place, MOST, MOST_EXTENDED};
use std::boxed::Box;
use std::collections::{BTreeMap, BTreeSet};
use std::vec::Vec;
use std::{assert, assert_eq, vec};

struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 >> 8
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

// ---- configuration space --------------------------------------------------

/// A function's page, four bytes at a time.
#[derive(Clone)]
struct Page(Vec<u32>);

const EDU: u32 = 0x11e8_1234;
const CLASS: u32 = 0x00ff_0010;

impl Page {
    /// A device without capabilities.
    fn plain(ids: u32) -> Page {
        let mut page = Page(vec![0; 1024]);
        page.0[0] = ids;
        page.0[2] = CLASS;
        page
    }

    fn put(&mut self, at: u16, word: u32) {
        self.0[usize::from(at / 4)] = word;
    }

    /// Capabilities at these places, each with its first word but for the
    /// link.
    fn chain(mut self, all: &[(u16, u32)]) -> Page {
        self.0[1] |= 1 << 20;
        self.put(0x34, all.first().map_or(0, |c| c.0.into()));
        for (n, (at, head)) in all.iter().enumerate() {
            let next = all.get(n + 1).map_or(0, |c| u32::from(c.0));
            self.put(*at, head | next << 8);
        }
        self
    }

    fn read(&self) -> Result<pci::Function, Bad> {
        pci::read(|at| {
            assert!(at < pci::SPACE && at % 4 == 0, "it reads at {at:#x}");
            self.0[usize::from(at / 4)]
        })
    }
}

fn none(ids: u32) -> pci::Function {
    pci::Function {
        ids,
        class: CLASS,
        bridge: false,
        interrupts: Interrupts::None,
    }
}

#[test]
fn a_function_says_what_it_is() {
    assert_eq!(Page::plain(EDU).read(), Ok(none(EDU)));
    // The list is not there if its bit says so.
    let mut hidden = Page::plain(EDU);
    hidden.put(0x34, 0x13);
    assert_eq!(hidden.read(), Ok(none(EDU)));

    // Eight messages; the lowest bits of a link say nothing.
    let mut some = Page::plain(EDU).chain(&[(0x40, 0x09), (0x60, 3 << 17 | 0x05)]);
    some.0[0x34 / 4] |= 3;
    let messages = Interrupts::Message(8);
    assert_eq!(some.read().unwrap().interrupts, messages);

    // A table goes before messages, whichever comes first.
    let table = Interrupts::Table {
        count: 5,
        table: Place {
            range: 1,
            offset: 0x2000,
        },
        waiting: Place {
            range: 4,
            offset: 0x3008,
        },
    };
    for order in [
        [(0x50, 0x05), (0x70, 4 << 16 | 0x11)],
        [(0x70, 4 << 16 | 0x11), (0x50, 0x05)],
    ] {
        let mut page = Page::plain(EDU).chain(&order);
        page.put(0x74, 0x2001);
        page.put(0x78, 0x300c);
        assert_eq!(page.read().unwrap().interrupts, table);
    }

    let mut bridge = Page::plain(EDU);
    bridge.put(0x0c, 0x81 << 16);
    assert!(bridge.read().unwrap().bridge);
}

#[test]
fn what_cannot_be_is_refused() {
    let mut nobody = Page::plain(EDU);
    nobody.put(0, u32::MAX);
    assert_eq!(nobody.read(), Err(Bad::Nobody));
    let mut card = Page::plain(EDU);
    card.put(0x0c, 2 << 16);
    assert_eq!(card.read(), Err(Bad::Header));
    // A link into the header.
    let page = Page::plain(EDU).chain(&[(0x40, 0x09), (0x3c, 0)]);
    assert_eq!(page.read(), Err(Bad::Outside));
    // One that comes back to where it was.
    let mut page = Page::plain(EDU).chain(&[(0x40, 0x09), (0x50, 0x01)]);
    page.put(0x50, 0x4001);
    assert_eq!(page.read(), Err(Bad::Circle));
    // A table that goes on beyond the end, in a range there is none of,
    // and two of them.
    let page = Page::plain(EDU).chain(&[(0xf8, 0x11)]);
    assert_eq!(page.read(), Err(Bad::Outside));
    let mut page = Page::plain(EDU).chain(&[(0x40, 0x11)]);
    page.put(0x48, 6);
    assert_eq!(page.read(), Err(Bad::Interrupts));
    let page = Page::plain(EDU).chain(&[(0x40, 0x11), (0x60, 0x11)]);
    assert_eq!(page.read(), Err(Bad::Interrupts));
    // More messages than there can be.
    let page = Page::plain(EDU).chain(&[(0x40, 6 << 17 | 0x05)]);
    assert_eq!(page.read(), Err(Bad::Interrupts));
}

#[test]
fn as_many_capabilities_as_fit() {
    let all: Vec<(u16, u32)> = (0x40..0x100).step_by(4).map(|at| (at, 0x09)).collect();
    assert_eq!(all.len(), MOST);
    assert_eq!(Page::plain(EDU).chain(&all).read(), Ok(none(EDU)));

    let express = Page::plain(EDU).chain(&[(0x40, 0x10)]);
    let mut page = express.clone();
    for at in (0x100..0x1000u16).step_by(8) {
        let next = if at == 0xff8 { 0 } else { at + 8 };
        page.put(at, u32::from(next) << 20 | 0x1_0001);
    }
    assert_eq!((0x1000 - 0x100) / 8, MOST_EXTENDED);
    assert_eq!(page.read(), Ok(none(EDU)));
    page.put(0xff8, 0x100 << 20 | 0x1_0001);
    assert_eq!(page.read(), Err(Bad::Circle));
    page.put(0xff8, 0x0fc << 20 | 0x1_0001);
    assert_eq!(page.read(), Err(Bad::Outside));
    // Nobody looks there for one that is not of that kind, and there may
    // be none.
    page.put(0x40, 0x09);
    assert_eq!(page.read(), Ok(none(EDU)));
    let mut page = express;
    page.put(0x100, u32::MAX);
    assert_eq!(page.read(), Ok(none(EDU)));
}

#[test]
fn anything_at_all_is_read_to_an_end() {
    let mut random = Random(0x1234_5678_9abc_def1);
    let mut seen = BTreeSet::new();
    for n in 0..20_000 {
        let mut page = Page((0..1024).map(|_| random.next() as u32).collect());
        page.0[0] = EDU;
        page.0[1] |= 1 << 20;
        // Else one in 60 has a header that is known.
        page.0[3] &= !(0x7f << 16);
        if n % 2 == 0 {
            // Links that stay where they must, so that it goes far.
            for at in (0x40..0x100).step_by(4).map(|at| at / 4) {
                let kind = [0x05, 0x09, 0x10, 0x11][random.below(4) as usize];
                let next = 0x40 + 4 * random.below(48) as u32;
                page.0[at] = page.0[at] & 0xff70_0000 | next << 8 | kind;
            }
            page.0[0x34 / 4] = 0x40;
        }
        seen.insert(std::format!("{:?}", page.read().map(|_| ())));
    }
    assert!(seen.len() >= 4, "{seen:?}");
}

// ---- the box's pages ------------------------------------------------------

fn function(segment: u16, number: u16, group: u16) -> Function {
    Function {
        segment,
        number,
        group: Some(group),
    }
}

fn range(number: u16, bar: u8) -> Device {
    let [bus, low] = number.to_be_bytes();
    Device {
        base: 0xfe00_0000,
        bits: 12,
        slot: 900,
        of: Identity::Pci {
            segment: 0,
            bus,
            device: low >> 3,
            function: low & 7,
            bar,
        },
    }
}

fn config(segment: u16, first: u16, bits: u8) -> Config {
    Config {
        base: 0,
        bits,
        slot: 901,
        segment,
        first,
    }
}

#[test]
fn what_is_in_the_box_is_told() {
    let functions = [function(0, 0x18, 3), function(1, 0x20, 4)];
    let configs = [config(0, 0, 12), config(0, 1, 12)];
    let devices = [range(0x18, 0), range(0x18, 2), range(0x20, 5)];
    let words = contents::write(
        functions.into_iter(),
        configs.into_iter(),
        devices.into_iter(),
    );
    let read = |words: [u64; WORDS]| Contents::read(move |n| words[n]);
    let it = read(words).unwrap();
    assert_eq!(it.functions().collect::<Vec<_>>(), functions);
    // The slots are the box's, one after the other.
    let slots: Vec<u32> = it
        .configs()
        .map(|c| c.slot)
        .chain(it.devices().map(|d| d.slot))
        .collect();
    assert_eq!(slots, (RANGES..RANGES + 5).collect::<Vec<u32>>());
    let same = it.devices().map(|d| Device { slot: 900, ..d });
    assert_eq!(same.collect::<Vec<_>>(), devices);
    assert_eq!(it.configs().map(|c| c.first).collect::<Vec<_>>(), [0, 1]);

    // One word that is none, and they are not believed at all.
    let mut wrong = words;
    wrong[4] = u64::MAX;
    assert!(read(wrong).is_none());
    wrong = words;
    wrong[0] += 1;
    assert!(read(wrong).is_none());

    // As many as there is room for, and one more.
    let many = |n: usize| (0..n).map(|n| function(0, n as u16, n as u16));
    let ranges = |n: usize| (0..n).map(|_| range(0, 0));
    let full = contents::write(
        many(MOST_FUNCTIONS),
        [config(0, 0, 12)].into_iter(),
        ranges(MOST_RANGES - 1),
    );
    assert_eq!(read(full).unwrap().functions().count(), MOST_FUNCTIONS);
    let none = || [config(0, 0, 12)].into_iter();
    assert!(read(contents::write(many(MOST_FUNCTIONS + 1), none(), ranges(0))).is_none());
    assert!(read(contents::write(many(1), none(), ranges(MOST_RANGES))).is_none());
}

#[test]
fn every_function_is_in_one_frame() {
    let mut random = Random(0x55aa_1234_9876_1111);
    for _ in 0..2000 {
        let bits = 12 + random.below(17) as u8;
        let pages = 1u32 << (bits - 12);
        let first = (random.below(0x1_0000 / u64::from(pages)) as u32 * pages) as u16;
        let functions: Vec<Function> = (0..random.below(12))
            .map(|n| {
                let near = u32::from(first) + random.below(2 * u64::from(pages)) as u32;
                function(random.below(2) as u16, near as u16, n as u16)
            })
            .collect();
        let (frame, all) = pieces(&config(1, first, bits), &functions);
        let all: Vec<Piece> = all.collect();
        assert!((12..=20).contains(&frame) && frame <= bits);
        let each = 1u32 << (frame - 12);
        // They lie one behind the other from the range's start on.
        for (n, piece) in all.iter().enumerate() {
            assert_eq!(u32::from(piece.first), u32::from(first) + n as u32 * each);
        }
        assert!(all.len() as u32 * each <= pages);
        assert!(all.last().is_none_or(|last| last.used));
        for number in 0..=u16::MAX {
            let there = functions.contains(&function(1, number, 0))
                || functions
                    .iter()
                    .any(|f| (f.segment, f.number) == (1, number));
            let within = u32::from(number)
                .checked_sub(first.into())
                .is_some_and(|n| n < pages);
            if !(there && within) {
                continue;
            }
            let n = (u32::from(number) - u32::from(first)) / each;
            assert!(all[n as usize].used, "{number:#x} is nowhere");
        }
        for piece in all.iter().filter(|piece| piece.used) {
            let from = u32::from(piece.first);
            let any = functions
                .iter()
                .any(|f| f.segment == 1 && (from..from + each).contains(&u32::from(f.number)));
            assert!(any, "one that nobody uses is mapped");
        }
    }
}

// ---- the manager ----------------------------------------------------------

struct Machine(BTreeMap<(u16, u16), Page>);

impl Space for &Machine {
    fn word(&self, segment: u16, number: u16, at: u16) -> Option<u32> {
        assert!(at < pci::SPACE && at % 4 == 0);
        let page = self.0.get(&(segment, number))?;
        Some(page.0[usize::from(at / 4)])
    }
}

const DISK: u32 = 0x1042_1af4;

/// Two of one kind, of which one shares its group with a function that
/// can't be made out; a disk with two functions in one group; a bridge
/// alone and one before a device.
fn machine() -> (Vec<Function>, Machine) {
    let mut bad = Page::plain(0x0001_8086);
    bad.put(0x0c, 5 << 16);
    let mut bridge = Page::plain(0x0002_8086);
    bridge.put(0x0c, 1 << 16);
    let mut second = Page::plain(EDU);
    second.put(0xff0, 0x7777);
    let disk = Page::plain(DISK).chain(&[(0x40, 1 << 17 | 0x05)]);
    let all = [
        (function(0, 0x40, 9), second),
        (function(0, 0x08, 1), Page::plain(EDU)),
        (function(0, 0x09, 1), bad),
        (function(0, 0x10, 2), disk.clone()),
        (function(0, 0x11, 2), disk),
        (function(0, 0x18, 3), bridge.clone()),
        (function(0, 0x20, 4), bridge),
        (function(0, 0x100, 4), Page::plain(0x9999_1234)),
    ];
    let functions = all.iter().map(|(f, _)| *f).collect();
    let spaces = all
        .into_iter()
        .map(|(f, page)| ((f.segment, f.number), page));
    (functions, Machine(spaces.collect()))
}

struct Bench {
    manager: Manager<'static, &'static Machine>,
}

impl Bench {
    fn new() -> Bench {
        let (mut functions, machine) = machine();
        // One the kernel keeps is not looked at.
        functions.push(Function {
            group: None,
            ..function(0, 0x1ff, 0)
        });
        let machine = Box::leak(Box::new(machine));
        let rows = Box::leak(vec![Found::NONE; ROWS].into_boxed_slice());
        let there = [range(0x40, 0), range(0x40, 3), range(0x41, 1)];
        let there = move |of: &Identity| is_one_of(there.into_iter(), of);
        let manager = Manager::over(&*machine, functions.into_iter(), there, rows).unwrap();
        Bench { manager }
    }

    fn ask(&mut self, badge: u64, label: u16, words: &[u64]) -> (u16, Vec<u64>) {
        let mut all = [0; 6];
        all[..words.len()].copy_from_slice(words);
        let answer = self.manager.handle(&Request {
            badge,
            label,
            count: words.len() as u8,
            words: all,
        });
        (answer.label, answer.words().to_vec())
    }

    fn expect(&mut self, number: u64, ids: u32, which: u64) -> u16 {
        self.ask(SUPERVISOR, EXPECT, &[number, PCI, ids.into(), which])
            .0
    }
}

fn badge(number: u64, rights: u32) -> u64 {
    InstanceBadge::new(number, rights).unwrap().raw()
}

/// The `start`th instance of an entry.
fn instance(start: u64, entry: u64) -> u64 {
    start << ENTRY_BITS | entry
}

const REFUSES: (u16, Vec<u64>) = (REFUSED, Vec::new());

#[test]
fn a_driver_has_its_own_device_and_no_other() {
    let mut b = Bench::new();
    let counts = b.manager.counts();
    assert_eq!((counts.functions, counts.bad, counts.given), (8, 1, 4));
    let (one, two) = (instance(1, 3), instance(2, 4));
    // Before it is said, it has nothing.
    assert_eq!(b.ask(badge(one, MAY_CLAIM), CLAIM, &[]), REFUSES);
    // The first of the two is in a group with one that says nonsense, and
    // the second is the second still.
    assert_eq!(b.expect(one, EDU, 0), ABSENT);
    assert_eq!(b.expect(one, EDU, 1), DONE);
    assert_eq!(b.expect(one, EDU, 2), ABSENT);
    // On something that is no PCI this one knows nothing.
    let other = b.ask(SUPERVISOR, EXPECT, &[one, PCI + 1, EDU.into(), 1]);
    assert_eq!(other.0, ABSENT);
    let claimed = b.ask(badge(one, MAY_CLAIM), CLAIM, &[]);
    assert_eq!(claimed, (DONE, vec![EDU.into(), CLASS.into(), 0b1001, 0]));
    let config = |at: u64| [at];
    assert_eq!(
        b.ask(badge(one, MAY_CLAIM), CONFIG, &config(0xff0)),
        (DONE, vec![0x7777])
    );
    for at in [1, 2, 0xffe, 0x1000, 1 << 16, u64::MAX] {
        assert_eq!(b.ask(badge(one, MAY_CLAIM), CONFIG, &config(at)), REFUSES);
    }
    // Neither without the right, nor another, nor the next of the same
    // entry, nor whoever is nobody.
    for who in [
        badge(one, 0),
        badge(one, !MAY_CLAIM & 0xf_ffff),
        badge(two, MAY_CLAIM),
        badge(instance(2, 3), MAY_CLAIM),
        0,
    ] {
        assert_eq!(b.ask(who, CLAIM, &[]), REFUSES);
        assert_eq!(b.ask(who, CONFIG, &config(0)), REFUSES);
        assert_eq!(b.ask(who, EXPECT, &[two, PCI, DISK.into(), 0]), REFUSES);
        assert_eq!(b.ask(who, LEAVE, &[one]), REFUSES);
    }
    // A second for the same, one after the other in the same group, and a
    // bridge.
    assert_eq!(b.expect(two, EDU, 1), REFUSED);
    assert_eq!(b.expect(two, DISK, 0), DONE);
    assert_eq!(b.expect(two, DISK, 0), DONE, "said again");
    assert_eq!(b.expect(instance(3, 5), DISK, 1), REFUSED);
    assert_eq!(b.expect(instance(3, 5), 0x0002_8086, 0), ABSENT);
    // Behind a bridge is a device like any other.
    assert_eq!(b.expect(instance(3, 5), 0x9999_1234, 0), DONE);
    // The next of an entry has it once the one before has left.
    assert_eq!(b.expect(instance(4, 3), EDU, 1), REFUSED);
    assert_eq!(b.ask(SUPERVISOR, LEAVE, &[one]).0, DONE);
    assert_eq!(b.ask(badge(one, MAY_CLAIM), CLAIM, &[]), REFUSES);
    assert_eq!(b.expect(instance(4, 3), EDU, 1), DONE);
    assert_eq!(b.ask(badge(instance(4, 3), MAY_CLAIM), CLAIM, &[]).0, DONE);
    // Numbers no instance has.
    assert_eq!(b.expect(3, DISK, 1), REFUSED);
    assert_eq!(b.expect(1 << 44, DISK, 1), REFUSED);
}

#[test]
fn a_function_named_twice_is_no_machine() {
    let (mut functions, machine) = machine();
    functions.push(function(0, 0x40, 77));
    let mut rows = vec![Found::NONE; ROWS];
    assert!(Manager::over(&machine, functions.into_iter(), |_| false, &mut rows).is_none());
    // Nor one with more than there are rows.
    let (functions, _) = self::machine();
    let mut few = vec![Found::NONE; 7];
    assert!(Manager::over(&machine, functions.into_iter(), |_| false, &mut few).is_none());
}

#[test]
fn a_group_is_one_instances_or_nobodys() {
    // What each description is, by hand: the group, if anybody can have it.
    let groups: [((u32, u64), Option<u16>); 7] = [
        ((EDU, 0), None),
        ((EDU, 1), Some(9)),
        ((DISK, 0), Some(2)),
        ((DISK, 1), Some(2)),
        ((0x0002_8086, 0), None),
        ((0x9999_1234, 0), Some(4)),
        ((0x4242_4242, 0), None),
    ];
    let mut random = Random(0x7e57_ab1e_0000_0001);
    let mut b = Bench::new();
    // The instance that holds each group, with its description.
    let mut model: BTreeMap<u16, (u64, usize)> = BTreeMap::new();
    let mut told = [0u32; 3];
    for step in 0..200_000u64 {
        let who = instance(1 + random.below(4), random.below(4));
        match random.below(5) {
            0 | 1 => {
                let n = random.below(7) as usize;
                let ((ids, which), group) = groups[n];
                let entry = |number: u64| number & ((1 << ENTRY_BITS) - 1);
                let busy = model.values().any(|(h, _)| entry(*h) == entry(who));
                let expected = match group {
                    None => ABSENT,
                    Some(group) if model.get(&group) == Some(&(who, n)) => DONE,
                    Some(group) if busy || model.contains_key(&group) => REFUSED,
                    Some(group) => {
                        model.insert(group, (who, n));
                        DONE
                    }
                };
                assert_eq!(b.expect(who, ids, which), expected, "step {step}");
                told[usize::from(expected)] += 1;
            }
            2 => {
                model.retain(|_, (holder, _)| *holder != who);
                assert_eq!(b.ask(SUPERVISOR, LEAVE, &[who]).0, DONE);
            }
            _ => {
                let mine = model.values().find(|(holder, _)| *holder == who);
                let answer = b.ask(badge(who, MAY_CLAIM), CLAIM, &[]);
                let ids = mine.map(|(_, n)| u64::from(groups[*n].0 .0));
                assert_eq!(answer.1.first().copied(), ids, "step {step}");
            }
        }
    }
    assert!(told.iter().all(|n| *n > 1000), "{told:?}");
}
