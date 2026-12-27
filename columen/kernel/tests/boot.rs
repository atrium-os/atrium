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
use columen_hal::alike::{Likeness, Unlike};
use columen_hal::apic;
use columen_hal::extended::{self, Extended};
use columen_hal::features::control::{self, Registers};
use columen_hal::features::Feature;
use columen_hal::handover::{entry_words, Handover};
use columen_hal::ioapic;
use columen_hal::memory::{Free, Region, CONVENTIONAL, WRITE_BACK};
use columen_hal::paging::{self, Pages, Use, HUGE};
use columen_hal::ram::Words;
use columen_hal::syscall;
use columen_kernel::others::{self, Arrived, Expect, Left};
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

/// The registers of devices: configuration space byte by byte, and
/// IOMMUs that do what their registers are told as far as the boot
/// asks, with every access in the order it was made.
#[derive(Clone, Default)]
struct Wires {
    memory: Memory,
    model: Rc<RefCell<Model>>,
}

#[derive(Default)]
struct Model {
    /// Configuration space by physical address; what is not here
    /// reads as all ones.
    config: BTreeMap<u64, u8>,
    /// The registers of every unit by physical address.
    registers: BTreeMap<u64, u64>,
    /// `(what, address, bytes, value, stores)`: `what` is `'r'` or
    /// `'w'`, and `stores` how many words of memory had been written
    /// by then.
    made: Vec<(char, u64, u8, u64, usize)>,
    /// Command registers whose bits cannot be cleared.
    deaf: Vec<u64>,
    /// Base address registers by address: the bits of each that
    /// take what is written. The others stay.
    takes: BTreeMap<u64, u32>,
    /// Bits a unit's control register reads as set whatever is
    /// written.
    sticky: u64,
    /// The units read their commands and answer nothing.
    mute: bool,
    /// The I/O interrupt controllers by the address of their page.
    chips: BTreeMap<u64, Chip>,
    /// How many looks at its status a unit that was reading commands
    /// takes to stop once it is switched off.
    winds: u32,
    /// How many of them are left.
    winding: u32,
    /// Events a unit writes to its log as soon as the log is
    /// switched on.
    logs: Vec<[u64; 2]>,
}

/// An I/O interrupt controller: the word that is chosen, its words,
/// and bits of one word that stay set whatever is written.
#[derive(Default, Clone)]
struct Chip {
    chosen: u32,
    words: BTreeMap<u32, u32>,
    stuck: Option<(u32, u32)>,
}

impl Chip {
    /// As the firmware leaves one with `pins` pins: each unmasked,
    /// to a processor.
    fn with_pins(pins: u32) -> Chip {
        let mut words = BTreeMap::new();
        words.insert(1, (pins - 1) << 16 | 0x20);
        for pin in 0..pins {
            words.insert(0x10 + 2 * pin, 0x8000 | (0x30 + pin));
            words.insert(0x11 + 2 * pin, 1 << 24);
        }
        Chip {
            chosen: 0,
            words,
            stuck: None,
        }
    }
}

const UNIT_CONTROL: u64 = 0x18;
const UNIT_STATUS: u64 = 0x2020;
const UNIT_HEAD: u64 = 0x2000;
const UNIT_TAIL: u64 = 0x2008;

impl Wires {
    fn config(&self, at: u64, bytes: &[u8]) {
        let mut m = self.model.borrow_mut();
        for (i, b) in bytes.iter().enumerate() {
            m.config.insert(at + i as u64, *b);
        }
    }
    /// A base address register at `at` that reads `value` and takes
    /// the bits of `mask`.
    fn bar(&self, at: u64, value: u32, mask: u32) {
        self.config(at, &value.to_le_bytes());
        self.model.borrow_mut().takes.insert(at, mask);
    }
    /// A function at `at`: its vendor and device, command register,
    /// class and header kind.
    fn function(&self, at: u64, command: u16, class: u16, header: u8) {
        self.config(at, &0x1234_1022u32.to_le_bytes());
        self.config(at + 4, &command.to_le_bytes());
        self.config(at + 6, &[0, 0]);
        self.config(at + 0x0a, &class.to_le_bytes());
        self.config(at + 0x0e, &[header, 0]);
        self.config(at + 0x34, &[0, 0]);
    }
    fn get(&self, at: u64, n: u8) -> u64 {
        let stores = self.memory.stores.borrow().len();
        let mut m = self.model.borrow_mut();
        if let Some(chip) = m.chips.get(&(at & !0xfff)) {
            assert_eq!((at & 0xfff, n), (0x10, 4), "a controller's word is read");
            let value = u64::from(*chip.words.get(&chip.chosen).unwrap_or(&0));
            m.made.push(('r', at, n, value, stores));
            return value;
        }
        let value = (0..u64::from(n)).fold(0, |v, i| {
            v | u64::from(*m.config.get(&(at + i)).unwrap_or(&0xff)) << (8 * i)
        });
        m.made.push(('r', at, n, value, stores));
        value
    }
    fn put(&self, at: u64, n: u8, value: u64) {
        let stores = self.memory.stores.borrow().len();
        let mut m = self.model.borrow_mut();
        m.made.push(('w', at, n, value, stores));
        if let Some(chip) = m.chips.get_mut(&(at & !0xfff)) {
            assert_eq!(n, 4, "a controller's registers are four bytes");
            match at & 0xfff {
                0 => chip.chosen = value as u32,
                0x10 => {
                    let stuck = chip.stuck.filter(|s| s.0 == chip.chosen).map_or(0, |s| s.1);
                    chip.words.insert(chip.chosen, value as u32 | stuck);
                }
                other => panic!("a controller has no register at {other:#x}"),
            }
            return;
        }
        let kept = if m.deaf.contains(&at) {
            let old = (0..u64::from(n)).fold(0, |v, i| {
                v | u64::from(*m.config.get(&(at + i)).unwrap_or(&0xff)) << (8 * i)
            });
            value | old
        } else if let (4, Some(mask)) = (n, m.takes.get(&at).copied()) {
            let old = (0..4).fold(0, |v, i| {
                v | u64::from(*m.config.get(&(at + i)).unwrap_or(&0xff)) << (8 * i)
            });
            (value & u64::from(mask)) | (old & u64::from(!mask))
        } else {
            value
        };
        for i in 0..u64::from(n) {
            m.config.insert(at + i, (kept >> (8 * i)) as u8);
        }
    }
    /// Every write but those to an I/O interrupt controller.
    fn writes(&self) -> Vec<(u64, u8, u64, usize)> {
        let m = self.model.borrow();
        m.made
            .iter()
            .filter(|a| a.0 == 'w' && !m.chips.contains_key(&(a.1 & !0xfff)))
            .map(|a| (a.1, a.2, a.3, a.4))
            .collect()
    }
    /// Whether an access was to an I/O interrupt controller, or the
    /// masking of the two old ones.
    fn of_pins(&self, access: &(char, u64, u8, u64, usize)) -> bool {
        access.0 == 'p' || self.model.borrow().chips.contains_key(&(access.1 & !0xfff))
    }
    /// The words of the controller at `at` as they are now.
    fn chip(&self, at: u64) -> BTreeMap<u32, u32> {
        self.model.borrow().chips[&at].words.clone()
    }
}

impl columen_hal::devices::Raw for Wires {
    fn read16(&self, at: u64) -> u16 {
        self.get(at, 2) as u16
    }
    fn read32(&self, at: u64) -> u32 {
        self.get(at, 4) as u32
    }
    fn read64(&self, at: u64) -> u64 {
        let stores = self.memory.stores.borrow().len();
        let mut m = self.model.borrow_mut();
        let mut value = *m.registers.get(&at).unwrap_or(&0);
        // The unit has the command that forgets everything, unless
        // a test says what it can do.
        if at & 0x7_ffff == 0x30 && !m.registers.contains_key(&at) {
            value = 1 << 6;
        }
        if at & 0x7_ffff == UNIT_CONTROL {
            value |= m.sticky;
        }
        if at & 0x7_ffff == UNIT_STATUS {
            let control = at - UNIT_STATUS + UNIT_CONTROL;
            if m.registers.get(&control).unwrap_or(&0) & 0x1000 != 0 {
                value |= 0x10;
            } else if m.winding > 0 {
                m.winding -= 1;
                value |= 0x10;
            }
        }
        m.made.push(('r', at, 8, value, stores));
        value
    }
    fn write16(&mut self, at: u64, value: u16) {
        self.put(at, 2, value.into());
    }
    fn write32(&mut self, at: u64, value: u32) {
        self.put(at, 4, value.into());
    }
    fn write64(&mut self, at: u64, value: u64) {
        let stores = self.memory.stores.borrow().len();
        let mut m = self.model.borrow_mut();
        m.made.push(('w', at, 8, value, stores));
        let unit = at & !0x7_ffff;
        if at - unit == UNIT_CONTROL
            && value & 0x1000 == 0
            && m.registers.get(&at).unwrap_or(&0) & 0x1000 != 0
        {
            m.winding = m.winds;
        }
        if at - unit == UNIT_STATUS {
            // Written as one to clear.
            let now = *m.registers.get(&at).unwrap_or(&0);
            m.registers.insert(at, now & !value);
            return;
        }
        m.registers.insert(at, value);
        if at - unit == UNIT_CONTROL && value & 4 != 0 && !m.logs.is_empty() {
            let log = m.registers[&(unit + 0x10)] & 0xf_ffff_ffff_f000;
            let mut tail = 0;
            for event in core::mem::take(&mut m.logs) {
                self.memory.put_words(log + tail, &event);
                tail += 16;
            }
            m.registers.insert(unit + 0x2018, tail);
        }
        let on = m.registers.get(&(unit + UNIT_CONTROL)).unwrap_or(&0) & 0x1001 == 0x1001;
        if at - unit != UNIT_TAIL || !on {
            return;
        }
        // The unit reads the commands up to the new tail, and
        // answers a wait that asks for a word to be written.
        let buffer = m.registers[&(unit + 8)] & 0xf_ffff_ffff_f000;
        let mut head = *m.registers.get(&(unit + UNIT_HEAD)).unwrap_or(&0);
        while head != value {
            let first = self.memory.load(buffer + head);
            let second = self.memory.load(buffer + head + 8);
            if first >> 60 == 1 && first & 1 == 1 && !m.mute {
                self.memory.put_words(first & 0xf_ffff_ffff_fff8, &[second]);
            }
            head = (head + 16) & 0xff0;
        }
        m.registers.insert(unit + UNIT_HEAD, head);
    }
}

struct Machine {
    memory: Memory,
    /// The devices' registers.
    wires: Wires,
    /// What the masks of the two old interrupt controllers read
    /// once they were told to mask every line.
    old: [u8; 2],
    /// The vector a test image has pins opened to.
    opened: Option<u8>,
    /// From which look at the flag on the boot core takes
    /// interrupts, if it ever does, and how often it was looked at.
    interrupts_from: Option<u32>,
    flag_looks: Cell<u32>,
    /// Whether this is a build that runs without an IOMMU.
    without_iommu: bool,
    direct: u64,
    /// Words read through the window on the firmware's tables.
    window_reads: Cell<u32>,
    /// The page attribute table.
    pat: u64,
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
    /// A processor whose count of time goes on by the first at every
    /// reading, and whose timer that counts down makes the second
    /// counts in a million of those, and in every measurement after
    /// the first the third more.
    ticks: Option<(u64, u64, u64)>,
    ticked: Cell<u64>,
    /// A machine that is slow to read the timer: of every so many
    /// readings of its count only the last is quick, and each other
    /// takes this many counts of the time counter before it answers.
    /// And how many readings there were.
    stalls: Cell<(u64, u64, u64)>,
    /// When the timer was last started, and how often.
    ticking: Cell<(u64, u64)>,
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
    /// What the processor says of its time counter (leaf 0x15), if
    /// it has that leaf.
    time_leaf: Option<[u32; 4]>,
    /// The number this processor has at its interrupt controller.
    apic: u32,
    /// What a hypervisor says of the time counter, in kHz, if the
    /// processor runs under one.
    hosted_khz: Option<u32>,
    /// How many address bits the processor says it has.
    width: u32,
    /// The power management timer: its port, how often the time
    /// counter counts in a second, and how many nanoseconds a look
    /// at either clock takes.
    power: Option<(u16, u64, u64)>,
    /// Nanoseconds gone by on those clocks, and looks at them.
    nanos: Cell<u64>,
    clock_looks: Cell<u64>,
    /// The pages the image asks for: shared, and for each core.
    state: (u64, u64),
    /// Each time the processor was told of its tables: where the
    /// segment table and the interrupt table are, and how many
    /// stores had been made.
    loaded: Vec<(u64, u64, usize)>,
    /// The registers of the ways in, as written, with how many
    /// tables had been loaded then; and one that does not take its
    /// value.
    ways_in: std::collections::BTreeMap<u32, (u64, usize)>,
    way_in_stuck: Option<u32>,
    /// The interrupt controller's registers, and every write to
    /// them with how many tables had been loaded then; bits of its
    /// base register that do not stay set.
    controller: std::collections::BTreeMap<u32, u64>,
    controller_writes: Vec<(u32, u64, usize)>,
    controller_lost: u64,
    /// The microcode's revision and the memory type ranges, where
    /// the processor has them (it says so in leaf 1).
    ranges: std::collections::BTreeMap<u32, u64>,
    has_ranges: bool,
    /// How often the caches were emptied.
    flushes: u32,
}

/// The interrupt controller's registers: its base, and those it has
/// as registers once it is in that mode.
fn controllers(number: u32) -> bool {
    number == apic::msr::BASE || number == apic::msr::DEADLINE || (0x800..0x900).contains(&number)
}

/// The registers [`columen_hal::alike`] compares, but the page
/// attribute table.
fn compared(number: u32) -> bool {
    use columen_hal::alike::msr;
    number == msr::REVISION
        || number == msr::CAPABILITY
        || number == msr::DEFAULT
        || msr::FIXED.contains(&number)
        || (msr::VARIABLE..msr::VARIABLE + 64).contains(&number)
}

/// The microcode's revision and the memory type ranges as firmware
/// sets them on a small machine: two variable ranges, the fixed
/// ones, everything else written back.
fn usual_ranges() -> std::collections::BTreeMap<u32, u64> {
    use columen_hal::alike::msr;
    let mut ranges = std::collections::BTreeMap::new();
    ranges.insert(msr::REVISION, 0x0b40_4023);
    ranges.insert(msr::CAPABILITY, 1 << 10 | 1 << 8 | 2);
    ranges.insert(msr::DEFAULT, 0xc06);
    for (n, register) in msr::FIXED.into_iter().enumerate() {
        ranges.insert(register, 0x0606_0606_0606_0606 ^ n as u64);
    }
    for (n, word) in [0xc000_0000u64, 0xf_c000_0800, 0x8000_0000, 0xf_8000_0800]
        .into_iter()
        .enumerate()
    {
        ranges.insert(msr::VARIABLE + n as u32, word);
    }
    ranges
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
            control::PAT => self.pat,
            extended::SUPERVISOR => self.supervisor,
            n if WAYS_IN.contains(&n) => self.ways_in.get(&n).map_or(0x5a5a, |w| w.0),
            // The controller says its number only in the mode that
            // has registers.
            apic::msr::ID => {
                let base = self.controller.get(&apic::msr::BASE).copied().unwrap_or(0);
                assert_eq!(base & (apic::ENABLED | apic::X2), apic::ENABLED | apic::X2);
                u64::from(self.apic)
            }
            apic::msr::CURRENT if self.ticks.is_some() => {
                let (_, per, more) = self.ticks.unwrap_or((0, 0, 0));
                let (every, takes, reads) = self.stalls.get();
                self.stalls.set((every, takes, reads + 1));
                if every != 0 && (reads + 1) % every != 0 {
                    self.ticked.set(self.ticked.get() + takes);
                }
                let (since, starts) = self.ticking.get();
                let gone = (self.ticked.get() - since) * (per + more * (starts - 1)) / 1_000_000;
                u64::from(u32::MAX) - gone
            }
            n if controllers(n) => self.controller.get(&n).copied().unwrap_or(0),
            n if compared(n) => *self
                .ranges
                .get(&n)
                .unwrap_or_else(|| panic!("register {n:#x} read, and the processor has none")),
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
            n if controllers(n) => {
                if n == apic::msr::INITIAL && value != 0 {
                    let (_, starts) = self.ticking.get();
                    self.ticking.set((self.ticked.get(), starts + 1));
                }
                self.controller_writes.push((n, value, self.loaded.len()));
                let lost = if n == apic::msr::BASE {
                    self.controller_lost
                } else {
                    0
                };
                self.controller.insert(n, value & !lost);
            }
            n if compared(n) && n != columen_hal::alike::msr::CAPABILITY => {
                assert!(self.ranges.insert(n, value).is_some(), "{n:#x} written");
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
    type Raw = Wires;
    fn msr_if_there(&self, number: u32) -> Option<u64> {
        Some(control::Registers::msr(self, number))
    }
    fn set_msr_if_taken(&mut self, which: columen_hal::features::Refusable, value: u64) -> bool {
        control::Registers::set_msr(self, which.number(), value);
        true
    }
    fn words(&self) -> Memory {
        self.memory.clone()
    }
    fn devices(&mut self) -> Wires {
        self.wires.clone()
    }
    fn without_iommu(&self) -> bool {
        self.without_iommu
    }
    fn interrupts_on(&self) -> bool {
        // On from the given look on, counted from nought.
        let look = self.flag_looks.get();
        self.flag_looks.set(look + 1);
        self.interrupts_from.is_some_and(|from| look >= from)
    }
    fn old_controllers(&mut self) -> [u8; 2] {
        let stores = self.memory.stores.borrow().len();
        let mut m = self.wires.model.borrow_mut();
        m.made.push(('p', 0, 0, 0, stores));
        self.old
    }
    fn opened_pins(&self) -> Option<u8> {
        self.opened
    }
    fn direct(&self) -> u64 {
        self.direct
    }
    /// As the processor reads there: through the tables as they are
    /// now, and only what is mapped to be read and nothing else.
    fn through_window(&self, at: u64) -> u64 {
        let tables = Loader {
            memory: self.memory.clone(),
            next: 0,
        };
        let found = paging::walk(&tables, ROOT_TABLE, paging::WINDOW + at)
            .unwrap_or_else(|| panic!("{at:#x} read through the window, and nothing is there"));
        assert_eq!(found.phys, at);
        assert!(!found.write && !found.run && !found.user && !found.global);
        self.window_reads.set(self.window_reads.get() + 1);
        self.memory.load(at)
    }
    fn cpuid(&self, leaf: u32, subleaf: u32) -> [u32; 4] {
        let mut r = match leaf {
            0 => [if self.time_leaf.is_some() { 0x15 } else { 0xd }, 0, 0, 0],
            0x15 if self.time_leaf.is_some() => self.time_leaf.unwrap_or([0; 4]),
            0x4000_0000 if self.hosted_khz.is_some() => [0x4000_0010, 0, 0, 0],
            0x4000_0010 => [self.hosted_khz.unwrap_or(0), 0, 0, 0],
            1 => [
                0,
                self.apic << 24,
                1 << 21
                    | 1 << 24
                    | 1 << 26
                    | 1 << 28
                    | 1 << 30
                    | if self.hosted_khz.is_some() {
                        1 << 31
                    } else {
                        0
                    },
                1 << 4
                    | 1 << 5
                    | 1 << 9
                    | 1 << 13
                    | 1 << 16
                    | if self.has_ranges { 1 << 12 } else { 0 },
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
            0x8000_0008 => [self.width, 1 << 12, 0, 0],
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
        if let Some((step, _, _)) = self.ticks {
            self.ticked.set(self.ticked.get() + step);
            return self.ticked.get();
        }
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
    fn flush_caches(&mut self) {
        self.flushes += 1;
    }
    fn load_tables(&mut self, segments: u64, interrupts: u64) {
        let stores = self.memory.stores.borrow().len();
        self.loaded.push((segments, interrupts, stores));
    }
    fn spare(&self) -> bool {
        self.spare
    }
    fn state(&self) -> (u64, u64) {
        self.state
    }
    fn power_timer(&mut self, port: u16) -> Option<u32> {
        let (at, _, step) = self.power?;
        self.clock_looks.set(self.clock_looks.get() + 1);
        self.nanos.set(self.nanos.get() + step);
        // Another port is no timer: it reads as a wire with nothing
        // on it.
        if port != at {
            return Some(u32::MAX);
        }
        // 24 bits, and it goes round inside the first measurement.
        let count = u128::from(self.nanos.get()) * 3_579_545 / 1_000_000_000;
        Some((count as u32).wrapping_add(0x00ff_ffff - 100_000) & 0x00ff_ffff)
    }
    fn counter(&mut self) -> u64 {
        let Some((_, hz, step)) = self.power else {
            return 0;
        };
        self.clock_looks.set(self.clock_looks.get() + 1);
        self.nanos.set(self.nanos.get() + step);
        (u128::from(self.nanos.get()) * u128::from(hz) / 1_000_000_000) as u64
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

/// The table of processors and of one I/O interrupt controller with
/// its registers at `io_apic`.
fn processors_table(processors: u8, io_apic: u64) -> Vec<u8> {
    let mut body = (LOCAL_APIC as u32).to_le_bytes().to_vec();
    body.extend_from_slice(&1u32.to_le_bytes());
    for id in 0..processors {
        body.extend_from_slice(&[0, 8, id, id, 1, 0, 0, 0]);
    }
    body.extend_from_slice(&[1, 12, 0, 0]);
    body.extend_from_slice(&(io_apic as u32).to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    table(b"APIC", &body)
}

/// The firmware's tables: a root pointer, a root table and, unless
/// left out, a MADT with `processors` processors and one I/O
/// interrupt controller; then whatever other tables are given.
fn firmware(memory: &Memory, processors: u8, madt: bool) {
    firmware_with(memory, processors, madt, &[]);
}

fn firmware_with(memory: &Memory, processors: u8, madt: bool, others: &[Vec<u8>]) {
    firmware_at(memory, ACPI, processors, madt, others);
}

/// The same tables from `base` on.
fn firmware_at(memory: &Memory, base: u64, processors: u8, madt: bool, others: &[Vec<u8>]) {
    let apic = processors_table(processors, IO_APIC);
    let (xsdt_at, apic_at) = (base + 0x40, base + 0x100);
    let mut entries: Vec<u8> = if madt {
        apic_at.to_le_bytes().to_vec()
    } else {
        Vec::new()
    };
    for (n, other) in others.iter().enumerate() {
        let at = base + 0x1000 * (n as u64 + 1);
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
    memory.put(base, &root);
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

/// The kernel's half as it is now, which is as it was `before` the
/// boot but for the one entry the device region hangs at: the boot
/// made that.
fn kept_half(memory: &Memory, before: &[u64]) -> Vec<u64> {
    let devices = (paging::DEVICES >> 39 & 0xff) as usize;
    let mut now = upper_half(memory);
    assert_eq!(before[devices], 0);
    assert_ne!(now[devices], 0);
    let made = std::mem::take(&mut now[devices]);
    assert_eq!(now, before);
    now[devices] = made;
    now
}

/// The one entry of the loader's tables the kernel writes after it
/// has emptied the lower half: where its own region hangs, in the
/// table the image's addresses are in.
fn own_region_entry(memory: &Memory) -> u64 {
    let table = memory.load(ROOT_TABLE + 511 * 8) & paging::bit::ADDRESS;
    table + (paging::OWN >> 30 & 0x1ff) * 8
}

fn machine(map: &[Region], processors: u8) -> Machine {
    machine_with_tables_at(map, processors, ACPI)
}

/// A machine whose firmware keeps its tables from `acpi` on.
fn machine_with_tables_at(map: &[Region], processors: u8, acpi: u64) -> Machine {
    let memory = Memory::default();
    let h = Handover {
        map: MAP,
        entries: map.len() as u64,
        acpi_root: acpi,
        root_table: ROOT_TABLE,
        direct: DIRECT,
        kernel_seed: [11, 12, 13, 14],
        task_seed: [21, 22, 23, 24],
        seeded: true,
        task: 0,
        task_bytes: 0,
    };
    memory.put_words(HANDOVER, &h.words());
    for (n, r) in map.iter().enumerate() {
        memory.put_words(MAP + n as u64 * 32, &entry_words(r));
    }
    tables(&memory, map);
    firmware_at(&memory, acpi, processors, true, &[]);
    let wires = Wires {
        memory: memory.clone(),
        model: Rc::default(),
    };
    wires
        .model
        .borrow_mut()
        .chips
        .insert(IO_APIC, Chip::with_pins(24));
    Machine {
        wires,
        old: [0xff; 2],
        opened: None,
        interrupts_from: None,
        flag_looks: Cell::new(0),
        without_iommu: true,
        memory,
        direct: DIRECT,
        window_reads: Cell::new(0),
        pat: control::PAT_RESET,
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
        ticks: None,
        ticked: Cell::new(0),
        stalls: Cell::new((0, 0, 0)),
        ticking: Cell::new((0, 0)),
        reloads: 0,
        stores_at_reload: 0,
        loaded: Vec::new(),
        xcr0: 1,
        xcr0_lost: 0,
        supervisor: 0x1800,
        spare: false,
        time_leaf: None,
        apic: 0,
        power: None,
        hosted_khz: None,
        width: 0x3024,
        nanos: Cell::new(0),
        clock_looks: Cell::new(0),
        state: (0, 0),
        ways_in: std::collections::BTreeMap::new(),
        way_in_stuck: None,
        // As firmware leaves it: on, in the mode that is memory,
        // six local vectors.
        controller: [
            (apic::msr::BASE, apic::ENABLED | 1 << 8 | 0xfee0_0000),
            (apic::msr::VERSION, 5 << 16 | 0x14),
        ]
        .into_iter()
        .collect(),
        controller_writes: Vec::new(),
        controller_lost: 0,
        ranges: usual_ranges(),
        has_ranges: true,
        flushes: 0,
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
    let upper = kept_half(&m.memory, &upper);
    assert_eq!(m.reloads, 1);
    assert_eq!(m.stores_at_reload, 256);
    // EFER, CR4, CR0, then XCR0 and the supervisor state register,
    // then the eight of the ways in, then the interrupt
    // controller's nine: its base, six local vectors, the priority
    // and the spurious vector; then the timer's two.
    assert_eq!(m.register_writes, 5 + 8 + 9 + 2);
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
    let devices = ROOT_TABLE + (paging::DEVICES >> 39 & 0x1ff) * 8;
    assert_ne!(m.memory.load(devices), 0);
    for at in stores
        .iter()
        .skip(256)
        .filter(|at| !own.contains(at) && **at != devices)
    {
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

/// Where the firmware of the tests below keeps its tables when it
/// keeps them outside what its map calls memory.
const ELSEWHERE: u64 = 0x2000_0000;

/// The entries of the top table that lead into the window.
fn window_entries(memory: &Memory) -> Vec<u64> {
    let first = paging::WINDOW >> 39 & 0x1ff;
    (first..first + 64)
        .map(|i| memory.load(ROOT_TABLE + i * 8))
        .collect()
}

/// Firmware that keeps its tables in memory its map calls reserved:
/// they are read through the window, a page at a time and read-only
/// (the machine's `through_window` looks at each read), and when the
/// boot is done nothing leads there, the processor was told so, the
/// pages of the window's tables are written down as taken, and the
/// tables' own pages were never written and are in no block.
#[test]
fn tables_the_firmware_keeps_in_reserved_memory_are_read_through_a_window_that_is_gone_after() {
    let mut map = usual_map();
    map.push(region(ELSEWHERE, 0x1_0000, 0));
    let mut m = machine_with_tables_at(&map, 3, ELSEWHERE);
    // Nothing of them is where tables usually are.
    assert_eq!(m.memory.load(ACPI), 0);
    let upper = upper_half(&m.memory);
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(!log.contains("STOP"), "{log}");
    assert_eq!(b.facts.processors, 3);
    assert!(m.window_reads.get() > 36 / 8);
    // One page: the root pointer, the root table and the one table.
    assert!(
        log.contains(
            "columen: 1 pages of the firmware's tables were read where its map names no memory"
        ),
        "{log}"
    );
    assert!(window_entries(&m.memory).iter().all(|e| *e == 0));
    kept_half(&m.memory, &upper);
    let tables = Loader {
        memory: m.memory.clone(),
        next: 0,
    };
    assert!(paging::walk(&tables, ROOT_TABLE, paging::WINDOW + ELSEWHERE).is_none());
    // Told twice: when the loader's addresses went, and when the
    // window did, after the store that took it out.
    assert_eq!(m.reloads, 2);
    let stores = m.memory.stores.borrow();
    let first = ROOT_TABLE + (paging::WINDOW >> 39 & 0x1ff) * 8;
    let dropped = stores.iter().rposition(|s| *s == first).unwrap();
    assert!(dropped < m.stores_at_reload);
    assert!(!stores
        .iter()
        .any(|s| (ELSEWHERE..ELSEWHERE + 0x1_0000).contains(s)));
    drop(stores);
    // The window's tables are the kernel's for good, and said so.
    let taken = &b.told.taken[..b.told.taken_count];
    let window = taken
        .iter()
        .filter(|t| t.why == columen_abi::boot::Why::Tables.raw())
        .find(|t| t.bytes == columen_kernel::window::TABLES * 0x1000)
        .unwrap_or_else(|| panic!("{taken:?}"));
    let f = b.facts;
    assert_eq!(f.free, free_of(&map).bytes());
    assert_eq!(f.free, f.taken + f.handed + f.lost);
    for block in &b.told.memory[..b.told.memory_count] {
        let (base, end) = (block.base, block.base + (1u64 << block.bits));
        assert!(end <= window.base || base >= window.base + window.bytes);
        assert!(end <= ELSEWHERE || base >= ELSEWHERE + 0x1_0000);
    }
}

/// A table is read through the window only where the map says
/// reserved. Where it names a device's registers, a kind this kernel
/// has not heard of, nothing at all, or reserved memory among the
/// processor's and the board's fixed registers, the boot stops, no
/// word is read there and no table is made for it.
#[test]
fn a_table_among_a_devices_registers_is_refused_and_nothing_is_mapped() {
    for (what, at, kind) in [
        ("a device's registers", ELSEWHERE, Some(11u32)),
        ("registers by port", ELSEWHERE, Some(12)),
        ("unusable memory", ELSEWHERE, Some(8)),
        ("persistent memory", ELSEWHERE, Some(14)),
        ("a kind unheard of", ELSEWHERE, Some(0x7000_0001)),
        ("nothing in the map", ELSEWHERE, None),
        ("reserved among the fixed registers", 0xfed0_0000, Some(0)),
    ] {
        let mut map = usual_map();
        // The usual map calls the fixed registers ordinary memory.
        map.retain(|r| r.base != 0xfeb0_0000);
        if let Some(kind) = kind {
            map.push(region(at, 0x1_0000, kind));
        }
        let mut m = machine_with_tables_at(&map, 2, at);
        let upper = upper_half(&m.memory);
        let made = m.memory.stores.borrow().len();
        let (booted, log) = run(&mut m);
        assert!(
            matches!(
                booted,
                Err(Stopped::Firmware(columen_hal::acpi::Error::NotMemory(a))) if a == at
            ),
            "{what}: {log}"
        );
        assert!(
            log.contains("STOP firmware tables refused"),
            "{what}: {log}"
        );
        assert_eq!(m.window_reads.get(), 0, "{what}");
        assert_eq!(upper_half(&m.memory), upper, "{what}");
        // Only the loader's addresses were taken out; no page was
        // zeroed for a table and none taken for one.
        assert_eq!(m.memory.stores.borrow().len(), made + 256, "{what}");
        assert_eq!(m.reloads, 1, "{what}");
    }
}

/// Reserved says too little: firmware calls a device's registers so
/// as well. If what was read as a table lies in registers the tables
/// themselves name, here a range of PCI configuration space, the boot
/// stops, with the window gone.
#[test]
fn a_table_that_lies_in_registers_the_tables_name_stops_the_boot() {
    let mut map = usual_map();
    map.push(region(ELSEWHERE, 0x10_0000, 0));
    let mut m = machine_with_tables_at(&map, 2, ELSEWHERE);
    // Configuration space for bus 0 of segment 0: the megabyte the
    // tables are in.
    let mut mcfg = vec![0u8; 8];
    mcfg.extend_from_slice(&ELSEWHERE.to_le_bytes());
    mcfg.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
    firmware_at(&m.memory, ELSEWHERE, 2, true, &[table(b"MCFG", &mcfg)]);
    let (booted, log) = run(&mut m);
    assert_eq!(
        booted.err(),
        Some(Stopped::Firmware(columen_hal::acpi::Error::NotMemory(
            ELSEWHERE
        ))),
        "{log}"
    );
    assert!(
        log.contains("STOP a table of the firmware's lies in the registers at 0x20000000"),
        "{log}"
    );
    assert!(m.window_reads.get() > 0);
    assert!(window_entries(&m.memory).iter().all(|e| *e == 0));
    assert_eq!(m.reloads, 2);

    // The same tables with configuration space elsewhere boot.
    let mut m = machine_with_tables_at(&map, 2, ELSEWHERE);
    let mut mcfg = vec![0u8; 8];
    mcfg.extend_from_slice(&0xe000_0000u64.to_le_bytes());
    mcfg.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
    firmware_at(&m.memory, ELSEWHERE, 2, true, &[table(b"MCFG", &mcfg)]);
    let (booted, log) = run(&mut m);
    assert!(booted.is_ok(), "{log}");
    assert!(
        log.contains("columen: 2 pages of the firmware's tables"),
        "{log}"
    );
}

/// Registers that a table names are let in by no read after it. To
/// find a table the first four bytes of every table the root table
/// lists are read, so a later table that begins in such registers
/// has had those bytes read and the boot stops when the registers
/// are named; one that only reaches into them is read no further.
#[test]
fn registers_a_table_names_are_never_let_in_afterwards() {
    let mut map = usual_map();
    map.push(region(ELSEWHERE, 0x20_0000, 0));
    // The I/O interrupt controller's registers are said to be a
    // page that the table of configuration space reaches into from
    // the page before.
    let registers = ELSEWHERE + 0x8000;
    let begins = registers - 0x100;
    let mut mcfg = vec![0u8; 8];
    for _ in 0..0x40 {
        mcfg.extend_from_slice(&0xe000_0000u64.to_le_bytes());
        mcfg.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
    }
    let reaching = |at: u64| {
        let mut m = machine_with_tables_at(&map, 2, ELSEWHERE);
        m.memory
            .put(ELSEWHERE + 0x100, &processors_table(2, registers));
        m.memory.put(at, &table(b"MCFG", &mcfg));
        let mut entries = (ELSEWHERE + 0x100).to_le_bytes().to_vec();
        entries.extend_from_slice(&at.to_le_bytes());
        m.memory.put(ELSEWHERE + 0x40, &table(b"XSDT", &entries));
        // The machine fails a read through the window of a page
        // that is not mapped there: a boot that only stops shows
        // that no such read was made.
        let (booted, log) = run(&mut m);
        (booted.map(|_| ()), log, m)
    };
    let (booted, log, m) = reaching(begins);
    assert!(
        matches!(
            booted,
            Err(Stopped::Firmware(columen_hal::acpi::Error::NotMemory(a)))
                if (begins..registers + 0x1000).contains(&a)
        ),
        "{log}"
    );
    // The tables' own page and the one the table begins on.
    assert!(
        log.contains("columen: 2 pages of the firmware's tables"),
        "{log}"
    );
    assert!(window_entries(&m.memory).iter().all(|e| *e == 0));

    // A table that begins in the registers: its first bytes were read
    // to see what it is, and the boot stops when the registers are
    // named.
    let (booted, log, m) = reaching(registers);
    assert_eq!(
        booted,
        Err(Stopped::Firmware(columen_hal::acpi::Error::NotMemory(
            registers
        ))),
        "{log}"
    );
    assert!(window_entries(&m.memory).iter().all(|e| *e == 0));

    // The same table elsewhere is read whole, and is refused for what
    // it says (more ranges than the kernel keeps), not for where it is.
    let (booted, log, _) = reaching(ELSEWHERE + 0x3000 - 0x100);
    assert!(
        !matches!(
            booted,
            Err(Stopped::Firmware(columen_hal::acpi::Error::NotMemory(_)))
        ),
        "{log}"
    );
    assert!(
        log.contains("columen: 3 pages of the firmware's tables"),
        "{log}"
    );

    // The controller's registers are said to be the page the tables
    // themselves are on, which was read to learn it: stopped there.
    let mut m = machine_with_tables_at(&map, 2, ELSEWHERE);
    m.memory
        .put(ELSEWHERE + 0x100, &processors_table(2, ELSEWHERE));
    let (booted, log) = run(&mut m);
    assert_eq!(
        booted.err(),
        Some(Stopped::Firmware(columen_hal::acpi::Error::NotMemory(
            ELSEWHERE
        ))),
        "{log}"
    );
    assert!(window_entries(&m.memory).iter().all(|e| *e == 0));
}

/// A machine whose page attribute table is not the one the kernel's
/// page tables rely on is refused before anything is written.
#[test]
fn a_page_attribute_table_that_is_not_the_usual_one_stops_the_boot() {
    let mut m = machine(&usual_map(), 2);
    // Entry 3 write-combining: an uncached page would be cached.
    m.pat = control::PAT_RESET | 1 << 24;
    let (booted, log) = run(&mut m);
    assert!(
        matches!(
            booted,
            Err(Stopped::Control(control::Refused::Pat(p))) if p == m.pat
        ),
        "{booted:?} {log}",
        booted = booted.as_ref().err()
    );
    assert!(m.memory.stores.borrow().is_empty());
    assert_eq!(m.register_writes, 0);
}

/// The window has room for so much and no more: tables in more
/// pieces of reserved memory than it keeps note of are refused, and
/// what was mapped until then is gone.
#[test]
fn the_window_keeps_note_of_all_it_lets_in_or_lets_no_more_in() {
    let pieces = columen_kernel::window::MOST_RANGES as u64 + 1;
    let mut map = usual_map();
    map.push(region(ELSEWHERE, 0x100_0000, 0));
    let tables: Vec<Vec<u8>> = (0..pieces).map(|_| table(b"OEMX", &[0; 8])).collect();
    // Every other page, so that no two touch.
    let place = |n: u64| ELSEWHERE + 0x2000 * (n + 1);
    let run_with = |count: u64| {
        let mut m = machine_with_tables_at(&map, 2, ELSEWHERE);
        // The root table names the processors' table and `count`
        // others, each on a page of its own.
        let mut entries = (ELSEWHERE + 0x100).to_le_bytes().to_vec();
        for n in 0..count {
            entries.extend_from_slice(&place(n).to_le_bytes());
            m.memory.put(place(n), &tables[n as usize]);
        }
        m.memory.put(ELSEWHERE + 0x40, &table(b"XSDT", &entries));
        let (booted, log) = run(&mut m);
        (booted.map(|_| ()), log, m)
    };
    // One range for the first page, one for each other table.
    let (booted, log, m) = run_with(pieces - 2);
    assert!(booted.is_ok(), "{log}");
    assert!(
        log.contains(&format!(
            "columen: {} pages of the firmware's tables",
            pieces - 1
        )),
        "{log}"
    );
    assert!(window_entries(&m.memory).iter().all(|e| *e == 0));
    let (booted, log, m) = run_with(pieces - 1);
    assert!(
        matches!(
            booted,
            Err(Stopped::Firmware(columen_hal::acpi::Error::NotMemory(_)))
        ),
        "{log}"
    );
    assert!(window_entries(&m.memory).iter().all(|e| *e == 0));
    assert_eq!(m.reloads, 2);
}

/// The window by itself: it lets in what the map calls reserved and
/// nothing the map also calls memory, takes its own pages from free
/// memory once, and has an end.
#[test]
fn the_window_lets_in_reserved_pages_that_are_no_memory_up_to_its_bound() {
    use columen_kernel::window::{Window, MOST_PAGES, TABLES};
    let ram = region(0x10_0000, 0x100_0000, CONVENTIONAL);
    // The firmware says reserved of 8 MiB, the first page of which
    // it also calls memory: that page is not reserved.
    let also = region(ELSEWHERE, 0x1000, 9);
    let map = [ram, also, region(ELSEWHERE, 0x80_0000, 0)];
    let memory = Memory::default();
    let mapped = Free::mapped(map.iter().copied()).unwrap();
    let reserved = Free::reserved(map.iter().copied()).unwrap();
    assert!(!reserved.holds(ELSEWHERE, 0x1000) && mapped.holds(ELSEWHERE, 0x1000));
    let mut free = Free::from_map(&[ram]).unwrap();
    let before = free.bytes();
    let root = free.take(0x1000, 0x1000).unwrap();
    let mut w = Window::new(memory.clone(), &mapped, reserved, root);
    assert!(!w.open(&mut free, ELSEWHERE), "memory let into the window");
    assert!(!w.open(&mut free, ELSEWHERE - 0x1000));
    assert!(!w.open(&mut free, ELSEWHERE + 0x80_0000));
    assert!(!w.open(&mut free, 0x10_0000));
    // Nothing was taken for a page that was not let in.
    assert_eq!((w.tables(), w.pages()), (None, 0));
    assert_eq!(free.bytes(), before - 0x1000);
    assert!(memory.stores.borrow().is_empty());

    let first = ELSEWHERE + 0x1000;
    for n in 0..MOST_PAGES {
        assert!(w.open(&mut free, first + n * 0x1000), "page {n}");
    }
    assert_eq!(w.pages(), MOST_PAGES);
    assert_eq!(free.bytes(), before - 0x1000 - TABLES * 0x1000);
    assert!(!w.open(&mut free, first + MOST_PAGES * 0x1000));
    // One that is in already is in, and costs nothing.
    assert!(w.open(&mut free, first));
    assert_eq!(w.pages(), MOST_PAGES);
    assert_eq!(
        w.opened().collect::<Vec<_>>(),
        [(first, first + MOST_PAGES * 0x1000)]
    );
    assert!(w.touches(first + 0x800, 1) && w.touches(0, first + 1));
    assert!(!w.touches(0, first) && !w.touches(first + MOST_PAGES * 0x1000, 0x1000));
    // Its tables lie in the pages it took, and every page it wrote
    // is one of them or the top table.
    let tables = w.tables().unwrap();
    assert!(memory.stores.borrow().iter().all(
        |s| (tables..tables + TABLES * 0x1000).contains(s) || (root..root + 0x1000).contains(s)
    ));
    let walker = Loader {
        memory: memory.clone(),
        next: 0,
    };
    let found = paging::walk(&walker, root, paging::WINDOW + first + 0x18).unwrap();
    assert_eq!(found.phys, first + 0x18);
    // What a table names as registers is let in no more; if it was
    // let in already, that is said.
    let mut small = Window::new(
        memory.clone(),
        &mapped,
        Free::reserved(map.iter().copied()).unwrap(),
        root,
    );
    assert!(small.never(first + 0x3000, 0x2000));
    assert!(small.open(&mut free, first + 0x2000));
    assert!(!small.open(&mut free, first + 0x3000));
    assert!(!small.open(&mut free, first + 0x4000));
    assert!(small.open(&mut free, first + 0x5000));
    assert!(!small.never(first + 0x5800, 8));
    assert!(w.close());
    assert!(paging::walk(&walker, root, paging::WINDOW + first).is_none());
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
    // One more entry of the loader's top table is written: where the
    // device region hangs.
    let own = own_region_entry(&m.memory);
    let devices = ROOT_TABLE + (paging::DEVICES >> 39 & 0x1ff) * 8;
    for at in m.memory.stores.borrow().iter().skip(256) {
        assert!(
            free.holds(*at, 8) || *at == own || *at == devices,
            "a store to {at:x}"
        );
    }

    // The kernel reaches the unit's registers and that range of
    // configuration space, each address at its own place in the
    // device region, and nothing beside either (design point H5-15):
    // not bus 0 and bus 3, though a page of 2 MiB would hold them.
    assert!(
        log.contains(
            "columen: kernel's registers: 1 iommus, 1 config spaces, 1 pin controllers, 641 pages\n"
        ),
        "{log}"
    );
    let l = Loader {
        memory: m.memory.clone(),
        next: 0,
    };
    for (at, there) in [
        (ECAM, false),
        (ECAM + 0xf_f000, false),
        (ECAM + 0x10_0000, true),
        (ECAM + 0x2f_f000, true),
        (ECAM + 0x30_0000, false),
        (IOMMU - 0x1000, false),
        (IOMMU, true),
        (IOMMU + 0x7_f000, true),
        (LOCAL_APIC, false),
        // The interrupt controller's page follows the unit's
        // registers on this machine.
        (IO_APIC, true),
        (IO_APIC + 0x1000, false),
        (ASKED, false),
    ] {
        let found = paging::walk(&l, ROOT_TABLE, paging::DEVICES + at);
        assert_eq!(found.is_some(), there, "{at:#x}");
        if let Some(f) = found {
            assert_eq!(
                (f.phys, f.write, f.run, f.user, f.global, f.bytes),
                (at, true, false, false, true, 0x1000)
            );
        }
    }
    // The page every later top table is copied from has that entry:
    // an address space made after this reaches the registers as the
    // boot's does (review finding C-H5-2).
    let upper = upper_half(&m.memory);
    let entry = upper[(paging::DEVICES >> 39 & 0xff) as usize];
    assert_ne!(entry, 0);
    let stores = m.memory.stores.borrow();
    let template: Vec<u64> = stores
        .iter()
        .copied()
        .filter(|at| {
            at % 0x1000 == 0 && (0..256).all(|i| m.memory.load(at + i * 8) == upper[i as usize])
        })
        .collect();
    assert_eq!(template.len(), 1, "{template:x?}");
}

/// The registers the kernel drives must be registers the processor
/// can name: a unit above its address bits stops the boot (H5-13).
#[test]
fn registers_above_the_processors_address_bits_stop_the_boot() {
    let mut m = machine(&usual_map(), 2);
    let mut ivrs = vec![0u8; 12];
    let mut ivhd = vec![0u8; 24 + 8];
    ivhd[0] = 0x10;
    ivhd[2..4].copy_from_slice(&32u16.to_le_bytes());
    ivhd[4..6].copy_from_slice(&2u16.to_le_bytes());
    ivhd[6..8].copy_from_slice(&0x40u16.to_le_bytes());
    // This machine's processor has 36 address bits; the unit ends
    // just above them.
    ivhd[8..16].copy_from_slice(&((1u64 << 36) - 0x4_0000).to_le_bytes());
    ivrs.extend_from_slice(&ivhd);
    firmware_with(&m.memory, 2, true, &[table(b"IVRS", &ivrs)]);
    let (r, log) = run(&mut m);
    assert!(
        matches!(r, Err(Stopped::Firmware(_))),
        "{:?}\n{log}",
        r.err()
    );
    assert!(
        log.contains("STOP the firmware names registers at 0xffffc0000, 0x80000 bytes, and the processor has 36 address bits"),
        "{log}"
    );
    assert!(!log.contains("boot ok"));
}

/// A processor whose timer cannot be set by a count of the time
/// counter (review finding C-T-7): the kernel boots all the same,
/// with the timer that counts down, whose rate it measures three
/// times against the counter and takes the lowest of. A rate that
/// does not measure the same, or a counter whose own rate nobody
/// knows, stops the boot: a timer is never set by a guess.
#[test]
fn a_processor_whose_timer_counts_down_has_its_rate_measured_or_stops_the_boot() {
    let with = |ticks: Option<(u64, u64, u64)>, leaf: bool| {
        let mut m = machine(&usual_map(), 2);
        m.lacks = Some((1, 2, 1 << 24));
        m.ticks = ticks;
        if leaf {
            // Three thousand million counts a second.
            m.time_leaf = Some([2, 250, 24_000_000, 0]);
        }
        let (booted, log) = run(&mut m);
        (booted, log, m)
    };
    // Twenty counts of the timer in a thousand of the counter.
    let (booted, log, m) = with(Some((1000, 20_000, 0)), true);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let rate = b.facts.once.expect("a rate").get();
    // Never below the exact rate, which would set a timer early.
    let exact = (20u64 << 32).div_ceil(1000);
    assert!(
        rate >= exact && rate - exact < exact / 10_000,
        "{rate} {exact}"
    );
    assert!(log.contains(&format!(
        "columen: the processor's timer cannot be set by a count of the time counter: it counts down, {rate} counts for 2^32 of the counter's"
    )));
    assert!(log.contains(
        "columen: each core's timer interrupts when its count has run down; none is set yet"
    ));
    assert!(!log.contains("tsc-deadline") && !log.contains("SMOKE"));
    // Each measurement was a hundredth of a second of the counter.
    assert!(m.ticked.get() >= 3 * 30_000_000);
    // The timer was masked while it was measured, three times from
    // the top, and is left stopped, divided by sixteen, unmasked at
    // the kernel's vector. The other kind's register is never
    // written.
    let timer: Vec<(u32, u64)> = m
        .controller_writes
        .iter()
        .filter(|w| {
            [
                apic::msr::TIMER,
                apic::msr::INITIAL,
                apic::msr::DIVIDE,
                apic::msr::DEADLINE,
            ]
            .contains(&w.0)
        })
        .map(|w| (w.0, w.1))
        .collect();
    let vector = u64::from(columen_hal::x86_64::TIMER_VECTOR);
    let top = (apic::msr::INITIAL, u64::from(u32::MAX));
    let stop = (apic::msr::INITIAL, 0);
    let set = |masked: u64| {
        [
            stop,
            (apic::msr::DIVIDE, 3),
            (apic::msr::TIMER, vector | masked),
        ]
    };
    // (First masked with every local vector, as the controller is
    // turned on.)
    let mut want = vec![(apic::msr::TIMER, apic::MASKED)];
    want.extend(set(apic::MASKED));
    want.extend([top, stop, top, stop, top, stop]);
    want.extend(set(0));
    assert_eq!(timer, want);
    // The highest of three that agree: a timer set by it is late,
    // never early (review finding C-T-9).
    let (booted, log, _) = with(Some((1000, 2_000_000, 300)), true);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let rate = b.facts.once.expect("a rate").get();
    let exact = (2_000_600u64 << 32).div_ceil(1_000_000);
    assert!(
        rate >= exact && rate - exact < exact / 10_000,
        "{rate} {exact}"
    );
    // Three that do not, in any of the rounds: one part in forty
    // apart.
    let (booted, log, _) = with(Some((1000, 2_000_000, 50_000)), true);
    assert!(matches!(booted, Err(Stopped::NoTimer)), "{log}");
    assert!(log.contains("STOP the timer's rate does not measure the same three times"));
    // A timer that does not count at all.
    let (booted, log, _) = with(Some((1000, 0, 0)), true);
    assert!(matches!(booted, Err(Stopped::NoTimer)), "{log}");
    // And a counter whose rate nobody says.
    let (booted, log, _) = with(Some((1000, 20_000, 0)), false);
    assert!(matches!(booted, Err(Stopped::NoTimer)), "{log}");
    assert!(log.contains("STOP the timer counts down and the time counter's rate is not known"));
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
        type Raw = Wires;
        fn devices(&mut self) -> Wires {
            self.0.devices()
        }
        fn without_iommu(&self) -> bool {
            self.0.without_iommu()
        }
        fn old_controllers(&mut self) -> [u8; 2] {
            self.0.old_controllers()
        }
        fn interrupts_on(&self) -> bool {
            self.0.interrupts_on()
        }
        fn opened_pins(&self) -> Option<u8> {
            self.0.opened_pins()
        }
        fn direct(&self) -> u64 {
            self.0.direct()
        }
        fn through_window(&self, at: u64) -> u64 {
            self.0.through_window(at)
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
    m.0.lacks = Some((0x8000_0007, 3, 1 << 8));
    let mut log = String::new();
    let b = boot(&mut m, &mut log, HANDOVER).unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(log.contains("SMOKE BUILD, NOT A KERNEL TO RUN: processor lacks invariant-tsc, waived"));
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

/// The boot core takes no interrupt until every IOMMU has answered:
/// the flag is looked at before anything of an interrupt controller
/// or a unit is touched and again once the units have answered, and
/// a core that takes interrupts at either look stops the boot
/// (review finding C-H5-26).
#[test]
fn the_boot_core_takes_no_interrupt_until_the_iommus_have_answered() {
    let mut m = one_iommu();
    let (r, log) = run(&mut m);
    assert!(r.is_ok(), "{log}");
    assert_eq!(m.flag_looks.get(), 2);
    // On from the start: nothing of a unit or a controller is
    // written.
    let mut m = one_iommu();
    m.interrupts_from = Some(0);
    let (r, log) = run(&mut m);
    assert_eq!(r.err(), Some(Stopped::InterruptsOn));
    assert!(log.contains("STOP the boot core takes interrupts before the iommus are on"));
    assert!(m.wires.writes().is_empty());
    assert!(!m.wires.model.borrow().made.iter().any(|a| a.0 == 'p'));
    // Switched on while the units were started: seen when they have
    // answered, and nothing is handed out.
    let mut m = one_iommu();
    m.interrupts_from = Some(1);
    let (r, log) = run(&mut m);
    assert_eq!(r.err(), Some(Stopped::InterruptsOn));
    assert!(
        log.contains("STOP the boot core takes interrupts before the iommus answered"),
        "{log}"
    );
    assert!(log.contains("iommus on, every device blocked"));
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
            type Raw = Wires;
            fn devices(&mut self) -> Wires {
                self.0.devices()
            }
            fn without_iommu(&self) -> bool {
                self.0.without_iommu()
            }
            fn old_controllers(&mut self) -> [u8; 2] {
                self.0.old_controllers()
            }
            fn interrupts_on(&self) -> bool {
                self.0.interrupts_on()
            }
            fn opened_pins(&self) -> Option<u8> {
                self.0.opened_pins()
            }
            fn direct(&self) -> u64 {
                self.0.direct()
            }
            fn through_window(&self, at: u64) -> u64 {
                self.0.through_window(at)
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

    // The firmware's tables where the map names a device's
    // registers: refused, not read. (Where it says reserved they
    // are read through the window: the tests of that are above.)
    let mut device = map.clone();
    for r in &mut device {
        if r.base == ACPI {
            r.kind = 11;
        }
    }
    let mut m = machine(&device, 2);
    let (r, log) = run(&mut m);
    assert!(matches!(r, Err(Stopped::Firmware(_))), "{log}");
    assert_eq!(m.window_reads.get(), 0);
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
    assert_eq!(source.matches("        owned: fenced,\n    };").count(), 1);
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
    assert_eq!(b.facts.own, 4 * STACK_PAGES + 2);
    assert!(log.contains("columen: stacks of 4 cores mapped with gaps, 50 pages"));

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
        // Loading the task register writes into this table: the
        // processor marks the task segment busy there, and refuses
        // one that is marked already. So the table is written where
        // the processor is told it is, it is this core's and no
        // other's (above), it names one task segment, and that one
        // is not marked yet (review list C-H4-18, 2). The boot core
        // loads its tables once (above) and a processor that arrives
        // loads its own once.
        let told = walk(paging::DIRECT + page).unwrap();
        assert!(told.write && !told.run && !told.user && told.phys == page);
        let system: Vec<u64> = words(page, 7)
            .into_iter()
            .filter(|w| w >> 47 & 1 == 1 && w >> 44 & 1 == 0)
            .collect();
        assert_eq!(system.len(), 1, "core {core}");
        assert_eq!(system[0] >> 40 & 0xf, 9, "core {core}");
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
    // After it the page of the word a core claims to stop the
    // machine: written, never run, all zeros (nothing stops, no
    // core runs), and a frame of its own.
    let word = walk(paging::STOPPING).unwrap();
    assert_eq!(paging::STOPPING, INTERRUPT_TABLE + 0x1000);
    assert!(word.write && !word.run && !word.user);
    assert!(free.holds(word.phys, 0x1000) && unreachable(word.phys));
    assert!(frames.insert(word.phys));
    assert!(words(word.phys, 512).iter().all(|w| *w == 0));
    assert_eq!(walk(paging::STOPPING + 0x1000), None);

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
        note(paging::STOPPING);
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

// ---- the first cell (hardware layer design §5b, H3-6 and H3-7) ----

mod first_cell {
    use super::*;
    use columen_abi::boot::{Info, Memory as Block, Object, Processor, Taken, What, Why};
    use columen_abi::{Error, ObjectType};
    use columen_core::{Hardware, Header, Mem, Stop};
    use columen_hal::registers;
    use columen_kernel::first::{self, Cell, Refused, Step};

    /// Where the test's loader leaves the root task's file: in its
    /// own memory, above the tables.
    const FILE: u64 = 0x9_0000;
    const LOW: u64 = first::IMAGE_LOW;
    const ENTRY: u64 = LOW + 0x40;

    /// A segment: flags, address, bytes in the file, bytes in memory.
    type Part = (u32, u64, Vec<u8>, u64);

    fn elf(entry: u64, parts: &[Part]) -> Vec<u8> {
        let mut f = vec![0u8; 64 + 56 * parts.len()];
        f[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1]);
        f[16..18].copy_from_slice(&2u16.to_le_bytes());
        f[18..20].copy_from_slice(&62u16.to_le_bytes());
        f[24..32].copy_from_slice(&entry.to_le_bytes());
        f[32..40].copy_from_slice(&64u64.to_le_bytes());
        f[54..56].copy_from_slice(&56u16.to_le_bytes());
        f[56..58].copy_from_slice(&(parts.len() as u16).to_le_bytes());
        for (n, (flags, at, bytes, in_memory)) in parts.iter().enumerate() {
            let h = 64 + 56 * n;
            let offset = f.len() as u64;
            f[h..h + 4].copy_from_slice(&1u32.to_le_bytes());
            f[h + 4..h + 8].copy_from_slice(&flags.to_le_bytes());
            f[h + 8..h + 16].copy_from_slice(&offset.to_le_bytes());
            f[h + 16..h + 24].copy_from_slice(&at.to_le_bytes());
            f[h + 32..h + 40].copy_from_slice(&(bytes.len() as u64).to_le_bytes());
            f[h + 40..h + 48].copy_from_slice(&in_memory.to_le_bytes());
            f.extend_from_slice(bytes);
        }
        f
    }

    fn pattern(seed: u8, bytes: usize) -> Vec<u8> {
        (0..bytes)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) | 1)
            .collect()
    }

    /// Code of a page and a half, a hole of a page, a third of a page
    /// to read, and data of a page and five bytes with zeros after it
    /// up to five pages.
    fn parts() -> Vec<Part> {
        vec![
            (5, LOW, pattern(1, 0x1800), 0x1800),
            (4, LOW + 0x3000, pattern(2, 0x234), 0x234),
            (6, LOW + 0x4000, pattern(3, 0x1005), 0x5000),
        ]
    }

    /// A machine whose loader carried `file`, booted.
    fn booted(file: &[u8]) -> (Machine, Booted<Memory>, String) {
        let (m, b, log) = booted_at(file, FILE, 3);
        (m, b.unwrap_or_else(|e| panic!("{e:?}\n{log}")), log)
    }

    /// The same with the file at `at` and this many processors.
    fn booted_at(
        file: &[u8],
        at: u64,
        processors: u8,
    ) -> (Machine, Result<Booted<Memory>, Stopped>, String) {
        booted_in(machine(&usual_map(), processors), file, at)
    }

    /// The same on a machine that is given.
    fn booted_in(
        mut m: Machine,
        file: &[u8],
        at: u64,
    ) -> (Machine, Result<Booted<Memory>, Stopped>, String) {
        // A 24 MHz crystal and 250/2: the time counter counts three
        // thousand million times a second.
        m.time_leaf = Some([2, 250, 24_000_000, 0]);
        // Free memory is whatever was there before: what the first
        // cell is made of must not show it.
        for at in (at..at + 0x8000).step_by(8) {
            assert_eq!(m.memory.load(at), 0, "the file would lie over the tables");
        }
        m.memory.left_from.set(Some(0x10_0000));
        m.memory.put(at, file);
        let mut h = Handover::read(
            &columen_hal::ram::Firmware::new(m.memory.clone(), DIRECT),
            HANDOVER,
        )
        .unwrap();
        (h.task, h.task_bytes) = (at, file.len() as u64);
        m.memory.put_words(HANDOVER, &h.words());
        let (b, log) = run(&mut m);
        (m, b, log)
    }

    /// Hardware that only says which top table a core was given.
    #[derive(Default)]
    struct Loads {
        roots: Vec<(u32, Option<u64>)>,
        registers: Vec<(u32, u64)>,
        woken: Vec<u64>,
        delivered: Vec<(u32, u64, Result<u64, Error>)>,
    }

    impl Hardware for Loads {
        fn interrupt(&mut self, _: u64) {}
        fn forget<M: Mem>(&mut self, _: &M, _: u32, _: Header, _: u64, _: u8) {}
        fn forget_space<M: Mem>(&mut self, _: &M, _: u32, _: Header) {}
        fn device_forget<M: Mem>(
            &mut self,
            _: &M,
            _: Header,
            _: &columen_core::GroupSet,
            _: u64,
            _: u8,
        ) {
        }
        fn device_forget_domain<M: Mem>(&mut self, _: &M, _: Header, _: &columen_core::GroupSet) {}
        fn device_set<M: Mem>(&mut self, _: &M, _: u16, _: Option<(Header, Header)>) {}
        fn device_wait(&mut self, _: u64) {}
        fn load_root<M: Mem>(&mut self, mem: &M, core: u32, root: Option<Header>) {
            self.roots
                .push((core, root.map(|r| r.body(mem).unwrap().raw())));
        }
        fn load_registers<M: Mem>(&mut self, _: &M, core: u32, thread: Header) {
            self.registers.push((core, thread.at().raw()));
        }
        fn unload_registers<M: Mem>(&mut self, _: &M, _: u32, _: Option<Header>) {}
        fn wake(&mut self, cores: u64) {
            self.woken.push(cores);
        }
        fn timer(&mut self, _: u32, _: Option<u64>) {}
        fn retime(&mut self, _: u64) {}
        fn deliver<M: Mem>(
            &mut self,
            _: &M,
            core: u32,
            thread: Header,
            answer: Result<u64, Error>,
        ) {
            self.delivered.push((core, thread.at().raw(), answer));
        }
        fn registers_ok(_: &[u64]) -> bool {
            true
        }
        fn irq_set(&mut self, _: &columen_core::Irq, _: bool) {}
        fn irq_forget(&mut self, _: &columen_core::Irq) {}
    }

    /// The machine as the image has it, for what it says of a
    /// thread's registers; its processor is never used here.
    type Real = columen_hal::x86_64::Machine<NoCpu>;
    struct NoCpu;

    fn real() -> Real {
        Real::new(
            NoCpu,
            &columen_hal::x86_64::Setup {
                core: 0,
                cores: &[0],
                kernel_root: 0x1000,
                mask: 0,
                fresh: 0,
                saved_word: 0,
                barrier: true,
                units: &[],
                functions: None,
                watches: None,
                interrupts: None,
                once: None,
            },
        )
        .unwrap()
    }

    impl columen_hal::x86_64::Cpu for NoCpu {
        fn write_root(&mut self, _: columen_hal::x86_64::TopTable) {}
        fn forget_page(&mut self, _: u64) {}
        fn write_msr(&mut self, _: u32, _: u64) {}
        fn read_msr(&self, _: u32) -> u64 {
            0
        }
        fn time(&self) -> u64 {
            0
        }
        fn save(&mut self, _: u64, _: u64) {}
        fn restore(&mut self, _: u64, _: u64) -> bool {
            true
        }
        fn fill_return_stack(&mut self) {}
        fn load_word(&self, _: u64) -> u64 {
            0
        }
        fn store_word(&mut self, _: u64, _: u64) {}
        fn load_register(&self, _: u64, _: u64) -> u64 {
            0
        }
        fn load_config(&self, _: u64) -> u32 {
            0
        }
        fn store_register(&mut self, _: u64, _: u64, _: u64) {}
    }

    const ADDRESS: u64 = 0x000f_ffff_ffff_f000;

    /// Every page a program can reach from the top table at `top`,
    /// found by reading every entry of every table: address, and what
    /// a walk as the processor makes it finds there.
    fn reachable(memory: &Memory, top: u64) -> Vec<(u64, paging::Found)> {
        let pages = Loader {
            memory: memory.clone(),
            next: 0,
        };
        let mut found = Vec::new();
        let mut tables = vec![(top, 0u64, 4u32)];
        while let Some((table, base, level)) = tables.pop() {
            // The top table's upper half is the kernel's.
            let entries = if level == 4 { 256 } else { 512 };
            for i in 0..entries {
                let entry = memory.load(table + i * 8);
                if entry & 1 == 0 {
                    assert_eq!(entry, 0, "an entry that is not there is zero");
                    continue;
                }
                let at = base + (i << (12 + 9 * (level - 1)));
                if level == 1 || entry & 1 << 7 != 0 {
                    let walked = paging::walk(&pages, top, at).unwrap();
                    assert_eq!(walked.phys, entry & ADDRESS);
                    found.push((at, walked));
                } else {
                    tables.push((entry & ADDRESS, at, level - 1));
                }
            }
        }
        found.sort_by_key(|(at, _)| *at);
        found
    }

    fn bytes_at(memory: &Memory, phys: u64, bytes: usize) -> Vec<u8> {
        (0..bytes as u64)
            .map(|i| (memory.load((phys + i) & !7) >> (((phys + i) & 7) * 8)) as u8)
            .collect()
    }

    /// What the test expects at an address.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum To {
        Run,
        Read,
        Write,
    }

    fn built() -> (Machine, Booted<Memory>, Cell, Vec<u8>) {
        let file = elf(ENTRY, &parts());
        let (m, mut b, _) = booted(&file);
        let cell = first::build_from(&mut b, m.words(), m.direct(), &mut real()).unwrap();
        (m, b, cell, file)
    }

    /// The other processors are started before the first cell is
    /// built, so that it is told which of them run: the cell builds
    /// the same with them started, and its boot information says of
    /// each what the image wrote down, and "not started" where it
    /// wrote nothing.
    #[test]
    fn the_first_cell_is_built_after_the_others_started_and_told_which_run() {
        use columen_abi::boot::left;
        use columen_kernel::others::Left;
        let file = elf(ENTRY, &parts());
        let (m, mut b, _) = booted(&file);
        assert_eq!(
            b.told.processors[..3]
                .iter()
                .map(|p| (p.boot, p.left))
                .collect::<Vec<_>>(),
            [
                (true, left::RUNS),
                (false, left::NOT_STARTED),
                (false, left::NOT_STARTED)
            ]
        );
        // Core 1 runs; core 2 arrived and was left out.
        assert_eq!(b.kernel.start_core(1), Ok(()));
        b.told.processors[1].left = left::RUNS;
        let why = Left::NotGiven(columen_hal::alike::Unlike {
            register: 0x2ff,
            boot: 0xc06,
            own: 0,
        });
        b.told.processors[2].left = why.code();
        let cell = first::build_from(&mut b, m.words(), m.direct(), &mut real()).unwrap();
        assert_eq!(b.kernel.can_run(cell.thread), Ok(true));
        let mut hw = Loads::default();
        assert_eq!(b.kernel.look_again(0, &mut hw), Ok(true));
        let found = reachable(&m.memory, hw.roots[0].1.unwrap());
        let (_, info_page) = *found.iter().find(|(a, _)| *a == first::INFO).unwrap();
        let words: Vec<u64> = (0..512)
            .map(|i| m.memory.load(info_page.phys + i * 8))
            .collect();
        let info = Info::read(&words).unwrap();
        let processors: Vec<Processor> = info.entries().collect();
        assert_eq!(
            processors.iter().map(|p| p.left).collect::<Vec<_>>(),
            [left::RUNS, left::RUNS, left::NOT_GIVEN]
        );
        // Every reason has a number of its own that is not "runs".
        let unlike = columen_hal::alike::Unlike {
            register: 0,
            boot: 0,
            own: 0,
        };
        let codes = [
            Left::Unlike(unlike).code(),
            Left::NotGiven(unlike).code(),
            Left::OtherRegisters(0).code(),
            Left::Ranges(columen_hal::alike::TooMany(33)).code(),
        ];
        assert_eq!(
            codes,
            [left::UNLIKE, left::NOT_GIVEN, left::EXTENDED, left::RANGES]
        );
        assert!(codes
            .iter()
            .all(|c| *c != left::RUNS && *c != left::NOT_STARTED));
    }

    #[test]
    fn the_first_cell_is_the_image_a_stack_and_four_things_from_the_kernel() {
        let (m, mut b, cell, _) = built();
        let mem = b.kernel.mem().clone();
        // It can run, in a space of its own, from the root CNode.
        assert_eq!(b.kernel.can_run(cell.thread), Ok(true));
        assert_eq!(b.kernel.thread_root(cell.thread), Ok(Some(b.root)));
        let space = b.kernel.thread_space(cell.thread).unwrap().unwrap();
        assert_eq!(cell.entry, ENTRY);
        // The part that is run and holds the entry, and no more.
        assert_eq!(cell.code, (LOW, LOW + 0x1800));
        // A core takes it, and is given its top table.
        let mut hw = Loads::default();
        assert_eq!(b.kernel.look_again(0, &mut hw), Ok(true));
        assert_eq!(hw.registers, [(0, cell.thread.at().raw())]);
        let [(0, Some(top))] = hw.roots[..] else {
            panic!("{:?}", hw.roots)
        };

        // What a program can reach there, page by page.
        let mut expected: Vec<(u64, To)> = Vec::new();
        let mut pages = |from: u64, count: u64, to: To| {
            expected.extend((0..count).map(|i| (from + i * 0x1000, to)));
        };
        pages(LOW, 2, To::Run);
        pages(LOW + 0x3000, 1, To::Read);
        pages(LOW + 0x4000, 5, To::Write);
        pages(first::TRAP_PAGE, 1, To::Run);
        pages(first::SEED, 1, To::Write);
        pages(first::RATE, 1, To::Read);
        pages(first::INFO, 1, To::Read);
        pages(first::STACK, 16, To::Write);
        let found = reachable(&m.memory, top);
        let seen: Vec<(u64, To)> = found
            .iter()
            .map(|(at, f)| {
                assert!(f.user && !f.global, "{at:#x}");
                assert_eq!(f.bytes, 0x1000);
                // Never both written and run.
                let to = match (f.write, f.run) {
                    (false, true) => To::Run,
                    (false, false) => To::Read,
                    (true, false) => To::Write,
                    (true, true) => panic!("{at:#x} is written and run"),
                };
                (*at, to)
            })
            .collect();
        assert_eq!(seen, expected);
        // No two addresses lead to the same memory.
        let mut frames: Vec<u64> = found.iter().map(|(_, f)| f.phys).collect();
        frames.sort_unstable();
        frames.dedup();
        assert_eq!(frames.len(), found.len());

        // The kernel's half of the top table is the kernel's as it was
        // at boot, and nothing in it is for a program.
        let upper = upper_half(&m.memory);
        for (i, entry) in (256u64..512).zip(&upper) {
            assert_eq!(m.memory.load(top + i * 8), *entry, "entry {i}");
            assert_eq!(entry & 1 << 2, 0, "entry {i} is a program's");
        }
        let _ = (mem, space);
    }

    #[test]
    fn the_image_is_in_memory_as_its_file_says_and_the_rest_is_zero() {
        let (m, mut b, cell, _) = built();
        let mut hw = Loads::default();
        assert_eq!(b.kernel.look_again(0, &mut hw), Ok(true));
        let top = hw.roots[0].1.unwrap();
        let found = reachable(&m.memory, top);
        let phys = |at: u64| found.iter().find(|(a, _)| *a == at).unwrap().1.phys;
        for (_, at, bytes, in_memory) in parts() {
            let pages = in_memory.div_ceil(0x1000);
            let mut want = bytes.clone();
            want.resize((pages * 0x1000) as usize, 0);
            for page in 0..pages {
                let from = (page * 0x1000) as usize;
                assert_eq!(
                    bytes_at(&m.memory, phys(at + page * 0x1000), 0x1000),
                    want[from..from + 0x1000],
                    "{at:#x} page {page}"
                );
            }
        }
        // The stack is zero, whatever the memory held before.
        for page in 0..16 {
            let p = phys(first::STACK + page * 0x1000);
            assert!((0..512).all(|i| m.memory.load(p + i * 8) == 0));
        }
        // The page of trap stubs: the call, the return, and nothing
        // else that is a call.
        let stubs = bytes_at(&m.memory, phys(first::TRAP_PAGE), 0x1000);
        assert_eq!(stubs[..3], [0x0f, 0x05, 0xc3]);
        assert!(stubs[3..].iter().all(|b| *b == 0xcc));
        // The random words, and nothing else in their page.
        let seed = phys(first::SEED);
        let words: Vec<u64> = (0..512).map(|i| m.memory.load(seed + i * 8)).collect();
        assert!(words[..4].iter().all(|w| *w != 0));
        assert!(words[4..].iter().all(|w| *w == 0));
        // They are nowhere else: not left in what the boot returned.
        assert_eq!(b.seed, [0; 4]);
        // The registers it starts with.
        let area = b.kernel.registers_at(cell.thread).unwrap();
        let r = registers::read(b.kernel.mem(), area).unwrap();
        assert_eq!(r.instruction, ENTRY);
        assert_eq!(r.general[registers::STACK], first::STACK_TOP - 8);
        assert_eq!(r.general[7], first::INFO);
        assert_eq!(r.flags, registers::FLAGS_SET);
        assert_eq!((r.fs_base, r.gs_base), (0, 0));
        for (n, word) in r.general.iter().enumerate() {
            if n != registers::STACK && n != 7 {
                assert_eq!(*word, 0, "register {n}");
            }
        }
        assert_eq!(registers::leave(&r).map(|f| f.rip), Ok(ENTRY));
    }

    /// The capability in a slot of the root CNode.
    fn cap(b: &Booted<Memory>, index: u32) -> Option<columen_core::CapWord> {
        let at = b
            .kernel
            .slot(SlotName {
                cnode: b.root,
                index,
            })
            .ok()?;
        b.kernel.cap(at).unwrap()
    }

    #[test]
    fn the_boot_information_lists_what_is_there_and_nothing_else_is() {
        let (m, mut b, cell, _) = built();
        let told = b.told;
        let mut hw = Loads::default();
        assert_eq!(b.kernel.look_again(0, &mut hw), Ok(true));
        let top = hw.roots[0].1.unwrap();
        let found = reachable(&m.memory, top);
        let at = |v: u64| *found.iter().find(|(a, _)| *a == v).unwrap();
        let (_, info_page) = at(first::INFO);
        let words: Vec<u64> = (0..512)
            .map(|i| m.memory.load(info_page.phys + i * 8))
            .collect();
        let info = Info::read(&words).unwrap();
        assert_eq!(info.words() as u64, cell.info_words);
        assert!(words[info.words()..].iter().all(|w| *w == 0));

        // The tables are the boot's own lists.
        let memory: Vec<Block> = info.entries().collect();
        assert_eq!(memory, told.memory[..told.memory_count]);
        assert_eq!(memory.len(), b.facts.blocks);
        for (n, block) in memory.iter().enumerate() {
            assert_eq!(block.slot, BOOT_UNTYPED_INDEX + n as u32);
            let c = cap(&b, block.slot).unwrap();
            assert_eq!(c.kind, ObjectType::Untyped);
            assert_eq!(c.object.body(b.kernel.mem()).unwrap().raw(), block.base);
            assert_eq!(c.object.bits(b.kernel.mem()).unwrap(), block.bits);
        }
        let processors: Vec<Processor> = info.entries().collect();
        assert_eq!(processors.len(), 3);
        assert_eq!(
            processors.iter().map(|p| p.boot).collect::<Vec<_>>(),
            [true, false, false]
        );
        let taken: Vec<Taken> = info.entries().collect();
        assert_eq!(taken, told.taken[..told.taken_count]);
        assert_eq!(
            taken.iter().map(|t| t.bytes).sum::<u64>(),
            b.facts.taken,
            "what the kernel took is all said, with its reason"
        );
        assert!(taken.iter().all(|t| t.why().is_some() && t.bytes != 0));
        assert!(taken.iter().any(|t| t.why() == Some(Why::Stacks)));
        for (n, a) in taken.iter().enumerate() {
            for c in &taken[..n] {
                assert!(a.base + a.bytes <= c.base || c.base + c.bytes <= a.base);
            }
        }
        let h = info.header();
        assert_eq!(h.root_slot_bits, ROOT_SLOT_BITS);
        assert_eq!(h.boot_core, 0);
        assert_eq!(h.time_hz, 3_000_000_000);
        assert_eq!(h.lost, b.facts.lost);
        // The rate page says the same rate, as a multiplier that
        // makes a second of a second's counts; it is where the list
        // says and nowhere to be written.
        let (_, rate_page) = at(first::RATE);
        let rate = columen_abi::rate::Rate::read(|n| m.memory.load(rate_page.phys + n as u64 * 8))
            .unwrap();
        assert_eq!(rate, columen_abi::rate::Rate::of(h.time_hz).unwrap());
        assert_eq!((rate.version, rate.offset, rate.hz), (2, 0, h.time_hz));
        assert_eq!(rate.nanoseconds(3 * h.time_hz), 2_999_999_999);
        assert!((5..512).all(|n| m.memory.load(rate_page.phys + n * 8) == 0));

        // The root CNode holds the blocks, what the list names, and
        // nothing else; what the header calls empty is.
        let objects: Vec<Object> = info.entries().collect();
        assert_eq!(objects.len(), cell.objects);
        let mut named: Vec<u32> = memory.iter().map(|m| m.slot).collect();
        named.extend(objects.iter().map(|o| o.slot));
        named.sort_unstable();
        let mut unique = named.clone();
        unique.dedup();
        assert_eq!(unique, named, "a slot is named once");
        let held: Vec<u32> = (0..1u32 << ROOT_SLOT_BITS)
            .filter(|i| cap(&b, *i).is_some())
            .collect();
        assert_eq!(held, named);
        assert!(h.free_first < h.free_end);
        assert_eq!(
            h.free_first,
            objects
                .iter()
                .map(|o| o.slot)
                .filter(|s| *s < h.free_end)
                .max()
                .unwrap()
                + 1
        );
        assert_eq!(h.free_end, told.free_slots.1);
        for slot in h.free_first..h.free_end {
            assert!(!named.contains(&slot));
        }

        // Each is what the list says it is, where it says it is.
        let mem = b.kernel.mem();
        let mut count = std::collections::BTreeMap::new();
        for o in &objects {
            let what = o.what().unwrap();
            *count.entry(what.raw()).or_insert(0) += 1;
            let c = cap(&b, o.slot).unwrap();
            let kind = match what {
                What::Root => ObjectType::CNode,
                What::Thread => ObjectType::Thread,
                What::Space => ObjectType::AddressSpace,
                What::Sched => ObjectType::SchedContext,
                What::SchedControl => ObjectType::SchedControl,
                What::ExecGrant | What::Ticket => ObjectType::ExecGrant,
                What::IommuControl => ObjectType::IommuControl,
                What::IrqControl => ObjectType::IrqControl,
                What::PageTable => ObjectType::PageTable,
                What::Image
                | What::Stack
                | What::Info
                | What::TrapPage
                | What::Seed
                | What::Rate => ObjectType::Frame,
            };
            assert_eq!(c.kind, kind, "{o:?}");
            let slot = b
                .kernel
                .slot(SlotName {
                    cnode: b.root,
                    index: o.slot,
                })
                .unwrap();
            if kind == ObjectType::Frame {
                let address = match what {
                    What::Image => o.value & !0xfff,
                    _ => o.value,
                };
                let (_, f) = at(address);
                if what == What::Image {
                    // The low bits say what may be done there.
                    let access = columen_abi::Access::from_raw((o.value & 0xfff) as u8);
                    let said = match access.unwrap() {
                        columen_abi::Access::Read => (false, false),
                        columen_abi::Access::Write => (true, false),
                        columen_abi::Access::Exec => (false, true),
                    };
                    assert_eq!((f.write, f.run), said, "{o:?}");
                }
                assert_eq!(f.phys, c.object.body(mem).unwrap().raw(), "{o:?}");
                // One capability to each frame, so one mapping: in no
                // space but this one.
                assert_eq!(c.object.caps(mem), Ok(1), "{o:?}");
                let record = slot.mapping(mem).unwrap().unwrap();
                assert!(!record.dma);
                let sealed = c.object.is_sealed(mem).unwrap();
                let published = c.object.is_published(mem).unwrap();
                assert_eq!(published, what == What::Rate, "{o:?}");
                assert_eq!(
                    sealed,
                    !f.write && !published,
                    "{o:?}: sealed unless it is written or the kernel's to write"
                );
                match what {
                    What::Seed | What::Stack => assert!(f.write && !sealed),
                    What::Info => assert!(sealed && !f.write && !f.run),
                    // The kernel's own: its capability reads and
                    // revokes and no more.
                    What::Rate => {
                        assert!(!sealed && !f.write && !f.run);
                        assert_eq!(
                            c.rights,
                            columen_abi::Rights::READ.union(columen_abi::Rights::REVOKE)
                        );
                    }
                    What::TrapPage => assert!(sealed && f.run),
                    _ => {}
                }
            }
            if what == What::Ticket {
                // A ticket is for one frame that is run.
                let frame = objects.iter().find(|f| f.slot == o.value as u32).unwrap();
                assert!(matches!(frame.what(), Some(What::Image | What::TrapPage)));
            }
        }
        let n = |what: What| count.get(&what.raw()).copied().unwrap_or(0);
        for once in [
            What::Root,
            What::Thread,
            What::Space,
            What::Sched,
            What::SchedControl,
            What::ExecGrant,
            What::IommuControl,
            What::IrqControl,
            What::Info,
            What::Rate,
            What::TrapPage,
            What::Seed,
            What::Stack,
        ] {
            assert_eq!(n(once), 1, "{once:?}");
        }
        // The code is one frame of two pages, the text one, the data
        // a frame of four pages and one of one; a ticket for the code
        // and one for the stubs; six tables.
        assert_eq!(n(What::Image), 4);
        assert_eq!(n(What::Ticket), 2);
        assert_eq!(n(What::PageTable), 6);
        // The page of trap stubs is registered where it is mapped,
        // with nowhere for a trap from elsewhere to go on.
        let space = b.kernel.thread_space(cell.thread).unwrap().unwrap();
        let page = space.trap_page(mem).unwrap().unwrap();
        assert_eq!(page.address, first::TRAP_PAGE);
        assert_eq!(page.dispatch, None);
        let stubs = objects
            .iter()
            .find(|o| o.what() == Some(What::TrapPage))
            .unwrap();
        assert_eq!(page.frame, cap(&b, stubs.slot).unwrap().object.at().raw());
    }

    /// The cell is made from the smallest block that has room, so
    /// that the large ones stay whole; and from that block alone.
    #[test]
    fn the_first_cell_comes_out_of_one_small_block() {
        let (_, b, cell, _) = built();
        let blocks = &b.told.memory[..b.told.memory_count];
        assert!(blocks.len() >= 3);
        let enough: Vec<_> = blocks.iter().filter(|m| m.bits >= 22).collect();
        let smallest = enough.iter().map(|m| m.bits).min().unwrap();
        let chosen = blocks.iter().find(|m| m.slot == cell.from).unwrap();
        assert_eq!(chosen.bits, smallest);
        assert!(blocks.iter().any(|m| m.bits > smallest));
        // Every object of the cell lies in it.
        let (from, to) = (chosen.base, chosen.base + (1 << chosen.bits));
        let mem = b.kernel.mem();
        let mut inside = 0;
        for index in b.told.free_slots.0..b.told.free_slots.1 {
            if let Some(c) = cap(&b, index) {
                if c.kind == ObjectType::ExecGrant {
                    continue;
                }
                let body = c.object.body(mem).unwrap().raw();
                assert!((from..to).contains(&body), "slot {index}");
                inside += 1;
            }
        }
        assert!(inside > 10);
    }

    /// Registers a caller gives are refused where they are given if
    /// no thread may have them, with nothing written. Written all
    /// the same (past this function, as only the kernel proper's
    /// own method allows), the way out refuses them.
    #[test]
    fn registers_no_thread_may_have_are_refused_when_given_and_again_on_the_way_out() {
        let (m, mut b, cell, _) = built();
        let info = b.told.free_slots;
        let thread = (info.0..info.1)
            .find(|i| cap(&b, *i).is_some_and(|c| c.kind == ObjectType::Thread))
            .unwrap();
        let thread = SlotName {
            cnode: b.root,
            index: thread,
        };
        let area = b.kernel.registers_at(cell.thread).unwrap();
        let good = registers::read(b.kernel.mem(), area).unwrap();
        // The thread may run: its registers are not to be written.
        assert_eq!(
            first::write_registers(&mut b.kernel, &mut real(), thread, &good),
            Err(Stop::Refused(Error::NotReady))
        );
        b.kernel.suspend(thread).unwrap();
        let mut flags = good;
        flags.flags = u64::MAX;
        assert_eq!(
            first::write_registers(&mut b.kernel, &mut real(), thread, &flags),
            Ok(Ok(()))
        );
        let kept = registers::read(b.kernel.mem(), area).unwrap();
        assert_eq!(kept.flags, registers::FLAGS_KEPT | registers::FLAGS_SET);
        let before = m.memory.words.borrow().clone();
        for (change, refused) in [
            (
                (|r: &mut registers::Registers| r.instruction = 1 << 47) as fn(&mut _),
                registers::Refused::Instruction(1 << 47),
            ),
            (
                |r| r.instruction = 0xffff_8000_0000_0000,
                registers::Refused::Instruction(0xffff_8000_0000_0000),
            ),
            (
                |r| r.general[registers::STACK] = u64::MAX,
                registers::Refused::Stack(u64::MAX),
            ),
            (|r| r.fs_base = 1 << 47, registers::Refused::FsBase(1 << 47)),
            (|r| r.gs_base = 1 << 63, registers::Refused::GsBase(1 << 63)),
        ] {
            let mut bad = good;
            change(&mut bad);
            assert_eq!(
                first::write_registers(&mut b.kernel, &mut real(), thread, &bad),
                Ok(Err(refused))
            );
            assert_eq!(m.memory.words.borrow().clone(), before, "{refused:x?}");
            // A caller that leaves the cleaning out is refused by the
            // kernel proper, which asks the machine itself; so is one
            // that gives fewer words than the registers are.
            let words = registers::words(&bad);
            for given in [&words[..], &registers::words(&good)[..19], &[][..]] {
                assert!(matches!(
                    b.kernel.write_registers(&mut real(), thread, given),
                    Err(columen_core::Stop::Refused(columen_abi::Error::BadArgument))
                ));
                assert_eq!(m.memory.words.borrow().clone(), before, "{refused:x?}");
            }
            // Past the check, the words are kept as given, and the
            // way out is where they are refused.
            b.kernel
                .write_registers(&mut Loads::default(), thread, &registers::words(&bad))
                .unwrap();
            let read = registers::read(b.kernel.mem(), area).unwrap();
            assert_eq!(read, bad);
            // But for the stack pointer: a program can load any
            // value there itself and trap, so the way out takes what
            // it finds, and the program faults on its own stack.
            assert_eq!(
                registers::leave(&read).is_err(),
                !matches!(refused, registers::Refused::Stack(_)),
                "{refused:x?}"
            );
            first::write_registers(&mut b.kernel, &mut real(), thread, &kept)
                .unwrap()
                .unwrap();
        }
    }

    /// The file is read where the loader left it and is still there
    /// afterwards, also where a loader left it in memory the map
    /// calls free: no block holds it, and nothing was made over it.
    #[test]
    fn the_file_is_in_no_block_wherever_the_loader_left_it() {
        let file = elf(ENTRY, &parts());
        for at in [FILE, 0x30_0000, 0x1000_0000] {
            let (m, b, log) = booted_at(&file, at, 3);
            let mut b = b.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
            assert_eq!(b.told.task, Some((at, file.len() as u64)));
            let end = (at + file.len() as u64).next_multiple_of(0x1000);
            for block in &b.told.memory[..b.told.memory_count] {
                let block_end = block.base + (1 << block.bits);
                assert!(block_end <= at || end <= block.base, "{block:x?}");
            }
            first::build_from(&mut b, m.words(), m.direct(), &mut real()).unwrap();
            assert_eq!(bytes_at(&m.memory, at, file.len()), file, "{at:#x}");
        }
        // A file where the map has no memory stops the boot.
        let (_, b, log) = booted_at(&file, 0xb_0000, 3);
        assert_eq!(
            b.err(),
            Some(Stopped::Handover(columen_hal::handover::Error::BadField(
                16
            )))
        );
        assert!(log.contains("STOP the root task's file is not in memory"));
    }

    /// What the kernel took is said to the byte with many
    /// processors too, when each list is longer than a page.
    #[test]
    fn what_the_kernel_took_is_said_for_any_number_of_processors() {
        let file = elf(ENTRY, &parts());
        for processors in [1, 3, 63] {
            let (_, b, log) = booted_at(&file, FILE, processors);
            let b = b.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
            let taken = &b.told.taken[..b.told.taken_count];
            assert_eq!(
                taken.iter().map(|t| t.bytes).sum::<u64>(),
                b.facts.taken,
                "{processors}"
            );
            assert_eq!(b.told.processor_count, usize::from(processors));
        }
    }

    /// A file in memory is read inside its bytes and nowhere else.
    #[test]
    fn a_carried_file_is_read_only_inside_its_bytes() {
        use columen_hal::elf::File;
        let m = machine(&usual_map(), 1);
        m.memory.put(0x30_0000, &pattern(9, 0x40));
        let memory = columen_hal::ram::Firmware::new(m.memory.clone(), DIRECT);
        let file = first::Carried::new(&memory, 0x30_0000, 0x21).unwrap();
        assert_eq!(file.bytes(), 0x21);
        let mut all = [0u8; 0x21];
        assert_eq!(file.read(0, &mut all), Some(()));
        assert_eq!(all[..], pattern(9, 0x40)[..0x21]);
        let mut two = [0u8; 2];
        assert_eq!(file.read(0x1f, &mut two), Some(()));
        assert_eq!(file.read(0x20, &mut two), None);
        assert_eq!(file.read(0x21, &mut two), None);
        assert_eq!(file.read(usize::MAX, &mut two), None);
        assert_eq!(two[..], pattern(9, 0x40)[0x1f..0x21]);
        assert_eq!(file.read(0x21, &mut []), Some(()));
        assert_eq!(file.read(0x22, &mut []), None);
    }

    #[test]
    fn the_right_to_write_frames_ends_with_the_first_cell() {
        let (m, mut b, _, _) = built();
        assert!(b.kernel.first_cell().is_none());
        assert_eq!(
            first::build_from(&mut b, m.words(), m.direct(), &mut real()),
            Err(Refused::NotFirst)
        );
    }

    #[test]
    fn a_file_that_is_no_root_task_makes_nothing() {
        // No file: said so, and the right is still there.
        let map = usual_map();
        let mut m = machine(&map, 2);
        let (b, _) = run(&mut m);
        let mut b = b.unwrap();
        assert_eq!(b.told.task, None);
        assert_eq!(
            first::build_from(&mut b, m.words(), m.direct(), &mut real()),
            Err(Refused::NoFile)
        );
        assert!(b.kernel.first_cell().is_some());

        let refused = |parts: &[Part], entry: u64| {
            let (m, mut b, _) = booted(&elf(entry, parts));
            let before = m.memory.words.borrow().clone();
            let r = first::build_from(&mut b, m.words(), m.direct(), &mut real());
            assert_eq!(*m.memory.words.borrow(), before, "nothing is written");
            assert!(b.kernel.first_cell().is_some());
            r.unwrap_err()
        };
        let mut both = parts();
        both[0].0 = 7;
        assert!(matches!(refused(&both, ENTRY), Refused::Image(_)));
        // Below where an image may be, and at the page of trap stubs.
        let mut low = parts();
        low[0].1 = LOW - 0x1000;
        assert!(matches!(refused(&low, LOW - 0x1000), Refused::Image(_)));
        let mut high = parts();
        high[2].1 = first::IMAGE_HIGH - 0x4000;
        assert!(matches!(refused(&high, ENTRY), Refused::Image(_)));
        // An entry that is not in what is run.
        assert!(matches!(refused(&parts(), LOW + 0x3000), Refused::Image(_)));
        let _ = (Step::Map, Stop::Refused(Error::Busy));
    }

    // ---- entries from the program ----

    use columen_abi::x86_64::{CAPABILITY, INFO as HEADER, TIMEOUT, TRAP};
    use columen_abi::{MessageInfo, Method, SlotAddr, Trap};
    use columen_hal::x86_64::{Cpu, Depart, Setup, TopTable};
    use columen_kernel::call::{self, Went, Why as Faulted};
    use columen_kernel::trap::Entry;

    thread_local! {
        /// What the processor's count of time reads, for the test
        /// that runs on this thread.
        static NOW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
        /// How far that count goes on at each reading of it: the
        /// time the kernel itself takes.
        static STEP: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    }

    /// A processor over the machine's memory that writes down the
    /// top tables it is given and the pages it is told to forget.
    struct Wired {
        memory: Memory,
        roots: Vec<u64>,
        pages: Vec<u64>,
        msrs: Vec<(u32, u64)>,
        fills: u32,
        refuses: bool,
        /// The registers of the machine's units and configuration
        /// space, on a machine that has an IOMMU.
        wires: Option<super::Wires>,
    }

    impl Wired {
        fn wires(&self) -> super::Wires {
            self.wires.clone().expect("this machine has no unit")
        }
    }

    impl Cpu for Wired {
        fn write_root(&mut self, table: TopTable) {
            self.roots.push(table.address());
        }
        fn forget_page(&mut self, at: u64) {
            self.pages.push(at);
        }
        fn write_msr(&mut self, msr: u32, value: u64) {
            self.msrs.push((msr, value));
        }
        fn read_msr(&self, _: u32) -> u64 {
            0
        }
        fn time(&self) -> u64 {
            let step = STEP.with(std::cell::Cell::get);
            NOW.with(|now| now.replace(now.get() + step))
        }
        fn save(&mut self, _: u64, _: u64) {}
        fn restore(&mut self, _: u64, _: u64) -> bool {
            !self.refuses
        }
        fn fill_return_stack(&mut self) {
            self.fills += 1;
        }
        fn load_word(&self, at: u64) -> u64 {
            self.memory.load(at)
        }
        fn store_word(&mut self, at: u64, word: u64) {
            self.memory.store(at, word);
        }
        fn load_register(&self, unit: u64, offset: u64) -> u64 {
            columen_hal::devices::Raw::read64(&self.wires(), unit + offset)
        }
        fn load_config(&self, at: u64) -> u32 {
            columen_hal::devices::Raw::read32(&self.wires(), at)
        }
        fn store_register(&mut self, unit: u64, offset: u64, word: u64) {
            columen_hal::devices::Raw::write64(&mut self.wires(), unit + offset, word);
        }
    }

    type Hw = columen_hal::x86_64::Machine<Wired>;
    const KERNEL_ROOT: u64 = 0x7fff_0000;
    const CALL_FROM: u64 = first::TRAP_PAGE + 2;

    /// The first cell on core 0 of a machine, about to leave for it.
    struct Runs {
        m: Machine,
        b: Booted<Memory>,
        cell: Cell,
        hw: Hw,
        top: u64,
        /// How many processors the machine has.
        cores: u32,
    }

    fn runs() -> Runs {
        runs_on(true)
    }

    /// The same on a processor that has the predictor's command or,
    /// as a smoke build runs, has it not.
    fn runs_on(barrier: bool) -> Runs {
        let (m, b, cell, _) = built();
        runs_in(m, b, cell, barrier, &[0, 1, 2])
    }

    /// The same on a machine with an IOMMU, two processors and three
    /// functions behind the unit: the machine the core runs on is
    /// made with the units, the functions and the watched words the
    /// boot kept, as the image makes it, and reaches the unit's
    /// registers and configuration space.
    fn runs_with_an_iommu() -> Runs {
        let file = elf(ENTRY, &parts());
        let (m, b, log) = booted_in(super::one_iommu(), &file, FILE);
        let mut b = b.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
        let cell = first::build_from(&mut b, m.words(), m.direct(), &mut real()).unwrap();
        runs_in(m, b, cell, true, &[0, 1])
    }

    fn runs_in(
        m: Machine,
        mut b: Booted<Memory>,
        cell: Cell,
        barrier: bool,
        cores: &[u32],
    ) -> Runs {
        let started = b.facts.started;
        let (units, functions, watches, interrupts) =
            columen_kernel::iommu::driven(started.as_ref());
        let cpu = Wired {
            memory: m.memory.clone(),
            roots: Vec::new(),
            pages: Vec::new(),
            msrs: Vec::new(),
            fills: 0,
            refuses: false,
            wires: started.is_some().then(|| m.wires.clone()),
        };
        let mut hw = Hw::new(
            cpu,
            &Setup {
                core: 0,
                cores,
                kernel_root: KERNEL_ROOT,
                mask: b.facts.extended.mask,
                fresh: 0x7ffe_0000,
                saved_word: b.facts.extended.saved_word(),
                barrier,
                units,
                functions,
                watches,
                interrupts,
                once: None,
            },
        )
        .unwrap();
        assert_eq!(b.kernel.look_again(0, &mut hw), Ok(true));
        let [top] = hw.cpu().roots[..] else {
            panic!("{:x?}", hw.cpu().roots)
        };
        Runs {
            m,
            b,
            cell,
            hw,
            top,
            cores: cores.len() as u32,
        }
    }

    impl Runs {
        /// The slot of the root CNode whose capability `is` chooses.
        fn slot(&self, is: impl Fn(&columen_core::CapWord) -> bool) -> u32 {
            let found: Vec<u32> = (0..self.b.told.free_slots.1)
                .filter(|i| cap(&self.b, *i).is_some_and(|c| is(&c)))
                .collect();
            let [one] = found[..] else {
                panic!("{found:?}")
            };
            one
        }

        fn thread_slot(&self) -> u32 {
            self.slot(|c| c.kind == ObjectType::Thread)
        }

        /// The slot of the frame mapped at `at`.
        fn frame_slot(&self, at: u64) -> u32 {
            let phys = reachable(&self.m.memory, self.top)
                .iter()
                .find(|(a, _)| *a == at)
                .unwrap()
                .1
                .phys;
            let mem = self.b.kernel.mem();
            self.slot(|c| {
                c.kind == ObjectType::Frame
                    && c.object.body(mem).is_ok_and(|body| body.raw() == phys)
            })
        }

        /// The thread enters at the instruction before `after` with
        /// these registers; what became of it, and the registers it
        /// has then, if any are the machine's.
        fn enter(
            &mut self,
            entry: Entry,
            after: u64,
            set: &[(columen_abi::x86_64::Register, u64)],
            mut other: impl FnMut(&registers::Registers) -> bool,
        ) -> (Went, Option<registers::Registers>) {
            self.enter_with(entry, after, set, |_, r| other(r))
        }

        /// The same, with a look at the kernel for whoever is asked
        /// about a trap number the ABI does not know.
        fn enter_with(
            &mut self,
            entry: Entry,
            after: u64,
            set: &[(columen_abi::x86_64::Register, u64)],
            other: impl FnMut(
                &columen_core::Kernel<columen_hal::ram::Ram<Memory>>,
                &registers::Registers,
            ) -> bool,
        ) -> (Went, Option<registers::Registers>) {
            let mut r = registers::Registers {
                instruction: after,
                ..Default::default()
            };
            for (which, value) in set {
                r.general[usize::from(which.raw())] = *value;
            }
            self.hw.arrive(r);
            let thread = self.b.kernel.thread_on(0).unwrap();
            let went = call::entered(
                &mut self.b.kernel,
                &mut self.hw,
                0,
                self.cores,
                entry,
                other,
            )
            .unwrap();
            assert_eq!(self.hw.broken(), None);
            // The registers of the thread that came in: on the core
            // still, or, when the core found nothing to run and
            // set its idle word, saved in the thread.
            let left = self.hw.registers_mut().copied().or_else(|| {
                let mem = self.b.kernel.mem();
                let area = registers::area(mem, thread?).ok()?;
                registers::read(mem, area).ok()
            });
            (went, left)
        }

        /// The core, idle since the one thread it had stopped, is
        /// woken as the interrupt of another core wakes it, and
        /// looks at its queue of ready threads.
        fn wake(&mut self) {
            assert_eq!(self.b.kernel.is_idle(0), Ok(true));
            assert_eq!(self.b.kernel.serve(0, &mut self.hw), Ok(true));
            assert_eq!(self.b.kernel.is_idle(0), Ok(false));
        }

        /// A call of a method on the capability in `slot`, from the
        /// trap page: the status the thread gets.
        fn method(&mut self, slot: u32, method: Method, words: u8) -> (Went, u64) {
            let info = MessageInfo::new(method.raw(), words, 0).unwrap();
            let (went, r) = self.enter(
                Entry::Call,
                CALL_FROM,
                &[
                    (TRAP, Trap::Call.raw()),
                    (CAPABILITY, SlotAddr::root(slot).raw()),
                    (HEADER, info.raw()),
                ],
                |_| panic!("asked about a trap the kernel knows"),
            );
            let r = r.unwrap();
            // Whatever the answer, the thread goes on after the call.
            assert_eq!(r.instruction, CALL_FROM);
            (went, r.general[usize::from(TRAP.raw())])
        }
    }

    impl Runs {
        /// A call of a method with message words: the status.
        fn call(&mut self, slot: u32, method: Method, words: &[u64]) -> u64 {
            use columen_abi::x86_64::WORDS;
            let info = MessageInfo::new(method.raw(), words.len() as u8, 0).unwrap();
            let mut set = vec![
                (TRAP, Trap::Call.raw()),
                (CAPABILITY, SlotAddr::root(slot).raw()),
                (HEADER, info.raw()),
            ];
            set.extend(WORDS.iter().copied().zip(words.iter().copied()));
            let (went, r) = self.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            assert_eq!(went, Went::Back);
            r.unwrap().general[usize::from(TRAP.raw())]
        }

        /// The slots of the root CNode that nothing is in, from the
        /// last.
        fn free(&self, count: usize) -> Vec<u32> {
            let (from, to) = self.b.told.free_slots;
            let free: Vec<u32> = (from..to)
                .rev()
                .filter(|i| cap(&self.b, *i).is_none())
                .take(count)
                .collect();
            assert_eq!(free.len(), count);
            free
        }

        fn mapped(&self, at: u64) -> Option<paging::Found> {
            reachable(&self.m.memory, self.top)
                .iter()
                .find(|(a, _)| *a == at)
                .map(|(_, found)| *found)
        }
    }

    fn error(e: Error) -> u64 {
        u64::from(e.raw())
    }

    fn root(slot: u32) -> u64 {
        SlotAddr::root(slot).raw()
    }

    /// The program makes a frame from its memory, maps it, copies and
    /// moves the capability, and takes it all back: each call read
    /// from its message words as the ABI's table lays them out.
    #[test]
    fn a_program_makes_memory_maps_it_and_gives_it_up_by_calls() {
        use columen_abi::arguments::NO_SLOT;
        use columen_abi::{Access, Rights};
        let mut w = runs();
        let at = first::SEED + 0x1000;
        assert!(w.mapped(at).is_none());
        let untyped = w.cell.from;
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = ROOT_CNODE_INDEX;
        let [frame, copy, moved] = w.free(3)[..] else {
            panic!()
        };
        let frame_type = u64::from(ObjectType::Frame.raw());
        // Nowhere to put it, an object type that is none, a size no
        // number of bits is.
        for (words, answer) in [
            (vec![frame_type, 12], Error::BadArgument),
            (vec![0xff, 12, root(frame)], Error::BadArgument),
            (vec![frame_type, 1 << 8, root(frame)], Error::BadArgument),
        ] {
            assert_eq!(
                w.call(untyped, Method::UntypedRetype, &words),
                error(answer)
            );
        }
        assert!(cap(&w.b, frame).is_none());
        assert_eq!(
            w.call(
                untyped,
                Method::UntypedRetype,
                &[frame_type, 12, root(frame)]
            ),
            0
        );
        assert_eq!(cap(&w.b, frame).unwrap().kind, ObjectType::Frame);
        // Mapped to write: the access is the two lowest bits of the
        // address word, and there is no ticket.
        let write = at | u64::from(Access::Write.raw());
        assert_eq!(
            w.call(frame, Method::FrameMap, &[root(space), at | 3, NO_SLOT]),
            error(Error::BadArgument)
        );
        assert_eq!(
            w.call(frame, Method::FrameMap, &[root(space), write, root(frame)]),
            error(Error::BadArgument),
            "a ticket for a mapping that is not run"
        );
        assert!(w.mapped(at).is_none());
        assert_eq!(
            w.call(frame, Method::FrameMap, &[root(space), write, NO_SLOT]),
            0
        );
        let found = w.mapped(at).unwrap();
        assert!(found.write && found.user && !found.run);
        // A copy with fewer rights; rights that are none are refused
        // before anything is looked up.
        let read = u64::from(Rights::READ.raw());
        assert_eq!(
            w.call(
                cnode,
                Method::CNodeCopy,
                &[root(frame), u64::from(copy), 0x10]
            ),
            error(Error::BadArgument)
        );
        assert_eq!(
            w.call(
                cnode,
                Method::CNodeMint,
                &[root(frame), u64::from(copy), 1 << 8, 7]
            ),
            error(Error::BadArgument)
        );
        assert_eq!(
            w.call(
                cnode,
                Method::CNodeCopy,
                &[root(frame), u64::from(copy), read]
            ),
            0
        );
        assert_eq!(cap(&w.b, copy).unwrap().rights, Rights::READ);
        assert_eq!(
            w.call(cnode, Method::CNodeMove, &[root(copy), u64::from(moved)]),
            0
        );
        assert!(cap(&w.b, copy).is_none());
        assert_eq!(cap(&w.b, moved).unwrap().rights, Rights::READ);
        // The copy goes with a revoke of what it was made from, and
        // the mapping with the capability it was made through.
        assert_eq!(w.call(cnode, Method::CNodeRevoke, &[u64::from(frame)]), 0);
        assert!(cap(&w.b, moved).is_none());
        assert!(w.mapped(at).is_some());
        assert_eq!(w.call(cnode, Method::CNodeDelete, &[u64::from(frame)]), 0);
        assert!(cap(&w.b, frame).is_none());
        assert!(w.mapped(at).is_none());
        assert_eq!(w.hw.cpu().pages, [at]);
        // Code of its own making: a frame sealed, vouched for with a
        // ticket from the grant, and mapped to run with that ticket.
        // The access is cut from the address word, both bits of it.
        let grant = w.b.told.controls[2];
        assert_eq!(
            w.call(
                untyped,
                Method::UntypedRetype,
                &[frame_type, 12, root(frame)]
            ),
            0
        );
        let run = at | u64::from(Access::Exec.raw());
        assert_eq!(
            w.call(frame, Method::FrameMap, &[root(space), run, NO_SLOT]),
            error(Error::NoRights),
            "nothing vouches for it"
        );
        assert_eq!(w.call(frame, Method::FrameSeal, &[]), 0);
        assert_eq!(
            w.call(grant, Method::ExecGrantEndorse, &[root(frame), root(copy)]),
            0
        );
        assert_eq!(
            w.call(frame, Method::FrameMap, &[root(space), run, root(copy)]),
            0
        );
        let found = w.mapped(at).unwrap();
        assert!(found.run && found.user && !found.write);
    }

    /// A program reaches the calls about devices: a DMA domain is made
    /// by the IommuControl capability, and a machine whose kernel was
    /// given no groups has no device to issue, whatever number is
    /// asked for. The device named to `Attach` and `Detach` is read
    /// from the first word as a slot.
    #[test]
    fn a_program_reaches_the_calls_about_devices() {
        let mut w = runs();
        let untyped = w.cell.from;
        let iommu = w.b.told.controls[1];
        let [domain, device] = w.free(2)[..] else {
            panic!()
        };
        assert_eq!(
            w.call(
                iommu,
                Method::IommuControlMakeDomain,
                &[root(untyped), root(domain)]
            ),
            0
        );
        for group in [0, 1, 255, 1 << 16, u64::MAX] {
            assert_eq!(
                w.call(
                    iommu,
                    Method::IommuControlIssueDevice,
                    &[group, root(device)]
                ),
                error(Error::BadArgument),
                "group {group}"
            );
        }
        // One word too few, and a slot with nothing in it.
        assert_eq!(
            w.call(iommu, Method::IommuControlIssueDevice, &[0]),
            error(Error::BadArgument)
        );
        for method in [Method::DmaDomainAttach, Method::DmaDomainDetach] {
            assert_eq!(
                w.call(domain, method, &[root(device)]),
                error(Error::EmptySlot),
                "{method:?}"
            );
            assert_eq!(
                w.call(domain, method, &[root(iommu)]),
                error(Error::WrongKind),
                "{method:?}"
            );
            assert_eq!(w.call(domain, method, &[]), error(Error::BadArgument));
            // Made on something that is no domain.
            assert_eq!(
                w.call(iommu, method, &[root(device)]),
                error(Error::BadMethod),
                "{method:?}"
            );
        }
    }

    /// A domain with a top table, and the device of group 0 issued:
    /// `(domain, device)` by slot, and the number the group's first
    /// function speaks under.
    fn with_a_device(w: &mut Runs) -> (u32, u32, u16) {
        let untyped = w.cell.from;
        let iommu = w.b.told.controls[1];
        let [domain, device, table] = w.free(3)[..] else {
            panic!()
        };
        assert_eq!(
            w.call(iommu, Method::IommuControlIssueDevice, &[0, root(device)]),
            0
        );
        assert_eq!(
            w.call(
                iommu,
                Method::IommuControlMakeDomain,
                &[root(untyped), root(domain)]
            ),
            0
        );
        let kind = u64::from(ObjectType::PageTable.raw());
        assert_eq!(
            w.call(untyped, Method::UntypedRetype, &[kind, 0, root(table)]),
            0
        );
        assert_eq!(
            w.call(domain, Method::DmaDomainMapTable, &[root(table), 0, 1]),
            0
        );
        let kept = super::kept_functions(&w.m, w.b.facts.started.unwrap().kept);
        let number = kept.iter().find(|f| f.group == 0).unwrap().id;
        (domain, device, number)
    }

    /// A device's interrupt from the table to the driver, by the calls
    /// a program makes. The IrqControl capability is among those the
    /// root task is told of. A handler's entry of its group's table
    /// refuses until the handler has a notification, then names the
    /// handler's core and a vector for handlers; an arrival there
    /// sets the notification's bit and the interrupt controller is
    /// told; arrivals nobody answers are counted, and at the limit
    /// the entry refuses again and the unit is told to read the
    /// table, until `Ack`. Revoking the device ends it: the entry
    /// refuses, the unit is told and waited for, and what still
    /// arrives at the vector is nobody's and passed over.
    #[test]
    fn a_devices_interrupt_goes_from_its_groups_table_to_its_handlers_notification() {
        use columen_hal::amdvi;
        let mut w = runs_with_an_iommu();
        let (_, device, number) = with_a_device(&mut w);
        let untyped = w.cell.from;
        let [control, iommu] = [w.b.told.controls[3], w.b.told.controls[1]];
        let [handler, bell, other] = w.free(3)[..] else {
            panic!()
        };
        let kind = u64::from(ObjectType::Notification.raw());
        assert_eq!(
            w.call(untyped, Method::UntypedRetype, &[kind, 0, root(bell)]),
            0
        );
        let issue =
            |w: &mut Runs, words: &[u64]| w.call(control, Method::IrqControlIssueHandler, words);
        let right = [root(untyped), root(device), 0, 1, 0, root(handler)];
        // One word too few, and each word wrong in turn.
        assert_eq!(issue(&mut w, &right[..5]), error(Error::BadArgument));
        for (word, with, answer) in [
            (0, root(bell), Error::WrongKind),
            (1, root(bell), Error::WrongKind),
            (1, root(handler), Error::EmptySlot),
            (2, 64, Error::BadArgument),
            (2, 1 << 8, Error::BadArgument),
            (3, 0, Error::BadArgument),
            (3, 3, Error::BadArgument),
            (3, 64, Error::BadArgument),
            (4, 2, Error::BadArgument),
            (4, 1 << 8, Error::BadArgument),
            (5, root(bell), Error::OccupiedSlot),
        ] {
            let mut words = right;
            words[word] = with;
            assert_eq!(issue(&mut w, &words), error(answer), "word {word} = {with}");
        }
        // An entry that is no multiple of the count.
        let mut odd = right;
        (odd[2], odd[3]) = (1, 2);
        assert_eq!(issue(&mut w, &odd), error(Error::BadArgument));
        // Made on something that is not the control, and the calls of
        // a handler made on something that is no handler.
        assert_eq!(
            w.call(iommu, Method::IrqControlIssueHandler, &right),
            error(Error::BadMethod)
        );
        for (method, words) in [
            (Method::IrqHandlerSetNotification, &[root(bell)][..]),
            (Method::IrqHandlerAck, &[][..]),
        ] {
            assert_eq!(w.call(control, method, words), error(Error::BadMethod));
            assert_eq!(w.call(bell, method, words), error(Error::BadMethod));
        }

        let started = w.b.facts.started.unwrap();
        let unit = started.units().next().unwrap();
        // Entry `index` of group 0's table.
        let entry = |w: &Runs, index: u64| {
            let word = w.m.memory.load(started.interrupts + 8 * (index / 2));
            (word >> (32 * (index % 2))) as u32
        };
        // How often the unit was told to read the function's table
        // again.
        let told = |w: &Runs| {
            (0..256u64)
                .filter(|n| {
                    let at = unit.commands + 16 * n;
                    [w.m.memory.load(at), w.m.memory.load(at + 8)]
                        == amdvi::invalidate_interrupts(number)
                })
                .count()
        };
        let arrives = |w: &mut Runs, vector: u8| {
            let before = w.hw.cpu().msrs.len();
            let (went, _) = w.enter(Entry::Interrupt(vector), ENTRY, &[], |_| panic!());
            assert_eq!(went, Went::Back);
            // The controller is told, once, whatever came of it.
            assert_eq!(
                w.hw.cpu().msrs[before..],
                [(columen_hal::apic::msr::END, 0)]
            );
        };
        let waits = |w: &mut Runs| {
            let set = [
                (TRAP, Trap::Wait.raw()),
                (CAPABILITY, root(bell)),
                (TIMEOUT, u64::MAX),
            ];
            let (went, r) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            assert_eq!(went, Went::Back);
            let r = r.unwrap();
            (
                r.general[usize::from(TRAP.raw())],
                r.general[usize::from(CAPABILITY.raw())],
            )
        };
        let state = |w: &Runs| {
            let h = cap(&w.b, handler).unwrap().object;
            let s = h.irq_state(w.b.kernel.mem()).unwrap();
            (s.pending, s.arrivals, s.stormed)
        };

        // Bound, with no notification: the entry refuses still.
        let before = told(&w);
        assert_eq!(issue(&mut w, &right), 0);
        // What an interrupt at its vector costs the kernel is counted
        // for the handler and for the core, whatever came of it.
        STEP.with(|step| step.set(7));
        arrives(&mut w, 0x30);
        STEP.with(|step| step.set(0));
        let own = cap(&w.b, handler)
            .unwrap()
            .object
            .irq_spent(w.b.kernel.mem())
            .unwrap();
        assert!(own > 0);
        assert_eq!(w.b.kernel.handler_spent(0, 0), Ok(Some(own)));
        assert!(w.b.kernel.interrupts_spent(0).unwrap() >= own);
        assert_eq!(w.b.kernel.interrupts_spent(1), Ok(0));
        // Whoever holds the control of time reads the core's count,
        // as an answer of one word; a core there is none of is
        // refused, and the registers are then as they were.
        {
            use columen_abi::x86_64::WORDS;
            let sched = w.b.told.controls[0];
            let asks_on = |w: &mut Runs, sched: u32, core: u64| {
                let info = MessageInfo::new(Method::SchedControlInterruptTime.raw(), 1, 0).unwrap();
                let set = [
                    (TRAP, Trap::Call.raw()),
                    (CAPABILITY, SlotAddr::root(sched).raw()),
                    (HEADER, info.raw()),
                    (WORDS[0], core),
                ];
                let (went, r) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
                assert_eq!(went, Went::Back);
                let r = r.unwrap();
                [TRAP, HEADER, WORDS[0]].map(|which| r.general[usize::from(which.raw())])
            };
            let asks = |w: &mut Runs, core: u64| asks_on(w, sched, core);
            let all = w.b.kernel.interrupts_spent(0).unwrap();
            let one = MessageInfo::new(0, 1, 0).unwrap().raw();
            assert_eq!(asks(&mut w, 0), [0, one, all]);
            let info = MessageInfo::new(Method::SchedControlInterruptTime.raw(), 1, 0).unwrap();
            assert_eq!(
                asks(&mut w, 64),
                [error(Error::BadArgument), info.raw(), 64]
            );
            // It only reads: a copy that may only read is answered,
            // and one that may only write is not (C-B-6). The first
            // cannot hand out time.
            let free = w.free(2);
            for (to, rights) in free
                .iter()
                .zip([columen_abi::Rights::READ, columen_abi::Rights::WRITE])
            {
                let words = [root(sched), u64::from(*to), u64::from(rights.raw())];
                assert_eq!(
                    w.call(columen_core::ROOT_CNODE_INDEX, Method::CNodeCopy, &words),
                    0
                );
            }
            assert_eq!(asks_on(&mut w, free[0], 0), [0, one, all]);
            assert_eq!(asks_on(&mut w, free[1], 0)[0], error(Error::NoRights));
            let time = [root(free[0]), columen_abi::ENDLESS, 0, 0];
            assert_eq!(
                w.call(free[0], Method::SchedControlConfigure, &time),
                error(Error::NoRights)
            );
        }
        // The entry has its handler; another entry does not go into
        // a slot that is taken.
        let mut elsewhere = right;
        elsewhere[5] = root(other);
        assert_eq!(issue(&mut w, &elsewhere), error(Error::AlreadyBound));
        let mut next = right;
        next[2] = 1;
        assert_eq!(issue(&mut w, &next), error(Error::OccupiedSlot));
        assert_eq!(entry(&w, 0), amdvi::INTERRUPT_REFUSED);
        assert_eq!(
            w.call(handler, Method::IrqHandlerSetNotification, &[root(bell)]),
            0
        );
        // Core 0 is the processor numbered 0 at the controllers; the
        // first vector of a core for handlers is 0x30.
        assert_eq!(Some(entry(&w, 0)), amdvi::interrupt_entry(0, 0x30));
        assert_eq!(entry(&w, 0), 0x0030_0001);
        assert_eq!(entry(&w, 1), amdvi::INTERRUPT_REFUSED);
        assert_eq!(
            w.call(handler, Method::IrqHandlerSetNotification, &[root(bell)]),
            error(Error::AlreadyBound)
        );
        assert_eq!(told(&w), before);

        // It arrives while the program runs: the bit is there.
        arrives(&mut w, 0x30);
        assert_eq!(state(&w), (true, 0, false));
        assert_eq!(waits(&mut w), (0, 1));
        // Nobody answers: the next are counted and set nothing, and
        // at the limit the entry is off and the unit told.
        for n in 1..columen_core::MOST_UNANSWERED {
            arrives(&mut w, 0x30);
            assert_eq!(state(&w), (true, n, false));
            assert_eq!(entry(&w, 0), 0x0030_0001);
        }
        arrives(&mut w, 0x30);
        assert_eq!(state(&w), (true, columen_core::MOST_UNANSWERED, true));
        assert_eq!(entry(&w, 0), amdvi::INTERRUPT_REFUSED);
        assert_eq!(told(&w), before + 1);
        // What the unit still sends from what it had read counts no
        // further.
        arrives(&mut w, 0x30);
        assert_eq!(state(&w), (true, columen_core::MOST_UNANSWERED, true));
        // The driver answers: the entry is on again, and the next
        // arrival is delivered.
        assert_eq!(w.call(handler, Method::IrqHandlerAck, &[]), 0);
        assert_eq!(state(&w), (false, 0, false));
        assert_eq!(entry(&w, 0), 0x0030_0001);
        arrives(&mut w, 0x30);
        assert_eq!(waits(&mut w), (0, 1));
        assert_eq!(w.call(handler, Method::IrqHandlerAck, &[]), 0);
        // A vector for handlers that no handler has: passed over.
        arrives(&mut w, 0x31);
        arrives(&mut w, 0xaf);
        assert_eq!(state(&w), (false, 0, false));

        // The device is taken back: the handler's copy goes, the
        // entry refuses, the unit is told and has answered when the
        // call returns.
        let cnode = columen_core::ROOT_CNODE_INDEX;
        assert_eq!(w.call(cnode, Method::CNodeRevoke, &[u64::from(device)]), 0);
        assert_eq!(entry(&w, 0), amdvi::INTERRUPT_REFUSED);
        assert_eq!(told(&w), before + 2);
        assert_eq!(
            w.call(handler, Method::IrqHandlerAck, &[]),
            error(Error::NotMapped)
        );
        arrives(&mut w, 0x30);
        assert_eq!(
            w.b.kernel.vector_names(0, 0),
            Ok(None),
            "the core names the handler no more"
        );
        assert_eq!(w.hw.broken(), None);
    }

    /// The first two words of a function's entry in the unit's table.
    fn entry_of(w: &Runs, number: u16) -> [u64; 2] {
        let table = w.m.wires.model.borrow().registers[&super::IOMMU_UNIT] & 0xf_ffff_ffff_f000;
        let at = table + 32 * u64::from(number);
        [w.m.memory.load(at), w.m.memory.load(at + 8)]
    }

    /// A program attaches a device by a call, on a machine with a unit
    /// (review finding C-H5-18). The call returns when the unit has
    /// answered, and by then the function's entry leads to the domain
    /// under the group's number; a detach puts it back as it was. If
    /// what stands between the group and the others reads otherwise
    /// than at boot, `Attach` is refused with `PathChanged` and the
    /// entry is as it was.
    #[test]
    fn a_program_attaches_a_device_and_the_path_is_read_again() {
        let mut w = runs_with_an_iommu();
        let (domain, device, number) = with_a_device(&mut w);
        let blocked = entry_of(&w, number);
        // Blocked: valid, no table, nothing let through.
        assert_eq!(blocked[0] & 3, 3, "{blocked:x?}");
        assert_eq!(blocked[0] >> 9 & 7, 0, "{blocked:x?}");

        assert_eq!(w.call(domain, Method::DmaDomainAttach, &[root(device)]), 0);
        let behind = entry_of(&w, number);
        assert!(behind[0] >> 9 & 7 != 0, "{behind:x?}");
        assert_eq!(behind[0] & 3, 3);
        // The group's number is the group's place and one.
        assert_eq!(behind[1] & 0xffff, 1);
        assert_eq!(
            w.call(domain, Method::DmaDomainAttach, &[root(device)]),
            error(Error::AlreadyMapped)
        );
        assert_eq!(w.call(domain, Method::DmaDomainDetach, &[root(device)]), 0);
        assert_eq!(entry_of(&w, number)[0], blocked[0]);

        // The function's header says something else now: another
        // layout. Nothing is written for the refused call.
        let header = super::IOMMU_ECAM + (u64::from(number) << 12) + 0x0e;
        let was = w.m.wires.model.borrow().config[&header];
        w.m.wires.model.borrow_mut().config.insert(header, was ^ 1);
        let made = w.m.wires.model.borrow().made.len();
        assert_eq!(
            w.call(domain, Method::DmaDomainAttach, &[root(device)]),
            error(Error::PathChanged)
        );
        assert_eq!(entry_of(&w, number)[0], blocked[0]);
        assert!(w.m.wires.model.borrow().made[made..]
            .iter()
            .all(|(what, ..)| *what == 'r'));
        // As it was: attached.
        w.m.wires.model.borrow_mut().config.insert(header, was);
        assert_eq!(w.call(domain, Method::DmaDomainAttach, &[root(device)]), 0);
        assert_eq!(entry_of(&w, number), behind);
    }

    /// A call that waits for the unit reads what the unit has answered
    /// each time it is looked at, and returns only then (review
    /// finding C-H5-18: without that reading the call never returns,
    /// which only a boot in an emulator showed).
    #[test]
    fn a_call_that_waits_for_the_iommu_returns_when_the_unit_has_answered() {
        let mut w = runs_with_an_iommu();
        let (domain, device, number) = with_a_device(&mut w);
        assert_eq!(w.b.kernel.start_core(1), Ok(()));
        // The unit reads its commands and answers no wait.
        w.m.wires.model.borrow_mut().mute = true;
        let info = MessageInfo::new(Method::DmaDomainAttach.raw(), 1, 0).unwrap();
        let (went, _) = w.enter(
            Entry::Call,
            CALL_FROM,
            &[
                (TRAP, Trap::Call.raw()),
                (CAPABILITY, SlotAddr::root(domain).raw()),
                (HEADER, info.raw()),
                (columen_abi::x86_64::WORDS[0], root(device)),
            ],
            |_| panic!("asked about a trap the kernel knows"),
        );
        let Went::Waiting(pending) = went else {
            panic!("{went:?}")
        };
        // The entry is written; the call has not returned.
        assert!(entry_of(&w, number)[0] >> 9 & 7 != 0);
        let _ = w.b.kernel.serve(1, &mut Loads::default());
        for _ in 0..3 {
            assert_eq!(
                call::waited(&mut w.b.kernel, &mut w.hw, 0, 2, pending),
                Ok(Went::Waiting(pending))
            );
        }
        // The unit answers its last wait: the word it was asked to
        // write, where it was asked to write it.
        {
            let model = w.m.wires.model.borrow();
            let buffer = model.registers[&(super::IOMMU_UNIT + 8)] & 0xf_ffff_ffff_f000;
            let tail = model.registers[&(super::IOMMU_UNIT + super::UNIT_TAIL)];
            let mut waits = 0;
            for at in (0..tail).step_by(16) {
                let first = w.m.memory.load(buffer + at);
                if first >> 60 == 1 && first & 1 == 1 {
                    let second = w.m.memory.load(buffer + at + 8);
                    w.m.memory.put_words(first & 0xf_ffff_ffff_fff8, &[second]);
                    waits += 1;
                }
            }
            assert!(waits > 0);
        }
        assert_eq!(
            call::waited(&mut w.b.kernel, &mut w.hw, 0, 2, pending),
            Ok(Went::Back)
        );
        assert_eq!(
            w.hw.registers_mut().unwrap().general[usize::from(TRAP.raw())],
            0
        );
        assert_eq!(w.hw.broken(), None);
    }

    /// The slot a CNode's method changes is in the CNode the call is
    /// made on, and the capability it is made on must carry the
    /// rights for that: to put a capability there it must be
    /// writable, to copy one out readable, to delete one that
    /// carries the owner's right both. A capability that only names
    /// the kind of call gives nothing (review finding C-H3d-15).
    #[test]
    fn a_cnodes_method_needs_the_rights_on_the_capability_it_is_made_on() {
        use columen_abi::arguments::{layout, Reach, Word};
        use columen_abi::Rights;
        let mut w = runs();
        let untyped = w.cell.from;
        let thread = w.thread_slot();
        let cnode = ROOT_CNODE_INDEX;
        let [second, reader, writer, out] = w.free(4)[..] else {
            panic!()
        };
        let kind = u64::from(ObjectType::CNode.raw());
        assert_eq!(
            w.call(untyped, Method::UntypedRetype, &[kind, 4, root(second)]),
            0
        );
        let (read, write) = (
            u64::from(Rights::READ.raw()),
            u64::from(Rights::WRITE.raw()),
        );
        for (to, rights) in [(reader, read), (writer, write)] {
            assert_eq!(
                w.call(
                    cnode,
                    Method::CNodeCopy,
                    &[root(second), u64::from(to), rights]
                ),
                0
            );
        }
        let within = |cnode: u32, index: u32| SlotAddr::within(cnode, index).unwrap().raw();
        let all = u64::from(Rights::ALL.raw());
        // What the table says of the two slots of a copy.
        let copy = layout(Method::CNodeCopy).unwrap();
        assert_eq!(copy.word(0), Some(Word::Slot(Reach::Use)));
        assert_eq!(copy.word(1), Some(Word::Index(Reach::Place)));
        // Made on the reader's capability a copy puts nothing there,
        // wherever it comes from; made on the root CNode it does not
        // reach the second CNode at all.
        assert_eq!(
            w.call(reader, Method::CNodeCopy, &[root(thread), 1, all]),
            error(Error::NoRights)
        );
        assert_eq!(
            w.call(second, Method::CNodeCopy, &[root(thread), 1, all]),
            0
        );
        // A capability is copied out through the reader's, into the
        // root CNode, and not through the writer's.
        assert_eq!(
            w.call(
                cnode,
                Method::CNodeCopy,
                &[within(writer, 1), u64::from(out), all]
            ),
            error(Error::NoRights)
        );
        assert_eq!(
            w.call(
                cnode,
                Method::CNodeCopy,
                &[within(reader, 1), u64::from(out), all]
            ),
            0
        );
        assert_eq!(cap(&w.b, out).unwrap().kind, ObjectType::Thread);
        assert_eq!(
            w.call(reader, Method::CNodeDelete, &[1]),
            error(Error::NoRights)
        );
        assert_eq!(w.call(writer, Method::CNodeDelete, &[1]), 0);
        // A capability that carries the owner's right is deleted
        // only through a CNode capability that reads and writes:
        // write alone, a drop box, is not enough.
        assert_eq!(
            w.call(second, Method::CNodeCopyOwner, &[root(thread), 3, all]),
            0
        );
        assert_eq!(
            w.call(writer, Method::CNodeDelete, &[3]),
            error(Error::NoRights)
        );
        assert_eq!(
            w.call(writer, Method::CNodeRevoke, &[3]),
            error(Error::NoRights)
        );
        assert_eq!(w.call(second, Method::CNodeDelete, &[3]), 0);
        // The capability the call is made on is one of the root
        // CNode's, and the index is one: an address goes through one
        // other CNode at most.
        let info = MessageInfo::new(Method::CNodeDelete.raw(), 1, 0).unwrap();
        let set = [
            (TRAP, Trap::Call.raw()),
            (CAPABILITY, within(second, 5)),
            (HEADER, info.raw()),
            (columen_abi::x86_64::WORDS[0], 1),
        ];
        assert_eq!(
            w.call(second, Method::CNodeCopy, &[root(second), 5, all]),
            0
        );
        let (went, r) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(
            r.unwrap().general[usize::from(TRAP.raw())],
            error(Error::InvalidSlot)
        );
        assert_eq!(
            w.call(second, Method::CNodeDelete, &[1 << 32]),
            error(Error::BadArgument)
        );
        // Five places for new objects need a seventh word.
        let before = w.m.memory.words.borrow().clone();
        let places: Vec<u64> = [kind, 4]
            .into_iter()
            .chain((2..7).map(|i| within(second, i)))
            .collect();
        assert_eq!(
            w.call(untyped, Method::UntypedRetype, &places),
            error(Error::Unsupported)
        );
        assert_eq!(*w.m.memory.words.borrow(), before);
    }

    /// The core leaves for the first cell with the registers the
    /// kernel gave its thread, read from where the thread keeps them.
    #[test]
    fn the_core_leaves_for_the_first_cell_with_the_registers_it_was_given() {
        let mut w = runs();
        let frame = w.hw.depart(w.b.kernel.mem(), w.cell.thread).unwrap();
        assert_eq!(frame.rip, ENTRY);
        assert_eq!(frame.rsp, first::STACK_TOP - 8);
        assert_eq!(frame.rdi, first::INFO);
        assert_eq!((frame.cs, frame.ss), (0x23, 0x1b));
        assert_eq!(frame.rflags, 0x202);
        for other in [
            frame.rax, frame.rbx, frame.rcx, frame.rdx, frame.rsi, frame.rbp, frame.r8, frame.r9,
            frame.r10, frame.r11, frame.r12, frame.r13, frame.r14, frame.r15,
        ] {
            assert_eq!(other, 0);
        }
        // They are the machine's from then on, for the thread's first
        // entry to replace.
        assert_eq!(w.hw.registers_mut().map(|r| r.instruction), Some(ENTRY));
        // Registers no thread may leave with are refused at the door.
        w.hw.arrive(registers::Registers {
            instruction: 1 << 47,
            ..Default::default()
        });
        assert_eq!(
            w.hw.depart(w.b.kernel.mem(), w.cell.thread),
            Err(Depart::Registers(registers::Refused::Instruction(1 << 47)))
        );
    }

    /// A trap is a call only from the trap page, with a number that
    /// is one; whatever else arrives is the thread's fault and
    /// changes nothing.
    #[test]
    fn a_trap_is_a_call_from_the_trap_page_and_a_fault_from_anywhere_else() {
        let mut w = runs();
        let before = w.m.memory.words.borrow().clone();
        let yields = [(TRAP, Trap::Yield.raw())];
        // From the page: made, answered 0, and the thread goes on.
        let (went, r) = w.enter(Entry::Call, CALL_FROM, &yields, |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(r.unwrap().general[usize::from(TRAP.raw())], 0);
        assert_eq!(r.unwrap().instruction, CALL_FROM);
        // From the image, from the last byte of the page (the
        // instruction would end outside), from just before it.
        for after in [
            ENTRY + 2,
            first::TRAP_PAGE + 0x1001,
            first::TRAP_PAGE + 1,
            2,
            0,
        ] {
            let (went, r) = w.enter(Entry::Call, after, &yields, |_| panic!("{after:#x}"));
            assert_eq!(
                went,
                Went::Fault(Faulted::TrapOutsideTrapPage),
                "{after:#x}"
            );
            // The registers are as they came, the number too.
            assert_eq!(r.unwrap().instruction, after);
            assert_eq!(
                r.unwrap().general[usize::from(TRAP.raw())],
                Trap::Yield.raw()
            );
        }
        // The last place inside the page is a call.
        let (went, _) = w.enter(
            Entry::Call,
            first::TRAP_PAGE + 0x1000,
            &yields,
            |_| panic!(),
        );
        assert_eq!(went, Went::Back);
        // A number that is no trap: the thread's fault, unless the
        // image says the number is one of its own.
        let odd = [(TRAP, 99)];
        let (went, _) = w.enter(Entry::Call, CALL_FROM, &odd, |_| false);
        assert_eq!(went, Went::Fault(Faulted::NoSuchTrap(99)));
        let mut asked = 0;
        let (went, r) = w.enter(Entry::Call, CALL_FROM, &odd, |r| {
            asked += 1;
            r.general[usize::from(TRAP.raw())] == 99
        });
        assert_eq!((went, asked), (Went::Back, 1));
        assert_eq!(r.unwrap().general[usize::from(TRAP.raw())], 0);
        // What the processor refused is passed on as it came.
        let fault = Entry::Fault {
            vector: 14,
            error: 6,
            address: 0x1234,
        };
        let (went, _) = w.enter(fault, ENTRY, &[], |_| panic!());
        assert_eq!(
            went,
            Went::Fault(Faulted::Processor {
                vector: 14,
                error: 6,
                address: 0x1234
            })
        );
        // An interrupt that went away before it was taken: the
        // thread goes on and the controller is told nothing.
        let told = w.hw.cpu().msrs.len();
        let (went, _) = w.enter(
            Entry::Interrupt(columen_hal::apic::SPURIOUS_VECTOR),
            ENTRY,
            &[],
            |_| panic!(),
        );
        assert_eq!(went, Went::Back);
        // None of this told the processor anything, and it wrote one
        // word of memory: in the thread, the number of the kernel
        // entry in which it last joined its queue (it yielded).
        {
            let now = w.m.memory.words.borrow();
            let changed = now.iter().filter(|(k, v)| before.get(*k) != Some(*v));
            assert_eq!((changed.count(), now.len()), (1, before.len()));
        }
        // (A thread that yields leaves the core and is taken from
        // the queue again: the kernel's table and then its own, for
        // each of the two calls that were made.)
        assert_eq!((w.hw.cpu().roots.len(), w.hw.cpu().pages.len()), (5, 0));
        assert_eq!(w.hw.cpu().msrs.len(), told);
        // The one interrupt each of the old controllers can still
        // raise when it is masked: passed over, and nobody is told.
        for vector in [0x27u8, 0x2f] {
            let (went, _) = w.enter(Entry::Interrupt(vector), ENTRY, &[], |_| panic!());
            assert_eq!(went, Went::Back, "{vector}");
            assert_eq!(w.hw.cpu().msrs.len(), told);
        }
        // Any other interrupt was asked for by nothing, and is not
        // passed over: the machine stops.
        for vector in [32u8, 0x26, 0x28, 0x2e, 0x30, 0x80, 0xef, 0xf2, 0xfe] {
            let (went, _) = w.enter(Entry::Interrupt(vector), ENTRY, &[], |_| panic!());
            assert!(
                matches!(went, Went::Unbuilt(why) if why.contains("nothing asked for")),
                "{vector}: {went:?}"
            );
            assert_eq!(w.hw.cpu().msrs.len(), told);
        }
    }

    /// Another core asks this one, which runs a program, to look at
    /// its records: it looks, tells its interrupt controller that the
    /// interrupt was handled, once and after it looked, and the
    /// program goes on.
    #[test]
    fn a_core_that_runs_a_program_answers_when_it_is_asked() {
        use columen_hal::x86_64::SERVE_VECTOR;
        let mut w = runs();
        let before = w.hw.cpu().msrs.len();
        let (went, _) = w.enter(Entry::Interrupt(SERVE_VECTOR), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(
            w.hw.cpu().msrs[before..],
            [(columen_hal::apic::msr::END, 0)]
        );
    }

    /// What a call names is looked up and judged before anything is
    /// done, and the answer is the error's number.
    #[test]
    fn a_call_is_refused_with_the_number_of_what_is_wrong_with_it() {
        let mut w = runs();
        let before = w.m.memory.words.borrow().clone();
        let (seed, thread) = (w.frame_slot(first::SEED), w.thread_slot());
        // The last slot the boot left empty: the cell fills from the first.
        let free = w.b.told.free_slots.1 - 1;
        assert!(cap(&w.b, free).is_none());
        for (slot, method, words, answer) in [
            // A method of another kind of object, and a number that
            // is no method.
            (seed, Method::ThreadSuspend, 0, Error::BadMethod),
            (thread, Method::FrameUnmap, 0, Error::BadMethod),
            // Arguments where there are none.
            (seed, Method::FrameUnmap, 1, Error::BadArgument),
            (seed, Method::FrameSeal, 6, Error::BadArgument),
            (thread, Method::ThreadSuspend, 240, Error::BadArgument),
            // Fewer words than the method has, and more.
            (seed, Method::FrameMap, 2, Error::BadArgument),
            (seed, Method::FrameMap, 4, Error::BadArgument),
            // A method whose arguments are not laid out yet.
            (thread, Method::ThreadSetPriority, 0, Error::Unsupported),
            (thread, Method::ThreadSetPriority, 3, Error::Unsupported),
            // No capability there, and no slot.
            (free, Method::FrameUnmap, 0, Error::EmptySlot),
            (1 << 20, Method::FrameUnmap, 0, Error::InvalidSlot),
        ] {
            let (went, status) = w.method(slot, method, words);
            assert_eq!(
                (went, status),
                (Went::Back, error(answer)),
                "{method:?} on {slot}"
            );
        }
        // A header that is none, a label that is none, traps not
        // read yet.
        for (set, answer) in [
            (
                vec![(TRAP, 0), (CAPABILITY, u64::from(seed)), (HEADER, 1 << 40)],
                Error::BadArgument,
            ),
            (
                vec![(TRAP, 0), (CAPABILITY, u64::from(seed)), (HEADER, 0xffff)],
                Error::BadMethod,
            ),
            // A method takes no capabilities to carry along.
            (
                vec![
                    (TRAP, 0),
                    (CAPABILITY, u64::from(seed)),
                    (
                        HEADER,
                        MessageInfo::new(Method::FrameUnmap.raw(), 0, 1)
                            .unwrap()
                            .raw(),
                    ),
                ],
                Error::BadArgument,
            ),
            // The message traps on a slot that is none.
            (vec![(TRAP, Trap::Recv.raw())], Error::InvalidSlot),
            (vec![(TRAP, Trap::Send.raw())], Error::InvalidSlot),
            (vec![(TRAP, Trap::ReplyRecv.raw())], Error::InvalidSlot),
            // On what is no endpoint and no Reply object.
            (
                vec![(TRAP, Trap::Recv.raw()), (CAPABILITY, u64::from(seed))],
                Error::WrongKind,
            ),
            (
                vec![(TRAP, Trap::Send.raw()), (CAPABILITY, u64::from(seed))],
                Error::WrongKind,
            ),
            (
                vec![(TRAP, Trap::ReplyRecv.raw()), (CAPABILITY, u64::from(seed))],
                Error::WrongKind,
            ),
            // A message with capabilities from a thread that has no
            // message buffer: there is nothing that names them.
            (
                vec![
                    (TRAP, Trap::ReplyRecv.raw()),
                    (CAPABILITY, u64::from(seed)),
                    (HEADER, MessageInfo::new(0, 0, 1).unwrap().raw()),
                ],
                Error::NotConfigured,
            ),
        ] {
            let set: Vec<_> = set
                .into_iter()
                .map(|(which, value)| {
                    // A slot of the root CNode is named with all ones
                    // above it.
                    let value = if which == CAPABILITY {
                        SlotAddr::root(value as u32).raw()
                    } else {
                        value
                    };
                    (which, value)
                })
                .collect();
            let (went, r) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            assert_eq!(went, Went::Back);
            assert_eq!(r.unwrap().general[usize::from(TRAP.raw())], error(answer));
        }
        assert_eq!(*w.m.memory.words.borrow(), before);
        assert_eq!((w.hw.cpu().roots.len(), w.hw.cpu().pages.len()), (1, 0));
    }

    /// `Frame.Unmap` made by the program: when the call has answered,
    /// the page is out of the tables and this processor was told to
    /// forget it.
    /// Before a core runs in an address space it has not learned,
    /// the predictors forget: by the command where the processor has
    /// it, and by filling the return stack everywhere. A build for an
    /// emulator without the command never writes the register, which
    /// is not there to write.
    #[test]
    fn the_predictor_is_told_to_forget_only_where_it_can_be_told() {
        use columen_hal::x86_64::msr;
        let with = runs_on(true);
        assert_eq!(with.hw.cpu().msrs, [(msr::PREDICTOR_COMMAND, msr::BARRIER)]);
        assert_eq!(with.hw.cpu().fills, 1);
        let without = runs_on(false);
        assert_eq!(without.hw.cpu().msrs, []);
        assert_eq!(without.hw.cpu().fills, 1);
    }

    /// With another core started, a call that takes a page away has
    /// not returned until that core has forgotten it: the core is
    /// interrupted, the caller is told to look again, and looking
    /// again changes nothing until the other has answered for
    /// itself. A core that has not started is answered for.
    #[test]
    fn a_call_waits_for_a_started_core_until_that_core_has_answered() {
        use columen_hal::x86_64::{msr::INTERRUPT_COMMAND, SERVE_VECTOR};
        let mut w = runs();
        assert_eq!(w.b.kernel.start_core(1), Ok(()));
        let seed = w.frame_slot(first::SEED);
        let info = MessageInfo::new(Method::FrameUnmap.raw(), 0, 0).unwrap();
        let (went, r) = w.enter(
            Entry::Call,
            CALL_FROM,
            &[
                (TRAP, Trap::Call.raw()),
                (CAPABILITY, SlotAddr::root(seed).raw()),
                (HEADER, info.raw()),
            ],
            |_| panic!("asked about a trap the kernel knows"),
        );
        let Went::Waiting(pending) = went else {
            panic!("{went:?}")
        };
        // The started core was interrupted, by its number at its
        // controller; the one that has not started was not.
        let asked: Vec<u64> =
            w.hw.cpu()
                .msrs
                .iter()
                .filter(|(msr, _)| *msr == INTERRUPT_COMMAND)
                .map(|(_, word)| *word)
                .collect();
        assert_eq!(asked, [1 << 32 | u64::from(SERVE_VECTOR)]);
        // No answer was written for the thread yet.
        assert_eq!(
            r.unwrap().general[usize::from(TRAP.raw())],
            Trap::Call.raw()
        );
        for _ in 0..3 {
            assert_eq!(
                call::waited(&mut w.b.kernel, &mut w.hw, 0, 3, pending),
                Ok(Went::Waiting(pending))
            );
        }
        assert_eq!(w.hw.broken(), None);
        // Nobody answers for a core that has started but itself.
        assert_eq!(w.b.kernel.serve(1, &mut Loads::default()), Ok(true));
        assert_eq!(
            call::waited(&mut w.b.kernel, &mut w.hw, 0, 3, pending),
            Ok(Went::Back)
        );
        let r = w.hw.registers_mut().copied().unwrap();
        assert_eq!(
            (r.general[usize::from(TRAP.raw())], r.instruction),
            (0, CALL_FROM)
        );
        assert_eq!(w.hw.cpu().pages, [first::SEED]);
        // It was asked once, and the third core's records are
        // answered: nothing is left for it.
        assert_eq!(
            w.hw.cpu()
                .msrs
                .iter()
                .filter(|(msr, _)| *msr == INTERRUPT_COMMAND)
                .count(),
            1
        );
        assert_eq!(w.b.kernel.serve_for_unstarted(2), Ok(false));
        assert_eq!(w.b.kernel.is_idle(1), Ok(true));
        assert_eq!(w.b.kernel.has_started(1), Ok(true));
        assert_eq!(w.b.kernel.has_started(2), Ok(false));
        assert!(w.b.kernel.has_started(3).is_err());
    }

    /// A second machine on the same memory: core 1.
    fn core_one(w: &Runs) -> Hw {
        Hw::new(
            Wired {
                memory: w.m.memory.clone(),
                roots: Vec::new(),
                pages: Vec::new(),
                msrs: Vec::new(),
                fills: 0,
                refuses: false,
                wires: None,
            },
            &Setup {
                core: 1,
                cores: &[0, 1, 2],
                kernel_root: KERNEL_ROOT,
                mask: w.b.facts.extended.mask,
                fresh: 0x7ffe_0000,
                saved_word: w.b.facts.extended.saved_word(),
                barrier: true,
                units: &[],
                functions: None,
                watches: None,
                interrupts: None,
                once: None,
            },
        )
        .unwrap()
    }

    /// A thread runs on the core its time is on, from that core's
    /// queue of ready threads, and what a core does when the thread
    /// it runs is stopped from another (review finding C-H4-1). The
    /// program makes a thread by calls and gives its time to core 1;
    /// a trap of the test image's names it; it is given registers
    /// and resumed, and core 1 finds it in its queue and runs it.
    /// The program suspends it: core 1 answers from the interrupt,
    /// finds its queue empty, and is told to idle, never to go back.
    /// Resumed, the thread is in the queue again and the idle core
    /// is woken for it; deleted, it is in no queue.
    #[test]
    fn a_thread_with_time_on_another_core_runs_there_until_it_is_stopped_from_the_first() {
        use columen_abi::ObjectType;
        use columen_hal::x86_64::SERVE_VECTOR;
        use columen_kernel::given;
        const BEGINS: u64 = 0x20_1234;
        const STACK: u64 = 0x7f_f000;
        let mut w = runs();
        assert_eq!(w.b.kernel.start_core(1), Ok(()));
        let mut other = core_one(&w);
        let block = w.cell.from;
        let slots = w.free(2);
        let (thread, sched) = (slots[0], slots[1]);
        let made = |w: &mut Runs, kind: ObjectType, to: u32| {
            w.call(
                block,
                Method::UntypedRetype,
                &[u64::from(kind.raw()), 0, root(to)],
            )
        };
        assert_eq!(made(&mut w, ObjectType::Thread, thread), 0);
        assert_eq!(made(&mut w, ObjectType::SchedContext, sched), 0);
        // Before the new thread is looked for: there is one of each.
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .expect("the first cell has the SchedControl object");
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        assert_eq!(
            w.call(
                control,
                Method::SchedControlConfigure,
                &[root(sched), columen_abi::ENDLESS, 0, 1]
            ),
            0
        );
        assert_eq!(w.call(thread, Method::ThreadSetSpace, &[root(space)]), 0);
        assert_eq!(w.call(thread, Method::ThreadSetRoot, &[root(cnode)]), 0);
        assert_eq!(
            w.call(thread, Method::ThreadBindSchedContext, &[root(sched)]),
            0
        );

        // The test image's trap: the slot is looked up within the
        // call, as the caller reaches it.
        let mut named = None;
        let (went, _) = w.enter_with(
            Entry::Call,
            CALL_FROM,
            &[
                (TRAP, columen_abi::test_image::START),
                (CAPABILITY, root(thread)),
            ],
            |k, r| {
                named = given::named(k, r);
                true
            },
        );
        assert_eq!(went, Went::Back);
        let named = named.expect("the slot the trap names");
        // Outside a call nothing is named.
        let r = registers::Registers::default();
        assert_eq!(given::named(&w.b.kernel, &r), None);

        // A core there is none of has no time to give.
        assert_eq!(
            w.call(
                control,
                Method::SchedControlConfigure,
                &[root(sched), columen_abi::ENDLESS, 0, 3]
            ),
            error(Error::BadArgument)
        );
        assert_eq!(
            w.call(
                control,
                Method::SchedControlConfigure,
                &[root(sched), columen_abi::ENDLESS, 0, 1 << 32]
            ),
            error(Error::BadArgument)
        );

        // Registers no thread may have are refused, and nothing is
        // resumed.
        assert_eq!(
            given::give(
                &mut w.b.kernel,
                &mut w.hw,
                named,
                0xffff_8000_0000_0000,
                STACK
            ),
            Err(Stop::Refused(Error::BadArgument))
        );
        given::give(&mut w.b.kernel, &mut w.hw, named, BEGINS, STACK).unwrap();
        // It is resumed: its registers cannot be given again.
        assert!(given::give(&mut w.b.kernel, &mut w.hw, named, BEGINS, STACK).is_err());

        // Core 1 looks at its queue and runs the thread, from where
        // it was told to begin. Core 0 goes on with its own: it has
        // nothing of core 1's to run.
        assert_eq!(w.b.kernel.thread_on(1), Ok(None));
        assert_eq!(w.b.kernel.look_again(0, &mut w.hw), Ok(false));
        assert_eq!(w.b.kernel.look_again(1, &mut other), Ok(true));
        let runs =
            w.b.kernel
                .thread_on(1)
                .unwrap()
                .expect("core 1 runs a thread");
        assert_ne!(Some(runs), w.b.kernel.thread_on(0).unwrap());
        let frame = other.depart(w.b.kernel.mem(), runs).unwrap();
        assert_eq!((frame.rip, frame.rsp), (BEGINS, STACK));
        assert_eq!(other.broken(), None);
        // A core that runs a thread does not look.
        w.b.kernel.look_again(1, &mut other).unwrap();

        // The program stops it. The call waits for core 1, which
        // answers from the interrupt and then runs nothing: its queue
        // is empty, it sets its idle word and is told to idle.
        let (went, _) = w.method(thread, Method::ThreadSuspend, 0);
        let Went::Waiting(pending) = went else {
            panic!("{went:?}")
        };
        // Until core 1 has answered, the thread's registers are on
        // it, and nobody who is not that core gets at them: not to
        // read what is stale, not to write what would be lost.
        let mut got = [0u64; 20];
        assert!(matches!(
            w.b.kernel.read_registers(&mut real(), named, &mut got),
            Err(Stop::Refused(Error::Busy))
        ));
        assert!(matches!(
            w.b.kernel.write_registers(&mut real(), named, &got),
            Err(Stop::Refused(Error::Busy))
        ));
        other.arrive(registers::taken(&frame, 0, 0));
        assert_eq!(
            call::entered(
                &mut w.b.kernel,
                &mut other,
                1,
                3,
                Entry::Interrupt(SERVE_VECTOR),
                |_, _| panic!()
            ),
            Ok(Went::Idle)
        );
        assert_eq!(w.b.kernel.thread_on(1), Ok(None));
        assert_eq!(w.b.kernel.is_idle(1), Ok(true));
        assert_eq!(other.broken(), None);
        let went = call::waited(&mut w.b.kernel, &mut w.hw, 0, 3, pending).unwrap();
        assert_eq!(went, Went::Back);
        assert_eq!(
            w.hw.registers_mut().unwrap().general[usize::from(TRAP.raw())],
            0
        );
        assert!(w.b.kernel.thread_on(0).unwrap().is_some());

        // The thread is not resumed: it is in no queue, and the idle
        // core has nothing to look at. Resumed, it is in the queue
        // of core 1, which is woken by the interrupt that also asks
        // for answers, and runs it. Stopped and deleted, it is in no
        // queue any more.
        w.b.kernel.look_again(1, &mut other).unwrap();
        assert_eq!(w.b.kernel.thread_on(1), Ok(None));
        assert_eq!(w.call(thread, Method::ThreadResume, &[]), 0);
        assert_eq!(w.b.kernel.thread_on(1), Ok(None));
        assert_eq!(
            call::entered(
                &mut w.b.kernel,
                &mut other,
                1,
                3,
                Entry::Interrupt(SERVE_VECTOR),
                |_, _| panic!()
            ),
            Ok(Went::Back)
        );
        assert_eq!(w.b.kernel.thread_on(1), Ok(Some(runs)));
        assert_eq!(w.b.kernel.is_idle(1), Ok(false));
        let (went, _) = w.method(thread, Method::ThreadSuspend, 0);
        let Went::Waiting(pending) = went else {
            panic!("{went:?}")
        };
        assert_eq!(w.b.kernel.serve(1, &mut other), Ok(true));
        assert_eq!(
            call::waited(&mut w.b.kernel, &mut w.hw, 0, 3, pending),
            Ok(Went::Back)
        );
        assert_eq!(w.call(cnode, Method::CNodeDelete, &[u64::from(thread)]), 0);
        w.b.kernel.look_again(1, &mut other).unwrap();
        assert_eq!(w.b.kernel.thread_on(1), Ok(None));
        assert_eq!((w.hw.broken(), other.broken()), (None, None));
    }

    /// A message longer than the registers and one that carries a
    /// capability, by the traps (kernel spec §6.1.3): refused for a
    /// thread with no message buffer; with one, the words beyond the
    /// registers go from the sender's buffer into the receiver's and
    /// no word more, the capability the sender's buffer names goes
    /// into the slot the receiver's names, a long answer comes back
    /// the same way, and a receiver that has lost its buffer is not
    /// handed a long message and waits on.
    #[test]
    fn a_long_message_and_a_capability_go_by_the_traps_through_the_buffers() {
        use columen_abi::x86_64::{SECOND, WORDS};
        use columen_abi::{buffer, ObjectType, Rights, Taking, Transfer};
        use columen_kernel::given;
        let mut w = runs();
        let client = w.cell.thread;
        let own = w.thread_slot();
        let block = w.cell.from;
        let slots = w.free(9);
        let (thread, sched, door, reply) = (slots[0], slots[1], slots[2], slots[3]);
        let (bell, mine, theirs, into) = (slots[4], slots[5], slots[6], slots[7]);
        let spare = slots[8];
        for (kind, to) in [
            (ObjectType::Thread, thread),
            (ObjectType::SchedContext, sched),
            (ObjectType::Endpoint, door),
            (ObjectType::Reply, reply),
            (ObjectType::Notification, bell),
            (ObjectType::Frame, mine),
            (ObjectType::Frame, theirs),
        ] {
            let made = w.call(
                block,
                Method::UntypedRetype,
                &[u64::from(kind.raw()), 0, root(to)],
            );
            assert_eq!(made, 0, "{kind:?}");
        }
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        for (on, method, words) in [
            (
                control,
                Method::SchedControlConfigure,
                vec![root(sched), columen_abi::ENDLESS, 0, 0],
            ),
            (thread, Method::ThreadSetSpace, vec![root(space)]),
            (thread, Method::ThreadSetRoot, vec![root(cnode)]),
            (thread, Method::ThreadBindSchedContext, vec![root(sched)]),
        ] {
            assert_eq!(w.call(on, method, &words), 0);
        }
        let server = cap(&w.b, thread).unwrap().object;
        let named = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
        let on = |w: &Runs| w.b.kernel.thread_on(0).unwrap();
        // A trap with a message of `count` words, the first six of
        // them `words`, and `caps` capabilities.
        let trap = |w: &mut Runs, trap: Trap, at: (u32, u32), words: &[u64], sizes: (u8, u8)| {
            let mut set = vec![
                (TRAP, trap.raw()),
                (CAPABILITY, root(at.0)),
                (SECOND, root(at.1)),
                (TIMEOUT, u64::MAX),
                (
                    HEADER,
                    MessageInfo::new(0x77, sizes.0, sizes.1).unwrap().raw(),
                ),
            ];
            for (n, register) in WORDS.into_iter().enumerate() {
                set.push((register, words.get(n).copied().unwrap_or(0xdead)));
            }
            let (went, r) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            assert_eq!(went, Went::Back);
            r.map(|r| r.general[usize::from(TRAP.raw())])
        };
        let has = |w: &mut Runs, thread: Header| {
            assert_eq!(w.b.kernel.thread_on(0).unwrap(), Some(thread));
            w.hw.depart(w.b.kernel.mem(), thread).unwrap();
            let r = w.hw.registers_mut().copied().unwrap();
            let g = |which: columen_abi::x86_64::Register| r.general[usize::from(which.raw())];
            (g(TRAP), g(HEADER), WORDS.map(g))
        };
        let header = |words: u8, caps: u8| MessageInfo::new(0x77, words, caps).unwrap().raw();
        // A frame as its thread has it mapped: words written and read.
        let base = |w: &Runs, frame: u32| {
            let f = cap(&w.b, frame).unwrap().object;
            f.body(w.b.kernel.mem()).unwrap().raw()
        };
        let write = |w: &Runs, frame: u32, at: u16, words: &[u64]| {
            w.m.memory
                .put_words(base(w, frame) + u64::from(at) * 8, words);
        };
        let read = |w: &Runs, frame: u32, at: u16, count: u64| -> Vec<u64> {
            let from = base(w, frame) + u64::from(at) * 8;
            (0..count).map(|n| w.m.memory.load(from + n * 8)).collect()
        };
        let six = [1, 2, 3, 4, 5, 6];

        // Without a buffer: no word beyond the registers, and no
        // capability, from a call or from a send. Nothing waits.
        assert_eq!(
            trap(&mut w, Trap::Call, (door, 0), &six, (7, 0)),
            Some(error(Error::NotConfigured))
        );
        assert_eq!(
            trap(&mut w, Trap::Call, (door, 0), &six, (6, 1)),
            Some(error(Error::NotConfigured))
        );
        assert_eq!(
            trap(&mut w, Trap::Send, (door, 0), &six, (6, 1)),
            Some(error(Error::NotConfigured))
        );
        assert_eq!(on(&w), Some(client));

        // Each thread gets a buffer. A frame is one thread's or
        // several'; what is no frame is none.
        assert_eq!(w.call(own, Method::ThreadSetIpcBuffer, &[root(mine)]), 0);
        assert_eq!(
            w.call(thread, Method::ThreadSetIpcBuffer, &[root(theirs)]),
            0
        );
        assert_eq!(
            w.call(thread, Method::ThreadSetIpcBuffer, &[root(bell)]),
            error(Error::WrongKind)
        );
        assert!(w.b.kernel.thread_buffer(client).unwrap().is_some());
        // While it is a buffer the kernel may write it: not sealed.
        assert_eq!(
            w.call(mine, Method::FrameSeal, &[]),
            error(Error::MappingConflict)
        );

        // The client's message: ten words, four of them in its
        // buffer, and a copy of its capability to the notification.
        // The server takes one capability, of any kind, an owner's
        // too but none that is given away, into `into`.
        write(&w, mine, buffer::MESSAGE, &[61, 62, 63, 64, 65]);
        let copy = Transfer::Copy(Rights::READ.union(Rights::WRITE)).raw();
        write(&w, mine, buffer::GIVEN, &[root(bell), copy]);
        let kinds = (1 << 56) - 1;
        let taking = Taking::new(1, false, true, kinds).unwrap().raw();
        write(&w, theirs, buffer::TAKEN, &[root(into)]);
        write(&w, theirs, buffer::TAKING, &[taking]);
        write(&w, theirs, buffer::MESSAGE, &[0xfeed; 8]);
        // How a capability travels is read strictly.
        write(&w, mine, buffer::GIVEN + 1, &[2]);
        assert_eq!(
            trap(&mut w, Trap::Call, (door, 0), &six, (10, 1)),
            Some(error(Error::BadArgument))
        );
        write(&w, mine, buffer::GIVEN + 1, &[copy]);

        // The client would give a capability of its own away (one
        // that is no owner's), and the server takes none that is
        // given away. The call waits in the queue
        // with its words still in the client's buffer; the server
        // meets it, sends it away and waits on.
        let both = u64::from(Rights::READ.union(Rights::WRITE).raw());
        assert_eq!(
            w.call(
                cnode,
                Method::CNodeCopy,
                &[root(bell), u64::from(spare), both]
            ),
            0
        );
        write(
            &w,
            mine,
            buffer::GIVEN,
            &[root(spare), Transfer::Give.raw()],
        );
        let _ = trap(&mut w, Trap::Call, (door, 0), &six, (10, 1));
        assert_eq!(on(&w), Some(server));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        assert_eq!(read(&w, theirs, buffer::MESSAGE, 5), [0xfeed; 5]);
        let _ = trap(&mut w, Trap::Recv, (door, reply), &[], (0, 0));
        assert_eq!(has(&mut w, client).0, error(Error::NotAccepted));
        assert_eq!(w.b.kernel.can_run(server), Ok(false));
        assert_eq!(read(&w, theirs, buffer::MESSAGE, 5), [0xfeed; 5]);
        assert!(cap(&w.b, into).is_none() && cap(&w.b, spare).is_some());
        // A copy it takes: the client calls again and the server,
        // which waits, has the message.
        write(&w, mine, buffer::GIVEN, &[root(bell), copy]);
        let _ = trap(&mut w, Trap::Call, (door, 0), &six, (10, 1));
        assert_eq!(has(&mut w, server), (0, header(10, 1), six));
        // Four words and not a fifth.
        assert_eq!(
            read(&w, theirs, buffer::MESSAGE, 5),
            [61, 62, 63, 64, 0xfeed]
        );
        let got = cap(&w.b, into).unwrap();
        assert_eq!(got.kind, ObjectType::Notification);
        assert_eq!(got.object, cap(&w.b, bell).unwrap().object);
        assert_eq!(got.rights, Rights::READ.union(Rights::WRITE));
        assert_eq!(cap(&w.b, bell).unwrap().object, got.object);

        // The answer, eight words long, and the server waits for the
        // next message. The client's buffer has the two words and
        // keeps what else it held.
        // The slot the server named is full now: it names none for
        // its next receive.
        write(&w, theirs, buffer::MESSAGE, &[91, 92, 93]);
        let none = Taking::new(0, false, false, kinds).unwrap().raw();
        write(&w, theirs, buffer::TAKING, &[none]);
        let _ = trap(&mut w, Trap::ReplyRecv, (reply, door), &[7, 8], (8, 0));
        assert_eq!(
            has(&mut w, client),
            (0, header(8, 0), [7, 8, 0xdead, 0xdead, 0xdead, 0xdead])
        );
        assert_eq!(read(&w, mine, buffer::MESSAGE, 5), [91, 92, 63, 64, 65]);

        // The server is passive from here: its time is taken while
        // it waits, and it runs on its callers'. The client calls
        // and takes no capability; the server answers with one,
        // given away. The client is let go with the reason, and the
        // time goes back with it, so the server's receive is made
        // all the same: left running it would have no time to run
        // on (review finding C-IPC-5). The gift is in its slot.
        assert_eq!(w.call(sched, Method::SchedContextUnbind, &[]), 0);
        let _ = trap(&mut w, Trap::Call, (door, 0), &six, (6, 0));
        assert_eq!(has(&mut w, server), (0, header(6, 0), six));
        write(
            &w,
            theirs,
            buffer::GIVEN,
            &[root(spare), Transfer::Give.raw()],
        );
        let gift = cap(&w.b, spare).unwrap();
        let _ = trap(&mut w, Trap::ReplyRecv, (reply, door), &[7, 8], (2, 1));
        assert_eq!(has(&mut w, client).0, error(Error::NotAccepted));
        assert_eq!(cap(&w.b, spare).map(|c| c.object), Some(gift.object));
        assert_eq!(w.b.kernel.can_run(server), Ok(false));
        assert_eq!(w.b.kernel.sched_of(server), Ok(None));
        assert_eq!(
            w.b.kernel.untold_of(server),
            Ok(columen_core::Answered::WithoutCapabilities)
        );
        // It is told with the next thing it hears: the next call,
        // whose status says that what its last answer carried is
        // its own still (review finding C-IPC-4), once.
        let _ = trap(&mut w, Trap::Call, (door, 0), &six, (6, 0));
        let kept = columen_abi::REPLIED | columen_abi::CAPS_KEPT;
        assert_eq!(has(&mut w, server), (kept, header(6, 0), six));
        assert_eq!(
            w.b.kernel.untold_of(server),
            Ok(columen_core::Answered::Whole)
        );
        let _ = trap(&mut w, Trap::ReplyRecv, (reply, door), &[7, 8], (2, 0));
        assert_eq!(has(&mut w, client).0, 0);
        let _ = trap(&mut w, Trap::Call, (door, 0), &six, (6, 0));
        assert_eq!(has(&mut w, server), (0, header(6, 0), six));
        let _ = trap(&mut w, Trap::ReplyRecv, (reply, door), &[7, 8], (2, 0));
        assert_eq!(has(&mut w, client).0, 0);
        // It has time of its own again.
        assert_eq!(
            w.call(thread, Method::ThreadBindSchedContext, &[root(sched)]),
            0
        );

        // The largest message there is, every word set, as a call
        // and as its answer: all 234 words beyond the registers go
        // over, and the hint word of either buffer (kernel spec
        // §6.2d), which is the kernel's alone, is what it was.
        let out: Vec<u64> = (0..234).map(|i| 0xa000 + i).collect();
        let back: Vec<u64> = (0..234).map(|i| 0xb000 + i).collect();
        let were = [mine, theirs].map(|f| read(&w, f, buffer::MESSAGE, 234));
        write(&w, mine, buffer::MESSAGE, &out);
        write(&w, mine, buffer::HINT, &[0x52]);
        write(&w, theirs, buffer::HINT, &[0x51]);
        let hints = |w: &Runs| {
            [
                read(w, mine, buffer::HINT, 1),
                read(w, theirs, buffer::HINT, 1),
            ]
        };
        let _ = trap(&mut w, Trap::Call, (door, 0), &six, (240, 0));
        assert_eq!(has(&mut w, server), (0, header(240, 0), six));
        assert_eq!(read(&w, theirs, buffer::MESSAGE, 234), out);
        assert_eq!(hints(&w), [[0x52], [0x51]]);
        write(&w, theirs, buffer::MESSAGE, &back);
        let _ = trap(&mut w, Trap::ReplyRecv, (reply, door), &[7, 8], (240, 0));
        assert_eq!(has(&mut w, client).0, 0);
        assert_eq!(read(&w, mine, buffer::MESSAGE, 234), back);
        assert_eq!(hints(&w), [[0x52], [0x51]]);
        // (The buffers as they were, for what follows.)
        write(&w, mine, buffer::MESSAGE, &were[0]);
        write(&w, theirs, buffer::MESSAGE, &were[1]);

        // What a call gives away is the server's from the meeting.
        // The deadline that ends the call afterwards does not bring
        // it back: the caller has `TimedOut` and the gift is in the
        // slot the server named (the two threads share a CNode).
        assert_eq!(w.call(cnode, Method::CNodeDelete, &[u64::from(into)]), 0);
        let gifts = Taking::new(1, true, true, kinds).unwrap().raw();
        write(&w, theirs, buffer::TAKING, &[gifts]);
        let _ = trap(&mut w, Trap::Call, (door, 0), &six, (6, 0));
        assert_eq!(has(&mut w, server), (0, header(6, 0), six));
        let _ = trap(&mut w, Trap::ReplyRecv, (reply, door), &[7, 8], (2, 0));
        assert_eq!(has(&mut w, client).0, 0);
        write(
            &w,
            mine,
            buffer::GIVEN,
            &[root(spare), Transfer::Give.raw()],
        );
        let (went, _) = w.enter(
            Entry::Call,
            CALL_FROM,
            &[
                (TRAP, Trap::Call.raw()),
                (CAPABILITY, root(door)),
                (TIMEOUT, 1500),
                (HEADER, header(0, 1)),
            ],
            |_| panic!(),
        );
        assert_eq!(went, Went::Back);
        assert_eq!(has(&mut w, server).0, 0);
        assert!(cap(&w.b, spare).is_none());
        assert_eq!(cap(&w.b, into).map(|c| c.object), Some(gift.object));
        NOW.with(|now| now.set(1500));
        let (went, _) = w.enter(Entry::Interrupt(0xf1), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        // The server's late answer finds nobody; it names no slot
        // for its next receive, the one it has being full.
        write(&w, theirs, buffer::TAKING, &[none]);
        let _ = trap(&mut w, Trap::ReplyRecv, (reply, door), &[7, 8], (2, 0));
        assert_eq!(has(&mut w, client).0, error(Error::TimedOut));
        assert!(cap(&w.b, spare).is_none());
        assert_eq!(cap(&w.b, into).map(|c| c.object), Some(gift.object));

        // A long send to the server that waits.
        write(&w, mine, buffer::MESSAGE, &[71]);
        assert_eq!(trap(&mut w, Trap::Send, (door, 0), &six, (7, 0)), Some(0));
        assert_eq!(read(&w, theirs, buffer::MESSAGE, 2), [71, 92]);
        let _ = trap(&mut w, Trap::Yield, (0, 0), &[], (0, 0));
        // With the first message after it, long after: the late
        // answer reached nobody (review finding C-IPC-8). Once.
        let lost = columen_abi::ANSWER_LOST;
        assert_eq!(has(&mut w, server), (lost, header(7, 0), six));

        // The server waits again, and loses its buffer to a revoke
        // of the frame: it waits on, is not handed a long message,
        // and is handed a short one.
        let _ = trap(&mut w, Trap::Recv, (door, reply), &[], (0, 0));
        assert_eq!(on(&w), Some(client));
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        assert_eq!(w.call(cnode, Method::CNodeRevoke, &[u64::from(theirs)]), 0);
        assert_eq!(w.b.kernel.thread_buffer(server), Ok(None));
        assert_eq!(w.b.kernel.can_run(server), Ok(false));
        let before = read(&w, theirs, buffer::MESSAGE, 8);
        assert_eq!(
            trap(&mut w, Trap::Send, (door, 0), &six, (7, 0)),
            Some(error(Error::NotAccepted))
        );
        assert_eq!(w.b.kernel.can_run(server), Ok(false));
        assert_eq!(read(&w, theirs, buffer::MESSAGE, 8), before);
        assert_eq!(trap(&mut w, Trap::Send, (door, 0), &[5], (1, 0)), Some(0));
        assert_eq!(w.b.kernel.can_run(server), Ok(true));
        // The frame is nobody's buffer but the client's own now.
        assert_eq!(w.call(theirs, Method::FrameSeal, &[]), 0);
    }

    /// A thread's fault is a message at its fault endpoint (kernel
    /// spec §4.3a): the handler has the kind as the label, the
    /// kernel's mark in the header, the instruction, the address, the
    /// error code, the cause and the count, with the badge of the
    /// capability the thread's address names. The thread waits, and
    /// whatever ends the wait it has the registers it had. A fault
    /// with nowhere to go stops the thread. What the kernel has
    /// mapped above the programs' addresses is not told (review
    /// finding C-F-1), and neither is the address of an earlier page
    /// fault.
    #[test]
    fn a_fault_is_a_message_at_the_threads_fault_endpoint() {
        use columen_abi::x86_64::{OUTSIDE_ERROR, SECOND, WORDS};
        use columen_abi::{fault, Fault as Kind, ObjectType, Rights, FAULT_REPORT};
        use columen_kernel::call::Reported;
        use columen_kernel::given;
        let mut w = runs();
        let client = w.cell.thread;
        let own = w.thread_slot();
        let block = w.cell.from;
        let slots = w.free(6);
        let (thread, sched, door, reply) = (slots[0], slots[1], slots[2], slots[3]);
        let (nine, three) = (slots[4], slots[5]);
        for (kind, to) in [
            (ObjectType::Thread, thread),
            (ObjectType::SchedContext, sched),
            (ObjectType::Endpoint, door),
            (ObjectType::Reply, reply),
        ] {
            let made = w.call(
                block,
                Method::UntypedRetype,
                &[u64::from(kind.raw()), 0, root(to)],
            );
            assert_eq!(made, 0, "{kind:?}");
        }
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        let send = u64::from(Rights::WRITE.raw());
        for (on, method, words) in [
            (
                control,
                Method::SchedControlConfigure,
                vec![root(sched), columen_abi::ENDLESS, 0, 0],
            ),
            (thread, Method::ThreadSetSpace, vec![root(space)]),
            (thread, Method::ThreadSetRoot, vec![root(cnode)]),
            (thread, Method::ThreadBindSchedContext, vec![root(sched)]),
            // Two capabilities to send with and no more, badged.
            (
                cnode,
                Method::CNodeMint,
                vec![root(door), u64::from(nine), send, 9],
            ),
            (
                cnode,
                Method::CNodeMint,
                vec![root(door), u64::from(three), send, 3],
            ),
        ] {
            assert_eq!(w.call(on, method, &words), 0, "{method:?}");
        }
        let server = cap(&w.b, thread).unwrap().object;
        let named = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
        let on = |w: &Runs| w.b.kernel.thread_on(0).unwrap();
        let until = std::cell::Cell::new(u64::MAX);
        let trap = |w: &mut Runs, trap: Trap, at: (u32, u32), words: &[u64]| {
            let mut set = vec![
                (TRAP, trap.raw()),
                (CAPABILITY, root(at.0)),
                (SECOND, root(at.1)),
                (TIMEOUT, until.get()),
                (
                    HEADER,
                    MessageInfo::new(0x77, words.len() as u8, 0).unwrap().raw(),
                ),
            ];
            for (n, register) in WORDS.into_iter().enumerate() {
                set.push((register, words.get(n).copied().unwrap_or(0xdead)));
            }
            let (went, r) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            assert_eq!(went, Went::Back);
            r.map(|r| r.general[usize::from(TRAP.raw())])
        };
        // Status, badge, header, words of the thread the core has.
        let has = |w: &mut Runs, thread: Header| {
            assert_eq!(w.b.kernel.thread_on(0).unwrap(), Some(thread));
            w.hw.depart(w.b.kernel.mem(), thread).unwrap();
            let r = w.hw.registers_mut().copied().unwrap();
            let g = |which: columen_abi::x86_64::Register| r.general[usize::from(which.raw())];
            (g(TRAP), g(CAPABILITY), g(HEADER), WORDS.map(g))
        };
        // The thread the core runs faults, with registers that are
        // told apart from any answer: what it had as it faulted.
        let marks: Vec<_> = (0..16u8)
            .filter_map(columen_abi::x86_64::Register::from_raw)
            .map(|which| (which, 0xa000 + u64::from(which.raw())))
            .collect();
        let faults = |w: &mut Runs, entry: Entry, after: u64| -> (Reported, registers::Registers) {
            let (went, r) = w.enter(entry, after, &marks, |_| false);
            let Went::Fault(why) = went else {
                panic!("{went:?}")
            };
            let told = call::faulted(&mut w.b.kernel, &mut w.hw, 0, why).unwrap();
            assert_eq!(w.hw.broken(), None);
            (told, r.unwrap())
        };
        let page = |address: u64, error: u64| Entry::Fault {
            vector: 14,
            error,
            address,
        };
        let label = |kind: Kind| MessageInfo::new(kind.raw(), fault::WORDS, 0).unwrap().raw();
        let count = |w: &Runs, thread: Header| w.b.kernel.faults_of(thread).unwrap().1;
        let at = ENTRY + 8;

        // Nowhere to report it: the thread is stopped, the fault is
        // counted, and the other thread has the core.
        let (told, _) = faults(&mut w, page(0x5000, 6), at);
        assert_eq!((told.went, told.unheard), (Went::Back, Some(client)));
        assert_eq!(on(&w), Some(server));
        assert_eq!(w.b.kernel.can_run(client), Ok(false));
        assert_eq!(w.b.kernel.faults_of(client), Ok((None, 1)));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        assert_eq!(w.call(own, Method::ThreadResume, &[]), 0);
        // Where they go from now on, by a call anyone makes who may
        // write the thread. What is named is looked at when a fault
        // comes, not now.
        assert_eq!(
            w.call(sched, Method::ThreadSetFaultEndpoint, &[root(nine)]),
            error(Error::BadMethod)
        );
        assert_eq!(
            w.call(own, Method::ThreadSetFaultEndpoint, &[root(nine)]),
            0
        );
        assert_eq!(
            w.b.kernel.faults_of(client),
            Ok((Some(SlotAddr::root(nine)), 1))
        );
        // The handler waits for one.
        let _ = trap(&mut w, Trap::Recv, (door, reply), &[]);
        assert_eq!(on(&w), Some(client));

        // A page fault: the handler has it, with the badge of the
        // capability the thread's address names.
        let (told, before) = faults(&mut w, page(0x5000, 6), at);
        assert_eq!((told.went, told.unheard), (Went::Back, None));
        assert_eq!(w.b.kernel.fault_wait(client), Ok(true));
        assert_eq!(w.b.kernel.can_run(client), Ok(false));
        assert_eq!(
            has(&mut w, server),
            (
                0,
                9,
                label(Kind::Page) | FAULT_REPORT,
                [at, 0x5000, 6, 14, 2, 0]
            )
        );
        // No program sends that header.
        assert_eq!(
            MessageInfo::from_raw(label(Kind::Page) | FAULT_REPORT),
            None
        );
        // The answer's words are dropped: the thread has what it had
        // and makes its instruction again.
        let _ = trap(&mut w, Trap::ReplyRecv, (reply, door), &[71, 72]);
        assert_eq!(on(&w), Some(client));
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        assert_eq!(w.hw.registers_mut().copied().unwrap(), before);
        assert_eq!(before.instruction, at);
        assert_eq!(w.b.kernel.fault_wait(client), Ok(false));

        // One round: the fault, what the handler hears, its answer.
        let mut had = 2;
        let mut round = |w: &mut Runs, entry: Entry, after: u64, badge: u64| {
            let (told, before) = faults(w, entry, after);
            assert_eq!((told.went, told.unheard), (Went::Back, None), "{entry:?}");
            had += 1;
            assert_eq!(count(w, client), had);
            let heard = has(w, server);
            assert_eq!((heard.0, heard.1), (0, badge), "{entry:?}");
            assert_eq!((heard.3[4], heard.3[5]), (u64::from(had), 0));
            let _ = trap(w, Trap::ReplyRecv, (reply, door), &[]);
            assert_eq!(on(w), Some(client));
            w.hw.depart(w.b.kernel.mem(), client).unwrap();
            let now = w.hw.registers_mut().copied().unwrap();
            assert_eq!(now.general, before.general, "{entry:?}");
            (
                heard.2,
                [heard.3[0], heard.3[1], heard.3[2], heard.3[3]],
                now,
            )
        };

        // Above every program's address: the same message whether or
        // not the kernel has a page there, and whatever the access
        // was, but for the address (C-F-1).
        let high = columen_hal::registers::USER_END;
        for (address, error) in [
            (high, 0b111),
            (high, 0b100),
            (u64::MAX - 7, 0b1_0101),
            (0xffff_8000_0000_1000, 0b110),
        ] {
            let (header, words, _) = round(&mut w, page(address, error), at, 9);
            assert_eq!(header, label(Kind::Page) | FAULT_REPORT);
            assert_eq!(words, [at, address, OUTSIDE_ERROR, 14], "{address:#x}");
        }
        // The last address a program has is told as the processor
        // told it.
        let (_, words, _) = round(&mut w, page(high - 1, 0b111), at, 9);
        assert_eq!(words, [at, high - 1, 0b111, 14]);

        // Each thing the processor refuses, by its kind. None but a
        // page fault is about an address.
        for (vector, kind) in [
            (0, Kind::Arithmetic),
            (1, Kind::Breakpoint),
            (3, Kind::Breakpoint),
            (4, Kind::Arithmetic),
            (5, Kind::Arithmetic),
            (6, Kind::UndefinedInstruction),
            (7, Kind::Other),
            (10, Kind::Protection),
            (11, Kind::Protection),
            (12, Kind::Protection),
            (13, Kind::Protection),
            (16, Kind::FloatingPoint),
            (17, Kind::Alignment),
            (19, Kind::FloatingPoint),
            (21, Kind::Cfi),
            (30, Kind::Other),
        ] {
            let entry = Entry::Fault {
                vector,
                error: 0x18,
                address: 0x5000,
            };
            let (header, words, now) = round(&mut w, entry, at, 9);
            assert_eq!(header, label(kind) | FAULT_REPORT, "{vector}");
            assert_eq!(words, [at, 0, 0x18, vector], "{vector}");
            assert_eq!(now.instruction, at);
        }
        // A trap that is none, and one from outside the trap page:
        // the instruction told, and made again, is the trap's.
        let odd = Entry::Call;
        let (went, _) = w.enter(odd, CALL_FROM, &[(TRAP, 99)], |_| false);
        assert_eq!(went, Went::Fault(Faulted::NoSuchTrap(99)));
        let told = call::faulted(&mut w.b.kernel, &mut w.hw, 0, Faulted::NoSuchTrap(99)).unwrap();
        assert_eq!((told.went, told.unheard), (Went::Back, None));
        let heard = has(&mut w, server);
        assert_eq!(heard.2, label(Kind::UnknownTrap) | FAULT_REPORT);
        assert_eq!(heard.3[..4], [CALL_FROM - 2, 99, 0, 0]);
        let _ = trap(&mut w, Trap::ReplyRecv, (reply, door), &[]);
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        assert_eq!(w.hw.registers_mut().unwrap().instruction, CALL_FROM - 2);
        let (went, _) = w.enter(odd, ENTRY + 2, &[(TRAP, Trap::Yield.raw())], |_| panic!());
        assert_eq!(went, Went::Fault(Faulted::TrapOutsideTrapPage));
        let why = Faulted::TrapOutsideTrapPage;
        let told = call::faulted(&mut w.b.kernel, &mut w.hw, 0, why).unwrap();
        assert_eq!((told.went, told.unheard), (Went::Back, None));
        let heard = has(&mut w, server);
        assert_eq!(heard.2, label(Kind::TrapOutsideTrapPage) | FAULT_REPORT);
        assert_eq!(heard.3[..4], [ENTRY, 0, 0, 0]);
        let _ = trap(&mut w, Trap::ReplyRecv, (reply, door), &[]);
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        assert_eq!(w.hw.registers_mut().unwrap().instruction, ENTRY);
        let had = count(&w, client);

        // Whose fault it is the badge says, and nothing else: with
        // its address set to another capability the same handler
        // hears another badge.
        assert_eq!(
            w.call(own, Method::ThreadSetFaultEndpoint, &[root(three)]),
            0
        );
        let (told, before) = faults(&mut w, page(0x6000, 4), at);
        assert_eq!((told.went, told.unheard), (Went::Back, None));
        let heard = has(&mut w, server);
        assert_eq!((heard.1, heard.3[1]), (3, 0x6000));
        // The handler does not answer: it suspends the thread, which
        // then waits for nothing, and its answer finds nobody.
        assert_eq!(w.call(own, Method::ThreadSuspend, &[]), 0);
        assert_eq!(w.b.kernel.fault_wait(client), Ok(false));
        // (The receive half is made all the same, C-L-6: it only
        // asks here, and nobody is there.)
        until.set(0);
        assert_eq!(
            trap(&mut w, Trap::ReplyRecv, (reply, door), &[]),
            Some(error(Error::NotReady) | columen_abi::ANSWER_LOST)
        );
        until.set(u64::MAX);
        assert_eq!(w.call(own, Method::ThreadResume, &[]), 0);
        let _ = trap(&mut w, Trap::Recv, (door, reply), &[]);
        assert_eq!(on(&w), Some(client));
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        assert_eq!(w.hw.registers_mut().copied().unwrap(), before);

        // An address that names nothing, and none: the thread stops.
        let empty = w.free(1)[0];
        for to in [root(empty), columen_abi::arguments::NO_SLOT] {
            assert_eq!(w.call(own, Method::ThreadSetFaultEndpoint, &[to]), 0);
            let set = w.b.kernel.faults_of(client).unwrap().0;
            assert_eq!(set, (to == root(empty)).then_some(SlotAddr::root(empty)));
            let before = count(&w, client);
            let (told, _) = faults(&mut w, page(0x7000, 4), at);
            assert_eq!(told.unheard, Some(client));
            assert_eq!(w.b.kernel.can_run(client), Ok(false));
            assert_eq!(count(&w, client), before + 1);
            // The handler waited: the core is idle until it is woken.
            assert_eq!(told.went, Went::Idle);
            assert_eq!(w.b.kernel.can_run(server), Ok(false));
            // Resumed by a call from outside any thread's.
            let me = SlotName {
                cnode: w.b.root,
                index: own,
            };
            w.b.kernel.resume(me).unwrap();
            w.wake();
            assert_eq!(on(&w), Some(client));
            w.hw.depart(w.b.kernel.mem(), client).unwrap();
        }
        assert!(count(&w, client) > had);
    }

    /// A thread bound to a notification hears it while it receives
    /// (kernel spec §6.3a): bits that are there answer the receive
    /// before a caller that waits, under the kernel's mark and with no
    /// Reply object used; a signal ends a receive that waits, and what
    /// arrives is the notification's bits and never a message;
    /// unbound while it waits, the thread receives on and the signal
    /// is kept for whoever asks next.
    #[test]
    fn a_receiver_hears_the_notification_it_is_bound_to() {
        use columen_abi::arguments::NO_SLOT;
        use columen_abi::x86_64::{SECOND, WORDS};
        use columen_abi::{ObjectType, Rights, NOTIFIED};
        use columen_kernel::given;
        let mut w = runs();
        let client = w.cell.thread;
        let block = w.cell.from;
        let slots = w.free(7);
        let (thread, sched, door, reply) = (slots[0], slots[1], slots[2], slots[3]);
        let (nine, bell, ring) = (slots[4], slots[5], slots[6]);
        for (kind, to) in [
            (ObjectType::Thread, thread),
            (ObjectType::SchedContext, sched),
            (ObjectType::Endpoint, door),
            (ObjectType::Reply, reply),
            (ObjectType::Notification, bell),
        ] {
            let made = w.call(
                block,
                Method::UntypedRetype,
                &[u64::from(kind.raw()), 0, root(to)],
            );
            assert_eq!(made, 0, "{kind:?}");
        }
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        let send = u64::from(Rights::WRITE.raw());
        for (on, method, words) in [
            (
                control,
                Method::SchedControlConfigure,
                vec![root(sched), columen_abi::ENDLESS, 0, 0],
            ),
            (thread, Method::ThreadSetSpace, vec![root(space)]),
            (thread, Method::ThreadSetRoot, vec![root(cnode)]),
            (thread, Method::ThreadBindSchedContext, vec![root(sched)]),
            // To call with, badged 9, and to signal with, bit 2.
            (
                cnode,
                Method::CNodeMint,
                vec![root(door), u64::from(nine), send, 9],
            ),
            (
                cnode,
                Method::CNodeMint,
                vec![root(bell), u64::from(ring), send, 4],
            ),
            (thread, Method::ThreadBindNotification, vec![root(bell)]),
        ] {
            assert_eq!(w.call(on, method, &words), 0, "{method:?}");
        }
        // Only a thread is bound.
        assert_eq!(
            w.call(sched, Method::ThreadBindNotification, &[root(bell)]),
            error(Error::BadMethod)
        );
        let server = cap(&w.b, thread).unwrap().object;
        assert_eq!(w.b.kernel.bound_of(server), Ok(Some(SlotAddr::root(bell))));
        let named = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
        let on = |w: &Runs| w.b.kernel.thread_on(0).unwrap();
        let trap = |w: &mut Runs, trap: Trap, at: (u32, u32), words: &[u64]| {
            let mut set = vec![
                (TRAP, trap.raw()),
                (CAPABILITY, root(at.0)),
                (SECOND, root(at.1)),
                (TIMEOUT, u64::MAX),
                (
                    HEADER,
                    MessageInfo::new(0x77, words.len() as u8, 0).unwrap().raw(),
                ),
            ];
            for (n, register) in WORDS.into_iter().enumerate() {
                set.push((register, words.get(n).copied().unwrap_or(0xdead)));
            }
            let (went, _) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            assert_eq!(went, Went::Back);
        };
        // Status, badge and header of the thread the core has.
        let has = |w: &mut Runs, thread: Header| {
            assert_eq!(w.b.kernel.thread_on(0).unwrap(), Some(thread));
            w.hw.depart(w.b.kernel.mem(), thread).unwrap();
            let r = w.hw.registers_mut().copied().unwrap();
            let g = |which: columen_abi::x86_64::Register| r.general[usize::from(which.raw())];
            (g(TRAP), g(CAPABILITY), g(HEADER))
        };
        let message = MessageInfo::new(0x77, 2, 0).unwrap().raw();
        let free = |w: &Runs| {
            let r = cap(&w.b, reply).unwrap().object;
            w.b.kernel.held_by(r).unwrap().is_none()
        };
        let waiter = |w: &Runs| {
            let n = cap(&w.b, bell).unwrap().object;
            w.b.kernel.waiter_of(n).unwrap()
        };
        let bits = |w: &Runs| {
            let n = cap(&w.b, bell).unwrap().object;
            n.signalled(w.b.kernel.mem()).unwrap()
        };
        assert_eq!(on(&w), Some(client));

        // A signal with nobody there is kept; then the first thread
        // calls and waits in the queue, and the other has the core.
        // No program sends the kernel's mark: a header with it is
        // refused by every trap that sends, and nothing is sent.
        assert_eq!(MessageInfo::from_raw(NOTIFIED), None);
        for (sends, at) in [
            (Trap::Call, (nine, 0)),
            (Trap::Send, (nine, 0)),
            (Trap::ReplyRecv, (reply, door)),
        ] {
            for header in [NOTIFIED, NOTIFIED | message] {
                let set = [
                    (TRAP, sends.raw()),
                    (CAPABILITY, root(at.0)),
                    (SECOND, root(at.1)),
                    (TIMEOUT, u64::MAX),
                    (HEADER, header),
                ];
                let (went, _) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
                assert_eq!(went, Went::Back);
                let (status, ..) = has(&mut w, client);
                assert_eq!(status, error(Error::BadArgument), "{sends:?}");
                assert!(free(&w) && w.b.kernel.can_run(server) == Ok(true));
            }
        }
        trap(&mut w, Trap::Signal, (ring, 0), &[]);
        assert_eq!((bits(&w), waiter(&w)), (4, None));
        trap(&mut w, Trap::Call, (nine, 0), &[61, 62]);
        assert_eq!(on(&w), Some(server));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        // Its receive is answered with the bits, though a caller
        // waits: the caller still waits, the Reply object is free.
        trap(&mut w, Trap::Recv, (door, reply), &[]);
        assert_eq!(has(&mut w, server), (0, 4, NOTIFIED));
        assert!(free(&w) && bits(&w) == 0 && waiter(&w).is_none());
        assert_eq!(w.b.kernel.can_run(client), Ok(false));
        // The next receive meets the caller, though a bit is there
        // again: bits do not answer twice running while a caller
        // waits (review finding C-N-3).
        assert_eq!(w.b.kernel.heard_last(server), Ok(true));
        trap(&mut w, Trap::Signal, (ring, 0), &[]);
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        trap(&mut w, Trap::Recv, (door, reply), &[]);
        assert_eq!(has(&mut w, server), (0, 9, message));
        assert!(!free(&w) && bits(&w) == 4);
        assert_eq!(w.b.kernel.heard_last(server), Ok(false));
        // It answers, and the bit that waited is its next answer.
        trap(&mut w, Trap::ReplyRecv, (reply, door), &[]);
        assert_eq!(has(&mut w, server), (0, 4, NOTIFIED));
        assert!(free(&w) && bits(&w) == 0);

        // It waits: the notification holds it. The first thread,
        // answered, signals: the receive ends with the bits.
        trap(&mut w, Trap::Recv, (door, reply), &[]);
        assert_eq!(on(&w), Some(client));
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        assert_eq!(waiter(&w), Some(server));
        assert_eq!(w.b.kernel.can_run(server), Ok(false));
        trap(&mut w, Trap::Signal, (ring, 0), &[]);
        assert_eq!((bits(&w), waiter(&w)), (0, None));
        assert!(free(&w) && w.b.kernel.can_run(server) == Ok(true));
        // The first thread calls again, so that the other has the
        // core and its registers can be looked at.
        if on(&w) == Some(client) {
            w.hw.depart(w.b.kernel.mem(), client).unwrap();
            trap(&mut w, Trap::Call, (nine, 0), &[61, 62]);
        }
        assert_eq!(has(&mut w, server), (0, 4, NOTIFIED));

        // Unbound while it waits: it receives on, the signal is
        // kept, and a call meets it as a message.
        trap(&mut w, Trap::Recv, (door, reply), &[]);
        assert_eq!(has(&mut w, server), (0, 9, message));
        trap(&mut w, Trap::ReplyRecv, (reply, door), &[]);
        assert_eq!(on(&w), Some(client));
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        assert_eq!(waiter(&w), Some(server));
        assert_eq!(
            w.call(thread, Method::ThreadBindNotification, &[NO_SLOT]),
            0
        );
        assert_eq!(waiter(&w), None);
        assert_eq!(w.b.kernel.bound_of(server), Ok(None));
        assert_eq!(w.b.kernel.can_run(server), Ok(false));
        trap(&mut w, Trap::Signal, (ring, 0), &[]);
        assert_eq!((bits(&w), w.b.kernel.can_run(server)), (4, Ok(false)));
        trap(&mut w, Trap::Call, (nine, 0), &[61, 62]);
        assert_eq!(has(&mut w, server), (0, 9, message));
        // Bound again, by itself: its next receive has the bits kept.
        assert_eq!(
            w.call(thread, Method::ThreadBindNotification, &[root(bell)]),
            0
        );
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        trap(&mut w, Trap::ReplyRecv, (reply, door), &[]);
        assert_eq!(bits(&w), 0);
    }

    /// A passive server (kernel spec §6.2) through the traps: a server
    /// that waits to receive has its SchedContext taken; a call then
    /// lends it the caller's, on which it runs; its `ReplyRecv` gives
    /// the time back with the answer and it waits again, without
    /// time, for the next. Unbinding the lent SchedContext ends the
    /// lender's call and leaves nobody with it.
    #[test]
    fn a_server_without_time_runs_on_its_callers() {
        use columen_abi::x86_64::{SECOND, WORDS};
        use columen_abi::{ObjectType, Rights};
        use columen_kernel::given;
        let mut w = runs();
        let client = w.cell.thread;
        let block = w.cell.from;
        let slots = w.free(5);
        let (thread, sched, door, reply, nine) = (slots[0], slots[1], slots[2], slots[3], slots[4]);
        for (kind, to) in [
            (ObjectType::Thread, thread),
            (ObjectType::SchedContext, sched),
            (ObjectType::Endpoint, door),
            (ObjectType::Reply, reply),
        ] {
            let made = w.call(
                block,
                Method::UntypedRetype,
                &[u64::from(kind.raw()), 0, root(to)],
            );
            assert_eq!(made, 0, "{kind:?}");
        }
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        let send = u64::from(Rights::WRITE.raw());
        for (on, method, words) in [
            (
                control,
                Method::SchedControlConfigure,
                vec![root(sched), columen_abi::ENDLESS, 0, 0],
            ),
            (thread, Method::ThreadSetSpace, vec![root(space)]),
            (thread, Method::ThreadSetRoot, vec![root(cnode)]),
            (thread, Method::ThreadBindSchedContext, vec![root(sched)]),
            (
                cnode,
                Method::CNodeMint,
                vec![root(door), u64::from(nine), send, 9],
            ),
        ] {
            assert_eq!(w.call(on, method, &words), 0, "{method:?}");
        }
        let server = cap(&w.b, thread).unwrap().object;
        let own = cap(&w.b, sched).unwrap().object;
        let held = cap(&w.b, reply).unwrap().object;
        let time = |w: &Runs, t: Header| w.b.kernel.sched_of(t).unwrap();
        let lent = time(&w, client).unwrap();
        // A capability to the client's own SchedContext, to unbind
        // it by.
        let its = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.object == lent))
            .unwrap();
        let named = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
        let on = |w: &Runs| w.b.kernel.thread_on(0).unwrap();
        let trap = |w: &mut Runs, trap: Trap, at: (u32, u32), words: &[u64]| {
            let mut set = vec![
                (TRAP, trap.raw()),
                (CAPABILITY, root(at.0)),
                (SECOND, root(at.1)),
                (TIMEOUT, u64::MAX),
                (
                    HEADER,
                    MessageInfo::new(0x77, words.len() as u8, 0).unwrap().raw(),
                ),
            ];
            for (n, register) in WORDS.into_iter().enumerate() {
                set.push((register, words.get(n).copied().unwrap_or(0xdead)));
            }
            let (went, _) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            assert_eq!(went, Went::Back);
        };
        let has = |w: &mut Runs, thread: Header| {
            assert_eq!(w.b.kernel.thread_on(0).unwrap(), Some(thread));
            w.hw.depart(w.b.kernel.mem(), thread).unwrap();
            let r = w.hw.registers_mut().copied().unwrap();
            let g = |which: columen_abi::x86_64::Register| r.general[usize::from(which.raw())];
            (g(TRAP), g(CAPABILITY))
        };

        // The client calls and waits in the queue; the server, on
        // its own time, receives the call, answers and waits.
        trap(&mut w, Trap::Call, (nine, 0), &[1]);
        assert_eq!(on(&w), Some(server));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        trap(&mut w, Trap::Recv, (door, reply), &[]);
        assert_eq!(has(&mut w, server), (0, 9));
        // A server with time of its own is lent none.
        assert_eq!(
            (time(&w, server), time(&w, client)),
            (Some(own), Some(lent))
        );
        assert_eq!(w.b.kernel.lent_of(lent), Ok(None));
        trap(&mut w, Trap::ReplyRecv, (reply, door), &[]);
        assert_eq!(on(&w), Some(client));
        w.hw.depart(w.b.kernel.mem(), client).unwrap();

        // Its time is taken while it waits: it is passive.
        assert_eq!(w.call(sched, Method::SchedContextUnbind, &[]), 0);
        assert_eq!(time(&w, server), None);
        for round in 0..3 {
            // The call meets it: the client's time is the server's,
            // and the server has the core.
            trap(&mut w, Trap::Call, (nine, 0), &[round]);
            assert_eq!(has(&mut w, server), (0, 9), "round {round}");
            assert_eq!((time(&w, server), time(&w, client)), (Some(lent), None));
            assert_eq!(w.b.kernel.lent_of(lent), Ok(Some((1, held))));
            assert_eq!(w.b.kernel.lent_through(held), Ok(Some(lent)));
            // The lender is given no other time meanwhile.
            assert_eq!(
                w.call(thread, Method::ThreadBindSchedContext, &[root(sched)]),
                error(Error::AlreadyMapped)
            );
            w.hw.depart(w.b.kernel.mem(), server).unwrap();
            // It answers and receives in one call: the time goes
            // back with the answer, and the server waits without.
            trap(&mut w, Trap::ReplyRecv, (reply, door), &[]);
            assert_eq!(has(&mut w, client), (0, 0), "round {round}");
            assert_eq!((time(&w, server), time(&w, client)), (None, Some(lent)));
            assert_eq!(w.b.kernel.lent_of(lent), Ok(None));
            assert_eq!(w.b.kernel.lent_through(held), Ok(None));
            assert_eq!(w.b.kernel.can_run(server), Ok(false));
            assert_eq!(w.b.kernel.held_by(held), Ok(Some(server)));
        }

        // Lent once more, and unbound by the server that has it: the
        // client's call ends with `Cancelled`, and neither has time.
        trap(&mut w, Trap::Call, (nine, 0), &[7]);
        assert_eq!(on(&w), Some(server));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        assert_eq!(time(&w, server), Some(lent));
        let (went, _) = w.enter(
            Entry::Call,
            CALL_FROM,
            &[
                (TRAP, Trap::Call.raw()),
                (CAPABILITY, root(its)),
                (
                    HEADER,
                    MessageInfo::new(Method::SchedContextUnbind.raw(), 0, 0)
                        .unwrap()
                        .raw(),
                ),
            ],
            |_| panic!(),
        );
        // Nobody is left with time: the core has nothing to run.
        assert_eq!(went, Went::Idle);
        assert_eq!((time(&w, server), time(&w, client)), (None, None));
        assert_eq!(w.b.kernel.lent_of(lent), Ok(None));
        assert_eq!(on(&w), None);
        assert_eq!(
            client.answer(w.b.kernel.mem()).unwrap(),
            Some(Err(Error::Cancelled))
        );
        assert_eq!(w.b.kernel.held_by(held), Ok(None));
    }

    /// The kernel at the depth limit of lending itself (kernel spec
    /// §6.2a): eight passive servers in a row are each lent the
    /// first caller's time; the call that would lend it to a ninth
    /// is refused with `TooDeep` and changes nothing; from one step
    /// back the same server is reached at depth eight.
    #[test]
    fn lending_ends_at_the_depth_limit_in_the_kernel() {
        use columen_abi::x86_64::{SECOND, WORDS};
        use columen_abi::ObjectType;
        use columen_kernel::given;
        const DEEP: usize = 8;
        assert_eq!(columen_core::MAX_LEND_DEPTH, 8);
        let mut w = runs();
        let client = w.cell.thread;
        let block = w.cell.from;
        let slots = w.free(4 * (DEEP + 1));
        // Server `i`: its thread, SchedContext, endpoint, Reply.
        let of = |i: usize, what: usize| slots[4 * i + what];
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        for i in 0..=DEEP {
            for (what, kind) in [
                ObjectType::Thread,
                ObjectType::SchedContext,
                ObjectType::Endpoint,
                ObjectType::Reply,
            ]
            .into_iter()
            .enumerate()
            {
                let made = w.call(
                    block,
                    Method::UntypedRetype,
                    &[u64::from(kind.raw()), 0, root(of(i, what))],
                );
                assert_eq!(made, 0, "{kind:?} {i}");
            }
            let (thread, sched) = (of(i, 0), of(i, 1));
            for (on, method, words) in [
                (
                    control,
                    Method::SchedControlConfigure,
                    vec![root(sched), columen_abi::ENDLESS, 0, 0],
                ),
                (thread, Method::ThreadSetSpace, vec![root(space)]),
                (thread, Method::ThreadSetRoot, vec![root(cnode)]),
                (thread, Method::ThreadBindSchedContext, vec![root(sched)]),
            ] {
                assert_eq!(w.call(on, method, &words), 0, "{method:?} {i}");
            }
            let named = SlotName {
                cnode: w.b.root,
                index: thread,
            };
            given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
        }
        let object = |w: &Runs, at: u32| cap(&w.b, at).unwrap().object;
        let server = |w: &Runs, i: usize| object(w, of(i, 0));
        let time = |w: &Runs, t: Header| w.b.kernel.sched_of(t).unwrap();
        let lent = time(&w, client).unwrap();
        let on = |w: &Runs| w.b.kernel.thread_on(0).unwrap();
        let trap = |w: &mut Runs, trap: Trap, at: (u32, u32)| {
            let mut set = vec![
                (TRAP, trap.raw()),
                (CAPABILITY, root(at.0)),
                (SECOND, root(at.1)),
                (TIMEOUT, u64::MAX),
                (HEADER, MessageInfo::new(0x77, 0, 0).unwrap().raw()),
            ];
            for register in WORDS {
                set.push((register, 0));
            }
            let (went, _) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            assert_eq!(went, Went::Back);
        };
        let status = |w: &mut Runs, thread: Header| {
            assert_eq!(w.b.kernel.thread_on(0).unwrap(), Some(thread));
            w.hw.depart(w.b.kernel.mem(), thread).unwrap();
            let r = w.hw.registers_mut().copied().unwrap();
            r.general[usize::from(TRAP.raw())]
        };

        // Each server in turn has the core, receives and waits; then
        // this thread has it again and takes the time of each.
        trap(&mut w, Trap::Yield, (0, 0));
        for i in 0..=DEEP {
            let s = server(&w, i);
            assert_eq!(on(&w), Some(s), "server {i}");
            w.hw.depart(w.b.kernel.mem(), s).unwrap();
            trap(&mut w, Trap::Recv, (of(i, 2), of(i, 3)));
        }
        assert_eq!(on(&w), Some(client));
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        for i in 0..=DEEP {
            assert_eq!(w.call(of(i, 1), Method::SchedContextUnbind, &[]), 0);
        }
        // Down the row: the client calls the first, each calls the
        // next.
        for i in 0..DEEP {
            trap(&mut w, Trap::Call, (of(i, 2), 0));
            let s = server(&w, i);
            assert_eq!(status(&mut w, s), 0, "server {i}");
            assert_eq!(time(&w, s), Some(lent));
            let depth = u64::try_from(i + 1).unwrap();
            assert_eq!(
                w.b.kernel.lent_of(lent),
                Ok(Some((depth, object(&w, of(i, 3)))))
            );
            w.hw.depart(w.b.kernel.mem(), s).unwrap();
        }
        // The eighth has it and can lend it no further: its call is
        // refused, it goes on, and the ninth waits as it did.
        let (eighth, ninth) = (server(&w, DEEP - 1), server(&w, DEEP));
        trap(&mut w, Trap::Call, (of(DEEP, 2), 0));
        assert_eq!(status(&mut w, eighth), error(Error::TooDeep));
        assert_eq!((time(&w, eighth), time(&w, ninth)), (Some(lent), None));
        assert_eq!(
            w.b.kernel.lent_of(lent),
            Ok(Some((8, object(&w, of(DEEP - 1, 3)))))
        );
        assert_eq!(w.b.kernel.held_by(object(&w, of(DEEP, 3))), Ok(Some(ninth)));
        assert_eq!(w.b.kernel.lent_through(object(&w, of(DEEP, 3))), Ok(None));
        // Nor when the ninth runs on a reserve and comes to the
        // eighth's call: a reserve is no way round the limit. (A
        // message that is no call wakes it, on its reserve.)
        let set = w.call(of(DEEP, 0), Method::ThreadSetReserve, &[root(of(DEEP, 1))]);
        assert_eq!(set, 0);
        trap(&mut w, Trap::Send, (of(DEEP, 2), 0));
        assert_eq!(status(&mut w, eighth), 0);
        assert_eq!(time(&w, ninth), Some(object(&w, of(DEEP, 1))));
        trap(&mut w, Trap::Call, (of(DEEP, 2), 0));
        assert_eq!(status(&mut w, ninth), 0);
        trap(&mut w, Trap::Recv, (of(DEEP, 2), of(DEEP, 3)));
        assert_eq!(status(&mut w, eighth), error(Error::TooDeep));
        assert_eq!((time(&w, eighth), time(&w, ninth)), (Some(lent), None));
        assert_eq!(w.b.kernel.held_by(object(&w, of(DEEP, 3))), Ok(Some(ninth)));
        assert_eq!(
            w.b.kernel.lent_of(lent),
            Ok(Some((8, object(&w, of(DEEP - 1, 3)))))
        );
        // It answers and waits: the seventh has the time at depth
        // seven, and its call to the ninth is within the limit.
        trap(&mut w, Trap::ReplyRecv, (of(DEEP - 1, 3), of(DEEP - 1, 2)));
        let seventh = server(&w, DEEP - 2);
        assert_eq!(status(&mut w, seventh), 0);
        assert_eq!(
            w.b.kernel.lent_of(lent),
            Ok(Some((7, object(&w, of(DEEP - 2, 3)))))
        );
        w.hw.depart(w.b.kernel.mem(), seventh).unwrap();
        trap(&mut w, Trap::Call, (of(DEEP, 2), 0));
        assert_eq!(status(&mut w, ninth), 0);
        assert_eq!((time(&w, ninth), time(&w, seventh)), (Some(lent), None));
        assert_eq!(
            w.b.kernel.lent_of(lent),
            Ok(Some((8, object(&w, of(DEEP, 3)))))
        );
    }

    /// A receive on the reserve that is cut short, through the traps
    /// (kernel spec §6.2b, finding C-L-3): 33 callers that can no
    /// longer be served wait before one that can, one more than an
    /// entry sends away. The server's first receive answers
    /// `Preempted` with 32 of them sent away for good; it is on its
    /// reserve still and receives again, which sends the last away
    /// and meets the good caller, whose time takes over.
    #[test]
    fn a_receive_cut_short_on_the_reserve_is_made_again() {
        use columen_abi::x86_64::{SECOND, WORDS};
        use columen_abi::{ObjectType, Rights};
        use columen_kernel::given;
        const BAD: usize = 33;
        let mut w = runs();
        let client = w.cell.thread;
        let block = w.cell.from;
        let slots = w.free(2 * BAD + 5);
        // Caller `i`: its thread and SchedContext.
        let of = |i: usize, what: usize| slots[2 * i + what];
        let rest = &slots[2 * BAD..];
        let (thread, spare, door, reply, nine) = (rest[0], rest[1], rest[2], rest[3], rest[4]);
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        let make = |w: &mut Runs, kind: ObjectType, to: u32| {
            let made = w.call(
                block,
                Method::UntypedRetype,
                &[u64::from(kind.raw()), 0, root(to)],
            );
            assert_eq!(made, 0, "{kind:?} at {to}");
        };
        let endless = |at: u32| vec![root(at), columen_abi::ENDLESS, 0, 0];
        let mut threads = vec![thread];
        make(&mut w, ObjectType::Thread, thread);
        make(&mut w, ObjectType::SchedContext, spare);
        make(&mut w, ObjectType::Endpoint, door);
        make(&mut w, ObjectType::Reply, reply);
        assert_eq!(
            w.call(control, Method::SchedControlConfigure, &endless(spare)),
            0
        );
        for i in 0..BAD {
            make(&mut w, ObjectType::Thread, of(i, 0));
            make(&mut w, ObjectType::SchedContext, of(i, 1));
            let configured = w.call(control, Method::SchedControlConfigure, &endless(of(i, 1)));
            assert_eq!(configured, 0);
            threads.push(of(i, 0));
        }
        for (i, t) in threads.iter().copied().enumerate() {
            assert_eq!(w.call(t, Method::ThreadSetSpace, &[root(space)]), 0);
            assert_eq!(w.call(t, Method::ThreadSetRoot, &[root(cnode)]), 0);
            if i > 0 {
                let bound = w.call(t, Method::ThreadBindSchedContext, &[root(of(i - 1, 1))]);
                assert_eq!(bound, 0);
            }
            let named = SlotName {
                cnode: w.b.root,
                index: t,
            };
            given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
        }
        let send = u64::from(Rights::WRITE.raw());
        let minted = w.call(
            cnode,
            Method::CNodeMint,
            &[root(door), u64::from(nine), send, 9],
        );
        assert_eq!(minted, 0);
        let object = |w: &Runs, at: u32| cap(&w.b, at).unwrap().object;
        let server = object(&w, thread);
        let reserve = object(&w, spare);
        let time = |w: &Runs, t: Header| w.b.kernel.sched_of(t).unwrap();
        let lent = time(&w, client).unwrap();
        let on = |w: &Runs| w.b.kernel.thread_on(0).unwrap();
        let trap = |w: &mut Runs, trap: Trap, at: (u32, u32)| {
            let mut set = vec![
                (TRAP, trap.raw()),
                (CAPABILITY, root(at.0)),
                (SECOND, root(at.1)),
                (TIMEOUT, u64::MAX),
                (HEADER, MessageInfo::new(0x77, 0, 0).unwrap().raw()),
            ];
            for register in WORDS {
                set.push((register, 0));
            }
            let (went, _) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            assert_eq!(went, Went::Back);
        };
        // The status of the thread's last trap, read when the core
        // runs it again. A thread whose time became another (lent
        // time or its reserve) waits its turn behind the others
        // (review finding C-B-9): those yield here, and the status
        // each had is kept for when it is asked for.
        let seen: std::cell::RefCell<Vec<(Header, u64)>> = std::cell::RefCell::default();
        let status = |w: &mut Runs, thread: Header| {
            for _ in 0..64 {
                let other = w.b.kernel.thread_on(0).unwrap().expect("a thread to run");
                w.hw.depart(w.b.kernel.mem(), other).unwrap();
                let r = w.hw.registers_mut().copied().unwrap();
                let had = r.general[usize::from(TRAP.raw())];
                let mut seen = seen.borrow_mut();
                let kept = seen.iter().position(|(t, _)| *t == other);
                if other == thread {
                    return kept.map_or(had, |i| seen.remove(i).1);
                }
                if kept.is_none() {
                    seen.push((other, had));
                }
                drop(seen);
                trap(w, Trap::Yield, (0, 0));
            }
            panic!("the thread never had its turn");
        };

        // The server has no time of its own and never had: with a
        // reserve it can run at once.
        assert_eq!(w.b.kernel.can_run(server), Ok(false));
        assert_eq!(w.call(thread, Method::ThreadSetReserve, &[root(spare)]), 0);
        assert_eq!(time(&w, server), Some(reserve));
        // Every other thread has the core in turn: the server gives
        // it up, each caller calls through the badged capability and
        // waits in the queue.
        trap(&mut w, Trap::Yield, (0, 0));
        let mut called = 0;
        while on(&w) != Some(client) {
            let now = on(&w).unwrap();
            w.hw.depart(w.b.kernel.mem(), now).unwrap();
            if now == server {
                trap(&mut w, Trap::Yield, (0, 0));
            } else {
                trap(&mut w, Trap::Call, (nine, 0));
                called += 1;
            }
        }
        assert_eq!(called, BAD);
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        // The capability they called through goes: none of them can
        // be served now. This thread calls through another and waits
        // behind them all.
        assert_eq!(w.call(cnode, Method::CNodeDelete, &[u64::from(nine)]), 0);
        trap(&mut w, Trap::Call, (door, 0));
        assert_eq!(on(&w), Some(server));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        let callers: Vec<Header> = (0..BAD).map(|i| object(&w, of(i, 0))).collect();
        let away = |w: &Runs| {
            callers
                .iter()
                .filter(|c| c.answer(w.b.kernel.mem()).unwrap() == Some(Err(Error::EmptySlot)))
                .count()
        };
        assert_eq!(away(&w), 0);

        // One entry sends 32 away and is out of steps.
        trap(&mut w, Trap::Recv, (door, reply));
        assert_eq!(status(&mut w, server), error(Error::Preempted));
        assert_eq!(away(&w), 32);
        assert_eq!(
            (time(&w, server), time(&w, client)),
            (Some(reserve), Some(lent))
        );
        assert_eq!(w.b.kernel.can_run(server), Ok(true));
        // Made again, it sends the last away and meets the caller
        // that can be served, whose time takes over.
        trap(&mut w, Trap::Recv, (door, reply));
        assert_eq!(status(&mut w, server), 0);
        // (The callers sent away had their turn before the server,
        // whose time became the caller's: each had its error.)
        let told = seen.borrow();
        let ran = |c: &Header| told.contains(&(*c, error(Error::EmptySlot)));
        assert_eq!(callers.iter().filter(|c| ran(c)).count(), BAD);
        assert_eq!(away(&w), 0);
        assert_eq!((time(&w, server), time(&w, client)), (Some(lent), None));
        assert_eq!(w.b.kernel.reserve_of(server), Ok(Some(reserve)));
        assert_eq!(w.b.kernel.held_by(object(&w, reply)), Ok(Some(client)));
    }

    /// A passive server with a reserve (kernel spec §6.2b), through
    /// the traps. Its caller's deadline passes in the middle of the
    /// request: the time goes back to the caller and the server goes
    /// on on its reserve. Its answer finds nobody, it receives and
    /// waits, and the reserve is off. The next caller lends as ever.
    /// And when the next caller waits already, the reserve comes off
    /// at the meeting and that caller's time takes over.
    #[test]
    fn a_server_left_without_time_finishes_on_its_reserve() {
        use columen_abi::x86_64::{SECOND, WORDS};
        use columen_abi::{ObjectType, Rights};
        use columen_kernel::given;
        let mut w = runs();
        let client = w.cell.thread;
        let block = w.cell.from;
        let slots = w.free(9);
        let (thread, sched, door, reply, nine, spare) =
            (slots[0], slots[1], slots[2], slots[3], slots[4], slots[5]);
        let (second, weak, page) = (slots[6], slots[7], slots[8]);
        for (kind, to) in [
            (ObjectType::Thread, thread),
            (ObjectType::SchedContext, sched),
            (ObjectType::SchedContext, spare),
            (ObjectType::SchedContext, second),
            (ObjectType::Endpoint, door),
            (ObjectType::Reply, reply),
            (ObjectType::Frame, page),
        ] {
            let made = w.call(
                block,
                Method::UntypedRetype,
                &[u64::from(kind.raw()), 0, root(to)],
            );
            assert_eq!(made, 0, "{kind:?}");
        }
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        let send = u64::from(Rights::WRITE.raw());
        let endless = |at: u32| vec![root(at), columen_abi::ENDLESS, 0, 0];
        for (on, method, words) in [
            (control, Method::SchedControlConfigure, endless(sched)),
            (control, Method::SchedControlConfigure, endless(spare)),
            (control, Method::SchedControlConfigure, endless(second)),
            (thread, Method::ThreadSetSpace, vec![root(space)]),
            (thread, Method::ThreadSetRoot, vec![root(cnode)]),
            (thread, Method::ThreadBindSchedContext, vec![root(sched)]),
            (thread, Method::ThreadSetIpcBuffer, vec![root(page)]),
            (
                cnode,
                Method::CNodeMint,
                vec![root(door), u64::from(nine), send, 9],
            ),
        ] {
            assert_eq!(w.call(on, method, &words), 0, "{method:?}");
        }
        let server = cap(&w.b, thread).unwrap().object;
        let reserve = cap(&w.b, spare).unwrap().object;
        let time = |w: &Runs, t: Header| w.b.kernel.sched_of(t).unwrap();
        let lent = time(&w, client).unwrap();
        // The hint that says "ask now" (kernel spec §6.2d): a word of
        // the server's message buffer, one more for each caller it
        // took that left unanswered.
        let hint = |w: &Runs| {
            let word = columen_abi::buffer::HINT;
            w.b.kernel.buffer_word(server, word).unwrap()
        };
        let named = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
        let on = |w: &Runs| w.b.kernel.thread_on(0).unwrap();
        let trap = |w: &mut Runs, trap: Trap, at: (u32, u32), until: u64| {
            let mut set = vec![
                (TRAP, trap.raw()),
                (CAPABILITY, root(at.0)),
                (SECOND, root(at.1)),
                (TIMEOUT, until),
                (HEADER, MessageInfo::new(0x77, 0, 0).unwrap().raw()),
            ];
            for register in WORDS {
                set.push((register, 0));
            }
            let (went, _) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            assert_eq!(went, Went::Back);
        };
        // The status of the thread's last trap, read when the core
        // runs it again. A thread whose time became another (lent
        // time or its reserve) waits its turn behind the others
        // (review finding C-B-9): those yield here, and the status
        // each had is kept for when it is asked for.
        let seen: std::cell::RefCell<Vec<(Header, u64)>> = std::cell::RefCell::default();
        let status = |w: &mut Runs, thread: Header| {
            for _ in 0..64 {
                let other = w.b.kernel.thread_on(0).unwrap().expect("a thread to run");
                w.hw.depart(w.b.kernel.mem(), other).unwrap();
                let r = w.hw.registers_mut().copied().unwrap();
                let had = r.general[usize::from(TRAP.raw())];
                let mut seen = seen.borrow_mut();
                let kept = seen.iter().position(|(t, _)| *t == other);
                if other == thread {
                    return kept.map_or(had, |i| seen.remove(i).1);
                }
                if kept.is_none() {
                    seen.push((other, had));
                }
                drop(seen);
                trap(w, Trap::Yield, (0, 0), 0);
            }
            panic!("the thread never had its turn");
        };
        // What the Reply object says of its caller (kernel spec
        // §6.2c): the number of the meeting, and how many callers
        // it let go unanswered.
        let asks = |w: &mut Runs| {
            [Method::ReplyMeeting, Method::ReplyLost].map(|method| {
                let info = MessageInfo::new(method.raw(), 0, 0).unwrap();
                let set = [
                    (TRAP, Trap::Call.raw()),
                    (CAPABILITY, root(reply)),
                    (HEADER, info.raw()),
                ];
                let (went, r) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
                assert_eq!(went, Went::Back);
                let r = r.unwrap();
                assert_eq!(r.general[usize::from(TRAP.raw())], 0, "{method:?}");
                r.general[usize::from(WORDS[0].raw())]
            })
        };
        let fires = |w: &mut Runs, at: u64| {
            NOW.with(|now| now.set(at));
            let (went, _) = w.enter(Entry::Interrupt(0xf1), ENTRY, &[], |_| panic!());
            assert_eq!(went, Went::Back);
        };

        // One call on its own time; then that time is taken as it
        // waits, and it is given a reserve, which a thread that
        // waits to receive is not bound to.
        trap(&mut w, Trap::Call, (nine, 0), u64::MAX);
        assert_eq!(status(&mut w, server), 0);
        trap(&mut w, Trap::Recv, (door, reply), u64::MAX);
        assert_eq!(status(&mut w, server), 0);
        trap(&mut w, Trap::ReplyRecv, (reply, door), u64::MAX);
        assert_eq!(status(&mut w, client), 0);
        assert_eq!(w.call(sched, Method::SchedContextUnbind, &[]), 0);
        assert_eq!(w.call(thread, Method::ThreadSetReserve, &[root(spare)]), 0);
        assert_eq!(
            w.call(thread, Method::ThreadSetReserve, &[root(sched)]),
            error(Error::AlreadyMapped)
        );
        assert_eq!(
            w.call(thread, Method::ThreadBindSchedContext, &[root(spare)]),
            error(Error::AlreadyMapped)
        );
        assert_eq!(w.b.kernel.reserve_of(server), Ok(Some(reserve)));
        assert_eq!((time(&w, server), time(&w, reserve)), (None, None));

        // A call with a deadline lends; the deadline passes while
        // the server works.
        NOW.with(|now| now.set(1000));
        trap(&mut w, Trap::Call, (nine, 0), 5000);
        assert_eq!(status(&mut w, server), 0);
        assert_eq!((time(&w, server), time(&w, client)), (Some(lent), None));
        // The server asks: its caller is there, by the Reply
        // object's second meeting, and none was lost.
        assert_eq!(asks(&mut w), [2, 0]);
        assert_eq!(hint(&w), Some(0));
        fires(&mut w, 5000);
        assert_eq!(hint(&w), Some(1));
        assert_eq!(
            (time(&w, server), time(&w, client)),
            (Some(reserve), Some(lent))
        );
        assert_eq!(w.b.kernel.lent_of(lent), Ok(None));
        assert_eq!(w.b.kernel.can_run(server), Ok(true));
        // Whichever of the two the core has now, the client is told
        // that its call timed out when it runs.
        if on(&w) == Some(server) {
            w.hw.depart(w.b.kernel.mem(), server).unwrap();
            trap(&mut w, Trap::Yield, (0, 0), 0);
        }
        assert_eq!(status(&mut w, client), error(Error::TimedOut));
        // It calls again and waits in the queue: the server, still
        // at its dead request, has the core on its reserve.
        trap(&mut w, Trap::Call, (nine, 0), u64::MAX);
        assert_eq!(on(&w), Some(server));
        assert_eq!(time(&w, server), Some(reserve));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        // Asked now, the Reply object holds nobody and has lost one:
        // the server need not finish the request.
        assert_eq!(asks(&mut w), [0, 1]);
        // Its answer finds nobody, and the receive half is made all
        // the same (C-L-6): in the one trap it meets the caller that
        // waits, and the status beside that message says that the
        // answer reached nobody (C-IPC-8). The reserve is off, and
        // the caller's time is the server's.
        trap(&mut w, Trap::ReplyRecv, (reply, door), u64::MAX);
        assert_eq!(status(&mut w, server), columen_abi::ANSWER_LOST);
        assert_eq!(
            (time(&w, server), time(&w, client), time(&w, reserve)),
            (Some(lent), None, None)
        );
        // The same Reply object holds the next caller, under another
        // number: a server that kept the 2 of the request that died
        // is not told that its caller lives.
        assert_eq!(asks(&mut w), [3, 1]);
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        // Answered: the time goes back, and the server waits
        // without any.
        trap(&mut w, Trap::ReplyRecv, (reply, door), u64::MAX);
        assert_eq!(status(&mut w, client), 0);
        assert_eq!(
            (time(&w, server), time(&w, client), time(&w, reserve)),
            (None, Some(lent), None)
        );

        // Again a deadline passes mid-request; this time nobody
        // waits when the server comes to receive: it waits, and the
        // reserve is off.
        NOW.with(|now| now.set(6000));
        trap(&mut w, Trap::Call, (nine, 0), 7000);
        assert_eq!(status(&mut w, server), 0);
        fires(&mut w, 7000);
        assert_eq!(hint(&w), Some(2));
        assert_eq!(time(&w, server), Some(reserve));
        // The server has its turn after the client, whose status is
        // kept for the question below.
        status(&mut w, server);
        trap(&mut w, Trap::ReplyRecv, (reply, door), u64::MAX);
        assert_eq!(status(&mut w, client), error(Error::TimedOut));
        assert_eq!((time(&w, server), time(&w, reserve)), (None, None));
        assert_eq!(w.b.kernel.can_run(server), Ok(false));
        // A receiver that waits with the Reply object is no caller:
        // asked by anyone who may read it, it holds none, and has
        // lost two by now. Without the read right it says nothing.
        assert_eq!(asks(&mut w), [0, 2]);
        let write = u64::from(Rights::WRITE.raw());
        let copied = w.call(
            cnode,
            Method::CNodeCopy,
            &[root(reply), u64::from(weak), write],
        );
        assert_eq!(copied, 0);
        for method in [Method::ReplyMeeting, Method::ReplyLost] {
            assert_eq!(w.call(weak, method, &[]), error(Error::NoRights));
        }

        // The client is given a reserve too and lets go of its own
        // time: it goes on on the reserve, which is never lent. Its
        // call to the server, which waits with no time at all, is
        // refused.
        let mine = w.slot(|c| c.kind == ObjectType::Thread && c.object == client);
        let own = w.slot(|c| c.kind == ObjectType::SchedContext && c.object == lent);
        let other = cap(&w.b, second).unwrap().object;
        assert_eq!(w.call(mine, Method::ThreadSetReserve, &[root(second)]), 0);
        assert_eq!(time(&w, client), Some(lent));
        assert_eq!(w.call(own, Method::SchedContextUnbind, &[]), 0);
        assert_eq!((on(&w), time(&w, client)), (Some(client), Some(other)));
        trap(&mut w, Trap::Call, (nine, 0), u64::MAX);
        assert_eq!(status(&mut w, client), error(Error::NotConfigured));
        assert_eq!((time(&w, server), time(&w, client)), (None, Some(other)));
        // A message that is no call wakes the server, with nobody's
        // time to run on but its reserve.
        trap(&mut w, Trap::Send, (nine, 0), u64::MAX);
        assert_eq!(status(&mut w, client), 0);
        assert_eq!(time(&w, server), Some(reserve));
        assert_eq!(w.b.kernel.can_run(server), Ok(true));
        // The client calls and waits in the queue; the server comes
        // to it. Neither reserve is lent and neither rests: each
        // goes on on its own.
        trap(&mut w, Trap::Call, (nine, 0), u64::MAX);
        // What woke it said too that its last answer reached nobody.
        assert_eq!(status(&mut w, server), columen_abi::ANSWER_LOST);
        trap(&mut w, Trap::Recv, (door, reply), u64::MAX);
        assert_eq!(status(&mut w, server), 0);
        assert_eq!(
            (time(&w, server), time(&w, client)),
            (Some(reserve), Some(other))
        );
        assert_eq!(w.b.kernel.lent_of(other), Ok(None));
        assert_eq!(w.b.kernel.lent_of(reserve), Ok(None));
        trap(&mut w, Trap::ReplyRecv, (reply, door), u64::MAX);
        assert_eq!(status(&mut w, client), 0);
        assert_eq!((time(&w, server), time(&w, client)), (None, Some(other)));
        // `SchedContext.Unbind` on the reserve takes it away.
        assert_eq!(w.call(spare, Method::SchedContextUnbind, &[]), 0);
        assert_eq!(w.b.kernel.reserve_of(server), Ok(None));
        assert_eq!(
            w.call(spare, Method::SchedContextUnbind, &[]),
            error(Error::NotMapped)
        );
    }

    /// `Thread.ReadRegisters` and `Thread.WriteRegisters` by the trap
    /// (kernel spec §4.3b): the registers are in the caller's message
    /// buffer. A thread that may run is not read or written, but for
    /// one that waits for its fault to be answered, which its handler
    /// moves on that way. What an owner writes wins over an answer
    /// the thread had not had yet (rule S-1f).
    #[test]
    fn a_threads_registers_are_read_and_written_through_the_callers_buffer() {
        use columen_abi::x86_64::{Register, REGISTER_IMAGE, SECOND, WORDS};
        use columen_abi::{buffer, ObjectType, Rights};
        use columen_kernel::given;
        let mut w = runs();
        let client = w.cell.thread;
        let own = w.thread_slot();
        let block = w.cell.from;
        let slots = w.free(7);
        let (thread, sched, door, reply) = (slots[0], slots[1], slots[2], slots[3]);
        let (nine, theirs, weak) = (slots[4], slots[5], slots[6]);
        for (kind, to) in [
            (ObjectType::Thread, thread),
            (ObjectType::SchedContext, sched),
            (ObjectType::Endpoint, door),
            (ObjectType::Reply, reply),
            (ObjectType::Frame, theirs),
        ] {
            let made = w.call(
                block,
                Method::UntypedRetype,
                &[u64::from(kind.raw()), 0, root(to)],
            );
            assert_eq!(made, 0, "{kind:?}");
        }
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        let send = u64::from(Rights::WRITE.raw());
        let both = u64::from(Rights::READ.union(Rights::WRITE).raw());
        // The caller has no buffer: nowhere for the registers to go.
        assert_eq!(
            w.call(own, Method::ThreadReadRegisters, &[]),
            error(Error::NotConfigured)
        );
        assert_eq!(
            w.call(own, Method::ThreadWriteRegisters, &[]),
            error(Error::NotConfigured)
        );
        assert_eq!(
            w.call(own, Method::ThreadReadFaults, &[]),
            error(Error::NotConfigured)
        );
        for (on, method, words) in [
            (
                control,
                Method::SchedControlConfigure,
                vec![root(sched), columen_abi::ENDLESS, 0, 0],
            ),
            (thread, Method::ThreadSetSpace, vec![root(space)]),
            (thread, Method::ThreadSetRoot, vec![root(cnode)]),
            (thread, Method::ThreadBindSchedContext, vec![root(sched)]),
            (thread, Method::ThreadSetIpcBuffer, vec![root(theirs)]),
            (
                cnode,
                Method::CNodeMint,
                vec![root(door), u64::from(nine), send, 9],
            ),
            // The first thread's capability without the owner's right.
            (
                cnode,
                Method::CNodeCopy,
                vec![root(own), u64::from(weak), both],
            ),
            (own, Method::ThreadSetFaultEndpoint, vec![root(nine)]),
        ] {
            assert_eq!(w.call(on, method, &words), 0, "{method:?}");
        }
        let server = cap(&w.b, thread).unwrap().object;
        let named = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
        let on = |w: &Runs| w.b.kernel.thread_on(0).unwrap();
        let trap = |w: &mut Runs, trap: Trap, at: (u32, u32)| {
            let mut set = vec![
                (TRAP, trap.raw()),
                (CAPABILITY, root(at.0)),
                (SECOND, root(at.1)),
                (TIMEOUT, u64::MAX),
                (HEADER, MessageInfo::new(0x77, 0, 0).unwrap().raw()),
            ];
            for register in WORDS {
                set.push((register, 0xdead));
            }
            let (went, r) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            assert_eq!(went, Went::Back);
            r.map(|r| r.general[usize::from(TRAP.raw())])
        };
        // The registers the first thread has where they are kept.
        let kept = |w: &Runs| {
            let mem = w.b.kernel.mem();
            registers::read(mem, registers::area(mem, client).unwrap()).unwrap()
        };
        let place = |w: &Runs| {
            let f = cap(&w.b, theirs).unwrap().object;
            f.body(w.b.kernel.mem()).unwrap().raw() + u64::from(buffer::MESSAGE) * 8
        };
        let image = |w: &Runs| -> Vec<u64> {
            (0..u64::from(REGISTER_IMAGE))
                .map(|n| w.m.memory.load(place(w) + n * 8))
                .collect()
        };
        let put = |w: &Runs, r: &registers::Registers| {
            w.m.memory.put_words(place(w), &registers::words(r));
        };
        let reg = |which: Register| usize::from(which.raw());

        // The first thread calls and waits in the queue; the other
        // has the core.
        let _ = trap(&mut w, Trap::Call, (door, 0));
        assert_eq!(on(&w), Some(server));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        // It may run when it is answered: not read, not written.
        w.m.memory.put_words(place(&w), &[0xfeed; 24]);
        for method in [Method::ThreadReadRegisters, Method::ThreadWriteRegisters] {
            assert_eq!(w.call(own, method, &[]), error(Error::NotReady));
        }
        assert_eq!(image(&w), [0xfeed; 20]);
        // Suspended, it is owed "cancelled" when it next runs.
        assert_eq!(w.call(own, Method::ThreadSuspend, &[]), 0);
        // Not without the owner's right.
        for method in [Method::ThreadReadRegisters, Method::ThreadWriteRegisters] {
            assert_eq!(w.call(weak, method, &[]), error(Error::NoRights));
        }
        assert_eq!(image(&w), [0xfeed; 20]);
        // How many faults it has had, and where they are reported:
        // two words and not one more, for whoever may read the
        // thread, owner or not.
        assert_eq!(
            w.call(sched, Method::ThreadReadFaults, &[]),
            error(Error::BadMethod)
        );
        assert_eq!(w.call(weak, Method::ThreadReadFaults, &[]), 0);
        assert_eq!(image(&w)[..3], [0, root(nine), 0xfeed]);
        assert_eq!(
            w.call(
                own,
                Method::ThreadSetFaultEndpoint,
                &[columen_abi::arguments::NO_SLOT]
            ),
            0
        );
        assert_eq!(w.call(own, Method::ThreadReadFaults, &[]), 0);
        assert_eq!(image(&w)[..3], [0, columen_abi::arguments::NO_SLOT, 0xfeed]);
        assert_eq!(
            w.call(own, Method::ThreadSetFaultEndpoint, &[root(nine)]),
            0
        );
        w.m.memory.put_words(place(&w), &[0xfeed; 24]);
        // Read: twenty words and not one more.
        assert_eq!(w.call(own, Method::ThreadReadRegisters, &[]), 0);
        let had = kept(&w);
        assert_eq!(image(&w), registers::words(&had));
        assert_eq!(w.m.memory.load(place(&w) + 20 * 8), 0xfeed);
        assert_eq!(had.general[reg(CAPABILITY)], root(door));
        // What no thread may have is refused, and nothing is kept.
        let high = columen_hal::registers::USER_END;
        let mut bad = had;
        bad.instruction = high;
        put(&w, &bad);
        assert_eq!(
            w.call(own, Method::ThreadWriteRegisters, &[]),
            error(Error::BadArgument)
        );
        assert_eq!(kept(&w), had);
        // Written: the thread runs with these, and the answer it was
        // owed does not write over them.
        let mut next = had;
        next.instruction = ENTRY + 0x20;
        next.general[reg(TRAP)] = 0x1111;
        next.general[reg(Register::R9)] = 0x99;
        put(&w, &next);
        assert_eq!(w.call(own, Method::ThreadWriteRegisters, &[]), 0);
        assert_eq!(w.call(own, Method::ThreadResume, &[]), 0);
        let _ = trap(&mut w, Trap::Recv, (door, reply));
        assert_eq!(on(&w), Some(client));
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        let now = w.hw.registers_mut().copied().unwrap();
        assert_eq!(now.general, next.general);
        assert_eq!(now.instruction, ENTRY + 0x20);

        // It faults, and the handler that hears of it moves it past
        // the instruction: read, changed, written, answered.
        let at = ENTRY + 0x20;
        let fault = Entry::Fault {
            vector: 6,
            error: 0,
            address: 0,
        };
        let (went, before) = w.enter(fault, at, &[(Register::R9, 0x99)], |_| false);
        let Went::Fault(why) = went else {
            panic!("{went:?}")
        };
        let before = before.unwrap();
        let told = call::faulted(&mut w.b.kernel, &mut w.hw, 0, why).unwrap();
        assert_eq!((told.went, told.unheard), (Went::Back, None));
        assert_eq!(on(&w), Some(server));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        assert_eq!(w.b.kernel.fault_wait(client), Ok(true));
        assert_eq!(w.call(own, Method::ThreadReadRegisters, &[]), 0);
        assert_eq!(image(&w), registers::words(&before));
        let mut moved = before;
        moved.instruction = at + 2;
        moved.general[reg(Register::R9)] = 77;
        put(&w, &moved);
        assert_eq!(w.call(own, Method::ThreadWriteRegisters, &[]), 0);
        let _ = trap(&mut w, Trap::ReplyRecv, (reply, door));
        assert_eq!(on(&w), Some(client));
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        let now = w.hw.registers_mut().copied().unwrap();
        assert_eq!(now.instruction, at + 2);
        assert_eq!(now.general, moved.general);

        // Written while its fault is still to be heard: the message
        // it waits with is the fault's and stays. The handler is
        // busy with a message sent to it when the fault comes.
        let mut sent = vec![
            (TRAP, Trap::Send.raw()),
            (CAPABILITY, root(door)),
            (TIMEOUT, u64::MAX),
            (HEADER, MessageInfo::new(0x77, 0, 0).unwrap().raw()),
        ];
        sent.extend(WORDS.map(|register| (register, 0xdead)));
        let (went, r) = w.enter(Entry::Call, CALL_FROM, &sent, |_| panic!());
        assert_eq!((went, r.unwrap().general[reg(TRAP)]), (Went::Back, 0));
        assert_eq!(on(&w), Some(client));
        let (went, before) = w.enter(fault, at, &[], |_| false);
        let Went::Fault(why) = went else {
            panic!("{went:?}")
        };
        let told = call::faulted(&mut w.b.kernel, &mut w.hw, 0, why).unwrap();
        assert_eq!((told.went, told.unheard), (Went::Back, None));
        assert_eq!(on(&w), Some(server));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        let mut moved = before.unwrap();
        moved.instruction = at + 4;
        put(&w, &moved);
        assert_eq!(w.call(own, Method::ThreadWriteRegisters, &[]), 0);
        let _ = trap(&mut w, Trap::Recv, (door, reply));
        assert_eq!(on(&w), Some(server));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        let heard = w.hw.registers_mut().copied().unwrap();
        let label = MessageInfo::new(columen_abi::Fault::UndefinedInstruction.raw(), 5, 0);
        assert_eq!(
            heard.general[reg(HEADER)],
            label.unwrap().raw() | columen_abi::FAULT_REPORT
        );
        assert_eq!(heard.general[reg(WORDS[0])], at);
        let _ = trap(&mut w, Trap::ReplyRecv, (reply, door));
        assert_eq!(on(&w), Some(client));
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        assert_eq!(w.hw.registers_mut().unwrap().instruction, at + 4);
    }

    /// A client and a server on one core, by the traps (kernel spec
    /// §6.1, §8.1): a call waits in the endpoint's queue with its
    /// words, the receive that meets it has them in its registers
    /// with the header, `ReplyRecv` answers and waits for the next,
    /// `Send` reaches only a receiver that waits, a receive and a
    /// call end at their deadlines, an answer after that finds
    /// nobody, and a `ReplyRecv` whose receive half is refused says
    /// that its answer went out.
    #[test]
    fn a_client_and_a_server_exchange_messages_by_the_traps() {
        use columen_abi::x86_64::{SECOND, WORDS};
        use columen_abi::{ObjectType, ANSWER_LOST, REPLIED};
        use columen_kernel::given;
        let mut w = runs();
        let client = w.cell.thread;
        let block = w.cell.from;
        let slots = w.free(5);
        let (thread, sched, door, reply) = (slots[0], slots[1], slots[2], slots[3]);
        let bell = slots[4];
        for (kind, to) in [
            (ObjectType::Thread, thread),
            (ObjectType::SchedContext, sched),
            (ObjectType::Endpoint, door),
            (ObjectType::Reply, reply),
            (ObjectType::Notification, bell),
        ] {
            let made = w.call(
                block,
                Method::UntypedRetype,
                &[u64::from(kind.raw()), 0, root(to)],
            );
            assert_eq!(made, 0, "{kind:?}");
        }
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        for (on, method, words) in [
            (
                control,
                Method::SchedControlConfigure,
                vec![root(sched), columen_abi::ENDLESS, 0, 0],
            ),
            (thread, Method::ThreadSetSpace, vec![root(space)]),
            (thread, Method::ThreadSetRoot, vec![root(cnode)]),
            (thread, Method::ThreadBindSchedContext, vec![root(sched)]),
        ] {
            assert_eq!(w.call(on, method, &words), 0);
        }
        let server = cap(&w.b, thread).unwrap().object;
        let named = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
        let on = |w: &Runs| w.b.kernel.thread_on(0).unwrap();
        // A trap with a message of `words`, on `slot`, with a second
        // capability and a deadline.
        let trap = |w: &mut Runs, trap: Trap, caps: (u32, u32), words: &[u64], until: u64| {
            let mut set = vec![
                (TRAP, trap.raw()),
                (CAPABILITY, root(caps.0)),
                (SECOND, root(caps.1)),
                (TIMEOUT, until),
                (
                    HEADER,
                    MessageInfo::new(0x77, words.len() as u8, 0).unwrap().raw(),
                ),
            ];
            // Every message register is written: what the header
            // does not count is not the receiver's to see.
            for (n, register) in WORDS.into_iter().enumerate() {
                set.push((register, words.get(n).copied().unwrap_or(0xdead)));
            }
            w.enter(Entry::Call, CALL_FROM, &set, |_| panic!())
        };
        // What a thread has in its registers when the core leaves
        // for it: status, badge, header, words.
        let has = |w: &mut Runs, thread: Header| {
            assert_eq!(w.b.kernel.thread_on(0).unwrap(), Some(thread));
            w.hw.depart(w.b.kernel.mem(), thread).unwrap();
            let r = w.hw.registers_mut().copied().unwrap();
            let g = |which: columen_abi::x86_64::Register| r.general[usize::from(which.raw())];
            (g(TRAP), g(CAPABILITY), g(HEADER), WORDS.map(g))
        };
        let header = |words: u8| MessageInfo::new(0x77, words, 0).unwrap().raw();
        let forever = u64::MAX;
        NOW.with(|now| now.set(1000));

        // Nobody receives: a send is not made, and the sender goes on.
        let (went, r) = trap(&mut w, Trap::Send, (door, 0), &[1], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(
            r.unwrap().general[usize::from(TRAP.raw())],
            error(Error::NotReady)
        );

        // The client calls: it waits in the queue with its words, and
        // the server has the core.
        let (went, _) = trap(&mut w, Trap::Call, (door, 0), &[11, 22, 33], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(server));
        assert_eq!(w.b.kernel.can_run(client), Ok(false));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        // The server receives: the message is there, with its header
        // and no word the header does not count.
        let (went, _) = trap(&mut w, Trap::Recv, (door, reply), &[], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(
            has(&mut w, server),
            (0, 0, header(3), [11, 22, 33, 0, 0, 0])
        );
        // A message is taken once: a later answer that has none (the
        // bits of a notification) leaves the message registers as
        // the thread had them.
        let (went, _) = trap(&mut w, Trap::Signal, (bell, 0), &[], forever);
        assert_eq!(went, Went::Back);
        let (went, _) = trap(&mut w, Trap::Wait, (bell, 0), &[], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(has(&mut w, server), (0, 1, header(0), [0xdead; 6]));
        // It answers and waits for the next call: the client has the
        // answer's words when it is on the core again, and nothing
        // of what it sent.
        let (went, _) = trap(&mut w, Trap::ReplyRecv, (reply, door), &[44], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(has(&mut w, client), (0, 0, header(1), [44, 0, 0, 0, 0, 0]));
        assert_eq!(w.b.kernel.can_run(server), Ok(false));

        // A send to the server that waits: the client goes on, and
        // the server has the words when the client yields.
        let (went, r) = trap(&mut w, Trap::Send, (door, 0), &[5, 6], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(r.unwrap().general[usize::from(TRAP.raw())], 0);
        assert_eq!(on(&w), Some(client));
        let (went, _) = trap(&mut w, Trap::Yield, (0, 0), &[], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(has(&mut w, server), (0, 0, header(2), [5, 6, 0, 0, 0, 0]));

        // A receive that only asks does not wait; one with a deadline
        // ends at it, and its registers say so and carry no message.
        let (went, r) = trap(&mut w, Trap::Recv, (door, reply), &[], 0);
        assert_eq!(went, Went::Back);
        assert_eq!(
            r.unwrap().general[usize::from(TRAP.raw())],
            error(Error::NotReady)
        );
        let (went, _) = trap(&mut w, Trap::Recv, (door, reply), &[], 1500);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(client));
        assert_eq!(w.b.kernel.armed(0), Ok(Some(1500)));
        NOW.with(|now| now.set(1500));
        let (went, _) = w.enter(Entry::Interrupt(0xf1), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(w.b.kernel.can_run(server), Ok(true));

        // A call with a deadline, met by the server and not answered
        // in time: the client is let go with `TimedOut`, and the
        // answer that comes late finds nobody and changes nothing.
        let (went, _) = trap(&mut w, Trap::Call, (door, 0), &[7], 2000);
        assert_eq!(went, Went::Back);
        let (status, ..) = has(&mut w, server);
        assert_eq!(status, error(Error::TimedOut));
        let (went, _) = trap(&mut w, Trap::Recv, (door, reply), &[], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(has(&mut w, server), (0, 0, header(1), [7, 0, 0, 0, 0, 0]));
        assert_eq!(w.b.kernel.armed(0), Ok(Some(2000)));
        NOW.with(|now| now.set(2000));
        let (went, _) = w.enter(Entry::Interrupt(0xf1), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(w.b.kernel.can_run(client), Ok(true));
        let before = w.m.memory.words.borrow().clone();
        // (The receive half is made all the same, C-L-6: asked with
        // a deadline of nought, it finds nobody either.)
        let (went, r) = trap(&mut w, Trap::ReplyRecv, (reply, door), &[9], 0);
        assert_eq!(went, Went::Back);
        assert_eq!(
            r.unwrap().general[usize::from(TRAP.raw())],
            error(Error::NotReady) | ANSWER_LOST
        );
        assert_eq!(*w.m.memory.words.borrow(), before);
        let (went, _) = trap(&mut w, Trap::Yield, (0, 0), &[], forever);
        assert_eq!(went, Went::Back);
        let (status, _, _, words) = has(&mut w, client);
        assert_eq!(status, error(Error::TimedOut));
        // An error comes alone: the registers are as the trap left
        // them, and no word of anyone's message is in them.
        assert!(!words.contains(&9));

        // The answer goes out and the receive half is refused (what
        // is named is no endpoint): the status says both, the client
        // has its answer, and the Reply object is free.
        let (went, _) = trap(&mut w, Trap::Call, (door, 0), &[8], forever);
        assert_eq!(went, Went::Back);
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        let (went, _) = trap(&mut w, Trap::Recv, (door, reply), &[], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(has(&mut w, server).3, [8, 0, 0, 0, 0, 0]);
        let (went, r) = trap(&mut w, Trap::ReplyRecv, (reply, thread), &[3], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(
            r.unwrap().general[usize::from(TRAP.raw())],
            error(Error::WrongKind) | REPLIED
        );
        assert_eq!(w.b.kernel.can_run(client), Ok(true));
        let (went, _) = trap(&mut w, Trap::Yield, (0, 0), &[], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(has(&mut w, client), (0, 0, header(1), [3, 0, 0, 0, 0, 0]));

        // The other order: the server waits first, and the call is
        // delivered at once, from the client's registers.
        let (went, _) = trap(&mut w, Trap::Yield, (0, 0), &[], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(server));
        w.hw.depart(w.b.kernel.mem(), server).unwrap();
        let (went, _) = trap(&mut w, Trap::Recv, (door, reply), &[], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(client));
        w.hw.depart(w.b.kernel.mem(), client).unwrap();
        let (went, _) = trap(
            &mut w,
            Trap::Call,
            (door, 0),
            &[21, 22, 23, 24, 25, 26],
            9000,
        );
        assert_eq!(went, Went::Back);
        assert_eq!(
            has(&mut w, server),
            (0, 0, header(6), [21, 22, 23, 24, 25, 26])
        );
        // The call's deadline is for its answer now.
        assert_eq!(w.b.kernel.armed(0), Ok(Some(9000)));
        // The server answers and waits for the next call until a
        // count of its own: the client's deadline is gone with its
        // wait, and the server's is on the timer.
        let (went, _) = trap(&mut w, Trap::ReplyRecv, (reply, door), &[], 9500);
        assert_eq!(went, Went::Back);
        assert_eq!(has(&mut w, client), (0, 0, header(0), [0; 6]));
        assert_eq!(w.b.kernel.armed(0), Ok(Some(9500)));

        // The Reply object goes while it holds a caller (the review's
        // sixth point): the server takes a call and deletes its only
        // capability to the object. The call that deletes is back
        // with the caller let go: it can run at once and has
        // `PeerGone`, and none of the words it sent or of anyone's.
        let (went, _) = trap(&mut w, Trap::Call, (door, 0), &[61, 62], forever);
        assert_eq!(went, Went::Back);
        assert_eq!(has(&mut w, server), (0, 0, header(2), [61, 62, 0, 0, 0, 0]));
        assert_eq!(w.b.kernel.can_run(client), Ok(false));
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        assert_eq!(w.call(cnode, Method::CNodeDelete, &[u64::from(reply)]), 0);
        assert_eq!(cap(&w.b, reply), None);
        assert_eq!(w.b.kernel.can_run(client), Ok(true));
        assert_eq!(client.message(w.b.kernel.mem()), Ok(None));
        let (went, _) = trap(&mut w, Trap::Yield, (0, 0), &[], forever);
        assert_eq!(went, Went::Back);
        let (status, _, _, words) = has(&mut w, client);
        assert_eq!(status, error(Error::PeerGone));
        assert!(!words.contains(&0));
        assert_eq!(w.hw.broken(), None);
    }

    /// Two threads with time on one core, and no clock to take the
    /// core from either: the second runs when the first yields, and
    /// the first again when the second waits at a notification. A
    /// signal makes the waiting thread ready and no more; it runs at
    /// the next yield, with the bits as the answer of the call it
    /// waited in, written when it is on the core again. Bits that
    /// are there are taken without waiting.
    #[test]
    fn two_threads_of_one_core_take_turns_by_yield_wait_and_signal() {
        use columen_abi::ObjectType;
        use columen_kernel::given;
        const BEGINS: u64 = 0x20_1234;
        const STACK: u64 = 0x7f_f000;
        let mut w = runs();
        let first = w.cell.thread;
        let block = w.cell.from;
        let slots = w.free(3);
        let (thread, sched, bell) = (slots[0], slots[1], slots[2]);
        for (kind, to) in [
            (ObjectType::Thread, thread),
            (ObjectType::SchedContext, sched),
            (ObjectType::Notification, bell),
        ] {
            assert_eq!(
                w.call(
                    block,
                    Method::UntypedRetype,
                    &[u64::from(kind.raw()), 0, root(to)]
                ),
                0
            );
        }
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        for (on, method, words) in [
            (
                control,
                Method::SchedControlConfigure,
                vec![root(sched), columen_abi::ENDLESS, 0, 0],
            ),
            (thread, Method::ThreadSetSpace, vec![root(space)]),
            (thread, Method::ThreadSetRoot, vec![root(cnode)]),
            (thread, Method::ThreadBindSchedContext, vec![root(sched)]),
        ] {
            assert_eq!(w.call(on, method, &words), 0);
        }
        let second = cap(&w.b, thread).unwrap().object;
        let trap = |w: &mut Runs, trap: Trap, slot: u32| {
            w.enter(
                Entry::Call,
                CALL_FROM,
                &[
                    (TRAP, trap.raw()),
                    (CAPABILITY, root(slot)),
                    (TIMEOUT, u64::MAX),
                ],
                |_| panic!(),
            )
        };
        let answer = |r: &registers::Registers| {
            (
                r.general[usize::from(TRAP.raw())],
                r.general[usize::from(CAPABILITY.raw())],
            )
        };
        let saved = |w: &Runs, thread: Header| {
            let mem = w.b.kernel.mem();
            registers::read(mem, registers::area(mem, thread).unwrap()).unwrap()
        };
        let on = |w: &Runs| w.b.kernel.thread_on(0).unwrap();

        // What is no notification is refused, and the thread goes on.
        let (went, r) = trap(&mut w, Trap::Signal, thread);
        assert_eq!(went, Went::Back);
        assert_eq!(answer(&r.unwrap()).0, error(Error::WrongKind));
        let (went, r) = trap(&mut w, Trap::Wait, sched);
        assert_eq!(went, Went::Back);
        assert_eq!(answer(&r.unwrap()).0, error(Error::WrongKind));
        assert_eq!(on(&w), Some(first));

        // Bits that are there: two signals are one bit, taken at
        // once, and the thread goes on with them.
        for _ in 0..2 {
            let (went, r) = trap(&mut w, Trap::Signal, bell);
            assert_eq!(went, Went::Back);
            assert_eq!(answer(&r.unwrap()).0, 0);
        }
        let (went, r) = trap(&mut w, Trap::Wait, bell);
        assert_eq!(went, Went::Back);
        assert_eq!(answer(&r.unwrap()), (0, 1));
        assert_eq!(on(&w), Some(first));

        // The second thread is started: it is ready, behind the one
        // that runs, and runs when that one yields.
        let named = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        given::give(&mut w.b.kernel, &mut w.hw, named, BEGINS, STACK).unwrap();
        assert_eq!(on(&w), Some(first));
        let (went, _) = trap(&mut w, Trap::Yield, 0);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(second));
        let frame = w.hw.depart(w.b.kernel.mem(), second).unwrap();
        assert_eq!((frame.rip, frame.rsp), (BEGINS, STACK));
        // The first has its answer where its registers are.
        let left = saved(&w, first);
        assert_eq!((answer(&left).0, left.instruction), (0, CALL_FROM));

        // The second waits: it leaves the core, and the first, the
        // head of the queue, has it again.
        let (went, _) = trap(&mut w, Trap::Wait, bell);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(first));
        assert_eq!(w.b.kernel.can_run(second), Ok(false));
        // Nobody else waits where a thread waits.
        let (went, r) = trap(&mut w, Trap::Wait, bell);
        assert_eq!(went, Went::Back);
        assert_eq!(answer(&r.unwrap()).0, error(Error::AlreadyBound));

        // Signalled, it is ready and no more: the first goes on, and
        // yields. The second then has the bits as its answer.
        let (went, r) = trap(&mut w, Trap::Signal, bell);
        assert_eq!(went, Went::Back);
        assert_eq!(answer(&r.unwrap()).0, 0);
        assert_eq!(on(&w), Some(first));
        assert_eq!(w.b.kernel.can_run(second), Ok(true));
        let (went, _) = trap(&mut w, Trap::Yield, 0);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(second));
        // (Read as the core reads them when it leaves for it.)
        w.hw.depart(w.b.kernel.mem(), second).unwrap();
        let r = w.hw.registers_mut().copied().unwrap();
        assert_eq!((answer(&r), r.instruction), ((0, 1), CALL_FROM));

        // It waits with a deadline: the core's timer is set for that
        // count as the core leaves the kernel for the first.
        let wait_until = |w: &mut Runs, deadline: u64| {
            w.enter(
                Entry::Call,
                CALL_FROM,
                &[
                    (TRAP, Trap::Wait.raw()),
                    (CAPABILITY, root(bell)),
                    (TIMEOUT, deadline),
                ],
                |_| panic!(),
            )
        };
        let told = |w: &Runs, n: usize| {
            let all = &w.hw.cpu().msrs;
            all[all.len() - n..].to_vec()
        };
        NOW.with(|now| now.set(1000));
        let (went, _) = wait_until(&mut w, 5000);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(first));
        assert_eq!(told(&w, 1), [(0x6e0, 5000)]);
        // The timer fires early (a count that was set before): the
        // look ends nothing and sets it again.
        assert_eq!(w.b.kernel.early(0), Ok(0));
        NOW.with(|now| now.set(4999));
        let (went, _) = w.enter(Entry::Interrupt(0xf1), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(w.b.kernel.can_run(second), Ok(false));
        // It came before every count the timer was set for since it
        // last fired, and is counted: a timer at a wrong rate shows.
        assert_eq!(w.b.kernel.early(0), Ok(1));
        assert_eq!(w.b.kernel.early_by(0), Ok(1));
        // One count of 4000: not a 1024th of the wait.
        assert_eq!(w.b.kernel.early_far(0), Ok(0));
        assert_eq!(told(&w, 2), [(0x6e0, 5000), (0x80b, 0)]);
        // At its count the wait ends, the thread is ready behind the
        // one that runs, and no timer is set: nothing is left.
        NOW.with(|now| now.set(5000));
        let (went, _) = w.enter(Entry::Interrupt(0xf1), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(first));
        assert_eq!(w.b.kernel.can_run(second), Ok(true));
        assert_eq!(told(&w, 1), [(0x80b, 0)]);
        assert_eq!(w.b.kernel.armed(0), Ok(None));
        assert_eq!(w.b.kernel.early(0), Ok(1));
        // Ended at its count: not late.
        assert_eq!(w.b.kernel.late_by(0), Ok(0));
        let (went, _) = trap(&mut w, Trap::Yield, 0);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(second));
        w.hw.depart(w.b.kernel.mem(), second).unwrap();
        let r = w.hw.registers_mut().copied().unwrap();
        assert_eq!(answer(&r).0, error(Error::TimedOut));
        // A deadline that has passed is an answer at once, and so is
        // nought, which only asks.
        let (went, r) = wait_until(&mut w, 4000);
        assert_eq!(went, Went::Back);
        assert_eq!(answer(&r.unwrap()).0, error(Error::TimedOut));
        let (went, r) = wait_until(&mut w, 0);
        assert_eq!(went, Went::Back);
        assert_eq!(answer(&r.unwrap()).0, error(Error::NotReady));
        assert_eq!(on(&w), Some(second));

        // A timer that runs one part in a hundred fast: a wait of
        // 5,000,000 counts whose interrupt comes 50,000 early. That
        // is more than a 1024th of the wait, and is kept as such; at
        // a thousand million counts a second it is more than the
        // 50000th of a second a hypervisor is allowed and less than
        // a 4096th, which a rule without the wait would let pass
        // (review of ac5c6b1).
        let at = NOW.with(std::cell::Cell::get);
        let (went, _) = wait_until(&mut w, at + 5_000_000);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(first));
        NOW.with(|now| now.set(at + 4_950_000));
        let (went, _) = w.enter(Entry::Interrupt(0xf1), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(w.b.kernel.can_run(second), Ok(false));
        assert_eq!(w.b.kernel.early_far(0), Ok(50_000));
        let (by, hz, wait) = (50_000u64, 1_000_000_000u64, 5_000_000u64);
        assert!(by > hz / 50_000 && by < hz / 4096 && by > wait / columen_core::EARLY_PART);
        // The timer's interrupt is answered 70 counts after the
        // deadline: the wait ends then, and by how much it was late
        // is kept (review finding C-T-6).
        NOW.with(|now| now.set(at + 5_000_070));
        let (went, _) = w.enter(Entry::Interrupt(0xf1), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(w.b.kernel.can_run(second), Ok(true));
        assert_eq!(w.b.kernel.late_by(0), Ok(70));
        let (went, _) = trap(&mut w, Trap::Yield, 0);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(second));
        w.hw.depart(w.b.kernel.mem(), second).unwrap();
        let r = w.hw.registers_mut().copied().unwrap();
        assert_eq!(answer(&r).0, error(Error::TimedOut));

        // The counter begins again at 500 (the machine slept and did
        // not keep it): the kernel's time stays, the core adds what
        // was lost, and the rate page says so in a newer version
        // (review finding C-T-8).
        let had = w.b.kernel.now();
        assert_eq!(had, at + 5_000_070);
        let rate_words = |w: &mut Runs| {
            let page = w.b.kernel.published().unwrap().unwrap();
            let body = page.body(w.b.kernel.mem()).unwrap();
            columen_abi::rate::Rate::read(|n| {
                columen_core::Mem::load(w.b.kernel.mem(), body.word(n as u64).unwrap()).unwrap()
            })
        };
        let before = rate_words(&mut w);
        // A program read the counter 300 counts after the kernel was
        // last told the time, and the machine slept after that: time
        // goes on from the last count read, so what the program
        // reads next is not below what it read (review finding
        // C-T-12).
        NOW.with(|now| now.set(had + 300));
        let (seen, last) = (before.unwrap().time(had + 300), w.hw.time());
        let had = had + 300;
        NOW.with(|now| now.set(500));
        assert_eq!(
            columen_kernel::jumped(&mut w.b, &mut w.hw, last),
            Ok(had - 500)
        );
        assert_eq!(w.hw.time(), had);
        assert_eq!(w.b.kernel.now(), had);
        assert!(rate_words(&mut w).unwrap().time(500) >= seen);
        // Said again changes nothing: the counter is not behind.
        assert_eq!(
            columen_kernel::jumped(&mut w.b, &mut w.hw, last),
            Ok(had - 500)
        );
        let after = rate_words(&mut w);
        assert!(before.is_some() && w.b.facts.time.is_some());
        if let (Some(before), Some(after)) = (before, after) {
            assert_eq!(after.version, before.version + 2);
            assert_eq!(after.offset, had - 500);
            assert_eq!(
                (after.multiplier, after.shift),
                (before.multiplier, before.shift)
            );
            // A program's nanoseconds go on from where they were.
            assert_eq!(after.nanoseconds(500), before.nanoseconds(had));
        }
        // A deadline is a count of the kernel's time; the timer is
        // set by the processor's own counter.
        let (went, _) = wait_until(&mut w, had + 1000);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(first));
        assert_eq!(told(&w, 1), [(0x6e0, 1500)]);
        NOW.with(|now| now.set(1500));
        let (went, _) = w.enter(Entry::Interrupt(0xf1), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(w.b.kernel.can_run(second), Ok(true));
        assert_eq!(w.b.kernel.late_by(0), Ok(70));
        let (went, _) = trap(&mut w, Trap::Yield, 0);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(second));
        w.hw.depart(w.b.kernel.mem(), second).unwrap();
        let r = w.hw.registers_mut().copied().unwrap();
        assert_eq!(answer(&r).0, error(Error::TimedOut));

        // It waits again, and the notification goes: the wait ends
        // with an error, which it has when it runs next.
        let (went, _) = trap(&mut w, Trap::Wait, bell);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(first));
        assert_eq!(w.call(cnode, Method::CNodeDelete, &[u64::from(bell)]), 0);
        assert_eq!(w.b.kernel.can_run(second), Ok(true));
        let (went, _) = trap(&mut w, Trap::Yield, 0);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(second));
        w.hw.depart(w.b.kernel.mem(), second).unwrap();
        let r = w.hw.registers_mut().copied().unwrap();
        assert_eq!(answer(&r).0, error(Error::PeerGone));

        // A thread that yields with nobody else ready goes on; one
        // that yields to a thread that is stopped meanwhile too.
        let (went, _) = trap(&mut w, Trap::Yield, 0);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(first));
        assert_eq!(w.method(thread, Method::ThreadSuspend, 0), (Went::Back, 0));
        let (went, r) = trap(&mut w, Trap::Yield, 0);
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(first));
        assert_eq!(answer(&r.unwrap()).0, 0);
        assert_eq!(w.b.kernel.is_idle(0), Ok(false));
        assert_eq!(w.hw.broken(), None);
    }

    /// The started core answers from an interrupt as well: asked
    /// while it is in an entry of its own, it looks at its records,
    /// tells its controller, and since it runs no thread it has
    /// nothing to go back to. The caller's wait then ends.
    #[test]
    fn a_started_core_answers_from_the_interrupt_that_asks_it() {
        use columen_hal::x86_64::SERVE_VECTOR;
        let mut w = runs();
        assert_eq!(w.b.kernel.start_core(1), Ok(()));
        let mut other = Hw::new(
            Wired {
                memory: w.m.memory.clone(),
                roots: Vec::new(),
                pages: Vec::new(),
                msrs: Vec::new(),
                fills: 0,
                refuses: false,
                wires: None,
            },
            &Setup {
                core: 1,
                cores: &[0, 1, 2],
                kernel_root: KERNEL_ROOT,
                mask: w.b.facts.extended.mask,
                fresh: 0x7ffe_0000,
                saved_word: w.b.facts.extended.saved_word(),
                barrier: true,
                units: &[],
                functions: None,
                watches: None,
                interrupts: None,
                once: None,
            },
        )
        .unwrap();
        let seed = w.frame_slot(first::SEED);
        let info = MessageInfo::new(Method::FrameUnmap.raw(), 0, 0).unwrap();
        let (went, _) = w.enter(
            Entry::Call,
            CALL_FROM,
            &[
                (TRAP, Trap::Call.raw()),
                (CAPABILITY, SlotAddr::root(seed).raw()),
                (HEADER, info.raw()),
            ],
            |_| panic!("asked about a trap the kernel knows"),
        );
        let Went::Waiting(pending) = went else {
            panic!("{went:?}")
        };
        assert_eq!(
            call::waited(&mut w.b.kernel, &mut w.hw, 0, 3, pending),
            Ok(Went::Waiting(pending))
        );
        // The interrupt, on the core that was asked.
        assert_eq!(
            call::entered(
                &mut w.b.kernel,
                &mut other,
                1,
                3,
                Entry::Interrupt(SERVE_VECTOR),
                |_, _| panic!()
            ),
            Ok(Went::Idle)
        );
        assert_eq!(other.cpu().msrs, [(columen_hal::apic::msr::END, 0)]);
        assert_eq!(other.broken(), None);
        // It has answered and found nothing to run: it is idle, and
        // the caller's call returns.
        assert_eq!(w.b.kernel.is_idle(1), Ok(true));
        assert_eq!(
            call::waited(&mut w.b.kernel, &mut w.hw, 0, 3, pending),
            Ok(Went::Back)
        );
    }

    /// A thread with a budget that never calls the kernel: the
    /// timer takes the core from it when the budget ends, the next
    /// thread runs, and it is ready again when its period ends.
    /// What the kernel does for an interrupt in between is not taken
    /// from the budget. Time without an end is counted for the core,
    /// and is asked for by its name only.
    #[test]
    fn a_thread_that_never_yields_loses_the_core_when_its_budget_ends() {
        use columen_abi::ObjectType;
        use columen_hal::x86_64::SERVE_VECTOR;
        use columen_kernel::given;
        let mut w = runs();
        let first = w.cell.thread;
        let block = w.cell.from;
        let slots = w.free(2);
        let (thread, sched) = (slots[0], slots[1]);
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        for kind in [
            (ObjectType::Thread, thread),
            (ObjectType::SchedContext, sched),
        ] {
            let made = [u64::from(kind.0.raw()), 0, root(kind.1)];
            assert_eq!(w.call(block, Method::UntypedRetype, &made), 0);
        }
        let configure = |w: &mut Runs, budget: u64, period: u64| {
            let words = [root(sched), budget, period, 0];
            w.call(control, Method::SchedControlConfigure, &words)
        };
        // The first thread's time has no end, and the core counts it.
        let endless = w.b.kernel.endless_on(0).unwrap();
        assert!(endless >= 1);
        // A budget above its period, and time without an end with a
        // period, are refused; time without an end is counted, and
        // not when a budget takes its place.
        assert_eq!(configure(&mut w, 501, 500), error(Error::BadArgument));
        assert_eq!(
            configure(&mut w, columen_abi::ENDLESS, 2000),
            error(Error::BadArgument)
        );
        assert_eq!(configure(&mut w, columen_abi::ENDLESS, 0), 0);
        assert_eq!(w.b.kernel.endless_on(0), Ok(endless + 1));
        assert_eq!(configure(&mut w, 500, 2000), 0);
        assert_eq!(w.b.kernel.endless_on(0), Ok(endless));
        for (method, words) in [
            (Method::ThreadSetSpace, vec![root(space)]),
            (Method::ThreadSetRoot, vec![root(cnode)]),
            (Method::ThreadBindSchedContext, vec![root(sched)]),
        ] {
            assert_eq!(w.call(thread, method, &words), 0);
        }
        let named = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
        let spins = cap(&w.b, thread).unwrap().object;
        let time = cap(&w.b, sched).unwrap().object;
        let on = |w: &Runs| w.b.kernel.thread_on(0).unwrap();
        let last = |w: &Runs| *w.hw.cpu().msrs.last().unwrap();
        let timer = |w: &Runs| {
            let all = &w.hw.cpu().msrs;
            all.iter().rev().find(|m| m.0 == 0x6e0).copied().unwrap().1
        };
        // The first yields at the count 1000: the other runs, and the
        // timer is set for the end of its budget.
        NOW.with(|now| now.set(1000));
        let yields = [(TRAP, Trap::Yield.raw()), (CAPABILITY, 0), (TIMEOUT, 0)];
        assert_eq!(
            w.enter(Entry::Call, CALL_FROM, &yields, |_| panic!()).0,
            Went::Back
        );
        assert_eq!(on(&w), Some(spins));
        assert_eq!(w.b.kernel.armed(0), Ok(Some(1500)));
        assert_eq!(last(&w), (0x6e0, 1500));
        // Another core's interrupt at 1100, which the kernel takes 50
        // counts over: 100 are the thread's, the 50 are nobody's.
        // The timer is not written on the way out: it fires where
        // the budget would have ended, finds 50 left, and is set
        // for those.
        NOW.with(|now| now.set(1100));
        STEP.with(|step| step.set(50));
        let (went, _) = w.enter(Entry::Interrupt(SERVE_VECTOR), ENTRY, &[], |_| panic!());
        STEP.with(|step| step.set(0));
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(spins));
        assert_eq!(w.b.kernel.left_of(time), Ok(Some(400)));
        assert_eq!(w.b.kernel.uncounted(0), Ok(50));
        // What the interrupt cost is counted for the core.
        assert_eq!(w.b.kernel.interrupts_spent(0), Ok(50));
        assert_eq!(w.b.kernel.armed(0), Ok(Some(1500)));
        assert_eq!(last(&w), (0x80b, 0));
        assert_eq!(timer(&w), 1500);
        NOW.with(|now| now.set(1500));
        let (went, _) = w.enter(Entry::Interrupt(0xf1), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(spins));
        assert_eq!(w.b.kernel.left_of(time), Ok(Some(50)));
        assert_eq!(w.b.kernel.uncounted(0), Ok(0));
        assert_eq!(w.b.kernel.armed(0), Ok(Some(1550)));
        assert_eq!(timer(&w), 1550);
        // The timer at that count: the budget is spent, the thread
        // has lost the core to the first, and the timer stands at the
        // end of the period, which began when the thread first ran.
        // The interrupt is answered 7 counts after that count, and
        // the budget was run past its end by as much.
        assert_eq!(w.b.kernel.overrun(0), Ok(0));
        NOW.with(|now| now.set(1557));
        let (went, _) = w.enter(Entry::Interrupt(0xf1), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(w.b.kernel.overrun(0), Ok(7));
        assert_eq!(on(&w), Some(first));
        assert_eq!(w.b.kernel.can_run(spins), Ok(false));
        assert_eq!(w.b.kernel.left_of(time), Ok(Some(0)));
        assert_eq!(w.b.kernel.filled_at(time), Ok(Some(3000)));
        assert_eq!(w.b.kernel.armed(0), Ok(Some(3000)));
        assert_eq!(timer(&w), 3000);
        // A yield meanwhile finds nobody else to run.
        assert_eq!(
            w.enter(Entry::Call, CALL_FROM, &yields, |_| panic!()).0,
            Went::Back
        );
        assert_eq!(on(&w), Some(first));
        // At the end of the period the thread has its budget again
        // and is ready behind the one that runs, whose time has no
        // end: it runs when that one yields.
        NOW.with(|now| now.set(3000));
        let (went, _) = w.enter(Entry::Interrupt(0xf1), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(on(&w), Some(first));
        assert_eq!(w.b.kernel.can_run(spins), Ok(true));
        assert_eq!(w.b.kernel.left_of(time), Ok(Some(500)));
        assert_eq!(w.b.kernel.armed(0), Ok(None));
        NOW.with(|now| now.set(3200));
        assert_eq!(
            w.enter(Entry::Call, CALL_FROM, &yields, |_| panic!()).0,
            Went::Back
        );
        assert_eq!(on(&w), Some(spins));
        assert_eq!(w.b.kernel.armed(0), Ok(Some(3700)));
        assert_eq!(w.b.kernel.filled_at(time), Ok(None));
    }

    /// A waiting thread's time is moved to another core: its
    /// deadline goes with it, the core it left has no count any more,
    /// and the core it came to, which runs a thread of its own, is
    /// interrupted and sets its timer as it goes back to that
    /// thread. The timer's interrupt there ends the wait.
    #[test]
    fn a_core_that_gains_a_deadline_is_told_and_sets_its_timer() {
        use columen_abi::ObjectType;
        use columen_hal::x86_64::SERVE_VECTOR;
        use columen_kernel::given;
        let mut w = runs();
        let first = w.cell.thread;
        let block = w.cell.from;
        let slots = w.free(5);
        let bell = slots[4];
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        let make = |w: &mut Runs, kind: ObjectType, to: u32| {
            let made = [u64::from(kind.raw()), 0, root(to)];
            assert_eq!(w.call(block, Method::UntypedRetype, &made), 0);
        };
        make(&mut w, ObjectType::Notification, bell);
        assert_eq!(w.b.kernel.start_core(1), Ok(()));
        // Two more threads: one with time on core 1, which runs
        // there, and one with time on core 0, which will wait.
        let mut threads = Vec::new();
        for (thread, sched, core) in [(slots[0], slots[1], 1), (slots[2], slots[3], 0)] {
            make(&mut w, ObjectType::Thread, thread);
            make(&mut w, ObjectType::SchedContext, sched);
            for (on, method, words) in [
                (
                    control,
                    Method::SchedControlConfigure,
                    vec![root(sched), columen_abi::ENDLESS, 0, core],
                ),
                (thread, Method::ThreadSetSpace, vec![root(space)]),
                (thread, Method::ThreadSetRoot, vec![root(cnode)]),
                (thread, Method::ThreadBindSchedContext, vec![root(sched)]),
            ] {
                assert_eq!(w.call(on, method, &words), 0);
            }
            let named = SlotName {
                cnode: w.b.root,
                index: thread,
            };
            given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
            threads.push(cap(&w.b, thread).unwrap().object);
        }
        let (runs_there, waits) = (threads[0], threads[1]);
        let mut other = Hw::new(
            Wired {
                memory: w.m.memory.clone(),
                roots: Vec::new(),
                pages: Vec::new(),
                msrs: Vec::new(),
                fills: 0,
                refuses: false,
                wires: None,
            },
            &Setup {
                core: 1,
                cores: &[0, 1, 2],
                kernel_root: KERNEL_ROOT,
                mask: w.b.facts.extended.mask,
                fresh: 0x7ffe_0000,
                saved_word: w.b.facts.extended.saved_word(),
                barrier: true,
                units: &[],
                functions: None,
                watches: None,
                interrupts: None,
                once: None,
            },
        )
        .unwrap();
        w.b.kernel.look_again(1, &mut other).unwrap();
        assert_eq!(w.b.kernel.thread_on(1), Ok(Some(runs_there)));
        let trap = |w: &mut Runs, trap: Trap, slot: u32, deadline: u64| {
            let set = [
                (TRAP, trap.raw()),
                (CAPABILITY, root(slot)),
                (TIMEOUT, deadline),
            ];
            w.enter(Entry::Call, CALL_FROM, &set, |_| panic!()).0
        };
        // The third thread runs on core 0 and waits with a deadline:
        // core 0 keeps it and sets its timer.
        assert_eq!(trap(&mut w, Trap::Yield, 0, 0), Went::Back);
        assert_eq!(w.b.kernel.thread_on(0), Ok(Some(waits)));
        NOW.with(|now| now.set(100));
        assert_eq!(trap(&mut w, Trap::Wait, bell, 9000), Went::Back);
        assert_eq!(w.b.kernel.thread_on(0), Ok(Some(first)));
        assert_eq!(w.b.kernel.armed(0), Ok(Some(9000)));
        assert_eq!(w.hw.cpu().msrs.last(), Some(&(0x6e0, 9000)));
        // The waiting thread's time is moved to core 1 by the first:
        // core 0 has no count any more, and core 1 is interrupted.
        let before = w.hw.cpu().msrs.len();
        let moved = [root(slots[3]), columen_abi::ENDLESS, 0, 1];
        assert_eq!(w.call(control, Method::SchedControlConfigure, &moved), 0);
        let told = w.hw.cpu().msrs[before..].to_vec();
        assert_eq!(told, [(0x6e0, 0), (0x830, 1 << 32 | 0xf0)]);
        assert_eq!(w.b.kernel.armed(0), Ok(None));
        assert_eq!(w.b.kernel.timer_of(1), Ok(Some(9000)));
        assert_eq!(w.b.kernel.armed(1), Ok(None));
        // The interrupt, on the core that was told: it sets its
        // timer, tells its controller and goes back to its thread.
        let enter = |w: &mut Runs, other: &mut Hw, vector: u8| {
            let k = &mut w.b.kernel;
            call::entered(k, other, 1, 3, Entry::Interrupt(vector), |_, _| panic!())
        };
        let before = other.cpu().msrs.len();
        assert_eq!(enter(&mut w, &mut other, SERVE_VECTOR), Ok(Went::Back));
        assert_eq!(other.cpu().msrs[before..], [(0x6e0, 9000), (0x80b, 0)]);
        assert_eq!(w.b.kernel.armed(1), Ok(Some(9000)));
        // Its timer, at the count: the wait ends, and the thread is
        // ready behind the one that runs there.
        NOW.with(|now| now.set(9000));
        let before = other.cpu().msrs.len();
        assert_eq!(enter(&mut w, &mut other, 0xf1), Ok(Went::Back));
        assert_eq!(other.cpu().msrs[before..], [(0x80b, 0)]);
        assert_eq!(w.b.kernel.thread_on(1), Ok(Some(runs_there)));
        assert_eq!(w.b.kernel.can_run(waits), Ok(true));
        assert_eq!(w.b.kernel.armed(1), Ok(None));
        assert_eq!((w.hw.broken(), other.broken()), (None, None));
    }

    /// Three threads and two cores for the traps: the first cell's
    /// thread and a server on core 0, a third thread on core 1 with
    /// a machine of its own; an endpoint, a Reply object, and a
    /// capability to the endpoint with the badge nine.
    struct Pair {
        w: Runs,
        other: Hw,
        threads: [Header; 3],
        /// Slots: the server's thread and SchedContext, the
        /// endpoint, the Reply object, the capability with the
        /// badge.
        slots: [u32; 5],
        lent: Header,
    }

    fn two_cores() -> Pair {
        use columen_abi::{ObjectType, Rights};
        use columen_kernel::given;
        let mut w = runs();
        let client = w.cell.thread;
        let block = w.cell.from;
        let slots = w.free(7);
        let (thread, sched, door, reply, nine) = (slots[0], slots[1], slots[2], slots[3], slots[4]);
        let (third, third_time) = (slots[5], slots[6]);
        for (kind, to) in [
            (ObjectType::Thread, thread),
            (ObjectType::SchedContext, sched),
            (ObjectType::Endpoint, door),
            (ObjectType::Reply, reply),
            (ObjectType::Thread, third),
            (ObjectType::SchedContext, third_time),
        ] {
            let made = [u64::from(kind.raw()), 0, root(to)];
            assert_eq!(w.call(block, Method::UntypedRetype, &made), 0, "{kind:?}");
        }
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        let cnode = w.slot(|c| c.kind == ObjectType::CNode);
        let send = u64::from(Rights::WRITE.raw());
        assert_eq!(w.b.kernel.start_core(1), Ok(()));
        for (t, time, core) in [(thread, sched, 0), (third, third_time, 1)] {
            for (on, method, words) in [
                (
                    control,
                    Method::SchedControlConfigure,
                    vec![root(time), columen_abi::ENDLESS, 0, core],
                ),
                (t, Method::ThreadSetSpace, vec![root(space)]),
                (t, Method::ThreadSetRoot, vec![root(cnode)]),
                (t, Method::ThreadBindSchedContext, vec![root(time)]),
            ] {
                assert_eq!(w.call(on, method, &words), 0, "{method:?}");
            }
            let named = SlotName {
                cnode: w.b.root,
                index: t,
            };
            given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
        }
        let minted = [root(door), u64::from(nine), send, 9];
        assert_eq!(w.call(cnode, Method::CNodeMint, &minted), 0);
        let server = cap(&w.b, thread).unwrap().object;
        let helper = cap(&w.b, third).unwrap().object;
        let lent = w.b.kernel.sched_of(client).unwrap().unwrap();
        let mut other = Hw::new(
            Wired {
                memory: w.m.memory.clone(),
                roots: Vec::new(),
                pages: Vec::new(),
                msrs: Vec::new(),
                fills: 0,
                refuses: false,
                wires: None,
            },
            &Setup {
                core: 1,
                cores: &[0, 1, 2],
                kernel_root: KERNEL_ROOT,
                mask: w.b.facts.extended.mask,
                fresh: 0x7ffe_0000,
                saved_word: w.b.facts.extended.saved_word(),
                barrier: true,
                units: &[],
                functions: None,
                watches: None,
                interrupts: None,
                once: None,
            },
        )
        .unwrap();
        w.b.kernel.look_again(1, &mut other).unwrap();
        assert_eq!(w.b.kernel.thread_on(1), Ok(Some(helper)));
        Pair {
            w,
            other,
            threads: [client, server, helper],
            slots: [thread, sched, door, reply, nine],
            lent,
        }
    }

    /// The order of errors (kernel spec §6.1.2, review finding
    /// C-L-13): a thread's own state is judged first. One with an
    /// address space, a trap page and time but no root CNode names
    /// nothing, and every trap that names a capability answers
    /// `NotConfigured`, whatever its registers hold.
    #[test]
    fn a_trap_of_a_thread_with_no_root_cnode_is_refused_for_that_first() {
        use columen_abi::ObjectType;
        use columen_kernel::given;
        let mut w = runs();
        let block = w.cell.from;
        let slots = w.free(2);
        let (thread, sched) = (slots[0], slots[1]);
        for (kind, to) in [
            (ObjectType::Thread, thread),
            (ObjectType::SchedContext, sched),
        ] {
            let made = [u64::from(kind.raw()), 0, root(to)];
            assert_eq!(w.call(block, Method::UntypedRetype, &made), 0, "{kind:?}");
        }
        let control = (0..1 << 12)
            .find(|i| cap(&w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
            .unwrap();
        let space = w.slot(|c| c.kind == ObjectType::AddressSpace);
        for (on, method, words) in [
            (
                control,
                Method::SchedControlConfigure,
                vec![root(sched), columen_abi::ENDLESS, 0, 0],
            ),
            (thread, Method::ThreadSetSpace, vec![root(space)]),
            (thread, Method::ThreadBindSchedContext, vec![root(sched)]),
        ] {
            assert_eq!(w.call(on, method, &words), 0, "{method:?}");
        }
        let named = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        given::give(&mut w.b.kernel, &mut w.hw, named, 0x20_1234, 0x7f_f000).unwrap();
        let rootless = cap(&w.b, thread).unwrap().object;
        let yields = [(TRAP, Trap::Yield.raw())];
        assert_eq!(
            w.enter(Entry::Call, CALL_FROM, &yields, |_| panic!()).0,
            Went::Back
        );
        assert_eq!(w.b.kernel.thread_on(0), Ok(Some(rootless)));
        assert_eq!(w.b.kernel.thread_root(rootless), Ok(None));
        for trap in [
            Trap::Call,
            Trap::Signal,
            Trap::Send,
            Trap::Recv,
            Trap::ReplyRecv,
        ] {
            // A slot that would be none, a deadline that would be
            // refused: neither is looked at.
            let set = [(TRAP, trap.raw())];
            let (went, left) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            assert_eq!(went, Went::Back, "{trap:?}");
            assert_eq!(
                left.unwrap().general[usize::from(TRAP.raw())],
                u64::from(Error::NotConfigured.raw()),
                "{trap:?}"
            );
        }
    }

    /// Review findings C-L-10 and C-L-11, through the trap code
    /// itself on two cores. A server runs on its caller's time on
    /// core 0. A third thread, on core 1, answers the caller through
    /// the same Reply object and only looks for the next: the answer
    /// takes the time back, the receive is refused. The call is made
    /// all the same: core 1 waits for core 0, which is interrupted
    /// and stops running the server, and only then does the third
    /// thread have its status, the receive's error with `REPLIED`.
    #[test]
    fn an_answer_from_another_core_stops_the_server_before_the_call_returns() {
        use columen_abi::x86_64::SECOND;
        use columen_abi::REPLIED;
        use columen_hal::x86_64::SERVE_VECTOR;
        let Pair {
            mut w,
            mut other,
            threads: [client, server, helper],
            slots: [_, sched, door, reply, nine],
            lent,
        } = two_cores();
        let trap = |w: &mut Runs, trap: Trap, at: (u32, u32), until: u64| {
            let set = [
                (TRAP, trap.raw()),
                (CAPABILITY, root(at.0)),
                (SECOND, root(at.1)),
                (TIMEOUT, until),
                (HEADER, MessageInfo::new(0x77, 0, 0).unwrap().raw()),
            ];
            w.enter(Entry::Call, CALL_FROM, &set, |_| panic!()).0
        };
        // The server waits to receive and its time is taken; the
        // client's call lends it the client's, on core 0.
        assert_eq!(trap(&mut w, Trap::Yield, (0, 0), 0), Went::Back);
        assert_eq!(w.b.kernel.thread_on(0), Ok(Some(server)));
        assert_eq!(
            trap(&mut w, Trap::Recv, (door, reply), u64::MAX),
            Went::Back
        );
        assert_eq!(w.b.kernel.thread_on(0), Ok(Some(client)));
        assert_eq!(w.call(sched, Method::SchedContextUnbind, &[]), 0);
        assert_eq!(trap(&mut w, Trap::Call, (nine, 0), u64::MAX), Went::Back);
        assert_eq!(w.b.kernel.thread_on(0), Ok(Some(server)));
        assert_eq!(w.b.kernel.sched_of(server), Ok(Some(lent)));

        // The third thread, on core 1: the answer, and a receive
        // that only looks and finds nobody.
        let mut r = registers::Registers {
            instruction: CALL_FROM,
            ..Default::default()
        };
        for (which, value) in [
            (TRAP, Trap::ReplyRecv.raw()),
            (CAPABILITY, root(reply)),
            (SECOND, root(door)),
            (TIMEOUT, 0),
            (HEADER, MessageInfo::new(0x78, 0, 0).unwrap().raw()),
        ] {
            r.general[usize::from(which.raw())] = value;
        }
        other.arrive(r);
        let went = {
            let k = &mut w.b.kernel;
            call::entered(k, &mut other, 1, 3, Entry::Call, |_, _| panic!()).unwrap()
        };
        let Went::Waiting(pending) = went else {
            panic!("the call did not wait for core 0: {went:?}");
        };
        // The time is the client's again; core 0 still runs the
        // server, and is told.
        assert_eq!(w.b.kernel.sched_of(client), Ok(Some(lent)));
        assert_eq!(w.b.kernel.sched_of(server), Ok(None));
        assert_eq!(w.b.kernel.thread_on(0), Ok(Some(server)));
        let (went, _) = w.enter(Entry::Interrupt(SERVE_VECTOR), ENTRY, &[], |_| panic!());
        assert_eq!(went, Went::Back);
        assert_eq!(w.b.kernel.thread_on(0), Ok(Some(client)));
        // Core 1's call returns now, and says both things.
        let went = {
            let k = &mut w.b.kernel;
            call::waited(k, &mut other, 1, 3, pending).unwrap()
        };
        assert_eq!(went, Went::Back);
        assert_eq!(w.b.kernel.thread_on(1), Ok(Some(helper)));
        let status = other.registers_mut().unwrap().general[usize::from(TRAP.raw())];
        assert_eq!(status, error(Error::NotReady) | REPLIED);
        assert_eq!((w.hw.broken(), other.broken()), (None, None));
    }

    /// The traps themselves among two cores, in any order (review
    /// finding C-L-11): calls, receives that wait or only look,
    /// answers with a receive, yields, the server's time taken and
    /// given back, a thread stopped and started, time that passes,
    /// and the interrupts by which a core answers another. Nothing
    /// here says what each step must come to; the kernel's own
    /// checks do, which stop the machine on a state they refuse (a
    /// refused call that left a thread for another core to stop,
    /// among them), and a stop fails the walk. What the walk does
    /// check is that it came through the states it is for.
    #[test]
    fn the_traps_among_two_cores_never_stop_the_machine() {
        use columen_abi::x86_64::SECOND;
        use columen_abi::REPLIED;
        use columen_hal::x86_64::SERVE_VECTOR;
        // (records waited for, answers with a refused receive, of
        // those after a wait, traps made, lent time seen)
        // then: answers and calls whose words were checked, and
        // answers that went to the call the walk's own record said
        // the Reply object held.
        let mut seen = [0u64; 8];
        let info = MessageInfo::new(0x79, 2, 0).unwrap().raw();
        for world in 1..=120u64 {
            let Pair {
                mut w,
                mut other,
                threads: [_, server, _],
                slots: [thread, sched, door, reply, nine],
                ..
            } = two_cores();
            let mut state = world.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
            let mut below = |n: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % n
            };
            let mut pending: [Option<call::Pending>; 2] = [None, None];
            // What each thread's last trap was, until its registers
            // have been looked at: a call with its tag, or a receive.
            // Every call that was made, with whether a receive has
            // had it; and the answers that went, by the call's tag.
            let held = cap(&w.b, reply).unwrap().object;
            let mut made: BTreeMap<u64, Option<u64>> = BTreeMap::new();
            let mut calls: BTreeMap<u64, bool> = BTreeMap::new();
            let mut answers: BTreeMap<u64, u64> = BTreeMap::new();
            let mut tags = 0x1000u64;
            // The walk's own record of the call the Reply object
            // holds, from the receive that showed its tag; and the
            // calls an answer went to. The record is behind the
            // kernel while a receive that met a caller has not been
            // looked at, and after a caller's own deadline.
            let mut holding: Option<u64> = None;
            let mut done: Vec<u64> = Vec::new();
            let mut now = 0u64;
            for step in 0..250 {
                let core = below(2) as usize;
                let ctx = format!("world {world} step {step} core {core}");
                now += below(3);
                NOW.with(|n| n.set(now));
                let k = &mut w.b.kernel;
                let hw = if core == 0 { &mut w.hw } else { &mut other };
                // A core that waits for the others does nothing else.
                if let Some(p) = pending[core].take() {
                    match call::waited(k, hw, core as u32, 3, p).expect(&ctx) {
                        Went::Waiting(p) => pending[core] = Some(p),
                        Went::Back | Went::Idle => {
                            let late = hw.registers_mut().is_some_and(|r| {
                                let status = r.general[usize::from(TRAP.raw())];
                                status & REPLIED != 0 && status != REPLIED
                            });
                            seen[2] += u64::from(late);
                        }
                        went => panic!("{ctx}: {went:?}"),
                    }
                    continue;
                }
                let running = k.thread_on(core as u32).expect(&ctx);
                // The thread the core runs goes on with the registers
                // its last trap left it: they are looked at once.
                let mut kept = None;
                if let Some(t) = running {
                    hw.depart(k.mem(), t).expect(&ctx);
                    let had = *hw.registers_mut().expect(&ctx);
                    kept = Some(had);
                    let g = |which: columen_abi::x86_64::Register| {
                        had.general[usize::from(which.raw())]
                    };
                    let words = columen_abi::x86_64::WORDS.map(g);
                    // (A thread stopped before its trap was made has
                    // the instruction of the trap again.)
                    let did = made
                        .remove(&t.at().raw())
                        .filter(|_| had.instruction == CALL_FROM);
                    match (did, g(TRAP)) {
                        // A call that came back: with the answer that
                        // was sent to it, or with none sent.
                        (Some(Some(c)), 0) => {
                            let a = answers.remove(&c);
                            let a = a.unwrap_or_else(|| {
                                panic!("{ctx}: call {c:#x} has an answer nobody sent")
                            });
                            assert_eq!(g(HEADER), info, "{ctx}: the answer's header");
                            assert_eq!(
                                (words[0], words[1]),
                                (a, !a),
                                "{ctx}: the answer to {c:#x}"
                            );
                            seen[5] += 1;
                        }
                        (Some(Some(c)), status) => {
                            assert!(
                                !answers.contains_key(&c),
                                "{ctx}: call {c:#x} was answered and has status {status:#x}"
                            );
                        }
                        // A receive that met a caller: a call that was
                        // made, through the badged capability, and
                        // that no receive has had before. The status
                        // may say that the answer before it reached
                        // nobody.
                        (Some(None), 0 | columen_abi::ANSWER_LOST) => {
                            let c = words[0];
                            assert_eq!((g(CAPABILITY), words[1]), (9, !c), "{ctx}: received");
                            assert_eq!(g(HEADER), info, "{ctx}: the header received");
                            if !done.contains(&c) {
                                holding = Some(c);
                            }
                            let had = calls.get_mut(&c);
                            let had = had.unwrap_or_else(|| {
                                panic!("{ctx}: received {c:#x}, which nobody sent")
                            });
                            assert!(!*had, "{ctx}: call {c:#x} was received twice");
                            *had = true;
                            seen[6] += 1;
                        }
                        _ => {}
                    }
                }
                let roll = below(100);
                let entry = if running.is_none() || roll < 22 {
                    // The interrupt of another core, or the timer's.
                    Entry::Interrupt(if roll % 3 == 0 { 0xf1 } else { SERVE_VECTOR })
                } else {
                    Entry::Call
                };
                // An interrupt finds the thread's registers as they are.
                let mut r = match (entry, kept) {
                    (Entry::Interrupt(_), Some(kept)) => kept,
                    _ => registers::Registers {
                        instruction: CALL_FROM,
                        ..Default::default()
                    },
                };
                if entry == Entry::Call {
                    // Seldom for good: a walk whose threads all wait
                    // for good makes no more traps.
                    let until =
                        [0, 0, 0, now + 2, now + 5, now + 9, now + 9, u64::MAX][below(8) as usize];
                    // Every message has a tag of its own in its words.
                    tags += 1;
                    let tag = tags;
                    let [first, second, ..] = columen_abi::x86_64::WORDS;
                    let mut set = vec![
                        (TIMEOUT, until),
                        (HEADER, MessageInfo::new(0x79, 2, 0).unwrap().raw()),
                        (first, tag),
                        (second, !tag),
                    ];
                    let me = running.expect(&ctx).at().raw();
                    made.remove(&me);
                    let method = |m: Method, on: u32, words: &[u64]| {
                        let mut set = vec![
                            (TRAP, Trap::Call.raw()),
                            (CAPABILITY, root(on)),
                            (
                                HEADER,
                                MessageInfo::new(m.raw(), words.len() as u8, 0)
                                    .unwrap()
                                    .raw(),
                            ),
                        ];
                        for (register, word) in columen_abi::x86_64::WORDS.into_iter().zip(words) {
                            set.push((register, *word));
                        }
                        set
                    };
                    match roll {
                        22..=41 => {
                            made.insert(me, Some(tag));
                            calls.insert(tag, false);
                            set.extend([
                                (TRAP, Trap::Call.raw()),
                                (CAPABILITY, root(nine)),
                                (TIMEOUT, if until == 0 { now + 6 } else { until }),
                            ]);
                        }
                        42..=57 => {
                            made.insert(me, None);
                            set.extend([
                                (TRAP, Trap::Recv.raw()),
                                (CAPABILITY, root(door)),
                                (SECOND, root(reply)),
                            ]);
                        }
                        58..=79 => {
                            made.insert(me, None);
                            set.extend([
                                (TRAP, Trap::ReplyRecv.raw()),
                                (CAPABILITY, root(reply)),
                                (SECOND, root(door)),
                            ]);
                        }
                        80..=84 => set.push((TRAP, Trap::Yield.raw())),
                        85..=90 => set = method(Method::SchedContextUnbind, sched, &[]),
                        91..=94 => {
                            set = method(Method::ThreadBindSchedContext, thread, &[root(sched)]);
                        }
                        95 => set = method(Method::ThreadSuspend, thread, &[]),
                        _ => set = method(Method::ThreadResume, thread, &[]),
                    }
                    for (which, value) in set {
                        r.general[usize::from(which.raw())] = value;
                    }
                    seen[3] += 1;
                }
                if running.is_some() {
                    hw.arrive(r);
                }
                let asked = r.general[usize::from(TRAP.raw())];
                let answering = (entry == Entry::Call && asked == Trap::ReplyRecv.raw())
                    .then(|| k.held_by(held).expect(&ctx))
                    .flatten();
                let went =
                    call::entered(k, hw, core as u32, 3, entry, |_, _| panic!()).expect(&ctx);
                // The Reply object let its caller go in a `ReplyRecv`:
                // the answer went, with this trap's tag, to the call
                // that caller waits in.
                let holds = k.held_by(held).expect(&ctx);
                let let_go = answering.filter(|c| holds != Some(*c));
                let answered = let_go.map(|caller| {
                    let Some(Some(c)) = made.get(&caller.at().raw()) else {
                        panic!("{ctx}: a caller that made no call was answered");
                    };
                    *c
                });
                if let Some(c) = answered {
                    answers.insert(c, tags);
                    done.push(c);
                }
                // The kernel against the walk's own record: an answer
                // goes to the call whose tag the receive showed.
                if entry == Entry::Call && asked == Trap::ReplyRecv.raw() {
                    let me = running.map(|t| t.at().raw());
                    let behind = made
                        .iter()
                        .any(|(t, what)| what.is_none() && Some(*t) != me);
                    match (answered, holding) {
                        (Some(k), Some(h)) if k == h => seen[7] += 1,
                        (Some(k), h) => assert!(
                            behind,
                            "{ctx}: the answer went to call {k:#x}; the Reply object held {h:x?}"
                        ),
                        (None, _) => {}
                    }
                    // Made or not: a trap that was not made leaves
                    // the Reply object holding whom it held.
                    if answering.is_none() || answered.is_some() {
                        holding = None;
                    }
                }
                match went {
                    Went::Waiting(p) => {
                        seen[0] += 1;
                        pending[core] = Some(p);
                    }
                    Went::Back | Went::Idle => {
                        let late = entry == Entry::Call
                            && asked == Trap::ReplyRecv.raw()
                            && hw.registers_mut().is_some_and(|r| {
                                let status = r.general[usize::from(TRAP.raw())];
                                status & REPLIED != 0 && status != REPLIED
                            });
                        seen[1] += u64::from(late);
                    }
                    went => panic!("{ctx}: {went:?}"),
                }
                assert_eq!((w.hw.broken(), other.broken()), (None, None), "{ctx}");
                let time = w.b.kernel.sched_of(server).expect(&ctx);
                let lent = time.is_some_and(|sc| w.b.kernel.lent_of(sc).unwrap().is_some());
                seen[4] += u64::from(lent);
            }
        }
        assert!(seen.iter().all(|n| *n > 0), "{seen:?}");
    }

    #[test]
    fn a_page_unmapped_by_a_call_is_forgotten_before_the_call_answers() {
        let mut w = runs();
        let seed = w.frame_slot(first::SEED);
        let stack = w.frame_slot(first::STACK);
        assert!(reachable(&w.m.memory, w.top)
            .iter()
            .any(|(at, _)| *at == first::SEED));
        let (went, status) = w.method(seed, Method::FrameUnmap, 0);
        assert_eq!((went, status), (Went::Back, 0));
        assert_eq!(w.hw.cpu().pages, [first::SEED]);
        // No core but this one has started, so none was interrupted.
        assert!(w
            .hw
            .cpu()
            .msrs
            .iter()
            .all(|(msr, _)| *msr != columen_hal::x86_64::msr::INTERRUPT_COMMAND));
        let left = reachable(&w.m.memory, w.top);
        assert!(left.iter().all(|(at, _)| *at != first::SEED));
        // Nothing else went, and the core still runs the thread in
        // the same table.
        assert!(left.iter().any(|(at, _)| *at == first::STACK));
        assert_eq!(w.hw.cpu().roots, [w.top]);
        assert_eq!(
            w.b.kernel.running(0).unwrap().thread,
            Some(w.cell.thread.at().raw())
        );
        // There is no second mapping to take away.
        let (went, status) = w.method(seed, Method::FrameUnmap, 0);
        assert_eq!(went, Went::Back);
        assert_ne!(status, 0);
        assert_eq!(w.hw.cpu().pages, [first::SEED]);
        // A frame that is written through cannot be sealed, and is
        // still mapped after the call that asked.
        let (went, status) = w.method(stack, Method::FrameSeal, 0);
        assert_eq!(went, Went::Back);
        assert_ne!(status, 0);
        // The seed's frame, now mapped nowhere, can.
        let (went, status) = w.method(seed, Method::FrameSeal, 0);
        assert_eq!((went, status), (Went::Back, 0));
        let c = cap(&w.b, seed).unwrap();
        assert!(c.object.is_sealed(w.b.kernel.mem()).unwrap());
        // The records were answered for the two cores that have not
        // started. Nobody answers that way for a core that has ever
        // acted: not for this one, and not for another once it has
        // answered for itself.
        assert!(matches!(
            w.b.kernel.serve_for_unstarted(0),
            Err(columen_core::Fault::Corrupt(_))
        ));
        // A core that has not started does nothing, and none starts
        // twice.
        assert_eq!(w.b.kernel.serve_for_unstarted(1), Ok(false));
        assert!(matches!(
            w.b.kernel.serve(1, &mut Loads::default()),
            Err(columen_core::Fault::Corrupt(_))
        ));
        assert!(matches!(
            w.b.kernel.look_again(1, &mut Loads::default()),
            Err(columen_core::Fault::Corrupt(_))
        ));
        assert_eq!(w.b.kernel.serve_for_unstarted(1), Ok(false));
        assert_eq!(w.b.kernel.start_core(1), Ok(()));
        assert!(matches!(
            w.b.kernel.start_core(1),
            Err(columen_core::Fault::Corrupt(_))
        ));
        assert!(matches!(
            w.b.kernel.start_core(0),
            Err(columen_core::Fault::Corrupt(_))
        ));
        assert_eq!(w.b.kernel.serve(1, &mut Loads::default()), Ok(false));
        assert!(matches!(
            w.b.kernel.serve_for_unstarted(1),
            Err(columen_core::Fault::Corrupt(_))
        ));
        assert_eq!(w.b.kernel.serve_for_unstarted(2), Ok(false));
        assert!(w.b.kernel.serve_for_unstarted(3).is_err());
    }

    /// A thread that suspends itself leaves the core: the kernel's
    /// own table is loaded, and since the core finds nothing else to
    /// run its registers are saved in it, with the answer. It goes
    /// on after the call when it is ready and the core is woken.
    #[test]
    fn a_thread_that_suspends_itself_leaves_the_core_and_goes_on_after_the_call() {
        let mut w = runs();
        let thread = w.thread_slot();
        let name = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        let (went, status) = w.method(thread, Method::ThreadSuspend, 0);
        assert_eq!((went, status), (Went::Idle, 0));
        assert_eq!(w.hw.cpu().roots, [w.top, KERNEL_ROOT]);
        assert_eq!(w.b.kernel.running(0).unwrap().thread, None);
        assert_eq!(w.b.kernel.running(0).unwrap().registers, None);
        assert_eq!(w.b.kernel.can_run(w.cell.thread), Ok(false));
        assert_eq!(w.b.kernel.is_idle(0), Ok(true));
        let mut expected = registers::Registers {
            instruction: CALL_FROM,
            ..Default::default()
        };
        expected.general[usize::from(CAPABILITY.raw())] = SlotAddr::root(thread).raw();
        expected.general[usize::from(HEADER.raw())] =
            MessageInfo::new(Method::ThreadSuspend.raw(), 0, 0)
                .unwrap()
                .raw();
        // An idle core holds nobody's registers: they are in the
        // thread, and no longer the machine's.
        assert!(w.hw.registers_mut().is_none());
        assert_eq!(w.b.kernel.save_registers(0, &mut w.hw), Ok(false));
        let area = registers::area(w.b.kernel.mem(), w.cell.thread).unwrap();
        assert_eq!(registers::read(w.b.kernel.mem(), area), Ok(expected));
        // Ready again, it is in the core's queue, and stays there
        // until the core is woken.
        w.b.kernel.resume(name).unwrap();
        assert_eq!(w.b.kernel.running(0).unwrap().thread, None);
        assert_eq!(w.b.kernel.look_again(0, &mut w.hw), Ok(false));
        w.wake();
        assert_eq!(w.hw.cpu().roots, [w.top, KERNEL_ROOT, w.top]);
        let frame = w.hw.depart(w.b.kernel.mem(), w.cell.thread).unwrap();
        assert_eq!(registers::leave(&expected), Ok(frame));
        assert_eq!(w.hw.broken(), None);
    }

    /// A thread whose saved extended registers the processor refuses
    /// does not leave the kernel with another state, until whoever
    /// runs the core has taken the refusal up.
    #[test]
    fn the_core_does_not_leave_for_a_thread_whose_saved_state_was_refused() {
        let mut w = runs();
        let thread = w.thread_slot();
        let name = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        assert_eq!(w.method(thread, Method::ThreadSuspend, 0).0, Went::Idle);
        assert!(w.hw.registers_mut().is_none());
        // The area says something was saved there, and the processor
        // will not take it.
        let body = w.cell.thread.body(w.b.kernel.mem()).unwrap().raw();
        let word = body + 4096 + w.b.facts.extended.saved_word();
        w.hw.cpu_mut().memory.store(word, 1);
        w.hw.cpu_mut().refuses = true;
        w.b.kernel.resume(name).unwrap();
        w.wake();
        for _ in 0..2 {
            assert_eq!(
                w.hw.depart(w.b.kernel.mem(), w.cell.thread),
                Err(Depart::State(w.cell.thread))
            );
        }
        assert_eq!(w.hw.refused(), Some(w.cell.thread));
        assert!(w.hw.depart(w.b.kernel.mem(), w.cell.thread).is_ok());
    }

    /// A thread that was stopped before its call was read has made
    /// no call: nothing is done, the core leaves it, and its
    /// registers are those of a thread about to make the call.
    #[test]
    fn a_call_of_a_thread_that_was_stopped_is_not_made_and_is_made_again_later() {
        let mut w = runs();
        let (seed, thread) = (w.frame_slot(first::SEED), w.thread_slot());
        let name = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        // Somebody else stops it while it is on its way in.
        w.b.kernel.suspend(name).unwrap();
        let before = w.m.memory.words.borrow().clone();
        let info = MessageInfo::new(Method::FrameUnmap.raw(), 0, 0).unwrap();
        let set = [
            (TRAP, Trap::Call.raw()),
            (CAPABILITY, SlotAddr::root(seed).raw()),
            (HEADER, info.raw()),
        ];
        let (went, r) = w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
        assert_eq!(went, Went::Idle);
        let r = r.unwrap();
        assert_eq!(r.instruction, first::TRAP_PAGE);
        assert_eq!(r.general[usize::from(TRAP.raw())], Trap::Call.raw());
        assert_eq!(w.hw.cpu().roots, [w.top, KERNEL_ROOT]);
        assert!(w.hw.cpu().pages.is_empty());
        // Only the core's own notes changed
        let changed: Vec<u64> =
            w.m.memory
                .words
                .borrow()
                .iter()
                .filter(|(at, word)| before.get(*at) != Some(*word))
                .map(|(at, _)| *at)
                .collect();
        // (what it runs and whose registers it holds, and its idle
        // word, in the core's own block), and the thread: where its
        // registers are, which went home when the core found
        // nothing else to run.
        let body = w.cell.thread.body(w.b.kernel.mem()).unwrap().raw();
        let (own, block): (Vec<u64>, Vec<u64>) = changed
            .iter()
            .partition(|at| (body..body + 8192).contains(*at));
        assert!(!own.is_empty() && !block.is_empty(), "{changed:x?}");
        assert!(block[block.len() - 1] - block[0] < 37 * 8, "{changed:x?}");
        assert!(reachable(&w.m.memory, w.top)
            .iter()
            .any(|(at, _)| *at == first::SEED));
        // When it runs again it makes the call, which is then made.
        w.b.kernel.resume(name).unwrap();
        w.wake();
        let frame = w.hw.depart(w.b.kernel.mem(), w.cell.thread).unwrap();
        assert_eq!(frame.rip, first::TRAP_PAGE);
        let (went, status) = w.method(seed, Method::FrameUnmap, 0);
        assert_eq!((went, status), (Went::Back, 0));
        assert_eq!(w.hw.cpu().pages, [first::SEED]);
    }

    /// The registers of a thread that left its core are home before
    /// anybody reads or writes them: a core that found nothing else
    /// to run saved them when it set its idle word, what is read is
    /// what the thread had, and what is written is what the thread
    /// runs with next. (Registers a core still holds for a thread
    /// another core stopped are nobody else's to read: review
    /// finding C-H3d-8, in the test of a thread on a second core.)
    #[test]
    fn registers_of_a_thread_that_left_its_core_are_home_when_they_are_read_or_written() {
        let mut w = runs();
        let thread = w.thread_slot();
        let name = SlotName {
            cnode: w.b.root,
            index: thread,
        };
        assert_eq!(w.method(thread, Method::ThreadSuspend, 0).0, Went::Idle);
        let mut left = registers::Registers {
            instruction: CALL_FROM,
            ..Default::default()
        };
        left.general[usize::from(CAPABILITY.raw())] = SlotAddr::root(thread).raw();
        left.general[usize::from(HEADER.raw())] =
            MessageInfo::new(Method::ThreadSuspend.raw(), 0, 0)
                .unwrap()
                .raw();
        assert!(w.hw.registers_mut().is_none());
        assert_eq!(w.b.kernel.running(0).unwrap().registers, None);
        // Whoever may reads them, as the thread left them.
        let mut got = [0u64; 20];
        w.b.kernel
            .read_registers(&mut real(), name, &mut got)
            .unwrap();
        assert_eq!(got, registers::words(&left));
        // And writes them.
        let mut new = left;
        new.instruction = ENTRY + 0x20;
        new.general[3] = 0x1234_5678;
        first::write_registers(&mut w.b.kernel, &mut real(), name, &new)
            .unwrap()
            .unwrap();
        // The thread goes on with what was written, and nothing the
        // core does later brings the old ones back.
        assert_eq!(w.b.kernel.save_registers(0, &mut w.hw), Ok(false));
        w.b.kernel.resume(name).unwrap();
        w.wake();
        let frame = w.hw.depart(w.b.kernel.mem(), w.cell.thread).unwrap();
        let cleaned = registers::clean(&new).unwrap();
        assert_eq!(registers::leave(&cleaned), Ok(frame));
        assert_eq!(frame.rip, ENTRY + 0x20);
        assert_eq!(frame.rbx, 0x1234_5678);
        assert_eq!(w.hw.broken(), None);
    }
}

/// The processor that boots is the third the firmware lists: the
/// kernel goes on on that core's stack, with that core's tables,
/// starts that core and no other, and tells the root task which it
/// is. One the firmware does not list stops the boot.
#[test]
fn the_core_that_boots_is_found_in_the_firmwares_list() {
    let map = usual_map();
    let mut m = machine(&map, 4);
    m.apic = 2;
    let (booted, log) = run(&mut m);
    let mut b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(log.contains("columen: this is processor 2 of the firmware's list, number 0x2"));
    assert_eq!(b.facts.core, 2);
    let l = Loader {
        memory: m.memory.clone(),
        next: 0,
    };
    let stacks = paging::Stacks::of(2).unwrap();
    assert_eq!(
        (b.facts.stack, b.facts.kept),
        (stacks.call - 16, stacks.call - 8)
    );
    assert_eq!(
        paging::walk(&l, ROOT_TABLE, stacks.call - paging::CALL_PAGES * 0x1000)
            .unwrap()
            .phys,
        b.facts.stack_memory
    );
    // The tables it was told of are the third core's: the first
    // core's page and two more.
    let (segments, _, _) = m.loaded[0];
    assert_eq!(b.facts.page, segments);
    let mut other = machine(&map, 4);
    let (first, _) = run(&mut other);
    assert_eq!(segments, first.unwrap().facts.page + 2 * 0x1000);
    let boots: Vec<bool> = b.told.processors[..4].iter().map(|p| p.boot).collect();
    assert_eq!(boots, [false, false, true, false]);
    // Started: starting it again is refused, and the others are
    // still answered for.
    assert!(b.kernel.start_core(2).is_err());
    for core in [0, 1, 3] {
        assert_eq!(b.kernel.serve_for_unstarted(core), Ok(false));
    }
    assert!(b.kernel.serve_for_unstarted(2).is_err());

    let mut m = machine(&map, 4);
    m.apic = 7;
    let (booted, log) = run(&mut m);
    assert_eq!(booted.err(), Some(Stopped::NotListed(7)), "{log}");
    assert!(log.contains(
        "STOP the processor that boots has the number 0x7, and the firmware does not list it"
    ));
}

/// The pages the image asks for, for what all cores share and for
/// each core: taken from free memory, said to the root task as the
/// cores', out of the kernel proper's reach and nobody else's.
#[test]
fn the_images_state_has_pages_nobody_else_has() {
    let map = usual_map();
    let mut m = machine(&map, 4);
    let (booted, _) = run(&mut m);
    let plain = booted.unwrap();
    assert_eq!((plain.facts.shared, plain.facts.locals), (0, 0));

    let mut m = machine(&map, 4);
    m.state = (3, 2);
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let (shared, locals) = (b.facts.shared, b.facts.locals);
    assert!(shared != 0 && locals != 0 && shared % 0x1000 == 0 && locals % 0x1000 == 0);
    let taken = &b.told.taken[..b.told.taken_count];
    let cores = columen_abi::boot::Why::Cores.raw();
    for (base, pages) in [(shared, 3u64), (locals, 2 * 4)] {
        assert!(
            taken
                .iter()
                .any(|t| (t.base, t.bytes, t.why) == (base, pages * 0x1000, cores)),
            "{base:x} in {taken:x?}"
        );
        let free = free_of(&map);
        assert!(free.holds(base, pages * 0x1000));
        for page in 0..pages {
            let at = columen_core::Phys::new(base + page * 0x1000).unwrap();
            assert!(columen_core::Mem::load(b.kernel.mem(), at).is_err());
        }
        // In no block the root task is given.
        for block in &b.told.memory[..b.told.memory_count] {
            let end = block.base + (1u64 << block.bits);
            assert!(base + pages * 0x1000 <= block.base || end <= base);
        }
    }
    assert!(shared + 3 * 0x1000 <= locals || locals + 8 * 0x1000 <= shared);
    assert_eq!(b.facts.free, plain.facts.free);
}

/// A fixed description table that names a power management timer of
/// 24 bits at `port`, in the long form (`space` 1 is ports, 0 is
/// memory) or, with no long form, in the short one.
fn fixed_table(port: u32, long: Option<u8>) -> Vec<u8> {
    let mut whole = vec![0u8; 276];
    whole[91] = 4;
    match long {
        Some(space) => {
            whole[208] = space;
            whole[209] = 32;
            whole[212..220].copy_from_slice(&u64::from(port).to_le_bytes());
        }
        None => whole[76..80].copy_from_slice(&port.to_le_bytes()),
    }
    table(b"FACP", &whole[36..])
}

/// Where the processor does not say how fast its time counter
/// counts, the kernel measures it against the power management timer
/// the firmware names, by port only, and tells the root task; where
/// the processor says, nothing is measured; where neither, the rate
/// is 0 and the boot says so.
#[test]
fn the_time_counters_rate_is_measured_where_the_processor_does_not_say() {
    let map = usual_map();
    let hz = 4_400_000_123u64;
    let with = |table: Option<Vec<u8>>, power: Option<(u16, u64, u64)>, leaf: bool| {
        let mut m = machine(&map, 2);
        if let Some(table) = table {
            firmware_with(&m.memory, 2, true, &[table]);
        }
        m.power = power;
        if leaf {
            m.time_leaf = Some([2, 250, 24_000_000, 0]);
        }
        let (booted, log) = run(&mut m);
        let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
        (b.facts.time, b.told.time_hz, m.clock_looks.get(), log)
    };
    // Measured: within a part in ten thousand, in two windows.
    for table in [fixed_table(0x608, None), fixed_table(0x608, Some(1))] {
        let (time, told, looks, log) = with(Some(table), Some((0x608, hz, 300)), false);
        let Some((measured, true)) = time else {
            panic!("{time:?}\n{log}")
        };
        assert!(measured.abs_diff(hz) * 10_000 <= hz, "{measured}");
        assert_eq!(told, measured);
        assert!(looks > 300_000 && looks < 340_000, "{looks}");
        assert!(log.contains(&format!(
            "columen: the time counter counts {measured} times a second, measured against the power management timer"
        )));
    }
    // The processor says: that, and no look at any clock.
    let (time, told, looks, log) =
        with(Some(fixed_table(0x608, None)), Some((0x608, hz, 300)), true);
    assert_eq!(
        (time, told, looks),
        (Some((3_000_000_000, false)), 3_000_000_000, 0)
    );
    assert!(log.contains("times a second, the processor says"));
    // Under a hypervisor that says the rate: that, said so, and no
    // look at any clock; the root task is told it like any other.
    let mut m = machine(&map, 2);
    firmware_with(&m.memory, 2, true, &[fixed_table(0x608, None)]);
    m.power = Some((0x608, hz, 300));
    m.hosted_khz = Some(4_400_000);
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert_eq!(
        (b.facts.time, b.told.time_hz, m.clock_looks.get()),
        (Some((4_400_000_000, false)), 4_400_000_000, 0)
    );
    assert!(log.contains(
        "columen: the time counter counts 4400000000 times a second, the hypervisor says"
    ));
    // A timer in memory, or no table: not looked at, no rate.
    for table in [Some(fixed_table(0x608, Some(0))), None] {
        let (time, told, looks, log) = with(table, Some((0x608, hz, 300)), false);
        assert_eq!((time, told, looks), (None, 0, 0), "{log}");
        assert!(log.contains("the firmware names no timer read by port"));
    }
    // The table names a port where nothing counts: the waits end,
    // and there is no rate.
    let (time, told, looks, log) = with(
        Some(fixed_table(0x808, None)),
        Some((0x608, hz, 300)),
        false,
    );
    assert_eq!((time, told), (None, 0), "{log}");
    assert!(looks <= 9 * (u64::from(columen_kernel::TIMER_LOOKS) + 40));
    assert!(log
        .contains("the power management timer at port 0x808 gave no two measurements that agree"));
}

/// The boot processor turns its interrupt controller on once its
/// tables are loaded, and sets aside what another processor begins
/// with: a page below 1 MiB that is in no free memory, and a table
/// below 4 GiB with the kernel's half and that one page.
#[test]
fn the_boot_sets_aside_a_page_and_a_table_for_other_processors_to_begin_with() {
    let map = usual_map();
    let mut m = machine(&map, 3);
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    // The controller: the mode that has registers, set after the
    // tables were loaded, the number compared.
    assert!(log.contains("columen: interrupt controller on, every local vector masked"));
    let both = apic::ENABLED | apic::X2;
    assert_eq!(m.controller[&apic::msr::BASE] & both, both);
    assert_eq!(m.controller[&apic::msr::SPURIOUS], 0x1ff);
    assert!(m.controller_writes.iter().all(|w| w.2 == 1));
    // The nine, and the timer's two: its local vector and no count.
    assert_eq!(m.controller_writes.len(), 11);
    assert_eq!(m.controller[&apic::msr::TIMER], 0x4_00f1);
    assert_eq!(m.controller[&apic::msr::DEADLINE], 0);

    let (page, root) = b.facts.start.unwrap();
    assert!(log.contains(&format!(
        "columen: other processors begin on the page at {page:#x}, with the table at {root:#x}"
    )));
    // The highest free page below 1 MiB of this map: the one below
    // the loader's tables.
    assert_eq!(page, ROOT_TABLE - 0x1000);

    assert!(root % 0x1000 == 0 && root + 4 * 0x1000 <= 1 << 32);
    let l = Loader {
        memory: m.memory.clone(),
        next: 0,
    };
    let found = paging::walk(&l, root, page).unwrap();
    assert_eq!((found.phys, found.bytes), (page, 0x1000));
    assert!(found.run && !found.write && !found.user);
    // Nothing else below, and the kernel's half as the boot core's.
    assert_eq!(paging::walk(&l, root, page - 0x1000), None);
    assert_eq!(paging::walk(&l, root, page + 0x1000), None);
    for i in 1..256 {
        assert_eq!(m.memory.load(root + i * 8), 0);
    }
    for i in 256..512 {
        assert_eq!(
            m.memory.load(root + i * 8),
            m.memory.load(ROOT_TABLE + i * 8)
        );
    }
    // The table's pages were free memory, are said to be taken, and
    // are in nothing the root task is given; the page is in none of
    // its blocks either.
    let tables = columen_abi::boot::Why::Tables.raw();
    let taken = &b.told.taken[..b.told.taken_count];
    assert!(taken
        .iter()
        .any(|t| (t.base, t.bytes, t.why) == (root, 4 * 0x1000, tables)));
    assert!(free_of(&map).holds(root, 4 * 0x1000));
    for block in &b.told.memory[..b.told.memory_count] {
        let end = block.base + (1u64 << block.bits);
        assert!(root + 4 * 0x1000 <= block.base || end <= root);
        assert!(page + 0x1000 <= block.base || end <= page);
    }
    let at = columen_core::Phys::new(root).unwrap();
    assert!(columen_core::Mem::load(b.kernel.mem(), at).is_err());
    // Each core's tables and stacks are where the facts say.
    assert_eq!(b.facts.page_of(0), Some(b.facts.page));
    assert_eq!(b.facts.page_of(2), Some(b.facts.page + 2 * 0x1000));
    assert_eq!(b.facts.stack_memory_of(0), Some(b.facts.stack_memory));
    assert_eq!(
        b.facts.stack_memory_of(1),
        Some(b.facts.stack_memory + paging::STACK_PAGES * 0x1000)
    );

    // With memory above 4 GiB, which everything else is taken from
    // first, the table is still below: a processor that has not yet
    // 64 bits must be able to name it.
    let mut big = usual_map();
    big.push(region(0x1_0000_0000, 0x1000_0000, CONVENTIONAL));
    let mut m = machine(&big, 3);
    m.state = (3, 2);
    let (booted, log) = run(&mut m);
    let high = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let (_, root) = high.facts.start.unwrap();
    assert!(root + 4 * 0x1000 <= 1 << 32, "{root:#x}");
    assert!(high.facts.shared >= 1 << 32 && high.facts.stack_memory >= 1 << 32);

    // With no free page down there this processor runs alone, and
    // says so; the table's pages are not taken.
    let mut high = usual_map();
    high[0] = region(0, 0xa_0000, 2);
    let mut m = machine(&high, 3);
    let (booted, log) = run(&mut m);
    let alone = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert_eq!(alone.facts.start, None);
    assert!(log.contains("columen: no other processor is started: no free page below 1 MiB"));
    assert_eq!(alone.told.taken_count + 1, b.told.taken_count);
    // One processor: nothing to say.
    let mut m = machine(&map, 1);
    let (booted, log) = run(&mut m);
    booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(!log.contains("other processor"));
}

/// A controller that does not go into the mode with registers, or
/// says another number than the processor, stops the boot.
#[test]
fn an_interrupt_controller_that_is_not_as_set_stops_the_boot() {
    let mut m = machine(&usual_map(), 2);
    m.controller_lost = apic::X2;
    let (booted, log) = run(&mut m);
    assert!(matches!(
        booted.map(|_| ()),
        Err(Stopped::Controller(apic::Refused::Mode(_)))
    ));
    assert!(log.contains("columen: STOP the interrupt controller is not as set"));
    assert!(!log.contains("boot ok"));
}

/// The boot core, and a second processor of the same machine as it
/// is when it arrives.
fn two(change: impl FnOnce(&mut Machine)) -> (Booted<Memory>, Machine, Likeness) {
    let map = usual_map();
    let mut m = machine(&map, 3);
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let alike = Likeness::read(&mut m, |m, leaf, subleaf| m.cpuid(leaf, subleaf)).unwrap();
    let mut other = machine(&map, 3);
    other.apic = 1;
    change(&mut other);
    (b, other, alike)
}

fn expect<'a>(b: &Booted<Memory>, alike: &'a Likeness) -> Expect<'a> {
    Expect {
        id: 1,
        segments: b.facts.page_of(1).unwrap(),
        calls: b.facts.calls,
        extended: b.facts.extended,
        alike,
        once: None,
    }
}

/// A processor that arrives does to itself what the boot processor
/// did, its own tables first, and ends as that one is.
#[test]
fn a_processor_that_arrives_is_set_up_as_the_boot_processor_was() {
    let (b, mut ap, alike) = two(|_| {});
    let arrived = others::arrive(&mut ap, &expect(&b, &alike));
    assert_eq!(
        arrived,
        Ok(Arrived {
            ranges_given: false
        })
    );
    // Its own tables, before any register was written.
    assert_eq!(
        ap.loaded,
        [(b.facts.page_of(1).unwrap(), paging::INTERRUPT_TABLE, 0)]
    );
    assert_ne!(b.facts.page_of(1), Some(b.facts.page));
    // The same registers as the boot: control, extended, the ways
    // in with its own page as the base the call entry exchanges,
    // the controller.
    assert_eq!(ap.register_writes, 5 + 8 + 9 + 2);
    assert_eq!((ap.xcr0, ap.supervisor), (0xe7, 0));
    assert_eq!(
        ap.ways_in[&syscall::KERNEL_GS_BASE].0,
        b.facts.page_of(1).unwrap()
    );
    assert_eq!(ap.ways_in[&syscall::LSTAR].0, b.facts.calls.call);
    let both = apic::ENABLED | apic::X2;
    assert_eq!(ap.controller[&apic::msr::BASE] & both, both);
    assert_eq!(ap.flushes, 0);
    assert_eq!(ap.ranges, usual_ranges());
}

/// A processor whose memory type ranges are not the boot
/// processor's (an emulator's reset clears them) gets them, and is
/// then compared again.
#[test]
fn a_processor_that_lost_its_memory_type_ranges_is_given_them_and_goes_on() {
    use columen_hal::alike::msr;
    let (b, mut ap, alike) = two(|ap| {
        for (register, word) in ap.ranges.iter_mut() {
            if *register != msr::REVISION && *register != msr::CAPABILITY {
                *word = 0;
            }
        }
    });
    let arrived = others::arrive(&mut ap, &expect(&b, &alike));
    assert_eq!(arrived, Ok(Arrived { ranges_given: true }));
    assert_eq!(ap.ranges, usual_ranges());
    // The caches were emptied before and after, and the control
    // registers are as the boot processor's again.
    assert_eq!(ap.flushes, 2);
    let (_, plain, _) = two(|_| {});
    let mut plain = plain;
    others::arrive(&mut plain, &expect(&b, &alike)).unwrap();
    assert_eq!(
        (ap.cr0, ap.cr4, ap.efer),
        (plain.cr0, plain.cr4, plain.efer)
    );
}

/// A machine that is slow to read the timer is not one whose timer
/// counts at another rate (review finding C-F-4): four readings of
/// five take a third of a hundredth of the measurement, which is
/// more than two measurements may differ by, and the processor is
/// run all the same, since only a reading that was quick counts.
#[test]
fn a_processor_on_a_machine_slow_to_read_its_timer_is_not_left_out() {
    let hz = 3_000_000_000;
    let rate = core::num::NonZeroU64::new((20u64 << 32).div_ceil(1000)).unwrap();
    let (b, mut ap, alike) = two(|_| {});
    ap.ticks = Some((1000, 20_000, 0));
    ap.stalls.set((5, 100_000, 0));
    let arrived = others::arrive(
        &mut ap,
        &Expect {
            once: Some((rate, hz)),
            ..expect(&b, &alike)
        },
    );
    assert!(arrived.is_ok(), "{arrived:?}");
    // The slow readings were there: most of what was read.
    let (_, _, reads) = ap.stalls.get();
    assert!(reads >= 18, "{reads}");
}

/// A started processor's time counter is set beside the boot
/// processor's by readings made in turn. In step, however long an
/// exchange takes, it is in step; ahead or behind by more than the
/// exchanges took, the step is seen with its direction, and past
/// the bound the processor is left out (review finding C-T-14).
#[test]
fn a_processor_whose_time_counter_is_out_of_step_is_seen_and_left_out() {
    use columen_kernel::others::Apart;
    // The boot processor's counter is `ahead` of the started one's;
    // an exchange takes `to` there and `back` again.
    let run = |ahead: i64, delays: &[(u64, u64)]| {
        let mut apart = Apart::new();
        let mut own = 1_000_000u64;
        for (to, back) in delays {
            let before = own;
            let theirs = (own + to).checked_add_signed(ahead).unwrap();
            own += to + back;
            apart.exchange(before, theirs, own);
            own += 500;
        }
        apart
    };
    assert!(!Apart::new().known());
    assert_eq!(Apart::new().step(), 0);
    assert_eq!(Apart::new().within(), u64::MAX);
    // In step: nothing seen, whatever the delays, and the narrowest
    // exchange says how small a step would have been missed.
    let even = run(0, &[(300, 900), (40, 60), (5000, 20)]);
    assert!(even.known());
    assert_eq!(even.step(), 0);
    assert_eq!(even.within(), 60);
    assert_eq!(even.may_be(), 40);
    assert_eq!(even.in_step(40), Ok(()));
    assert_eq!(even.in_step(39), Err(Left::Unsure(40)));
    // Out of step by less than an exchange takes: not seen, and
    // `within` says so.
    assert_eq!(run(30, &[(40, 60)]).step(), 0);
    assert_eq!(run(-30, &[(40, 60)]).step(), 0);
    // By more: seen, as at least what no delay explains.
    let ahead = run(10_000, &[(300, 900), (40, 60)]);
    assert_eq!(ahead.step(), 10_000 - 60);
    let behind = run(-10_000, &[(300, 900), (40, 60)]);
    assert_eq!(behind.step(), -(10_000 - 40));
    // Seen and within the bound, it runs only if all the exchanges
    // allow is within the bound too.
    assert_eq!(ahead.may_be(), 10_000 + 40);
    assert_eq!(ahead.in_step(10_040), Ok(()));
    assert_eq!(ahead.in_step(10_039), Err(Left::Unsure(10_040)));
    assert_eq!(ahead.in_step(9_939), Err(Left::Counter(9_940)));
    assert_eq!(behind.in_step(9_959), Err(Left::Counter(-9_960)));
    // Exchanges too slow to tell do not pass for being in step: a
    // step of 3,000 under answers that took 5,000 is not seen, and
    // the processor is not taken on a bound of 4,000 (review
    // finding C-T-16). Nor is one that was never answered.
    let slow = run(3_000, &[(5_000, 5_000), (6_000, 5_000)]);
    assert_eq!(slow.step(), 0);
    assert_eq!(slow.in_step(4_000), Err(Left::Unsure(8_000)));
    assert_eq!(slow.in_step(8_000), Ok(()));
    assert_eq!(
        Apart::new().in_step(u64::MAX - 1),
        Err(Left::Unsure(u64::MAX))
    );
    assert_eq!(Left::Unsure(1).code(), columen_abi::boot::left::UNLIKE);
    // Exchanges go on until they place the difference within half
    // the bound or show a step past it; what they allow only
    // narrows.
    assert!(!Apart::new().enough(u64::MAX));
    assert_eq!(slow.made(), 2);
    assert!(!slow.enough(4_000));
    assert!(slow.enough(20_000));
    let narrowed = run(3_000, &[(5_000, 5_000), (900, 5_000), (5_000, 900)]);
    assert_eq!(narrowed.within(), 1_800);
    assert!(narrowed.enough(4_000));
    assert_eq!(narrowed.in_step(4_000), Ok(()));
    assert!(ahead.enough(5_000) && ahead.in_step(5_000).is_err());
    assert_eq!(Left::Counter(1).code(), columen_abi::boot::left::UNLIKE);
    // A counter written between two exchanges: each alone allows
    // being in step with a wide delay, together they do not.
    let mut jumped = Apart::new();
    jumped.exchange(1_000, 1_050, 1_100);
    jumped.exchange(2_000, 9_050, 2_100);
    assert_eq!(jumped.step(), 6_950 - 50);
    assert!(jumped.in_step(1_000).is_err());
}

/// Whether the fences order is asked of a processor on which that
/// is a setting, and only of such a one: its register is written
/// where the processor does not say they do, and read back; where
/// the write does not hold, or the processor refuses the register,
/// the counter is read another way (review finding C-T-15).
#[test]
fn the_fences_are_made_to_order_where_that_is_a_setting() {
    use columen_kernel::{fence, Fence, DE_CFG_LFENCE};
    use std::cell::Cell;
    let name = |name: &[u8; 12]| {
        let word = |at: usize| u32::from_le_bytes(name[at..at + 4].try_into().unwrap());
        [0xd, word(0), word(8), word(4)]
    };
    /// What the register does when asked.
    #[derive(Clone, Copy, PartialEq)]
    enum Register {
        /// It takes the bit.
        Holds,
        /// It takes the write and keeps what it held.
        Keeps,
        /// It has the bit already.
        Has,
        /// The processor refuses the read.
        NoRead,
        /// The processor refuses the write.
        NoWrite,
    }
    use Register::{Has, Holds, Keeps, NoRead, NoWrite};
    // (vendor, the leaf's word, the register) and what was made of
    // it, with the reads and the writes that were tried.
    let run = |vendor: &[u8; 12], says: Option<u32>, how: Register| {
        let register = Cell::new(if how == Has { 0x42u64 } else { 0x40 });
        let reads = Cell::new(0u32);
        let writes = Cell::new(Vec::new());
        let made = fence(
            |leaf, _| match leaf {
                0 => name(vendor),
                // Under a hypervisor: that changes nothing.
                1 => [0x0080_0f00, 0, 1 << 31, 0],
                0x8000_0000 => [
                    if says.is_some() {
                        0x8000_0021
                    } else {
                        0x8000_0008
                    },
                    0,
                    0,
                    0,
                ],
                0x8000_0021 => [says.unwrap_or(u32::MAX), 0, 0, 0],
                _ => [0; 4],
            },
            || {
                reads.set(reads.get() + 1);
                (how != NoRead).then(|| register.get())
            },
            |value| {
                let mut all = writes.take();
                all.push(value);
                writes.set(all);
                if how == Holds {
                    register.set(value);
                }
                how != NoWrite
            },
        );
        (made, reads.get(), writes.take())
    };
    // Intel's: its maker says so, and nothing is read or written,
    // whatever the leaf would say.
    assert_eq!(
        run(b"GenuineIntel", None, NoRead),
        (Fence::Always, 0, vec![])
    );
    assert_eq!(
        run(b"GenuineIntel", Some(0), Holds),
        (Fence::Always, 0, vec![])
    );
    // A maker the kernel does not know: the other way, and nothing
    // asked, though the processor would say so and hold it.
    for vendor in [
        b"CentaurHauls",
        b"  Shanghai  ",
        b"\0\0\0\0\0\0\0\0\0\0\0\0",
    ] {
        assert_eq!(run(vendor, Some(1 << 2), Holds), (Fence::Other, 0, vec![]));
    }
    for vendor in [b"AuthenticAMD", b"HygonGenuine"] {
        // It says so: nothing is asked of the register.
        assert_eq!(run(vendor, Some(1 << 2), NoRead), (Fence::Says, 0, vec![]));
        // It does not, by the leaf or for want of the leaf: the bit
        // is written beside what the register held, and read back.
        let set = vec![0x40 | DE_CFG_LFENCE];
        assert_eq!(
            run(vendor, Some(!(1 << 2)), Holds),
            (Fence::Set, 2, set.clone())
        );
        assert_eq!(run(vendor, None, Holds), (Fence::Set, 2, set.clone()));
        // The bit is there already: nothing is written.
        assert_eq!(run(vendor, None, Has), (Fence::Set, 1, vec![]));
        // The write does not hold.
        assert_eq!(run(vendor, Some(0), Keeps), (Fence::Other, 2, set.clone()));
        // The processor refuses the read (it has no such register,
        // or a hypervisor does not give it): nothing is written.
        assert_eq!(run(vendor, None, NoRead), (Fence::Other, 1, vec![]));
        // It refuses the write: that is tried once and not read
        // back.
        assert_eq!(run(vendor, None, NoWrite), (Fence::Other, 1, set.clone()));
    }
}

/// A machine every reading of which is slow is measured over a tenth
/// of a second and no longer: the wait that would make the readings
/// an eighth of the tolerance is five times that here (review
/// finding C-T-13).
#[test]
fn a_measurement_of_a_timer_waits_a_tenth_of_a_second_at_most() {
    let hz = 3_000_000_000;
    let rate = core::num::NonZeroU64::new((20u64 << 32).div_ceil(1000)).unwrap();
    let (b, mut ap, alike) = two(|_| {});
    ap.ticks = Some((100_000, 20_000, 0));
    let from = ap.ticked.get();
    let arrived = others::arrive(
        &mut ap,
        &Expect {
            once: Some((rate, hz)),
            ..expect(&b, &alike)
        },
    );
    assert!(arrived.is_ok(), "{arrived:?}");
    let took = ap.ticked.get() - from;
    assert!(took >= hz / columen_kernel::ONCE_MOST, "{took}");
    assert!(took < hz / columen_kernel::ONCE_MOST * 3 / 2, "{took}");
}

/// Where the cores' timers count down, a processor that arrives
/// measures its own against the boot processor's rate: alike, it is
/// set as the boot processor's is, though it has the other kind of
/// timer itself; at another rate it is left out, since one rate
/// sets them all. And a processor without the other kind is left
/// out where the boot processor uses that.
#[test]
fn a_processor_whose_timer_counts_at_another_rate_is_left_out() {
    let hz = 3_000_000_000;
    let rate = core::num::NonZeroU64::new((20u64 << 32).div_ceil(1000)).unwrap();
    let arrive = |ticks: (u64, u64, u64), lacks: bool| {
        let (b, mut ap, alike) = two(|_| {});
        ap.ticks = Some(ticks);
        if lacks {
            ap.lacks = Some((1, 2, 1 << 24));
        }
        let before = ap.controller_writes.len();
        let arrived = others::arrive(
            &mut ap,
            &Expect {
                once: Some((rate, hz)),
                ..expect(&b, &alike)
            },
        );
        let wrote: Vec<(u32, u64)> = ap.controller_writes[before..]
            .iter()
            .filter(|w| [apic::msr::TIMER, apic::msr::DEADLINE].contains(&w.0))
            .map(|w| (w.0, w.1))
            .collect();
        (arrived.map(|_| ()), wrote)
    };
    let vector = u64::from(columen_hal::x86_64::TIMER_VECTOR);
    let masked = (apic::msr::TIMER, apic::MASKED);
    for lacks in [true, false] {
        let (arrived, wrote) = arrive((1000, 20_000, 0), lacks);
        assert_eq!(arrived, Ok(()));
        // Masked for the measurement, then at the vector, once: no
        // deadline mode, no deadline.
        assert_eq!(
            wrote,
            [
                masked,
                (apic::msr::TIMER, vector | apic::MASKED),
                (apic::msr::TIMER, vector)
            ]
        );
    }
    // One part in five hundred faster, in every measurement.
    let (arrived, wrote) = arrive((1000, 20_040, 0), true);
    assert!(
        matches!(arrived, Err(Left::Timer(rate)) if rate != 0),
        "{arrived:?}"
    );
    assert_eq!(wrote, [masked, (apic::msr::TIMER, vector | apic::MASKED)]);
    // The boot processor's timer is set by a count, and this one
    // has no such timer.
    let (b, mut ap, alike) = two(|ap| ap.lacks = Some((1, 2, 1 << 24)));
    let left = others::arrive(&mut ap, &expect(&b, &alike)).unwrap_err();
    assert!(matches!(left, Left::Features(_)), "{left:?}");
}

/// What cannot be made alike leaves the processor out, with nothing
/// written that was to make it alike: other microcode, another
/// count of ranges, a feature it lacks, another number at its
/// controller, registers it cannot turn on.
#[test]
fn a_processor_that_is_not_like_the_boot_processor_is_left_out() {
    use columen_hal::alike::msr;
    let left = |change: fn(&mut Machine)| {
        let (b, mut ap, alike) = two(change);
        let left = others::arrive(&mut ap, &expect(&b, &alike)).unwrap_err();
        (left, ap)
    };
    let (why, ap) = left(|ap| {
        ap.ranges.insert(msr::REVISION, 0x0b40_4000);
        // Its ranges differ too: they are not written.
        ap.ranges.insert(msr::DEFAULT, 0);
    });
    assert_eq!(
        why,
        Left::Unlike(Unlike {
            register: msr::REVISION,
            boot: 0x0b40_4023,
            own: 0x0b40_4000
        })
    );
    assert_eq!((ap.flushes, ap.ranges[&msr::DEFAULT]), (0, 0));
    // Nothing after the comparison was done: no way in, no
    // controller.
    assert!(ap.ways_in.is_empty() && ap.controller_writes.is_empty());
    // It has its tables, so a fault would have been said.
    assert_eq!(ap.loaded.len(), 1);

    let (why, ap) = left(|ap| {
        ap.ranges.insert(msr::CAPABILITY, 1 << 10 | 1 << 8 | 3);
        ap.ranges.insert(msr::VARIABLE + 4, 0);
        ap.ranges.insert(msr::VARIABLE + 5, 0);
    });
    assert!(matches!(why, Left::Unlike(u) if u.register == msr::CAPABILITY));
    assert_eq!(ap.flushes, 0);

    // The page attribute table is looked at with the control
    // registers, as on the boot processor.
    let (why, _) = left(|ap| ap.pat = 0x0007_0406_0007_0400);
    assert!(matches!(why, Left::Control(_)), "{why:?}");

    let (why, ap) = left(|ap| ap.lacks = Some((7, 1, 1 << 7)));
    assert!(matches!(why, Left::Features(missing) if missing.iter().eq([Feature::Smep])));
    assert_eq!(ap.register_writes, 0);

    let (why, _) = left(|ap| ap.apic = 2);
    assert_eq!(
        why,
        Left::Controller(apic::Refused::Number { said: 1, read: 2 })
    );

    let (why, _) = left(|ap| ap.xcr0_lost = 1 << 2);
    assert!(
        matches!(why, Left::Extended(_) | Left::OtherRegisters(_)),
        "{why:?}"
    );
    let (why, _) = left(|ap| ap.way_in_stuck = Some(syscall::LSTAR));
    assert!(matches!(why, Left::Calls(_)));
}

/// Ranges that do not take what they are given: compared again, the
/// processor still differs and is left out.
#[test]
fn ranges_that_do_not_take_leave_the_processor_out() {
    use columen_hal::alike::msr;
    struct Deaf(Machine);
    impl Registers for Deaf {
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
            if number != msr::VARIABLE + 2 {
                self.0.set_msr(number, value);
            }
        }
    }
    impl Extended for Deaf {
        fn extended(&self) -> u64 {
            self.0.extended()
        }
        fn set_extended(&mut self, mask: u64) {
            self.0.set_extended(mask);
        }
    }
    impl Platform for Deaf {
        type Words = Memory;
        fn words(&self) -> Memory {
            self.0.words()
        }
        type Raw = Wires;
        fn devices(&mut self) -> Wires {
            self.0.devices()
        }
        fn without_iommu(&self) -> bool {
            self.0.without_iommu()
        }
        fn old_controllers(&mut self) -> [u8; 2] {
            self.0.old_controllers()
        }
        fn interrupts_on(&self) -> bool {
            self.0.interrupts_on()
        }
        fn opened_pins(&self) -> Option<u8> {
            self.0.opened_pins()
        }
        fn direct(&self) -> u64 {
            self.0.direct()
        }
        fn through_window(&self, at: u64) -> u64 {
            self.0.through_window(at)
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
        fn flush_caches(&mut self) {
            self.0.flush_caches();
        }
    }
    let (b, mut ap, alike) = two(|ap| {
        ap.ranges.insert(msr::VARIABLE + 2, 0);
    });
    ap.apic = 1;
    let mut ap = Deaf(ap);
    assert_eq!(
        others::arrive(&mut ap, &expect(&b, &alike)),
        Err(Left::NotGiven(Unlike {
            register: msr::VARIABLE + 2,
            boot: 0x8000_0000,
            own: 0
        }))
    );
    assert_eq!(ap.0.flushes, 2);
    assert!(ap.0.ways_in.is_empty());
}

/// The page a processor begins on is written whole, and only it;
/// afterwards it halts whoever begins there.
#[test]
fn the_start_page_is_written_whole_and_left_quiet() {
    use columen_hal::start::{self, Start};
    let memory = Memory::default();
    let code: Vec<u8> = (0..0x140u32).map(|n| n as u8 | 1).collect();
    let begin = Start {
        page: 0x9_f000,
        root: 0x7ffe_0000,
        stack: paging::Stacks::of(1).unwrap().enter(),
        entry: paging::IMAGE + 0x4000,
        argument: paging::DIRECT + 0x1234_5000,
    };
    let mut words = memory.clone();
    assert_eq!(others::write_start(&mut words, &code, &begin), Ok(()));
    let stores = memory.stores.borrow().clone();
    assert_eq!(stores.len(), 512);
    assert!(stores
        .iter()
        .enumerate()
        .all(|(n, at)| *at == begin.page + n as u64 * 8));
    for at in (0..0x1000).step_by(8) {
        assert_eq!(
            memory.load(begin.page + at),
            begin.word(&code, at),
            "{at:#x}"
        );
    }
    assert_eq!(
        memory.load(begin.page + start::at::ARGUMENT),
        begin.argument
    );
    assert_eq!(memory.load(begin.page + start::at::ONCE), 0);
    // What cannot be begun with writes nothing.
    let bad = Start {
        root: 1 << 32,
        ..begin
    };
    assert_eq!(
        others::write_start(&mut words, &code, &bad),
        Err(start::Refused::Root(1 << 32))
    );
    assert_eq!(memory.stores.borrow().len(), 512);
    // Quiet: every word of the page, the table's with them.
    others::quiet(&mut words, begin.page);
    assert_eq!(memory.stores.borrow().len(), 1024);
    for at in (0..0x1000).step_by(8) {
        assert_eq!(memory.load(begin.page + at), start::QUIET);
    }
    for page in [0, 0x9_f800, 1 << 20, 0x7ffe_0000] {
        others::quiet(&mut words, page);
    }
    assert_eq!(memory.stores.borrow().len(), 1024);
}

/// Memory the processor has no address bits for is refused before
/// anything is built on it: an entry that names it would be a fault
/// at its first use, on a processor and not in the translator. A
/// processor that does not say its width is not guessed at.
#[test]
fn memory_above_the_processors_address_bits_stops_the_boot() {
    let mut map = usual_map();
    map.push(region(1 << 36, 0x20_0000, CONVENTIONAL));
    let mut m = machine(&map, 2);
    let (booted, log) = run(&mut m);
    assert!(
        matches!(
            booted,
            Err(Stopped::Map(columen_hal::memory::Error::BadRegion))
        ),
        "{log}"
    );
    assert!(
        log.contains("and the processor has 36 address bits"),
        "{log}"
    );
    // One with more boots with it.
    let mut m = machine(&map, 2);
    m.width = 0x3028;
    let (booted, log) = run(&mut m);
    assert!(booted.is_ok(), "{log}");
    // One that says nothing, or what cannot be, with the usual
    // memory: stopped before the memory map is believed.
    for width in [0, 0x3020, 0x3035] {
        let mut m = machine(&usual_map(), 2);
        m.width = width;
        let (booted, log) = run(&mut m);
        assert!(matches!(booted, Err(Stopped::Width)), "{log}");
        assert!(log.contains("does not say how many address bits"), "{log}");
    }
}

/// A line of the kernel's goes out whole only if it fits what a core
/// keeps before it sends (`uart::LINE`); a longer one is cut, and
/// the next core's line may come between its pieces. Every line the
/// kernel and its image can say is measured here at its longest: a
/// number as twenty digits, one in hexadecimal as eighteen letters.
/// A line that takes anything else takes a name of a few letters or
/// a reason, each counted as a number is.
#[test]
fn every_line_the_kernel_says_fits_what_is_sent_whole() {
    let dir = env!("CARGO_MANIFEST_DIR");
    let mut lines = 0;
    for file in [
        "src/lib.rs",
        "src/trap.rs",
        "../image/kernel-x86_64/src/main.rs",
    ] {
        let source = std::fs::read_to_string(format!("{dir}/{file}")).unwrap();
        for (at, _) in source.match_indices("\"columen: ") {
            let text = &source[at + 1..];
            let mut longest = 0usize;
            let mut letters = text.chars();
            loop {
                match letters.next().unwrap() {
                    '"' => break,
                    '\\' => {
                        letters.next();
                        longest += 1;
                    }
                    '{' => {
                        let inside: String = letters.by_ref().take_while(|c| *c != '}').collect();
                        longest += match inside.as_str() {
                            "{" => 1,
                            x if x.ends_with('x') || x.ends_with("x?") => 18,
                            _ => 20,
                        };
                    }
                    _ => longest += 1,
                }
            }
            lines += 1;
            let shown: String = text.chars().take(60).collect();
            assert!(
                longest + 2 <= columen_hal::uart::LINE,
                "{file}: {longest} bytes at the longest: {shown}"
            );
        }
    }
    // The lines are where this looks for them.
    assert!(lines > 100, "{lines}");
}

const IOMMU_ECAM: u64 = 0xe000_0000;
const IOMMU_UNIT: u64 = 0xfeb8_0000;

/// One block of the IVRS: a unit with its registers at `base`, its
/// own function `function`, standing before the functions from
/// `first` to `last`.
fn ivhd(base: u64, function: u16, (first, last): (u16, u16)) -> Vec<u8> {
    let mut b = vec![0u8; 24];
    b[0] = 0x10;
    b[2..4].copy_from_slice(&32u16.to_le_bytes());
    b[4..6].copy_from_slice(&function.to_le_bytes());
    b[6..8].copy_from_slice(&0x40u16.to_le_bytes());
    b[8..16].copy_from_slice(&base.to_le_bytes());
    for (kind, device) in [(3u8, first), (4, last)] {
        b.push(kind);
        b.extend_from_slice(&device.to_le_bytes());
        b.push(0);
    }
    b
}

/// A machine with configuration space for bus 0, the IOMMUs of
/// `blocks`, and four functions: a host bridge and the first unit's
/// own function in one device, and two devices of one function.
fn machine_with_iommus(blocks: &[Vec<u8>]) -> Machine {
    let mut m = machine(&usual_map(), 2);
    let mut mcfg = vec![0u8; 8];
    mcfg.extend_from_slice(&IOMMU_ECAM.to_le_bytes());
    mcfg.extend_from_slice(&[0; 8]);
    let mut ivrs = vec![0u8; 12];
    for block in blocks {
        ivrs.extend_from_slice(block);
    }
    let mut tables = vec![table(b"MCFG", &mcfg)];
    if !blocks.is_empty() {
        tables.push(table(b"IVRS", &ivrs));
    }
    firmware_with(&m.memory, 2, true, &tables);
    let at = |number: u64| IOMMU_ECAM + (number << 12);
    m.wires.function(at(0x00), 0x0003, 0x0600, 0x80);
    m.wires.function(at(0x02), 0x0000, 0x0806, 0x80);
    m.wires.function(at(0x08), 0x0003, 0x0200, 0x00);
    m.wires.function(at(0x10), 0x0003, 0x0100, 0x00);
    m.without_iommu = false;
    m
}

fn one_iommu() -> Machine {
    machine_with_iommus(&[ivhd(IOMMU_UNIT, 2, (0, 0xffff))])
}

/// The boot switches the machine's IOMMU on with every device
/// blocked, in the order that leaves no device a time to write in
/// (design H5-1): every function is looked at and none may start a
/// transfer; only then the unit the firmware left on goes off; its
/// whole table is written before its registers are; its control
/// register is the last of them; it answers one wait; and nothing is
/// written to configuration space.
#[test]
fn the_iommu_is_on_with_every_device_blocked_before_anything_is_handed_out() {
    let mut m = one_iommu();
    // The firmware left it on, with a table of its own.
    {
        let mut model = m.wires.model.borrow_mut();
        model.registers.insert(IOMMU_UNIT + UNIT_CONTROL, 0x1001);
        model.registers.insert(IOMMU_UNIT, 0x7fff_0000 | 0x1ff);
        // It takes a while to stop reading the firmware's commands.
        model.winds = 1000;
        // And the firmware left three events unread.
        model.registers.insert(IOMMU_UNIT + 0x2010, 0x20);
        model.registers.insert(IOMMU_UNIT + 0x2018, 0x50);
        // And a range of memory every device may reach as it is.
        model.registers.insert(IOMMU_UNIT + 0x20, 0xc000_0003);
        model.registers.insert(IOMMU_UNIT + 0x28, 0xcfff_f000);
    }
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    // The range is gone (review finding C-H5-23).
    {
        let model = m.wires.model.borrow();
        assert_eq!(model.registers.get(&(IOMMU_UNIT + 0x20)), Some(&0));
        assert_eq!(model.registers.get(&(IOMMU_UNIT + 0x28)), Some(&0));
    }
    assert!(
        log.contains("columen: 1 iommus on, every device blocked; 1 were on and went off first; answered at look 1"),
        "{log}"
    );
    assert!(
        log.contains("columen: 3 functions behind them, none may start transfers, in 3 groups"),
        "{log}"
    );
    assert!(!log.contains("NO IOMMU"));
    assert!(
        log.contains(&format!(
            "columen: the firmware left events unread in the iommu at {IOMMU_UNIT:#x}: head 0x20, tail 0x50"
        )),
        "{log}"
    );
    let started = b.facts.started.unwrap();
    assert_eq!(started.unread, Some((IOMMU_UNIT, 0x20, 0x50)));
    let units: Vec<_> = started.units().collect();
    assert_eq!(units.len(), 1);
    let unit = units[0];
    assert_eq!(unit.registers, IOMMU_UNIT);
    assert!(
        log.contains(&format!(
            "columen: an iommu's registers are at {IOMMU_UNIT:#x}, its table at {:#x}",
            unit.table
        )),
        "{log}"
    );
    assert_eq!(unit.events, unit.commands + 0x2000);
    assert_eq!(unit.seen & !0xfff, unit.answer);
    assert!(unit.events + 0x1000 <= unit.table + columen_kernel::iommu::UNIT_MEMORY);
    // What the unit reads is out of the kernel proper's reach: a
    // fault there cannot write an entry that lets a device through.
    for at in [
        unit.table,
        unit.table + columen_hal::amdvi::TABLE_BYTES - 8,
        unit.commands,
        unit.commands + 0xff8,
        unit.answer,
        // What the unit writes, and what is counted of it.
        unit.events,
        unit.events + 0xff8,
        unit.seen,
        unit.seen + 24,
    ] {
        let at = columen_core::Phys::new(at).unwrap();
        assert!(columen_core::Mem::load(b.kernel.mem(), at).is_err());
        let mut mem = b.kernel.mem().clone();
        assert!(columen_core::Mem::store(&mut mem, at, 0).is_err());
    }
    assert_eq!(
        (started.were_on, started.functions, started.groups),
        (1, 3, 3)
    );

    let made = m.wires.model.borrow().made.clone();
    let unit_writes: Vec<(usize, u64, u64, usize)> = made
        .iter()
        .enumerate()
        .filter(|(_, a)| a.0 == 'w' && a.2 == 8)
        .map(|(i, a)| (i, a.1 - IOMMU_UNIT, a.3, a.4))
        .collect();
    // Each function's command register was read before the unit was
    // touched at all, its own function's aside.
    let first = unit_writes[0].0;
    for number in [0x00u64, 0x08, 0x10] {
        let command = IOMMU_ECAM + (number << 12) + 4;
        assert!(
            made[..first]
                .iter()
                .any(|a| (a.0, a.1, a.2, a.3) == ('r', command, 2, 3)),
            "{number:#x}"
        );
    }
    // Before it, nothing of the unit but reads of its control
    // register and of where its events stand.
    assert!(!made[..first].iter().any(|a| a.1 >= IOMMU_UNIT
        && a.1 < IOMMU_UNIT + 0x8_0000
        && ![0x18, 0x2010, 0x2018].contains(&(a.1 - IOMMU_UNIT))));
    // Off, the whole table, the registers, on, one wait.
    let offsets: Vec<(u64, u64)> = unit_writes.iter().map(|w| (w.1, w.2)).collect();
    let wait = columen_hal::amdvi::completion_wait(unit.answer, 1).unwrap();
    assert_eq!(
        offsets,
        [
            (0x18, 0),
            // Its log, empty and with no mark of the firmware's.
            (0x10, unit.events | 8 << 56),
            (0x2010, 0),
            (0x2018, 0),
            (0x2020, 3),
            (0x00, unit.table | 0x1ff),
            (0x08, unit.commands | 8 << 56),
            (0x2000, 0),
            (0x2008, 0),
            (0x20, 0),
            (0x28, 0),
            (0x18, 0x1005),
            (0x2008, 16),
            (0x2008, 32),
            // The three functions' interrupts are looked up: for each
            // its entry and its table read again, then one wait.
            (0x2008, 48),
            (0x2008, 64),
            (0x2008, 80),
            (0x2008, 96),
            (0x2008, 112),
            (0x2008, 128),
            (0x2008, 144),
        ]
    );
    for (n, number) in [0x00u64, 0x08, 0x10].into_iter().enumerate() {
        let at = unit.commands + 32 + 32 * n as u64;
        assert_eq!(m.memory.load(at), 2 << 60 | number, "{number:#x}");
        assert_eq!(m.memory.load(at + 16), 5 << 60 | number, "{number:#x}");
    }
    assert_eq!(m.memory.load(unit.commands + 128), wait[0]);
    assert_eq!(m.memory.load(unit.commands + 136), 1);
    assert!(unit_writes[1].3 - unit_writes[0].3 > 65536 * 4);
    // It was waited for until it had stopped, before its table's
    // address was changed.
    let waited = made[unit_writes[0].0..unit_writes[1].0]
        .iter()
        .filter(|a| (a.0, a.1) == ('r', IOMMU_UNIT + UNIT_STATUS))
        .map(|a| a.3)
        .collect::<Vec<_>>();
    assert_eq!(waited.len(), 1001);
    assert_eq!(waited.last(), Some(&0));
    assert!(waited[..1000].iter().all(|status| *status == 0x10));
    assert_eq!(unit_writes[7].3, unit_writes[1].3);
    // On, it is told to forget whatever it read of the firmware's
    // tables, and then waited for.
    assert_eq!(m.memory.load(unit.commands), 8 << 60);
    assert_eq!(m.memory.load(unit.commands + 8), 0);
    assert_eq!(m.memory.load(unit.commands + 16), wait[0]);
    assert_eq!(m.memory.load(unit.commands + 24), 1);
    // Every entry blocks; the answer word is nought again for the
    // kernel's own numbers. (A function that is there has its
    // interrupts looked up in a table that refuses them all: below.)
    for entry in [0u64, 1, 0x1234, 0xffff] {
        let words: Vec<u64> = (0..4)
            .map(|i| m.memory.load(unit.table + entry * 32 + i * 8))
            .collect();
        assert_eq!(words[..2], columen_hal::amdvi::blocked()[..2]);
        assert_eq!(words[3], 0);
        if entry != 0 {
            assert_eq!(words, columen_hal::amdvi::blocked());
        }
    }
    assert_eq!(m.memory.load(unit.answer), 0);
    assert_eq!(
        (unit.commands, unit.answer),
        (unit.table + (2 << 20), unit.table + (2 << 20) + 0x1000)
    );
    // Configuration space is written only when the unit is on with
    // every device blocked, and then only to read how large a
    // function's ranges of registers are: its command register
    // (decoding off, and back) and its base address registers, each
    // left as it was. Nothing of the unit's own function is written,
    // ever.
    let on = unit_writes
        .iter()
        .find(|w| (w.1, w.2 & 1) == (0x18, 1))
        .expect("the unit is switched on")
        .0;
    let config_writes: Vec<_> = made
        .iter()
        .enumerate()
        .filter(|(_, a)| a.0 == 'w' && a.2 != 8 && !m.wires.of_pins(a))
        .collect();
    assert!(!config_writes.is_empty());
    for (i, a) in &config_writes {
        let (page, offset) = (a.1 & !0xfff, a.1 & 0xfff);
        assert!(*i > on, "{a:x?} before the unit was on");
        assert_ne!(page, IOMMU_ECAM + 0x2000, "{a:x?}");
        assert!(offset == 4 || (0x10..0x28).contains(&offset), "{a:x?}");
    }
    {
        let model = m.wires.model.borrow();
        for number in [0x00u64, 0x08, 0x10] {
            let at = IOMMU_ECAM + (number << 12);
            assert_eq!(
                (model.config[&(at + 4)], model.config[&(at + 5)]),
                (3, 0),
                "{number:#x}: the command register is as it was"
            );
        }
    }
    // The unit's memory is the kernel's, said so, and in no block.
    let taken = &b.told.taken[..b.told.taken_count];
    let said: Vec<_> = taken
        .iter()
        .filter(|t| t.why == columen_abi::boot::Why::Iommu.raw())
        .collect();
    assert_eq!(said.len(), 2);
    assert_eq!(
        (said[0].base, said[0].bytes),
        (
            unit.table,
            columen_kernel::iommu::UNIT_MEMORY
                + columen_kernel::iommu::FUNCTION_MEMORY
                + columen_kernel::iommu::WATCH_MEMORY
                + columen_kernel::iommu::INTERRUPT_MEMORY
        )
    );
    // What is kept of the functions, after the unit's memory: every
    // function that is there once, behind the one unit, each in a
    // group there is a place for. The places are the kernel's own
    // memory, and the unit's is not.
    let started = b.facts.started.unwrap();
    let (kept, count) = started.kept;
    assert_eq!(kept, unit.table + columen_kernel::iommu::UNIT_MEMORY);
    assert_eq!(u64::from(count), u64::from(started.functions));
    assert!(count > 0 && started.places as u32 == count);
    let mut ids = Vec::new();
    for n in 0..u64::from(count) {
        let f = columen_hal::iommu::Function::read(m.memory.load(kept + 8 * n)).unwrap();
        assert!(f.unit == 0 && f.group < started.places, "{f:?}");
        ids.push(f.id);
    }
    ids.dedup();
    assert_eq!(ids.len() as u32, count);
    assert_eq!(m.memory.load(kept + 8 * u64::from(count)), 0);
    assert_eq!(said[1].bytes, 0x1000);
    let place = columen_core::Phys::new(said[1].base).unwrap();
    assert_eq!(columen_core::Mem::load(b.kernel.mem(), place), Ok(0));
    let (units, functions, watches, interrupts) =
        columen_kernel::iommu::driven(b.facts.started.as_ref());
    assert_eq!((units, functions), (&[unit][..], Some(started.kept)));
    assert_eq!(watches, Some(started.watched));
    // The groups' interrupt tables, after what is read again: every
    // function of a given group has its interrupts looked up in its
    // group's table, by the third word of its entry, and every entry
    // of every table refuses. Every other entry of the unit's table
    // refuses without a table. The unit was told of each function
    // and has answered: its answer word is back at nought.
    let tables = interrupts.unwrap().get();
    assert_eq!(
        tables,
        started.watched.0 + columen_kernel::iommu::WATCH_MEMORY
    );
    for n in 0..columen_kernel::iommu::INTERRUPT_MEMORY / 8 {
        assert_eq!(m.memory.load(tables + 8 * n), 0);
    }
    let mut looked_up = std::collections::BTreeMap::new();
    for n in 0..u64::from(count) {
        let f = columen_hal::iommu::Function::read(m.memory.load(kept + 8 * n)).unwrap();
        let table = tables + 256 * u64::from(f.group);
        let third = m.memory.load(unit.table + 32 * u64::from(f.id) + 16);
        assert_eq!(third, 1 | 6 << 1 | table | 2 << 60, "{f:?}");
        assert_eq!(Some(third), columen_hal::amdvi::looked_up(table));
        looked_up.insert(f.id, third);
    }
    for id in 0..=u16::MAX {
        if !looked_up.contains_key(&id) {
            assert_eq!(m.memory.load(unit.table + 32 * u64::from(id) + 16), 1);
        }
    }
    assert_eq!(m.memory.load(unit.answer), 0);
    // What is read again of each group's path, after the functions'
    // words: for every group that is given out its functions' own
    // words at the least, each as configuration space reads now,
    // and nothing for a group there is none of.
    let (watched, watches) = started.watched;
    assert_eq!(watched, kept + columen_kernel::iommu::FUNCTION_MEMORY);
    let mut seen = vec![0u32; usize::from(started.places)];
    for n in 0..u64::from(watches) {
        let words = [0, 8].map(|o| m.memory.load(watched + 16 * n + o));
        let watch = columen_hal::pci::Watch::read(words).unwrap();
        seen[usize::from(watch.group)] += 1;
        use columen_hal::devices::Raw;
        assert!(watch.holds(m.wires.read32(watch.at)), "{watch:x?}");
        assert!((IOMMU_ECAM..IOMMU_ECAM + (4 << 20)).contains(&watch.at));
    }
    assert!(seen.iter().all(|n| (2..=128).contains(n)), "{seen:?}");
    assert_eq!(m.memory.load(watched + 16 * u64::from(watches)), 0);
    assert_eq!(
        columen_kernel::iommu::driven(None),
        (&[][..], None, None, None)
    );
    for at in [unit.table, unit.commands, unit.answer] {
        let at = columen_core::Phys::new(at).unwrap();
        assert!(columen_core::Mem::load(b.kernel.mem(), at).is_err());
    }
    assert_eq!(b.facts.free, b.facts.taken + b.facts.handed + b.facts.lost);
}

/// What the root task gets of the devices (design H5-8): each range
/// of registers of each function as an untyped object of its own,
/// and configuration space in pieces around the page of the unit's
/// own function. A range that lies over memory, over the unit's
/// registers or where the processor's own registers are is in no
/// object and is counted. The functions are listed with their groups,
/// the unit's own with none. Every base address register reads
/// afterwards as it did before.
#[test]
fn the_root_task_is_handed_the_registers_of_devices_and_configuration_space_in_pieces() {
    use columen_abi::boot::{Config, Device, Function, Identity};
    let mut m = one_iommu();
    let at = |number: u64| IOMMU_ECAM + (number << 12);
    // Device 1: 64 KiB of registers, and ports.
    m.wires.bar(at(0x08) + 0x10, 0xfe00_0000, 0xffff_0000);
    m.wires.bar(at(0x08) + 0x14, 0xc001, 0xffff_ff00);
    // And three pages where no driver's registers may be: the local
    // interrupt controller's page, a page of configuration space, and
    // the timer's page beside the other interrupt controllers.
    m.wires.bar(at(0x08) + 0x18, 0xfee0_0000, 0xffff_f000);
    m.wires
        .bar(at(0x08) + 0x1c, (IOMMU_ECAM + 0x8_0000) as u32, 0xffff_f000);
    m.wires.bar(at(0x08) + 0x20, 0xfed0_0000, 0xffff_f000);
    // Device 2: 2 MiB above 4 GiB by a pair of registers; a page over
    // memory; 16 KiB over the unit's registers; a page where the
    // interrupt controllers are; 256 bytes.
    m.wires.bar(at(0x10) + 0x10, 0x0000_0004, 0xffe0_0000);
    m.wires.bar(at(0x10) + 0x14, 0x0000_0008, 0xffff_ffff);
    m.wires.bar(at(0x10) + 0x18, 0x1000_0000, 0xffff_f000);
    m.wires.bar(at(0x10) + 0x1c, IOMMU_UNIT as u32, 0xffff_c000);
    m.wires.bar(at(0x10) + 0x20, 0xfec0_0000, 0xffff_f000);
    m.wires.bar(at(0x10) + 0x24, 0xfe10_0000, 0xffff_ff00);
    let before = m.wires.model.borrow().config.clone();
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(
        log.contains(
            "columen: for the root task: 10 ranges of device memory, 6 left out, 1 registers passed over"
        ),
        "{log}"
    );
    // A byte nobody set reads as all ones, before and after.
    for (at, byte) in &m.wires.model.borrow().config {
        assert_eq!(*byte, *before.get(at).unwrap_or(&0xff), "{at:#x}");
    }

    let t = &b.told;
    let pci = |device: u8, bar: u8| Identity::Pci {
        segment: 0,
        bus: 0,
        device,
        function: 0,
        bar,
    };
    let devices = &t.devices[..t.device_count];
    assert_eq!(
        devices
            .iter()
            .map(|d| (d.base, d.bits, d.of))
            .collect::<Vec<_>>(),
        [(0xfe00_0000, 16, pci(1, 0)), (0x8_0000_0000, 21, pci(2, 0)),]
    );
    // One bus of configuration space, without the third page.
    let config = &t.config[..t.config_count];
    assert_eq!(
        config
            .iter()
            .map(|c| (c.base - IOMMU_ECAM, c.bits, c.segment, c.first))
            .collect::<Vec<_>>(),
        [
            (0x0000, 13, 0, 0x00),
            (0x3000, 12, 0, 0x03),
            (0x4000, 14, 0, 0x04),
            (0x8000, 15, 0, 0x08),
            (0x1_0000, 16, 0, 0x10),
            (0x2_0000, 17, 0, 0x20),
            (0x4_0000, 18, 0, 0x40),
            (0x8_0000, 19, 0, 0x80),
        ]
    );
    let functions = &t.functions[..t.function_count];
    let group = |number: u16| Function {
        segment: 0,
        number,
        group: Some(
            kept_functions(&m, b.facts.started.unwrap().kept)
                .iter()
                .find(|f| f.id == number)
                .unwrap()
                .group,
        ),
    };
    assert_eq!(
        functions,
        [
            group(0x00),
            group(0x08),
            group(0x10),
            Function {
                segment: 0,
                number: 0x02,
                group: None
            }
        ]
    );
    // Every range has a slot of its own with an untyped object in
    // it, outside the slots said to be empty, which are empty.
    let slot_of = |index: u32| {
        let at = b
            .kernel
            .slot(columen_core::SlotName {
                cnode: b.root,
                index,
            })
            .unwrap();
        b.kernel.cap(at).unwrap()
    };
    let mut slots: Vec<u32> = devices
        .iter()
        .map(|d: &Device| d.slot)
        .chain(config.iter().map(|c: &Config| c.slot))
        .collect();
    for slot in &slots {
        let cap = slot_of(*slot).expect("a capability");
        assert_eq!(cap.kind, columen_abi::ObjectType::Untyped);
        assert!(!(t.free_slots.0..t.free_slots.1).contains(slot));
    }
    slots.sort_unstable();
    slots.dedup();
    assert_eq!(slots.len(), 10);
    assert!(t.free_slots.0 < t.free_slots.1);
    for index in t.free_slots.0..t.free_slots.1 {
        assert!(slot_of(index).is_none(), "{index}");
    }
    // The slot at the empty ones' end is the IrqControl's (this
    // machine says no rate of its time counter, so there is no rate
    // page before it), and the one after it the last range's.
    assert_eq!(t.rate, None);
    assert_eq!(t.free_slots.1, t.controls[3]);
    assert_eq!(
        slot_of(t.controls[3]).unwrap().kind,
        columen_abi::ObjectType::IrqControl
    );
    assert!(slots.contains(&(t.free_slots.1 + 1)));
}

/// An IVHD block with more device entries after its own.
fn with_entries(mut block: Vec<u8>, entries: &[u8]) -> Vec<u8> {
    block.extend_from_slice(entries);
    let bytes = u16::try_from(block.len()).unwrap();
    block[2..4].copy_from_slice(&bytes.to_le_bytes());
    block
}

/// "Every function from here to the next end entry speaks under the
/// number `alias`", and that end entry at the last function.
fn alias_all(alias: u16) -> Vec<u8> {
    let mut b = vec![0x43, 0, 0, 0, 0];
    b.extend_from_slice(&alias.to_le_bytes());
    b.push(0);
    b.extend_from_slice(&[0x04, 0xff, 0xff, 0]);
    b
}

/// A function the firmware wants memory mapped for as it is, is
/// never given to a driver: its group has no number, nothing of it
/// is kept for the machine that runs, the root task is told it has
/// no group, and the boot says so. The other groups are numbered
/// with none left out. With such a wish for every device there is
/// nothing to give, and the boot goes on and says that (design
/// H5-14, review finding C-H5-9).
#[test]
fn a_function_the_firmware_wants_memory_mapped_for_is_never_given_out() {
    let ivmd = |kind: u8, device: u16, last: u16| {
        let mut block = vec![0u8; 32];
        block[0] = kind;
        block[1] = 0x0d;
        block[2..4].copy_from_slice(&32u16.to_le_bytes());
        block[4..6].copy_from_slice(&device.to_le_bytes());
        block[6..8].copy_from_slice(&last.to_le_bytes());
        block[16..24].copy_from_slice(&0x1400_0000u64.to_le_bytes());
        block[24..32].copy_from_slice(&0x1_0000u64.to_le_bytes());
        block
    };
    let unit = || ivhd(IOMMU_UNIT, 2, (0, 0xffff));
    let mut m = machine_with_iommus(&[unit(), ivmd(0x21, 0x08, 0)]);
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(
        log.contains("columen: 1 functions are never given to a driver: memory mapped as is, or a path not read again; 2 groups are given"),
        "{log}"
    );
    let started = b.facts.started.unwrap();
    assert_eq!(
        (
            started.functions,
            started.groups,
            started.places,
            started.withheld
        ),
        (3, 3, 2, 1)
    );
    let kept = kept_functions(&m, started.kept);
    let of: Vec<_> = kept.iter().map(|f| (f.id, f.group)).collect();
    assert_eq!(of, [(0x00, 0), (0x10, 1)]);
    let told = &b.told.functions[..b.told.function_count];
    let groups: Vec<_> = told.iter().map(|f| (f.number, f.group)).collect();
    assert_eq!(
        groups,
        [(0x00, Some(0)), (0x08, None), (0x10, Some(1)), (0x02, None)]
    );
    // Its entry is the one every function begins with.
    let table = started.units().next().unwrap().table;
    for word in 0..4 {
        assert_eq!(
            m.memory.load(table + 0x08 * 32 + 8 * word),
            columen_hal::amdvi::blocked()[word as usize]
        );
    }

    // For a range, and for every device.
    for (block, given, held) in [(ivmd(0x22, 0x08, 0x17), 1, 2), (ivmd(0x20, 0, 0), 0, 3)] {
        let mut m = machine_with_iommus(&[unit(), block]);
        let (booted, log) = run(&mut m);
        let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
        let started = b.facts.started.unwrap();
        assert_eq!((started.places, started.withheld), (given, held), "{log}");
        assert!(
            log.contains(&format!(
                "columen: {held} functions are never given to a driver: memory mapped as is, or a path not read again; {given} groups are given"
            )),
            "{log}"
        );
        assert_eq!(kept_functions(&m, started.kept).len(), usize::from(given));
        let told = &b.told.functions[..b.told.function_count];
        assert_eq!(
            told.iter().filter(|f| f.group.is_some()).count(),
            usize::from(given)
        );
    }
}

/// What the boot kept of the functions, as it stands in memory.
fn kept_functions(m: &Machine, kept: (u64, u32)) -> Vec<columen_hal::iommu::Function> {
    let (kept, count) = kept;
    (0..u64::from(count))
        .map(|n| columen_hal::iommu::Function::read(m.memory.load(kept + 8 * n)).unwrap())
        .collect()
}

/// The entry a unit looks at is the one of the number a request
/// comes under. So the list has a function under its own number and
/// under every number the firmware says it speaks under, in the same
/// group, once for each unit of its segment: with two units, whose
/// ranges the list does not tell apart, the entry is written in both
/// tables. And a list longer than its memory stops the boot: a
/// function left out would keep an entry nobody changes.
#[test]
fn a_function_is_kept_under_every_number_it_speaks_under_for_every_unit() {
    let second = IOMMU_UNIT + 0x10_0000;
    let two = |aliases: &[u16], devices: u64| {
        let entries: Vec<u8> = aliases.iter().flat_map(|a| alias_all(*a)).collect();
        let m = machine_with_iommus(&[
            with_entries(ivhd(IOMMU_UNIT, 2, (0, 0x0f)), &entries),
            ivhd(second, 0x1a, (0x10, 0xffff)),
        ]);
        m.wires.function(IOMMU_ECAM + (0x1a << 12), 0, 0x0806, 0x00);
        m.wires.function(IOMMU_ECAM + (0x18 << 12), 3, 0x0600, 0x80);
        // More devices of one function, from device 4 on.
        for device in 4..devices {
            m.wires
                .function(IOMMU_ECAM + (device << 15), 3, 0x0200, 0x00);
        }
        m
    };
    let mut m = two(&[0x0100], 4);
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let kept = kept_functions(&m, b.facts.started.unwrap().kept);
    let places = b.facts.started.unwrap().places;
    // Four functions that are no unit's own, each under two numbers,
    // for two units; one group, since they speak under one number,
    // and so one number to give out.
    assert_eq!((places, kept.len()), (1, 16), "{kept:?}");
    for id in [0x00u16, 0x08, 0x10, 0x18] {
        for unit in [0u8, 1] {
            let own: Vec<_> = kept
                .iter()
                .filter(|f| f.unit == unit && f.id == id)
                .collect();
            assert_eq!(own.len(), 1, "{id:#x} for unit {unit}: {kept:?}");
            assert!(own[0].group < places);
        }
    }
    // The number they all speak under makes them one group, and it
    // is kept for each of them in that group.
    for unit in [0u8, 1] {
        let under: Vec<_> = kept
            .iter()
            .filter(|f| f.unit == unit && f.id == 0x0100)
            .collect();
        assert_eq!(under.len(), 4, "{kept:?}");
        assert!(under.iter().all(|f| f.group == kept[0].group));
    }

    // Every number below the count is a group's: none can be issued
    // that would attach nothing (review finding C-H5-22).
    for number in 0..places {
        assert!(kept.iter().any(|f| f.group == number), "{number}");
    }

    // A unit of another segment stands before none of them.
    let third = IOMMU_UNIT + 0x20_0000;
    let mut far = ivhd(third, 0x22, (0, 0xffff));
    far[16..18].copy_from_slice(&1u16.to_le_bytes());
    let mut m = machine_with_iommus(&[ivhd(IOMMU_UNIT, 2, (0, 0xffff)), far]);
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let started = b.facts.started.unwrap();
    assert_eq!(started.units().count(), 2);
    let kept = kept_functions(&m, started.kept);
    assert_eq!(kept.len(), 3, "{kept:?}");
    assert!(kept.iter().all(|f| f.unit == 0));

    // Sixteen functions under 32 numbers each for two units fill the
    // list to its last word; under 33 numbers they are 32 words more
    // than it holds.
    let aliases: Vec<u16> = (0..32).map(|n| 0x0100 + n).collect();
    let mut m = two(&aliases[..31], 16);
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let kept = kept_functions(&m, b.facts.started.unwrap().kept);
    assert_eq!(kept.len() as u32, columen_kernel::iommu::MOST_KEPT);
    let mut m = two(&aliases, 16);
    let (r, log) = run(&mut m);
    assert!(log.contains("STOP the IOMMUs cannot be used"), "{log}");
    assert!(!log.contains("boot ok"));
    assert!(
        matches!(
            r.err(),
            Some(Stopped::Iommu(columen_kernel::iommu::Why::Functions))
        ),
        "{log}"
    );
}

/// No pin can interrupt between the firmware and the IOMMU's first
/// answer (review finding C-H5-25): both old controllers, then every
/// pin of the I/O interrupt controller, are masked and read back
/// before a unit is touched, whatever the firmware left; and a pin
/// that is not known to be masked stops the boot with no unit
/// touched.
#[test]
fn every_pin_is_masked_before_an_iommu_is_touched() {
    let mut m = one_iommu();
    m.wires
        .model
        .borrow_mut()
        .registers
        .insert(IOMMU_UNIT + UNIT_CONTROL, 0x1001);
    let (r, log) = run(&mut m);
    r.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(
        log.contains(
            "columen: 24 pins of 1 interrupt controllers masked and read back, and both old controllers\n"
        ),
        "{log}"
    );
    assert!(!log.contains("TEST: pins"), "{log}");
    let chip = m.wires.chip(IO_APIC);
    for pin in 0..24u32 {
        assert_eq!(
            (chip[&(0x10 + 2 * pin)], chip[&(0x11 + 2 * pin)]),
            (0x1_0000, 0),
            "pin {pin}"
        );
    }
    let made = m.wires.model.borrow().made.clone();
    let old: Vec<usize> = (0..made.len()).filter(|i| made[*i].0 == 'p').collect();
    let pins: Vec<usize> = (0..made.len())
        .filter(|i| made[*i].0 != 'p' && m.wires.of_pins(&made[*i]))
        .collect();
    let unit = (0..made.len())
        .find(|i| made[*i].0 == 'w' && made[*i].1 & !0x7_ffff == IOMMU_UNIT)
        .expect("the unit is written");
    assert_eq!(old.len(), 1);
    // A word is chosen and written twice for each pin, and chosen
    // and read twice; and once for how many pins there are.
    assert_eq!(pins.len(), 2 + 24 * 8);
    assert!(old[0] < pins[0] && *pins.last().unwrap() < unit);

    // A test image's pins are opened when the unit is on and has
    // answered, and at no other time.
    let mut m = one_iommu();
    m.opened = Some(0x56);
    let (r, log) = run(&mut m);
    r.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(
        log.contains("columen: TEST: pins 16 to 23 opened to vector 86 after the iommus were on\n"),
        "{log}"
    );
    let chip = m.wires.chip(IO_APIC);
    for pin in 0..24u32 {
        let open = (16..24).contains(&pin);
        assert_eq!(
            (chip[&(0x10 + 2 * pin)], chip[&(0x11 + 2 * pin)]),
            (if open { 0x56 } else { 0x1_0000 }, 0),
            "pin {pin}"
        );
    }
    let made = m.wires.model.borrow().made.clone();
    let opened = (0..made.len())
        .find(|i| made[*i].0 == 'w' && made[*i].1 == IO_APIC + 0x10 && made[*i].3 == 0x56)
        .expect("a pin is opened");
    // The unit's last register write is the tail that has it read
    // the wait; the answer is read from memory after it.
    let last = (0..made.len())
        .rfind(|i| made[*i].0 == 'w' && made[*i].1 & !0x7_ffff == IOMMU_UNIT)
        .unwrap();
    assert_eq!(made[last].1, IOMMU_UNIT + UNIT_TAIL);
    assert!(last < opened);
    // Without an IOMMU nothing is opened: a pin's interrupt would
    // arrive.
    let mut m = machine(&usual_map(), 2);
    m.opened = Some(0x56);
    let (r, log) = run(&mut m);
    r.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(!log.contains("TEST: pins"), "{log}");
    assert_eq!(m.wires.chip(IO_APIC)[&0x30], 0x1_0000);

    // A pin that stays open; one that keeps where it goes; a
    // controller that says it has more pins than one can.
    for (stuck, pin, words) in [
        ((0x10 + 2 * 3, 0x31), 3, (0x1_0031, 0)),
        ((0x11 + 2 * 23, 1 << 24), 23, (0x1_0000, 1 << 24)),
    ] {
        let mut m = one_iommu();
        m.wires
            .model
            .borrow_mut()
            .chips
            .get_mut(&IO_APIC)
            .unwrap()
            .stuck = Some(stuck);
        let (r, log) = run(&mut m);
        assert_eq!(
            r.err(),
            Some(Stopped::Pins(ioapic::Refused::Open(
                IO_APIC, pin, words.0, words.1
            ))),
            "{log}"
        );
        assert!(
            log.contains("columen: STOP a pin is not known to be masked"),
            "{log}"
        );
        assert!(m.wires.writes().is_empty());
    }
    let mut m = one_iommu();
    m.wires
        .model
        .borrow_mut()
        .chips
        .insert(IO_APIC, Chip::with_pins(200));
    let (r, _) = run(&mut m);
    assert_eq!(
        r.err(),
        Some(Stopped::Pins(ioapic::Refused::Pins(IO_APIC, 200)))
    );
    assert!(m.wires.writes().is_empty());

    // A line of an old controller that does not read back masked:
    // no pin and no unit is touched.
    let mut m = one_iommu();
    m.old = [0xff, 0xfb];
    let (r, log) = run(&mut m);
    assert_eq!(
        r.err(),
        Some(Stopped::OldControllers([0xff, 0xfb])),
        "{log}"
    );
    assert!(
        log.contains("columen: STOP the old interrupt controllers' masks read [ff, fb]"),
        "{log}"
    );
    let made = m.wires.model.borrow().made.clone();
    assert!(made.iter().all(|a| a.0 == 'p' || !m.wires.of_pins(a)));
    assert!(m.wires.writes().is_empty());
}

/// With two units that were both on, both are off before either is
/// given a table, and each gets memory of its own.
#[test]
fn every_unit_is_off_before_any_is_given_its_table() {
    let second = IOMMU_UNIT + 0x10_0000;
    let mut m = machine_with_iommus(&[
        ivhd(IOMMU_UNIT, 2, (0, 0x0f)),
        ivhd(second, 0x1a, (0x10, 0xffff)),
    ]);
    m.wires.function(IOMMU_ECAM + (0x1a << 12), 0, 0x0806, 0x00);
    // Device 3 has one function, and it is the second unit's own.
    m.wires.function(IOMMU_ECAM + (0x18 << 12), 3, 0x0600, 0x80);
    for unit in [IOMMU_UNIT, second] {
        m.wires
            .model
            .borrow_mut()
            .registers
            .insert(unit + UNIT_CONTROL, 0x1001);
    }
    let (booted, log) = run(&mut m);
    let b = booted.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(
        log.contains("columen: 2 iommus on, every device blocked; 2 were on and went off first"),
        "{log}"
    );
    let made = m.wires.model.borrow().made.clone();
    let writes: Vec<(u64, u64)> = made
        .iter()
        .filter(|a| a.0 == 'w' && a.2 == 8)
        .map(|a| (a.1, a.3))
        .collect();
    assert_eq!(writes[0], (IOMMU_UNIT + 0x18, 0));
    assert_eq!(writes[1], (second + 0x18, 0));
    assert_eq!(writes[2].0, IOMMU_UNIT + 0x10);
    let units: Vec<_> = b.facts.started.unwrap().units().collect();
    assert_eq!(units.len(), 2);
    assert_eq!(units[1].registers, second);
    assert_eq!(
        units[1].table,
        units[0].table + columen_kernel::iommu::UNIT_MEMORY
    );
    assert_eq!(m.memory.load(units[1].table), 3);
    assert_eq!(m.memory.load(units[1].answer), 0);
}

/// Each way the machine's IOMMUs cannot be relied on stops the boot,
/// with a line that says which.
#[test]
fn an_iommu_that_cannot_be_relied_on_stops_the_boot() {
    use columen_hal::acpi::Error as Table;
    use columen_hal::iommu::Refused;
    use columen_kernel::iommu::Why;
    let stopped = |m: &mut Machine| {
        let (r, log) = run(m);
        assert!(log.contains("STOP the IOMMUs cannot be used"), "{log}");
        assert!(!log.contains("boot ok"));
        match r.err() {
            Some(Stopped::Iommu(why)) => why,
            other => panic!("{other:?}\n{log}"),
        }
    };
    let unit_writes = |m: &Machine| -> Vec<(u64, u64)> {
        m.wires
            .writes()
            .iter()
            .filter(|w| w.1 == 8)
            .map(|w| (w.0 - IOMMU_UNIT, w.2))
            .collect()
    };

    // A function that may still start transfers: the unit is not
    // touched, although the firmware left it on, and the function's
    // bit is not cleared here (the loader's work, looked at here).
    let mut m = one_iommu();
    m.wires
        .function(IOMMU_ECAM + (0x08 << 12), 0x0007, 0x0200, 0x00);
    m.wires
        .model
        .borrow_mut()
        .registers
        .insert(IOMMU_UNIT + UNIT_CONTROL, 0x1001);
    assert_eq!(stopped(&mut m), Why::Loud(0, 0x08));
    assert!(m.wires.writes().is_empty());

    // A unit that stays on when it is switched off: it is given no
    // table.
    let mut m = one_iommu();
    {
        let mut model = m.wires.model.borrow_mut();
        model.registers.insert(IOMMU_UNIT + UNIT_CONTROL, 1);
        model.sticky = 1;
    }
    assert_eq!(stopped(&mut m), Why::Unit(IOMMU_UNIT, Refused::StaysOn(1)));
    assert_eq!(unit_writes(&m), [(0x18, 0)]);

    // A control register that does not read as written: a unit
    // with anything set is switched off first, and this one keeps
    // the bit.
    let mut m = one_iommu();
    m.wires.model.borrow_mut().sticky = 4;
    assert_eq!(stopped(&mut m), Why::Unit(IOMMU_UNIT, Refused::StaysOn(4)));
    assert_eq!(unit_writes(&m), [(0x18, 0)]);

    // A unit the firmware left reading commands, which goes on
    // after it is switched off: no other register of it is written.
    let mut m = one_iommu();
    {
        let mut model = m.wires.model.borrow_mut();
        model.registers.insert(IOMMU_UNIT + UNIT_CONTROL, 0x1001);
        model.winds = u32::MAX;
    }
    assert_eq!(
        stopped(&mut m),
        Why::Unit(IOMMU_UNIT, Refused::StillRuns(0x10))
    );
    assert_eq!(unit_writes(&m), [(0x18, 0)]);

    // A unit that answers nothing.
    let mut m = one_iommu();
    m.wires.model.borrow_mut().mute = true;
    assert_eq!(stopped(&mut m), Why::Unit(IOMMU_UNIT, Refused::NoAnswer));

    // A unit whose log says, once it is on, that it could not take
    // a command: a fault of its own (H5-10).
    let mut m = one_iommu();
    m.wires.model.borrow_mut().logs = vec![[2 << 60 | 0xa0, 0x5000], [5 << 60, 0x7000_0010]];
    assert_eq!(
        stopped(&mut m),
        Why::Unit(IOMMU_UNIT, Refused::Fault(5, 0x7000_0010))
    );
    // What devices did is counted and said, and stops nothing: also
    // more than one look reads.
    let mut m = one_iommu();
    m.wires.model.borrow_mut().logs = (0..40).map(|n| [2 << 60 | n, n << 12]).collect();
    let (r, log) = run(&mut m);
    assert!(r.is_ok(), "{log}");
    assert!(
        log.contains("columen: the iommus logged 40 events while they were started, none a fault"),
        "{log}"
    );
    let unit = r.unwrap().facts.started.unwrap().units().next().unwrap();
    assert_eq!(m.memory.load(unit.seen), 40);
    assert_eq!(
        m.wires.model.borrow().registers[&(IOMMU_UNIT + 0x2010)],
        40 * 16
    );

    // A function no unit stands before; by then the unit is on.
    let mut m = machine_with_iommus(&[ivhd(IOMMU_UNIT, 2, (0, 0x0f))]);
    assert_eq!(stopped(&mut m), Why::Coverage(Table::Uncovered(0, 0x10)));
    assert!(unit_writes(&m).contains(&(0x18, 0x1005)));

    // A unit the firmware's table left out.
    let mut m = one_iommu();
    m.wires.function(IOMMU_ECAM + (0x18 << 12), 0, 0x0806, 0x00);
    assert_eq!(stopped(&mut m), Why::Coverage(Table::HiddenIommu(0, 0x18)));

    // Units and no configuration space: nothing can be said of what
    // is behind them, and none is touched.
    let mut m = machine(&usual_map(), 2);
    m.without_iommu = false;
    let mut ivrs = vec![0u8; 12];
    ivrs.extend_from_slice(&ivhd(IOMMU_UNIT, 2, (0, 0xffff)));
    firmware_with(&m.memory, 2, true, &[table(b"IVRS", &ivrs)]);
    assert_eq!(stopped(&mut m), Why::NoConfigSpace);
    let made = m.wires.model.borrow().made.clone();
    assert!(made.iter().all(|a| m.wires.of_pins(a)), "{made:x?}");
}

/// A machine without an IOMMU does not boot the kernel. A build for
/// an emulator that has none says so and goes on; with a unit there
/// it starts it all the same.
#[test]
fn a_machine_without_an_iommu_boots_only_a_build_that_says_so() {
    let mut m = machine(&usual_map(), 2);
    m.without_iommu = false;
    let (r, log) = run(&mut m);
    assert_eq!(r.err(), Some(Stopped::NoIommu));
    assert!(
        log.contains("columen: STOP the firmware names no IOMMU"),
        "{log}"
    );
    assert!(!log.contains("boot ok"));

    let mut m = machine(&usual_map(), 2);
    assert!(m.without_iommu);
    let (r, log) = run(&mut m);
    let b = r.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(
        log.contains("columen: NO IOMMU: a device that may start transfers writes where it likes"),
        "{log}"
    );
    assert_eq!(b.facts.started, None);
    // The pins are masked all the same, and nothing else is touched.
    let made = m.wires.model.borrow().made.clone();
    assert!(made.iter().all(|a| m.wires.of_pins(a)), "{made:x?}");
    assert!(m.wires.chip(IO_APIC)[&0x10] == 0x1_0000 && m.wires.chip(IO_APIC)[&0x3e] == 0x1_0000);

    let mut m = one_iommu();
    m.without_iommu = true;
    let (r, log) = run(&mut m);
    let b = r.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    assert!(!log.contains("NO IOMMU"), "{log}");
    assert_eq!(b.facts.started.unwrap().units().count(), 1);
}
