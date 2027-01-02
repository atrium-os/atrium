//! Messages by the traps, on both architectures' machines: a receive
//! that waits and one that meets a caller who waits each come back
//! with the header and all six register words, through each
//! architecture's own `Hardware::deliver` (`columen_hal::x86_64`'s
//! machine; `columen_hal::aarch64::deliver`, as the arm64 image runs
//! it). The arm64 image once wrote the status and the badge alone
//! (review of 9d35af666), which a check of its own would not have
//! caught; one test over both closes that for the next architecture
//! too (review, Low).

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

mod rig;

use columen_abi::{MessageInfo, Method, ObjectType, Trap};
use columen_core::{Header, SlotName};
use columen_kernel::call::Went;

/// Where a trap's parts are in one architecture's registers.
#[derive(Clone, Copy)]
enum Place {
    Trap,
    Capability,
    Second,
    Timeout,
    Info,
    Word(usize),
}

/// What the test asks of one architecture's machine, running the first
/// cell on core 0.
trait Machine {
    fn name() -> &'static str;
    /// A call of `method` on the capability in `on`: the status.
    fn call(&mut self, on: u32, method: Method, words: &[u64]) -> u64;
    /// The untyped memory, the scheduling control of core 0, the first
    /// cell's space and CNode.
    fn first(&self) -> (u32, u32, u32, u32);
    /// `count` empty slots of the root CNode.
    fn free(&self, count: usize) -> Vec<u32>;
    /// The thread in `thread` given its first registers and resumed.
    fn begin(&mut self, thread: SlotName);
    fn root(&self) -> Header;
    /// A trap from the trap page with these parts.
    fn trap(&mut self, set: &[(Place, u64)]) -> Went;
    /// The thread on core 0.
    fn on_core(&self) -> Option<Header>;
    fn thread(&self, slot: u32) -> Header;
    /// The registers of the thread on core 0, at a place.
    fn get(&self, place: Place) -> u64;
}

mod x86 {
    use super::rig::cell::{cap, runs, Runs, CALL_FROM};
    use super::{Machine, Place};
    use columen_abi::x86_64 as abi;
    use columen_abi::{Method, ObjectType, SlotAddr};
    use columen_core::{Header, SlotName};
    use columen_hal::x86_64::registers::Registers;
    use columen_kernel::call::Went;
    use columen_kernel::trap::Entry;

    pub struct X86 {
        w: Runs,
        left: Option<Registers>,
    }

    impl X86 {
        pub fn new() -> X86 {
            X86 {
                w: runs(),
                left: None,
            }
        }
    }

    fn register(place: Place) -> abi::Register {
        match place {
            Place::Trap => abi::TRAP,
            Place::Capability => abi::CAPABILITY,
            Place::Second => abi::SECOND,
            Place::Timeout => abi::TIMEOUT,
            Place::Info => abi::INFO,
            Place::Word(n) => abi::WORDS[n],
        }
    }

    impl Machine for X86 {
        fn name() -> &'static str {
            "x86-64"
        }
        fn call(&mut self, on: u32, method: Method, words: &[u64]) -> u64 {
            self.w.call(on, method, words)
        }
        fn first(&self) -> (u32, u32, u32, u32) {
            let control = (0..1 << 12)
                .find(|i| cap(&self.w.b, *i).is_some_and(|c| c.kind == ObjectType::SchedControl))
                .unwrap();
            (
                self.w.cell.from,
                control,
                self.w.slot(|c| c.kind == ObjectType::AddressSpace),
                self.w.slot(|c| c.kind == ObjectType::CNode),
            )
        }
        fn free(&self, count: usize) -> Vec<u32> {
            self.w.free(count)
        }
        fn begin(&mut self, thread: SlotName) {
            columen_kernel::given::give(
                &mut self.w.b.kernel,
                &mut self.w.hw,
                thread,
                0x20_1234,
                0x7f_f000,
            )
            .unwrap();
        }
        fn root(&self) -> Header {
            self.w.b.root
        }
        fn trap(&mut self, set: &[(Place, u64)]) -> Went {
            let set: Vec<_> = set.iter().map(|(p, v)| (register(*p), *v)).collect();
            let (went, _) = self.w.enter(Entry::Call, CALL_FROM, &set, |_| panic!());
            // The registers the thread now on the core goes on with, as
            // the entry code would restore them.
            self.left = self.on_core().map(|t| {
                self.w.hw.depart(self.w.b.kernel.mem(), t).unwrap();
                self.w.hw.registers_mut().copied().unwrap()
            });
            went
        }
        fn on_core(&self) -> Option<Header> {
            self.w.b.kernel.thread_on(0).unwrap()
        }
        fn thread(&self, slot: u32) -> Header {
            cap(&self.w.b, slot).unwrap().object
        }
        fn get(&self, place: Place) -> u64 {
            self.left.unwrap().general[usize::from(register(place).raw())]
        }
    }

    pub fn slot(index: u32) -> u64 {
        SlotAddr::root(index).raw()
    }
}

mod arm {
    use columen_abi::aarch64 as abi;
    use columen_abi::ports::Width;
    use columen_abi::{Error, MessageInfo, Method, ObjectType, SlotAddr, Trap};
    use columen_core::{
        Aarch64, GroupSet, Hardware, Header, Irq, Mem, Order, Owned, Phys, SlotName,
        THREAD_REGISTERS,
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

    pub struct Arm(Runs);

    impl Arm {
        pub fn new() -> Arm {
            Arm(runs())
        }
    }

    fn register(place: super::Place) -> abi::Register {
        use super::Place;
        match place {
            Place::Trap => abi::TRAP,
            Place::Capability => abi::CAPABILITY,
            Place::Second => abi::SECOND,
            Place::Timeout => abi::TIMEOUT,
            Place::Info => abi::INFO,
            Place::Word(n) => abi::WORDS[n],
        }
    }

    impl super::Machine for Arm {
        fn name() -> &'static str {
            "arm64"
        }
        fn call(&mut self, on: u32, method: Method, words: &[u64]) -> u64 {
            self.0.call(on, method, words)
        }
        fn first(&self) -> (u32, u32, u32, u32) {
            let w = &self.0;
            (
                w.cell.from,
                w.b.told.controls[0],
                w.slot(ObjectType::AddressSpace),
                w.slot(ObjectType::CNode),
            )
        }
        fn free(&self, count: usize) -> Vec<u32> {
            let (first, end) = self.0.b.told.free_slots;
            let free: Vec<u32> = (first..end)
                .filter(|i| self.0.cap(*i).is_none())
                .take(count)
                .collect();
            assert_eq!(free.len(), count);
            free
        }
        fn begin(&mut self, thread: SlotName) {
            let w = &mut self.0;
            columen_kernel::given::give(
                &mut w.b.kernel,
                &mut w.hw,
                thread,
                ENTRY,
                first::STACK_TOP - 0x100,
            )
            .unwrap();
        }
        fn root(&self) -> Header {
            self.0.b.root
        }
        fn trap(&mut self, set: &[(super::Place, u64)]) -> Went {
            let set: Vec<_> = set.iter().map(|(p, v)| (register(*p), *v)).collect();
            self.0.enter(Entry::Call, AFTER, &set)
        }
        fn on_core(&self) -> Option<Header> {
            self.0.b.kernel.thread_on(0).unwrap()
        }
        fn thread(&self, slot: u32) -> Header {
            let name = SlotName {
                cnode: self.0.b.root,
                index: slot,
            };
            self.0
                .b
                .kernel
                .cap(self.0.b.kernel.slot(name).unwrap())
                .unwrap()
                .unwrap()
                .object
        }
        fn get(&self, place: super::Place) -> u64 {
            self.0.get(register(place))
        }
    }
}

fn slot(index: u32) -> u64 {
    columen_abi::SlotAddr::root(index).raw()
}

/// The two cases on one machine.
fn a_message_keeps_its_header_and_all_six_words<M: Machine>(mut w: M) {
    let name = M::name();
    let (from, control, space, cnode) = w.first();
    let me = w.on_core().unwrap();
    let made = w.free(4);
    for (kind, at) in [
        ObjectType::Thread,
        ObjectType::SchedContext,
        ObjectType::Endpoint,
        ObjectType::Reply,
    ]
    .into_iter()
    .zip(&made)
    {
        let words = [u64::from(kind.raw()), 0, slot(*at)];
        assert_eq!(
            w.call(from, Method::UntypedRetype, &words),
            0,
            "{name} {kind:?}"
        );
    }
    let [other, sched, door, reply] = made[..] else {
        unreachable!()
    };
    for (on, method, words) in [
        (
            control,
            Method::SchedControlConfigure,
            vec![slot(sched), columen_abi::ENDLESS, 0, 0],
        ),
        (other, Method::ThreadSetSpace, vec![slot(space)]),
        (other, Method::ThreadSetRoot, vec![slot(cnode)]),
        (other, Method::ThreadBindSchedContext, vec![slot(sched)]),
    ] {
        assert_eq!(w.call(on, method, &words), 0, "{name} {method:?}");
    }
    let named = SlotName {
        cnode: w.root(),
        index: other,
    };
    w.begin(named);
    let them = w.thread(other);
    let info = MessageInfo::new(0x33, 6, 0).unwrap().raw();
    let words = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
    let receive = [
        (Place::Trap, Trap::Recv.raw()),
        (Place::Capability, slot(door)),
        (Place::Second, slot(reply)),
        (Place::Timeout, columen_abi::FOREVER),
        (Place::Info, 0),
    ];
    let with = |trap: Trap| {
        let mut set = vec![
            (Place::Trap, trap.raw()),
            (Place::Capability, slot(door)),
            (Place::Timeout, columen_abi::FOREVER),
            (Place::Info, info),
        ];
        set.extend((0..6).map(|n| (Place::Word(n), words[n])));
        set
    };
    let yields = [(Place::Trap, Trap::Yield.raw())];
    let answer = |w: &M| {
        (
            w.get(Place::Trap),
            w.get(Place::Capability),
            w.get(Place::Info),
            core::array::from_fn::<u64, 6, _>(|n| w.get(Place::Word(n))),
        )
    };

    // A receive that waits: the other thread runs, sends and yields,
    // and this one is on the core again with the message, put where
    // its registers were kept.
    assert_eq!(w.trap(&receive), Went::Back, "{name}");
    assert_eq!(w.on_core(), Some(them), "{name}: the other runs");
    assert_eq!(w.trap(&with(Trap::Send)), Went::Back, "{name}");
    assert_eq!(w.trap(&yields), Went::Back, "{name}");
    assert_eq!(w.on_core(), Some(me), "{name}: this one runs again");
    assert_eq!(
        answer(&w),
        (0, 0, info, words),
        "{name}: a receive that waited"
    );

    // This one yields; the other calls with nobody to take it and
    // waits (a send would be dropped). This one runs again, and its
    // receive meets the caller: the message is put on the core at once.
    assert_eq!(w.trap(&yields), Went::Back, "{name}");
    assert_eq!(w.on_core(), Some(them), "{name}: the other runs");
    assert_eq!(w.trap(&with(Trap::Call)), Went::Back, "{name}");
    assert_eq!(w.on_core(), Some(me), "{name}: the other waits to call");
    assert_eq!(w.trap(&receive), Went::Back, "{name}");
    assert_eq!(
        answer(&w),
        (0, 0, info, words),
        "{name}: a receive that met a caller"
    );
}

#[test]
fn a_message_on_either_architecture_comes_with_its_header_and_all_six_words() {
    a_message_keeps_its_header_and_all_six_words(x86::X86::new());
    a_message_keeps_its_header_and_all_six_words(arm::Arm::new());
}
