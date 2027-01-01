//! The first program on arm64, on a host: built by the same calls as
//! on x86-64 over arm64's page tables, begun with arm64's registers,
//! and its entries answered in arm64's places
//! (`columen_kernel::aarch64::user`).

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::as_conversions,
    clippy::unreachable
)]

use columen_abi::aarch64 as abi;
use columen_abi::boot::{Info, Object, What};
use columen_abi::ports::Width;
use columen_abi::{Error, MessageInfo, Method, ObjectType, SlotAddr, Trap};
use columen_core::{
    Aarch64, GroupSet, Hardware, Header, Irq, Mem, Order, Owned, Phys, SlotName, THREAD_REGISTERS,
};
use columen_hal::aarch64::fdt::{Ranges, Tree, SEED};
use columen_hal::aarch64::registers::{Features, Refused, Registers, DIT, NZCV, USER_END};
use columen_hal::aarch64::trap::{self, Again, Retry};
use columen_hal::ram::Words;
use columen_kernel::aarch64::boot::{boot, Booted, Given};
use columen_kernel::call::{self, Enters, Entry, Interrupt, Went, Why};
use columen_kernel::first::{self, Cell as First};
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

/// What the processor has here: even timing.
const ABLE: Features = Features {
    dit: true,
    ssbs: false,
    mte: false,
    bti: false,
};

/// One core's hardware: the registers of the thread that is on it, the
/// table it walks from, and what it was asked for.
#[derive(Default)]
struct Hw {
    registers: Option<Registers>,
    root: Option<u64>,
    handled: u32,
    retry: Retry,
    disagreed: u32,
}

impl Hardware for Hw {
    fn interrupt(&mut self, _: u64) {}
    fn forget<M: Mem>(&mut self, _: &M, _: u32, _: Header, _: u64, _: u8) {}
    fn forget_space<M: Mem>(&mut self, _: &M, _: u32, _: Header) {}
    fn device_forget<M: Mem>(&mut self, _: &M, _: Header, _: &GroupSet, _: u64, _: u8) {}
    fn device_forget_domain<M: Mem>(&mut self, _: &M, _: Header, _: &GroupSet) {}
    fn device_set<M: Mem>(&mut self, _: &M, _: u16, _: Option<(Header, Header)>) {}
    fn device_wait(&mut self, _: u64) {}
    fn load_root<M: Mem>(&mut self, mem: &M, _: u32, root: Option<(Header, Header)>) {
        self.root = root.map(|(_, r)| r.body(mem).unwrap().raw());
    }
    fn load_registers<M: Mem>(&mut self, mem: &M, _: u32, thread: Header) {
        let at = thread.body(mem).unwrap().raw() + THREAD_REGISTERS;
        let words =
            core::array::from_fn(|i| mem.load(Phys::new(at + i as u64 * 8).unwrap()).unwrap());
        self.registers = Some(Registers::from_words(&words));
    }
    fn unload_registers<M: Mem>(&mut self, _: &M, _: u32, _: Option<Header>) {
        self.registers = None;
    }
    fn wake(&mut self, _: u64) {}
    fn deliver<M: Mem>(&mut self, _: &M, _: u32, _: Header, _: Result<u64, Error>) {}
    fn timer(&mut self, _: u32, _: Option<u64>) {}
    fn retime(&mut self, _: u64) {}
    fn registers_ok(words: &[u64]) -> bool {
        words.len() == 35 && words[31] < USER_END && words[32] < USER_END
    }
    fn irq_set(&mut self, _: &Irq, _: bool) {}
    fn irq_forget(&mut self, _: &Irq) {}
}

impl Enters for Hw {
    type Registers = Registers;
    fn able(&self) -> Features {
        ABLE
    }
    fn runs_again(&mut self, asked: Option<(u64, u64, u64, bool)>) -> bool {
        let Some((thread, at, address, reaches)) = asked else {
            self.retry.other();
            return false;
        };
        match self.retry.judge(thread, at, address, reaches) {
            Again::Run => true,
            Again::Report => false,
            Again::Disagree => {
                self.disagreed += 1;
                false
            }
        }
    }
    fn time(&self) -> u64 {
        1
    }
    fn counter_stands(&mut self) -> bool {
        true
    }
    fn registers_mut(&mut self) -> Option<&mut Registers> {
        self.registers.as_mut()
    }
    fn handled(&mut self) {
        self.handled += 1;
    }
    fn path_stands(&mut self, _: u16) -> bool {
        true
    }
    fn answered(&self) -> u64 {
        0
    }
    fn port_read(&mut self, _: u16, _: Width) -> Option<u32> {
        None
    }
    fn port_write(&mut self, _: u16, _: Width, _: u32) -> bool {
        false
    }
    fn units_spoke(&mut self) -> GroupSet {
        unreachable!()
    }
    fn device_begins(&mut self, _: u16) {}
    fn refusals(&mut self, _: u16) -> u64 {
        0
    }
    fn refused_address(&mut self, _: u16) -> u64 {
        0
    }
}

/// Where the root task's file is: in the 2 MiB kept for the image.
const FILE: u64 = 0x4010_0000;
const ENTRY: u64 = first::IMAGE_LOW + 0x40;
/// Where the program is after the trap page's `SVC`.
const AFTER: u64 = first::TRAP_PAGE + 4;

/// A program of one page that is run, for the machine numbered `machine`.
fn elf(machine: u16) -> Vec<u8> {
    let mut f = vec![0u8; 120];
    f[..7].copy_from_slice(&[0x7f, b'E', b'L', b'F', 2, 1, 1]);
    let code = [0x5au8; 0x100];
    for (at, bytes) in [
        (16, &2u16.to_le_bytes()[..]),
        (18, &machine.to_le_bytes()),
        (24, &ENTRY.to_le_bytes()),
        (32, &64u64.to_le_bytes()),
        (54, &56u16.to_le_bytes()),
        (56, &1u16.to_le_bytes()),
        (64, &1u32.to_le_bytes()),
        (68, &5u32.to_le_bytes()),
        (72, &120u64.to_le_bytes()),
        (80, &first::IMAGE_LOW.to_le_bytes()),
        (96, &(code.len() as u64).to_le_bytes()),
        (104, &(code.len() as u64).to_le_bytes()),
    ] {
        f[at..at + bytes.len()].copy_from_slice(bytes);
    }
    f.extend(code);
    f
}

struct Runs {
    memory: Memory,
    b: Booted<Memory>,
    hw: Hw,
    cell: First,
}

/// A booted machine whose loader left `file`.
fn booted(file: &[u8]) -> (Memory, Booted<Memory>) {
    let mut m = Machine {
        memory: Memory::default(),
        next: Some(0x1234_5678_9abc_def1),
        now: 9,
        offs: 0,
    };
    let tree = tree(SEED);
    let mut free = Ranges::none();
    free.push(0x4020_0000, (64 << 20) - (2 << 20) - 0x1000)
        .unwrap();
    let given = Given {
        tree: &tree,
        free: &free,
        mpidr: 0x8000_0000,
        rate: 24_000_000,
        generator: true,
        fenced: &[Owned {
            base: Phys::new(0x0800_0000).unwrap(),
            bytes: 0x1_0000,
        }],
        times: [3, 4],
        kept: &[],
        devices: columen_kernel::aarch64::boot::Devices::NONE,
    };
    let mut log = String::new();
    let mut b = boot(&mut m, &mut log, &given).unwrap_or_else(|e| panic!("{e:?}\n{log}"));
    for (n, word) in file.chunks(8).enumerate() {
        let mut bytes = [0; 8];
        bytes[..word.len()].copy_from_slice(word);
        m.memory
            .store(FILE + n as u64 * 8, u64::from_le_bytes(bytes));
    }
    b.told.task = Some((FILE, file.len() as u64));
    (m.memory, b)
}

/// The first program, about to run on core 0.
fn runs() -> Runs {
    let (memory, mut b) = booted(&elf(183));
    let mut hw = Hw::default();
    let cell = first::build_from(&mut b, memory.clone(), 1 << 40, &mut hw).unwrap();
    assert_eq!(b.kernel.look_again(0, &mut hw), Ok(true));
    Runs {
        memory,
        b,
        hw,
        cell,
    }
}

impl Runs {
    /// The program enters at `at` with these registers changed.
    fn enter(&mut self, entry: Entry, at: u64, set: &[(abi::Register, u64)]) -> Went {
        let r = self.hw.registers.as_mut().unwrap();
        r.instruction = at;
        for (register, value) in set {
            r.general[usize::from(register.raw())] = *value;
        }
        call::entered(&mut self.b.kernel, &mut self.hw, 0, 1, entry, |_, _| false).unwrap()
    }

    fn get(&self, register: abi::Register) -> u64 {
        self.hw.registers.unwrap().general[usize::from(register.raw())]
    }

    /// A call of `method` on the capability at `on`, made in the trap
    /// page: the status.
    fn call(&mut self, on: u32, method: Method, words: &[u64]) -> u64 {
        let info = MessageInfo::new(method.raw(), words.len() as u8, 0).unwrap();
        let mut set = vec![
            (abi::TRAP, Trap::Call.raw()),
            (abi::CAPABILITY, root(on)),
            (abi::INFO, info.raw()),
            (abi::TIMEOUT, 0),
        ];
        set.extend(abi::WORDS.into_iter().zip(words.iter().copied()));
        assert_eq!(
            self.enter(Entry::Call, AFTER, &set),
            Went::Back,
            "{method:?}"
        );
        self.get(abi::TRAP)
    }

    fn slot(&self, kind: ObjectType) -> u32 {
        (0..self.b.told.free_slots.1)
            .find(|i| self.cap(*i).is_some_and(|c| c == kind))
            .unwrap()
    }

    fn cap(&self, index: u32) -> Option<ObjectType> {
        let name = SlotName {
            cnode: self.b.root,
            index,
        };
        let at = self.b.kernel.slot(name).ok()?;
        self.b.kernel.cap(at).unwrap().map(|c| c.kind)
    }

    fn free(&self) -> u32 {
        let (first, end) = self.b.told.free_slots;
        (first..end).find(|i| self.cap(*i).is_none()).unwrap()
    }

    /// The entry of the last table for `at`, as the processor walks.
    fn walk(&self, at: u64) -> u64 {
        let mut table = self.hw.root.unwrap();
        for shift in [39, 30, 21] {
            let entry = self.memory.load(table + (at >> shift & 511) * 8);
            assert_eq!(entry & 3, 3, "no table for {at:#x} at {shift}");
            table = entry & 0xffff_ffff_f000;
        }
        self.memory.load(table + (at >> 12 & 511) * 8)
    }

    /// The word a program would read there.
    fn word(&self, at: u64) -> u64 {
        let entry = self.walk(at);
        assert_eq!(entry & 3, 3, "nothing at {at:#x}");
        self.memory.load((entry & 0xffff_ffff_f000) + (at & 0xff8))
    }
}

fn root(index: u32) -> u64 {
    SlotAddr::root(index).raw()
}

fn error(e: Error) -> u64 {
    u64::from(e.raw())
}

/// The program is where the calls of any holder of the root CNode put
/// it: its registers are a function's that was called with the boot
/// information, its image, its stubs and its stack are mapped as each
/// is for, and the stubs are arm64's.
#[test]
fn the_first_program_of_arm64_begins_as_a_function_that_was_called() {
    let w = runs();
    let r = w.hw.registers.unwrap();
    let mut general = [0; 31];
    general[0] = first::INFO;
    assert_eq!(
        r,
        Registers {
            general,
            stack: first::STACK_TOP,
            instruction: ENTRY,
            state: DIT,
            thread: 0,
        }
    );
    assert_eq!(w.cell.entry, ENTRY);
    assert_eq!(w.word(ENTRY), 0x5a5a_5a5a_5a5a_5a5a);
    assert_eq!(w.word(first::TRAP_PAGE), 0xd65f_03c0_d400_0001);
    assert_eq!(w.word(first::TRAP_PAGE + 0xff8), 0xd420_0000_d420_0000);
    // `AP[2:1]` and `UXN`: run and never written, written and never run.
    for (at, writes, runs) in [
        (ENTRY, false, true),
        (first::TRAP_PAGE, false, true),
        (first::STACK, true, false),
        (first::SEED, true, false),
        (first::INFO, false, false),
    ] {
        let entry = w.walk(at);
        assert_eq!(entry >> 6 & 1, 1, "{at:#x} is a program's");
        assert_eq!(entry >> 7 & 1 == 0, writes, "{at:#x} is written");
        assert_eq!(entry >> 54 & 1 == 0, runs, "{at:#x} is run");
        assert_eq!(entry >> 53 & 1, 1, "{at:#x} is never the kernel's to run");
    }
}

/// A machine without I/O ports gives its first program no capability
/// to them, and the boot information names none: the slot they have
/// elsewhere is empty. The objects beside them are all there.
#[test]
fn the_first_program_of_arm64_is_given_no_ports() {
    let w = runs();
    let word = |n: u64| w.word(first::INFO + n * 8);
    let header: Vec<u64> = (0..16).map(word).collect();
    let words: Vec<u64> = (0..Info::length(&header).unwrap() as u64)
        .map(word)
        .collect();
    let info = Info::read(&words).unwrap();
    let named: Vec<What> = info.entries::<Object>().filter_map(|o| o.what()).collect();
    assert!(!named.contains(&What::IoPorts));
    for there in [What::IrqControl, What::IommuControl, What::SchedControl] {
        assert!(named.contains(&there), "{there:?}");
    }
    assert_eq!(w.b.told.io_ports, None);
    let held = |kind| (0..4096).any(|i| w.cap(i) == Some(kind));
    assert!(!held(ObjectType::IoPorts));
    assert!(held(ObjectType::IrqControl));
}

/// An image for the other architecture is none.
#[test]
fn an_image_for_another_machine_is_refused() {
    let (memory, mut b) = booted(&elf(62));
    assert_eq!(
        first::build_from(&mut b, memory, 1 << 40, &mut Hw::default()),
        Err(first::Refused::Image(columen_hal::elf::Error::NotOurs))
    );
}

/// A call's words are read and its answer written where arm64's ABI has
/// them, every other register is left as it was, and the program goes
/// on after the `SVC`.
#[test]
fn a_call_is_read_and_answered_in_arm64_s_registers() {
    let mut w = runs();
    for n in 0..31 {
        w.hw.registers.as_mut().unwrap().general[n] = 0x1000 + n as u64;
    }
    let before = w.hw.registers.unwrap();
    let set = [(abi::TRAP, Trap::Yield.raw())];
    assert_eq!(w.enter(Entry::Call, AFTER, &set), Went::Back);
    let mut after = before;
    after.instruction = AFTER;
    after.general[7] = 0;
    assert_eq!(w.hw.registers, Some(after));
    // A frame of its own, by the message words `x4` on.
    let (from, frame) = (w.cell.from, w.free());
    let kind = u64::from(ObjectType::Frame.raw());
    assert_eq!(
        w.call(from, Method::UntypedRetype, &[kind, 12, root(frame)]),
        0
    );
    assert_eq!(w.cap(frame), Some(ObjectType::Frame));
    assert_eq!(
        w.call(from, Method::UntypedRetype, &[0xff, 12, root(frame)]),
        error(Error::BadArgument)
    );
    // A call that answers with a word: in `x4`, with a header in `x1`.
    let control = w.b.told.controls[0];
    assert_eq!(w.call(control, Method::SchedControlInterruptTime, &[0]), 0);
    assert_eq!(w.get(abi::INFO), MessageInfo::new(0, 1, 0).unwrap().raw());
    assert_eq!(w.get(abi::WORDS[0]), 0);
    // A number that is none.
    let set = [(abi::TRAP, 99)];
    assert_eq!(
        w.enter(Entry::Call, AFTER, &set),
        Went::Fault(Why::NoSuchTrap(99))
    );
}

/// The `SVC` is four bytes long: made anywhere but in the trap page it
/// is a fault, and one that begins in the last word of the page is
/// still in it. No program can ask for such a trap to be sent on.
#[test]
fn a_trap_is_one_of_four_bytes_in_the_trap_page() {
    let set = [(abi::TRAP, Trap::Yield.raw())];
    for (at, went) in [
        (AFTER, Went::Back),
        (first::TRAP_PAGE + 0x1000, Went::Back),
        (first::TRAP_PAGE + 2, Went::Fault(Why::TrapOutsideTrapPage)),
        (first::TRAP_PAGE, Went::Fault(Why::TrapOutsideTrapPage)),
        (ENTRY, Went::Fault(Why::TrapOutsideTrapPage)),
    ] {
        let mut w = runs();
        assert_eq!(w.enter(Entry::Call, at, &set), went, "{at:#x}");
    }
    let mut w = runs();
    let space = w.slot(ObjectType::AddressSpace);
    let frame = w.slot(ObjectType::Frame);
    assert_eq!(
        w.call(space, Method::AddressSpaceSetTrapPage, &[root(frame), 0x40]),
        error(Error::Unsupported)
    );
    // Nothing was registered by that: a trap of another system's program
    // is the program's fault to hear of, told at the `SVC`, whatever its
    // number says, and it is not answered.
    let set = [(abi::TRAP, 4)];
    let before = w.hw.registers.unwrap().general;
    let why = Why::TrapOutsideTrapPage;
    assert_eq!(w.enter(Entry::Call, ENTRY + 4, &set), Went::Fault(why));
    let mut left = w.hw.registers.unwrap();
    assert_eq!((left.instruction, left.general[7]), (ENTRY + 4, 4));
    left.general[7] = before[7];
    assert_eq!(left.general, before);
    let told = call::faulted(&mut w.b.kernel, &mut w.hw, 0, why).unwrap();
    assert!(told.unheard.is_some(), "it stops, and somebody hears of it");
}

/// What the entry says of an abort is told in the ABI's words, at the
/// instruction that faulted; a trap that was none is told at the `SVC`.
#[test]
fn a_fault_is_told_in_arm64_s_words() {
    use columen_kernel::user::{Meant, Registers as _};
    let abort = |status: u64| abi::CAUSE | 0x24 | status << 32;
    let meant = |word: u64, address| Registers::meant(word & 0xffff_ffff, word >> 32, address);
    use columen_abi::Fault as F;
    assert_eq!(
        meant(abort(0b1111), 0x1000),
        Meant {
            kind: F::Page,
            address: 0x1000,
            error: 0b1111,
            cause: abi::CAUSE | 0x24,
        }
    );
    // Above every program's address nothing is said of what is there.
    let outside = meant(abort(0b1111), USER_END);
    assert_eq!((outside.error, outside.kind), (abi::OUTSIDE_ERROR, F::Page));
    for (class, status, kind) in [
        (0x00u64, 0u64, F::UndefinedInstruction),
        (0x07, 0, F::UndefinedInstruction),
        (0x0d, 0, F::Cfi),
        (0x18, 0, F::Protection),
        (0x20, 0b0111, F::Page),
        (0x24, 0b10_0001, F::Alignment),
        (0x24, 0b01_0001, F::TagMismatch),
        (0x24, 0b01_0000, F::Other),
        (0x26, 0, F::Alignment),
        (0x2c, 0, F::FloatingPoint),
        (0x3c, 0, F::Breakpoint),
    ] {
        let told = Registers::meant(abi::CAUSE | class, status, 0x77);
        assert_eq!(told.kind, kind, "{class:#x} {status:#b}");
        // Only an abort is about an address.
        let about = class == 0x20 || class == 0x24;
        assert_eq!(told.address, if about { 0x77 } else { 0 });
    }
    // Nobody hears it: the thread stops, back at the `SVC`.
    let mut w = runs();
    let set = [(abi::TRAP, 99)];
    w.enter(Entry::Call, AFTER, &set);
    assert_eq!(w.hw.registers.unwrap().instruction, AFTER);
    let told = call::faulted(&mut w.b.kernel, &mut w.hw, 0, Why::NoSuchTrap(99)).unwrap();
    assert_eq!(told.went, Went::Idle);
    assert!(told.unheard.is_some());
}

/// A fault the tables already answer is run again and nobody told, at
/// most twice in a row for one instruction (A64-9, C-SF-1); an interrupt
/// between does not begin the count anew, a trap does; one the tables do
/// not answer, or one for want of a right, is told at once.
#[test]
fn a_fault_the_tables_answer_is_run_again_but_not_for_ever() {
    let fault = |status: u64, write: bool, address| Entry::Fault {
        vector: abi::CAUSE | trap::DATA_ABORT,
        error: status | u64::from(write) << 6,
        address,
    };
    const MISSING: u64 = 0b0111;
    let told = |went| matches!(went, Went::Fault(Why::Processor { .. }));
    let mut w = runs();
    let stale = fault(MISSING, true, first::STACK);
    assert_eq!(w.enter(stale, ENTRY, &[]), Went::Back);
    assert_eq!(
        w.enter(Entry::Interrupt(Interrupt::Timer), ENTRY, &[]),
        Went::Back
    );
    assert_eq!(w.hw.handled, 1);
    assert_eq!(w.enter(stale, ENTRY, &[]), Went::Back);
    assert!(told(w.enter(stale, ENTRY, &[])));
    assert_eq!(w.hw.disagreed, 1);
    // Another instruction, and a trap, begin anew.
    for _ in 0..3 {
        assert_eq!(w.enter(stale, ENTRY, &[]), Went::Back);
        assert_eq!(w.enter(stale, ENTRY + 4, &[]), Went::Back);
    }
    assert_eq!(w.enter(stale, ENTRY + 4, &[]), Went::Back);
    let set = [(abi::TRAP, Trap::Yield.raw())];
    assert_eq!(w.enter(Entry::Call, AFTER, &set), Went::Back);
    assert_eq!(w.enter(stale, ENTRY + 4, &[]), Went::Back);
    for (status, write, address) in [
        // Not there, there but not to be written, above every program.
        (MISSING, false, first::STACK - 8),
        (MISSING, true, first::INFO),
        (MISSING, false, USER_END),
        // Want of a right is what it says.
        (0b1111, true, first::STACK),
    ] {
        let mut w = runs();
        assert!(
            told(w.enter(fault(status, write, address), ENTRY, &[])),
            "{status:#b} {address:#x}"
        );
    }
}

/// Registers a caller gives are cut to what a thread may have: no
/// address of the kernel's, and of the state only what a program can
/// set itself.
#[test]
fn registers_given_on_arm64_are_cut_or_refused() {
    // Built, and on no core yet.
    let (memory, mut b) = booted(&elf(183));
    let mut hw = Hw::default();
    let cell = first::build_from(&mut b, memory.clone(), 1 << 40, &mut hw).unwrap();
    let mut w = Runs {
        memory,
        b,
        hw,
        cell,
    };
    let thread = SlotName {
        cnode: w.b.root,
        index: w.slot(ObjectType::Thread),
    };
    w.b.kernel.suspend(thread).unwrap();
    let mut given = Registers {
        state: u64::MAX,
        instruction: ENTRY,
        ..Registers::default()
    };
    let write = |w: &mut Runs, given: &Registers| {
        first::write_registers(&mut w.b.kernel, &mut w.hw, thread, given).unwrap()
    };
    assert_eq!(write(&mut w, &given), Ok(()));
    let mut words = [0; 35];
    w.b.kernel
        .read_registers(&mut w.hw, thread, &mut words)
        .unwrap();
    assert_eq!(words[33], NZCV | DIT);
    given.instruction = USER_END;
    assert_eq!(write(&mut w, &given), Err(Refused::Instruction(USER_END)));
    given.instruction = 0;
    given.stack = u64::MAX;
    assert_eq!(write(&mut w, &given), Err(Refused::Stack(u64::MAX)));
}
