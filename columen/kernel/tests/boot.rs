//! The kernel's boot, run on a machine made of a map of words: the
//! same code the image runs, from the loader's hand-over to the
//! kernel's first objects, and each way it stops.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::as_conversions,
    clippy::unreachable
)]

use columen_core::{Boot, Fault, SlotName, BOOT_UNTYPED_INDEX, ROOT_CNODE_INDEX};
use columen_hal::extended::{self, Extended};
use columen_hal::features::control::{self, Registers};
use columen_hal::features::Feature;
use columen_hal::handover::{entry_words, Handover};
use columen_hal::memory::{Free, Region, CONVENTIONAL, WRITE_BACK};
use columen_hal::paging::{self, Pages, Use, HUGE};
use columen_hal::ram::Words;
use columen_hal::syscall;
use columen_kernel::{boot, Booted, Platform, Stopped, MOST_BLOCKS, ROOT_SLOT_BITS};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

/// Words anywhere below a bound, with a list of every store.
#[derive(Clone, Default)]
struct Memory {
    words: Rc<RefCell<BTreeMap<u64, u64>>>,
    stores: Rc<RefCell<Vec<u64>>>,
    /// From this address on, a word nobody wrote reads as [`LEFT`]
    /// and not as zero: free memory is whatever the firmware left.
    left_from: Rc<Cell<Option<u64>>>,
}

/// What a word reads as that the firmware used and nobody wrote
/// since.
const LEFT: u64 = 0xdead_beef_dead_beef;

impl Words for Memory {
    fn load(&self, at: u64) -> u64 {
        assert_eq!(at % 8, 0);
        let unwritten = match self.left_from.get() {
            Some(from) if at >= from => LEFT,
            _ => 0,
        };
        self.words.borrow().get(&at).copied().unwrap_or(unwritten)
    }
    fn store(&mut self, at: u64, word: u64) {
        assert_eq!(at % 8, 0);
        self.stores.borrow_mut().push(at);
        self.words.borrow_mut().insert(at, word);
    }
}

impl Memory {
    fn put(&self, at: u64, bytes: &[u8]) {
        let mut words = self.words.borrow_mut();
        for (i, b) in bytes.iter().enumerate() {
            let place = at + i as u64;
            let word = words.entry(place & !7).or_insert(0);
            let shift = (place & 7) * 8;
            *word = *word & !(0xff << shift) | u64::from(*b) << shift;
        }
    }
    fn put_words(&self, at: u64, words: &[u64]) {
        for (i, w) in words.iter().enumerate() {
            self.words.borrow_mut().insert(at + i as u64 * 8, *w);
        }
    }
}

struct Machine {
    memory: Memory,
    direct: u64,
    lacks: Option<(u32, usize, u32)>,
    cr0: u64,
    cr4: u64,
    efer: u64,
    register_writes: u32,
    random: Option<u64>,
    /// Changes the second number the processor gives, and no other.
    /// Changes the number of each draw from the generator.
    random_change: [u64; 4],
    randoms: u32,
    /// What the processor's entropy source gives, if anything.
    seed: Option<u64>,
    seeds: u32,
    /// The processor's count of time at each of the three times it
    /// is read.
    times: [u64; 3],
    time_reads: Cell<usize>,
    reloads: u32,
    /// How many stores had been made when the root was loaded again.
    stores_at_reload: usize,
    /// The extended control register and the supervisor state
    /// register, and bits of the first that do not stay set.
    xcr0: u64,
    xcr0_lost: u64,
    supervisor: u64,
    /// Whether the image asks for a page of its own.
    spare: bool,
    /// Each time the processor was told of its tables: where the
    /// segment table and the interrupt table are, and how many
    /// stores had been made.
    loaded: Vec<(u64, u64, usize)>,
    /// The registers of the ways in, as written, with how many
    /// tables had been loaded then; and one that does not take its
    /// value.
    ways_in: std::collections::BTreeMap<u32, (u64, usize)>,
    way_in_stuck: Option<u32>,
}

/// Where the machine's entry code for calls is.
const CALLS: syscall::Entries = syscall::Entries {
    call: paging::IMAGE + 0x2000,
    call_32: paging::IMAGE + 0x2040,
};

/// Where the machine's entry code for vector 0 is, and how far apart
/// the vectors' are.
const ENTRY: u64 = paging::IMAGE + 0x400;
const ENTRY_EACH: u64 = 16;

const WAYS_IN: [u32; 8] = [
    syscall::STAR,
    syscall::LSTAR,
    syscall::CSTAR,
    syscall::FMASK,
    syscall::SYSENTER_CS,
    syscall::SYSENTER_ESP,
    syscall::SYSENTER_EIP,
    syscall::KERNEL_GS_BASE,
];

impl Registers for Machine {
    fn cr0(&self) -> u64 {
        self.cr0
    }
    fn set_cr0(&mut self, value: u64) {
        self.register_writes += 1;
        self.cr0 = value;
    }
    fn cr4(&self) -> u64 {
        self.cr4
    }
    fn set_cr4(&mut self, value: u64) {
        self.register_writes += 1;
        self.cr4 = value;
    }
    fn msr(&self, number: u32) -> u64 {
        match number {
            control::EFER => self.efer,
            extended::SUPERVISOR => self.supervisor,
            n if WAYS_IN.contains(&n) => self.ways_in.get(&n).map_or(0x5a5a, |w| w.0),
            _ => panic!("register {number:#x} read"),
        }
    }
    fn set_msr(&mut self, number: u32, value: u64) {
        self.register_writes += 1;
        match number {
            control::EFER => self.efer = value | 1 << 10,
            extended::SUPERVISOR => self.supervisor = value,
            n if WAYS_IN.contains(&n) => {
                if self.way_in_stuck != Some(n) {
                    assert!(self.ways_in.insert(n, (value, self.loaded.len())).is_none());
                }
            }
            _ => panic!("register {number:#x} written"),
        }
    }
}

impl Extended for Machine {
    fn extended(&self) -> u64 {
        self.xcr0 & !self.xcr0_lost
    }
    fn set_extended(&mut self, mask: u64) {
        self.register_writes += 1;
        self.xcr0 = mask;
    }
}

impl Platform for Machine {
    type Words = Memory;
    fn words(&self) -> Memory {
        self.memory.clone()
    }
    fn direct(&self) -> u64 {
        self.direct
    }
    fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4] {
        let mut r = match leaf {
            0 => [0xd, 0, 0, 0],
            1 => [
                0,
                0,
                1 << 21 | 1 << 24 | 1 << 26 | 1 << 28 | 1 << 30,
                1 << 4 | 1 << 5 | 1 << 9 | 1 << 13 | 1 << 16,
            ],
            7 => [0, 1 << 0 | 1 << 7 | 1 << 16 | 1 << 18 | 1 << 20, 1 << 2, 0],
            // What can be saved (x87, SSE, AVX, AVX-512, and
            // protection keys, which the kernel leaves off) and the
            // size of the standard form; in the second part, the
            // compacted form and its size.
            0xd if subleaf == 0 => [0x2e7, 2696, 0, 0],
            0xd => [1 << 3, 2440, 0, 0],
            0x8000_0000 => [0x8000_0008, 0, 0, 0],
            0x8000_0001 => [0, 0, 0, 1 << 11 | 1 << 20 | 1 << 26 | 1 << 27 | 1 << 29],
            0x8000_0007 => [0, 0, 0, 1 << 8],
            _ => [0; 4],
        };
        if let Some((l, register, bit)) = self.lacks {
            if l == leaf {
                r[register] &= !bit;
            }
        }
        r
    }
    fn random(&mut self) -> Option<u64> {
        let r = self.random?;
        self.random = Some(r.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(1));
        self.randoms += 1;
        let change = self.random_change.get(self.randoms as usize - 1);
        Some(r ^ change.copied().unwrap_or(0))
    }
    fn seed(&mut self) -> Option<u64> {
        self.seeds += 1;
        let r = self.seed?;
        self.seed = Some(r.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(1));
        Some(r)
    }
    fn time(&self) -> u64 {
        let n = self.time_reads.get();
        self.time_reads.set(n + 1);
        self.times[n]
    }
    fn reload_root(&mut self) {
        self.reloads += 1;
        self.stores_at_reload = self.memory.stores.borrow().len();
    }
    fn entry(&self, vector: u8) -> u64 {
        ENTRY + u64::from(vector) * ENTRY_EACH
    }
    fn load_tables(&mut self, segments: u64, interrupts: u64) {
        let stores = self.memory.stores.borrow().len();
        self.loaded.push((segments, interrupts, stores));
    }
    fn spare(&self) -> bool {
        self.spare
    }
    fn calls(&self) -> syscall::Entries {
        CALLS
    }
}

const HANDOVER: u64 = 0x9000;
const MAP: u64 = 0xa000;
const ROOT_TABLE: u64 = 0x7_0000;
/// The bytes of loader data the page tables are built in.
const TABLES: u64 = 0x3_0000;
/// Where the kernel's image and stack are, as far as the tables say.
const IMAGE_AT: u64 = 0x20_0000;
const ACPI: u64 = 0xe_0000;
const DIRECT: u64 = 4 * HUGE;
const IO_APIC: u64 = 0xfec0_0000;
const LOCAL_APIC: u64 = 0xfee0_0000;

fn region(base: u64, bytes: u64, kind: u32) -> Region {
    Region {
        base,
        bytes,
        kind,
        attributes: WRITE_BACK,
    }
}

/// A map like a small machine's: two pieces of ordinary memory, the
/// loader's, the firmware's tables, and a piece the firmware calls
/// ordinary that lies over the interrupt controllers.
fn usual_map() -> Vec<Region> {
    vec![
        region(0, 0xa_0000, CONVENTIONAL),
        region(ROOT_TABLE, TABLES, 2),
        region(0x10_0000, 0x7f0_0000, CONVENTIONAL),
        region(ACPI, 0x1_0000, 9),
        region(0x1000_0000, 0x800_0000, CONVENTIONAL),
        region(0xfeb0_0000, 0x50_0000, CONVENTIONAL),
    ]
}

fn sum(b: &[u8]) -> u8 {
    b.iter().fold(0u8, |a, x| a.wrapping_add(*x))
}

fn table(signature: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut t = vec![0u8; 36];
    t[..4].copy_from_slice(signature);
    t[4..8].copy_from_slice(&((36 + body.len()) as u32).to_le_bytes());
    t[8] = 4;
    t.extend_from_slice(body);
    t[9] = 0u8.wrapping_sub(sum(&t));
    t
}

/// The firmware's tables: a root pointer, a root table and, unless
/// left out, a MADT with `processors` processors and one I/O
/// interrupt controller; then whatever other tables are given.
fn firmware(memory: &Memory, processors: u8, madt: bool) {
    firmware_with(memory, processors, madt, &[]);
}

fn firmware_with(memory: &Memory, processors: u8, madt: bool, others: &[Vec<u8>]) {
    let mut body = (LOCAL_APIC as u32).to_le_bytes().to_vec();
    body.extend_from_slice(&1u32.to_le_bytes());
    for id in 0..processors {
        body.extend_from_slice(&[0, 8, id, id, 1, 0, 0, 0]);
    }
    body.extend_from_slice(&[1, 12, 0, 0]);
    body.extend_from_slice(&(IO_APIC as u32).to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    let apic = table(b"APIC", &body);
    let (xsdt_at, apic_at) = (ACPI + 0x40, ACPI + 0x100);
    let mut entries: Vec<u8> = if madt {
        apic_at.to_le_bytes().to_vec()
    } else {
        Vec::new()
    };
    for (n, other) in others.iter().enumerate() {
        let at = ACPI + 0x1000 * (n as u64 + 1);
        entries.extend_from_slice(&at.to_le_bytes());
        memory.put(at, other);
    }
    let xsdt = table(b"XSDT", &entries);
    let mut root = vec![0u8; 36];
    root[..8].copy_from_slice(b"RSD PTR ");
    root[15] = 2;
    root[20..24].copy_from_slice(&36u32.to_le_bytes());
    root[24..32].copy_from_slice(&xsdt_at.to_le_bytes());
    root[8] = 0u8.wrapping_sub(sum(&root[..20]));
    root[32] = 0u8.wrapping_sub(sum(&root[..36]));
    memory.put(ACPI, &root);
    memory.put(xsdt_at, &xsdt);
    memory.put(apic_at, &apic);
}

/// The loader's page of tables, handed out one by one. What it
/// writes is not among the stores the tests look at: those are the
/// kernel's.
struct Loader {
    memory: Memory,
    next: u64,
}

impl Pages for Loader {
    fn page(&mut self) -> Option<u64> {
        let at = self.next;
        (at < ROOT_TABLE + TABLES).then(|| {
            self.next += 0x1000;
            at
        })
    }
    fn load(&self, at: u64) -> Option<u64> {
        Some(self.memory.load(at))
    }
    fn store(&mut self, at: u64, word: u64) -> Option<()> {
        self.memory.put_words(at, &[word]);
        Some(())
    }
}

/// Tables as the loader builds them: all the map calls memory in the
/// direct map and at its own address, four pages of an image and one
/// of a stack.
fn tables(memory: &Memory, map: &[Region]) {
    let mut l = Loader {
        memory: memory.clone(),
        next: ROOT_TABLE,
    };
    let root = paging::new_root(&mut l).unwrap();
    assert_eq!(root, ROOT_TABLE);
    if let Ok(mapped) = Free::mapped(map.iter().copied()) {
        for (base, end) in mapped.ranges() {
            paging::map_direct(&mut l, root, base, end).unwrap();
            paging::map_low(&mut l, root, base, end).unwrap();
        }
    }
    for (i, to) in [Use::Run, Use::Run, Use::Read, Use::Write]
        .into_iter()
        .enumerate()
    {
        let i = i as u64 * 0x1000;
        paging::map_page(&mut l, root, paging::IMAGE + i, IMAGE_AT + i, to).unwrap();
    }
    paging::map_page(
        &mut l,
        root,
        paging::STACK_TOP - 0x1000,
        IMAGE_AT + 0x4000,
        Use::Write,
    )
    .unwrap();
}

/// The kernel's half of the top table, as it is now.
fn upper_half(memory: &Memory) -> Vec<u64> {
    (256..512)
        .map(|i| memory.load(ROOT_TABLE + i * 8))
        .collect()
}

/// The one entry of the loader's tables the kernel writes after it
/// has emptied the lower half: where its own region hangs, in the
/// table the image's addresses are in.
fn own_region_entry(memory: &Memory) -> u64 {
    let table = memory.load(ROOT_TABLE + 511 * 8) & paging::bit::ADDRESS;
    table + (paging::OWN >> 30 & 0x1ff) * 8
}

fn machine(map: &[Region], processors: u8) -> Machine {
    let memory = Memory::default();
    let h = Handover {
        map: MAP,
        entries: map.len() as u64,
        acpi_root: ACPI,
        root_table: ROOT_TABLE,
        direct: DIRECT,
        kernel_seed: [11, 12, 13, 14],
        task_seed: [21, 22, 23, 24],
        seeded: true,
    };
    memory.put_words(HANDOVER, &h.words());
    for (n, r) in map.iter().enumerate() {
        memory.put_words(MAP + n as u64 * 32, &entry_words(r));
    }
    tables(&memory, map);
    firmware(&memory, processors, true);
    Machine {
        memory,
        direct: DIRECT,
        lacks: None,
        cr0: 0x8001_0033,
        cr4: 1 << 5,
        efer: 1 << 8 | 1 << 10,
        register_writes: 0,
        random: Some(0x1234_5678_9abc_def1),
        random_change: [0; 4],
        randoms: 0,
        seed: None,
        seeds: 0,
        times: [0; 3],
        time_reads: Cell::new(0),
        reloads: 0,
        stores_at_reload: 0,
        loaded: Vec::new(),
        xcr0: 1,
        xcr0_lost: 0,
        supervisor: 0x1800,
        spare: false,
        ways_in: std::collections::BTreeMap::new(),
        way_in_stuck: None,
    }
}

fn run(m: &mut Machine) -> (Result<Booted<Memory>, Stopped>, String) {
    let mut log = String::new();
    let r = boot(m, &mut log, HANDOVER);
    (r, log)
}

fn free_of(map: &[Region]) -> Free {
    let mut free = Free::from_map(map).unwrap();
    free.keep_out(LOCAL_APIC, 0x1000).unwrap();
    free.keep_out(IO_APIC, 0x1000).unwrap();
    free
}

#[test]
fn a_usual_machine_boots_to_a_kernel_with_its_first_objects() {
    let map = usual_map();
    let mut m = machine(&map, 4);
    let upper = upper_half(&m.memory);
    assert!(upper.iter().filter(|e| **e != 0).count() >= 2);
    assert!((0..256).any(|i| m.memory.load(ROOT_TABLE + i * 8) != 0));
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.first(), Some(&"columen: kernel entered"));
    assert_eq!(lines.last(), Some(&"columen: boot ok"));
    assert!(!log.contains("STOP"));

    // The numbers add up: what was free is taken, handed out or lost.
    let f = b.facts;
    let free = free_of(&map);
    assert_eq!(f.free, free.bytes());
    assert_eq!(f.free, f.taken + f.handed + f.lost);
    assert_eq!((f.processors, f.iommus, f.config_spaces), (4, 0, 0));
    assert!(f.seeded && f.blocks >= 2 && f.blocks <= MOST_BLOCKS);
    assert!(f.lost * 100 <= f.handed);

    // The loader's addresses are out of the top table, the kernel's
    // half is as it was, and the processor was told once, after.
    for i in 0..256 {
        assert_eq!(m.memory.load(ROOT_TABLE + i * 8), 0, "entry {i}");
    }
    assert_eq!(upper_half(&m.memory), upper);
    assert_eq!(m.reloads, 1);
    assert_eq!(m.stores_at_reload, 256);
    // EFER, CR4, CR0, then XCR0 and the supervisor state register,
    // then the eight of the ways in.
    assert_eq!(m.register_writes, 5 + 8);
    assert_eq!((m.xcr0, m.supervisor), (0xe7, 0));
    assert_eq!(
        f.extended,
        extended::State {
            mask: 0xe7,
            bytes: 2440,
            compact: true
        }
    );
    assert_eq!(f.spare, None);
    assert!(
        log.contains("columen: extended registers on: mask 0xe7, 2440 bytes saved, compacted form")
    );

    // The root task's CNode: itself, then one untyped object for
    // each block, the largest first, each inside the free memory of
    // the map and none over another or over the interrupt
    // controllers.
    let k = &b.kernel;
    let cap = |index: u32| {
        let slot = k
            .slot(SlotName {
                cnode: b.root,
                index,
            })
            .unwrap();
        k.cap(slot).unwrap()
    };
    assert_eq!(cap(ROOT_CNODE_INDEX).unwrap().object, b.root);
    let mut seen: Vec<(u64, u64)> = Vec::new();
    let mut last_bits = u8::MAX;
    for n in 0..f.blocks as u32 {
        let c = cap(BOOT_UNTYPED_INDEX + n).unwrap();
        let base = c.object.body(k.mem()).unwrap().raw();
        let bits = c.object.bits(k.mem()).unwrap();
        assert!(bits <= last_bits, "block {n} is larger than the one before");
        last_bits = bits;
        assert!(free.holds(base, 1 << bits), "block {n} at {base:x}");
        assert_eq!(base % (1 << bits), 0);
        assert!(!c.object.is_device(k.mem()).unwrap());
        let end = base + (1 << bits);
        assert!(seen.iter().all(|(s, e)| end <= *s || *e <= base));
        seen.push((base, end));
    }
    assert!(cap(BOOT_UNTYPED_INDEX + f.blocks as u32).is_none());
    assert_eq!(seen.iter().map(|(s, e)| e - s).sum::<u64>(), f.handed);
    // The control objects are in the last slots.
    let last = (1u32 << ROOT_SLOT_BITS) - 1;
    for index in [last, last - 1, last - 3] {
        assert!(cap(index).is_some(), "slot {index}");
    }

    // Every store but the 256 to the top table and the one that
    // hangs the kernel's own region into the loader's tables went to
    // memory that was free at boot, and none of them into a block
    // handed out.
    let stores = m.memory.stores.borrow();
    let own: Vec<u64> = stores
        .iter()
        .copied()
        .filter(|at| *at == own_region_entry(&m.memory))
        .collect();
    assert_eq!(own.len(), 1);
    for at in stores.iter().skip(256).filter(|at| !own.contains(at)) {
        assert!(free.holds(*at, 8), "a store to {at:x}");
        assert!(seen.iter().all(|(s, e)| at < s || at >= e), "{at:x}");
    }
    for at in stores.iter().take(256) {
        assert!((ROOT_TABLE..ROOT_TABLE + 0x800).contains(at));
    }
    // One page of them is the kernel's half of the top table, word
    // for word, for the top tables made later.
    let template: Vec<u64> = stores
        .iter()
        .copied()
        .filter(|at| {
            at % 0x1000 == 0 && (0..256).all(|i| m.memory.load(at + i * 8) == upper[i as usize])
        })
        .collect();
    assert_eq!(template.len(), 1, "{template:x?}");
}

/// What a boot's random words came to: the words of the root
/// CNode's header and first slots, whose self-check words depend on
/// the key (the place does not), and the root task's seed.
fn key_and_seed(m: &Machine, b: &Booted<Memory>) -> (Vec<u64>, [u64; 4]) {
    let at = b.root.at().raw();
    let body = b.root.body(b.kernel.mem()).unwrap().raw();
    let key = (0..8)
        .map(|i| m.memory.load(at + i * 8))
        .chain((0..48).map(|i| m.memory.load(body + i * 8)))
        .collect();
    (key, b.seed)
}

/// The same machine boots to the same layout twice, but for the key
/// and the root task's seed. Every input moves exactly one of the
/// two: the first two numbers of the processor, the kernel's half of
/// the firmware's bytes and the times of three steps move the key;
/// the next two numbers and the task's half move the seed (review
/// finding C-H3-2: no input feeds both).
#[test]
fn every_random_input_moves_the_key_or_the_seed_and_never_both() {
    let map = usual_map();
    let boot_with = |change: [u64; 4], kernel: [u64; 4], task: [u64; 4], times: [u64; 3]| {
        let mut m = machine(&map, 2);
        m.random = Some(1);
        m.random_change = change;
        m.times[..3].copy_from_slice(&times);
        let mut h = Handover::read(
            &columen_hal::ram::Firmware::new(m.memory.clone(), DIRECT),
            HANDOVER,
        )
        .unwrap();
        (h.kernel_seed, h.task_seed) = (kernel, task);
        m.memory.put_words(HANDOVER, &h.words());
        let (b, log) = run(&mut m);
        let b = b.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
        assert_eq!(m.randoms, 4);
        assert_eq!(m.time_reads.get(), 3);
        (b.root.at().raw(), key_and_seed(&m, &b))
    };
    let (kernel, task, times) = ([11, 12, 13, 14], [21, 22, 23, 24], [5, 6, 7]);
    let (place, (key, seed)) = boot_with([0; 4], kernel, task, times);
    assert_eq!(
        (place, (key.clone(), seed)),
        boot_with([0; 4], kernel, task, times)
    );
    let mut keys = vec![key.clone()];
    let mut seeds = vec![seed];
    let mut moved = |what: &str, to_key: bool, got: (u64, (Vec<u64>, [u64; 4]))| {
        let (at, (k, s)) = got;
        assert_eq!(at, place, "{what}");
        if to_key {
            assert_eq!(s, seed, "{what} moved the seed");
            assert!(!keys.contains(&k), "{what} left the key as another had it");
            keys.push(k);
        } else {
            assert_eq!(k, key, "{what} moved the key");
            assert!(
                !seeds.contains(&s),
                "{what} left the seed as another had it"
            );
            seeds.push(s);
        }
    };
    for n in 0..4 {
        let mut change = [0; 4];
        change[n] = 1 << 33;
        moved(
            &format!("number {n} of the processor"),
            n < 2,
            boot_with(change, kernel, task, times),
        );
        let mut k = kernel;
        k[n] ^= 1 << 40;
        moved(
            &format!("word {n} of the kernel's half"),
            true,
            boot_with([0; 4], k, task, times),
        );
        let mut t = task;
        t[n] ^= 1 << 40;
        moved(
            &format!("word {n} of the task's half"),
            false,
            boot_with([0; 4], kernel, t, times),
        );
    }
    for n in 0..3 {
        let mut t = times;
        t[n] = 77;
        moved(
            &format!("time {n}"),
            true,
            boot_with([0; 4], kernel, task, t),
        );
    }
    // Each of the two numbers reaches two words of the seed, and each
    // word of the task's half one: no word of the seed is the
    // firmware's alone.
    let (_, (_, with_2)) = {
        let mut change = [0; 4];
        change[2] = 1 << 33;
        boot_with(change, kernel, task, times)
    };
    let (_, (_, with_3)) = {
        let mut change = [0; 4];
        change[3] = 1 << 33;
        boot_with(change, kernel, task, times)
    };
    let differs = |other: [u64; 4]| [0, 1, 2, 3].map(|i| other[i] != seed[i]);
    assert_eq!(differs(with_2), [true, false, true, false]);
    assert_eq!(differs(with_3), [false, true, false, true]);
    // The seed is not the firmware's bytes and not the processor's
    // numbers as they came.
    for (i, word) in seed.iter().enumerate() {
        assert_ne!(*word, task[i]);
        assert_ne!(*word, 0);
    }
    // With no bytes from the firmware the seed is still the
    // processor's two numbers, and no two of its words are equal.
    let mut m = machine(&map, 2);
    m.random = Some(1);
    let mut h = Handover::read(
        &columen_hal::ram::Firmware::new(m.memory.clone(), DIRECT),
        HANDOVER,
    )
    .unwrap();
    (h.seeded, h.kernel_seed, h.task_seed) = (false, [0; 4], [0; 4]);
    m.memory.put_words(HANDOVER, &h.words());
    let (b, _) = run(&mut m);
    let bare = b.unwrap().seed;
    for i in 0..4 {
        assert_ne!(bare[i], 0);
        for j in 0..i {
            assert_ne!(bare[i], bare[j]);
        }
    }
}

/// A number the processor gave before is not taken again, however
/// long ago: the third and the fourth are checked against the key's
/// two as well.
#[test]
fn a_number_the_processor_repeats_is_drawn_again() {
    let map = usual_map();
    let next = |r: u64| r.wrapping_mul(0x9e37_79b9_7f4a_7c15).wrapping_add(1);
    let first = 1u64;
    let numbers = [
        first,
        next(first),
        next(next(first)),
        next(next(next(first))),
    ];
    for (draw, same_as) in [(1, 0), (2, 0), (2, 1), (3, 0), (3, 1), (3, 2)] {
        let mut m = machine(&map, 2);
        m.random = Some(first);
        m.random_change[draw] = numbers[draw] ^ numbers[same_as];
        let (b, log) = run(&mut m);
        assert!(b.is_ok(), "{log}");
        assert_eq!(m.randoms, 5, "draw {draw} repeated number {same_as}");
    }
}

/// What the firmware's tables say the kernel or the firmware uses is
/// in no block of memory, though the map calls all of it free: the
/// registers of an IOMMU, a range of PCI configuration space, and a
/// range the firmware asks to keep mapped for a device.
#[test]
fn what_the_firmwares_tables_name_is_kept_out_of_the_memory_handed_on() {
    const ECAM: u64 = 0xe000_0000;
    const IOMMU: u64 = 0xfeb8_0000;
    const ASKED: u64 = 0x1400_0000;
    let mut map = usual_map();
    map.push(region(ECAM, 0x40_0000, CONVENTIONAL));
    let mut m = machine(&map, 2);
    // Configuration space for buses 1 and 2 of segment 0.
    let mut mcfg = vec![0u8; 8];
    mcfg.extend_from_slice(&ECAM.to_le_bytes());
    mcfg.extend_from_slice(&[0, 0, 1, 2, 0, 0, 0, 0]);
    // One IOMMU and one range the firmware asks for.
    let mut ivrs = vec![0u8; 12];
    let mut ivhd = vec![0u8; 24 + 8];
    ivhd[0] = 0x10;
    ivhd[2..4].copy_from_slice(&32u16.to_le_bytes());
    ivhd[4..6].copy_from_slice(&2u16.to_le_bytes());
    ivhd[6..8].copy_from_slice(&0x40u16.to_le_bytes());
    ivhd[8..16].copy_from_slice(&IOMMU.to_le_bytes());
    ivrs.extend_from_slice(&ivhd);
    let mut ivmd = vec![0u8; 32];
    ivmd[0] = 0x21;
    ivmd[1] = 0x0d;
    ivmd[2..4].copy_from_slice(&32u16.to_le_bytes());
    ivmd[4..6].copy_from_slice(&0x30u16.to_le_bytes());
    ivmd[16..24].copy_from_slice(&ASKED.to_le_bytes());
    ivmd[24..32].copy_from_slice(&0x1_0000u64.to_le_bytes());
    ivrs.extend_from_slice(&ivmd);
    firmware_with(
        &m.memory,
        2,
        true,
        &[table(b"MCFG", &mcfg), table(b"IVRS", &ivrs)],
    );
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let f = b.facts;
    assert_eq!((f.iommus, f.config_spaces), (1, 1));
    let kept = [
        (LOCAL_APIC, 0x1000),
        (IO_APIC, 0x1000),
        (IOMMU, 0x8_0000),
        (ECAM + 0x10_0000, 0x20_0000),
        (ASKED, 0x1_0000),
    ];
    let mut free = Free::from_map(&map).unwrap();
    for (base, bytes) in kept {
        free.keep_out(base, bytes).unwrap();
    }
    assert_eq!(f.free, free.bytes());
    assert_eq!(f.free, f.taken + f.handed + f.lost);
    let k = &b.kernel;
    let mut handed = 0;
    for n in 0..f.blocks as u32 {
        let slot = k
            .slot(SlotName {
                cnode: b.root,
                index: BOOT_UNTYPED_INDEX + n,
            })
            .unwrap();
        let c = k.cap(slot).unwrap().unwrap();
        let base = c.object.body(k.mem()).unwrap().raw();
        let end = base + (1u64 << c.object.bits(k.mem()).unwrap());
        for (kept, bytes) in kept {
            assert!(end <= kept || kept + bytes <= base, "block {n} at {base:x}");
        }
        handed += end - base;
    }
    assert_eq!(handed, f.handed);
    // The memory before and after each is handed on: bus 0's and
    // bus 3's configuration space is not this range's.
    assert!(free.holds(ECAM, 0x10_0000) && free.holds(ECAM + 0x30_0000, 0x10_0000));
    let own = own_region_entry(&m.memory);
    for at in m.memory.stores.borrow().iter().skip(256) {
        assert!(free.holds(*at, 8) || *at == own, "a store to {at:x}");
    }
}

#[test]
fn a_processor_that_lacks_a_feature_stops_the_boot_before_anything_is_written() {
    let mut m = machine(&usual_map(), 4);
    m.lacks = Some((7, 1, 1 << 20));
    let (r, log) = run(&mut m);
    match r {
        Err(Stopped::Features(missing)) => {
            assert_eq!(missing.iter().collect::<Vec<_>>(), [Feature::Smap]);
        }
        other => panic!("{:?}", other.err()),
    }
    assert!(log.contains("STOP processor lacks smap"));
    assert!(!log.contains("boot ok"));
    assert_eq!(m.register_writes, 0);
    assert!(m.memory.stores.borrow().is_empty());
}

/// A smoke build runs without what it names and says so; what it
/// does not name still stops it.
#[test]
fn a_smoke_build_says_what_it_runs_without_and_waives_nothing_else() {
    struct Smoke(Machine);
    impl Registers for Smoke {
        fn cr0(&self) -> u64 {
            self.0.cr0()
        }
        fn set_cr0(&mut self, value: u64) {
            self.0.set_cr0(value);
        }
        fn cr4(&self) -> u64 {
            self.0.cr4()
        }
        fn set_cr4(&mut self, value: u64) {
            self.0.set_cr4(value);
        }
        fn msr(&self, number: u32) -> u64 {
            self.0.msr(number)
        }
        fn set_msr(&mut self, number: u32, value: u64) {
            self.0.set_msr(number, value);
        }
    }
    impl Extended for Smoke {
        fn extended(&self) -> u64 {
            self.0.extended()
        }
        fn set_extended(&mut self, mask: u64) {
            self.0.set_extended(mask);
        }
    }
    impl Platform for Smoke {
        type Words = Memory;
        fn words(&self) -> Memory {
            self.0.words()
        }
        fn direct(&self) -> u64 {
            self.0.direct()
        }
        fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4] {
            self.0.cpuid(leaf, subleaf)
        }
        fn random(&mut self) -> Option<u64> {
            self.0.random()
        }
        fn reload_root(&mut self) {
            self.0.reload_root();
        }
        fn entry(&self, vector: u8) -> u64 {
            self.0.entry(vector)
        }
        fn load_tables(&mut self, segments: u64, interrupts: u64) {
            self.0.load_tables(segments, interrupts);
        }
        fn calls(&self) -> syscall::Entries {
            self.0.calls()
        }
        fn waived(&self) -> &'static [Feature] {
            &columen_hal::features::SMOKE_WAIVED
        }
    }
    let mut m = Smoke(machine(&usual_map(), 2));
    m.0.lacks = Some((1, 2, 1 << 21));
    let mut log = String::new();
    let b = boot(&mut m, &mut log, HANDOVER).unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(log.contains("SMOKE BUILD, NOT A KERNEL TO RUN: processor lacks x2apic, waived"));
    // A build that runs without the compacted form of saved
    // registers never uses it, whether or not the processor has it:
    // the standard form's size, its first state without the mark,
    // and the supervisor state register not touched.
    assert_eq!(
        b.facts.extended,
        extended::State {
            mask: 0xe7,
            bytes: 2696,
            compact: false
        }
    );
    assert_eq!((m.0.xcr0, m.0.supervisor), (0xe7, 0x1800));
    let first = b.facts.first_state;
    assert_eq!(m.0.memory.load(first), 0x37f);
    assert_eq!(m.0.memory.load(first + 24), 0x1f80);
    assert_eq!(m.0.memory.load(first + 520), 0);
    assert!(log.ends_with("columen: boot ok\n"));
    // Nothing is said of a feature that is there.
    assert_eq!(log.matches("SMOKE BUILD").count(), 1);
    let mut m = Smoke(machine(&usual_map(), 2));
    m.0.lacks = Some((7, 1, 1 << 7));
    let mut log = String::new();
    assert!(matches!(
        boot(&mut m, &mut log, HANDOVER),
        Err(Stopped::Features(_))
    ));
    assert!(log.contains("STOP processor lacks smep"));
    // And the kernel proper waives nothing.
    let mut m = machine(&usual_map(), 2);
    m.lacks = Some((1, 2, 1 << 21));
    let (r, log) = run(&mut m);
    assert!(matches!(r, Err(Stopped::Features(_))));
    assert!(log.contains("STOP processor lacks x2apic") && !log.contains("SMOKE"));
}

#[test]
fn a_control_register_that_does_not_take_stops_the_boot() {
    let mut m = machine(&usual_map(), 4);
    m.cr4 |= control::LEVELS_5;
    let (r, log) = run(&mut m);
    assert_eq!(
        r.err(),
        Some(Stopped::Control(control::Refused::FiveLevels))
    );
    assert!(log.contains("STOP control register"));
    assert!(m.memory.stores.borrow().is_empty());
}

#[test]
fn a_hand_over_that_is_not_one_stops_the_boot_with_the_tables_untouched() {
    let mut m = machine(&usual_map(), 4);
    m.memory.put_words(HANDOVER, &[7]);
    let (r, log) = run(&mut m);
    assert!(matches!(r, Err(Stopped::Handover(_))));
    assert!(log.contains("STOP hand-over refused"));
    assert!(m.memory.stores.borrow().is_empty());
    assert_eq!(m.reloads, 0);
    // A loader that mapped less than it says.
    let mut m = machine(&usual_map(), 4);
    m.direct = 8 * HUGE;
    let (r, _) = run(&mut m);
    assert_eq!(r.err(), Some(Stopped::DirectMap));
    assert!(m.memory.stores.borrow().is_empty());
}

#[test]
fn firmware_tables_that_cannot_be_used_stop_the_boot() {
    let mut m = machine(&usual_map(), 4);
    firmware(&m.memory, 4, false);
    let (r, log) = run(&mut m);
    assert!(matches!(r, Err(Stopped::Firmware(_))), "{log}");
    assert!(log.contains("STOP firmware tables refused"));
    let mut m = machine(&usual_map(), 0);
    let (r, log) = run(&mut m);
    assert!(matches!(r, Err(Stopped::Firmware(_))), "{log}");
    assert!(log.contains("STOP"));
    // One byte of the MADT changed.
    let mut m = machine(&usual_map(), 4);
    let at = ACPI + 0x100 + 40;
    let word = m.memory.load(at);
    m.memory.put_words(at, &[word ^ 1]);
    let (r, _) = run(&mut m);
    assert!(matches!(r, Err(Stopped::Firmware(_))));
    // None of them made a kernel object.
    assert_eq!(m.memory.stores.borrow().len(), 256);
}

#[test]
fn a_processor_without_random_numbers_stops_the_boot() {
    let mut m = machine(&usual_map(), 4);
    m.random = None;
    let (r, log) = run(&mut m);
    assert_eq!(r.err(), Some(Stopped::NoRandom));
    assert!(log.contains("STOP the processor gives no random numbers"));
    // A generator that gives the same number every time, all ones
    // (what a broken one has given with its flag set) or all zeros,
    // is one that gives none.
    for stuck in [u64::MAX, 0] {
        let mut m = machine(&usual_map(), 4);
        m.seed = Some(stuck);
        m.random = Some(stuck);
        // The numbers go on from the first: hold them where they are.
        struct Stuck(Machine, u64);
        impl Registers for Stuck {
            fn cr0(&self) -> u64 {
                self.0.cr0()
            }
            fn set_cr0(&mut self, value: u64) {
                self.0.set_cr0(value);
            }
            fn cr4(&self) -> u64 {
                self.0.cr4()
            }
            fn set_cr4(&mut self, value: u64) {
                self.0.set_cr4(value);
            }
            fn msr(&self, number: u32) -> u64 {
                self.0.msr(number)
            }
            fn set_msr(&mut self, number: u32, value: u64) {
                self.0.set_msr(number, value);
            }
        }
        impl Extended for Stuck {
            fn extended(&self) -> u64 {
                self.0.extended()
            }
            fn set_extended(&mut self, mask: u64) {
                self.0.set_extended(mask);
            }
        }
        impl Platform for Stuck {
            type Words = Memory;
            fn words(&self) -> Memory {
                self.0.words()
            }
            fn direct(&self) -> u64 {
                self.0.direct()
            }
            fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4] {
                self.0.cpuid(leaf, subleaf)
            }
            fn random(&mut self) -> Option<u64> {
                Some(self.1)
            }
            fn seed(&mut self) -> Option<u64> {
                Some(self.1)
            }
            fn reload_root(&mut self) {
                self.0.reload_root();
            }
            fn entry(&self, vector: u8) -> u64 {
                self.0.entry(vector)
            }
            fn load_tables(&mut self, segments: u64, interrupts: u64) {
                self.0.load_tables(segments, interrupts);
            }
            fn calls(&self) -> syscall::Entries {
                self.0.calls()
            }
        }
        let mut log = String::new();
        let r = boot(&mut Stuck(m, stuck), &mut log, HANDOVER);
        assert_eq!(r.err(), Some(Stopped::NoRandom), "{stuck:x}");
        // One good number over and over: the first is taken, the
        // second is never another.
        let m = machine(&usual_map(), 4);
        let mut log = String::new();
        let r = boot(&mut Stuck(m, 0x1234), &mut log, HANDOVER);
        assert_eq!(r.err(), Some(Stopped::NoRandom));
    }
}

/// The processor's entropy source is asked first, and its generator
/// only for what the source did not give; neither is asked on a
/// processor that does not say it has it.
#[test]
fn the_entropy_source_comes_before_the_generator() {
    let map = usual_map();
    let mut m = machine(&map, 2);
    m.seed = Some(0x55aa);
    let (b, log) = run(&mut m);
    let b = b.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(b.facts.from_seed);
    assert_eq!((m.seeds, m.randoms), (4, 0));
    assert!(log.contains(
        "key from: the processor's entropy source (rdseed), the firmware's random bytes"
    ));

    // No source that answers: the generator, and the log says so.
    let mut m = machine(&map, 2);
    let (b, log) = run(&mut m);
    let b = b.unwrap();
    assert!(!b.facts.from_seed);
    assert_eq!(m.randoms, 4);
    assert!(m.seeds >= 4);
    assert!(log.contains("key from: the processor's generator (rdrand)"));

    // A processor that does not say it has the source is not asked.
    let mut m = machine(&map, 2);
    m.seed = Some(0x55aa);
    m.lacks = Some((7, 1, 1 << 18));
    let (b, _) = run(&mut m);
    assert!(!b.unwrap().facts.from_seed);
    assert_eq!((m.seeds, m.randoms), (0, 4));

    // A number of all ones or all zeros is passed over, and the next
    // asked for.
    for first in [u64::MAX, 0] {
        let mut m = machine(&map, 2);
        m.random = Some(first);
        let (b, _) = run(&mut m);
        assert!(b.is_ok());
        assert_eq!(m.randoms, 5, "{first:x}");
    }

    // A processor with the source and without the generator: the
    // generator is not asked when the source gives nothing.
    let mut m = machine(&map, 2);
    m.lacks = Some((1, 2, 1 << 30));
    let (r, _) = run(&mut m);
    assert_eq!(r.err(), Some(Stopped::NoRandom));
    assert_eq!(m.randoms, 0);
    assert!(m.seeds >= 2);

    // A hand-over without the firmware's bytes boots and says so.
    let mut m = machine(&map, 2);
    let mut h = Handover::read(
        &columen_hal::ram::Firmware::new(m.memory.clone(), DIRECT),
        HANDOVER,
    )
    .unwrap();
    (h.seeded, h.kernel_seed, h.task_seed) = (false, [0; 4], [0; 4]);
    m.memory.put_words(HANDOVER, &h.words());
    let (b, log) = run(&mut m);
    assert!(!b.unwrap().facts.seeded);
    assert!(log.contains("NO random bytes from the firmware"));
}

/// The kernel relies on the loader's tables only after it has looked
/// at them, and reads the firmware's tables only where the map says
/// there is memory.
#[test]
fn tables_that_are_not_as_they_must_be_stop_the_boot_before_anything_is_written() {
    let map = usual_map();
    // An entry of the kernel's half that the user could use.
    let mut m = machine(&map, 2);
    let top = m.memory.load(ROOT_TABLE + 511 * 8);
    m.memory.put_words(ROOT_TABLE + 511 * 8, &[top | 4]);
    let (r, log) = run(&mut m);
    assert_eq!(r.err(), Some(Stopped::Tables));
    assert!(log.contains("STOP the loader's page tables are not as they must be"));
    assert!(m.memory.stores.borrow().is_empty());
    assert_eq!(m.reloads, 0);

    // A table where the map names no memory: not read at all, where
    // reading would have found nothing wrong.
    let mut m = machine(&map, 2);
    m.memory
        .put_words(ROOT_TABLE + 300 * 8, &[0xd000_0000 | 0x3]);
    let (r, _) = run(&mut m);
    assert_eq!(r.err(), Some(Stopped::Tables));

    // A direct map over what the map handed over does not call
    // memory: the loader mapped a device's registers as well.
    let mut wider = map.clone();
    wider.push(region(0xd000_0000, 0x10_0000, 2));
    let mut m = machine(&map, 2);
    let fresh = Memory::default();
    tables(&fresh, &wider);
    for (at, word) in fresh.words.borrow().iter() {
        m.memory.put_words(*at, &[*word]);
    }
    let (r, log) = run(&mut m);
    assert_eq!(r.err(), Some(Stopped::Tables), "{log}");
    assert!(log.contains("ffff8000d0000000"), "{log}");
    assert!(m.memory.stores.borrow().is_empty());

    // The firmware's tables where the map names no memory: refused,
    // not read.
    let mut reserved = map.clone();
    for r in &mut reserved {
        if r.base == ACPI {
            r.kind = 0;
        }
    }
    let mut m = machine(&reserved, 2);
    let (r, log) = run(&mut m);
    assert!(matches!(r, Err(Stopped::Firmware(_))), "{log}");
}

#[test]
fn too_little_memory_and_memory_in_too_many_pieces_stop_the_boot() {
    let small = vec![
        region(0x8000, 0x8000, 2),
        region(ROOT_TABLE, TABLES, 2),
        region(ACPI, 0x1_0000, 9),
        region(0x10_0000, 0x4000, CONVENTIONAL),
    ];
    let mut m = machine(&small, 4);
    let (r, log) = run(&mut m);
    assert_eq!(r.err(), Some(Stopped::NoMemory));
    assert!(log.contains("STOP not enough free memory"));
    // Enough for the kernel, and the rest in 200 pieces of one page:
    // 64 have a slot, and the others are far more than one part in a
    // hundred.
    let mut pieces = vec![
        region(0x8000, 0x8000, 2),
        region(ROOT_TABLE, TABLES, 2),
        region(ACPI, 0x1_0000, 9),
        region(0x4000_0000, 0x10_0000, CONVENTIONAL),
    ];
    for i in 0..200 {
        pieces.push(region(0x10_0000 + i * 0x2000, 0x1000, CONVENTIONAL));
    }
    let mut m = machine(&pieces, 4);
    let (r, log) = run(&mut m);
    assert!(
        matches!(r, Err(Stopped::Lost(lost)) if lost > 100 * 0x1000),
        "{log}"
    );
    assert!(log.contains("fit in no block"));
    // More pieces than the map's reader has room for is its own
    // refusal.
    let mut many = pieces.clone();
    for i in 200..400 {
        many.push(region(0x10_0000 + i * 0x2000, 0x1000, CONVENTIONAL));
    }
    let mut m = machine(&many, 4);
    let (r, _) = run(&mut m);
    assert!(matches!(r, Err(Stopped::Map(_))));
    // The same with few enough pieces boots, and says what is lost.
    pieces.truncate(4 + 40);
    let mut m = machine(&pieces, 4);
    let (r, log) = run(&mut m);
    let b = r.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert_eq!(b.facts.lost, 0);
    assert!(b.facts.blocks > 40);
}

/// What `Boot` is given can be said without the kernel: the type is
/// the core's own, and a boot with no memory for the cores' blocks
/// is not something this crate can write by accident.
#[test]
fn the_kernel_never_boots_without_the_cores_blocks() {
    let source = include_str!("../src/lib.rs");
    assert!(source.contains("cores: Some(core_memory(core_base)),"));
    assert_eq!(source.matches("cores: Some(").count(), 1);
    assert_eq!(source.matches("cores: None").count(), 0);
    assert_eq!(source.matches("Boot {").count(), 1);
    // Nor without its half of the top tables, nor without naming the
    // device registers it keeps (which no test of a boot can see:
    // they are out of free memory before the kernel is told).
    assert_eq!(source.matches("kernel_half: Some(template),").count(), 1);
    assert_eq!(source.matches("kernel_half: None").count(), 0);
    assert_eq!(source.matches("        owned,\n    };").count(), 1);
    assert_eq!(source.matches("owned: &[]").count(), 0);
    // The page the half is copied from is closed once it is written.
    assert_eq!(source.matches("mem.seal(template.raw(), PAGE);").count(), 1);
    let _: Option<Boot<'_>> = None;
    let _: Option<Fault> = None;
}

/// The kernel's own region after a boot: each listed core's stacks
/// with nothing mapped around them, each core's segment table and
/// task state segment, one interrupt table mapped read-only, all in
/// memory the kernel proper cannot reach, and the processor told
/// once, when all of it was written.
#[test]
fn each_core_has_its_stacks_and_tables_before_the_kernel_proper_has_memory() {
    use columen_hal::descriptors;
    use columen_hal::paging::{Stacks, CALL_PAGES, INTERRUPT_TABLE, OWN_STACK_PAGES, STACK_PAGES};
    let map = usual_map();
    let mut m = machine(&map, 4);
    // Free memory is not empty: everything above the image holds
    // what the firmware left there.
    m.memory.left_from.set(Some(IMAGE_AT + 0x10_0000));
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let free = free_of(&map);
    let l = Loader {
        memory: m.memory.clone(),
        next: 0,
    };
    let walk = |virt: u64| paging::walk(&l, ROOT_TABLE, virt);
    let unreachable = |phys: u64| {
        let at = columen_core::Phys::new(phys).unwrap();
        columen_core::Mem::load(b.kernel.mem(), at).is_err()
    };
    let words =
        |at: u64, n: u64| -> Vec<u64> { (0..n).map(|i| m.memory.load(at + i * 8)).collect() };

    assert_eq!(m.loaded.len(), 1, "{log}");
    let (segments, interrupts, stores_at_load) = m.loaded[0];
    assert_eq!(interrupts, INTERRUPT_TABLE);
    // The boot core goes on below the two words kept at the top of
    // its call stack; the processor takes the same place at an
    // entry from a program.
    let top = Stacks::of(0).unwrap().call;
    assert_eq!((b.facts.stack, b.facts.kept), (top - 16, top - 8));
    assert_eq!(
        walk(top - CALL_PAGES * 0x1000).unwrap().phys,
        b.facts.stack_memory
    );
    assert_eq!(b.facts.own, 4 * STACK_PAGES + 1);
    assert!(log.contains("columen: stacks of 4 cores mapped with a gap around each, 49 pages"));

    let mut frames = std::collections::BTreeSet::new();
    let first = segments - paging::DIRECT;
    let first_page = first;
    for core in 0..4u64 {
        let s = Stacks::of(core).unwrap();
        for (n, virt) in s.pages().enumerate() {
            let f = walk(virt).unwrap_or_else(|| panic!("{virt:x} of core {core}"));
            assert!(f.write && !f.run && !f.user && f.bytes == 0x1000);
            // Every word of a call stack says "never used"; the
            // other stacks are as the firmware left the memory.
            let filled = words(f.phys, 512).iter().all(|w| *w == paging::STACK_FILL);
            assert_eq!(filled, (n as u64) < CALL_PAGES, "page {n} of core {core}");
            assert!(free.holds(f.phys, 0x1000) && unreachable(f.phys));
            assert!(frames.insert(f.phys), "{:x} twice", f.phys);
        }
        let stacks = [(s.call, CALL_PAGES)]
            .into_iter()
            .chain(s.own.iter().map(|t| (*t, OWN_STACK_PAGES)));
        for (top, pages) in stacks {
            assert_eq!(walk(top), None);
            assert_eq!(walk(top - pages * 0x1000 - 8), None);
        }
        // The core's tables: the words the hardware layer says, the
        // task segment named by the segment table.
        let page = first + core * 0x1000;
        assert!(free.holds(page, 0x1000) && unreachable(page) && frames.insert(page));
        assert!(
            page >= IMAGE_AT + 0x10_0000,
            "the test's memory is not where the tables are"
        );
        let task = page + columen_kernel::own::TASK_AT;
        assert_eq!(
            words(page, 7),
            descriptors::gdt(paging::DIRECT + task),
            "core {core}"
        );
        let [nmi, double, check, debug] = s.own;
        assert_eq!(
            words(task, 13),
            descriptors::tss(s.call - 16, [nmi, double, check, debug, 0, 0, 0])
        );
        // Nothing else is in the page.
        assert!(words(page + 56, 25).iter().all(|w| *w == 0));
        assert!(words(task + 104, 512 - 32 - 13).iter().all(|w| *w == 0));
    }
    // The state extended registers start in: a page of the same
    // kind, zero but for three words, whatever was there before.
    let first = b.facts.first_state;
    assert!(free.holds(first, 0x1000) && unreachable(first) && frames.insert(first));
    assert!(first >= IMAGE_AT + 0x10_0000);
    for i in 0..512u64 {
        let expected = match i * 8 {
            0 => 0x37f,
            24 => 0x1f80,
            520 => 1 << 63 | 0xe7,
            _ => 0,
        };
        assert_eq!(m.memory.load(first + i * 8), expected, "word {i}");
    }
    // The ways in: every register as the hardware layer lists it,
    // written once, after the tables were loaded, the base the call
    // entry exchanges GS for being the boot core's page.
    assert_eq!(b.facts.calls, CALLS);
    assert_eq!(b.facts.page, segments);
    let listed = syscall::list(CALLS, segments);
    assert_eq!(m.ways_in.len(), listed.len());
    for (number, value) in listed {
        assert_eq!(m.ways_in[&number], (value, 1), "{number:#x}");
    }
    assert_eq!(m.ways_in[&syscall::LSTAR].0, CALLS.call);
    assert_eq!(
        m.ways_in[&syscall::KERNEL_GS_BASE].0,
        paging::DIRECT + first_page
    );
    assert!(log.contains(
        "columen: calls enter at 0xffffffff80002000; 32-bit calls and SYSENTER are closed"
    ));
    // A core the firmware does not list has nothing.
    assert!(Stacks::of(4).unwrap().pages().all(|v| walk(v).is_none()));

    // The interrupt table: every vector's gate, to that vector's
    // entry code; the processor reads it where nothing can write it.
    let table = walk(INTERRUPT_TABLE).unwrap();
    assert!(!table.write && !table.run && !table.user);
    assert!(free.holds(table.phys, 0x1000) && unreachable(table.phys));
    assert!(frames.insert(table.phys));
    for vector in 0..=255u8 {
        assert_eq!(
            words(table.phys + u64::from(vector) * 16, 2),
            descriptors::gate(vector, ENTRY + u64::from(vector) * ENTRY_EACH),
            "vector {vector}"
        );
    }
    assert_eq!(walk(INTERRUPT_TABLE + 0x1000), None);

    // The processor was told when all of it was there: no store to
    // any of these pages, or to a table that maps them, came after.
    let stores = m.memory.stores.borrow();
    let tables: Vec<u64> = {
        // The tables between the top and each of the pages.
        let mut t = std::collections::BTreeSet::new();
        let mut note = |virt: u64| {
            let mut table = ROOT_TABLE;
            for level in [4u32, 3, 2] {
                let index = virt >> (12 + 9 * (level - 1)) & 0x1ff;
                table = m.memory.load(table + index * 8) & paging::bit::ADDRESS;
                t.insert(table);
            }
        };
        (0..4)
            .flat_map(|c| Stacks::of(c).unwrap().pages().collect::<Vec<_>>())
            .for_each(&mut note);
        note(INTERRUPT_TABLE);
        t.into_iter().collect()
    };
    for at in stores.iter().skip(stores_at_load) {
        let page = at & !0xfff;
        assert!(
            !frames.contains(&page),
            "a store to {at:x} after the tables were loaded"
        );
        assert!(!tables.contains(&page), "a table written at {at:x} after");
    }
    assert!(stores.len() > stores_at_load);
}

/// A loader that mapped something where the kernel's own pages go is
/// refused, and the processor is told of no table.
#[test]
fn pages_already_in_the_kernels_own_region_stop_the_boot() {
    let map = usual_map();
    let mut m = machine(&map, 2);
    let mut l = Loader {
        memory: m.memory.clone(),
        next: ROOT_TABLE + 0x2_0000,
    };
    let virt = paging::Stacks::of(1).unwrap().call - 0x1000;
    paging::map_own(&mut l, ROOT_TABLE, virt, 0x30_0000, true).unwrap();
    let (r, log) = run(&mut m);
    assert_eq!(r.err(), Some(Stopped::Tables));
    assert!(
        log.contains("STOP the loader mapped pages where the kernel's own go"),
        "{log}"
    );
    assert!(m.loaded.is_empty());
}

/// Extended registers that do not take their mask, or whose saved
/// form does not fit a thread, stop the boot before any memory is
/// written. A test image gets the page it asks for, and no other
/// image gets one.
#[test]
fn extended_registers_that_are_not_as_set_stop_the_boot() {
    let map = usual_map();
    let mut m = machine(&map, 2);
    m.xcr0_lost = 1 << 2;
    let (r, log) = run(&mut m);
    assert_eq!(
        r.err(),
        Some(Stopped::Extended(extended::Refused::Mask(0xe3)))
    );
    assert!(log.contains("STOP extended registers not as set"), "{log}");
    assert!(m.memory.stores.borrow().is_empty() && m.loaded.is_empty());

    let mut m = machine(&map, 2);
    m.spare = true;
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let spare = b.facts.spare.unwrap();
    let free = free_of(&map);
    assert!(free.holds(spare, columen_kernel::own::SPARE_PAGES * 0x1000));
    assert!(spare != b.facts.first_state);
    assert_eq!(columen_kernel::own::SPARE_PAGES, 8);
    // Eight pages less are left for everybody else than without.
    let mut plain = machine(&map, 2);
    let (without, _) = run(&mut plain);
    let w = without.unwrap().facts;
    assert_eq!(
        (w.handed + w.lost) - (b.facts.handed + b.facts.lost),
        columen_kernel::own::SPARE_PAGES * 0x1000,
        "{w:?} {:?}",
        b.facts
    );
    // None of the pages is the kernel proper's to reach.
    for page in 0..columen_kernel::own::SPARE_PAGES {
        let at = columen_core::Phys::new(spare + page * 0x1000).unwrap();
        assert!(
            columen_core::Mem::load(b.kernel.mem(), at).is_err(),
            "page {page}"
        );
    }
}

/// A register of the ways in that does not take its value stops the
/// boot, before the kernel proper is made.
#[test]
fn a_way_in_that_does_not_take_its_value_stops_the_boot() {
    let map = usual_map();
    for stuck in WAYS_IN {
        let mut m = machine(&map, 2);
        m.way_in_stuck = Some(stuck);
        let (r, log) = run(&mut m);
        assert_eq!(
            r.err(),
            Some(Stopped::Calls(syscall::Refused::Register(stuck, 0x5a5a))),
            "{stuck:#x}"
        );
        assert!(log.contains("STOP the registers of the ways in did not take their values"));
        assert_eq!(m.loaded.len(), 1);
    }
}
