//! The ring with many requests under way, against a device that is written
//! after the text of virtio 1.x and not after the driver. The disk's tests
//! are of a ring with one request, and the network card's of the whole.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

extern crate std;

use crate::ring::{Broken, Done, Part, Ring, Shared};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::{vec, vec::Vec};

/// Sixteen entries, in places of two.
type Small = Ring<16, 2>;
/// Where its offers are.
const OFFERS: usize = 16 * 16;

struct Memory(RefCell<Vec<u8>>);

impl Memory {
    fn new() -> Memory {
        Memory(RefCell::new(vec![0; 1024]))
    }

    fn short(&self, at: usize) -> u16 {
        u16::from_le_bytes(self.0.borrow()[at..at + 2].try_into().unwrap())
    }

    fn long(&self, at: usize) -> u32 {
        u32::from_le_bytes(self.0.borrow()[at..at + 4].try_into().unwrap())
    }

    fn put(&self, at: usize, bytes: &[u8]) {
        self.0.borrow_mut()[at..at + bytes.len()].copy_from_slice(bytes);
    }
}

impl Shared for Memory {
    fn read(&self, at: usize) -> Option<u32> {
        let memory = self.0.borrow();
        let four = memory.get(at..at.checked_add(4)?)?;
        (at % 4 == 0).then(|| u32::from_ne_bytes(four.try_into().unwrap()))
    }

    fn write(&self, at: usize, word: u32) -> Option<()> {
        let mut memory = self.0.borrow_mut();
        let four = memory.get_mut(at..at.checked_add(4)?)?;
        (at % 4 == 0).then(|| four.copy_from_slice(&word.to_ne_bytes()))
    }
}

/// What the device saw of a request: its first entry, and each part.
type Seen = (u16, Vec<Part>);

/// The device's side.
struct Device {
    size: u16,
    events: bool,
    seen: u16,
    used: u16,
}

impl Device {
    /// The requests it was told of since.
    fn sees(&mut self, orders: &Memory) -> Vec<Seen> {
        let mut all = Vec::new();
        while self.seen != orders.short(OFFERS + 2) {
            let entry = usize::from(self.seen % self.size);
            let first = orders.short(OFFERS + 4 + 2 * entry);
            let (mut n, mut parts) = (first, Vec::new());
            loop {
                assert!(n < self.size);
                let at = usize::from(n) * 16;
                let flags = orders.short(at + 12);
                parts.push(Part {
                    at: u64::from(orders.long(at)) | u64::from(orders.long(at + 4)) << 32,
                    bytes: orders.long(at + 8),
                    writes: flags & 2 != 0,
                });
                if flags & 1 == 0 {
                    break;
                }
                n = orders.short(at + 14);
            }
            all.push((first, parts));
            self.seen = self.seen.wrapping_add(1);
        }
        all
    }

    /// It did this one. Whether it rings.
    fn does(&mut self, orders: &Memory, answers: &Memory, first: u16, bytes: u32) -> bool {
        let at = 4 + usize::from(self.used % self.size) * 8;
        answers.put(at, &u32::from(first).to_le_bytes());
        answers.put(at + 4, &bytes.to_le_bytes());
        let before = self.used;
        self.used = before.wrapping_add(1);
        answers.put(2, &self.used.to_le_bytes());
        if self.events {
            // `vring_need_event` of the text.
            let event = orders.short(OFFERS + 4 + 2 * usize::from(self.size));
            let past = self.used.wrapping_sub(event).wrapping_sub(1);
            past < self.used.wrapping_sub(before)
        } else {
            orders.short(OFFERS) & 1 == 0
        }
    }
}

fn begin(events: bool) -> (Small, Device, Memory, Memory) {
    let ring = Small::new(16, events).unwrap();
    let device = Device {
        size: 16,
        events,
        seen: 0,
        used: 0,
    };
    (ring, device, Memory::new(), Memory::new())
}

fn parts(n: u64) -> [Part; 2] {
    let part = |at, bytes, writes| Part { at, bytes, writes };
    [
        part(0x1_0000_0000 + n * 64, 12, false),
        part(0xffff_0000_0000 + n * 2048, 100 + n as u32, true),
    ]
}

const ORDER: fn() = || {};

#[test]
fn as_many_are_under_way_as_there_are_places() {
    for events in [false, true] {
        let (mut ring, mut device, orders, answers) = begin(events);
        assert_eq!((ring.places(), ring.next()), (8, Some(0)));
        let (mut under_way, mut all) = (VecDeque::new(), 0u32);
        // More than the counts have numbers, and with every count at the
        // first entry.
        for round in 0..30_000u64 {
            let mut offered = Vec::new();
            for n in 0..1 + round % 8 {
                let Some(next) = ring.next() else { break };
                let parts = parts(round * 8 + n);
                assert_eq!(ring.offer(&orders, &parts), Some(next));
                offered.push((next * 2, parts.to_vec()));
            }
            // It sees none of them before it is told, and then all.
            assert_eq!(device.sees(&orders), []);
            assert_eq!(ring.tells(&orders, &ORDER), Some(!offered.is_empty()));
            assert_eq!(device.sees(&orders), offered);
            under_way.extend(offered.iter().map(|(first, _)| *first));
            assert_eq!(ring.under_way() as usize, under_way.len());
            // It does them in an order of its own.
            let does = 1 + (round % 8) as usize;
            for n in 0..does.min(under_way.len()) {
                let which = (round as usize * 3 + n) % under_way.len();
                let first = under_way.remove(which).unwrap();
                all += 1;
                let bytes = round as u32 + n as u32;
                device.does(&orders, &answers, first, bytes);
                let place = first / 2;
                assert!(ring.has(place.into()));
                let done = ring.done(&answers, &ORDER);
                assert_eq!(done, Ok(Some(Done { place, bytes })));
                assert!(!ring.has(place.into()));
            }
            assert_eq!(ring.done(&answers, &ORDER), Ok(None));
        }
        assert!(all > 65_536, "the counts never began anew");
    }
}

#[test]
fn there_are_no_more_places_than_entries_and_no_more_parts_than_a_place_has() {
    let (mut ring, _, orders, _) = begin(false);
    let all = parts(0);
    assert_eq!(ring.offer(&orders, &[]), None);
    assert_eq!(ring.offer(&orders, &[all[0]; 3]), None);
    for place in 0..8 {
        assert_eq!(ring.offer(&orders, &all), Some(place));
    }
    assert_eq!((ring.next(), ring.offer(&orders, &all)), (None, None));
    // A device with a smaller queue, one with a larger, and one whose
    // queue has no room for a place.
    let sizes = [1, 2, 7, 64].map(|most| Small::new(most, false).map(|ring| ring.size()));
    assert_eq!(sizes, [None, Some(2), Some(4), Some(16)]);
    assert!(Small::new(0, false).is_none());
    let most = Ring::<256, 1>::new(256, true).unwrap();
    assert_eq!(most.places(), 128);
}

#[test]
fn it_rings_for_the_next_when_it_is_listened_for_and_else_for_none() {
    for events in [false, true] {
        let (mut ring, mut device, orders, answers) = begin(events);
        let mut one = |listens: Option<bool>| {
            ring.offer(&orders, &parts(1)).unwrap();
            ring.tells(&orders, &ORDER).unwrap();
            if let Some(wanted) = listens {
                ring.listens(&orders, &ORDER, wanted).unwrap();
            }
            let first = device.sees(&orders)[0].0;
            let rang = device.does(&orders, &answers, first, 0);
            ring.done(&answers, &ORDER).unwrap().unwrap();
            rang
        };
        // Past the end of the counts as well.
        for _ in 0..22_000 {
            assert!(one(Some(true)));
            assert!(!one(Some(false)));
            // Telling it of more changes nothing of that.
            assert!(!one(None));
        }
    }
}

#[test]
fn what_is_done_must_be_under_way() {
    let refused = |changes: &dyn Fn(&mut Device, &Memory, &Memory)| {
        let (mut ring, mut device, orders, answers) = begin(false);
        for n in 0..3 {
            ring.offer(&orders, &parts(n)).unwrap();
        }
        ring.tells(&orders, &ORDER).unwrap();
        changes(&mut device, &orders, &answers);
        loop {
            match ring.done(&answers, &ORDER) {
                Ok(None) => return false,
                Ok(Some(_)) => {}
                Err(Broken) => return true,
            }
        }
    };
    let does = |all: &'static [u16]| {
        move |device: &mut Device, orders: &Memory, answers: &Memory| {
            for first in all {
                device.does(orders, answers, *first, 0);
            }
        }
    };
    assert!(!refused(&does(&[4, 0, 2])));
    // One twice, one that was not offered, a second entry, one beyond the
    // queue, and more than there are.
    for all in [&[2, 2][..], &[6], &[1], &[16], &[0, 2, 4, 6]] {
        let all: &'static [u16] = all.to_vec().leak();
        assert!(refused(&does(all)), "{all:?}");
    }
    // Numbers with more than sixteen bits, whose lower ones are right.
    for which in [0x1_0000u32, 0x100, u32::MAX] {
        assert!(refused(&|_, _, answers| {
            answers.put(4, &which.to_le_bytes());
            answers.put(2, &1u16.to_le_bytes());
        }));
    }
    // A count that went back.
    assert!(refused(
        &|_, _, answers| answers.put(2, &u16::MAX.to_le_bytes())
    ));
}
