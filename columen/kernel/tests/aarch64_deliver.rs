//! Messages on arm64, on a host: a receive that waits and one that
//! meets a sender who waits each come back with the header and all six
//! register words, by the same `Hardware::deliver` as the arm64 image
//! (`columen_hal::aarch64::deliver`). The image once wrote the status
//! and the badge alone (review of 9d35af666); x86-64's are in
//! `boot.rs`. The machine is `aarch64_first.rs`'s, with registers that
//! are saved when they leave the core.

#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::panic,
    clippy::as_conversions,
    clippy::unreachable
)]

use columen_abi::aarch64 as abi;
use columen_abi::ports::Width;
use columen_abi::{Error, MessageInfo, Method, ObjectType, SlotAddr, Trap};
use columen_core::{
    Aarch64, GroupSet, Hardware, Header, Irq, Mem, Order, Owned, Phys, SlotName, THREAD_REGISTERS,
};
use columen_hal::aarch64::fdt::{Ranges, Tree, SEED};
use columen_hal::aarch64::registers::{Features, Registers, USER_END};
use columen_hal::aarch64::trap::{Again, Retry};
use columen_hal::ram::Words;
use columen_kernel::aarch64::boot::{boot, Booted, Given};
use columen_kernel::call::{self, Enters, Entry, Went};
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
    memory: Memory,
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
    fn unload_registers<M: Mem>(&mut self, mem: &M, _: u32, into: Option<Header>) {
        let (Some(r), Some(t)) = (self.registers.take(), into) else {
            return;
        };
        let at = t.body(mem).unwrap().raw() + THREAD_REGISTERS;
        for (n, word) in r.words().into_iter().enumerate() {
            self.memory.store(at + n as u64 * 8, word);
        }
    }
    fn wake(&mut self, _: u64) {}
    fn deliver<M: Mem>(&mut self, mem: &M, _: u32, thread: Header, answer: Result<u64, Error>) {
        let memory = &mut self.memory;
        columen_hal::aarch64::deliver::deliver(
            mem,
            self.registers.as_mut(),
            thread,
            answer,
            |at, word| memory.store(at, word),
        )
        .unwrap();
    }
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
    let mut hw = Hw {
        memory: memory.clone(),
        ..Hw::default()
    };
    let cell = first::build_from(&mut b, memory, 1 << 40, &mut hw).unwrap();
    assert_eq!(b.kernel.look_again(0, &mut hw), Ok(true));
    Runs { b, hw, cell }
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
}

fn root(index: u32) -> u64 {
    SlotAddr::root(index).raw()
}

/// The message both senders send: a label, six words, all of them in
/// registers.
fn sent() -> (u64, [u64; 6]) {
    let info = MessageInfo::new(0x33, 6, 0).unwrap().raw();
    (info, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66])
}

/// Of the receiver's registers, what a receive answers: the status, the
/// badge, the header and the six words.
fn answer(general: &[u64]) -> (u64, u64, u64, [u64; 6]) {
    let r = |register: abi::Register| general[usize::from(register.raw())];
    (
        r(abi::TRAP),
        r(abi::CAPABILITY),
        r(abi::INFO),
        abi::WORDS.map(r),
    )
}

#[test]
fn a_message_on_arm64_comes_with_its_header_and_all_six_words() {
    let mut w = runs();
    let (from, control) = (w.cell.from, w.b.told.controls[0]);
    let (space, cnode) = (w.slot(ObjectType::AddressSpace), w.slot(ObjectType::CNode));
    let mut made = Vec::new();
    for kind in [
        ObjectType::Thread,
        ObjectType::SchedContext,
        ObjectType::Endpoint,
        ObjectType::Reply,
    ] {
        let at = w.free();
        let kind = u64::from(kind.raw());
        assert_eq!(w.call(from, Method::UntypedRetype, &[kind, 0, root(at)]), 0);
        made.push(at);
    }
    let [other, sched, door, reply] = made[..] else {
        unreachable!()
    };
    for (on, method, words) in [
        (
            control,
            Method::SchedControlConfigure,
            vec![root(sched), columen_abi::ENDLESS, 0, 0],
        ),
        (other, Method::ThreadSetSpace, vec![root(space)]),
        (other, Method::ThreadSetRoot, vec![root(cnode)]),
        (other, Method::ThreadBindSchedContext, vec![root(sched)]),
    ] {
        assert_eq!(w.call(on, method, &words), 0, "{method:?}");
    }
    let begins = Registers {
        instruction: ENTRY,
        stack: first::STACK_TOP - 0x100,
        ..Registers::default()
    };
    let name = |index| SlotName {
        cnode: w.b.root,
        index,
    };
    let other_name = name(other);
    first::write_registers(&mut w.b.kernel, &mut w.hw, other_name, &begins)
        .unwrap()
        .unwrap();
    assert_eq!(w.call(other, Method::ThreadResume, &[]), 0);
    let (info, words) = sent();
    let receive = [
        (abi::TRAP, Trap::Recv.raw()),
        (abi::CAPABILITY, root(door)),
        (abi::SECOND, root(reply)),
        (abi::TIMEOUT, columen_abi::FOREVER),
        (abi::INFO, 0),
    ];
    let mut send = vec![
        (abi::TRAP, Trap::Send.raw()),
        (abi::CAPABILITY, root(door)),
        (abi::INFO, info),
    ];
    send.extend(abi::WORDS.into_iter().zip(words));

    // A receive that waits: the other thread runs and sends, and
    // yields; this one is put on the core again with the message.
    let yields = [(abi::TRAP, Trap::Yield.raw())];
    assert_eq!(w.enter(Entry::Call, AFTER, &receive), Went::Back);
    assert_eq!(w.hw.registers.unwrap().instruction, ENTRY, "the other runs");
    assert_eq!(w.enter(Entry::Call, AFTER, &send), Went::Back);
    assert_eq!(w.enter(Entry::Call, AFTER, &yields), Went::Back);
    let back = w.hw.registers.unwrap();
    assert_eq!(back.general[0..1], [0], "the badge of an unminted door");
    assert_eq!(
        answer(&back.general),
        (0, 0, info, words),
        "a receive that waited"
    );

    // This one yields, and the other calls with nobody to take it.
    // Then it runs again and its receive meets that sender: the
    // message is put on the core at once.
    let mine = |w: &Runs| w.hw.registers.unwrap().stack != begins.stack;
    assert!(mine(&w), "this one runs");
    assert_eq!(w.enter(Entry::Call, AFTER, &yields), Went::Back);
    assert!(!mine(&w), "the other runs");
    // A send finds nobody and is dropped; a call waits for a receiver.
    let mut calls = send.clone();
    calls[0] = (abi::TRAP, Trap::Call.raw());
    calls.push((abi::TIMEOUT, columen_abi::FOREVER));
    assert_eq!(w.enter(Entry::Call, AFTER, &calls), Went::Back);
    assert!(mine(&w), "this one runs again: the other waits to call");
    assert_eq!(w.enter(Entry::Call, AFTER, &receive), Went::Back);
    let on_core = w.hw.registers.unwrap();
    assert_eq!(
        answer(&on_core.general),
        (0, 0, info, words),
        "a receive that met a sender"
    );
}
