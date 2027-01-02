//! Configuration spaces as devices could write them. The manager's own
//! tests are in `quiet_tests.rs`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
extern crate std;

#[path = "quiet_tests.rs"]
mod quiet_tests;

use super::*;
use crate::contents::{Contents, MOST_GROUPS, MOST_RANGES, RANGES, WORDS};
use crate::pci::{Interrupts, Place, Reset, MOST, MOST_EXTENDED};
use std::collections::BTreeSet;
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
        reset: None,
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
    let messages = |wide| Interrupts::Message {
        count: 8,
        at: 0x60,
        wide,
    };
    assert_eq!(some.read().unwrap().interrupts, messages(false));
    some.0[0x60 / 4] |= 1 << 23;
    assert_eq!(some.read().unwrap().interrupts, messages(true));

    // A table goes before messages, whichever comes first.
    let table = Interrupts::Table {
        count: 5,
        at: 0x70,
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
fn a_reset_is_there_if_it_says_so() {
    let express = |can: u32| {
        let mut page = Page::plain(EDU).chain(&[(0x40, 0x10), (0x80, 3 << 24 | 0x13)]);
        page.put(0x44, can);
        page.read().unwrap().reset
    };
    let (own, other) = (
        Reset {
            at: 0x48,
            word: 0x8000,
        },
        Reset { at: 0x84, word: 1 },
    );
    assert_eq!(express(1 << 28), Some(own));
    assert_eq!(express(!(1 << 28)), Some(other));
    // Both bits, and nothing that lies beyond the end.
    for (at, head, reset) in [
        (0x80, 1 << 24, false),
        (0x80, 2 << 24, false),
        (0xf8, 3 << 24, true),
    ] {
        let page = Page::plain(EDU).chain(&[(at, head | 0x13)]);
        assert_eq!(page.read().unwrap().reset.is_some(), reset);
    }
    for (at, head) in [
        (0xfc, 0x13),
        (0xf8, 0x10),
        (0xf8, 0x05),
        (0xf4, 1 << 23 | 0x05),
        (0xf0, 1 << 24 | 0x05),
        (0xec, 3 << 23 | 0x05),
    ] {
        let page = Page::plain(EDU).chain(&[(at, head)]);
        // Four bytes lower it fits, but for the express one, of twelve.
        let lower = Page::plain(EDU).chain(&[(at - 4, head)]);
        assert!(lower.read().is_ok(), "{at:#x} {head:#x}");
        assert_eq!(page.read(), Err(Bad::Outside), "{at:#x} {head:#x}");
    }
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
    let group = |number, first| Group {
        number,
        entries: 64,
        lines: 3,
        first,
        address: 0x1_0802_0040,
    };
    let sending = [group(4, 128), group(3, 0)];
    let words = contents::write(
        1234,
        functions.into_iter(),
        sending.into_iter(),
        configs.into_iter(),
        devices.into_iter(),
    );
    let read = |words: [u64; WORDS]| Contents::read(move |n| words[n]);
    let it = read(words).unwrap();
    assert_eq!(it.hz(), 1234);
    assert_eq!(it.functions().collect::<Vec<_>>(), functions);
    assert_eq!(it.groups().collect::<Vec<_>>(), sending);
    assert_eq!((it.group(3), it.group(5)), (Some(sending[1]), None));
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
    wrong[6] = u64::MAX;
    assert!(read(wrong).is_none());
    wrong = words;
    wrong[0] += 1;
    assert!(read(wrong).is_none());
    // Three entries, which no table has.
    wrong = words;
    wrong[WORDS - 2 * MOST_GROUPS] ^= 67 << 16;
    assert!(read(wrong).is_none());
    // A first number that is not a multiple of the entries: a device that
    // puts its own into the low bits would write into the next group's.
    wrong = words;
    wrong[WORDS - 2 * MOST_GROUPS] ^= 32 << 32;
    assert!(read(wrong).is_none());
    // Without a clock no reset has an end.
    wrong = words;
    wrong[4] = 0;
    assert!(read(wrong).is_none());

    // As many as there is room for, and one more.
    let many = |n: usize| (0..n).map(|n| function(0, n as u16, n as u16));
    let ranges = |n: usize| (0..n).map(|_| range(0, 0));
    let groups = |n: usize| (0..n).map(|n| group(n as u16, 0));
    let full = contents::write(
        1,
        many(MOST_FUNCTIONS),
        groups(MOST_GROUPS),
        [config(0, 0, 12)].into_iter(),
        ranges(MOST_RANGES - 1),
    );
    let full = read(full).unwrap();
    assert_eq!(full.functions().count(), MOST_FUNCTIONS);
    assert_eq!(full.groups().count(), MOST_GROUPS);
    assert_eq!(full.devices().count(), MOST_RANGES - 1);
    let none = || [config(0, 0, 12)].into_iter();
    assert!(read(contents::write(
        1,
        many(MOST_FUNCTIONS + 1),
        groups(0),
        none(),
        ranges(0)
    ))
    .is_none());
    let more = |groups, ranges| contents::write(1, many(1), groups, none(), ranges);
    assert!(read(more(groups(1), ranges(MOST_RANGES))).is_none());
    assert!(read(more(groups(MOST_GROUPS + 1), ranges(0))).is_none());
    assert!(read(more(groups(1), ranges(1))).is_some());
}

/// What a driver is told it may ask for is what its device can send.
#[test]
fn what_can_not_be_written_is_not_asked_for() {
    let table = Interrupts::Table {
        at: 0x40,
        count: 8,
        table: Place {
            range: 0,
            offset: 0,
        },
        waiting: Place {
            range: 0,
            offset: 0x800,
        },
    };
    let messages = |wide| Interrupts::Message {
        at: 0x40,
        wide,
        count: 8,
    };
    let all = [table, messages(true), messages(false)];
    let by = |entries, first, address| Group {
        number: 1,
        entries,
        lines: 0,
        first,
        address,
    };
    let can = |by, most| all.map(|it| it.sendable(by, most));
    assert_eq!(can(None, 8), [0; 3]);
    assert_eq!(can(Some(by(0, 0, 0)), 8), [0; 3]);
    assert_eq!(can(Some(by(64, 64, 0xfee0_0000)), 8), [8; 3]);
    assert_eq!(can(Some(by(64, 64, 0xfee0_0000)), 7), [7, 4, 4]);
    // No more than the group has.
    assert_eq!(can(Some(by(4, 64, 0xfee0_0000)), 8), [4; 3]);
    // An address of 32 bits is too short.
    assert_eq!(can(Some(by(64, 64, 1 << 32)), 8), [8, 8, 0]);
    // So is a word of sixteen.
    assert_eq!(can(Some(by(8, 0xfff8, 64)), 8), [8; 3]);
    assert_eq!(can(Some(by(8, 0x1_0000, 64)), 8), [8, 0, 0]);
    assert_eq!(can(Some(by(8, 0xffff_fff8, 64)), 8), [8, 0, 0]);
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
        let all: Vec<Bus> = all.collect();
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
