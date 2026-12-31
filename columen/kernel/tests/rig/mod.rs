//! A machine made of a map of words, for tests: the memory, the
//! firmware's tables, the devices' registers and the processor that
//! the kernel's boot reads and writes, and the boot run on it. In
//! `cell`, the first cell running there: a program's traps, each
//! made with given registers, answered by the kernel itself.
//!
//! No test is here. A test program takes this in as a module; one of
//! another crate names the file with `#[path]` and needs
//! `columen-abi`, `columen-core`, `columen-hal` and `columen-kernel`
//! to build it.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::as_conversions,
    clippy::unreachable,
    dead_code
)]

pub mod cell;

use columen_core::SlotName;
use columen_hal::handover::{entry_words, Handover};
use columen_hal::memory::{Free, Region, CONVENTIONAL, WRITE_BACK};
use columen_hal::ram::Words;
use columen_hal::x86_64::apic;
use columen_hal::x86_64::extended::{self, Extended};
use columen_hal::x86_64::features::control::{self, Registers};
use columen_hal::x86_64::paging::{self, Pages, Use, HUGE};
use columen_hal::x86_64::syscall;
use columen_kernel::{boot, Booted, Platform, Stopped};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

/// Words anywhere below a bound, with a list of every store.
#[derive(Clone, Default)]
pub struct Memory {
    pub words: Rc<RefCell<BTreeMap<u64, u64>>>,
    pub stores: Rc<RefCell<Vec<u64>>>,
    /// From this address on, a word nobody wrote reads as [`LEFT`]
    /// and not as zero: free memory is whatever the firmware left.
    pub left_from: Rc<Cell<Option<u64>>>,
    /// How many words were read so far.
    pub loads: Rc<Cell<u64>>,
}

/// What a word reads as that the firmware used and nobody wrote
/// since.
pub const LEFT: u64 = 0xdead_beef_dead_beef;

impl Words for Memory {
    type Arch = columen_core::X86_64;
    fn order(&mut self, _: columen_core::Order) {}
    fn load(&self, at: u64) -> u64 {
        assert_eq!(at % 8, 0);
        self.loads.set(self.loads.get() + 1);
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
    pub fn put(&self, at: u64, bytes: &[u8]) {
        let mut words = self.words.borrow_mut();
        for (i, b) in bytes.iter().enumerate() {
            let place = at + i as u64;
            let word = words.entry(place & !7).or_insert(0);
            let shift = (place & 7) * 8;
            *word = *word & !(0xff << shift) | u64::from(*b) << shift;
        }
    }
    pub fn put_words(&self, at: u64, words: &[u64]) {
        for (i, w) in words.iter().enumerate() {
            self.words.borrow_mut().insert(at + i as u64 * 8, *w);
        }
    }
}

/// The registers of devices: configuration space byte by byte, and
/// IOMMUs that do what their registers are told as far as the boot
/// asks, with every access in the order it was made.
#[derive(Clone, Default)]
pub struct Wires {
    pub memory: Memory,
    pub model: Rc<RefCell<Model>>,
}

#[derive(Default)]
pub struct Model {
    /// Configuration space by physical address; what is not here
    /// reads as all ones.
    pub config: BTreeMap<u64, u8>,
    /// The registers of every unit by physical address.
    pub registers: BTreeMap<u64, u64>,
    /// `(what, address, bytes, value, stores)`: `what` is `'r'` or
    /// `'w'`, and `stores` how many words of memory had been written
    /// by then.
    pub made: Vec<(char, u64, u8, u64, usize)>,
    /// Command registers whose bits cannot be cleared.
    pub deaf: Vec<u64>,
    /// Base address registers by address: the bits of each that
    /// take what is written. The others stay.
    pub takes: BTreeMap<u64, u32>,
    /// Bits a unit's control register reads as set whatever is
    /// written.
    pub sticky: u64,
    /// The units read their commands and answer nothing.
    pub mute: bool,
    /// The I/O interrupt controllers by the address of their page.
    pub chips: BTreeMap<u64, Chip>,
    /// How many looks at its status a unit that was reading commands
    /// takes to stop once it is switched off.
    pub winds: u32,
    /// How many of them are left.
    pub winding: u32,
    /// Events a unit writes to its log as soon as the log is
    /// switched on.
    pub logs: Vec<[u64; 2]>,
}

/// An I/O interrupt controller: the word that is chosen, its words,
/// and bits of one word that stay set whatever is written.
#[derive(Default, Clone)]
pub struct Chip {
    pub chosen: u32,
    pub words: BTreeMap<u32, u32>,
    pub stuck: Option<(u32, u32)>,
}

impl Chip {
    /// As the firmware leaves one with `pins` pins: each unmasked,
    /// to a processor.
    pub fn with_pins(pins: u32) -> Chip {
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

pub const UNIT_CONTROL: u64 = 0x18;
pub const UNIT_STATUS: u64 = 0x2020;
pub const UNIT_HEAD: u64 = 0x2000;
pub const UNIT_TAIL: u64 = 0x2008;

/// Where in the configuration space of a unit's own function its
/// message is.
pub const UNIT_MESSAGE: u64 = 0x64;

impl Wires {
    pub fn config(&self, at: u64, bytes: &[u8]) {
        let mut m = self.model.borrow_mut();
        for (i, b) in bytes.iter().enumerate() {
            m.config.insert(at + i as u64, *b);
        }
    }
    /// A base address register at `at` that reads `value` and takes
    /// the bits of `mask`.
    pub fn bar(&self, at: u64, value: u32, mask: u32) {
        self.config(at, &value.to_le_bytes());
        self.model.borrow_mut().takes.insert(at, mask);
    }
    /// A function at `at`: its vendor and device, command register,
    /// class and header kind.
    pub fn function(&self, at: u64, command: u16, class: u16, header: u8) {
        self.config(at, &0x1234_1022u32.to_le_bytes());
        self.config(at + 4, &command.to_le_bytes());
        self.config(at + 6, &[0, 0]);
        self.config(at + 0x0a, &class.to_le_bytes());
        self.config(at + 0x0e, &[header, 0]);
        self.config(at + 0x34, &[0, 0]);
        // An IOMMU's own has its message, off, as the firmware
        // leaves it.
        if class == 0x0806 {
            self.config(at + 6, &[0x10, 0]);
            self.config(at + 0x34, &[0x64, 0]);
            self.config(at + UNIT_MESSAGE, &[0x05, 0, 0x80, 0]);
            self.config(at + UNIT_MESSAGE + 4, &[0; 12]);
        }
    }
    pub fn get(&self, at: u64, n: u8) -> u64 {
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
    pub fn put(&self, at: u64, n: u8, value: u64) {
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
    pub fn writes(&self) -> Vec<(u64, u8, u64, usize)> {
        let m = self.model.borrow();
        m.made
            .iter()
            .filter(|a| a.0 == 'w' && !m.chips.contains_key(&(a.1 & !0xfff)))
            .map(|a| (a.1, a.2, a.3, a.4))
            .collect()
    }
    /// Whether an access was to an I/O interrupt controller, or the
    /// masking of the two old ones.
    pub fn of_pins(&self, access: &(char, u64, u8, u64, usize)) -> bool {
        access.0 == 'p' || self.model.borrow().chips.contains_key(&(access.1 & !0xfff))
    }
    /// The words of the controller at `at` as they are now.
    pub fn chip(&self, at: u64) -> BTreeMap<u32, u32> {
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

/// What becomes of a write.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Written {
    Kept,
    Dropped,
    Refused,
}

pub struct Machine {
    pub memory: Memory,
    /// The devices' registers.
    pub wires: Wires,
    /// What the masks of the two old interrupt controllers read
    /// once they were told to mask every line.
    pub old: [u8; 2],
    /// The vector a test image has pins opened to.
    pub opened: Option<u8>,
    /// From which look at the flag on the boot core takes
    /// interrupts, if it ever does, and how often it was looked at.
    pub interrupts_from: Option<u32>,
    pub flag_looks: Cell<u32>,
    /// Whether this is a build that runs without an IOMMU.
    pub without_iommu: bool,
    pub direct: u64,
    /// Words read through the window on the firmware's tables.
    pub window_reads: Cell<u32>,
    /// The page attribute table.
    pub pat: u64,
    pub lacks: Option<(u32, usize, u32)>,
    pub cr0: u64,
    pub cr4: u64,
    pub efer: u64,
    pub register_writes: u32,
    pub random: Option<u64>,
    /// Changes the second number the processor gives, and no other.
    /// Changes the number of each draw from the generator.
    pub random_change: [u64; 4],
    pub randoms: u32,
    /// What the processor's entropy source gives, if anything.
    pub seed: Option<u64>,
    pub seeds: u32,
    /// The processor's count of time at each of the three times it
    /// is read.
    pub times: [u64; 3],
    pub time_reads: Cell<usize>,
    /// How much later it is at each look after those.
    pub step_takes: u64,
    /// A processor whose count of time goes on by the first at every
    /// reading, and whose timer that counts down makes the second
    /// counts in a million of those, and in every measurement after
    /// the first the third more.
    pub ticks: Option<(u64, u64, u64)>,
    pub ticked: Cell<u64>,
    /// A machine that is slow to read the timer: of every so many
    /// readings of its count only the last is quick, and each other
    /// takes this many counts of the time counter before it answers.
    /// And how many readings there were.
    pub stalls: Cell<(u64, u64, u64)>,
    /// When the timer was last started, and how often.
    pub ticking: Cell<(u64, u64)>,
    pub reloads: u32,
    /// How many stores had been made when the root was loaded again.
    pub stores_at_reload: usize,
    /// The extended control register and the supervisor state
    /// register, and bits of the first that do not stay set.
    pub xcr0: u64,
    pub xcr0_lost: u64,
    pub supervisor: u64,
    /// Whether the image asks for a page of its own.
    pub spare: bool,
    /// What the processor says of its time counter (leaf 0x15), if
    /// it has that leaf.
    pub time_leaf: Option<[u32; 4]>,
    /// The number this processor has at its interrupt controller.
    pub apic: u32,
    /// What a hypervisor says of the time counter, in kHz, if the
    /// processor runs under one.
    pub hosted_khz: Option<u32>,
    /// The setting that keeps the data out of the instructions'
    /// times: what the processor says of it, what its register
    /// holds, and whether a write of it is kept, dropped or refused.
    pub secret: Option<(u64, Option<u64>, Written)>,
    /// How many address bits the processor says it has.
    pub width: u32,
    /// The power management timer: its port, how often the time
    /// counter counts in a second, and how many nanoseconds a look
    /// at either clock takes.
    pub power: Option<(u16, u64, u64)>,
    /// Nanoseconds gone by on those clocks, and looks at them.
    pub nanos: Cell<u64>,
    pub clock_looks: Cell<u64>,
    /// The pages the image asks for: shared, and for each core.
    pub state: (u64, u64),
    /// Each time the processor was told of its tables: where the
    /// segment table and the interrupt table are, and how many
    /// stores had been made.
    pub loaded: Vec<(u64, u64, usize)>,
    /// The registers of the ways in, as written, with how many
    /// tables had been loaded then; and one that does not take its
    /// value.
    pub ways_in: std::collections::BTreeMap<u32, (u64, usize)>,
    pub way_in_stuck: Option<u32>,
    /// The interrupt controller's registers, and every write to
    /// them with how many tables had been loaded then; bits of its
    /// base register that do not stay set.
    pub controller: std::collections::BTreeMap<u32, u64>,
    pub controller_writes: Vec<(u32, u64, usize)>,
    pub controller_lost: u64,
    /// The microcode's revision and the memory type ranges, where
    /// the processor has them (it says so in leaf 1).
    pub ranges: std::collections::BTreeMap<u32, u64>,
    pub has_ranges: bool,
    /// How often the caches were emptied.
    pub flushes: u32,
}

/// The interrupt controller's registers: its base, and those it has
/// as registers once it is in that mode.
pub fn controllers(number: u32) -> bool {
    number == apic::msr::BASE || number == apic::msr::DEADLINE || (0x800..0x900).contains(&number)
}

/// The registers [`columen_hal::x86_64::alike`] compares, but the page
/// attribute table.
pub fn compared(number: u32) -> bool {
    use columen_hal::x86_64::alike::msr;
    number == msr::REVISION
        || number == msr::CAPABILITY
        || number == msr::DEFAULT
        || msr::FIXED.contains(&number)
        || (msr::VARIABLE..msr::VARIABLE + 64).contains(&number)
}

/// The microcode's revision and the memory type ranges as firmware
/// sets them on a small machine: two variable ranges, the fixed
/// ones, everything else written back.
pub fn usual_ranges() -> std::collections::BTreeMap<u32, u64> {
    use columen_hal::x86_64::alike::msr;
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
pub const CALLS: syscall::Entries = syscall::Entries {
    call: paging::IMAGE + 0x2000,
    call_32: paging::IMAGE + 0x2040,
};

/// Where the machine's entry code for vector 0 is, and how far apart
/// the vectors' are.
pub const ENTRY: u64 = paging::IMAGE + 0x400;
pub const ENTRY_EACH: u64 = 16;

pub const WAYS_IN: [u32; 8] = [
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
            n if compared(n) && n != columen_hal::x86_64::alike::msr::CAPABILITY => {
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
        // Those after them are of steps of zeroing.
        let later = n.saturating_sub(2) as u64 * self.step_takes;
        self.times[n.min(2)] + later
    }
    fn reload_root(&mut self) {
        self.reloads += 1;
        self.stores_at_reload = self.memory.stores.borrow().len();
    }
    fn entry(&self, vector: u8) -> u64 {
        ENTRY + u64::from(vector) * ENTRY_EACH
    }
    fn spare(&self) -> bool {
        self.spare
    }
    fn state(&self) -> (u64, u64) {
        self.state
    }
    fn counter(&mut self) -> u64 {
        let Some((_, hz, step)) = self.power else {
            return 0;
        };
        self.clock_looks.set(self.clock_looks.get() + 1);
        self.nanos.set(self.nanos.get() + step);
        (u128::from(self.nanos.get()) * u128::from(hz) / 1_000_000_000) as u64
    }
}
impl columen_kernel::x86_64::Platform for Machine {
    fn msr_if_there(&self, number: u32) -> Option<u64> {
        match (number, self.secret) {
            (0x10a, Some((says, _, _))) => return Some(says),
            (0x1b01, Some((_, held, _))) => return held,
            _ => {}
        }
        Some(control::Registers::msr(self, number))
    }
    fn set_msr_if_taken(
        &mut self,
        which: columen_hal::x86_64::features::Refusable,
        value: u64,
    ) -> bool {
        if let (0x1b01, Some((_, held, kept))) = (which.number(), self.secret.as_mut()) {
            if *kept == Written::Kept {
                *held = Some(value);
            }
            return *kept != Written::Refused;
        }
        control::Registers::set_msr(self, which.number(), value);
        true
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
                    | 1 << 25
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
            7 => [
                0,
                1 << 0 | 1 << 7 | 1 << 16 | 1 << 18 | 1 << 20,
                1 << 2,
                if self.secret.is_some() { 1 << 29 } else { 0 },
            ],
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
    fn flush_caches(&mut self) {
        self.flushes += 1;
    }
    fn load_tables(&mut self, segments: u64, interrupts: u64) {
        let stores = self.memory.stores.borrow().len();
        self.loaded.push((segments, interrupts, stores));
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
    fn calls(&self) -> syscall::Entries {
        CALLS
    }
}

pub const HANDOVER: u64 = 0x9000;
pub const MAP: u64 = 0xa000;
pub const ROOT_TABLE: u64 = 0x7_0000;
/// The bytes of loader data the page tables are built in.
pub const TABLES: u64 = 0x3_0000;
/// Where the kernel's image and stack are, as far as the tables say.
pub const IMAGE_AT: u64 = 0x20_0000;
pub const ACPI: u64 = 0xe_0000;
pub const DIRECT: u64 = 4 * HUGE;
pub const IO_APIC: u64 = 0xfec0_0000;
pub const LOCAL_APIC: u64 = 0xfee0_0000;

pub fn region(base: u64, bytes: u64, kind: u32) -> Region {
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
pub fn usual_map() -> Vec<Region> {
    vec![
        region(0, 0xa_0000, CONVENTIONAL),
        region(ROOT_TABLE, TABLES, 2),
        region(0x10_0000, 0x7f0_0000, CONVENTIONAL),
        region(ACPI, 0x1_0000, 9),
        region(0x1000_0000, 0x800_0000, CONVENTIONAL),
        region(0xfeb0_0000, 0x50_0000, CONVENTIONAL),
    ]
}

pub fn sum(b: &[u8]) -> u8 {
    b.iter().fold(0u8, |a, x| a.wrapping_add(*x))
}

pub fn table(signature: &[u8; 4], body: &[u8]) -> Vec<u8> {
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
pub fn processors_table(processors: u8, io_apic: u64) -> Vec<u8> {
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
pub fn firmware(memory: &Memory, processors: u8, madt: bool) {
    firmware_with(memory, processors, madt, &[]);
}

pub fn firmware_with(memory: &Memory, processors: u8, madt: bool, others: &[Vec<u8>]) {
    firmware_at(memory, ACPI, processors, madt, others);
}

/// The same tables from `base` on.
pub fn firmware_at(memory: &Memory, base: u64, processors: u8, madt: bool, others: &[Vec<u8>]) {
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
pub struct Loader {
    pub memory: Memory,
    pub next: u64,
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
pub fn tables(memory: &Memory, map: &[Region]) {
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
pub fn upper_half(memory: &Memory) -> Vec<u64> {
    (256..512)
        .map(|i| memory.load(ROOT_TABLE + i * 8))
        .collect()
}

/// The kernel's half as it is now, which is as it was `before` the
/// boot but for the one entry the device region hangs at: the boot
/// made that.
pub fn kept_half(memory: &Memory, before: &[u64]) -> Vec<u64> {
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
pub fn own_region_entry(memory: &Memory) -> u64 {
    let table = memory.load(ROOT_TABLE + 511 * 8) & paging::bit::ADDRESS;
    table + (paging::OWN >> 30 & 0x1ff) * 8
}

pub fn machine(map: &[Region], processors: u8) -> Machine {
    machine_with_tables_at(map, processors, ACPI)
}

/// A machine whose firmware keeps its tables from `acpi` on.
pub fn machine_with_tables_at(map: &[Region], processors: u8, acpi: u64) -> Machine {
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
        step_takes: 0,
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
        secret: None,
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

pub fn run(m: &mut Machine) -> (Result<Booted<Memory>, Stopped>, String) {
    let mut log = String::new();
    let r = boot(m, &mut log, HANDOVER);
    (r, log)
}

pub fn free_of(map: &[Region]) -> Free {
    let mut free = Free::from_map(map).unwrap();
    free.keep_out(LOCAL_APIC, 0x1000).unwrap();
    free.keep_out(IO_APIC, 0x1000).unwrap();
    free
}

pub const IOMMU_ECAM: u64 = 0xe000_0000;
pub const IOMMU_UNIT: u64 = 0xfeb8_0000;

/// One block of the IVRS: a unit with its registers at `base`, its
/// own function `function`, standing before the functions from
/// `first` to `last`.
pub fn ivhd(base: u64, function: u16, (first, last): (u16, u16)) -> Vec<u8> {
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
pub fn machine_with_iommus(blocks: &[Vec<u8>]) -> Machine {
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

pub fn one_iommu() -> Machine {
    machine_with_iommus(&[ivhd(IOMMU_UNIT, 2, (0, 0xffff))])
}
