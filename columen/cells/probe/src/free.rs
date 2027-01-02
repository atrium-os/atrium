//! A cell that does as it likes: trap after trap, each picked from
//! what its own random numbers say, on what it has or on what it has
//! not. It makes objects from its memory and takes them back, lets a
//! second thread of its own serve others on their time, and gives and
//! takes capabilities. Nothing it does is checked here: the root task
//! that runs it (`columen_root_task::free`) and the kernel that sweeps
//! its state are what is watched. Never in a system to run.
#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

#[cfg(not(target_os = "none"))]
fn main() {}

#[cfg(target_os = "none")]
mod program {
    use columen_abi::arguments::{layout, Reach, Word, NO_SLOT};
    use columen_abi::{
        Access, MessageInfo, Method, ObjectType, Rights, SlotAddr, Taking, Transfer, Trap, FOREVER,
        NO_WAIT,
    };
    use columen_rt::arch::own::{address_of, counter, stop, touch, TrapPage};
    use columen_rt::cap::{invoke, Arg, Cap, Kernel, Reply, Sched, Thread, OFFERED};
    use columen_rt::ipc::{self, Heard, Message};
    use columen_rt::record::Given;
    use columen_rt::start::{Begin, Started};
    use columen_rt::{cell_entry, Error, Gate, Registers};
    use core::sync::atomic::{AtomicU64, Ordering};

    cell_entry!(main);

    #[panic_handler]
    fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
        stop()
    }

    /// Its slots, as the root task fills them
    /// (`columen_root_task::free`). From [`FREE`] on it has nothing.
    const PARENT: u32 = 1;
    const ROOT: u32 = 2;
    const THREAD: u32 = 3;
    const TIME: u32 = 4;
    const SPACE: u32 = 5;
    const MEMORY: u32 = 6;
    const PEERS: u32 = 7;
    const BELL: u32 = 8;
    const SHARED: u32 = 9;
    const OTHER: u32 = 10;
    const OTHERS_TIME: u32 = 11;
    const SPARE_TIME: u32 = 12;
    const FREE: u32 = 13;
    /// And from here on what it makes at random.
    const OWN: u32 = 16;
    const SLOTS: u32 = 64;
    /// Its Reply object and its server's, when it has made them.
    const REPLY: u32 = 13;
    const SERVES: u32 = 14;
    const SERVER: u32 = 15;

    /// Where it maps: so many pages from here, under a table it has.
    const PAGES_AT: u64 = 0x6010_0000;
    const PAGES: u64 = 8;
    /// Where no table is.
    const FAR: u64 = 0x7000_0000;

    /// The server's stack.
    static STACK: [AtomicU64; 1024] = [const { AtomicU64::new(0) }; 1024];

    /// Random words, each from the last (xorshift).
    struct Dice(u64);

    /// Methods no cell makes from a list, to see what a run is without
    /// them: `COLUMEN_FREE_WITHOUT`, their names with commas between.
    fn skipped(method: Method) -> bool {
        option_env!("COLUMEN_FREE_WITHOUT")
            .is_some_and(|names| names.split(',').any(|name| name == method.name()))
    }

    /// How often a dice was found at nought.
    static NOUGHTS: AtomicU64 = AtomicU64::new(0);

    impl Dice {
        fn word(&mut self) -> u64 {
            // Never nought by itself, and nothing comes after nought:
            // whoever may write this thread's registers did it.
            if self.0 == 0 {
                NOUGHTS.fetch_add(1, Ordering::Relaxed);
                self.0 = counter() | 1;
            }
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        /// One of `of`, from nought.
        fn below(&mut self, of: u64) -> u64 {
            (self.word() >> 16).checked_rem(of).unwrap_or(0)
        }

        fn once_in(&mut self, of: u64) -> bool {
            self.below(of) == 0
        }

        fn slot(&mut self, from: u32) -> u32 {
            let many = u64::from(SLOTS.saturating_sub(from));
            u32::try_from(self.below(many))
                .unwrap_or(0)
                .saturating_add(from)
        }

        /// When a wait ends: mostly soon or at once.
        fn deadline(&mut self) -> u64 {
            match self.below(32) {
                0 if self.once_in(8) => FOREVER,
                0..12 => NO_WAIT,
                n => counter().saturating_add(nanos(1 << (n.min(23)))),
            }
        }

        fn rights(&mut self) -> Rights {
            if self.once_in(2) {
                return Rights::ALL;
            }
            let bits = u8::try_from(self.below(256)).unwrap_or(0);
            Rights::from_raw(bits & Rights::ALL.raw()).unwrap_or(Rights::READ)
        }
    }

    /// What it believes: which kind of object is in which slot, and
    /// which of its pages are there. The kernel may know better.
    struct Free<'a> {
        k: Kernel<'a, TrapPage>,
        dice: Dice,
        kinds: [Option<ObjectType>; 64],
        mapped: u64,
        made: u64,
        done: u64,
        methods: u64,
        served: u64,
        /// Traps by chance alone ([`Free::raw`]).
        raw: u64,
    }

    impl Free<'_> {
        fn believe(&mut self, slot: u32, kind: Option<ObjectType>) {
            let place = usize::try_from(slot).ok();
            if let Some(place) = place.and_then(|n| self.kinds.get_mut(n)) {
                *place = kind;
            }
        }

        fn kind(&self, slot: u32) -> Option<ObjectType> {
            let place = usize::try_from(slot).ok();
            place.and_then(|n| self.kinds.get(n)).copied().flatten()
        }

        /// A slot from a random one on for which `is` holds.
        fn find(&mut self, is: impl Fn(Option<ObjectType>) -> bool) -> Option<u32> {
            let from = self.dice.slot(0);
            (0..SLOTS)
                .map(|n| n.saturating_add(from) & 63)
                .find(|slot| *slot != 0 && is(self.kind(*slot)))
        }

        fn free(&mut self) -> u32 {
            match self.find(|k| k.is_none()) {
                Some(slot) if !self.dice.once_in(16) => slot,
                _ => self.dice.slot(0),
            }
        }

        fn of(&mut self, kind: ObjectType) -> u32 {
            match self.find(|k| k == Some(kind)) {
                Some(slot) if !self.dice.once_in(16) => slot,
                _ => self.dice.slot(0),
            }
        }

        /// A slot's address, sometimes the long way: through the
        /// capability to its own CNode.
        fn at(&mut self, slot: u32) -> SlotAddr {
            let through = SlotAddr::within(ROOT, slot).filter(|_| self.dice.once_in(4));
            through.unwrap_or(SlotAddr::root(slot))
        }

        fn value(&mut self) -> u64 {
            match self.dice.below(8) {
                0 => u64::MAX,
                1 => self.dice.word(),
                2 => 1 << self.dice.below(64),
                3 => PAGES_AT.saturating_add(self.dice.below(PAGES) << 12),
                4 => u64::from(self.dice.slot(0)),
                _ => self.dice.below(16),
            }
        }

        /// One method, with arguments that are mostly of the kinds it
        /// takes.
        fn method(&mut self) {
            let nth = usize::try_from(self.dice.below(60)).unwrap_or(0);
            // Twice as often as the others together would have it: what
            // makes objects and what takes them back.
            let method = OFFERED.get(nth).copied().unwrap_or(match nth {
                45..53 => Method::UntypedRetype,
                53..56 => Method::FrameMap,
                _ => Method::CNodeDelete,
            });
            if skipped(method) {
                return;
            }
            let Some(words) = layout(method).and_then(|l| l.words) else {
                return;
            };
            let on = match method {
                Method::CNodeCopy
                | Method::CNodeCopyOwner
                | Method::CNodeMint
                | Method::CNodeMove
                | Method::CNodeDelete
                | Method::CNodeRevoke
                    if !self.dice.once_in(16) =>
                {
                    ROOT
                }
                // Not itself, but now and then.
                Method::ThreadSuspend | Method::ThreadSetRoot | Method::ThreadSetSpace
                    if !self.dice.once_in(16) =>
                {
                    OTHER
                }
                _ => self.of(method.object()),
            };
            let mut args = [Arg::Value(0); 8];
            let mut into = None;
            let mut gone = None;
            let mut kind = None;
            let mut page = None;
            let mut from = None;
            for (n, (arg, word)) in args.iter_mut().zip(words).enumerate() {
                *arg = match (method, n, word) {
                    (Method::UntypedRetype, 0, _) => {
                        let one = [
                            ObjectType::Frame,
                            ObjectType::Frame,
                            ObjectType::Endpoint,
                            ObjectType::Notification,
                            ObjectType::Reply,
                            ObjectType::Thread,
                            ObjectType::SchedContext,
                            ObjectType::PageTable,
                            ObjectType::CNode,
                            ObjectType::Untyped,
                            ObjectType::AddressSpace,
                        ];
                        let nth = usize::try_from(self.dice.below(11)).unwrap_or(0);
                        kind = one.get(nth).copied();
                        Arg::Value(kind.map_or(99, |k| u64::from(k.raw())))
                    }
                    (Method::UntypedRetype, 1, _) => Arg::Value(match kind {
                        Some(ObjectType::Frame) => 12,
                        Some(ObjectType::CNode) => self.dice.below(6),
                        Some(ObjectType::Untyped) => 12u64.saturating_add(self.dice.below(3)),
                        _ => 0,
                    }),
                    (Method::FrameMap, 1, _) => {
                        let nth = self.dice.below(PAGES);
                        page = Some(nth);
                        let access = match self.dice.below(8) {
                            0 => Access::Exec,
                            1..3 => Access::Read,
                            _ => Access::Write,
                        };
                        let at = PAGES_AT.saturating_add(nth << 12);
                        Arg::Value(at | u64::from(access.raw()))
                    }
                    (Method::FrameMap, 2, _) => match self.dice.below(8) {
                        0 => Arg::SlotOrNone(Some(SlotAddr::root(self.dice.slot(0)))),
                        _ => Arg::SlotOrNone(None),
                    },
                    (Method::AddressSpaceMapTable, 1, _) => {
                        Arg::Value(FAR.saturating_add(self.dice.below(8) << 21))
                    }
                    (_, _, Word::Slot(Reach::Place) | Word::Slots(Reach::Place)) => {
                        let slot = self.free();
                        into = Some(slot);
                        Arg::Slot(self.at(slot))
                    }
                    (_, _, Word::Index(Reach::Place)) => {
                        let slot = self.free();
                        into = Some(slot);
                        Arg::Index(slot)
                    }
                    // What it began with it takes back seldom.
                    (_, _, Word::Index(_)) => {
                        let least = if self.dice.once_in(32) { 0 } else { OWN };
                        let slot = self.dice.slot(least);
                        gone = Some(slot);
                        Arg::Index(slot)
                    }
                    (_, _, Word::Slot(reach) | Word::Slots(reach)) => {
                        let slot = match takes(method) {
                            Some(kind) => self.of(kind),
                            None => self.find(|k| k.is_some()).unwrap_or(PARENT),
                        };
                        from = self.kind(slot);
                        if *reach == Reach::Take {
                            gone = Some(slot);
                        }
                        Arg::Slot(self.at(slot))
                    }
                    (_, _, Word::SlotOrNone(_)) => {
                        let some = takes(method).filter(|_| !self.dice.once_in(4));
                        let slot = some.map(|kind| self.of(kind));
                        Arg::SlotOrNone(slot.map(SlotAddr::root))
                    }
                    (_, _, Word::Rights) => Arg::Rights(self.dice.rights()),
                    (_, _, Word::Value) => Arg::Value(self.value()),
                };
            }
            let Some(args) = args.get(..words.len()) else {
                return;
            };
            let on_at = self.at(on);
            let answer = self.ask(on_at, method, args);
            if answer.is_err() {
                return;
            }
            self.note(method);
            if let Some(slot) = gone {
                if method != Method::CNodeRevoke {
                    self.believe(slot, None);
                }
            }
            if let Some(slot) = into {
                let made = match method {
                    Method::ExecGrantBind | Method::ExecGrantEndorse => Some(ObjectType::ExecGrant),
                    _ => kind.or(from),
                };
                self.believe(slot, made);
            }
            if let Some(nth) = page {
                self.mapped |= 1 << nth;
            }
            if method == Method::FrameUnmap {
                // Which one it was is not remembered: a page that is
                // believed there and is not ends the cell.
                self.mapped = 0;
            }
        }

        fn ask(&mut self, on: SlotAddr, method: Method, args: &[Arg]) -> Result<(), Error> {
            self.made = self.made.saturating_add(1);
            invoke(self.k.gate, self.k.buffer.as_ref(), on, method, args).map(|_| ())
        }

        fn note(&mut self, method: Method) {
            self.done = self.done.saturating_add(1);
            if let Some(nth) = OFFERED.iter().position(|m| *m == method) {
                self.methods |= 1 << (nth & 63);
            }
        }

        /// A trap of which no word is picked from a list: numbers of
        /// every size, for the trap as for the rest. Most of what is
        /// tried is of the right size for something, since small
        /// numbers come up as often as large ones.
        fn raw(&mut self) {
            // A number that is no trap's is a fault, after which this
            // cell may not go on: seldom.
            let mut r = Registers::of(Trap::Yield);
            r.trap = if self.dice.once_in(24) {
                self.any()
            } else {
                self.dice.below(8)
            };
            r.capability = self.any();
            r.second = self.any();
            r.timeout = if self.dice.once_in(32) {
                self.any()
            } else {
                self.dice.deadline()
            };
            r.info = if self.dice.once_in(4) {
                self.any()
            } else {
                let [label, words, caps] = [16, 8, 4].map(|of| self.dice.below(1 << of));
                let caps = if self.dice.once_in(4) { caps } else { 0 };
                // As the header has them, whether there is such a
                // method or not.
                label & 0x0fff | (words % 9) << 16 | caps << 24
            };
            for word in &mut r.words {
                *word = self.any();
            }
            self.raw = self.raw.saturating_add(1);
            self.made = self.made.saturating_add(1);
            self.k.gate.enter(&mut r);
        }

        /// A word of any size.
        fn any(&mut self) -> u64 {
            let less = self.dice.word() >> 32 & 63;
            self.dice.word() >> less
        }

        /// Any trap with anything in its registers.
        fn anything(&mut self) {
            let trap = usize::try_from(self.dice.below(7)).unwrap_or(0);
            let mut r = Registers::of(Trap::ALL.get(trap).copied().unwrap_or(Trap::Yield));
            r.capability = self.value();
            r.second = self.value();
            r.timeout = self.dice.deadline();
            r.info = if self.dice.once_in(8) {
                self.dice.word()
            } else {
                let label = OFFERED
                    .get(usize::try_from(self.dice.below(48)).unwrap_or(0))
                    .filter(|m| !skipped(**m))
                    .map_or(7, |m| m.raw());
                let words = u8::try_from(self.dice.below(9)).unwrap_or(0);
                let caps = u8::try_from(self.dice.below(8)).unwrap_or(0) / 5;
                MessageInfo::new(label, words, caps).map_or(0, |i| i.raw())
            };
            for word in &mut r.words {
                *word = match self.dice.below(8) {
                    0 => self.dice.word(),
                    1 => 1 << (self.dice.word() & 63),
                    2 => NO_SLOT,
                    _ => self.dice.below(64),
                };
            }
            self.made = self.made.saturating_add(1);
            self.k.gate.enter(&mut r);
        }

        /// A message to the cells that listen, or for their messages.
        fn talks(&mut self) {
            if let Some(buffer) = self.k.buffer {
                let slots = [SlotAddr::root(self.free())];
                let some = usize::from(self.dice.once_in(2));
                let taking = Taking::new(
                    u8::try_from(some).unwrap_or(0),
                    self.dice.once_in(2),
                    self.dice.once_in(4),
                    (1 << 56) - 1,
                );
                if let (Some(slots), Some(taking)) = (slots.get(..some), taking) {
                    let _ = buffer.take_into(slots, taking);
                }
            }
            let words = [self.made; 12];
            let many = usize::try_from(self.dice.below(13)).unwrap_or(0);
            let given = self.dice.slot(FREE);
            let how = if self.dice.once_in(4) {
                Transfer::Give
            } else {
                Transfer::Copy(self.dice.rights())
            };
            let caps = [(self.at(given), how)];
            let some = usize::from(self.dice.once_in(3));
            let message = Message {
                label: 1,
                words: words.get(..many).unwrap_or(&[]),
                caps: caps.get(..some).unwrap_or(&[]),
            };
            let peers = Cap::at(SlotAddr::root(PEERS));
            let reply = Cap::at(SlotAddr::root(REPLY));
            let until = self.dice.deadline();
            self.made = self.made.saturating_add(1);
            let went = match self.dice.below(8) {
                0..4 => {
                    let answer = ipc::call(&self.k, peers, &message, until);
                    // The label of a server's, and of nobody else's.
                    let served = answer.is_ok_and(|a| a.label == 2);
                    self.served = self.served.saturating_add(u64::from(served));
                    answer.is_ok()
                }
                4 => ipc::send(&self.k, peers, &message).is_ok(),
                5 => ipc::reply_recv(&self.k, reply, peers, &message, until)
                    .is_ok_and(|s| s.heard.is_ok()),
                _ => ipc::recv(&self.k, peers, reply, until).heard.is_ok(),
            };
            self.done = self.done.saturating_add(u64::from(went));
        }

        /// A word of a page it has mapped, or of one it has not.
        fn touches(&mut self) {
            let nth = self.dice.below(PAGES);
            if self.mapped >> nth & 1 == 0 && !self.dice.once_in(200) {
                return;
            }
            let at = PAGES_AT.saturating_add(nth << 12);
            // SAFETY: nothing of the program is at these addresses, so
            // that what is read there is nobody's; where nothing is
            // mapped the cell ends by the fault, which is wanted.
            let _ = unsafe { touch(at) };
        }

        /// Everything made from its memory goes, and with it whatever
        /// its server is doing; or only what one capability gave.
        fn takes_back(&mut self) {
            let root = Cap::at(SlotAddr::root(ROOT));
            for _ in 0..200 {
                self.made = self.made.saturating_add(1);
                match columen_rt::cap::Cap::<columen_rt::cap::CNode>::revoke(root, &self.k, MEMORY)
                {
                    Err(Error::Kernel(
                        columen_abi::Error::Preempted | columen_abi::Error::Busy,
                    )) => ipc::yield_now(&self.k),
                    _ => break,
                }
            }
            for slot in FREE..SLOTS {
                let _ = root.delete(&self.k, slot);
                self.believe(slot, None);
            }
            self.mapped = 0;
        }

        /// Make its server: a thread that has time only until it
        /// waits, and from then on that of whoever calls it.
        fn begins_server(&mut self) -> Result<(), Error> {
            let root = |slot| SlotAddr::root(slot);
            for (kind, slot) in [
                (ObjectType::Reply, REPLY),
                (ObjectType::Reply, SERVES),
                (ObjectType::Thread, SERVER),
            ] {
                self.made = self.made.saturating_add(1);
                Cap::at(root(MEMORY)).retype(&self.k, kind, 0, &[root(slot)])?;
                self.believe(slot, Some(kind));
            }
            let server: Cap<Thread> = Cap::at(root(SERVER));
            let spare: Cap<Sched> = Cap::at(root(SPARE_TIME));
            server.set_space(&self.k, Cap::at(root(SPACE)))?;
            server.set_root(&self.k, Cap::at(root(ROOT)))?;
            let first = u64::try_from(STACK.as_ptr().addr()).unwrap_or(0);
            let end = first.saturating_add(8 * 1024) & !15;
            let begin = Begin {
                entry: address_of(serves),
                stack_end: end,
                with: [TRAP_PAGE.load(Ordering::Relaxed), self.dice.word() | 1],
            };
            let image = begin.registers().ok_or(Error::NoBuffer)?;
            server.write_registers(&self.k, &image)?;
            // The time may be left with the server before it.
            let _ = spare.unbind(&self.k);
            if !self.dice.once_in(3) {
                server.set_reserve(&self.k, spare)?;
                server.resume(&self.k)?;
                return Ok(());
            }
            server.bind_sched(&self.k, spare)?;
            server.resume(&self.k)?;
            // It rings as it begins; so do others.
            let bell = Cap::at(root(BELL));
            for _ in 0..3 {
                let soon = counter().saturating_add(nanos(1 << 24));
                let _ = ipc::wait(&self.k, bell, soon);
            }
            spare.unbind(&self.k)
        }

        fn tells(&mut self) {
            let noughts = NOUGHTS.swap(0, Ordering::Relaxed);
            let words = [
                self.made,
                self.done,
                self.methods,
                self.served,
                self.raw,
                noughts,
            ];
            let message = Message {
                label: 1,
                words: &words,
                caps: &[],
            };
            let parent = Cap::at(SlotAddr::root(PARENT));
            let until = counter().saturating_add(nanos(1 << 28));
            if ipc::call(&self.k, parent, &message, until).is_ok() {
                self.made = 0;
                self.done = 0;
                self.served = 0;
                self.raw = 0;
            }
        }

        fn does(&mut self) {
            match self.dice.below(128) {
                0..70 => self.method(),
                70..90 => self.talks(),
                90..94 => self.anything(),
                94..98 => self.raw(),
                98..108 => self.touches(),
                108..112 => {
                    let bell = Cap::at(SlotAddr::root(BELL));
                    let _ = ipc::signal(&self.k, bell);
                }
                112..115 => {
                    let bell = Cap::at(SlotAddr::root(BELL));
                    let until = self.dice.deadline();
                    let _ = ipc::wait(&self.k, bell, until);
                }
                115..117 => ipc::yield_now(&self.k),
                117 => self.takes_back(),
                118..120 => {
                    if self.kind(SERVER) != Some(ObjectType::Thread) {
                        let _ = self.begins_server();
                    }
                }
                120..125 => self.tells(),
                _ => {
                    // The timer's turn.
                    for _ in 0..self.dice.below(4096) {
                        core::hint::spin_loop();
                    }
                }
            }
        }
    }

    /// The kind of object a method's argument is, where it is one.
    const fn takes(method: Method) -> Option<ObjectType> {
        Some(match method {
            Method::FrameMap | Method::ThreadSetSpace | Method::ExecGrantBind => {
                ObjectType::AddressSpace
            }
            Method::ThreadSetIpcBuffer
            | Method::ExecGrantEndorse
            | Method::AddressSpaceSetTrapPage => ObjectType::Frame,
            Method::ThreadSetFaultEndpoint => ObjectType::Endpoint,
            Method::ThreadBindSchedContext | Method::ThreadSetReserve => ObjectType::SchedContext,
            Method::ThreadBindNotification => ObjectType::Notification,
            Method::ThreadSetRoot => ObjectType::CNode,
            Method::ThreadSetPriority => ObjectType::Thread,
            Method::AddressSpaceMapTable => ObjectType::PageTable,
            _ => return None,
        })
    }

    static TRAP_PAGE: AtomicU64 = AtomicU64::new(0);

    /// How many counts of the time counter a millisecond has, as whoever
    /// started this says it.
    static MILLI: AtomicU64 = AtomicU64::new(1_000_000);

    /// So many nanoseconds in counts.
    fn nanos(nanoseconds: u64) -> u64 {
        let milli = MILLI.load(Ordering::Relaxed);
        nanoseconds.saturating_mul(milli) / 1_000_000
    }

    /// What the second thread runs: it answers whoever calls, asks
    /// others itself first now and then, and sometimes drops what it
    /// was asked by listening again.
    extern "C" fn serves(page: u64, seed: u64) -> ! {
        // SAFETY: `main` wrote the address its start record names, at
        // which the trap page is mapped for the life of the cell.
        let gate = unsafe { TrapPage::at(page) };
        let k = Kernel::new(&gate);
        let mut dice = Dice(seed);
        let peers = Cap::at(SlotAddr::root(PEERS));
        let parent = Cap::at(SlotAddr::root(PARENT));
        let reply: Cap<Reply> = Cap::at(SlotAddr::root(SERVES));
        let answer = Message {
            label: 2,
            words: &[1, 2],
            caps: &[],
        };
        let _ = ipc::signal(&k, Cap::at(SlotAddr::root(BELL)));
        let mut heard = ipc::recv(&k, peers, reply, FOREVER).heard;
        loop {
            if heard.is_err() && dice.once_in(64) {
                stop()
            }
            let answers = matches!(heard, Ok(Heard::Message(_)));
            if answers && dice.once_in(3) {
                let on = if dice.once_in(4) { parent } else { peers };
                let _ = ipc::call(&k, on, &answer, dice.deadline());
            }
            if dice.once_in(16) {
                for _ in 0..dice.below(1 << 14) {
                    core::hint::spin_loop();
                }
            }
            heard = if answers && !dice.once_in(8) {
                match ipc::reply_recv(&k, reply, peers, &answer, FOREVER) {
                    Ok(served) => served.heard,
                    Err(_) => stop(),
                }
            } else {
                ipc::recv(&k, peers, reply, FOREVER).heard
            };
        }
    }

    fn main(started: Started) -> ! {
        TRAP_PAGE.store(started.record.trap_page(), Ordering::Relaxed);
        let Some((_, seed)) = started.record.given(Given::Service) else {
            stop()
        };
        if let Some((_, milli)) = started.record.given(Given::Patience) {
            MILLI.store(milli, Ordering::Relaxed);
        }
        let mut it = Free {
            k: Kernel::new(&started.gate).with(started.buffer),
            dice: Dice(seed | 1),
            kinds: [None; 64],
            mapped: 0,
            made: 0,
            done: 0,
            methods: 0,
            served: 0,
            raw: 0,
        };
        for (slot, kind) in [
            (PARENT, ObjectType::Endpoint),
            (ROOT, ObjectType::CNode),
            (THREAD, ObjectType::Thread),
            (TIME, ObjectType::SchedContext),
            (SPACE, ObjectType::AddressSpace),
            (MEMORY, ObjectType::Untyped),
            (PEERS, ObjectType::Endpoint),
            (BELL, ObjectType::Notification),
            (SHARED, ObjectType::Frame),
            (OTHER, ObjectType::Thread),
            (OTHERS_TIME, ObjectType::SchedContext),
            (SPARE_TIME, ObjectType::SchedContext),
        ] {
            it.believe(slot, Some(kind));
        }
        it.tells();
        let _ = it.begins_server();
        loop {
            it.does();
        }
    }
}
