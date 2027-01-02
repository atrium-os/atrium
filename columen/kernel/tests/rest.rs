//! The half of the boot that asks no architecture, on a machine that
//! is none of those the kernel runs on: arm64's page tables, no half
//! of the kernel's in them, and a list of what was found.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::as_conversions,
    clippy::unreachable
)]

use columen_abi::boot::Why;
use columen_core::{Aarch64, Order, Owned, Phys};
use columen_hal::memory::{Free, Region, PAGE};
use columen_hal::ram::Words;
use columen_kernel::handed::{Handed, Of, Range};
use columen_kernel::rest::{rest, Found, Made, Notes, Refused, Seeds};
use columen_kernel::Platform;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Clone, Debug, Default)]
struct Memory(Rc<RefCell<BTreeMap<u64, u64>>>);

impl Words for Memory {
    type Arch = Aarch64;
    fn order(&mut self, _: Order) {}
    fn load(&self, at: u64) -> u64 {
        self.0.borrow().get(&at).copied().unwrap_or(0)
    }
    fn store(&mut self, at: u64, word: u64) {
        self.0.borrow_mut().insert(at, word);
    }
}

#[derive(Debug)]
struct NoDevices;

impl columen_hal::devices::Raw for NoDevices {
    fn read16(&self, _: u64) -> u16 {
        unreachable!()
    }
    fn read32(&self, _: u64) -> u32 {
        unreachable!()
    }
    fn read64(&self, _: u64) -> u64 {
        unreachable!()
    }
    fn write16(&mut self, _: u64, _: u16) {
        unreachable!()
    }
    fn write32(&mut self, _: u64, _: u32) {
        unreachable!()
    }
    fn write64(&mut self, _: u64, _: u64) {
        unreachable!()
    }
}

/// A machine that has random numbers, or not.
struct Machine {
    memory: Memory,
    next: Option<u64>,
}

impl Platform for Machine {
    type Words = Memory;
    type Raw = NoDevices;
    fn devices(&mut self) -> NoDevices {
        unreachable!()
    }
    fn interrupts_on(&self) -> bool {
        false
    }
    fn words(&self) -> Memory {
        self.memory.clone()
    }
    fn direct(&self) -> u64 {
        1 << 31
    }
    fn random(&mut self) -> Option<u64> {
        let r = self.next?;
        self.next = Some(r.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1));
        Some(r)
    }
    fn reload_root(&mut self) {}
}

/// The free memory: where, and how many bytes.
const FREE: (u64, u64) = (0x4000_0000, 64 << 20);

fn free() -> Free {
    Free::from_regions(
        [Region {
            base: FREE.0,
            bytes: FREE.1,
            kind: 7,
            attributes: 8,
        }]
        .into_iter(),
    )
    .unwrap()
}

fn seeds(given: bool, enough: bool) -> Seeds {
    let bytes = |from: u64| [from, from + 1, from + 2, from + 3];
    Seeds {
        kernel: if given { bytes(0x1111_0000) } else { [0; 4] },
        task: if given { bytes(0x2222_0000) } else { [0; 4] },
        given,
        enough,
    }
}

const PROCESSORS: [u32; 2] = [0x80, 0x81];
const TASK: (u64, u64) = (0x5000_0000, 5);

/// Boot what was found on a good machine, from which `taken` pages
/// were taken one by one, and which `change` then spoils.
fn finish(
    random: bool,
    seeds: Seeds,
    taken: usize,
    change: impl FnOnce(&mut Found<'_, Memory>),
) -> (Result<Made<Memory>, Refused>, String) {
    let mut m = Machine {
        memory: Memory::default(),
        next: random.then_some(0x1234_5678_9abc_def1),
    };
    let mut free = free();
    let free_bytes = free.bytes();
    let mut notes = Notes::none();
    for _ in 0..taken {
        notes.note(free.take(PAGE, PAGE).unwrap(), 1, Why::Stacks);
    }
    let handed = Handed::none();
    let mut found = Found {
        words: m.words(),
        free_bytes,
        free,
        notes,
        processors: &PROCESSORS,
        boot_core: 1,
        time_hz: Some(1 << 30),
        least: 6000,
        vectors: 0,
        groups: 0,
        handed: &handed,
        ports: false,
        fenced: &[],
        task: Some(TASK),
        seeds,
        source: None,
        generator: random.then_some("generator (rndr)"),
        times: [3, 4],
    };
    change(&mut found);
    let mut log = String::new();
    let made = rest(&mut m, &mut log, found, |_, _, _: &mut String| {
        panic!("no address space of this architecture has a kernel's half")
    });
    (made, log)
}

/// Memory, processors and the first program's file reach the root
/// task as they were found, and what the kernel took is written down.
#[test]
fn a_machine_without_a_kernel_half_boots_on_what_was_found() {
    let (made, log) = finish(true, seeds(true, false), 1, |_| {});
    let made = made.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let told = made.told;
    assert_eq!(told.processor_count, 2);
    let cores = told.processors.map(|p| (p.apic, p.boot));
    assert_eq!(cores[..2], [(0x80, false), (0x81, true)]);
    assert_eq!(told.task, Some(TASK));
    assert_eq!(told.time_hz, 1 << 30);
    assert_eq!((told.device_count, told.config_count), (0, 0));
    // What was noted before comes first; nothing is taken for a half
    // or for devices.
    let taken = &told.taken[..told.taken_count];
    let [stacks, objects, cores] = [Why::Stacks, Why::Objects, Why::Cores].map(Why::raw);
    let whys: Vec<u32> = taken.iter().map(|t| t.why).collect();
    assert_eq!(whys, [stacks, objects, objects, cores, objects]);
    let taken_bytes: u64 = taken.iter().map(|t| t.bytes).sum();
    assert_eq!(made.taken, taken_bytes);
    assert_eq!(made.taken + made.handed + made.lost, FREE.1);
    assert!(log.contains("key from: the processor's generator (rndr), the firmware's random bytes"));
}

/// More ranges than can be told of stop the boot.
#[test]
fn what_cannot_be_told_stops_the_boot() {
    let most = columen_kernel::MOST_TAKEN - 4;
    let (made, log) = finish(true, seeds(true, false), most, |_| {});
    assert!(made.is_ok(), "{log}");
    let (made, _) = finish(true, seeds(true, false), most + 1, |_| {});
    assert_eq!(made.map(|_| ()), Err(Refused::NoMemory));
}

/// Each thing an architecture's half may get wrong with nothing later
/// to notice it stops the boot before anything is made, by its name
/// (review finding C-SD-2).
#[test]
fn what_was_found_is_looked_at_before_anything_is_made_of_it() {
    fn wrong(what: &str, change: impl FnOnce(&mut Found<'_, Memory>)) {
        let (made, log) = finish(true, seeds(true, false), 2, change);
        match made {
            Err(Refused::Found(why)) => assert!(why.contains(what), "{why}, not {what}"),
            other => panic!("{what}: {:?}\n{log}", other.map(|_| ())),
        }
        assert_eq!(log.lines().count(), 1, "{log}");
    }
    let owned = |base: u64, bytes: u64| {
        let base = Phys::new(base).unwrap();
        &*Box::leak(Box::new([Owned { base, bytes }]))
    };
    wrong("is not among", |f| f.boot_core = 2);
    wrong("is not among", |f| f.processors = &[]);
    wrong("one number", |f| f.processors = &[7, 3, 7]);
    // Five microseconds, and one count less.
    let least = (5 << 30) / 1_000_000;
    wrong("least lead", |f| f.least = least - 1);
    wrong("least lead", |f| f.least = 0);
    // Nor where nobody knows the counter's rate.
    wrong("least lead", |f| (f.time_hz, f.least) = (None, 0));
    let inside = FREE.0;
    wrong("registers of the kernel's", |f| {
        f.fenced = owned(inside, PAGE)
    });
    wrong("registers of the kernel's", |f| {
        f.fenced = owned(0, u64::MAX)
    });
    let device = |base: u64, bits: u8| {
        let mut handed = Handed::none();
        let of = Of::Config {
            segment: 0,
            first: 0,
        };
        assert!(handed.put(Range { base, bits, of }));
        &*Box::leak(Box::new(handed))
    };
    wrong("a device's registers lie in", |f| {
        f.handed = device(inside, 12)
    });
    wrong("a device's registers lie in", |f| f.handed = device(0, 40));
    wrong("are the kernel's", |f| {
        f.handed = device(0x1000_0000, 16);
        f.fenced = owned(0x1000_f000, PAGE);
    });
    wrong("file", |f| f.task = Some((inside + PAGE - 1, 1)));
    wrong("file", |f| f.task = Some((TASK.0, 0)));
    wrong("file", |f| f.task = Some((TASK.0, u64::MAX)));
    wrong("still free", |f| f.notes.note(inside, 1, Why::Iommu));
    wrong("what there was", |f| f.free_bytes += PAGE);
    wrong("what there was", |f| f.free_bytes -= PAGE);
    wrong("what there was", |f| {
        f.free.take(PAGE, PAGE).unwrap();
    });
    // What only touches is well.
    let (made, log) = finish(true, seeds(true, false), 2, |f| {
        f.least = least;
        f.task = Some((FREE.0 + FREE.1, 1));
        f.fenced = owned(FREE.0 - PAGE, PAGE);
        f.handed = device(FREE.0 - (2 * PAGE), 12);
    });
    assert!(made.is_ok(), "{log}");
}

/// A processor with no random numbers of its own boots only where the
/// machine's half says that the firmware's bytes are enough and the
/// firmware gave some, and the boot says so. The root task's seed is
/// then of the firmware's other bytes.
#[test]
fn the_firmwares_bytes_alone_make_a_key_only_where_that_was_said() {
    for (given, enough) in [(false, false), (false, true), (true, false)] {
        let (made, log) = finish(false, seeds(given, enough), 0, |_| {});
        assert_eq!(made.map(|_| ()), Err(Refused::NoRandom), "{log}");
    }
    let (made, log) = finish(false, seeds(true, true), 0, |_| {});
    let made = made.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(log.contains("key from: NOTHING of the processor's, the firmware's random bytes"));
    assert_eq!(made.seed[..2], [0x2222_0000, 0x2222_0001]);
    assert!(!made.from_seed);
    // Two such seeds with a bit between them are two.
    let mut other = seeds(true, true);
    other.task[3] ^= 1 << 40;
    let (two, _) = finish(false, other, 0, |_| {});
    assert_ne!(two.unwrap().seed, made.seed);
}

/// Bytes that are plainly not random do not make a key alone (review
/// finding C-SD-1). Beside a processor's own numbers they do no harm.
#[test]
fn bytes_that_are_plainly_not_random_make_no_key_alone() {
    let good = seeds(true, true);
    for n in 0..8 {
        for bad in [
            0,
            u64::MAX,
            good.kernel[(n + 1) % 4],
            good.task[(n + 1) % 4],
        ] {
            let mut seeds = good;
            match n {
                0..4 => seeds.kernel[n] = bad,
                _ => seeds.task[n - 4] = bad,
            }
            let (made, log) = finish(false, seeds, 0, |_| {});
            assert_eq!(made.map(|_| ()), Err(Refused::NoRandom), "{n} {bad:#x}");
            assert!(log.contains("are not random"), "{log}");
            let (made, log) = finish(true, seeds, 0, |_| {});
            assert!(made.is_ok(), "{log}");
        }
    }
}
