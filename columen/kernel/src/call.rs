//! What becomes of an entry from a program (hardware layer design §5,
//! §5a; kernel spec §4, §5.2): a call from the trap page is read from
//! the registers and made; anything else is the thread's fault.
//!
//! **Not every call is read yet.** The traps `Call` on an object and
//! `Yield` are. Where a method's arguments lie in the message words
//! is the ABI's table (`columen_abi::arguments`, kernel spec §4.2a),
//! and a call is read by it: the methods the table lays out are made,
//! with the words that fit in registers; the others, the traps on
//! endpoints and notifications, and a message that needs the thread's
//! IPC buffer are answered `Unsupported`, which no finished kernel
//! answers for them. A number the ABI does not know is refused as
//! the spec says (`BadMethod`, or the thread's fault for a trap).

use crate::user::{Place, Registers, WORDS};
use columen_abi::arguments::{self, Layout, Word, NO_SLOT};
use columen_abi::ports::Width;
use columen_abi::{
    buffer, fault, pair, Access, Error, MessageInfo, Method, ObjectType, Rights, SlotAddr, Taking,
    Transfer, Trap, FAULT_REPORT, REGISTER_WORDS,
};
use columen_core::{
    Accept, Answered, Fault, Give, GroupSet, Hardware, Header, Kernel, Mem, NotShort, Progress,
    Ran, Reach, Short, SlotName, Stop, Trapped, MOST_VECTORS,
};
use columen_hal::x86_64::{Cpu, Machine};

/// The number of the IOMMUs' own interrupt, counted as the handlers'
/// vectors are: the one after them.
pub const UNITS: u8 = MOST_VECTORS;
const _: () = assert!(UNITS == columen_hal::x86_64::UNITS);

/// An entry from a program, in no architecture's words but for what
/// the processor said of a fault.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Entry {
    /// The instruction of a trap. Whether it is a call is for
    /// `Kernel::judge_trap` to say, from where it was made.
    Call,
    /// Something the program did that the processor refused, or its
    /// own single step: its fault to hear of.
    Fault {
        /// The processor's number for it.
        vector: u64,
        /// The processor's word on it.
        error: u64,
        /// The address it was about, or anything where it was about
        /// none.
        address: u64,
    },
    /// An interrupt that arrived while the program ran.
    Interrupt(Interrupt),
}

/// An interrupt by what it is for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Interrupt {
    /// Another core asks this one to look at its records, its queue
    /// or its deadlines.
    Serve,
    /// The core's timer.
    Timer,
    /// One that went away before it was taken: nothing is owed for it,
    /// and the controller is not told.
    Gone,
    /// Something of the machine's: a handler's vector, or [`UNITS`].
    Outside(u8),
    /// One the kernel gave to nothing.
    Unknown,
}

/// What an entry asks of the hardware of the core it came on, beyond
/// what the kernel proper asks of it ([`Hardware`]): the time, the
/// registers of the thread that entered, the interrupt controller's
/// end of an interrupt, and two things read for the calls about
/// devices. A core's [`Machine`] is one; a test may put a hardware of
/// its own under the same entries.
pub trait Enters: Hardware {
    /// A thread's registers on this architecture.
    type Registers: Registers;
    /// What the processor has of what decides which registers a
    /// thread may have.
    fn able(&self) -> <Self::Registers as Registers>::Able;
    /// The kernel's count of time now ([`Machine::time`]).
    fn time(&self) -> u64;
    /// Whether the processor's time counter is the one the core
    /// started with ([`Machine::counter_stands`]). Asked before the
    /// time is.
    fn counter_stands(&mut self) -> bool;
    /// The registers of the thread that entered, while they are
    /// nowhere else ([`Machine::registers_mut`]).
    fn registers_mut(&mut self) -> Option<&mut Self::Registers>;
    /// Whether a fault the tables may already answer
    /// ([`Registers::may_be_stale`]) is run again and nobody told: the
    /// thread, its instruction, the address, and whether the tables let
    /// it now ([`Kernel::reaches_now`]). `None` is any other entry but
    /// an interrupt: what was counted for one instruction ends. A
    /// machine bounds how often it says yes for one instruction (review
    /// finding C-SF-1).
    fn runs_again(&mut self, _: Option<(u64, u64, u64, bool)>) -> bool {
        false
    }
    /// The interrupt this core took was handled
    /// ([`Machine::handled`]).
    fn handled(&mut self);
    /// Whether what stands between the devices of `group` and the
    /// others reads as it did at boot ([`Machine::path_stands`]).
    fn path_stands(&mut self, group: u16) -> bool;
    /// The newest record number every IOMMU has answered
    /// ([`Machine::answered`]).
    fn answered(&self) -> u64;
    /// Read these I/O ports, or nothing where the kernel keeps one of
    /// them ([`Machine::port_read`]).
    fn port_read(&mut self, port: u16, width: Width) -> Option<u32>;
    /// Write them; `false` where one is kept ([`Machine::port_write`]).
    fn port_write(&mut self, port: u16, width: Width, value: u32) -> bool;
    /// The IOMMUs' own interrupt: the groups that were refused an
    /// access somebody hears of ([`Machine::units_spoke`]).
    fn units_spoke(&mut self) -> GroupSet;
    /// The Device of a group was issued ([`Machine::device_begins`]).
    fn device_begins(&mut self, group: u16);
    /// What was noted of a group since this was last asked
    /// ([`Machine::refusals`]).
    fn refusals(&mut self, group: u16) -> u64;
    /// The address that goes with the last answer
    /// ([`Machine::refused_address`]).
    fn refused_address(&mut self, group: u16) -> u64;
    /// How many steps one entry gives a message call or a fault's
    /// report before it answers `Preempted`. A machine gives the
    /// kernel's own count; a test's hardware may give fewer, so that
    /// small worlds reach the bound.
    fn steps(&self) -> u32 {
        STEPS
    }
    /// Whether the usual call and the usual answer are made on the
    /// short path (core spec §4v). Only a test's hardware says no, to
    /// see what the general path makes of the same.
    fn short_paths(&self) -> bool {
        true
    }
    /// A `Call` or a `ReplyRecv` was made on the short path, or was
    /// not, and why: for a test image to count.
    fn went_short(&mut self, _: Result<&Short, NotShort>) {}
}

impl<C: Cpu> Enters for Machine<C> {
    type Registers = columen_hal::x86_64::registers::Registers;
    fn able(&self) {}
    fn time(&self) -> u64 {
        Machine::time(self)
    }
    fn counter_stands(&mut self) -> bool {
        Machine::counter_stands(self)
    }
    fn registers_mut(&mut self) -> Option<&mut Self::Registers> {
        Machine::registers_mut(self)
    }
    fn handled(&mut self) {
        Machine::handled(self);
    }
    fn path_stands(&mut self, group: u16) -> bool {
        Machine::path_stands(self, group)
    }
    fn answered(&self) -> u64 {
        Machine::answered(self)
    }
    #[cfg(feature = "measure")]
    fn went_short(&mut self, went: Result<&Short, NotShort>) {
        self.went(match went {
            Ok(call) => usize::from(call.answers()),
            Err(why) => NotShort::ALL
                .iter()
                .position(|w| *w == why)
                .map_or(columen_hal::x86_64::WAYS, |n| n.saturating_add(2)),
        });
    }
    fn port_read(&mut self, port: u16, width: Width) -> Option<u32> {
        Machine::port_read(self, port, width)
    }
    fn port_write(&mut self, port: u16, width: Width, value: u32) -> bool {
        Machine::port_write(self, port, width, value)
    }
    fn units_spoke(&mut self) -> GroupSet {
        Machine::units_spoke(self)
    }
    fn device_begins(&mut self, group: u16) {
        Machine::device_begins(self, group);
    }
    fn refusals(&mut self, group: u16) -> u64 {
        Machine::refusals(self, group)
    }
    fn refused_address(&mut self, group: u16) -> u64 {
        Machine::refused_address(self, group)
    }
}

/// Whether something of the machine may interrupt at this vector,
/// numbered as [`Interrupt::Outside`] does: only where devices' interrupts
/// are delivered at all.
#[must_use]
pub fn asked_for<M: Mem>(k: &Kernel<M>, n: u8) -> bool {
    let all = k.handler_vectors();
    n < all || n == UNITS && all != 0
}

/// An interrupt of the machine's came to `core` at a vector that is
/// [`asked_for`]: a device's, for a handler, or the IOMMUs' own, for
/// what they refused. The vector of the handler whose the cost of it
/// is, if it is one's.
///
/// # Errors
/// The kernel found its own memory wrong.
pub fn outside<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    core: u32,
    n: u8,
) -> Result<Option<u8>, Fault> {
    if n == UNITS {
        let groups = hw.units_spoke();
        k.refused(core, &groups, hw, |_, _| {})?;
        return Ok(None);
    }
    k.arrive(core, n, hw)?;
    Ok(Some(n))
}

/// Every way a call or an answer goes has its place.
#[cfg(feature = "measure")]
const _: () = assert!(NotShort::COUNT + 2 == columen_hal::x86_64::WAYS);

/// Why a thread cannot go on as it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Why {
    /// The processor refused something it did.
    Processor {
        /// The exception.
        vector: u64,
        /// The processor's error code.
        error: u64,
        /// The address of a page fault, else zero.
        address: u64,
    },
    /// It made a trap from outside its trap page, in an address space
    /// that asked for no dispatch.
    TrapOutsideTrapPage,
    /// It made a trap with a number that is none.
    NoSuchTrap(u64),
}

/// What the core does after an entry from a program.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Went {
    /// The thread goes on, with the registers the machine has for it.
    Back,
    /// The core runs no thread any more.
    Idle,
    /// The thread's fault. Nothing was changed: the caller reports
    /// it with [`faulted`], unless it knows better (a test image's
    /// program that said it would make it).
    Fault(Why),
    /// The processor's time counter was written since the core
    /// started ([`Enters::counter_stands`]): the kernel was not told
    /// the time and did nothing. The machine stops.
    Moved,
    /// Something this kernel does not do yet, and must not pretend
    /// to: the machine stops.
    Unbuilt(&'static str),
    /// The call took something away and has not returned: a core
    /// that has started has yet to forget it, and does so only with
    /// the kernel's lock. The caller lets the lock go, takes it
    /// again and asks with [`waited`].
    Waiting(Pending),
}

/// What became of a fault ([`faulted`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Reported {
    /// What the core does next.
    pub went: Went,
    /// The thread, if nobody could be told and it was stopped.
    pub unheard: Option<Header>,
}

/// The message that reports the fault `why` of a thread whose
/// instruction is at `at` (kernel spec §4.3a), but for the count,
/// which the kernel proper writes.
fn report<R: Registers>(why: Why, at: u64) -> columen_core::Message {
    let (label, address, error, cause) = match why {
        Why::Processor {
            vector,
            error,
            address,
        } => {
            let meant = R::meant(vector, error, address);
            (meant.kind, meant.address, meant.error, meant.cause)
        }
        Why::TrapOutsideTrapPage => (columen_abi::Fault::TrapOutsideTrapPage, 0, 0, 0),
        Why::NoSuchTrap(number) => (columen_abi::Fault::UnknownTrap, number, 0, 0),
    };
    let mut words = [0; columen_core::MESSAGE_WORDS];
    let said = [
        (fault::INSTRUCTION, at),
        (fault::ADDRESS, address),
        (fault::ERROR, error),
        (fault::CAUSE, cause),
    ];
    for (place, value) in said {
        if let Some(word) = words.get_mut(place) {
            *word = value;
        }
    }
    let info = MessageInfo::new(label.raw(), fault::WORDS, 0).map_or(0, MessageInfo::raw);
    columen_core::Message {
        info: info | FAULT_REPORT,
        words,
    }
}

/// The thread `core` runs has faulted, as [`entered`] or [`waited`]
/// said with [`Went::Fault`], and its registers are still the
/// machine's: the fault is reported at the thread's fault endpoint,
/// where it waits until a handler answers, or the thread is stopped
/// when there is nowhere to report it (kernel spec §4.3a). Either way
/// it runs the same instruction again if it runs again: a trap that
/// was none is made again.
///
/// # Errors
/// A fault of the kernel's own: the machine stops.
pub fn faulted<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    core: u32,
    why: Why,
) -> Result<Reported, Fault> {
    let unbuilt = |what| Reported {
        went: Went::Unbuilt(what),
        unheard: None,
    };
    let Some(r) = hw.registers_mut() else {
        return Ok(unbuilt("a fault with no registers of the thread"));
    };
    // The processor saved the address after a trap's instruction,
    // and the instruction's own for everything it refused.
    if matches!(why, Why::TrapOutsideTrapPage | Why::NoSuchTrap(_)) {
        r.go_to(r.instruction().wrapping_sub(H::Registers::CALL_LENGTH));
    }
    let message = report::<H::Registers>(why, r.instruction());
    let mut who = None;
    let ran = k.run_unsettled(core, hw, |k, hw| {
        let thread = k.current()?.ok_or(Fault::BadAddress(0))?;
        who = Some(thread);
        k.faulted(thread, hw.steps(), message)
    });
    let unheard = match ran {
        Err(Stop::Fault(fault)) => return Err(fault),
        // Only a thread that cannot run is refused, and the core
        // ran this one.
        Err(Stop::Refused(_)) => return Ok(unbuilt("a fault of a thread that cannot run")),
        Ok(Ran::Waiting) => return Ok(unbuilt("a record nobody answers")),
        // Stopped before it was looked at, or as it was: it faults
        // again if it runs again.
        Ok(Ran::Stopped | Ran::Preempted) => None,
        Ok(Ran::Done) => match who {
            Some(thread) if !k.fault_wait(thread)? => Some(thread),
            _ => None,
        },
    };
    Ok(Reported {
        went: settled(k, hw, core, false)?,
        unheard,
    })
}

/// A call that waits for other cores, kept between the looks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Pending {
    at: u64,
    judged: Trapped,
    unknown: Option<u64>,
    /// The call was `Yield`: the thread gives up the core once it
    /// has its answer.
    yields: bool,
    /// The call was `ReplyRecv`, its answer went as this says, and
    /// its receive half ended here with an error, beside which the
    /// status says it ([`Answered::marks`]).
    answer: Option<Answered>,
    /// What the receive half of such a `ReplyRecv` was refused for.
    /// The call itself is not refused: the answer went, and what it
    /// took from threads on other cores is told to them like any
    /// call's work.
    late: Option<Error>,
    /// The word the call answers with, for one that does.
    word: Option<u64>,
}

/// How often a core that waits for the answers to its record looks
/// again before the wait is given up as stuck.
pub const MOST_LOOKS: u32 = 1 << 24;

/// How many steps a call that works in steps takes before it answers
/// `Preempted` and is made again. Provisional: nothing has measured
/// what a step costs on a processor.
const STEPS: u32 = 32;

/// The words of a method's message, each read as the ABI's table says
/// it is ([`columen_abi::arguments`]).
struct Message {
    layout: &'static Layout,
    words: [u64; WORDS],
    count: usize,
}

/// The table and the code that reads by it disagree: the kernel's own
/// mistake, answered as a method it cannot make.
const MISREAD: Stop = Stop::Refused(Error::Unsupported);

impl Message {
    /// The message of a call of `method`, if it is one the method
    /// takes.
    fn read<R: Registers>(method: Method, info: MessageInfo, r: &R) -> Result<Message, Error> {
        let layout = arguments::layout(method).ok_or(Error::Unsupported)?;
        if layout.words.is_none() {
            return Err(Error::Unsupported);
        }
        // Capabilities are carried to endpoints only: a method names
        // the slots it works on in its words.
        if info.caps() != 0 || !layout.takes(info.words()) {
            return Err(Error::BadArgument);
        }
        // Words beyond the registers are in the thread's IPC buffer,
        // which nothing reads yet.
        if !info.in_registers() {
            return Err(Error::Unsupported);
        }
        let count = usize::from(info.words());
        let mut words = [0; WORDS];
        for (n, word) in words.iter_mut().enumerate().take(count) {
            *word = r.get(Place::Word(n));
        }
        let message = Message {
            layout,
            words,
            count,
        };
        // What can be judged without the kernel's memory is judged
        // before anything is looked up.
        for index in 0..count {
            if layout.word(index) == Some(Word::Rights) {
                message.rights(index).map_err(|_| Error::BadArgument)?;
            }
        }
        Ok(message)
    }

    fn raw(&self, index: usize) -> Result<u64, Stop> {
        self.words
            .get(index)
            .filter(|_| index < self.count)
            .copied()
            .ok_or(MISREAD)
    }

    /// A number the method judges.
    fn value(&self, index: usize) -> Result<u64, Stop> {
        match self.layout.word(index) {
            Some(Word::Value) => self.raw(index),
            _ => Err(MISREAD),
        }
    }

    /// A number that has to fit a smaller type.
    fn small<T: TryFrom<u64>>(&self, index: usize) -> Result<T, Stop> {
        T::try_from(self.value(index)?).map_err(|_| Error::BadArgument.into())
    }

    fn rights(&self, index: usize) -> Result<Rights, Stop> {
        if self.layout.word(index) != Some(Word::Rights) {
            return Err(MISREAD);
        }
        u8::try_from(self.raw(index)?)
            .ok()
            .and_then(Rights::from_raw)
            .ok_or(Error::BadArgument.into())
    }

    /// The address of a slot the method reaches as `reach`, for a call
    /// that looks it up itself. The table has to say the same reach.
    fn addr(&self, index: usize, reach: Reach) -> Result<SlotAddr, Stop> {
        match self.layout.word(index) {
            Some(Word::Slot(said) | Word::Slots(said)) if said == reach => {
                Ok(SlotAddr::from_raw(self.raw(index)?))
            }
            _ => Err(MISREAD),
        }
    }

    /// The address of the slot at an index in the CNode the call is
    /// made on, whose capability is at `on`: looked up through that
    /// capability, which therefore has to carry the rights of what is
    /// done, and to lie in the root CNode (an address goes through
    /// one other CNode at most).
    fn index(&self, index: usize, reach: Reach, on: SlotAddr) -> Result<SlotAddr, Stop> {
        if self.layout.word(index) != Some(Word::Index(reach)) {
            return Err(MISREAD);
        }
        let within = u32::try_from(self.raw(index)?).map_err(|_| Error::BadArgument)?;
        if on.cnode().is_some() {
            return Err(Error::InvalidSlot.into());
        }
        SlotAddr::within(on.index(), within).ok_or(Error::InvalidSlot.into())
    }

    /// A slot, looked up from `root` as the table says it is reached.
    fn slot<M: Mem>(&self, k: &Kernel<M>, root: Header, index: usize) -> Result<SlotName, Stop> {
        match self.layout.word(index) {
            Some(Word::Slot(reach) | Word::Slots(reach)) => {
                k.resolve(root, SlotAddr::from_raw(self.raw(index)?), reach)
            }
            _ => Err(MISREAD),
        }
    }

    /// A slot or none.
    fn slot_or_none<M: Mem>(
        &self,
        k: &Kernel<M>,
        root: Header,
        index: usize,
    ) -> Result<Option<SlotName>, Stop> {
        match self.layout.word(index) {
            Some(Word::SlotOrNone(reach)) => match self.raw(index)? {
                NO_SLOT => Ok(None),
                word => k.resolve(root, SlotAddr::from_raw(word), reach).map(Some),
            },
            _ => Err(MISREAD),
        }
    }
}

/// `Thread.ReadRegisters`. A function of its own, like `retype`, for
/// the copy of the registers it holds.
#[inline(never)]
fn read_registers<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    on: SlotName,
) -> Result<Progress, Stop> {
    let caller = k.current()?.ok_or(Fault::BadAddress(0))?;
    if k.thread_buffer(caller)?.is_none() {
        return Err(Error::NotConfigured.into());
    }
    let mut image = H::Registers::blank();
    k.read_registers(hw, on, image.as_mut())?;
    for (n, word) in (buffer::MESSAGE..).zip(image.as_ref()) {
        k.buffer_store(caller, n, *word)?;
    }
    Ok(Progress::Done)
}

/// `Thread.WriteRegisters`. A function of its own, like `retype`.
#[inline(never)]
fn write_registers<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    on: SlotName,
) -> Result<Progress, Stop> {
    let caller = k.current()?.ok_or(Fault::BadAddress(0))?;
    let mut image = H::Registers::blank();
    for (n, word) in (buffer::MESSAGE..).zip(image.as_mut()) {
        *word = k.buffer_word(caller, n)?.ok_or(Error::NotConfigured)?;
    }
    let given = H::Registers::from_image(&image);
    match crate::first::write_registers(k, hw, on, &given)? {
        Ok(()) => Ok(Progress::Done),
        Err(_) => Err(Error::BadArgument.into()),
    }
}

/// `Untyped.Retype`. A function of its own, so that the names of its
/// destinations are on the stack only while it runs and not in the
/// frame of every call (`scripts/columen-frames.py` holds an entry to
/// half its stack, and the deepest call is another).
#[inline(never)]
fn retype<M: Mem>(
    k: &mut Kernel<M>,
    root: Header,
    on: SlotName,
    m: &Message,
) -> Result<Progress, Stop> {
    let kind = ObjectType::from_raw(m.small(0)?).ok_or(Error::BadArgument)?;
    let size_bits = m.small(1)?;
    let mut slots = [on; WORDS];
    let count = m.count.saturating_sub(2);
    for (index, slot) in slots.iter_mut().enumerate().take(count) {
        *slot = m.slot(k, root, index.saturating_add(2))?;
    }
    let slots = slots.get(..count).ok_or(MISREAD)?;
    k.retype(on, kind, size_bits, slots)
}

/// Make the call of `method` on the capability in `on`, which is of
/// the method's kind and was named by `at`, with its message.
///
/// The calls that take capabilities away go deepest in the kernel
/// proper, and are made from here with nothing else on the stack:
/// every other method is made by a function of its own, whose frame
/// is then no part of theirs (design H3-1).
fn invoke<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    root: Header,
    (on, at): (SlotName, SlotAddr),
    method: Method,
    m: &Message,
    (stands, word): (impl FnOnce(&mut H, u16) -> bool, &mut Option<u64>),
) -> Result<Progress, Stop> {
    match method {
        Method::ThreadSetRoot => k.set_root(on, m.slot(k, root, 0)?, STEPS),
        Method::ThreadSetFaultEndpoint => {
            k.set_fault_endpoint(on, m.slot_or_none(k, root, 0)?, STEPS)
        }
        Method::ThreadSetSpace => k
            .set_space(on, m.slot(k, root, 0)?)
            .map(|()| Progress::Done),
        Method::ThreadSetIpcBuffer => k
            .set_buffer(on, m.slot(k, root, 0)?)
            .map(|()| Progress::Done),
        Method::CNodeDelete => k.delete_at(root, m.index(0, Reach::Remove, at)?, STEPS),
        // It belongs to the thread that makes it until it is over: a
        // thread that is stopped or ends in the middle gives it up,
        // and the copies it blocked can be used again.
        Method::CNodeRevoke => {
            let slot = k.resolve(root, m.index(0, Reach::Revoke, at)?, Reach::Revoke)?;
            let caller = k.current()?.ok_or(Fault::BadAddress(0))?;
            k.revoke_as(caller, slot, STEPS)
        }
        _ => invoke_other(k, hw, root, (on, at), method, m, (stands, word)),
    }
}

/// The methods [`invoke`] does not make itself.
#[inline(never)]
fn invoke_other<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    root: Header,
    (on, at): (SlotName, SlotAddr),
    method: Method,
    m: &Message,
    (stands, word): (impl FnOnce(&mut H, u16) -> bool, &mut Option<u64>),
) -> Result<Progress, Stop> {
    let done = |()| Progress::Done;
    match method {
        Method::UntypedRetype => retype(k, root, on, m),
        Method::FrameMap => {
            let space = m.slot(k, root, 0)?;
            let word = m.value(1)?;
            let access = u8::try_from(word & ACCESS_BITS)
                .ok()
                .and_then(Access::from_raw)
                .ok_or(Error::BadArgument)?;
            let grant = m.slot_or_none(k, root, 2)?;
            k.map(on, space, word & !ACCESS_BITS, access, grant)
                .map(done)
        }
        Method::FrameUnmap => k.unmap(on).map(done),
        Method::FrameSeal => k.seal(on).map(done),
        Method::AddressSpaceSetTrapPage => {
            let frame = m.slot(k, root, 0)?;
            let dispatch = match m.value(1)? {
                u64::MAX => None,
                _ => Some(m.small(1)?),
            };
            // Loud where the program could not tell where it came from.
            if dispatch.is_some() && !H::Registers::DISPATCHES {
                return Err(Error::Unsupported.into());
            }
            k.set_trap_page(on, frame, dispatch).map(done)
        }
        Method::AddressSpaceMapTable | Method::DmaDomainMapTable => {
            let table = m.slot(k, root, 0)?;
            k.map_table(table, on, m.value(1)?, m.small(2)?).map(done)
        }
        // The registers are in the caller's message buffer, read
        // once or written once the call has passed; a caller with no
        // buffer makes neither call.
        Method::ThreadReadRegisters => read_registers(k, hw, on),
        Method::ThreadWriteRegisters => write_registers(k, hw, on),
        // Five words in the caller's message buffer: the count, 1 if
        // the faults are reported anywhere and 0 if not, who called
        // the thread, for whom, and 1 if that call was answered.
        Method::ThreadReadFaults => {
            let caller = k.current()?.ok_or(Fault::BadAddress(0))?;
            if k.thread_buffer(caller)?.is_none() {
                return Err(Error::NotConfigured.into());
            }
            let ((heard, count), whom) = k.read_faults(on)?;
            let words = [
                count.into(),
                heard.into(),
                whom.called_by,
                whom.works_for,
                whom.answered.into(),
            ];
            for (n, word) in (buffer::MESSAGE..).zip(words) {
                k.buffer_store(caller, n, word)?;
            }
            Ok(Progress::Done)
        }
        // Four words there: the counts run, those left, how many times
        // none were, and those run past the budgets that nobody owes.
        Method::SchedContextConsumed => {
            let caller = k.current()?.ok_or(Fault::BadAddress(0))?;
            if k.thread_buffer(caller)?.is_none() {
                return Err(Error::NotConfigured.into());
            }
            let (ran, left, emptied, forgiven, first) = k.consumed(on)?;
            let place = match first {
                None => pair::NONE,
                Some(true) => pair::FIRST,
                Some(false) => pair::SECOND,
            };
            let words = [ran, left, emptied, forgiven, place];
            for (n, word) in (buffer::MESSAGE..).zip(words) {
                k.buffer_store(caller, n, word)?;
            }
            Ok(Progress::Done)
        }
        Method::ThreadBindNotification => k
            .bind_notification(on, m.slot_or_none(k, root, 0)?)
            .map(done),
        Method::ThreadSetPriority => {
            let authority = m.slot(k, root, 1)?;
            k.set_priority(on, m.small(0)?, authority).map(done)
        }
        Method::ThreadBindSchedContext => k.bind_sched(on, m.slot(k, root, 0)?).map(done),
        Method::ThreadSetReserve => k.set_reserve(on, Some(m.slot(k, root, 0)?)).map(done),
        Method::ThreadResume => k.resume(on).map(done),
        Method::ThreadSuspend => k.suspend(on).map(done),
        Method::SchedContextUnbind => k.unbind_sched(on).map(done),
        Method::PageTableUnmap => k.unmap_table(on).map(done),
        // The slots of a CNode's method are looked up by the calls
        // themselves, which know more than a reach: what removing a
        // capability needs depends on the capability. The slot that
        // changes is in the CNode the call is made on, reached
        // through that capability and so with its rights.
        Method::CNodeCopy => k
            .copy_at(
                root,
                m.addr(0, Reach::Use)?,
                m.index(1, Reach::Place, at)?,
                m.rights(2)?,
            )
            .map(done),
        Method::CNodeCopyOwner => k
            .copy_owner_at(
                root,
                m.addr(0, Reach::Own)?,
                m.index(1, Reach::Place, at)?,
                m.rights(2)?,
            )
            .map(done),
        Method::CNodeMint => k
            .mint_at(
                root,
                m.addr(0, Reach::Use)?,
                m.index(1, Reach::Place, at)?,
                m.rights(2)?,
                m.value(3)?,
            )
            .map(done),
        Method::CNodeMove => k
            .move_at(root, m.addr(0, Reach::Take)?, m.index(1, Reach::Place, at)?)
            .map(done),
        Method::ExecGrantBind => k
            .bind_grant(on, m.slot(k, root, 0)?, m.slot(k, root, 1)?)
            .map(done),
        Method::ExecGrantEndorse => k
            .endorse(m.slot(k, root, 0)?, on, m.slot(k, root, 1)?)
            .map(done),
        Method::IommuControlMakeDomain => k
            .make_dma_domain(m.slot(k, root, 0)?, on, m.slot(k, root, 1)?)
            .map(done),
        Method::IommuControlIssueDevice => {
            let group = u16::try_from(m.value(0)?).map_err(|_| Error::BadArgument)?;
            k.issue_device(on, group, m.slot(k, root, 1)?)?;
            hw.device_begins(group);
            Ok(done(()))
        }
        // Whether the group's path is as it was at boot is read from
        // the devices inside the call, when nothing else refuses it
        // (H5-14).
        Method::DmaDomainAttach => k
            .attach(on, m.slot(k, root, 0)?, |group| stands(hw, group))
            .map(done),
        Method::DmaDomainDetach => k.detach_from(on, m.slot(k, root, 0)?).map(done),
        Method::SchedControlConfigure => {
            let (budget, period) = (m.value(1)?, m.value(2)?);
            let core = m.small::<u32>(3)?;
            let sched = m.slot(k, root, 0)?;
            // Time without an end is asked for by its name and by
            // nothing else: a budget that is merely large is a
            // budget, and is refused above its period.
            match (budget, period) {
                (columen_abi::ENDLESS, 0) => k.configure_sched_on(on, sched, true, core),
                (columen_abi::ENDLESS, _) => Err(Error::BadArgument.into()),
                _ => k.configure_budget(on, sched, budget, period, core),
            }
            .map(done)
        }
        Method::SchedControlSetPriority => {
            let (level, most) = (m.small(1)?, m.small(2)?);
            let sched = m.slot(k, root, 0)?;
            k.set_sched_priority(on, sched, level, most).map(done)
        }
        Method::SchedControlSetSecond => {
            let (first, second) = (m.slot(k, root, 0)?, m.slot_or_none(k, root, 1)?);
            k.set_second(on, first, second).map(done)
        }
        Method::SchedControlSetNumber => {
            let sched = m.slot(k, root, 0)?;
            k.set_number(on, sched, m.small(1)?).map(done)
        }
        Method::IrqControlIssueHandler => {
            let (untyped, device) = (m.slot(k, root, 0)?, m.slot(k, root, 1)?);
            let span = (m.small(2)?, m.small(3)?);
            k.issue_handler(on, untyped, device, span, m.small(4)?, m.slot(k, root, 5)?)
                .map(done)
        }
        Method::IrqHandlerSetNotification => {
            let notification = m.slot(k, root, 0)?;
            k.set_notification(hw, on, notification).map(done)
        }
        // The answer is what the handler's interrupts have cost.
        // Whether the entries had been switched off is not said.
        Method::IrqHandlerAck => {
            k.ack(hw, on)?;
            *word = Some(k.handler_cost(on)?);
            Ok(Progress::Done)
        }
        Method::SchedControlInterruptTime => {
            *word = Some(k.interrupt_time(on, m.small(0)?)?);
            Ok(Progress::Done)
        }
        // What the IOMMU refused the group, a word each: the first
        // begins the count anew, the second is the address that goes
        // with the last answer.
        Method::DeviceRefused => {
            *word = Some(hw.refusals(k.device_group(on)?));
            Ok(Progress::Done)
        }
        Method::DeviceRefusedAddress => {
            *word = Some(hw.refused_address(k.device_group(on)?));
            Ok(Progress::Done)
        }
        // What a Reply object says of its caller, a word each.
        Method::ReplyMeeting => {
            *word = Some(k.reply_meeting(on)?);
            Ok(Progress::Done)
        }
        Method::ReplyLost => {
            *word = Some(k.reply_lost(on)?);
            Ok(Progress::Done)
        }
        // One access, made here, with the lock held: none is still to
        // come through a capability a revoke has taken away. A port
        // the kernel keeps is refused as one outside the range is.
        Method::IoPortsRead => {
            let (port, width) = k.may_reach_ports(on, (m.value(0)?, m.value(1)?), false)?;
            let read = hw.port_read(port, width).ok_or(Error::BadArgument)?;
            *word = Some(read.into());
            Ok(Progress::Done)
        }
        Method::IoPortsWrite => {
            let (port, width) = k.may_reach_ports(on, (m.value(0)?, m.value(1)?), true)?;
            let value = width.fits(m.value(2)?).ok_or(Error::BadArgument)?;
            match hw.port_write(port, width, value) {
                true => Ok(Progress::Done),
                false => Err(Error::BadArgument.into()),
            }
        }
        // Made by `invoke` itself and never handed on to here: a
        // slip in that is the kernel's own, and stops it, where a
        // refusal could pass for one the caller had earned.
        Method::ThreadSetRoot
        | Method::ThreadSetFaultEndpoint
        | Method::ThreadSetSpace
        | Method::ThreadSetIpcBuffer
        | Method::CNodeDelete
        | Method::CNodeRevoke => Err(Stop::Fault(Fault::BadAddress(at.raw()))),
        // A row in the table and no call here.
        _ => Err(MISREAD),
    }
}

/// The message a thread sends by a trap, as the kernel is handed it
/// to keep: its header and the words in registers. The words beyond
/// them stay in the thread's message buffer until the message is
/// delivered, and the kernel proper refuses a header that counts any
/// for a thread that has no buffer.
fn carried<R: Registers>(info: MessageInfo, r: &R) -> columen_core::Message {
    let mut words = [0; columen_core::MESSAGE_WORDS];
    for (n, word) in words.iter_mut().enumerate() {
        *word = r.get(Place::Word(n));
    }
    // Words past the count the header says are not the receiver's
    // to see.
    for word in words.iter_mut().skip(usize::from(info.words())) {
        *word = 0;
    }
    columen_core::Message {
        info: info.raw(),
        words,
    }
}

/// The most capabilities a message carries, as a count of slots.
const CAPS: usize = 3;
const _: () =
    assert!(columen_abi::MAX_TRANSFER_CAPS == 3 && columen_core::MAX_MESSAGE_CAPS == CAPS);

/// The capabilities a message carries, as the sender's message
/// buffer names them (kernel spec §6.1.3): as many as the header
/// counts, each word read once, here, and checked in the kernel's own
/// copy. Returns them with their number.
fn given<M: Mem>(
    k: &Kernel<M>,
    thread: Header,
    info: MessageInfo,
) -> Result<([(SlotAddr, Give); CAPS], usize), Stop> {
    let mut items = [(SlotAddr::root(0), Give::Move); CAPS];
    let count = usize::from(info.caps());
    for (place, item) in (0u16..).zip(items.iter_mut()).take(count) {
        let at = buffer::GIVEN.saturating_add(place.saturating_mul(2));
        // A thread with no buffer names no capability.
        let slot = k.buffer_word(thread, at)?.ok_or(Error::NotConfigured)?;
        let how = k
            .buffer_word(thread, at.saturating_add(1))?
            .ok_or(Error::NotConfigured)?;
        let give = match Transfer::from_raw(how).ok_or(Error::BadArgument)? {
            Transfer::Give => Give::Move,
            Transfer::Copy(rights) => Give::Copy(rights),
        };
        *item = (SlotAddr::from_raw(slot), give);
    }
    Ok((items, count))
}

/// Where a thread takes the capabilities of a message it receives,
/// and what it accepts of them, as its message buffer says: each
/// word read once, here. A thread with no buffer names no slot, so
/// it is handed no capability whatever it would accept.
fn taken<M: Mem>(k: &Kernel<M>, thread: Header) -> Result<([SlotAddr; CAPS], usize, Accept), Stop> {
    let mut slots = [SlotAddr::root(0); CAPS];
    let Some(word) = k.buffer_word(thread, buffer::TAKING)? else {
        return Ok((slots, 0, Accept::ANY));
    };
    let taking = Taking::from_raw(word).ok_or(Error::BadArgument)?;
    let count = usize::from(taking.slots());
    for (place, slot) in (0u16..).zip(slots.iter_mut()).take(count) {
        let at = buffer::TAKEN.saturating_add(place);
        let word = k.buffer_word(thread, at)?.ok_or(Error::NotConfigured)?;
        *slot = SlotAddr::from_raw(word);
    }
    Ok((slots, count, Accept::said(taking)))
}

/// [`given`], with each slot looked up from the thread's root CNode
/// now: for the traps that do not keep the addresses.
fn sent_by<M: Mem>(
    k: &Kernel<M>,
    thread: Header,
    root: Header,
    info: MessageInfo,
) -> Result<([(SlotName, Give); CAPS], usize), Stop> {
    let (named, count) = given(k, thread, info)?;
    let nowhere = SlotName {
        cnode: root,
        index: 0,
    };
    let mut items = [(nowhere, Give::Move); CAPS];
    for (item, (addr, give)) in items.iter_mut().zip(named).take(count) {
        *item = (k.resolve_item(root, addr, give)?, give);
    }
    Ok((items, count))
}

/// The two lowest bits of the address word of `Frame.Map`: the access.
const ACCESS_BITS: u64 = 3;

/// A call on an endpoint: the message goes to a receiver or the
/// thread joins the queue, and either way it waits for its answer,
/// until the count in the timeout register at the latest (kernel
/// spec §6.1, §8.1).
///
/// The traps that carry a message are functions of their own, never
/// built into [`make`]: what they keep of a message is then no part
/// of the stack of a call on another object, which is the deepest
/// the kernel goes (design H3-1).
#[inline(never)]
fn call<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    r: &H::Registers,
    thread: Header,
    info: MessageInfo,
) -> Result<Progress, Stop> {
    let message = carried(info, r);
    let via = SlotAddr::from_raw(r.get(Place::Capability));
    let (items, sent) = given(k, thread, info)?;
    let (slots, named, accept) = taken(k, thread)?;
    k.call_until(
        thread,
        via,
        items.get(..sent).ok_or(MISREAD)?,
        (slots.get(..named).ok_or(MISREAD)?, accept),
        hw.steps(),
        (r.get(Place::Timeout), Some(message)),
    )
}

/// `Send`: only to a receiver that waits; the sender goes on.
#[inline(never)]
fn send<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    r: &H::Registers,
) -> Result<Progress, Stop> {
    let thread = k.current()?.ok_or(Fault::BadAddress(0))?;
    let root = k.thread_root(thread)?.ok_or(Error::NotConfigured)?;
    let info = MessageInfo::from_raw(r.get(Place::Info)).ok_or(Error::BadArgument)?;
    let message = carried(info, r);
    let via = k.resolve(
        root,
        SlotAddr::from_raw(r.get(Place::Capability)),
        Reach::Use,
    )?;
    let (items, sent) = sent_by(k, thread, root, info)?;
    let items = items.get(..sent).ok_or(MISREAD)?;
    k.send_now(via, items, hw.steps(), (Some(message), Some(thread)))
}

/// `Recv`: a message that waits is taken now; otherwise the thread
/// waits for one, as the timeout register says. The answer, the
/// badge and the message's words are written when the thread is next
/// on a core.
#[inline(never)]
fn recv<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    r: &H::Registers,
) -> Result<Progress, Stop> {
    let thread = k.current()?.ok_or(Fault::BadAddress(0))?;
    let at = SlotAddr::from_raw(r.get(Place::Capability));
    let reply = SlotAddr::from_raw(r.get(Place::Second));
    let (slots, named, accept) = taken(k, thread)?;
    k.recv_until(
        thread,
        (at, reply),
        (slots.get(..named).ok_or(MISREAD)?, accept),
        hw.steps(),
        r.get(Place::Timeout),
    )
}

/// `ReplyRecv`: the answer through the Reply capability, then a
/// receive at the endpoint with the same Reply object. An error of
/// the first half has changed nothing, and but for `ReplyUsed` ends
/// the trap. After an answer that went, it is out whatever the
/// second half comes to. How it went is said beside how the receive
/// ended ([`Answered::marks`]); `answer` has it where that is in
/// this trap.
#[inline(never)]
fn reply_recv<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    r: &H::Registers,
    answer: &mut Option<Answered>,
    late: &mut Option<Error>,
) -> Result<Progress, Stop> {
    let thread = k.current()?.ok_or(Fault::BadAddress(0))?;
    let root = k.thread_root(thread)?.ok_or(Error::NotConfigured)?;
    let info = MessageInfo::from_raw(r.get(Place::Info)).ok_or(Error::BadArgument)?;
    let message = carried(info, r);
    let by = SlotAddr::from_raw(r.get(Place::Capability));
    let at = SlotAddr::from_raw(r.get(Place::Second));
    let reply = k.resolve(root, by, Reach::Use)?;
    // Everything the buffer says is read before the answer
    // goes: what the receive half is made with is what the
    // thread had written when it made the trap.
    let (items, sent) = sent_by(k, thread, root, info)?;
    let (slots, named, accept) = taken(k, thread)?;
    let items = items.get(..sent).ok_or(MISREAD)?;
    // An answer that finds nobody (the caller's call ended
    // first) is the old caller's matter, not this thread's:
    // the receive is made all the same, so a server whose
    // request died does not have to notice (C-L-6). Any
    // other error is the thread's own and refuses the whole.
    let answered = match k.reply(reply, items, Some(message), Some(thread)) {
        // Of a caller that could not take the answer as sent and
        // was let go with the reason, what the answer named is the
        // server's still. The receive is made all the same (a
        // server on its caller's time has none now and must wait).
        Ok(answered) => answered,
        Err(Stop::Refused(Error::ReplyUsed)) => Answered::Nobody,
        Err(e) => return Err(e),
    };
    // Anything but an answer that went whole the server is told of
    // with how that receive ends (C-IPC-4, C-IPC-5, C-IPC-8).
    if answered != Answered::Whole {
        k.tell_later(thread, answered)?;
    }
    let received = k.recv_until(
        thread,
        (at, by),
        (slots.get(..named).ok_or(MISREAD)?, accept),
        hw.steps(),
        r.get(Place::Timeout),
    );
    // A receive that got as far as an answer or a wait says it with
    // that answer; any other end says it in this trap's status.
    if !matches!(received, Ok(Progress::Done)) {
        *answer = Some(answered);
        if answered != Answered::Whole {
            k.tell_later(thread, Answered::Whole)?;
        }
    }
    // A receive refused after an answer that went does not
    // refuse the call: the answer may have taken lent time
    // from a thread that another core runs, and only after
    // a call that was made are the other cores told to stop
    // what they can no longer run. The status still says
    // what the receive was refused for (C-L-10).
    match received {
        Err(Stop::Refused(e)) if answered != Answered::Nobody => {
            *late = Some(e);
            Ok(Progress::Done)
        }
        other => other,
    }
}

/// What a call that was judged one is, made on the kernel: the trap
/// number, the capability and the message header are read from the
/// registers once, here.
fn make<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    r: &H::Registers,
    other: &mut impl FnMut(&Kernel<M>, &H::Registers) -> bool,
    (unknown, yields, answer, late): (
        &mut Option<u64>,
        &mut bool,
        &mut Option<Answered>,
        &mut Option<Error>,
    ),
    stands: impl FnOnce(&mut H, u16) -> bool,
    word: &mut Option<u64>,
) -> Result<Progress, Stop> {
    let number = r.get(Place::Trap);
    let Some(trap) = Trap::from_raw(number) else {
        if !other(k, r) {
            *unknown = Some(number);
        }
        return Ok(Progress::Done);
    };
    match trap {
        // The rest of its turn: the thread goes to the tail of its
        // core's queue once the call is answered, and the head runs.
        Trap::Yield => {
            *yields = true;
            Ok(Progress::Done)
        }
        Trap::Call => {
            let thread = k.current()?.ok_or(Fault::BadAddress(0))?;
            // A thread with no root CNode names nothing: its own
            // state is judged before anything it names (kernel spec
            // §6.1.2, the order of errors).
            let root = k.thread_root(thread)?.ok_or(Error::NotConfigured)?;
            let info = MessageInfo::from_raw(r.get(Place::Info)).ok_or(Error::BadArgument)?;
            let name = k.resolve(
                root,
                SlotAddr::from_raw(r.get(Place::Capability)),
                Reach::Use,
            )?;
            let at = k.slot(name)?;
            let cap = k.cap(at)?.filter(|c| !c.zombie).ok_or(Error::EmptySlot)?;
            if cap.kind == ObjectType::Endpoint {
                return call(k, hw, r, thread, info);
            }
            let method = Method::from_raw(info.label())
                .filter(|m| m.object() == cap.kind)
                .ok_or(Error::BadMethod)?;
            let message = Message::read(method, info, r)?;
            // The slot is looked up as the method's row says it is
            // used; every row says `Use` so far, which is how it was
            // found.
            let at = SlotAddr::from_raw(r.get(Place::Capability));
            let name = match message.layout.on {
                Reach::Use => name,
                on => k.resolve(root, at, on)?,
            };
            invoke(k, hw, root, (name, at), method, &message, (stands, word))
        }
        Trap::Signal => {
            let thread = k.current()?.ok_or(Fault::BadAddress(0))?;
            let root = k.thread_root(thread)?.ok_or(Error::NotConfigured)?;
            let at = SlotAddr::from_raw(r.get(Place::Capability));
            let name = k.resolve(root, at, Reach::Use)?;
            // The thread that waited there, if one did, is ready:
            // its core is told when this core is done here.
            k.signal(name).map(|_| Progress::Done)
        }
        // With bits there the thread has them as its answer and goes
        // on; with none it waits and leaves the core. Either way the
        // answer is written when the thread is next on a core, by
        // the kernel proper, and not by the status below.
        // The deadline is a count of the processor's time; nought
        // asks only for what is there, and all ones waits without
        // end (kernel spec §8.1).
        Trap::Wait => {
            let thread = k.current()?.ok_or(Fault::BadAddress(0))?;
            let at = SlotAddr::from_raw(r.get(Place::Capability));
            k.wait_until(thread, at, r.get(Place::Timeout))
                .map(|_| Progress::Done)
        }
        Trap::Send => send(k, hw, r),
        Trap::Recv => recv(k, hw, r),
        Trap::ReplyRecv => reply_recv(k, hw, r, answer, late),
    }
}

/// An entry from the program the core runs, whose registers the
/// machine was given ([`Machine::arrive`]). `core` is the only core
/// of `cores` that has been started: it answers the records for the
/// others, which the kernel proper allows only for a core that has
/// not started. `other` is asked about a trap
/// number the ABI does not know, made from the trap page: a test
/// image's own calls; it answers whether the number is one of its,
/// and may look at the kernel, within the call, to say so.
///
/// # Errors
/// A fault of the kernel's own: the machine stops.
pub fn entered<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    core: u32,
    cores: u32,
    entry: impl Into<Entry>,
    mut other: impl FnMut(&Kernel<M>, &H::Registers) -> bool,
) -> Result<Went, Fault> {
    // A counter that was written is not the time: no deadline is
    // looked at with it (review finding C-T-17).
    if !hw.counter_stands() {
        return Ok(Went::Moved);
    }
    // The time, for every deadline the entry may look at or set.
    let began = hw.time();
    k.advance(began);
    let at = match entry.into() {
        Entry::Fault {
            vector,
            error,
            address,
        } => {
            if stale(k, hw, core, (vector, error, address))? {
                return Ok(Went::Back);
            }
            return Ok(Went::Fault(Why::Processor {
                vector,
                error,
                address,
            }));
        }
        // Another core asks this one to look at its records: it
        // does, tells its controller so, and goes on with what it
        // runs then, which the records may have changed.
        // A core that had set its idle word looks at its queue of
        // ready threads too: the same interrupt tells it of both.
        // The same interrupt tells a core that it has gained a
        // deadline earlier than its timer is set for: it sets the
        // timer as it leaves, whatever it was interrupted for.
        Entry::Interrupt(Interrupt::Serve) => {
            k.serve(core, hw)?;
            k.retimed(core, hw)?;
            hw.handled();
            return interrupted(k, hw, core, began, None);
        }
        // The core's timer: the waits whose deadline has come end,
        // as many as one look may, and the timer is set for what is
        // left, at once if that is due too. One that fires with
        // nothing due (the wait ended as it fired) costs the look.
        Entry::Interrupt(Interrupt::Timer) => {
            k.expire(core, hw)?;
            hw.handled();
            return interrupted(k, hw, core, began, None);
        }
        Entry::Interrupt(Interrupt::Gone) => return Ok(Went::Back),
        // A device's interrupt, at a vector for handlers. The
        // controller is told whatever the kernel made of it: one
        // that is nobody's, or an unbound or switched-off handler's,
        // is counted and gone on from, never a stop.
        //
        // On a machine where no device's interrupt is delivered the
        // kernel has no such vectors, and one that arrives was asked
        // for by nothing, as below.
        Entry::Interrupt(Interrupt::Outside(n)) if asked_for(k, n) => {
            let whose = outside(k, hw, core, n)?;
            hw.handled();
            return interrupted(k, hw, core, began, whose);
        }
        // Nothing else is asked of any device. One that
        // arrives all the same is not passed over in silence: the
        // controller would hold back every later one.
        Entry::Interrupt(_) => {
            return Ok(Went::Unbuilt(
                "an interrupt nothing asked for, while a program ran",
            ))
        }
        Entry::Call => {
            let Some(r) = hw.registers_mut() else {
                return Ok(Went::Unbuilt("a call with no registers of the caller"));
            };
            // The processor saved the address after the instruction.
            r.instruction().wrapping_sub(H::Registers::CALL_LENGTH)
        }
    };
    let _ = hw.runs_again(None);
    let Some(registers) = hw.registers_mut().map(|r| *r) else {
        return Ok(Went::Unbuilt("a call with no registers of the caller"));
    };
    if hw.short_paths() && short(k, hw, core, at, &registers)? {
        return Ok(Went::Back);
    }
    let mut judged = Trapped::Call;
    let (mut unknown, mut yields, mut answered, mut late) = (None, false, None, None);
    let mut word = None;
    // Unsettled: the answer is written below while the registers of
    // the thread that called are still on the core, and only then
    // does the core look at what runs next.
    let ran = k.run_unsettled(core, hw, |k, hw| {
        judged = k.judge_trap(at, H::Registers::CALL_LENGTH)?;
        match judged {
            Trapped::Call => make(
                k,
                hw,
                &registers,
                &mut other,
                (&mut unknown, &mut yields, &mut answered, &mut late),
                |hw: &mut H, group| hw.path_stands(group),
                &mut word,
            ),
            Trapped::Dispatch(_) | Trapped::Fault => Ok(Progress::Done),
        }
    });
    let ran = match ran {
        Ok(ran) => Ok(ran),
        Err(Stop::Refused(error)) => Err(error),
        Err(Stop::Fault(fault)) => return Err(fault),
    };
    let pending = Pending {
        at,
        judged,
        unknown,
        yields,
        answer: answered,
        late,
        word,
    };
    match ran {
        Ok(Ran::Waiting) => waited(k, hw, core, cores, pending),
        ran => answer(k, hw, core, ran, pending),
    }
}

/// Whether a fault is one the tables already answer, so that the
/// program runs the same instruction again and nobody is told (review
/// finding A64-9). Asked with the lock held, as every look at the
/// tables is.
fn stale<M: Mem, H: Enters>(
    k: &Kernel<M>,
    hw: &mut H,
    core: u32,
    (vector, error, address): (u64, u64, u64),
) -> Result<bool, Fault> {
    let asked = match H::Registers::may_be_stale(vector, error) {
        None => None,
        Some(access) => {
            let run = k.running(core)?.thread;
            run.zip(hw.registers_mut().map(|r| r.instruction()))
                .map(|(thread, at)| (thread, at, access))
        }
    };
    let asked = match asked {
        None => None,
        Some((thread, at, access)) => {
            Some((thread, at, address, k.reaches_now(core, address, access)?))
        }
    };
    Ok(hw.runs_again(asked))
}

/// The usual `Call` and `ReplyRecv`, on the kernel proper's short path
/// (core spec §4v): `false`, with nothing changed, if this trap is
/// neither, and the general path makes it. A `true` leaves the core
/// with the thread that was called or answered.
// Its frame is its own: the general path is asked after it, not in it.
#[inline(never)]
fn short<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    core: u32,
    at: u64,
    r: &H::Registers,
) -> Result<bool, Fault> {
    let calls = match Trap::from_raw(r.get(Place::Trap)) {
        Some(Trap::Call) => true,
        Some(Trap::ReplyRecv) => false,
        _ => return Ok(false),
    };
    // (A call of the kernel's own has no deadline to say, and says
    // nought: it goes no further than this.)
    let usual = MessageInfo::from_raw(r.get(Place::Info)).filter(|info| {
        info.caps() == 0
            && info.words() <= REGISTER_WORDS
            && r.get(Place::Timeout) != columen_abi::NO_WAIT
    });
    let looked = match usual {
        None => Err(NotShort::Message),
        Some(info) => {
            let trap = ((at, H::Registers::CALL_LENGTH), r.get(Place::Timeout));
            let name = SlotAddr::from_raw(r.get(Place::Capability));
            if calls {
                k.short_call(core, trap, name)
            } else {
                k.short_answer(core, trap, (SlotAddr::from_raw(r.get(Place::Second)), name))
            }
            .map(|c| (c, carried(info, r)))
        }
    };
    hw.went_short(looked.as_ref().map(|(c, _)| c).map_err(|why| *why));
    let Ok((c, message)) = looked else {
        return Ok(false);
    };
    // The call was made: said where its number was, before the
    // registers leave the core with the thread. How it ends is said
    // there when the thread goes on.
    if let Some(r) = hw.registers_mut() {
        r.set(Place::Trap, 0);
    }
    k.short_go(hw, &c, message)?;
    Ok(true)
}

/// Where an interrupt that the kernel has handled leaves the core.
/// What the kernel did for it is not counted against the thread the
/// core goes back to (kernel spec §8.2): the interrupt was a device's,
/// another core's or the clock's, and a thread that is interrupted
/// often would otherwise pay for its neighbours.
fn interrupted<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    core: u32,
    began: u64,
    vector: Option<u8>,
) -> Result<Went, Fault> {
    // The kernel is told this time too, so the counter is asked
    // again whether it is the one the core started with.
    if !hw.counter_stands() {
        return Ok(Went::Moved);
    }
    let now = hw.time();
    k.advance(now);
    let counts = now.saturating_sub(began);
    // What it cost, for whoever reads the core's count and the
    // handler's: all of it with the lock held.
    k.interrupt_cost(core, vector, counts)?;
    if k.running(core)?.thread.is_none() {
        return Ok(Went::Idle);
    }
    k.uncount(core, counts)?;
    Ok(Went::Back)
}

/// What a look at a call that waits found.
enum Looked {
    /// It waits no more.
    Ran(Ran),
    /// It waits for a core that has started, which answers for
    /// itself, when the lock is free.
    Others,
    /// It waits, and for no core that could answer.
    Nobody,
}

/// A call that took something away has returned when every core has
/// forgotten it. This core answers the records for those that have
/// not started, for as long as that alone can end the wait.
fn look<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    core: u32,
    cores: u32,
) -> Result<Looked, Fault> {
    for _ in 0..MOST_LOOKS {
        let mut others = false;
        for other in (0..cores).filter(|other| *other != core) {
            if k.has_started(other)? {
                others = true;
            } else {
                k.serve_for_unstarted(other)?;
            }
        }
        // What the IOMMUs have answered by now, for every record
        // that waits for them, this core's or another's.
        k.iommu_answered(hw.answered())?;
        match k.retire_unsettled(core, hw)? {
            Ran::Waiting if others => return Ok(Looked::Others),
            Ran::Waiting => {}
            ran => return Ok(Looked::Ran(ran)),
        }
    }
    Ok(Looked::Nobody)
}

/// Look at a call that waits ([`Went::Waiting`]), with the lock: the
/// first time by [`entered`], and again by whoever let the lock go
/// in between.
///
/// # Errors
/// A fault of the kernel's own: the machine stops.
pub fn waited<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    core: u32,
    cores: u32,
    pending: Pending,
) -> Result<Went, Fault> {
    match look(k, hw, core, cores)? {
        Looked::Others => {
            // Nothing to run is looked for while the core waits; the
            // cores this call gave something to run are told now.
            k.settle_core(core, hw)?;
            Ok(Went::Waiting(pending))
        }
        Looked::Nobody => Ok(Went::Unbuilt("a record nobody answers")),
        Looked::Ran(ran) => answer(k, hw, core, Ok(ran), pending),
    }
}

/// Where a call that has returned leaves the thread and the core.
fn answer<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    core: u32,
    ran: Result<Ran, Error>,
    pending: Pending,
) -> Result<Went, Fault> {
    let Pending {
        at,
        judged,
        unknown,
        yields,
        answer,
        late,
        word,
    } = pending;
    let status = match ran {
        // The thread was stopped before the call was made: the call
        // was not made, and is made again if the thread runs again.
        Ok(Ran::Stopped) => {
            if let Some(r) = hw.registers_mut() {
                r.go_to(at);
            }
            return settled(k, hw, core, false);
        }
        Ok(Ran::Waiting) => return Ok(Went::Unbuilt("a record nobody answers")),
        Ok(Ran::Done) => match judged {
            Trapped::Call => match unknown {
                Some(number) => return Ok(Went::Fault(Why::NoSuchTrap(number))),
                None => late.map_or(0, |e| u64::from(e.raw())),
            },
            Trapped::Fault => return Ok(Went::Fault(Why::TrapOutsideTrapPage)),
            Trapped::Dispatch(entry) => return dispatched(k, hw, core, entry),
        },
        Ok(Ran::Preempted) => u64::from(Error::Preempted.raw()),
        Err(error) => u64::from(error.raw()),
    };
    // A `ReplyRecv` that got as far as its receive says how its
    // answer went beside what that receive was refused for; a
    // receive that waits or was answered says it with that answer.
    let status = match (status, answer) {
        (0, _) | (_, None) => status,
        (_, Some(answered)) => status | answered.marks(),
    };
    // The answer goes where the thread's registers are: on the
    // core still, whether or not the thread still runs, since the
    // core has not looked at its queue yet. A core in a call of its
    // own keeps the registers of a thread that still exists, also
    // when it is told to stop running it (review finding C-R-5): so
    // they have left only for a thread that is being destroyed,
    // which is owed no answer.
    let running = k.running(core)?.thread.is_some();
    match hw.registers_mut() {
        Some(r) => {
            r.set(Place::Trap, status);
            // A call that answers with a word: the first message
            // register, and a header that says one word.
            if let (0, Some(answer)) = (status, word) {
                if let Some(info) = MessageInfo::new(0, 1, 0) {
                    r.set(Place::Word(0), answer);
                    r.set(Place::Info, info.raw());
                }
            }
        }
        None if running => {
            return Ok(Went::Unbuilt(
                "an answer for a thread whose registers left the core",
            ))
        }
        None => {}
    }
    settled(k, hw, core, yields)
}

/// The thread trapped from outside its trap page, and its address
/// space asked for such traps: it goes on at `entry` in that page
/// (kernel spec §5.2, trap dispatch). Nothing but the instruction
/// pointer is written. The processor left the address after the trap in
/// `rcx` and the flags in `r11`, and both are the thread's own values,
/// as is every other register: the kernel says nothing here that the
/// program does not know. Registers that have left belong to a thread
/// that is being destroyed, as for an answer.
fn dispatched<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    core: u32,
    entry: u64,
) -> Result<Went, Fault> {
    match hw.registers_mut() {
        Some(r) => r.go_to(entry),
        None if k.running(core)?.thread.is_some() => {
            return Ok(Went::Unbuilt(
                "a trap to send on, and no registers of its thread",
            ))
        }
        None => {}
    }
    settled(k, hw, core, false)
}

/// The last thing a core does for a call: the thread that asked to
/// yield goes to the tail of its queue, the core looks at its queue
/// if it runs nothing, a thread that is put on the core gets the
/// answer it waited for, and the cores with something new to run
/// are told. What the core runs then need not be what called.
fn settled<M: Mem, H: Enters>(
    k: &mut Kernel<M>,
    hw: &mut H,
    core: u32,
    yields: bool,
) -> Result<Went, Fault> {
    // A thread the call stopped has left the core already; one that
    // yields leaves it here, and the core settles in the same step.
    if !(yields && k.yield_core(core, hw)?) {
        k.settle_core(core, hw)?;
    }
    Ok(if k.running(core)?.thread.is_some() {
        Went::Back
    } else {
        Went::Idle
    })
}
