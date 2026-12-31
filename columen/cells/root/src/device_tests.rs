//! The device box over the small kernel, with a loader that is played.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]

use crate::devices::DeviceBox;
use crate::supervisor::ASKER;
use columen_abi::boot::{
    Config, Contents as BootContents, Device, Function, Group, Header, Identity, Info,
};
use columen_abi::{buffer as at, Error as Status, MessageInfo, Method, ObjectType, SlotAddr};
use columen_devices::contents::{
    Contents, CONTENTS, FRESH, IOMMU, IRQ, MOST_FUNCTIONS, PAGES_BITS, RANGES,
};
use columen_loader::calls::{ABOVE, DONE, OPEN, REFUSED};
use columen_loader::client::Asker;
use columen_rt::buffer::{Buffer, WORDS as BUFFER_WORDS};
use columen_rt::cap::{Cap, Endpoint, Frame, Kernel};
use columen_rt::memory::Untypeds;
use columen_rt::record::Given;
use columen_rt::slots::Slots;
use columen_rt::window::Fill;
use columen_rt::{Error, Registers};
use columen_small::*;
use core::sync::atomic::{AtomicU64, Ordering};
use std::boxed::Box;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::vec::Vec;
use std::{assert, assert_eq, vec};

/// The slots of the root task's CNode, which is [`CLIENTS`].
const HERE: u32 = 1;
const MEMORY: u32 = 2;
const IOMMU_AT: u32 = 3;
const IRQ_AT: u32 = 4;
const TO_LOADER: u32 = 5;
const INDEX: u32 = 6;
const HAND: u32 = 7;
const LOADERS: u32 = 8;
/// Of the ranges: one of configuration space, two of registers, and one
/// that is no device's of the PCI.
const RANGES_AT: [u32; 4] = [30, 31, 32, 33];

/// The cell that is to have it, and where.
const CELL: u64 = 3;
const ACCOUNT: u64 = 77;
const INTO: u32 = 9;
/// How its group sends its interrupts.
const SENDS: Group = Group {
    number: 2,
    entries: 64,
    lines: 0,
    first: 128,
    address: 0x0802_0040,
};
const FILE: [u8; 32] = [7; 32];

fn leak<T>(t: T) -> &'static mut T {
    Box::leak(Box::new(t))
}

fn words(functions: usize) -> Vec<u64> {
    let pci = |bar| Identity::Pci {
        segment: 0,
        bus: 0,
        device: 4,
        function: 0,
        bar,
    };
    let range = |n: usize, of| Device {
        base: (n as u64) << 32,
        bits: 20,
        slot: RANGES_AT[n],
        of,
    };
    let one = Function {
        segment: 0,
        number: 4 << 3,
        group: Some(2),
    };
    let functions = vec![one; functions];
    let contents = BootContents {
        header: Header {
            root_slot_bits: 14,
            boot_core: 0,
            free_first: FIRST_FREE,
            free_end: END_FREE,
            time_hz: 0,
            lost: 0,
        },
        memory: &[],
        devices: &[
            range(1, pci(0)),
            range(3, Identity::Platform),
            range(2, pci(2)),
        ],
        config: &[Config {
            base: 0,
            bits: 20,
            slot: RANGES_AT[0],
            segment: 0,
            first: 0,
        }],
        processors: &[],
        taken: &[],
        objects: &[],
        firmware: &[],
        functions: &functions,
        groups: &[SENDS],
    };
    let mut words = vec![0u64; contents.words().unwrap() as usize];
    contents
        .write(|at, word| {
            words[at as usize] = word;
            Some(())
        })
        .unwrap();
    words
}

/// Makes the frame, and keeps what is to be in it.
struct Keeps<'a>(&'a Small, &'a RefCell<Vec<u8>>);

impl Fill for Keeps<'_> {
    fn frame<const N: usize, const S: usize>(
        &mut self,
        memory: &Untypeds<N>,
        slots: &mut Slots<S>,
        bits: u8,
        bytes: &[u8],
    ) -> Result<Cap<Frame>, Error> {
        assert_eq!(bits, PAGES_BITS);
        self.1.borrow_mut().extend_from_slice(bytes);
        memory.make(&Kernel::new(self.0), slots, bits)
    }
}

struct Bench {
    small: &'static Small,
    k: Kernel<'static, Small>,
    pages: Vec<u8>,
    device_box: DeviceBox,
    /// The CNode of the cell, and the box's.
    cell: Id,
    inside: Id,
    space: Id,
    /// What the loader says next, if not that all is well.
    says: &'static Cell<Option<(Option<Status>, u16)>>,
}

impl Bench {
    fn new() -> Bench {
        Bench::with(1)
    }

    /// A machine with so many functions.
    fn with(functions: usize) -> Bench {
        let small: &'static Small = leak(Small::new(5));
        small.root.set(CLIENTS);
        let here = |n| place(CLIENTS, n);
        small.hang(here(HERE), CLIENTS, 0, true, None);
        let fresh = |kind, bits, base| small.fresh(object(kind, bits, base, None));
        let objects = [
            (MEMORY, ObjectType::Untyped, 22),
            (IOMMU_AT, ObjectType::IommuControl, 0),
            (IRQ_AT, ObjectType::IrqControl, 0),
        ];
        for (slot, kind, bits) in objects {
            small.hang(here(slot), fresh(kind, bits, 1 << 40), 0, true, None);
        }
        for (n, slot) in (0u64..).zip(RANGES_AT) {
            let range = fresh(ObjectType::Untyped, 20, n << 32);
            small.hang(here(slot), range, 0, true, None);
        }
        let to_loader = fresh(ObjectType::Endpoint, 0, 0);
        small.hang(here(TO_LOADER), to_loader, ABOVE, false, None);
        let cell = fresh(ObjectType::CNode, 5, 0);
        // As the loader has one.
        small.hang(here(LOADERS), cell, 0, true, None);
        let space = fresh(ObjectType::AddressSpace, 0, 0);
        small.hang(place(cell, HERE), space, 0, true, None);

        let buffer: &'static [AtomicU64; BUFFER_WORDS] =
            leak([const { AtomicU64::new(0) }; BUFFER_WORDS]);
        let k = Kernel::new(small).with(Buffer::over(buffer));
        let words = words(functions);
        let info = Info::read(&words).unwrap();
        let kept = RefCell::default();
        let root = |n| SlotAddr::root(n);
        let memory: Untypeds<1> = Untypeds::of(Cap::at(root(MEMORY)), 22);
        let mut device_box = DeviceBox::pack(
            &k,
            (
                Cap::at(root(HERE)),
                Cap::at(root(IOMMU_AT)),
                Cap::at(root(IRQ_AT)),
            ),
            (&info, 4321),
            (INDEX, HAND),
            (&memory, &mut Keeps(small, &kept)),
        )
        .unwrap();
        let inside = small.cap(here(INDEX)).unwrap().object;
        let to: Cap<Endpoint> = Cap::at(root(TO_LOADER));
        device_box.loader = Some(Asker(to));
        device_box.file = Some(FILE);
        let says: &'static Cell<Option<(Option<Status>, u16)>> = leak(Cell::new(None));
        *small.server.borrow_mut() = Some(Box::new(move |g, badge, r| {
            opens(g, badge, r, buffer, (cell, inside), says.take());
        }));
        Bench {
            small,
            k,
            pages: kept.into_inner(),
            device_box,
            cell,
            inside,
            space,
            says,
        }
    }

    fn within(&self, cnode: Id) -> BTreeMap<u32, Capability> {
        let caps = self.small.caps.borrow();
        let within = caps.range(place(cnode, 0)..place(cnode + 1, 0));
        within.map(|(p, c)| (p.index, c.clone())).collect()
    }

    fn give(&mut self, cell: u64, account: u64) -> Result<(), Error> {
        self.device_box.give(&self.k, (cell, account), 1 << 40)
    }

    /// The cell that has the box makes something of each thing in it.
    fn uses(&self) {
        let g = self.small;
        let inside = |n| place(self.inside, n);
        // It maps the pages by the box's own capability.
        let frame = g.cap(inside(CONTENTS)).unwrap().object;
        let mapped = (self.space, 0x7000_0000);
        g.caps
            .borrow_mut()
            .get_mut(&inside(CONTENTS))
            .unwrap()
            .mapped = Some(mapped);
        let mut objects = g.objects.borrow_mut();
        let frame = objects.get_mut(&frame).unwrap();
        frame
            .mappings
            .push((self.space, 0x7000_0000, columen_abi::Access::Read));
        drop(objects);
        for (n, slot) in (10..).zip([IOMMU, IRQ, FRESH, RANGES, RANGES + 1, RANGES + 2]) {
            // What says that nobody had it, is there once.
            if slot == FRESH && !self.within(self.inside).contains_key(&FRESH) {
                continue;
            }
            let thing = g.cap(inside(slot)).unwrap().object;
            g.hang(place(self.cell, n), thing, 0, false, Some(inside(slot)));
            // And one step further.
            g.hang(
                place(self.cell, n + 10),
                thing,
                0,
                false,
                Some(place(self.cell, n)),
            );
        }
    }

    /// Nobody has anything of it, and it is as it was.
    fn is_whole(&self) {
        let theirs = self.within(self.cell);
        assert_eq!(theirs.keys().copied().collect::<Vec<_>>(), [HERE]);
        assert!(!self.within(CLIENTS).contains_key(&HAND), "a way is left");
        let inside = self.within(self.inside);
        let things = if self.device_box.too_many { 1 } else { 6 };
        let fresh = usize::from(inside.contains_key(&FRESH));
        assert_eq!(inside.len(), things + fresh);
        assert!(inside.values().all(|c| c.owner && c.mapped.is_none()));
    }

    fn has_it(&self) -> bool {
        let cap = self.within(self.cell).get(&INTO).cloned();
        cap.is_some_and(|c| c.object == self.inside && !c.owner)
    }
}

/// The loader: who asks for that very cell and file gets a way into it.
fn opens(
    g: &Small,
    badge: u64,
    r: &mut Registers,
    buffer: &[AtomicU64; BUFFER_WORDS],
    (cell, inside): (Id, Id),
    says: Option<(Option<Status>, u16)>,
) {
    let word = |n: u16| buffer[usize::from(n)].load(Ordering::Relaxed);
    let info = MessageInfo::from_raw(r.info).unwrap();
    assert_eq!((badge, info.label(), info.words()), (ABOVE, OPEN, 8));
    let caps = g.caps.borrow();
    let out = caps.iter().filter(|(_, c)| c.object == inside).count();
    drop(caps);
    assert_eq!(out, 1, "somebody has it still");
    let file = u64::from_le_bytes([7; 8]);
    let hash = [r.words[4], r.words[5], word(0), word(1)];
    let asked = [r.words[0], r.words[1], r.words[2], r.words[3]];
    let is = asked == [ASKER, CELL, ACCOUNT, Given::DeviceBox.raw().into()];
    if !is || hash != [file; 4] {
        return Small::answer(r, None, REFUSED, &[], 0);
    }
    let into = g.resolve(word(at::TAKEN)).unwrap();
    match says {
        Some((None, label)) => Small::answer(r, None, label, &[], 0),
        // The answer comes too late, or does not come.
        Some((status, late)) => {
            if late != 0 {
                g.hang(into, cell, 0, false, None);
            }
            Small::answer(r, status, 0, &[], 0);
        }
        None => {
            g.hang(into, cell, 0, false, None);
            Small::answer(r, None, DONE, &[INTO.into()], 1);
        }
    }
}

#[test]
fn the_box_has_what_its_pages_say() {
    let b = Bench::new();
    let words: Vec<u64> = b
        .pages
        .chunks(8)
        .map(|w| u64::from_le_bytes(w.try_into().unwrap()))
        .collect();
    let contents = Contents::read(|n| words.get(n).copied().unwrap_or(0)).unwrap();
    let inside = b.within(b.inside);
    let g = b.small;
    let object_of = |slot: u32| g.cap(place(CLIENTS, slot)).unwrap().object;
    let range = |n: usize| object_of(RANGES_AT[n]);
    let configs: Vec<Config> = contents.configs().collect();
    let [config] = configs[..] else { panic!() };
    assert_eq!(inside[&config.slot].object, range(0));
    let devices: Vec<Device> = contents.devices().collect();
    assert_eq!(devices.len(), 2);
    for device in devices {
        let n = (device.base >> 32) as usize;
        assert_eq!(inside[&device.slot].object, range(n));
    }
    // Nothing of what is no device's.
    assert!(inside.values().all(|c| c.object != range(3)));
    assert_eq!(inside[&IOMMU].object, object_of(IOMMU_AT));
    assert_eq!(inside[&IRQ].object, object_of(IRQ_AT));
    let pages = &g.objects.borrow()[&inside[&CONTENTS].object];
    assert!(pages.sealed);
    assert_eq!((contents.functions().count(), contents.hz()), (1, 4321));
    assert_eq!(contents.groups().collect::<Vec<_>>(), [SENDS]);
    b.is_whole();
}

#[test]
fn of_more_than_there_is_room_for_nothing_is_in_it() {
    assert!(!Bench::new().device_box.too_many);
    let mut b = Bench::with(MOST_FUNCTIONS + 1);
    assert!(b.device_box.too_many);
    let inside: Vec<u32> = b.within(b.inside).into_keys().collect();
    assert_eq!(inside, [CONTENTS]);
    // Whoever manages still gets it, and reads why.
    b.give(CELL, ACCOUNT).unwrap();
    assert!(b.has_it());
    b.device_box.take(&b.k).unwrap();
    b.is_whole();
}

#[test]
fn it_goes_to_that_cell_and_comes_back_whole() {
    let mut b = Bench::new();
    // Nothing was given: nothing to take.
    b.device_box.take(&b.k).unwrap();
    let is_fresh = |b: &Bench| b.within(b.inside).contains_key(&FRESH);
    for n in 0..3 {
        // It is the first that has it, and none after that.
        assert_eq!(is_fresh(&b), n == 0);
        b.give(CELL, ACCOUNT).unwrap();
        assert_eq!(is_fresh(&b), n == 0);
        assert!(b.has_it());
        b.uses();
        // Asked again it is given anew, and what was made is gone.
        b.give(CELL, ACCOUNT).unwrap();
        assert!(b.has_it());
        assert_eq!(b.within(b.cell).len(), 2);
        b.uses();
        b.device_box.take(&b.k).unwrap();
        b.is_whole();
    }
}

#[test]
fn it_goes_to_nobody_else() {
    let mut b = Bench::new();
    let refused = Err(Error::BadAnswer(REFUSED.into()));
    for (cell, account) in [(CELL, ACCOUNT + 1), (CELL + 1, ACCOUNT), (0, 0)] {
        b.give(CELL, ACCOUNT).unwrap();
        assert_eq!(b.give(cell, account), refused);
        // Nor does the one before it keep it.
        b.is_whole();
    }
    b.device_box.file = Some([8; 32]);
    assert_eq!(b.give(CELL, ACCOUNT), refused);
    b.device_box.file = None;
    assert_eq!(b.give(CELL, ACCOUNT), refused);
    b.device_box.file = Some(FILE);
    b.device_box.loader = None;
    assert_eq!(b.give(CELL, ACCOUNT), refused);
    b.is_whole();
}

#[test]
fn a_way_into_the_cell_never_stays() {
    let mut b = Bench::new();
    for says in [
        (None, REFUSED),
        (None, 99),
        (Some(Status::TimedOut), 0),
        (Some(Status::TimedOut), 1),
    ] {
        b.says.set(Some(says));
        assert!(b.give(CELL, ACCOUNT).is_err());
        b.is_whole();
        b.give(CELL, ACCOUNT).unwrap();
        assert!(!b.within(CLIENTS).contains_key(&HAND));
        b.device_box.take(&b.k).unwrap();
        b.is_whole();
    }
}

/// Each trap fails once, in a way that stays and in one that does not.
#[test]
fn whatever_fails_it_is_whole_once_it_is_taken_back() {
    for status in [Status::NoMemory, Status::Preempted] {
        let mut failed = 0;
        for n in 0.. {
            let mut b = Bench::new();
            b.give(CELL, ACCOUNT).unwrap();
            b.uses();
            b.small.fails.set(Some((n, status)));
            b.small.failed.set(None);
            let given = b.give(CELL, ACCOUNT);
            let taken = b.device_box.take(&b.k);
            let was = b.small.failed.get().is_some();
            b.small.fails.set(None);
            if was && status == Status::NoMemory {
                assert!(given.is_err() || taken.is_err(), "nobody was told");
            } else {
                // A copy is not a call that is made again.
                let copy = b.small.failed.get() == Some(Method::CNodeCopy);
                assert_eq!((given.is_err(), taken), (copy, Ok(())));
            }
            b.device_box.take(&b.k).unwrap();
            // What is left in the hand goes before the next is given.
            b.give(CELL, ACCOUNT).unwrap();
            assert!(b.has_it());
            b.device_box.take(&b.k).unwrap();
            b.is_whole();
            if !was {
                break;
            }
            failed += 1;
        }
        assert!(failed > 15, "{failed}");
    }
}
