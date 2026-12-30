//! What a group has, over the small kernel.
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
use std::vec;
use std::vec::Vec;

const GROUP: u16 = 9;
const BITS: u8 = 8;
/// The slots of the memory, the CNode and the two controls.
const FIXED: [(u32, ObjectType, u8); 4] = [
    (1, ObjectType::Untyped, 21),
    (2, ObjectType::CNode, BITS),
    (3, ObjectType::IommuControl, 0),
    (4, ObjectType::IrqControl, 0),
];

struct Bench {
    small: Small,
    memory: Untypeds,
    inside: Slots<4>,
    groups: Vec<Option<Group>>,
    bells: Vec<Option<Bell>>,
}

impl Bench {
    fn new() -> Bench {
        let small = Small::new(3);
        small.root.set(CLIENTS);
        for (index, kind, bits) in FIXED {
            let id = small.fresh(object(kind, bits, 0, None));
            small.hang(place(CLIENTS, index), id, 0, true, None);
        }
        Bench {
            small,
            memory: Untypeds::of(Cap::at(SlotAddr::root(1)), 21),
            inside: Slots::of_cnode(2, BITS).unwrap(),
            groups: vec![None; 2],
            bells: vec![None; 4],
        }
    }

    fn does<T>(
        &mut self,
        does: impl FnOnce(&mut Groups<'_>, &mut With<'_, '_, Small, 1, 4>) -> T,
    ) -> T {
        let mut groups = Groups {
            groups: &mut self.groups,
            bells: &mut self.bells,
        };
        let mut with = With {
            k: Kernel::new(&self.small),
            memory: &self.memory,
            cnode: Cap::at(SlotAddr::root(2)),
            inside: &mut self.inside,
            iommu: Cap::at(SlotAddr::root(3)),
            irq: Cap::at(SlotAddr::root(4)),
        };
        does(&mut groups, &mut with)
    }

    fn count(&self, kind: ObjectType) -> usize {
        let objects = self.small.objects.borrow();
        objects.values().filter(|o| o.kind == kind).count()
    }

    /// Whether the group's device is behind a domain, and somebody hears
    /// what it is refused.
    fn is_whole(&self) -> bool {
        let objects = self.small.objects.borrow();
        let device = objects.iter().find(|(_, o)| o.kind == ObjectType::Device);
        let (id, device) = device.unwrap();
        let hears = objects.values().any(|o| {
            let d = &o.device;
            d.of == Some(*id) && d.number == REFUSALS && d.rings.is_some()
        });
        device.device.domain.is_some() && hears
    }

    /// Nothing is left but a block for each row.
    fn is_empty(&self) {
        for kind in [
            ObjectType::Device,
            ObjectType::DmaDomain,
            ObjectType::IrqHandler,
            ObjectType::Notification,
        ] {
            assert_eq!(self.count(kind), 0, "{kind:?}");
        }
        let blocks = self.groups.iter().flatten().count() as u32;
        assert_eq!(self.inside.free(), (1 << BITS) - 1 - blocks);
        assert!(self.bells.iter().all(Option::is_none));
    }
}

#[test]
fn a_group_has_its_domain_and_a_handler_at_most_once() {
    let mut b = Bench::new();
    b.is_empty();
    assert_eq!(b.does(|g, w| g.strays(w, GROUP)), None);
    let bell = b.does(|g, w| g.handler(w, GROUP, 0)).unwrap();
    // One with interrupts alone has no domain to ask of.
    assert_eq!(b.does(|g, w| g.strays(w, GROUP)), None);
    let domain = b.does(|g, w| g.domain(w, GROUP)).unwrap();
    assert!(b.is_whole());
    for _ in 0..2 {
        assert_eq!(b.does(|g, w| g.domain(w, GROUP)), Some(domain));
        assert_eq!(b.does(|g, w| g.handler(w, GROUP, 0)), Some(bell));
    }
    // One for refusals, and one that was asked for.
    assert_eq!(b.count(ObjectType::IrqHandler), 2);
    // All that one group can have fits.
    b.bells = vec![None; 16];
    b.does(|g, w| g.silence(w, GROUP)).unwrap();
    for n in 0..16 {
        assert!(b.does(|g, w| g.handler(w, GROUP, n)).is_some(), "{n}");
    }
    assert!(b.does(|g, w| g.domain(w, GROUP)).is_some());
}

#[test]
fn what_a_group_was_refused_is_heard_again_and_again() {
    let mut b = Bench::new();
    b.does(|g, w| g.domain(w, GROUP)).unwrap();
    for round in 1..4u64 {
        // Three are noted until somebody asks.
        for n in 0..5 {
            b.small.stray(GROUP.into(), round << 16 | n);
        }
        let strays = b.does(|g, w| g.strays(w, GROUP)).unwrap();
        let address = round << 16 | 2;
        assert_eq!((strays.count, strays.address, strays.how), (3, address, 0));
        let none = b.does(|g, w| g.strays(w, GROUP)).unwrap();
        assert_eq!((none.count, none.address), (0, 0));
    }
    // It says so when it may not hear of the next.
    b.small.fails.set(Some((1, Status::NoRights)));
    let strays = b.does(|g, w| g.strays(w, GROUP)).unwrap();
    assert_eq!(strays.how, LOST);
}

#[test]
fn what_fails_half_way_goes_on_at_the_next_call() {
    let run = |b: &mut Bench, fails: Option<u32>| {
        b.small.traps.set(0);
        b.small.fails.set(fails.map(|n| (n, Status::NoRights)));
        let mut lost = 0;
        let mut until = |does: &mut dyn FnMut() -> bool| {
            while !does() {
                lost += 1;
                assert!(lost < 2, "it never comes, {fails:?}");
            }
        };
        until(&mut || b.does(|g, w| g.handler(w, GROUP, 1)).is_some());
        until(&mut || b.does(|g, w| g.domain(w, GROUP)).is_some());
        until(&mut || b.does(|g, w| g.handler(w, GROUP, 0)).is_some());
        assert!(b.is_whole(), "{fails:?}");
        assert_eq!(b.count(ObjectType::IrqHandler), 3);
        until(&mut || b.does(|g, w| g.silence(w, GROUP)).is_some());
        assert_eq!(b.does(|g, w| g.silence(w, GROUP)), Some(()));
        b.is_empty();
        assert_eq!(lost, u32::from(fails.is_some()), "{fails:?}");
        b.small.traps.get()
    };
    let traps = run(&mut Bench::new(), None);
    assert!(traps > 10);
    for n in 0..traps {
        let mut b = Bench::new();
        run(&mut b, Some(n));
        // The next one finds all it needs.
        run(&mut b, None);
    }
}

#[test]
fn a_call_whose_answer_is_lost_was_made() {
    // The two that can't be made twice: it had been done, and whoever
    // asked did not hear it.
    let mut b = Bench::new();
    b.does(|g, w| g.domain(w, GROUP)).unwrap();
    b.groups[0].as_mut().unwrap().reaches = false;
    assert!(b.does(|g, w| g.domain(w, GROUP)).is_some());
    assert!(b.is_whole());
}

#[test]
fn it_goes_on_while_the_kernel_puts_things_off() {
    let mut b = Bench::new();
    b.small.trouble.set(16);
    for round in 0..200u16 {
        let group = round % 3;
        b.does(|g, w| g.handler(w, group, 3)).unwrap();
        b.does(|g, w| g.domain(w, group)).unwrap();
        b.does(|g, w| g.silence(w, group)).unwrap();
        b.is_empty();
    }
    // Two have something at a time, and no third.
    for (group, has) in [(0, true), (1, true), (2, false)] {
        assert_eq!(b.does(|g, w| g.domain(w, group)).is_some(), has);
    }
}
