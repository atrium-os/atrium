//! arm64's half of the boot (`columen_kernel::aarch64::boot`) on a
//! host: what the image found, made into the general half's `Found`.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::as_conversions,
    clippy::unreachable
)]

use columen_core::{Aarch64, Order};
use columen_core::{Owned, Phys};
use columen_hal::aarch64::fdt::{Ranges, Tree, SEED};
use columen_hal::ram::Words;
use columen_kernel::aarch64::boot::{boot, Given, Stopped};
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
    now: u64,
    offs: u32,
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
    fn time(&self) -> u64 {
        self.now
    }
    fn reload_root(&mut self) {}
}

impl columen_kernel::aarch64::Platform for Machine {
    fn timer_off(&mut self) {
        self.offs += 1;
    }
}

fn tree(seed: usize) -> Tree {
    let mut memory = Ranges::none();
    memory.push(0x4000_0000, 64 << 20).unwrap();
    let mut bytes = [0u8; SEED];
    for (n, b) in bytes.iter_mut().enumerate() {
        *b = n as u8 ^ 0x5a;
    }
    Tree {
        size: 0x1000,
        memory,
        reserved: Ranges::none(),
        smc: Some(true),
        seed: (bytes, seed),
        seed_at: (0x40, seed as u64),
        file: None,
        cpus: columen_hal::aarch64::fdt::Cpus::none(),
    }
}

fn run(seed: usize, random: bool, rate: u64) -> (Result<(u64, u32), Stopped>, String, u32) {
    with_file(seed, random, rate, None)
}

fn with_file(
    seed: usize,
    random: bool,
    rate: u64,
    file: Option<(u64, u64)>,
) -> (Result<(u64, u32), Stopped>, String, u32) {
    let mut m = Machine {
        memory: Memory::default(),
        next: random.then_some(0x1234_5678_9abc_def1),
        now: 9,
        offs: 0,
    };
    let mut tree = tree(seed);
    tree.file = file;
    // The image's 2 MiB and the tree kept out, as `tables::handed` does.
    let mut free = Ranges::none();
    free.push(0x4020_0000, (64 << 20) - (2 << 20) - 0x1000)
        .unwrap();
    let fenced = [Owned {
        base: Phys::new(0x0800_0000).unwrap(),
        bytes: 0x1_0000,
    }];
    let given = Given {
        tree: &tree,
        free: &free,
        mpidr: 0x8000_0001,
        rate,
        generator: random,
        fenced: &fenced,
        times: [3, 4],
        kept: &[(0x4000_0000, 0x20_0000)],
        devices: columen_kernel::aarch64::boot::Devices::NONE,
    };
    let mut log = String::new();
    let made = boot(&mut m, &mut log, &given)
        .map(|b| (b.taken + b.handed + b.lost, b.told.processors[0].apic));
    (made, log, m.offs)
}

/// The free memory, the one core and the firmware's seed reach the
/// general half, and every byte of the memory is accounted for.
#[test]
fn arm64_s_half_boots_one_core_on_the_firmware_s_seed() {
    let (made, log, offs) = run(SEED, false, 24_000_000);
    let (accounted, core) = made.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert_eq!(accounted, (64 << 20) - (2 << 20) - 0x1000);
    assert_eq!(core, 1, "the GIC's number for MPIDR 0x80000001");
    assert_eq!(offs, 5, "the least lead is timed over five writes");
    assert!(
        log.contains("core 0x1 boots alone, counter at 24000000 Hz"),
        "{log}"
    );
    assert!(log.contains("NOTHING of the processor's"), "{log}");
}

/// With the processor's generator, it makes the key too.
#[test]
fn the_generator_is_used_where_there_is_one() {
    let (made, log, _) = run(SEED, true, 24_000_000);
    assert!(made.is_ok(), "{log}");
    assert!(log.contains("generator (rndr)"), "{log}");
}

/// No generator and too few of the firmware's bytes: no key. No rate:
/// no boot.
#[test]
fn what_cannot_make_a_kernel_stops_the_boot() {
    let (made, log, _) = run(SEED - 1, false, 24_000_000);
    assert_eq!(made.map(|_| ()), Err(Stopped::NoRandom), "{log}");
    let (made, _, _) = run(SEED, false, 0);
    assert_eq!(
        made.map(|_| ()),
        Err(Stopped::Found("the counter's rate is not set"))
    );
}

/// A first program's file is read only from memory a program may be
/// built from: one where the device tree says there is none, or that
/// the image keeps, stops the boot before anything reads it (C-SD-2).
#[test]
fn a_file_the_tree_puts_out_of_memory_stops_the_boot() {
    let (made, log, _) = with_file(SEED, false, 24_000_000, Some((0x43ff_f000, 0x800)));
    assert!(made.is_ok(), "{log}");
    for (file, why) in [
        (
            (0x0900_0000, 0x1000),
            "the first program's file is not in one range of memory",
        ),
        (
            (0x4010_0000, 0x1000),
            "the first program's file is in the image or the tree",
        ),
        ((0x43ff_f000, 0), "the first program's file is empty"),
    ] {
        let (made, log, _) = with_file(SEED, false, 24_000_000, Some(file));
        assert_eq!(made.map(|_| ()), Err(Stopped::Found(why)), "{log}");
        assert!(log.contains(why), "{log}");
    }
}

/// A test image's group of one device that masters nothing, with a
/// line of its own and no IOMMU (columen-lines.md §2): its registers
/// and its function are told, the group is told it has the line, and
/// the group is made for the image to give it the line once.
#[test]
fn a_group_of_lines_alone_is_told_and_given() {
    use columen_abi::boot::Function;
    use columen_kernel::aarch64::boot::Devices;
    use columen_kernel::handed::{Handed, Of, Range, Sends};
    let handed = Handed::one(
        Range {
            base: 0x0b00_3000,
            bits: 12,
            of: Of::Registers {
                segment: 0,
                number: 0,
                bar: 0,
            },
        },
        Function {
            segment: 0,
            number: 0,
            group: Some(0),
        },
        Sends::Lines { lines: 1 },
    );
    let mut m = Machine {
        memory: Memory::default(),
        next: None,
        now: 9,
        offs: 0,
    };
    let tree = tree(SEED);
    let mut free = Ranges::none();
    free.push(0x4020_0000, (64 << 20) - (2 << 20) - 0x1000)
        .unwrap();
    let fenced = [Owned {
        base: Phys::new(0x0800_0000).unwrap(),
        bytes: 0x1_0000,
    }];
    let given = Given {
        tree: &tree,
        free: &free,
        mpidr: 0x8000_0000,
        rate: 24_000_000,
        generator: false,
        fenced: &fenced,
        times: [3, 4],
        kept: &[(0x4000_0000, 0x20_0000)],
        devices: Devices {
            handed: &handed,
            groups: 1,
            vectors: 4,
        },
    };
    let mut log = String::new();
    let mut b = boot(&mut m, &mut log, &given).unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert_eq!(b.told.sends, Sends::Lines { lines: 1 });
    assert_eq!((b.told.device_count, b.told.function_count), (1, 1));
    assert_eq!(b.told.devices[0].base, 0x0b00_3000);
    let mut groups = columen_kernel::first::NO_GROUPS;
    let count = columen_kernel::first::groups_of(
        &b.told.functions[..b.told.function_count],
        b.told.sends,
        &mut groups,
    );
    assert_eq!(count, Some(1));
    assert_eq!((groups[0].lines, groups[0].entries), (1, 0));
    assert!(b.kernel.give_lines(0, 1).is_ok(), "the group is made");
    assert!(
        b.kernel.give_lines(0, 1).is_err(),
        "and its line given once"
    );
}
