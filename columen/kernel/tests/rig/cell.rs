//! The first cell of a machine of [`super`], about to run on core 0
//! ([`runs`]), and the ways its program enters the kernel
//! ([`Runs::enter`], [`Runs::call`]).

use super::*;
use columen_abi::ports::Width;
use columen_abi::x86_64::{CAPABILITY, INFO as HEADER, TRAP};
use columen_abi::{Error, MessageInfo, Method, ObjectType, SlotAddr, Trap};
use columen_core::{Hardware, Header, Mem};
use columen_hal::x86_64::ports::Kept;
use columen_hal::x86_64::registers;
use columen_hal::x86_64::{Cpu, Setup, TopTable};
use columen_kernel::call::{self, Went};
use columen_kernel::first::{self, Cell};
use columen_kernel::trap::Entry;

/// Where the test's loader leaves the root task's file: in its
/// own memory, above the tables.
pub const FILE: u64 = 0x9_0000;
pub const LOW: u64 = first::IMAGE_LOW;
pub const ENTRY: u64 = LOW + 0x40;

/// A segment: flags, address, bytes in the file, bytes in memory.
pub type Part = (u32, u64, Vec<u8>, u64);

pub fn elf(entry: u64, parts: &[Part]) -> Vec<u8> {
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

pub fn pattern(seed: u8, bytes: usize) -> Vec<u8> {
    (0..bytes)
        .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) | 1)
        .collect()
}

/// Code of a page and a half, a hole of a page, a third of a page
/// to read, and data of a page and five bytes with zeros after it
/// up to five pages.
pub fn parts() -> Vec<Part> {
    vec![
        (5, LOW, pattern(1, 0x1800), 0x1800),
        (4, LOW + 0x3000, pattern(2, 0x234), 0x234),
        (6, LOW + 0x4000, pattern(3, 0x1005), 0x5000),
    ]
}

/// A machine whose loader carried `file`, booted.
pub fn booted(file: &[u8]) -> (Machine, Booted<Memory>, String) {
    let (m, b, log) = booted_at(file, FILE, 3);
    (m, b.unwrap_or_else(|e| panic!("{e:?}\n{log}")), log)
}

/// The same with the file at `at` and this many processors.
pub fn booted_at(
    file: &[u8],
    at: u64,
    processors: u8,
) -> (Machine, Result<Booted<Memory>, Stopped>, String) {
    booted_in(machine(&usual_map(), processors), file, at)
}

/// The same on a machine that is given.
pub fn booted_in(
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
pub struct Loads {
    pub roots: Vec<(u32, Option<u64>)>,
    pub registers: Vec<(u32, u64)>,
    pub woken: Vec<u64>,
    pub delivered: Vec<(u32, u64, Result<u64, Error>)>,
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
    fn load_root<M: Mem>(&mut self, mem: &M, core: u32, root: Option<(Header, Header)>) {
        self.roots
            .push((core, root.map(|(_, r)| r.body(mem).unwrap().raw())));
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
    fn deliver<M: Mem>(&mut self, _: &M, core: u32, thread: Header, answer: Result<u64, Error>) {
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
pub type Real = columen_hal::x86_64::Machine<NoCpu>;
pub struct NoCpu;

pub fn real() -> Real {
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
            least: 0,
            ports: Kept::ALWAYS,
        },
    )
    .unwrap()
}

impl columen_hal::x86_64::Cpu for NoCpu {
    fn write_root(&mut self, _: columen_hal::x86_64::TopTable) {}
    fn read_root(&self) -> u64 {
        0
    }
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
    fn port_in(&mut self, _: u16, _: Width) -> u32 {
        0
    }
    fn port_out(&mut self, _: u16, _: Width, _: u32) {}
}

pub const ADDRESS: u64 = 0x000f_ffff_ffff_f000;

/// Every page a program can reach from the top table at `top`,
/// found by reading every entry of every table: address, and what
/// a walk as the processor makes it finds there.
pub fn reachable(memory: &Memory, top: u64) -> Vec<(u64, paging::Found)> {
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

pub fn bytes_at(memory: &Memory, phys: u64, bytes: usize) -> Vec<u8> {
    (0..bytes as u64)
        .map(|i| (memory.load((phys + i) & !7) >> (((phys + i) & 7) * 8)) as u8)
        .collect()
}

/// What the test expects at an address.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum To {
    Run,
    Read,
    Write,
}

pub fn built() -> (Machine, Booted<Memory>, Cell, Vec<u8>) {
    let file = elf(ENTRY, &parts());
    let (m, mut b, _) = booted(&file);
    let cell = first::build_from(&mut b, m.words(), m.direct(), &mut real()).unwrap();
    (m, b, cell, file)
}

/// The capability in a slot of the root CNode.
pub fn cap(b: &Booted<Memory>, index: u32) -> Option<columen_core::CapWord> {
    let at = b
        .kernel
        .slot(SlotName {
            cnode: b.root,
            index,
        })
        .ok()?;
    b.kernel.cap(at).unwrap()
}

thread_local! {
    /// What the processor's count of time reads, for the test
    /// that runs on this thread.
    pub static NOW: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// How far that count goes on at each reading of it: the
    /// time the kernel itself takes.
    pub static STEP: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A processor over the machine's memory that writes down the
/// top tables it is given and the pages it is told to forget.
pub struct Wired {
    pub memory: Memory,
    pub roots: Vec<u64>,
    pub pages: Vec<u64>,
    pub msrs: Vec<(u32, u64)>,
    pub fills: u32,
    pub refuses: bool,
    /// The registers of the machine's units and configuration
    /// space, on a machine that has an IOMMU.
    pub wires: Option<super::Wires>,
    /// The accesses to I/O ports: the port, how wide, and what was
    /// written. What is read is the port's number, twice.
    pub ports: Vec<(u16, Width, Option<u32>)>,
}

impl Wired {
    pub fn wires(&self) -> super::Wires {
        self.wires.clone().expect("this machine has no unit")
    }
}

impl Cpu for Wired {
    fn write_root(&mut self, table: TopTable) {
        self.roots.push(table.address());
    }
    fn read_root(&self) -> u64 {
        self.roots.last().copied().unwrap_or(0)
    }
    fn forget_page(&mut self, at: u64) {
        self.pages.push(at);
    }
    fn write_msr(&mut self, msr: u32, value: u64) {
        self.msrs.push((msr, value));
    }
    // The deadline of the timer, as it was last set; nothing else
    // reads as what was written.
    fn read_msr(&self, msr: u32) -> u64 {
        let set = self.msrs.iter().rev().find(|(m, _)| *m == msr);
        set.map_or(0, |(_, value)| {
            if matches!(msr, 0x6e0 | 0x827) {
                *value
            } else {
                0
            }
        })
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
    fn port_in(&mut self, port: u16, width: Width) -> u32 {
        self.ports.push((port, width, None));
        let all = u32::from(port) << 16 | u32::from(port);
        match width {
            Width::One => all & 0xff,
            Width::Two => all & 0xffff,
            Width::Four => all,
        }
    }
    fn port_out(&mut self, port: u16, width: Width, value: u32) {
        self.ports.push((port, width, Some(value)));
    }
}

pub type Hw = columen_hal::x86_64::Machine<Wired>;
pub const KERNEL_ROOT: u64 = 0x7fff_0000;
pub const CALL_FROM: u64 = first::TRAP_PAGE + 2;

/// The first cell on core 0 of a machine, about to leave for it.
pub struct Runs {
    pub m: Machine,
    pub b: Booted<Memory>,
    pub cell: Cell,
    pub hw: Hw,
    pub top: u64,
    /// How many processors the machine has.
    pub cores: u32,
}

pub fn runs() -> Runs {
    runs_on(true)
}

/// The same on a processor that has the predictor's command or,
/// as a smoke build runs, has it not.
pub fn runs_on(barrier: bool) -> Runs {
    let (m, b, cell, _) = built();
    runs_in(m, b, cell, barrier, &[0, 1, 2])
}

/// The same on a machine with an IOMMU, two processors and three
/// functions behind the unit: the machine the core runs on is
/// made with the units, the functions and the watched words the
/// boot kept, as the image makes it, and reaches the unit's
/// registers and configuration space.
pub fn runs_with_an_iommu() -> Runs {
    let file = elf(ENTRY, &parts());
    let (m, b, log) = booted_in(super::one_iommu(), &file, FILE);
    let mut b = b.unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    let cell = first::build_from(&mut b, m.words(), m.direct(), &mut real()).unwrap();
    runs_in(m, b, cell, true, &[0, 1])
}

pub fn runs_in(
    m: Machine,
    mut b: Booted<Memory>,
    cell: Cell,
    barrier: bool,
    cores: &[u32],
) -> Runs {
    let started = b.facts.started;
    let (units, functions, watches, interrupts) = columen_kernel::iommu::driven(started.as_ref());
    let cpu = Wired {
        memory: m.memory.clone(),
        roots: Vec::new(),
        pages: Vec::new(),
        msrs: Vec::new(),
        fills: 0,
        refuses: false,
        wires: started.is_some().then(|| m.wires.clone()),
        ports: Vec::new(),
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
            least: 0,
            ports: b.facts.ports,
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
    pub fn slot(&self, is: impl Fn(&columen_core::CapWord) -> bool) -> u32 {
        let found: Vec<u32> = (0..self.b.told.free_slots.1)
            .filter(|i| cap(&self.b, *i).is_some_and(|c| is(&c)))
            .collect();
        let [one] = found[..] else {
            panic!("{found:?}")
        };
        one
    }

    pub fn thread_slot(&self) -> u32 {
        self.slot(|c| c.kind == ObjectType::Thread)
    }

    /// The slot of the frame mapped at `at`.
    pub fn frame_slot(&self, at: u64) -> u32 {
        let phys = reachable(&self.m.memory, self.top)
            .iter()
            .find(|(a, _)| *a == at)
            .unwrap()
            .1
            .phys;
        let mem = self.b.kernel.mem();
        self.slot(|c| {
            c.kind == ObjectType::Frame && c.object.body(mem).is_ok_and(|body| body.raw() == phys)
        })
    }

    /// The thread enters at the instruction before `after` with
    /// these registers; what became of it, and the registers it
    /// has then, if any are the machine's.
    pub fn enter(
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
    pub fn enter_with(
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
        if !matches!(went, Went::Waiting(_)) {
            self.hw.leaves();
        }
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
    pub fn wake(&mut self) {
        assert_eq!(self.b.kernel.is_idle(0), Ok(true));
        assert_eq!(self.b.kernel.serve(0, &mut self.hw), Ok(true));
        assert_eq!(self.b.kernel.is_idle(0), Ok(false));
    }

    /// A call of a method on the capability in `slot`, from the
    /// trap page: the status the thread gets.
    pub fn method(&mut self, slot: u32, method: Method, words: u8) -> (Went, u64) {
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
    pub fn call(&mut self, slot: u32, method: Method, words: &[u64]) -> u64 {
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
    pub fn free(&self, count: usize) -> Vec<u32> {
        let (from, to) = self.b.told.free_slots;
        let free: Vec<u32> = (from..to)
            .rev()
            .filter(|i| cap(&self.b, *i).is_none())
            .take(count)
            .collect();
        assert_eq!(free.len(), count);
        free
    }

    pub fn mapped(&self, at: u64) -> Option<paging::Found> {
        reachable(&self.m.memory, self.top)
            .iter()
            .find(|(a, _)| *a == at)
            .map(|(_, found)| *found)
    }
}

pub fn error(e: Error) -> u64 {
    u64::from(e.raw())
}

pub fn root(slot: u32) -> u64 {
    SlotAddr::root(slot).raw()
}
