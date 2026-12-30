//! Capabilities by kind, and the methods of each (kernel spec §4.2).
//!
//! Every method is written by one function, [`invoke`], from
//! arguments that say what each word is. Before anything is sent the
//! arguments are held against the ABI's own table
//! (`columen_abi::arguments`): a call the table does not describe is
//! refused here with [`Error::Layout`], so this crate cannot go on
//! writing a layout the ABI has left.

use crate::buffer::Buffer;
use crate::{judged, Error, Gate, Registers};
use columen_abi::arguments::{self, Word, NO_SLOT};
use columen_abi::ports::Width;
use columen_abi::refused;
use columen_abi::{pair, Access, MessageInfo, Method, ObjectType, Rights, SlotAddr, Trap};
use core::marker::PhantomData;

/// One message word of a method, by what it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arg {
    /// A slot of the caller.
    Slot(SlotAddr),
    /// A slot of the caller, or none.
    SlotOrNone(Option<SlotAddr>),
    /// An index in the CNode the call is made on.
    Index(u32),
    /// A number.
    Value(u64),
    /// A set of rights.
    Rights(Rights),
}

impl Arg {
    /// Whether the table's word at this place is of this kind.
    const fn fits(self, word: Word) -> bool {
        matches!(
            (self, word),
            (Arg::Slot(_), Word::Slot(_) | Word::Slots(_))
                | (Arg::SlotOrNone(_), Word::SlotOrNone(_))
                | (Arg::Index(_), Word::Index(_))
                | (Arg::Value(_), Word::Value)
                | (Arg::Rights(_), Word::Rights)
        )
    }

    /// The word that crosses the boundary.
    #[must_use]
    pub fn raw(self) -> u64 {
        match self {
            Arg::Slot(slot) | Arg::SlotOrNone(Some(slot)) => slot.raw(),
            Arg::SlotOrNone(None) => NO_SLOT,
            Arg::Index(index) => u64::from(index),
            Arg::Value(value) => value,
            Arg::Rights(rights) => u64::from(rights.raw()),
        }
    }
}

/// What a method answered beside its status.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Answer {
    /// The header the kernel left.
    pub info: u64,
    /// The words the kernel left in registers.
    pub words: [u64; 6],
}

/// Invoke `method` on the capability in `on` with `args`. Words
/// beyond the six that registers carry go through `buffer`.
///
/// # Errors
/// [`Error::Layout`] if `args` are not what the ABI's table says the
/// method takes, [`Error::TooLong`] or [`Error::NoBuffer`] for a
/// message that cannot be written; nothing was sent in those cases.
/// Otherwise the kernel's answer.
pub fn invoke<G: Gate>(
    gate: &G,
    buffer: Option<&Buffer<'_>>,
    on: SlotAddr,
    method: Method,
    args: &[Arg],
) -> Result<Answer, Error> {
    let layout = arguments::layout(method).ok_or(Error::Layout(method))?;
    let count = u8::try_from(args.len()).map_err(|_| Error::TooLong)?;
    if !layout.takes(count) {
        return Err(Error::Layout(method));
    }
    for (n, arg) in args.iter().enumerate() {
        match layout.word(n) {
            Some(word) if arg.fits(word) => {}
            _ => return Err(Error::Layout(method)),
        }
    }
    let info = MessageInfo::new(method.raw(), count, 0).ok_or(Error::TooLong)?;
    let mut r = Registers::of(Trap::Call);
    r.capability = on.raw();
    r.info = info.raw();
    for (n, arg) in args.iter().enumerate() {
        match r.words.get_mut(n) {
            Some(word) => *word = arg.raw(),
            None => buffer
                .ok_or(Error::NoBuffer)?
                .put_word(n.saturating_sub(r.words.len()), arg.raw())?,
        }
    }
    gate.enter(&mut r);
    judged(r.trap)?;
    Ok(Answer {
        info: r.info,
        words: r.words,
    })
}

/// A kind of object, for [`Cap`].
pub trait Kind {
    /// The object type.
    const TYPE: ObjectType;
}

macro_rules! kinds {
    ($( $(#[$doc:meta])* $name:ident = $ty:ident; )+) => {
        $(
            $(#[$doc])*
            #[derive(Clone, Copy, PartialEq, Eq, Debug)]
            pub struct $name;
            impl Kind for $name {
                const TYPE: ObjectType = ObjectType::$ty;
            }
        )+
    };
}

kinds! {
    /// Untyped memory.
    Untyped = Untyped;
    /// A frame.
    Frame = Frame;
    /// An address space.
    Space = AddressSpace;
    /// A thread.
    Thread = Thread;
    /// A scheduling context.
    Sched = SchedContext;
    /// An endpoint.
    Endpoint = Endpoint;
    /// A notification.
    Notification = Notification;
    /// A Reply object.
    Reply = Reply;
    /// A CNode.
    CNode = CNode;
    /// A page table.
    PageTable = PageTable;
    /// An interrupt handler.
    IrqHandler = IrqHandler;
    /// A DMA domain.
    DmaDomain = DmaDomain;
    /// A group of device functions.
    Device = Device;
    /// The right to make memory executable, or a ticket or bound
    /// grant made from it.
    ExecGrant = ExecGrant;
    /// The right to make DMA domains.
    IommuControl = IommuControl;
    /// The right to issue interrupt handlers.
    IrqControl = IrqControl;
    /// The I/O ports: a range of them.
    IoPorts = IoPorts;
    /// The right to hand out processor time.
    SchedControl = SchedControl;
}

/// A slot that its holder believes holds a capability of kind `K`.
/// The belief is bookkeeping: the kernel judges each call by what is
/// in the slot.
#[derive(PartialEq, Eq, Debug)]
pub struct Cap<K> {
    slot: SlotAddr,
    kind: PhantomData<K>,
}

impl<K> Clone for Cap<K> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<K> Copy for Cap<K> {}

impl<K> Cap<K> {
    /// The capability its holder says is in `slot`.
    #[must_use]
    pub const fn at(slot: SlotAddr) -> Cap<K> {
        Cap {
            slot,
            kind: PhantomData,
        }
    }

    /// Its slot.
    #[must_use]
    pub const fn slot(self) -> SlotAddr {
        self.slot
    }
}

/// How the kernel is reached for a call: the gate, and the thread's
/// message buffer if it has one.
pub struct Kernel<'a, G: Gate> {
    /// The gate.
    pub gate: &'a G,
    /// The thread's message buffer.
    pub buffer: Option<Buffer<'a>>,
}

// Not derived: that would ask the gate itself to be copied, of which
// this holds only a reference.
impl<G: Gate> Clone for Kernel<'_, G> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<G: Gate> Copy for Kernel<'_, G> {}

impl<'a, G: Gate> Kernel<'a, G> {
    /// Through `gate`, with no message buffer.
    #[must_use]
    pub const fn new(gate: &'a G) -> Kernel<'a, G> {
        Kernel { gate, buffer: None }
    }

    /// The same with the thread's message buffer.
    #[must_use]
    pub const fn with(self, buffer: Buffer<'a>) -> Kernel<'a, G> {
        Kernel {
            gate: self.gate,
            buffer: Some(buffer),
        }
    }

    fn call(&self, on: SlotAddr, method: Method, args: &[Arg]) -> Result<Answer, Error> {
        invoke(self.gate, self.buffer.as_ref(), on, method, args)
    }

    fn done(&self, on: SlotAddr, method: Method, args: &[Arg]) -> Result<(), Error> {
        self.call(on, method, args).map(|_| ())
    }

    fn word(&self, on: SlotAddr, method: Method, args: &[Arg]) -> Result<u64, Error> {
        let answer = self.call(on, method, args)?;
        // The kernel says how many words it answered with: a method
        // that answers with one and did not is no answer of nought.
        MessageInfo::from_raw(answer.info)
            .filter(|info| info.words() == 1)
            .ok_or(Error::BadAnswer(answer.info))?;
        Ok(answer.words[0])
    }
}

/// The most objects one `Retype` through [`Cap::retype`] makes: what
/// fits in registers beside the type and the size.
pub const RETYPE_MOST: usize = 4;

impl Cap<Untyped> {
    /// `Untyped.Retype`: make one object of `kind` and `2^bits` bytes
    /// in each of `into` (the size is read for kinds that have one).
    /// At most [`RETYPE_MOST`] without a message buffer.
    ///
    /// # Errors
    /// The kernel's; `Preempted` means zeroing went one step on and
    /// the same call is to be made again ([`crate::again`]).
    pub fn retype<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        kind: ObjectType,
        bits: u8,
        into: &[SlotAddr],
    ) -> Result<(), Error> {
        let mut args = [Arg::Value(0); MOST_ARGS];
        let mut count = 0usize;
        let head = [
            Arg::Value(u64::from(kind.raw())),
            Arg::Value(u64::from(bits)),
        ];
        for arg in head
            .into_iter()
            .chain(into.iter().map(|slot| Arg::Slot(*slot)))
        {
            *args.get_mut(count).ok_or(Error::TooLong)? = arg;
            count = count.saturating_add(1);
        }
        k.done(
            self.slot,
            Method::UntypedRetype,
            args.get(..count).ok_or(Error::TooLong)?,
        )
    }
}

/// The most words a method written here has.
const MOST_ARGS: usize = 32;

impl Cap<Frame> {
    /// `Frame.Map` at `address` in `space`. An executable mapping
    /// names its ticket or bound grant.
    ///
    /// # Errors
    /// The kernel's. [`Error::Kernel`] of `BadArgument` without a trap
    /// for an address that is no multiple of a page.
    pub fn map<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        space: Cap<Space>,
        address: u64,
        access: Access,
        run: Option<Ticket>,
    ) -> Result<(), Error> {
        if address & (columen_abi::PAGE_SIZE.saturating_sub(1)) != 0 {
            return Err(Error::Kernel(columen_abi::Error::BadArgument));
        }
        k.done(
            self.slot,
            Method::FrameMap,
            &[
                Arg::Slot(space.slot),
                Arg::Value(address | u64::from(access.raw())),
                Arg::SlotOrNone(run.map(|t| t.0)),
            ],
        )
    }

    /// `Frame.Map` at `address` in `domain`: a device behind it reaches the
    /// frame there.
    ///
    /// # Errors
    /// As [`Self::map`]; the kernel refuses an executable one.
    pub fn map_for_device<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        domain: Cap<DmaDomain>,
        address: u64,
        access: Access,
    ) -> Result<(), Error> {
        self.map(k, Cap::at(domain.slot), address, access, None)
    }

    /// `Frame.Unmap`: remove the mapping made through this capability.
    ///
    /// # Errors
    /// The kernel's.
    pub fn unmap<G: Gate>(self, k: &Kernel<'_, G>) -> Result<(), Error> {
        k.done(self.slot, Method::FrameUnmap, &[])
    }

    /// `Frame.Seal`, for the rest of the frame's life.
    ///
    /// # Errors
    /// The kernel's.
    pub fn seal<G: Gate>(self, k: &Kernel<'_, G>) -> Result<(), Error> {
        k.done(self.slot, Method::FrameSeal, &[])
    }
}

impl Cap<Space> {
    /// `AddressSpace.SetTrapPage`: register the page of trap stubs
    /// that `frame` maps here, once. `dispatch` is the offset of a
    /// dispatch stub in it, if the space is to have trap dispatch.
    ///
    /// # Errors
    /// The kernel's.
    pub fn set_trap_page<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        frame: Cap<Frame>,
        dispatch: Option<u64>,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::AddressSpaceSetTrapPage,
            &[
                Arg::Slot(frame.slot),
                Arg::Value(dispatch.unwrap_or(u64::MAX)),
            ],
        )
    }

    /// `AddressSpace.MapTable`: install the empty `table` for
    /// `address` at `level`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn map_table<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        table: Cap<PageTable>,
        address: u64,
        level: u8,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::AddressSpaceMapTable,
            &[
                Arg::Slot(table.slot),
                Arg::Value(address),
                Arg::Value(u64::from(level)),
            ],
        )
    }
}

impl Cap<PageTable> {
    /// `PageTable.Unmap`: take the empty table out of where it is.
    ///
    /// # Errors
    /// The kernel's.
    pub fn unmap<G: Gate>(self, k: &Kernel<'_, G>) -> Result<(), Error> {
        k.done(self.slot, Method::PageTableUnmap, &[])
    }
}

impl Cap<Thread> {
    /// `Thread.SetSpace`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn set_space<G: Gate>(self, k: &Kernel<'_, G>, space: Cap<Space>) -> Result<(), Error> {
        k.done(self.slot, Method::ThreadSetSpace, &[Arg::Slot(space.slot)])
    }

    /// `Thread.SetRoot`: the CNode the thread's slot addresses start
    /// from.
    ///
    /// # Errors
    /// The kernel's; `Preempted` is to be made again.
    pub fn set_root<G: Gate>(self, k: &Kernel<'_, G>, root: Cap<CNode>) -> Result<(), Error> {
        k.done(self.slot, Method::ThreadSetRoot, &[Arg::Slot(root.slot)])
    }

    /// `Thread.SetIPCBuffer`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn set_buffer<G: Gate>(self, k: &Kernel<'_, G>, frame: Cap<Frame>) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::ThreadSetIpcBuffer,
            &[Arg::Slot(frame.slot)],
        )
    }

    /// `Thread.SetFaultEndpoint`: where the thread's faults are
    /// reported from now on, with this capability's badge, or nowhere.
    /// The thread gets a copy of its own, which no program can name: a
    /// cell needs no capability to its handler, and a revoke of the
    /// handler's takes the copy too.
    ///
    /// # Errors
    /// The kernel's.
    pub fn set_fault_endpoint<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        endpoint: Option<Cap<Endpoint>>,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::ThreadSetFaultEndpoint,
            &[Arg::SlotOrNone(endpoint.map(|e| e.slot))],
        )
    }

    /// `Thread.BindSchedContext`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn bind_sched<G: Gate>(self, k: &Kernel<'_, G>, sched: Cap<Sched>) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::ThreadBindSchedContext,
            &[Arg::Slot(sched.slot)],
        )
    }

    /// `Thread.SetReserve`: the SchedContext the kernel binds to the
    /// thread only when it is left with work and no time.
    ///
    /// # Errors
    /// The kernel's.
    pub fn set_reserve<G: Gate>(self, k: &Kernel<'_, G>, sched: Cap<Sched>) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::ThreadSetReserve,
            &[Arg::Slot(sched.slot)],
        )
    }

    /// `Thread.SetPriority`: the thread's level, 0 to 63, until it is
    /// given its time anew. No higher than the most of `authority`,
    /// the thread on whose behalf this is asked.
    ///
    /// # Errors
    /// The kernel's.
    pub fn set_priority<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        level: u8,
        authority: Cap<Thread>,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::ThreadSetPriority,
            &[Arg::Value(u64::from(level)), Arg::Slot(authority.slot)],
        )
    }

    /// `Thread.BindNotification`: the notification the thread also
    /// listens to in a receive, or none. The thread gets a copy of its
    /// own, to take bits with.
    ///
    /// # Errors
    /// The kernel's.
    pub fn bind_notification<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        notification: Option<Cap<Notification>>,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::ThreadBindNotification,
            &[Arg::SlotOrNone(notification.map(|n| n.slot))],
        )
    }

    /// `Thread.Resume`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn resume<G: Gate>(self, k: &Kernel<'_, G>) -> Result<(), Error> {
        k.done(self.slot, Method::ThreadResume, &[])
    }

    /// `Thread.Suspend`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn suspend<G: Gate>(self, k: &Kernel<'_, G>) -> Result<(), Error> {
        k.done(self.slot, Method::ThreadSuspend, &[])
    }

    /// `Thread.ReadRegisters` of a stopped thread, through the
    /// caller's message buffer.
    ///
    /// # Errors
    /// [`Error::NoBuffer`] without a buffer, before any trap; the
    /// kernel's. `Busy` is to be tried again.
    pub fn read_registers<G: Gate>(
        self,
        k: &Kernel<'_, G>,
    ) -> Result<[u64; crate::buffer::IMAGE], Error> {
        let buffer = k.buffer.ok_or(Error::NoBuffer)?;
        k.done(self.slot, Method::ThreadReadRegisters, &[])?;
        Ok(buffer.image())
    }

    /// `Thread.WriteRegisters` of a stopped thread, through the
    /// caller's message buffer.
    ///
    /// # Errors
    /// [`Error::NoBuffer`] without a buffer, before any trap; the
    /// kernel's. `Busy` is to be tried again.
    pub fn write_registers<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        image: &[u64; crate::buffer::IMAGE],
    ) -> Result<(), Error> {
        k.buffer.ok_or(Error::NoBuffer)?.put_image(image)?;
        k.done(self.slot, Method::ThreadWriteRegisters, &[])
    }

    /// `Thread.ReadFaults`, through the caller's message buffer: how
    /// many faults the thread has had, whether they are reported
    /// anywhere, who called it, for whom it works and whether it has
    /// answered.
    ///
    /// # Errors
    /// [`Error::NoBuffer`] without a buffer, before any trap; the
    /// kernel's; [`Error::BadAnswer`] for a second word that is
    /// neither yes nor no.
    pub fn read_faults<G: Gate>(self, k: &Kernel<'_, G>) -> Result<Faults, Error> {
        let buffer = k.buffer.ok_or(Error::NoBuffer)?;
        k.done(self.slot, Method::ThreadReadFaults, &[])?;
        let flag = |n| match buffer.word(n) {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(Error::BadAnswer(other)),
        };
        Ok(Faults {
            count: buffer.word(0),
            heard: flag(1)?,
            called_by: buffer.word(2),
            works_for: buffer.word(3),
            answered: flag(4)?,
        })
    }
}

/// What [`Cap::read_faults`] says of a thread.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Faults {
    /// How many it has had.
    pub count: u64,
    /// Whether they are reported anywhere.
    pub heard: bool,
    /// Who called it: the badge of the message it took last, nought
    /// when it waits for the next.
    pub called_by: u64,
    /// For whom: a number the holder of the SchedControl gave out
    /// ([`Cap::set_number`]), nought for nobody.
    pub works_for: u64,
    /// Whether that call was answered: what the thread does since is
    /// its own doing.
    pub answered: bool,
}

/// What [`Cap::consumed`] says of a SchedContext.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Consumed {
    /// How many counts of the time counter threads have run on it since
    /// it was made. A later answer can be less by what interrupts took
    /// meanwhile: take the difference with [`Consumed::since`].
    pub ran: u64,
    /// How many are left of its budget now.
    pub left: u64,
    /// How many times none were left of a budget.
    pub emptied: u64,
    /// How many were run past its budgets that no later budget pays
    /// for.
    pub forgiven: u64,
    /// Its place in a pair ([`Cap::set_second`]); `None` in none.
    pub pair: Option<Place>,
}

/// The place of a SchedContext in a pair.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    /// It is the one that is bound and lent.
    First,
    /// It is what the first's thread goes on on.
    Second,
}

impl Consumed {
    /// How many counts were run since an earlier answer.
    #[must_use]
    pub const fn since(self, earlier: Self) -> u64 {
        self.ran.saturating_sub(earlier.ran)
    }
}

impl Cap<Sched> {
    /// `SchedContext.Consumed`, through the caller's message buffer.
    ///
    /// # Errors
    /// [`Error::NoBuffer`] without a buffer, before any trap;
    /// [`Error::BadAnswer`] for a place there is not; the kernel's.
    pub fn consumed<G: Gate>(self, k: &Kernel<'_, G>) -> Result<Consumed, Error> {
        let buffer = k.buffer.ok_or(Error::NoBuffer)?;
        k.done(self.slot, Method::SchedContextConsumed, &[])?;
        Ok(Consumed {
            ran: buffer.word(0),
            left: buffer.word(1),
            emptied: buffer.word(2),
            forgiven: buffer.word(3),
            pair: match buffer.word(4) {
                pair::NONE => None,
                pair::FIRST => Some(Place::First),
                pair::SECOND => Some(Place::Second),
                other => return Err(Error::BadAnswer(other)),
            },
        })
    }

    /// `SchedContext.Unbind`: take the context from the thread it is
    /// bound or lent to.
    ///
    /// # Errors
    /// The kernel's.
    pub fn unbind<G: Gate>(self, k: &Kernel<'_, G>) -> Result<(), Error> {
        k.done(self.slot, Method::SchedContextUnbind, &[])
    }
}

impl Cap<SchedControl> {
    /// `SchedControl.Configure`: give `sched` a budget in every
    /// period, in counts of the time counter, on `core`. A budget of
    /// nought takes the time away.
    ///
    /// # Errors
    /// The kernel's.
    pub fn configure<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        sched: Cap<Sched>,
        budget: u64,
        period: u64,
        core: u32,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::SchedControlConfigure,
            &[
                Arg::Slot(sched.slot),
                Arg::Value(budget),
                Arg::Value(period),
                Arg::Value(u64::from(core)),
            ],
        )
    }

    /// `SchedControl.SetPriority`: the level and the most that go to
    /// a thread with `sched`, 0 to 63 both: which of the ready threads
    /// of its core runs first, and the highest level that may be set
    /// on its authority ([`Cap::set_priority`]).
    ///
    /// # Errors
    /// The kernel's.
    pub fn set_priority<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        sched: Cap<Sched>,
        level: u8,
        most: u8,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::SchedControlSetPriority,
            &[
                Arg::Slot(sched.slot),
                Arg::Value(u64::from(level)),
                Arg::Value(u64::from(most)),
            ],
        )
    }

    /// `SchedControl.SetSecond`: a thread that has `first` goes on on
    /// `second` when `first` is used up, or on nothing (kernel spec
    /// §8.4).
    ///
    /// # Errors
    /// The kernel's.
    pub fn set_second<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        first: Cap<Sched>,
        second: Option<Cap<Sched>>,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::SchedControlSetSecond,
            &[
                Arg::Slot(first.slot),
                Arg::SlotOrNone(second.map(|s| s.slot)),
            ],
        )
    }

    /// `SchedControl.SetNumber`: whom threads work for whose own time
    /// `sched` is; nought for nobody (kernel spec §4.3c).
    ///
    /// # Errors
    /// The kernel's.
    pub fn set_number<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        sched: Cap<Sched>,
        number: u64,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::SchedControlSetNumber,
            &[Arg::Slot(sched.slot), Arg::Value(number)],
        )
    }

    /// `SchedControl.InterruptTime`: the counts the kernel has spent
    /// on interrupts on `core`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn interrupt_time<G: Gate>(self, k: &Kernel<'_, G>, core: u32) -> Result<u64, Error> {
        k.word(
            self.slot,
            Method::SchedControlInterruptTime,
            &[Arg::Value(u64::from(core))],
        )
    }
}

impl Cap<Reply> {
    /// `Reply.Meeting`: the number of the meeting the caller it holds
    /// came by, or nought if it holds none.
    ///
    /// # Errors
    /// The kernel's.
    pub fn meeting<G: Gate>(self, k: &Kernel<'_, G>) -> Result<u64, Error> {
        k.word(self.slot, Method::ReplyMeeting, &[])
    }

    /// `Reply.Lost`: how many callers it has let go without an answer.
    ///
    /// # Errors
    /// The kernel's.
    pub fn lost<G: Gate>(self, k: &Kernel<'_, G>) -> Result<u64, Error> {
        k.word(self.slot, Method::ReplyLost, &[])
    }
}

/// The slot a method changes is named by its index in the CNode the
/// method is made on, and the kernel finds that CNode by the index of
/// its capability in the caller's root CNode: made through a
/// capability that is itself in a second CNode, each of these is
/// `InvalidSlot`.
impl Cap<CNode> {
    /// `CNode.Copy` of the capability in `from` into this CNode's
    /// slot `index`, with at most `rights`, never the owner's.
    ///
    /// # Errors
    /// The kernel's.
    pub fn copy<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        from: SlotAddr,
        index: u32,
        rights: Rights,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::CNodeCopy,
            &[Arg::Slot(from), Arg::Index(index), Arg::Rights(rights)],
        )
    }

    /// `CNode.CopyOwner`: a copy that keeps the owner's right.
    ///
    /// # Errors
    /// The kernel's.
    pub fn copy_owner<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        from: SlotAddr,
        index: u32,
        rights: Rights,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::CNodeCopyOwner,
            &[Arg::Slot(from), Arg::Index(index), Arg::Rights(rights)],
        )
    }

    /// `CNode.Mint`: a copy with a badge.
    ///
    /// # Errors
    /// The kernel's.
    pub fn mint<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        from: SlotAddr,
        index: u32,
        rights: Rights,
        badge: u64,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::CNodeMint,
            &[
                Arg::Slot(from),
                Arg::Index(index),
                Arg::Rights(rights),
                Arg::Value(badge),
            ],
        )
    }

    /// `CNode.Move` of the capability in `from` into slot `index`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn move_in<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        from: SlotAddr,
        index: u32,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::CNodeMove,
            &[Arg::Slot(from), Arg::Index(index)],
        )
    }

    /// `CNode.Delete` of the capability in slot `index`.
    ///
    /// # Errors
    /// The kernel's; `Preempted` is to be made again.
    pub fn delete<G: Gate>(self, k: &Kernel<'_, G>, index: u32) -> Result<(), Error> {
        k.done(self.slot, Method::CNodeDelete, &[Arg::Index(index)])
    }

    /// `CNode.Revoke`: remove everything derived from the capability
    /// in slot `index`.
    ///
    /// # Errors
    /// The kernel's; `Preempted` is to be made again.
    pub fn revoke<G: Gate>(self, k: &Kernel<'_, G>, index: u32) -> Result<(), Error> {
        k.done(self.slot, Method::CNodeRevoke, &[Arg::Index(index)])
    }
}

/// What an executable mapping names: a ticket for the one frame, or a
/// grant bound to the one address space.
///
/// It does not say its slot. A ticket is ended by deleting it, which
/// is enough only while there is no copy of it: a copy of a ticket
/// would outlive that, and nothing could call it back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ticket(SlotAddr);

impl Ticket {
    /// The bound grant in `grant`, to map with.
    #[must_use]
    pub const fn bound(grant: Cap<ExecGrant>) -> Ticket {
        Ticket(grant.slot)
    }
}

impl Cap<ExecGrant> {
    /// `ExecGrant.Bind`: a capability bound to `space`, into `to`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn bind<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        space: Cap<Space>,
        to: SlotAddr,
    ) -> Result<Cap<ExecGrant>, Error> {
        k.done(
            self.slot,
            Method::ExecGrantBind,
            &[Arg::Slot(space.slot), Arg::Slot(to)],
        )?;
        Ok(Cap::at(to))
    }

    /// `ExecGrant.Endorse`: an exec ticket for the sealed `frame`,
    /// into `to`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn endorse<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        frame: Cap<Frame>,
        to: SlotAddr,
    ) -> Result<Ticket, Error> {
        k.done(
            self.slot,
            Method::ExecGrantEndorse,
            &[Arg::Slot(frame.slot), Arg::Slot(to)],
        )?;
        Ok(Ticket(to))
    }
}

impl Cap<IommuControl> {
    /// `IommuControl.MakeDomain` from `memory`, into `to`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn make_domain<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        memory: Cap<Untyped>,
        to: SlotAddr,
    ) -> Result<Cap<DmaDomain>, Error> {
        k.done(
            self.slot,
            Method::IommuControlMakeDomain,
            &[Arg::Slot(memory.slot), Arg::Slot(to)],
        )?;
        Ok(Cap::at(to))
    }

    /// `IommuControl.IssueDevice`: the Device object of `group`, into
    /// `to`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn issue_device<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        group: u16,
        to: SlotAddr,
    ) -> Result<Cap<Device>, Error> {
        k.done(
            self.slot,
            Method::IommuControlIssueDevice,
            &[Arg::Value(u64::from(group)), Arg::Slot(to)],
        )?;
        Ok(Cap::at(to))
    }
}

impl Cap<DmaDomain> {
    /// `DMADomain.Attach` of `device`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn attach<G: Gate>(self, k: &Kernel<'_, G>, device: Cap<Device>) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::DmaDomainAttach,
            &[Arg::Slot(device.slot)],
        )
    }

    /// `DMADomain.Detach` of `device`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn detach<G: Gate>(self, k: &Kernel<'_, G>, device: Cap<Device>) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::DmaDomainDetach,
            &[Arg::Slot(device.slot)],
        )
    }

    /// `DMADomain.MapTable`: as [`Cap::<Space>::map_table`].
    ///
    /// # Errors
    /// The kernel's.
    pub fn map_table<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        table: Cap<PageTable>,
        address: u64,
        level: u8,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::DmaDomainMapTable,
            &[
                Arg::Slot(table.slot),
                Arg::Value(address),
                Arg::Value(u64::from(level)),
            ],
        )
    }
}

/// What the IOMMU refused a group since its holder last asked
/// (`Device.Refused`).
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Refusals {
    /// How many accesses, as many as were noted.
    pub count: u32,
    /// The function of the group that made the last of them: bus,
    /// device and function in one number, as its segment has them.
    pub function: u16,
    /// Whether the last was a write.
    pub write: bool,
    /// The IOMMU lost some of what it had to say: there may have been
    /// more, of this group or not.
    pub lost: bool,
    /// The group's IOMMU cannot interrupt: ask from time to time, a
    /// handler may never be signalled.
    pub silent: bool,
    /// Where the last went, as the device named the address.
    pub address: u64,
}

impl Cap<Device> {
    /// `Device.Refused`: how many accesses of the group were refused
    /// since the last question, and whose the last was. Begins the
    /// count anew.
    ///
    /// # Errors
    /// The kernel's.
    pub fn refused<G: Gate>(self, k: &Kernel<'_, G>) -> Result<Refusals, Error> {
        let word = k.word(self.slot, Method::DeviceRefused, &[])?;
        let part = |from: u32, most: u64| word.checked_shr(from).unwrap_or(0) & most;
        Ok(Refusals {
            count: u32::try_from(part(0, 0xffff_ffff)).unwrap_or(u32::MAX),
            function: u16::try_from(part(refused::FUNCTION_SHIFT, 0xffff)).unwrap_or(u16::MAX),
            write: word & refused::WRITE != 0,
            lost: word & refused::LOST != 0,
            silent: word & refused::SILENT != 0,
            address: 0,
        })
    }

    /// `Device.RefusedAddress`: the address that goes with the last
    /// answer of [`Self::refused`].
    ///
    /// # Errors
    /// The kernel's.
    pub fn refused_address<G: Gate>(self, k: &Kernel<'_, G>) -> Result<u64, Error> {
        k.word(self.slot, Method::DeviceRefusedAddress, &[])
    }

    /// Both questions, the address in the answer.
    ///
    /// # Errors
    /// The kernel's.
    pub fn refusals<G: Gate>(self, k: &Kernel<'_, G>) -> Result<Refusals, Error> {
        let last = self.refused(k)?;
        let address = match last.count {
            0 => 0,
            _ => self.refused_address(k)?,
        };
        Ok(Refusals { address, ..last })
    }
}

impl Cap<IoPorts> {
    /// `IoPorts.Read`: what `width` bytes at `port` read as.
    ///
    /// # Errors
    /// The kernel's: `BadArgument` for a port outside the range, and
    /// for one the kernel keeps.
    pub fn read<G: Gate>(self, k: &Kernel<'_, G>, port: u16, width: Width) -> Result<u32, Error> {
        let words = [Arg::Value(port.into()), Arg::Value(width.raw().into())];
        let word = k.word(self.slot, Method::IoPortsRead, &words)?;
        Ok(u32::try_from(word).unwrap_or(u32::MAX))
    }

    /// `IoPorts.Write`: `width` bytes of `value` at `port`.
    ///
    /// # Errors
    /// As [`Self::read`], and `BadArgument` for a value that has more
    /// bytes.
    pub fn write<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        port: u16,
        width: Width,
        value: u32,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::IoPortsWrite,
            &[
                Arg::Value(port.into()),
                Arg::Value(width.raw().into()),
                Arg::Value(value.into()),
            ],
        )
    }
}

/// The place of the handler that hears what the IOMMU refuses its
/// group: after the last entry of the group's interrupt table.
pub const REFUSED: u64 = 64;

/// What `IrqControl.IssueHandler` is told.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Handler {
    /// The memory the handler is made from.
    pub memory: Cap<Untyped>,
    /// The device.
    pub device: Cap<Device>,
    /// The first entry of the group's table; [`REFUSED`] for what the
    /// IOMMU refuses the group, with a count of one, on core 0.
    pub first: u64,
    /// How many entries.
    pub count: u64,
    /// The core.
    pub core: u32,
}

impl Cap<IrqControl> {
    /// `IrqControl.IssueHandler`, into `to`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn issue_handler<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        what: Handler,
        to: SlotAddr,
    ) -> Result<Cap<IrqHandler>, Error> {
        k.done(
            self.slot,
            Method::IrqControlIssueHandler,
            &[
                Arg::Slot(what.memory.slot),
                Arg::Slot(what.device.slot),
                Arg::Value(what.first),
                Arg::Value(what.count),
                Arg::Value(u64::from(what.core)),
                Arg::Slot(to),
            ],
        )?;
        Ok(Cap::at(to))
    }
}

impl Cap<IrqHandler> {
    /// `IRQHandler.SetNotification`.
    ///
    /// # Errors
    /// The kernel's.
    pub fn set_notification<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        notification: Cap<Notification>,
    ) -> Result<(), Error> {
        k.done(
            self.slot,
            Method::IrqHandlerSetNotification,
            &[Arg::Slot(notification.slot)],
        )
    }

    /// `IRQHandler.Ack`: the counts the kernel has spent on this
    /// handler's interrupts.
    ///
    /// # Errors
    /// The kernel's.
    pub fn ack<G: Gate>(self, k: &Kernel<'_, G>) -> Result<u64, Error> {
        k.word(self.slot, Method::IrqHandlerAck, &[])
    }
}

/// Every method this crate writes: those the ABI's table lays out.
/// A test holds this list to the table, both ways.
pub const OFFERED: &[Method] = &[
    Method::UntypedRetype,
    Method::FrameMap,
    Method::FrameUnmap,
    Method::FrameSeal,
    Method::AddressSpaceSetTrapPage,
    Method::AddressSpaceMapTable,
    Method::ThreadSetSpace,
    Method::ThreadSetIpcBuffer,
    Method::ThreadSetFaultEndpoint,
    Method::ThreadBindSchedContext,
    Method::ThreadBindNotification,
    Method::ThreadResume,
    Method::ThreadSuspend,
    Method::ThreadReadRegisters,
    Method::ThreadWriteRegisters,
    Method::ThreadSetRoot,
    Method::ThreadReadFaults,
    Method::SchedContextConsumed,
    Method::ThreadSetReserve,
    Method::ThreadSetPriority,
    Method::SchedContextUnbind,
    Method::ReplyMeeting,
    Method::ReplyLost,
    Method::CNodeCopy,
    Method::CNodeCopyOwner,
    Method::CNodeMint,
    Method::CNodeMove,
    Method::CNodeDelete,
    Method::CNodeRevoke,
    Method::IrqHandlerSetNotification,
    Method::IrqHandlerAck,
    Method::DmaDomainAttach,
    Method::DmaDomainDetach,
    Method::DmaDomainMapTable,
    Method::PageTableUnmap,
    Method::ExecGrantBind,
    Method::ExecGrantEndorse,
    Method::IommuControlMakeDomain,
    Method::IommuControlIssueDevice,
    Method::IrqControlIssueHandler,
    Method::SchedControlConfigure,
    Method::SchedControlInterruptTime,
    Method::SchedControlSetPriority,
    Method::SchedControlSetSecond,
    Method::SchedControlSetNumber,
    Method::IoPortsRead,
    Method::IoPortsWrite,
    Method::DeviceRefused,
    Method::DeviceRefusedAddress,
];
