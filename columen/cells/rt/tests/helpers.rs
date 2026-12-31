//! The slot account and the clock.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::arithmetic_side_effects,
    missing_docs
)]

use columen_abi::boot::{Contents, Header, Info, Memory};
use columen_abi::rate::Rate;
use columen_abi::{Access, Error, MessageInfo, Method, ObjectType, SlotAddr, Trap};
use columen_rt::cap::{self, Cap, Kernel};
use columen_rt::clock::{Clock, WORDS};
use columen_rt::memory::{Space, Untypeds};
use columen_rt::slots::Slots;
use columen_rt::{Gate, Registers};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

/// Boot information that says these slots of `2^bits` are free.
fn told(bits: u8, first: u32, end: u32, memory: &[Memory]) -> Vec<u64> {
    let contents = Contents {
        header: Header {
            root_slot_bits: bits,
            boot_core: 0,
            free_first: first,
            free_end: end,
            time_hz: 0,
            lost: 0,
        },
        memory,
        devices: &[],
        config: &[],
        processors: &[],
        taken: &[],
        objects: &[],
        firmware: &[],
        functions: &[],
        groups: &[],
    };
    let mut words = vec![0u64; usize::try_from(contents.words().unwrap()).unwrap()];
    contents
        .write(|at, word| {
            words[usize::try_from(at).unwrap()] = word;
            Some(())
        })
        .unwrap();
    words
}

fn slots_of(bits: u8, first: u32, end: u32) -> Option<Slots> {
    Slots::of_boot(&Info::read(&told(bits, first, end, &[])).unwrap())
}

#[test]
fn slots_are_handed_out_once_and_never_the_kernels() {
    assert!(slots_of(9, 0, 8).is_none());
    assert!(slots_of(9, 8, 8).is_none());
    assert!(slots_of(9, 9, 8).is_none());
    assert!(slots_of(9, 1, 513).is_none());
    assert!(slots_of(9, 1, 512).is_some());
    assert!(slots_of(8, 1, 257).is_none());
    assert!(slots_of(8, 1, 256).is_some());
    assert!(slots_of(15, 1, (1 << 14) + 1).is_none());
    assert!(Slots::<8>::of_cnode(u32::MAX, 4).is_none());
    // More than there is an account for is refused, not cut.
    assert!(Slots::<7>::of_cnode(3, 9).is_none());
    assert!(Slots::<8>::of_cnode(3, 9).is_some());
    assert!(Untypeds::<1>::of_boot(
        &Info::read(&told(9, 1, 9, &[block(12, 20), block(12, 21)])).unwrap()
    )
    .is_none());
    assert!(Slots::<512>::of_cnode(3, 15).is_none());
    assert!(Slots::<8>::of_cnode(3, 0).is_none());

    let mut slots = slots_of(9, 60, 70).unwrap();
    assert_eq!(slots.free(), 10);
    let mut seen = Vec::new();
    while let Some((index, address)) = slots.take() {
        assert_eq!(address, SlotAddr::root(index));
        assert!((60..70).contains(&index) && !seen.contains(&index));
        seen.push(index);
    }
    assert_eq!(seen.len(), 10);
    assert_eq!(slots.free(), 0);
    assert!(slots.take().is_none());
    // Given back, a slot is handed out again; one never handed out,
    // or outside the range, or given back twice, is not.
    assert!(slots.give_back(63));
    assert!(!slots.give_back(63));
    assert!(!slots.give_back(59));
    assert!(!slots.give_back(70));
    assert_eq!(slots.free(), 1);
    assert_eq!(slots.take().map(|(i, _)| i), Some(63));
    assert!(slots.take().is_none());

    // A second-level CNode's slots carry its place in the root CNode.
    let mut slots = Slots::<256>::of_cnode(12, 14).unwrap();
    assert_eq!(slots.free(), (1 << 14) - 1);
    assert_eq!(slots.take(), Some((1, SlotAddr::within(12, 1).unwrap())));
    let mut count = 1;
    while slots.take().is_some() {
        count += 1;
    }
    assert_eq!(count, (1 << 14) - 1);
}

/// A kernel of a few objects: each block of memory takes as many
/// objects as it has room for (counted by the test), an address space
/// has the tables it was given. It answers as the kernel does.
#[derive(Default)]
struct Small {
    /// How large a block is, where a test makes untyped objects.
    sizes: HashMap<u32, u64>,
    /// What is left of each block, by its slot's index.
    room: RefCell<HashMap<u32, u32>>,
    /// How often a `Retype` still says `Preempted` before it is made.
    zeroing: Cell<u32>,
    /// The tables installed: level and address.
    tables: RefCell<Vec<(u64, u64)>>,
    /// The mappings made.
    mapped: RefCell<Vec<u64>>,
    retypes: RefCell<Vec<(u32, u64, u64)>>,
    yields: Cell<u32>,
}

impl Gate for Small {
    fn enter(&self, r: &mut Registers) {
        let no = |e: Error| u64::from(e.raw());
        if r.trap == Trap::Yield.raw() {
            self.yields.set(self.yields.get() + 1);
            r.trap = 0;
            return;
        }
        assert_eq!(r.trap, Trap::Call.raw());
        let method = Method::from_raw(MessageInfo::from_raw(r.info).unwrap().label()).unwrap();
        let on = SlotAddr::from_raw(r.capability).index();
        r.trap = match method {
            Method::UntypedRetype => {
                self.retypes.borrow_mut().push((on, r.words[0], r.words[1]));
                let untyped = u64::from(ObjectType::Untyped.raw());
                if r.words[0] == untyped
                    && self.sizes.get(&on).is_some_and(|size| r.words[1] >= *size)
                {
                    r.trap = no(Error::BadArgument);
                    return;
                }
                let mut room = self.room.borrow_mut();
                let room = room.get_mut(&on).expect("a block");
                if *room == 0 {
                    no(Error::NoMemory)
                } else if self.zeroing.get() > 0 {
                    self.zeroing.set(self.zeroing.get() - 1);
                    no(Error::Preempted)
                } else {
                    *room -= 1;
                    0
                }
            }
            Method::AddressSpaceMapTable => {
                let (address, level) = (r.words[1], r.words[2]);
                let mut tables = self.tables.borrow_mut();
                let above = level == 1
                    || tables.iter().any(|(l, a)| {
                        *l == level - 1 && *a == address >> shift(level - 1) << shift(level - 1)
                    });
                if address != 0 && address % (1 << shift(level)) != 0 {
                    no(Error::BadArgument)
                } else if tables.contains(&(level, address)) {
                    no(Error::AlreadyMapped)
                } else if !above {
                    no(Error::NotConfigured)
                } else {
                    tables.push((level, address));
                    0
                }
            }
            Method::FrameMap => {
                let address = r.words[1] & !3;
                let last = (4, address >> 21 << 21);
                if self.tables.borrow().contains(&last) {
                    self.mapped.borrow_mut().push(address);
                    0
                } else {
                    no(Error::NotConfigured)
                }
            }
            other => panic!("{}", other.name()),
        };
    }
}

/// How many address bits one table of the level above `level + 1`
/// stands for: a table of level 2 for 2^39 bytes, 3 for 2^30, 4 for
/// 2^21; the top table for all.
fn shift(level: u64) -> u32 {
    match level {
        1 => 48,
        2 => 39,
        3 => 30,
        _ => 21,
    }
}

fn small(room: &[(u32, u32)]) -> Small {
    Small {
        room: RefCell::new(room.iter().copied().collect()),
        ..Small::default()
    }
}

fn block(bits: u8, slot: u32) -> Memory {
    Memory {
        base: 0,
        bits,
        slot,
    }
}

#[test]
fn memory_comes_from_the_smallest_block_that_has_it() {
    let words = told(9, 60, 70, &[block(21, 20), block(12, 21), block(16, 22)]);
    let info = Info::read(&words).unwrap();
    let memory = Untypeds::<64>::of_boot(&info).unwrap();
    let mut slots: Slots = Slots::of_boot(&info).unwrap();
    let gate = small(&[(20, 2), (21, 0), (22, 1)]);
    let k = Kernel::new(&gate);
    gate.zeroing.set(3);
    let made: Cap<cap::Endpoint> = memory.make(&k, &mut slots, 0).unwrap();
    assert_eq!(made.slot(), SlotAddr::root(60));
    let ep = u64::from(ObjectType::Endpoint.raw());
    // The smallest is full, the next zeroes three steps and has it.
    assert_eq!(
        *gate.retypes.borrow(),
        vec![
            (21, ep, 0),
            (22, ep, 0),
            (22, ep, 0),
            (22, ep, 0),
            (22, ep, 0)
        ]
    );
    let _: Cap<cap::Frame> = memory.make(&k, &mut slots, 12).unwrap();
    assert_eq!(gate.room.borrow()[&20], 1);
    let _: Cap<cap::Frame> = memory.make(&k, &mut slots, 12).unwrap();
    // Nothing has room: said, and the slot is free again.
    let free = slots.free();
    let none: Result<Cap<cap::Frame>, _> = memory.make(&k, &mut slots, 12);
    assert_eq!(none, Err(columen_rt::Error::Kernel(Error::NoMemory)));
    assert_eq!(slots.free(), free);
    // No slot: said, before any trap.
    while slots.take().is_some() {}
    let before = gate.retypes.borrow().len();
    let none: Result<Cap<cap::Frame>, _> = memory.make(&k, &mut slots, 12);
    assert_eq!(none, Err(columen_rt::Error::NoSlot));
    assert_eq!(gate.retypes.borrow().len(), before);
}

#[test]
fn an_untyped_object_comes_from_a_larger_one() {
    let words = told(9, 60, 70, &[block(12, 20), block(16, 21), block(17, 22)]);
    let info = Info::read(&words).unwrap();
    let memory = Untypeds::<64>::of_boot(&info).unwrap();
    let mut slots: Slots = Slots::of_boot(&info).unwrap();
    let gate = Small {
        sizes: HashMap::from([(20, 12), (21, 16), (22, 17)]),
        ..small(&[(20, 9), (21, 9), (22, 9)])
    };
    let k = Kernel::new(&gate);
    let _: Cap<cap::Untyped> = memory.make(&k, &mut slots, 16).unwrap();
    assert_eq!(gate.room.borrow()[&22], 8);
    let none: Result<Cap<cap::Untyped>, _> = memory.make(&k, &mut slots, 17);
    assert_eq!(none, Err(columen_rt::Error::Kernel(Error::NoMemory)));
}

#[test]
fn blocks_are_kept_or_handed_on_and_never_both() {
    let words = told(
        9,
        60,
        70,
        &[block(30, 20), block(12, 21), block(24, 22), block(24, 23)],
    );
    let info = Info::read(&words).unwrap();
    let all = || Untypeds::<64>::of_boot(&info).unwrap();
    let slots = |u: &Untypeds<64>| -> Vec<(u32, u8)> {
        u.blocks().map(|(c, b)| (c.slot().index(), b)).collect()
    };
    let mut kept = all();
    let rest = kept.split(20).unwrap();
    assert_eq!(slots(&kept), vec![(21, 12), (22, 24)]);
    assert_eq!(slots(&rest), vec![(23, 24), (20, 30)]);
    // What is kept is all that is made from.
    let mut free: Slots = Slots::of_boot(&info).unwrap();
    let gate = small(&[(20, 9), (21, 0), (22, 0), (23, 9)]);
    let none: Result<Cap<cap::Frame>, _> = kept.make(&Kernel::new(&gate), &mut free, 12);
    assert_eq!(none, Err(columen_rt::Error::Kernel(Error::NoMemory)));
    // The largest is kept if only it is large enough, and nothing
    // changes if none is.
    let mut kept = all();
    assert_eq!(slots(&kept.split(30).unwrap()), vec![]);
    assert_eq!(slots(&kept), slots(&all()));
    assert!(kept.split(31).is_none());
    assert_eq!(slots(&kept), slots(&all()));
}

#[test]
fn a_block_that_never_ends_zeroing_is_given_up() {
    let words = told(9, 60, 70, &[block(16, 22)]);
    let info = Info::read(&words).unwrap();
    let memory = Untypeds::<64>::of_boot(&info).unwrap();
    let mut slots: Slots = Slots::of_boot(&info).unwrap();
    let gate = small(&[(22, 1)]);
    gate.zeroing.set(u32::MAX);
    let made: Result<Cap<cap::Frame>, _> = memory.make(&Kernel::new(&gate), &mut slots, 12);
    assert_eq!(made, Err(columen_rt::Error::Spent(Error::Preempted)));
    let tries = usize::try_from(columen_rt::retype_tries(16)).unwrap();
    assert_eq!(gate.retypes.borrow().len(), tries);
}

#[test]
fn a_mapping_gets_the_tables_it_lacks_and_no_more() {
    let words = told(9, 60, 200, &[block(30, 20)]);
    let info = Info::read(&words).unwrap();
    let memory = Untypeds::<64>::of_boot(&info).unwrap();
    let mut slots: Slots = Slots::of_boot(&info).unwrap();
    let gate = small(&[(20, 100)]);
    let k = Kernel::new(&gate);
    let mut space = Space::new(Cap::at(SlotAddr::root(5)));
    let frame = Cap::at(SlotAddr::root(6));
    let at = (1u64 << 39) + (3 << 30) + (5 << 21) + 0x7000;
    let mut map =
        |space: &mut Space, at| space.map(&k, &memory, &mut slots, frame, at, Access::Write, None);
    map(&mut space, at).unwrap();
    assert_eq!(
        *gate.tables.borrow(),
        vec![
            (1, 0),
            (2, 1 << 39),
            (3, (1 << 39) + (3 << 30)),
            (4, (1 << 39) + (3 << 30) + (5 << 21))
        ]
    );
    assert_eq!(gate.retypes.borrow().len(), 4);
    // Beside it: no table is made.
    map(&mut space, at + 0x1000).unwrap();
    assert_eq!(gate.retypes.borrow().len(), 4);
    // In the next last table: one is made and installed, the three
    // above it are there already.
    map(&mut space, at + (1 << 21)).unwrap();
    assert_eq!(gate.tables.borrow().len(), 5);
    assert_eq!(gate.retypes.borrow().len(), 5);
    assert_eq!(gate.mapped.borrow().len(), 3);
}

fn page(rate: Rate) -> [AtomicU64; WORDS] {
    rate.words().map(AtomicU64::new)
}

#[test]
fn a_deadline_is_a_count_of_the_kernels_time() {
    let hz = 3_000_000_000;
    let mut rate = Rate::of(hz).unwrap();
    let words = page(rate);
    let clock = Clock::over(&words);
    assert_eq!(clock.rate(), Some(rate));
    // One millisecond is three million counts, after now.
    assert_eq!(clock.after(1000, 1_000_000), Some(1000 + 3_000_000));
    assert_eq!(clock.after(1000, 1), Some(1000 + 3));
    // A part of a count is a whole count: never early. Here a
    // nanosecond is two counts and a half.
    let odd = page(Rate::of(2_500_000_000).unwrap());
    assert_eq!(Clock::over(&odd).after(1000, 1), Some(1000 + 3));
    // Never the two values that are no deadline.
    assert_eq!(clock.after(0, 0), Some(1));
    assert_eq!(clock.after(u64::MAX - 5, 1_000_000), Some(u64::MAX - 1));
    assert_eq!(clock.after(5, u64::MAX), Some(u64::MAX - 1));

    // The kernel's offset is in the deadline: it counts the time the
    // machine ran.
    rate.offset = 500;
    rate.version = 4;
    let words = page(rate);
    assert_eq!(
        Clock::over(&words).after(1000, 1_000_000),
        Some(1500 + 3_000_000)
    );

    // A page being written, or none, gives no deadline.
    words[0].store(5, Ordering::Relaxed);
    assert_eq!(Clock::over(&words).rate(), None);
    assert_eq!(Clock::over(&words).after(1000, 1), None);
    let none: [AtomicU64; WORDS] = std::array::from_fn(|_| AtomicU64::new(0));
    assert_eq!(Clock::over(&none).rate(), None);
}
