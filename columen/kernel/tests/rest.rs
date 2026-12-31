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
use columen_core::{Aarch64, Order};
use columen_hal::memory::{Free, Region, PAGE};
use columen_hal::ram::Words;
use columen_kernel::handed::Handed;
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

fn free() -> Free {
    Free::from_regions(
        [Region {
            base: 0x4000_0000,
            bytes: 64 << 20,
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

fn finish(random: bool, seeds: Seeds, notes: Notes) -> (Result<Made<Memory>, Refused>, String) {
    let mut m = Machine {
        memory: Memory::default(),
        next: random.then_some(0x1234_5678_9abc_def1),
    };
    let free = free();
    let handed = Handed::none();
    let found = Found {
        words: m.words(),
        free_bytes: free.bytes(),
        free,
        notes,
        processors: &[0x80, 0x81],
        boot_core: 1,
        time_hz: Some(1 << 30),
        least: 77,
        vectors: 0,
        groups: 0,
        handed: &handed,
        fenced: &[],
        task: Some((0x5000_0000, 5)),
        seeds,
        source: None,
        generator: random.then_some("generator (rndr)"),
        times: [3, 4],
    };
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
    let mut notes = Notes::none();
    notes.note(0x4400_0000, 3, Why::Stacks);
    let (made, log) = finish(true, seeds(true, false), notes);
    let made = made.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let told = made.told;
    assert_eq!(told.processor_count, 2);
    let cores = told.processors.map(|p| (p.apic, p.boot));
    assert_eq!(cores[..2], [(0x80, false), (0x81, true)]);
    assert_eq!(told.task, Some((0x5000_0000, 5)));
    assert_eq!(told.time_hz, 1 << 30);
    assert_eq!((told.device_count, told.config_count), (0, 0));
    // What was noted before comes first; nothing is taken for a half
    // or for devices.
    let taken = &told.taken[..told.taken_count];
    assert_eq!(
        (taken[0].base, taken[0].bytes, taken[0].why),
        (0x4400_0000, 3 * PAGE, Why::Stacks.raw())
    );
    let whys: Vec<u32> = taken[1..].iter().map(|t| t.why).collect();
    let [objects, cores] = [Why::Objects, Why::Cores].map(Why::raw);
    assert_eq!(whys, [objects, objects, cores, objects]);
    let taken_bytes: u64 = taken[1..].iter().map(|t| t.bytes).sum();
    assert_eq!(made.taken, taken_bytes);
    assert_eq!(made.taken + made.handed + made.lost, 64 << 20);
    assert!(log.contains("key from: the processor's generator (rndr), the firmware's random bytes"));
}

/// More ranges than can be told of stop the boot.
#[test]
fn what_cannot_be_told_stops_the_boot() {
    let mut notes = Notes::none();
    for n in 0..columen_kernel::MOST_TAKEN as u64 - 3 {
        notes.note(0x4400_0000 + n * PAGE, 1, Why::Processor);
    }
    let (made, _) = finish(true, seeds(true, false), notes);
    assert_eq!(made.map(|_| ()), Err(Refused::NoMemory));
}

/// A processor with no random numbers of its own boots only where the
/// machine's half says that the firmware's bytes are enough and the
/// firmware gave some, and the boot says so. The root task's seed is
/// then of the firmware's other bytes.
#[test]
fn the_firmwares_bytes_alone_make_a_key_only_where_that_was_said() {
    for (given, enough) in [(false, false), (false, true), (true, false)] {
        let (made, log) = finish(false, seeds(given, enough), Notes::none());
        assert_eq!(made.map(|_| ()), Err(Refused::NoRandom), "{log}");
    }
    let (made, log) = finish(false, seeds(true, true), Notes::none());
    let made = made.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(log.contains("key from: NOTHING of the processor's, the firmware's random bytes"));
    assert_eq!(made.seed[..2], [0x2222_0000, 0x2222_0001]);
    assert!(!made.from_seed);
    // Two such seeds with a bit between them are two.
    let mut other = seeds(true, true);
    other.task[3] ^= 1;
    let (two, _) = finish(false, other, Notes::none());
    assert_ne!(two.unwrap().seed, made.seed);
}
