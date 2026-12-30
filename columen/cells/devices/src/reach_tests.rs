//! What a device reaches, over the small kernel.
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
use columen_abi::ObjectType;
use columen_small::{object, place, Small, CLIENTS};
use std::collections::BTreeMap;
use std::vec::Vec;

struct Bench {
    small: Small,
    memory: Untypeds,
}

const DOMAIN: u32 = 2;
const CNODE: u32 = 3;

impl Bench {
    fn new() -> Bench {
        let small = Small::new(5);
        small.root.set(CLIENTS);
        let mut domain = object(ObjectType::DmaDomain, 0, 0, None);
        domain.tables.insert((1, 0), 0);
        for (index, new) in [
            (1, object(ObjectType::Untyped, 21, 0, None)),
            (DOMAIN, domain),
            (CNODE, object(ObjectType::CNode, SLOT_BITS, 0, None)),
        ] {
            let id = small.fresh(new);
            small.hang(place(CLIENTS, index), id, 0, true, None);
        }
        Bench {
            small,
            memory: Untypeds::of(Cap::at(SlotAddr::root(1)), 21),
        }
    }

    fn reach(&self) -> Result<Reach, Error> {
        let at = SlotAddr::root;
        Reach::inside(Cap::at(at(CNODE)), Cap::at(at(DOMAIN)))
    }

    /// Where the device reaches which frame.
    fn pages(&self) -> BTreeMap<u64, usize> {
        let caps = self.small.caps.borrow();
        let id = caps[&place(CLIENTS, DOMAIN)].object;
        self.small.objects.borrow()[&id].pages.clone()
    }

    /// The frame that is at this slot, and how it is mapped.
    fn frame(&self, at: SlotAddr) -> (usize, Vec<Access>) {
        let at = self.small.resolve(at.raw()).unwrap();
        let id = self.small.cap(at).unwrap().object;
        let objects = self.small.objects.borrow();
        let how = objects[&id].mappings.iter().map(|m| m.2);
        (id, how.collect())
    }
}

/// What the driver has of a buffer here: the slot of its frame.
type Ours = Buffer<SlotAddr>;

fn buffer(b: &Bench, reach: &mut Reach, of: (u8, Access)) -> Result<Ours, Error> {
    let k = Kernel::new(&b.small);
    reach.made(&k, &b.memory, of, |frame| Ok(frame.slot()))
}

#[test]
fn a_buffer_is_one_frame_at_two_places() {
    let b = Bench::new();
    let mut reach = b.reach().unwrap();
    let mut known = BTreeMap::new();
    let mut end = FIRST;
    for (bits, access) in [
        (12, Access::Write),
        (14, Access::Read),
        (12, Access::Read),
        (16, Access::Write),
    ] {
        let one = buffer(&b, &mut reach, (bits, access)).unwrap();
        assert!(one.at >= end && one.at.is_multiple_of(1 << bits));
        end = one.at + (1 << bits);
        let (frame, how) = b.frame(one.mapped);
        assert_eq!(how, [access]);
        known.insert(one.at, frame);
        assert_eq!(b.pages(), known);
    }
    // Hidden, it is there no more, and its place is nobody's.
    let one = buffer(&b, &mut reach, (12, Access::Write)).unwrap();
    let k = Kernel::new(&b.small);
    assert_eq!(reach.hide(&k, &one), Ok(()));
    assert_eq!(b.pages(), known);
    let twice = Err(Error::Kernel(Status::NotMapped));
    assert_eq!(reach.hide(&k, &one), twice);
    let next = buffer(&b, &mut reach, (12, Access::Write)).unwrap();
    assert!(next.at > one.at);
    for of in [(12, Access::Exec), (11, Access::Read), (64, Access::Read)] {
        let bad = Error::Kernel(Status::BadArgument);
        assert_eq!(buffer(&b, &mut reach, of).err(), Some(bad));
    }
}

#[test]
fn what_fails_half_way_the_device_does_not_reach() {
    let run = |fails: Option<u32>| {
        let b = Bench::new();
        let mut reach = b.reach().unwrap();
        let first = buffer(&b, &mut reach, (12, Access::Write)).unwrap();
        let mut known = BTreeMap::from([(first.at, b.frame(first.mapped).0)]);
        assert_eq!(b.pages(), known);
        // The next needs a table too.
        reach.next = 1 << 30;
        b.small.traps.set(0);
        b.small.fails.set(fails.map(|n| (n, Status::NoRights)));
        let mut wrong = 0;
        for _ in 0..3 {
            match buffer(&b, &mut reach, (12, Access::Write)) {
                Ok(one) => {
                    known.insert(one.at, b.frame(one.mapped).0);
                }
                Err(_) => wrong += 1,
            }
            assert_eq!(b.pages(), known, "{fails:?}");
        }
        assert_eq!(wrong, u32::from(fails.is_some()), "{fails:?}");
        b.small.traps.get()
    };
    for n in 0..run(None) {
        run(Some(n));
    }
    // The driver can't have it: nor has the device.
    let b = Bench::new();
    let mut reach = b.reach().unwrap();
    let k = Kernel::new(&b.small);
    let of = (12, Access::Write);
    let none = reach.made(&k, &b.memory, of, |_| Err::<(), _>(Error::NoSlot));
    assert!(none.is_err() && b.pages().is_empty());
}

#[test]
fn what_is_shared_with_a_client_is_there_beside_the_buffers() {
    let run = |fails: Option<u32>| {
        let b = Bench::new();
        let mut reach = b.reach().unwrap();
        let k = Kernel::new(&b.small);
        let first = buffer(&b, &mut reach, (12, Access::Read)).unwrap();
        // Somebody else's: a copy, which has no owner's right.
        let id = b.small.fresh(object(ObjectType::Frame, 16, 1 << 41, None));
        b.small.hang(place(CLIENTS, 9), id, 0, false, None);
        let with = Shared {
            frame: Cap::at(SlotAddr::root(9)),
            bits: 16,
        };
        let mut known = BTreeMap::from([(first.at, b.frame(first.mapped).0)]);
        b.small.traps.set(0);
        b.small.fails.set(fails.map(|n| (n, Status::NoRights)));
        let shared = reach.shared(&k, &b.memory, with);
        assert_eq!(shared.is_err(), fails.is_some());
        if let Ok(at) = shared {
            assert!(at.is_multiple_of(1 << 16) && at > first.at);
            known.insert(at, id);
            let (_, how) = b.frame(with.frame.slot());
            assert_eq!(how, [Access::Write]);
        }
        assert_eq!(b.pages(), known);
        let traps = b.small.traps.get();
        b.small.fails.set(None);
        // And nothing else is ever at its place.
        let next = buffer(&b, &mut reach, (12, Access::Write)).unwrap();
        let end = shared.map_or(first.at + 4096, |at| at + (1 << 16));
        assert!(next.at >= end);
        for bits in [0, 11, 64, 255] {
            let bad = Err(Error::Kernel(Status::BadArgument));
            assert_eq!(reach.shared(&k, &b.memory, Shared { bits, ..with }), bad);
        }
        traps
    };
    let all = run(None);
    assert!(all > 1);
    for n in 0..all {
        run(Some(n));
    }
}

#[test]
fn at_the_end_there_is_no_other_buffer() {
    let b = Bench::new();
    let mut reach = b.reach().unwrap();
    // The last place there is, and no place twice.
    reach.next = END - 4096;
    let last = buffer(&b, &mut reach, (12, Access::Write)).unwrap();
    assert_eq!(last.at, END - 4096);
    let full = Some(Error::Kernel(Status::NoMemory));
    for bits in [12, 20, 63] {
        assert_eq!(buffer(&b, &mut reach, (bits, Access::Read)).err(), full);
    }
    assert_eq!(b.pages().len(), 1);
    // Nor when the slots are used up, or the memory.
    for bits in [12, 17] {
        let b = Bench::new();
        let mut reach = b.reach().unwrap();
        let mut known = BTreeMap::new();
        let end = (0..200).find_map(|_| match buffer(&b, &mut reach, (bits, Access::Read)) {
            Ok(one) => {
                known.insert(one.at, b.frame(one.mapped).0);
                None
            }
            Err(end) => Some(end),
        });
        let is = if bits == 12 {
            Some(Error::NoSlot)
        } else {
            full
        };
        assert_eq!(end, is);
        assert!(known.len() > 10);
        assert_eq!(b.pages(), known);
        for _ in 0..3 {
            assert!(buffer(&b, &mut reach, (bits, Access::Read)).is_err());
        }
        assert_eq!(b.pages(), known);
    }
}
