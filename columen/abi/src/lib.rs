//! What Columen's user space and kernel share (kernel spec §4): the trap
//! numbers, the object types, the methods of each object, the rights, the
//! error codes and the header of a message.
//!
//! This crate is **the** list of operations. The tables in the kernel spec
//! (§3.2, §4.1, §4.2) are checked against it word for word by this crate's
//! tests, so neither can change alone. An operation that is not here does
//! not exist; adding one needs a written case (spec §4.2).
//!
//! Everything here is a number with a name. Each number is written out and
//! never derived from the order of a list, so reordering the source changes
//! nothing; decoding is total (an unknown number is `None`, never a
//! panic), since every number arrives from the other side of the trust
//! boundary.
//!
//! **The ABI is a draft**: [`ABI_VERSION`] is 0 and numbers may still
//! change, until the first boot milestone fixes them. Not here yet: the
//! arguments of each method (they come with each method's model), the
//! register assignment of each architecture (the arch crates), and the
//! layout of the IPC buffer beyond its size.
#![no_std]

/// The version of this ABI. 0 means draft: no compatibility is promised.
pub const ABI_VERSION: u32 = 0;

/// Message words carried in registers (spec §5.2). A message this short
/// never touches the IPC buffer.
pub const REGISTER_WORDS: u8 = 6;

/// The most bytes one `Untyped.Retype` zeroes with the kernel's lock
/// held. A call that needs more zeroed answers `Preempted` after one
/// step; the caller makes the same call again, and each such answer
/// has zeroed this much more of the untyped object, which stays zeroed
/// for whoever calls next (kernel spec §3.4a).
pub const ZERO_STEP: u64 = 1 << 16;

/// The most message words a message can have after the header; those
/// past [`REGISTER_WORDS`] are in the thread's IPC buffer, one 4 KiB
/// frame. Sized by `MapBatch` ([`MAX_BATCH_ENTRIES`] of two words); provisional
/// until the pager is measured.
pub const MAX_MESSAGE_WORDS: u8 = 240;

/// The most capabilities one message can *transfer* through an endpoint.
/// A method's capability arguments are not counted here: they are slot
/// indices in message words, which the kernel looks up (spec §4.2).
pub const MAX_TRANSFER_CAPS: u8 = 3;

const _: () = assert!(REGISTER_WORDS <= MAX_MESSAGE_WORDS);

/// Set in the status word of a `ReplyRecv` that ends with an error
/// (or `Preempted`) in its receive half: the answer was delivered
/// and the Reply object is free, so the trap is not to be made again
/// as it was; the server goes on with `Recv`. An error with
/// [`ANSWER_LOST`] in its place is the receive half's too, after an
/// answer that found nobody. An error with neither is the reply
/// half's, and nothing has changed.
pub const REPLIED: u64 = 1 << 32;

/// Set by the kernel alone, always beside [`REPLIED`], in a status
/// word a server has after a `ReplyRecv` whose caller could not take
/// the answer as it was sent (its capabilities, or words beyond the
/// registers): the caller was let go with the reason as its answer
/// (review finding C-K4-1), the Reply object is free, and every
/// capability the answer named is still in the server's slot, a gift
/// too (review finding C-IPC-4). The receive half is made all the
/// same, and the two bits come with whatever it next answers the
/// server with, once: the next message, whose status has no error
/// bits, a deadline that passed, a wait that was ended, or the error
/// of a receive that ended at once (review finding C-IPC-5). A
/// server looks at this bit before it handles what it received.
pub const CAPS_KEPT: u64 = 1 << 33;

/// Set by the kernel alone, never beside [`REPLIED`], in a status
/// word a server has after a `ReplyRecv` whose answer found nobody:
/// the Reply object is one, and holds no caller, because the call had
/// ended (a deadline, a cancelled wait, a thread that is gone) or was
/// answered before. The Reply object is free, and every capability
/// the answer named is still in the server's slot. That is no error of
/// the server's: the receive half is made all the same (review finding
/// C-L-6), and this bit comes as [`CAPS_KEPT`] does, once, with
/// whatever that receive answers the server with (review finding
/// C-IPC-8). So a status with neither bit and no error says that the
/// answer before it was delivered whole.
pub const ANSWER_LOST: u64 = 1 << 34;

/// Set in the header of a message that reports a thread's fault
/// (spec §4.3a), by the kernel alone: a header with it is refused from
/// a program ([`MessageInfo::from_raw`]), so a receiver that sees it
/// knows the message is a fault and not a call. It says no more than
/// that. It does not say whose fault: any thread can be made to
/// report its faults at any endpoint it can send to, and who sent a
/// message is told by the badge, as for a call.
pub const FAULT_REPORT: u64 = 1 << 32;

/// Set in the header a receive is answered with when what ended it
/// is no message but the bits of the notification the thread is
/// bound to (spec §6.3a), by the kernel alone: a header with it is
/// refused from a program. The bits are where a message's badge
/// would be; there are no words, and the Reply object the receive
/// brought holds nobody.
pub const NOTIFIED: u64 = 1 << 33;

/// The answer of `Device.Refused` (kernel spec §7.5). How many
/// accesses were refused is its low half.
pub mod refused {
    /// Where the number of the function that made the last of them
    /// begins: 16 bits.
    pub const FUNCTION_SHIFT: u32 = 32;
    /// The last of them was a write.
    pub const WRITE: u64 = 1 << 48;
    /// An IOMMU lost some of what it had to say: there may have been
    /// more than are counted, of this group or not.
    pub const LOST: u64 = 1 << 49;
    /// The group's IOMMU cannot interrupt, never or not at present
    /// (it did too often): the handler may not be signalled, and whoever
    /// wants to know asks from time to time until this is not said.
    pub const SILENT: u64 = 1 << 50;
}

/// The message that reports a fault (spec §4.3a): the label is the
/// [`Fault`], the words are these, and no capability goes with it.
/// The thread waits as a caller does. Whatever ends the wait, it runs
/// the instruction again with the registers it had: the label, words
/// and capabilities of an answer are dropped, and a handler that has
/// not mended the cause, moved the thread on or suspended it hears of
/// the same fault again.
pub mod fault {
    /// The address of the instruction.
    pub const INSTRUCTION: usize = 0;
    /// The address a page fault was about; the number of a trap that
    /// is none; otherwise 0.
    pub const ADDRESS: usize = 1;
    /// The processor's error code, where it gives one, else 0. For a
    /// page fault at an address no program has, a fixed value
    /// ([`crate::x86_64::OUTSIDE_ERROR`],
    /// [`crate::aarch64::OUTSIDE_ERROR`]): what the kernel has mapped
    /// there is not told.
    pub const ERROR: usize = 2;
    /// The processor's number for what it raised; 0 for a trap. On
    /// arm64 the exception class and [`crate::aarch64::CAUSE`].
    pub const CAUSE: usize = 3;
    /// How many faults the thread has had, this one included: it
    /// stops at the largest number and does not wrap.
    pub const COUNT: usize = 4;
    /// The words of the message.
    pub const WORDS: u8 = 5;
}
const _: () = assert!(fault::WORDS <= REGISTER_WORDS);

/// Declares an enum whose variants each have a written-out number and a
/// name as the spec spells it, with total decoding and a list of all.
macro_rules! numbered {
    (
        $(#[$meta:meta])*
        $vis:vis enum $name:ident: $raw:ty {
            $( $(#[$vmeta:meta])* $variant:ident = $value:literal, $text:literal; )+
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        $vis enum $name {
            $( $(#[$vmeta])* $variant, )+
        }

        impl $name {
            /// Every value, in the order of its numbers.
            pub const ALL: &'static [$name] = &[ $( $name::$variant, )+ ];

            /// The number that crosses the kernel boundary.
            #[must_use]
            pub const fn raw(self) -> $raw {
                match self {
                    $( $name::$variant => $value, )+
                }
            }

            /// The value for a number, or `None` for a number that names
            /// nothing.
            #[must_use]
            pub const fn from_raw(raw: $raw) -> Option<$name> {
                match raw {
                    $( $value => Some($name::$variant), )+
                    _ => None,
                }
            }

            /// The name, as the kernel spec spells it.
            #[must_use]
            pub const fn name(self) -> &'static str {
                match self {
                    $( $name::$variant => $text, )+
                }
            }
        }
    };
}

numbered! {
    /// The traps (spec §4.1). Every kernel entry by a thread's own doing
    /// is one of these; any other trap number is a fault message.
    pub enum Trap: u64 {
        /// On an endpoint: send and wait for the reply. On any other
        /// object: invoke a [`Method`].
        ///
        /// A message sent by a trap is its header, the words in
        /// registers ([`REGISTER_WORDS`]) and, for a thread that has
        /// a message buffer ([`buffer`]), the words beyond them and
        /// the capabilities the buffer names. A header that counts
        /// more words than registers hold, or any capability, from a
        /// thread with no buffer is refused with `NotConfigured`.
        Call = 0, "Call";
        /// Answer one call and wait for the next.
        ReplyRecv = 1, "ReplyRecv";
        /// Wait for a message or for the thread's bound notification.
        Recv = 2, "Recv";
        /// Deliver a one-way message only if a receiver is waiting.
        Send = 3, "Send";
        /// OR bits into a notification and wake the thread waiting there
        /// (one at most, spec §6.3).
        Signal = 4, "Signal";
        /// Wait for notification bits, return and clear them.
        Wait = 5, "Wait";
        /// Give up the rest of the current budget slice.
        Yield = 6, "Yield";
    }
}

impl Trap {
    /// Whether the trap can block, and so takes a timeout.
    #[must_use]
    pub const fn blocks(self) -> bool {
        matches!(self, Trap::Call | Trap::ReplyRecv | Trap::Recv | Trap::Wait)
    }
}

numbered! {
    /// The kinds of object (spec §3.2): twelve made from untyped memory,
    /// and eight control objects that the kernel makes at boot and `Retype`
    /// never does.
    pub enum ObjectType: u8 {
        /// A power-of-two range of physical memory.
        Untyped = 1, "Untyped";
        /// A page or large page.
        Frame = 2, "Frame";
        /// A page-table root.
        AddressSpace = 3, "AddressSpace";
        /// A thread of execution.
        Thread = 4, "Thread";
        /// A CPU budget, period and core.
        SchedContext = 5, "SchedContext";
        /// A rendezvous point for synchronous messages.
        Endpoint = 6, "Endpoint";
        /// A word of event bits with a queue of waiters.
        Notification = 7, "Notification";
        /// The right to answer one call.
        Reply = 8, "Reply";
        /// A table of capability slots.
        CNode = 9, "CNode";
        /// One interrupt line or MSI vector.
        IrqHandler = 10, "IRQHandler";
        /// An IOMMU context for one device function.
        DmaDomain = 11, "DMADomain";
        /// One page of translation tables for an address space or a DMA
        /// domain. Never mappable as memory.
        PageTable = 12, "PageTable";
        /// One group of device functions the machine cannot tell
        /// apart, to put a DMA domain in front of. Made only by
        /// `IommuControl.IssueDevice`.
        Device = 13, "Device";
        /// Control object: one CPU's power controls.
        Core = 32, "Core";
        /// Control object: sleep entry and wake sources.
        Platform = 33, "Platform";
        /// Control object: replace the kernel.
        Update = 34, "Update";
        /// Control object: the right to make memory executable.
        ExecGrant = 35, "ExecGrant";
        /// Control object: the right to make DMA domains.
        IommuControl = 36, "IommuControl";
        /// Control object: the right to issue interrupt handlers.
        IrqControl = 37, "IrqControl";
        /// Control object: the right to hand out processor time.
        SchedControl = 38, "SchedControl";
        /// Control object: the machine's I/O ports, on x86-64 alone. The
        /// badge of a capability to it is a range of them ([`ports`]).
        IoPorts = 39, "IoPorts";
    }
}

impl ObjectType {
    /// Whether this is a control object: made by the kernel at boot,
    /// never by `Retype`.
    #[must_use]
    pub const fn is_control(self) -> bool {
        self.raw() >= 32
    }

    /// Whether `Retype` makes one from *device* untyped memory: frames,
    /// and nothing else. A thread or a CNode placed on a device's
    /// registers would let the kernel's own writes drive the device, and
    /// so would the header of a smaller piece of device untyped memory
    /// (spec §3.2).
    #[must_use]
    pub const fn from_device_memory(self) -> bool {
        matches!(self, ObjectType::Frame)
    }

    /// Whether `Retype` can make one from untyped memory with no other
    /// authority. Only objects that give their holder nothing but the
    /// memory they are made of qualify. Whatever stands for hardware or
    /// for authority is made another way: a DMA domain by
    /// `IommuControl.MakeDomain`, an interrupt handler by
    /// `IrqControl.IssueHandler`, control objects by the kernel at boot.
    /// The list is written out, so that a new object type is not
    /// retypable until someone decides that it is (review findings C4-1
    /// and C14-1).
    #[must_use]
    pub const fn retypable(self) -> bool {
        matches!(
            self,
            ObjectType::Untyped
                | ObjectType::Frame
                | ObjectType::AddressSpace
                | ObjectType::Thread
                | ObjectType::SchedContext
                | ObjectType::Endpoint
                | ObjectType::Notification
                | ObjectType::Reply
                | ObjectType::CNode
                | ObjectType::PageTable
        )
    }
}

numbered! {
    /// The methods (spec §4.2), invoked with [`Trap::Call`] on a
    /// capability to an object that is not an endpoint. The number is the
    /// object type in the high byte and a count within it in the low byte.
    pub enum Method: u16 {
        /// Make objects from untyped memory.
        UntypedRetype = 0x0100, "Retype";

        /// Map the frame in an address space: readable, writable, or
        /// executable with a ticket or a bound grant.
        FrameMap = 0x0200, "Map";
        /// Remove the mapping made through this capability, whatever its
        /// access. There is no unmap by address.
        FrameUnmap = 0x0201, "Unmap";
        /// Seal the frame for the rest of its life.
        FrameSeal = 0x0202, "Seal";

        /// Give the address space its ASID or PCID.
        AddressSpaceAssignAsid = 0x0300, "AssignASID";
        /// Register the page of trap stubs, once.
        AddressSpaceSetTrapPage = 0x0301, "SetTrapPage";
        /// Install an empty page table in the address space's tree.
        AddressSpaceMapTable = 0x0302, "MapTable";
        /// Map many frames in one call.
        AddressSpaceMapBatch = 0x0303, "MapBatch";
        /// Flush the address space's translations.
        AddressSpaceFlush = 0x0304, "Flush";

        /// Set a thread's CNode, address space and entry state.
        ThreadConfigure = 0x0400, "Configure";
        /// Set the thread's address space.
        ThreadSetSpace = 0x0401, "SetSpace";
        /// Set the thread's IPC buffer frame.
        ThreadSetIpcBuffer = 0x0402, "SetIPCBuffer";
        /// Set where the thread's faults are sent.
        ThreadSetFaultEndpoint = 0x0403, "SetFaultEndpoint";
        /// Set where the thread's budget overruns are sent.
        ThreadSetTimeoutEndpoint = 0x0404, "SetTimeoutEndpoint";
        /// Set the thread's level, 0 to 63: on its core a ready thread
        /// runs before every one of a lower level, and takes the core
        /// from one at once. No higher than the most of the thread
        /// named beside it, on whose behalf this is asked
        /// ([`Error::NoRights`] above that). It holds until the thread
        /// is given its time anew: the level it begins with comes with
        /// its SchedContext ([`Method::SchedControlSetPriority`]).
        ThreadSetPriority = 0x0405, "SetPriority";
        /// Give the thread a scheduling context.
        ThreadBindSchedContext = 0x0406, "BindSchedContext";
        /// Bind a notification to the thread: it is listened to from
        /// the thread's next receive on, never in one that waits.
        ThreadBindNotification = 0x0407, "BindNotification";
        /// Let the thread run.
        ThreadResume = 0x0408, "Resume";
        /// Stop the thread. A thread stopped in the middle of a call
        /// it made has that call's true status when it runs again:
        /// the call was made once and is not made again. Until that
        /// call is over no core runs the thread, and its registers
        /// are `Busy` to read or write.
        ThreadSuspend = 0x0409, "Suspend";
        /// Read the thread's registers (debug right).
        ThreadReadRegisters = 0x040a, "ReadRegisters";
        /// Write the thread's registers (debug right).
        ThreadWriteRegisters = 0x040b, "WriteRegisters";
        /// Set the root CNode the thread's slot addresses start from.
        ThreadSetRoot = 0x040c, "SetRoot";
        /// Read how many faults the thread has had, whether they are
        /// reported anywhere, who called it, for whom it works and
        /// whether it has answered: five words. Who called is the badge of the message it took
        /// last (a call, a `Send` or a fault's report); for whom is
        /// whom the maker of that message worked for, or the number of
        /// the maker's own time
        /// ([`Method::SchedControlSetNumber`]). They are nought from
        /// when it comes to wait for the next message or is told of
        /// bits, and stay when it answers and when the caller goes.
        /// They are no proof against whoever called last: it can ask
        /// in the name of those it serves. The count stops at its
        /// largest value and stays there. It is a side signal about what the thread
        /// touched: only the thread's owner and its supervisors
        /// should hold a capability that can read it.
        ThreadReadFaults = 0x040d, "ReadFaults";
        /// Give the thread a reserve: a SchedContext the kernel binds
        /// to it only when it is left with work and no time. A
        /// request finished on the reserve cannot call a server that
        /// has no time of its own. `SchedContext.Unbind` on the
        /// reserve takes it away again.
        ThreadSetReserve = 0x040e, "SetReserve";

        /// Read the time consumed: how many counts threads have run on
        /// it, how many are left of its budget, how often none were,
        /// and how many were run past its budgets that no later
        /// budget pays for: time that something below the kernel took
        /// from the processor. Whoever admits threads by their
        /// budgets adds that to what it takes to be used. The fifth
        /// word is its place in a pair ([`pair`]): so whoever may read a
        /// first sees that it has a second, and nothing of which one
        /// or how much. Read while a thread runs on it on another core, the
        /// first can be more than a later answer, by up to the
        /// interrupt that core is in: take no difference below nought.
        /// Needs the read right.
        SchedContextConsumed = 0x0500, "Consumed";
        /// Run the bound thread on the caller's time.
        SchedContextYieldTo = 0x0501, "YieldTo";
        /// Take the context from the thread it is bound or lent to.
        /// This, `SchedControl.Configure` and deleting the last
        /// capability take time back. Revoking a copy of a capability
        /// to a SchedContext never does: the thread it was bound to by
        /// that copy keeps it. The second of a pair is bound to no
        /// thread; what takes a pair is this call on its first.
        SchedContextUnbind = 0x0502, "Unbind";

        /// Whether the Reply object holds a caller, as one word: the
        /// number of the meeting that caller came by (kernel-set,
        /// counted for each Reply object from 1, never 0), or 0 if
        /// it holds none. A server keeps the number it reads for a
        /// request and asks again later: any other answer means
        /// that request's caller has gone. Needs the read right.
        ReplyMeeting = 0x0800, "Meeting";
        /// How many callers the Reply object has held and let go
        /// without an answer (a deadline, a cancellation, the
        /// caller's end), as one word. Needs the read right.
        ReplyLost = 0x0801, "Lost";

        /// Copy a capability, never with the owner's right.
        CNodeCopy = 0x0900, "Copy";
        /// Copy a capability and keep the owner's right.
        CNodeCopyOwner = 0x0901, "CopyOwner";
        /// Copy a capability and set its badge.
        CNodeMint = 0x0902, "Mint";
        /// Move a capability to another slot. `BadArgument` for a
        /// capability to untyped memory that the kernel made at boot when
        /// the destination is in a CNode made from memory: hand on an
        /// owner's copy instead (kernel spec §3.3).
        CNodeMove = 0x0903, "Move";
        /// Delete a capability.
        CNodeDelete = 0x0904, "Delete";
        /// Remove everything derived from a capability.
        CNodeRevoke = 0x0905, "Revoke";

        /// Set the notification the interrupt signals.
        IrqHandlerSetNotification = 0x0a00, "SetNotification";
        /// Acknowledge the interrupt. The answer is one word: the
        /// counts of the time counter the kernel has spent on this
        /// handler's interrupts since it was made, while it held its
        /// lock. Never the wait for the lock, which is what other
        /// cores did. It only grows, and wraps.
        IrqHandlerAck = 0x0a01, "Ack";
        /// Set the cores the interrupt may be delivered to.
        IrqHandlerSetAffinity = 0x0a02, "SetAffinity";
        /// Let the interrupt wake the machine.
        IrqHandlerSetWake = 0x0a03, "SetWake";

        /// Attach a device function to the domain.
        DmaDomainAttach = 0x0b00, "Attach";
        /// Map a frame for the device.
        DmaDomainMap = 0x0b01, "Map";
        /// Remove a device mapping; returns after the invalidation.
        DmaDomainUnmap = 0x0b02, "Unmap";
        /// Detach the device function.
        DmaDomainDetach = 0x0b03, "Detach";
        /// Install an empty page table in the domain's translation tree.
        DmaDomainMapTable = 0x0b04, "MapTable";

        /// Take an empty page table out of where it is installed.
        PageTableUnmap = 0x0c00, "Unmap";

        /// What the IOMMU refused the device's group since this was
        /// last asked, and while a handler for it was there to hear
        /// (kernel spec §7.5): how many accesses in the low half, the
        /// last one's function above it, and the marks of [`refused`].
        /// The count begins anew.
        DeviceRefused = 0x0d00, "Refused";
        /// The address of the last access that the last answer of
        /// `Refused` counted.
        DeviceRefusedAddress = 0x0d01, "RefusedAddress";

        /// Bring a core online or take it offline.
        CoreSetOnline = 0x2000, "SetOnline";
        /// Limit how deeply the core may idle.
        CoreSetIdleLimit = 0x2001, "SetIdleLimit";
        /// Set the core's performance level.
        CoreSetPerf = 0x2002, "SetPerf";
        /// Read the core's counters.
        CoreReadCounters = 0x2003, "ReadCounters";

        /// Enter a sleep state.
        PlatformSuspend = 0x2100, "Suspend";
        /// Choose what may wake the machine.
        PlatformSetWakeSource = 0x2101, "SetWakeSource";

        /// Stage a new kernel.
        UpdateStage = 0x2200, "Stage";
        /// Switch to the staged kernel.
        UpdateCommit = 0x2201, "Commit";
        /// Confirm the new kernel within the window.
        UpdateConfirm = 0x2202, "Confirm";
        /// Give the staged kernel up.
        UpdateAbandon = 0x2203, "Abandon";

        /// Make a capability bound to one address space.
        ExecGrantBind = 0x2300, "Bind";
        /// Make an exec ticket for one sealed frame.
        ExecGrantEndorse = 0x2301, "Endorse";

        /// Make a DMA domain from untyped memory.
        IommuControlMakeDomain = 0x2400, "MakeDomain";
        /// Make the Device object of one group of device functions.
        IommuControlIssueDevice = 0x2401, "IssueDevice";

        /// Make a handler for one interrupt line or vector.
        IrqControlIssueHandler = 0x2500, "IssueHandler";

        /// Set the budget, period and core of a SchedContext. A
        /// SchedContext made from memory has no time until this is called
        /// on it: time is not made from memory. The budget and the
        /// period are counts of the time counter: the thread runs for
        /// the budget in every period and is taken off its core when
        /// the budget ends. A budget of nought takes the time away. A
        /// budget of [`ENDLESS`], with a period of nought, is time
        /// without an end: the thread is never preempted. In a period
        /// that runs, what was used stays used: a lower budget holds at
        /// once, and gives nothing more if that much was used, and a
        /// higher budget and a new period hold from the next one.
        SchedControlConfigure = 0x2600, "Configure";
        /// The counts of the time counter the kernel has spent on
        /// interrupts on a core since it started, while it held its
        /// lock: the timer's, other cores' and every device's. The
        /// answer is one word, which only grows, and wraps. For
        /// whoever hands out the core's time or watches it: it is what
        /// the threads there did not get. Needs the read right and no
        /// more.
        SchedControlInterruptTime = 0x2601, "InterruptTime";
        /// Set the level and the most that go with a SchedContext: the
        /// level the thread it is given to has from then on, and the
        /// highest level that may be set on that thread's authority.
        /// A thread that has it already has both at once; of a
        /// SchedContext that is lent that is the caller that lent it
        /// first, and no server's level changes. A thread without a
        /// SchedContext of its own has those of its reserve, and
        /// nought and nought without that.
        SchedControlSetPriority = 0x2602, "SetPriority";
        /// Link a SchedContext, the first, to another, the second, or
        /// end the link. A thread that has the first goes on on the
        /// second, at that one's level, when the first is used up, and
        /// is on the first again when it is next ready after a wait
        /// and there is time in it. The two are lent, given back and
        /// taken as one, by the first. Both must have time on one
        /// core, and stay there while they are linked. The link ends
        /// too when either is deleted or given no time, when the first
        /// is taken from its thread, and when a first that no thread
        /// has is configured: whoever is given it next has no second
        /// until this call is made again.
        SchedControlSetSecond = 0x2603, "SetSecond";
        /// Give a SchedContext a number, or nought for none: whoever
        /// has it as its own time (bound to it and not lent, or its
        /// reserve) works for that number where it works for nobody
        /// else, and what it asks of others is asked for that number
        /// however many servers it goes through. `Thread.ReadFaults`
        /// says for whom a thread worked. The number is the
        /// holder's own: the kernel reads nothing in it. It stays
        /// until it is set again, whatever becomes of the binding.
        /// The two of a pair have one number: setting either's sets
        /// both, and the second takes the first's as they are linked.
        SchedControlSetNumber = 0x2604, "SetNumber";

        /// Read 1, 2 or 4 bytes from I/O ports, all of them in the
        /// capability's range; the answer is the value. Refused with
        /// `BadArgument` for a port outside the range and for one of
        /// those the kernel keeps for itself (kernel spec §7.4).
        IoPortsRead = 0x2700, "Read";
        /// Write 1, 2 or 4 bytes to I/O ports, likewise.
        IoPortsWrite = 0x2701, "Write";
    }
}

impl Method {
    /// The kind of object the method belongs to. A method invoked on a
    /// capability of any other kind is refused with
    /// [`Error::BadMethod`].
    #[must_use]
    pub const fn object(self) -> ObjectType {
        match self {
            Method::UntypedRetype => ObjectType::Untyped,
            Method::FrameMap | Method::FrameUnmap | Method::FrameSeal => ObjectType::Frame,
            Method::AddressSpaceAssignAsid
            | Method::AddressSpaceSetTrapPage
            | Method::AddressSpaceMapTable
            | Method::AddressSpaceMapBatch
            | Method::AddressSpaceFlush => ObjectType::AddressSpace,
            Method::ThreadConfigure
            | Method::ThreadSetSpace
            | Method::ThreadSetIpcBuffer
            | Method::ThreadSetFaultEndpoint
            | Method::ThreadSetTimeoutEndpoint
            | Method::ThreadSetPriority
            | Method::ThreadBindSchedContext
            | Method::ThreadBindNotification
            | Method::ThreadResume
            | Method::ThreadSuspend
            | Method::ThreadReadRegisters
            | Method::ThreadWriteRegisters
            | Method::ThreadSetRoot
            | Method::ThreadReadFaults
            | Method::ThreadSetReserve => ObjectType::Thread,
            Method::SchedContextConsumed
            | Method::SchedContextYieldTo
            | Method::SchedContextUnbind => ObjectType::SchedContext,
            Method::ReplyMeeting | Method::ReplyLost => ObjectType::Reply,
            Method::CNodeCopy
            | Method::CNodeCopyOwner
            | Method::CNodeMint
            | Method::CNodeMove
            | Method::CNodeDelete
            | Method::CNodeRevoke => ObjectType::CNode,
            Method::IrqHandlerSetNotification
            | Method::IrqHandlerAck
            | Method::IrqHandlerSetAffinity
            | Method::IrqHandlerSetWake => ObjectType::IrqHandler,
            Method::DmaDomainAttach
            | Method::DmaDomainMap
            | Method::DmaDomainUnmap
            | Method::DmaDomainDetach
            | Method::DmaDomainMapTable => ObjectType::DmaDomain,
            Method::PageTableUnmap => ObjectType::PageTable,
            Method::CoreSetOnline
            | Method::CoreSetIdleLimit
            | Method::CoreSetPerf
            | Method::CoreReadCounters => ObjectType::Core,
            Method::PlatformSuspend | Method::PlatformSetWakeSource => ObjectType::Platform,
            Method::UpdateStage
            | Method::UpdateCommit
            | Method::UpdateConfirm
            | Method::UpdateAbandon => ObjectType::Update,
            Method::ExecGrantBind | Method::ExecGrantEndorse => ObjectType::ExecGrant,
            Method::IommuControlMakeDomain | Method::IommuControlIssueDevice => {
                ObjectType::IommuControl
            }
            Method::IrqControlIssueHandler => ObjectType::IrqControl,
            Method::SchedControlConfigure
            | Method::SchedControlInterruptTime
            | Method::SchedControlSetPriority
            | Method::SchedControlSetSecond
            | Method::SchedControlSetNumber => ObjectType::SchedControl,
            Method::IoPortsRead | Method::IoPortsWrite => ObjectType::IoPorts,
            Method::DeviceRefused | Method::DeviceRefusedAddress => ObjectType::Device,
        }
    }
}

numbered! {
    /// How a frame is mapped.
    pub enum Access: u8 {
        /// Readable only.
        Read = 0, "Read";
        /// Readable and writable.
        Write = 1, "Write";
        /// Readable and executable.
        Exec = 2, "Exec";
    }
}

/// A set of rights. Copies can only remove rights.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Rights(u8);

impl Rights {
    /// No rights.
    pub const NONE: Rights = Rights(0);
    /// May read or receive.
    pub const READ: Rights = Rights(1);
    /// May write, send or retype.
    pub const WRITE: Rights = Rights(2);
    /// May pass capabilities through the object.
    pub const GRANT: Rights = Rights(4);
    /// The owner's right: may revoke, make objects from untyped memory,
    /// seal, and bind a grant. A plain copy never carries it.
    pub const REVOKE: Rights = Rights(8);
    /// Every right.
    pub const ALL: Rights = Rights(15);

    /// Rights from the number that crosses the boundary, or `None` if it
    /// has a bit that names no right.
    #[must_use]
    pub const fn from_raw(raw: u8) -> Option<Rights> {
        if raw & !Rights::ALL.0 == 0 {
            Some(Rights(raw))
        } else {
            None
        }
    }
    /// The number that crosses the boundary.
    #[must_use]
    pub const fn raw(self) -> u8 {
        self.0
    }
    /// The rights present in both sets.
    #[must_use]
    pub const fn intersect(self, other: Rights) -> Rights {
        Rights(self.0 & other.0)
    }
    /// The rights present in either set.
    #[must_use]
    pub const fn union(self, other: Rights) -> Rights {
        Rights(self.0 | other.0)
    }
    /// Whether every right in `other` is in `self`.
    #[must_use]
    pub const fn contains(self, other: Rights) -> bool {
        other.0 & !self.0 == 0
    }
}

numbered! {
    /// Why a call was refused. A reply's status word is 0 for success or
    /// one of these. The kernel never changes anything in a call it
    /// refuses, except where a variant says the call is to be continued.
    ///
    /// Of several things wrong with one trap, the error is of the
    /// first in this order: the thread's own state (a thread with no
    /// root CNode names nothing: `NotConfigured`), then the capability
    /// the trap names, with the errors of looking it up, then the
    /// arguments of the call that kind of capability takes.
/// There is no code for the kernel finding its own state inconsistent:
/// it stops instead (spec §11).
    pub enum Error: u16 {
        /// The slot index names no slot of a live CNode.
        InvalidSlot = 1, "InvalidSlot";
        /// The source slot holds no capability.
        EmptySlot = 2, "EmptySlot";
        /// The destination slot already holds a capability.
        OccupiedSlot = 3, "OccupiedSlot";
        /// The capability is of the wrong kind for an argument.
        WrongKind = 4, "WrongKind";
        /// The capability lacks a right the operation needs.
        NoRights = 5, "NoRights";
        /// The untyped object has too little room left.
        NoMemory = 6, "NoMemory";
        /// A size, count, badge or other argument is out of range.
        BadArgument = 7, "BadArgument";
        /// The capability is already badged, or cannot be.
        NotBadgeable = 8, "NotBadgeable";
        /// A revoke is in progress above; nothing can be derived until
        /// it ends.
        RevokeInProgress = 9, "RevokeInProgress";
        /// The capability already records a mapping.
        AlreadyMapped = 10, "AlreadyMapped";
        /// The capability records no mapping.
        NotMapped = 11, "NotMapped";
        /// The frame is sealed.
        Sealed = 12, "Sealed";
        /// The frame is not sealed, and the operation needs it to be.
        NotSealed = 13, "NotSealed";
        /// The frame is mapped in a way that rules the request out.
        MappingConflict = 14, "MappingConflict";
        /// The new capability would be too many derivations deep.
        TooDeep = 15, "TooDeep";
        /// A mapping that was in the way has been removed but some core
        /// has yet to forget it, and the kernel has already waited once
        /// (spec §5.5). Nothing was done. The caller may make the call
        /// again at once: it is back in user mode, where it can be
        /// preempted. From `Seal` or `Map`, getting this repeatedly means
        /// some party that is allowed to write (or run) the frame keeps
        /// doing so; the owner's remedy is to revoke it. From `MapTable`
        /// it means the table was just taken out somewhere and some core
        /// has yet to forget it. From `Retype` (and from `MakeDomain`,
        /// which takes memory as `Retype` does) it means the memory is
        /// held by frames or tables that are about to be free. A call
        /// that takes something away (`Unmap`, `Delete`, `Revoke`) never
        /// returns this: it does its work and waits.
        Busy = 16, "Busy";
        /// A long operation stopped part way: make the same call again
        /// and it goes on. What was done stays done, so the state has
        /// moved forward unless the call was given no budget at all.
        /// Usually the step budget ran out; `Thread.SetRoot` also
        /// answers this from the call that finishes destroying the
        /// thread's earlier root CNode, and sets the new root in the
        /// next. `Untyped.Retype` answers this when it has zeroed one
        /// step ([`ZERO_STEP`]) of the untyped object's memory and
        /// more is to be zeroed before the objects can be made:
        /// nothing is made yet, and the same call made again goes on.
        Preempted = 17, "Preempted";
        /// `Send` found no receiver waiting. `ReadRegisters` or
        /// `WriteRegisters` on a thread that may run: suspend it first.
        NotReady = 18, "NotReady";
        /// The timeout of a blocking trap passed.
        TimedOut = 19, "TimedOut";
        /// The object invoked has no such method.
        BadMethod = 20, "BadMethod";
        /// The message header is malformed, or the message is shorter
        /// than the method needs.
        BadMessage = 21, "BadMessage";
        /// The other side of the call is gone: its endpoint, reply or
        /// thread was destroyed, or its scheduling context taken away.
        PeerGone = 22, "PeerGone";
        /// The reply object is already holding a caller, or holds none.
        ReplyUsed = 23, "ReplyUsed";
        /// The receiver does not accept a capability the message carries
        /// (what it said with its receive, spec §6.1.1). Nothing was
        /// delivered.
        NotAccepted = 24, "NotAccepted";
        /// The object lacks something it must be given first (a thread
        /// without an address space, an interrupt without a notification).
        NotConfigured = 25, "NotConfigured";
        /// The object is already bound to another.
        AlreadyBound = 26, "AlreadyBound";
        /// The priority or budget asked for is above the caller's ceiling.
        AboveCeiling = 27, "AboveCeiling";
        /// The blocked thread was suspended, or its wait was ended by
        /// whoever controls it.
        Cancelled = 28, "Cancelled";
        /// The hardware cannot do what was asked.
        Unsupported = 29, "Unsupported";
        /// The confirmation window of an update has passed.
        TooLate = 30, "TooLate";
        /// The staged kernel image was refused.
        BadImage = 31, "BadImage";
        /// The page table still holds entries.
        NotEmpty = 32, "NotEmpty";
        /// What stands between a device and the other devices is no
        /// longer as the kernel found it at boot: the device is not
        /// put behind a domain.
        PathChanged = 33, "PathChanged";
        /// The core has no interrupt vector left to give to a handler.
        NoVector = 34, "NoVector";
    }
}

impl Error {
    /// Whether making the same call again can succeed without anything
    /// else changing first.
    #[must_use]
    pub const fn retryable(self) -> bool {
        matches!(self, Error::Busy | Error::Preempted)
    }
}

/// The status word of a reply: 0 for success, or an [`Error`]. `None`
/// for a number that is neither.
#[must_use]
pub const fn status(raw: u64) -> Option<Result<(), Error>> {
    if raw == 0 {
        return Some(Ok(()));
    }
    let b = raw.to_le_bytes();
    if b[2] != 0 || b[3] != 0 || b[4] != 0 || b[5] != 0 || b[6] != 0 || b[7] != 0 {
        return None;
    }
    match Error::from_raw(u16::from_le_bytes([b[0], b[1]])) {
        Some(e) => Some(Err(e)),
        None => None,
    }
}

numbered! {
    /// What the kernel reports on a thread's fault endpoint (spec §4.3),
    /// and on its timeout endpoint.
    pub enum Fault: u16 {
        /// An access the address space does not allow.
        Page = 1, "page fault";
        /// An instruction the CPU does not know.
        UndefinedInstruction = 2, "undefined instruction";
        /// A misaligned access.
        Alignment = 3, "alignment fault";
        /// A control-flow integrity check failed.
        Cfi = 4, "CFI violation";
        /// A memory tag did not match.
        TagMismatch = 5, "tag mismatch";
        /// A trap number that names no trap.
        UnknownTrap = 6, "unknown trap number";
        /// A trap instruction outside the registered trap page.
        TrapOutsideTrapPage = 7, "trap from outside the trap page";
        /// The budget ran out while serving someone else's call (sent to
        /// the timeout endpoint).
        Timeout = 8, "timeout";
        /// A breakpoint, watchpoint or single step.
        Breakpoint = 9, "breakpoint";
        /// A division by zero or overflow trap.
        Arithmetic = 10, "arithmetic fault";
        /// A privileged or malformed instruction, or a bad segment or
        /// system-register access.
        Protection = 11, "protection fault";
        /// An unmasked floating-point or SIMD exception.
        FloatingPoint = 12, "floating-point fault";
        /// Anything else the CPU raises; the message carries the raw
        /// cause.
        Other = 13, "other architecture fault";
    }
}

/// The header of a message: its first word.
///
/// Bits 0 to 15 are the label (a [`Method`] number when a method is
/// invoked; the application's own otherwise), bits 16 to 23 the number of
/// message words that follow, bits 24 and 25 the number of capabilities
/// transferred through an endpoint. Every other bit is zero, and a header with any of them set is
/// refused rather than read leniently.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct MessageInfo {
    label: u16,
    words: u8,
    caps: u8,
}

impl MessageInfo {
    /// A header, or `None` if the counts are over the limits.
    #[must_use]
    pub const fn new(label: u16, words: u8, caps: u8) -> Option<MessageInfo> {
        if words > MAX_MESSAGE_WORDS || caps > MAX_TRANSFER_CAPS {
            return None;
        }
        Some(MessageInfo { label, words, caps })
    }

    /// The label.
    #[must_use]
    pub const fn label(self) -> u16 {
        self.label
    }
    /// The number of message words after the header.
    #[must_use]
    pub const fn words(self) -> u8 {
        self.words
    }
    /// The number of capabilities carried.
    #[must_use]
    pub const fn caps(self) -> u8 {
        self.caps
    }
    /// Whether the whole message is in registers.
    #[must_use]
    pub const fn in_registers(self) -> bool {
        self.words <= REGISTER_WORDS
    }

    /// The word that crosses the boundary.
    #[must_use]
    pub const fn raw(self) -> u64 {
        let label = self.label.to_le_bytes();
        u64::from_le_bytes([label[0], label[1], self.words, self.caps, 0, 0, 0, 0])
    }

    /// The header for a word, or `None` if a reserved bit is set or a
    /// count is over its limit.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Option<MessageInfo> {
        let b = raw.to_le_bytes();
        if b[4] != 0 || b[5] != 0 || b[6] != 0 || b[7] != 0 {
            return None;
        }
        MessageInfo::new(u16::from_le_bytes([b[0], b[1]]), b[2], b[3])
    }
}

/// The most slots a CNode can have: what one `Retype` call can zero,
/// 2 MiB of 128-byte capabilities (spec §3.3; review finding C18-3).
/// Larger name spaces are two levels of CNodes ([`SlotAddr`]).
pub const MAX_CNODE_SLOTS: u32 = 1 << 14;

// 2^14 capabilities of 128 bytes are 2^21 bytes, the largest `Retype`.
const _: () = assert!(matches!(MAX_CNODE_SLOTS.checked_mul(128), Some(0x20_0000)));
const _: () = assert!(MAX_FRAME_BITS == 21);

const _: () = assert!(MAX_CNODE_SLOTS < NO_INDEX);

/// The high half of a slot word that means "in the thread's own root
/// CNode", and of a batch entry's first word that means "no grant".
pub const NO_INDEX: u32 = u32::MAX;

/// The index of a CNode's park slot (spec §3.3). The first slot of every
/// CNode is the kernel's: no call can name it (`InvalidSlot`), and a
/// CNode of 2^n slots has 2^n - 1 for its holders. The kernel moves an
/// unfinished destruction of the CNode there when the slot that held it
/// is being reclaimed with other memory.
///
/// The model keeps the park slot beside a CNode's slots, so its indices
/// start at 0: kernel index = model index + 1. The lockstep fuzzer
/// translates by that, and the kernel's boot puts the root CNode's
/// capability to itself at index 1, which is the model's slot 0.
pub const PARK_INDEX: u32 = 0;

/// How a call names a capability slot: one word (spec §4.2). At most two
/// lookups, never a walk.
///
/// When the slot is in another CNode, the capability to that CNode found
/// by the first lookup must carry the right for what the call does
/// through it: read to use or copy what is in the slot, write to put a
/// capability there or to delete the one there, both to move the
/// capability out or to revoke through it, and read with the owner's
/// right to copy it out with the owner's right kept. A capability
/// that carries the owner's right is deleted only with read and write,
/// and moved out only with read, write and the owner's right.
///
/// A CNode has at most [`MAX_CNODE_SLOTS`] slots, so [`NO_INDEX`] is
/// never a real index.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct SlotAddr {
    /// The index, in the thread's root CNode, of a capability to the
    /// CNode that holds the slot; `None` for the root CNode itself.
    /// [`NO_INDEX`] cannot be such an index.
    cnode: Option<u32>,
    /// The index of the slot in that CNode.
    index: u32,
}

const fn halves(word: u64) -> (u32, u32) {
    let b = word.to_le_bytes();
    (
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
    )
}

const fn join(low: u32, high: u32) -> u64 {
    let (l, h) = (low.to_le_bytes(), high.to_le_bytes());
    u64::from_le_bytes([l[0], l[1], l[2], l[3], h[0], h[1], h[2], h[3]])
}

impl SlotAddr {
    /// A slot of the thread's root CNode.
    #[must_use]
    pub const fn root(index: u32) -> SlotAddr {
        SlotAddr { cnode: None, index }
    }

    /// A slot of the CNode whose capability is at `cnode` in the root
    /// CNode, or `None` if `cnode` is [`NO_INDEX`].
    #[must_use]
    pub const fn within(cnode: u32, index: u32) -> Option<SlotAddr> {
        if cnode == NO_INDEX {
            return None;
        }
        Some(SlotAddr {
            cnode: Some(cnode),
            index,
        })
    }

    /// Where the CNode's own capability is, or `None` for the root CNode.
    #[must_use]
    pub const fn cnode(self) -> Option<u32> {
        self.cnode
    }
    /// The index within the CNode.
    #[must_use]
    pub const fn index(self) -> u32 {
        self.index
    }

    /// The word that crosses the boundary.
    #[must_use]
    pub const fn raw(self) -> u64 {
        match self.cnode {
            None => join(self.index, NO_INDEX),
            Some(cnode) => join(self.index, cnode),
        }
    }

    /// The slot address for a word. Every word is one.
    #[must_use]
    pub const fn from_raw(raw: u64) -> SlotAddr {
        let (index, cnode) = halves(raw);
        SlotAddr {
            cnode: if cnode == NO_INDEX { None } else { Some(cnode) },
            index,
        }
    }
}

/// A thread's message buffer (spec §6.1.3): one frame of the smallest
/// size, set by `Thread.SetIPCBuffer`, that the thread maps where it
/// likes and the kernel reaches by the frame. The places are counted
/// in words from the frame's first. All of it is the thread's to read
/// and write; the kernel reads a place once when a trap needs it and
/// writes only the words of a message delivered to the thread.
///
/// A thread that waits in a call keeps its buffer for as long as it
/// waits: the words of its message beyond the registers stay there
/// until a receiver meets it, and a caller that has lost its buffer
/// by then is sent away with `NotConfigured`. `SetIPCBuffer` on a
/// thread that waits ends the wait with `Cancelled`.
pub mod buffer {
    /// The words of the buffer.
    pub const WORDS: u16 = 512;
    /// The first of the message words that registers do not hold:
    /// word [`crate::REGISTER_WORDS`] of the message is here, and the
    /// last of [`crate::MAX_MESSAGE_WORDS`] at 233.
    pub const MESSAGE: u16 = 0;
    /// The capabilities a message carries, as many as its header
    /// counts: for each, the address of its slot
    /// ([`crate::SlotAddr`]) and then how it travels
    /// ([`crate::Transfer`]).
    pub const GIVEN: u16 = 240;
    /// Up to [`crate::MAX_TRANSFER_CAPS`] addresses of the slots a
    /// receive, or the answer of a call, puts capabilities into.
    pub const TAKEN: u16 = 248;
    /// How many of those are named, and what is accepted
    /// ([`crate::Taking`]).
    pub const TAKING: u16 = 251;
    /// The hint that says "ask now" (spec §6.2d): the kernel adds
    /// one to this word, and it wraps, whenever a caller that the
    /// thread took in a receive is let go without an answer (its
    /// deadline came, its call was cancelled, it ended). It is the
    /// kernel's word alone: no message reaches it and none carries
    /// it. A server keeps the value it last saw and, when the word
    /// is another, asks `Reply.Meeting` for the requests it has in
    /// hand; that answer is the authority and the word only says
    /// when to ask. The word is written as the departure happens, on
    /// whatever core, in one store: a thread may see it late, never
    /// torn. It is written to the buffer the thread has at that
    /// moment; a thread with none gets no hint. Whoever else has the
    /// buffer's frame mapped sees when the thread's callers leave.
    pub const HINT: u16 = 252;

    // The hint word lies beyond every word a message has or names:
    // the last message word, the capabilities given, the slots to
    // take into and what is taken (review of c884f6b4).
    const _: () = assert!(
        crate::MAX_MESSAGE_WORDS - crate::REGISTER_WORDS == 234
            && MESSAGE + 234 <= HINT
            && GIVEN + 6 <= HINT
            && TAKEN + 3 <= HINT
            && TAKING < HINT
            && HINT < WORDS
    );

    // 234 words of message, six of capabilities given, three slots.
    const _: () = assert!(
        crate::MAX_MESSAGE_WORDS - crate::REGISTER_WORDS == 234
            && crate::MAX_TRANSFER_CAPS == 3
            && MESSAGE + 234 <= GIVEN
            && GIVEN + 6 <= TAKEN
            && TAKEN + 3 <= TAKING
            && TAKING < WORDS
            && WORDS == 512
            && crate::PAGE_SIZE == 4096
    );
}

/// How a capability travels in a message (spec §6.1.1): one word of
/// the message buffer. Bit 0 set and nothing else: it is given away
/// and leaves the sender's slot. Bit 0 clear: the sender keeps it and
/// a copy travels with at most the rights in bits 8 to 11, never the
/// owner's right. Any other bit set is refused.
///
/// When it moves: at the meeting, when the receiver takes the
/// message, and all of a message's capabilities or none. Until then
/// a caller that waits in the queue has them in its own slots, and
/// whatever ends its wait there (its deadline, a cancelled wait, the
/// endpoint going) leaves them there. After the meeting a capability
/// that was given away is the receiver's: a call that then ends with
/// `TimedOut`, `Cancelled` or `PeerGone` does not bring it back, and
/// a caller that wants it back asks the server for it.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Transfer {
    /// Given away.
    Give,
    /// A copy with at most these rights.
    Copy(Rights),
}

impl Transfer {
    /// The word that crosses the boundary.
    #[must_use]
    pub const fn raw(self) -> u64 {
        match self {
            Transfer::Give => 1,
            Transfer::Copy(rights) => u64::from_le_bytes([0, rights.raw(), 0, 0, 0, 0, 0, 0]),
        }
    }

    /// The transfer for a word, or `None` if a reserved bit is set.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Option<Transfer> {
        let b = raw.to_le_bytes();
        if b[2] != 0 || b[3] != 0 || b[4] != 0 || b[5] != 0 || b[6] != 0 || b[7] != 0 {
            return None;
        }
        match (b[0], Rights::from_raw(b[1])) {
            (1, _) if b[1] == 0 => Some(Transfer::Give),
            (0, Some(rights)) => Some(Transfer::Copy(rights)),
            _ => None,
        }
    }
}

/// What a thread takes of the capabilities in a message it receives
/// (spec §6.1.1): one word of the message buffer. Bits 0 and 1 count
/// the slots named at [`buffer::TAKEN`]; bit 2 accepts capabilities
/// given away; bit 3 accepts ones that carry the owner's right; bits
/// 8 to 63 are the kinds of object accepted, bit 8 for the kind
/// numbered 0. Bits 4 to 7 set are refused. A word of nought takes
/// nothing.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Taking {
    slots: u8,
    given: bool,
    owner: bool,
    kinds: u64,
}

impl Taking {
    /// Into `slots` slots, or `None` for more than
    /// [`MAX_TRANSFER_CAPS`] of them or kinds beyond the 56 a word
    /// has room for.
    #[must_use]
    pub const fn new(slots: u8, given: bool, owner: bool, kinds: u64) -> Option<Taking> {
        if slots > MAX_TRANSFER_CAPS || kinds >> 56 != 0 {
            return None;
        }
        Some(Taking {
            slots,
            given,
            owner,
            kinds,
        })
    }

    /// How many slots are named.
    #[must_use]
    pub const fn slots(self) -> u8 {
        self.slots
    }
    /// Whether capabilities given away are accepted.
    #[must_use]
    pub const fn given(self) -> bool {
        self.given
    }
    /// Whether capabilities with the owner's right are accepted.
    #[must_use]
    pub const fn owner(self) -> bool {
        self.owner
    }
    /// Whether objects of this kind are accepted.
    #[must_use]
    pub const fn kind(self, kind: ObjectType) -> bool {
        let n = u32::from_le_bytes([kind.raw(), 0, 0, 0]);
        n < 56 && (self.kinds >> n) & 1 == 1
    }

    /// The word that crosses the boundary.
    #[must_use]
    pub const fn raw(self) -> u64 {
        let flags = self.slots | if self.given { 4 } else { 0 } | if self.owner { 8 } else { 0 };
        (self.kinds << 8) | u64::from_le_bytes([flags, 0, 0, 0, 0, 0, 0, 0])
    }

    /// The word's meaning, or `None` if a reserved bit is set.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Option<Taking> {
        let flags = raw.to_le_bytes()[0];
        if flags & 0xf0 != 0 {
            return None;
        }
        Taking::new(flags & 3, flags & 4 != 0, flags & 8 != 0, raw >> 8)
    }
}

/// The size of the smallest page; a mapping's address is a multiple.
pub const PAGE_SIZE: u64 = 4096;

/// The smallest frame, as a power of two: one page.
pub const MIN_FRAME_BITS: u8 = 12;

/// The largest frame, as a power of two: one large page, 2 MiB on x86-64
/// and on arm64 with the 4 KiB granule (spec §3.6). A constant of the
/// architecture port. It is also the most memory one `Retype` call may
/// turn into objects other than untyped ones, since all of it is zeroed
/// in that call (spec §3.3).
pub const MAX_FRAME_BITS: u8 = 21;

/// The size of an object's header, as a power of two: 64 bytes, taken by
/// `Retype` from the same untyped object as the object itself (spec
/// §3.3). User space needs it to size untyped memory: an untyped object
/// of `2^n` bytes holds less than `2^n` bytes of objects.
pub const OBJECT_HEADER_BITS: u8 = 6;

/// The levels of page tables below an address space, the top table
/// counted: four, for 48-bit addresses on x86-64 and on arm64 with the
/// 4 KiB granule (spec §3.6). A constant of the architecture port.
/// `MapTable` at a level beyond it returns `BadArgument`.
pub const MAX_TABLE_LEVELS: u8 = 4;

/// One entry of a `MapBatch` call: two words (spec §4.2). The frame and
/// its grant are indices in the one CNode the call names.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct BatchEntry {
    frame: u32,
    grant: Option<u32>,
    address: u64,
    access: Access,
}

impl BatchEntry {
    /// An entry, or `None` if the address is not page-aligned, the grant
    /// index is [`NO_INDEX`], or a grant is given without executable
    /// access or executable access without a grant.
    #[must_use]
    pub const fn new(
        frame: u32,
        grant: Option<u32>,
        address: u64,
        access: Access,
    ) -> Option<BatchEntry> {
        if address & (PAGE_SIZE - 1) != 0 {
            return None;
        }
        let executable = matches!(access, Access::Exec);
        match grant {
            Some(NO_INDEX) => return None,
            Some(_) if !executable => return None,
            None if executable => return None,
            _ => {}
        }
        Some(BatchEntry {
            frame,
            grant,
            address,
            access,
        })
    }

    /// The frame's index.
    #[must_use]
    pub const fn frame(self) -> u32 {
        self.frame
    }
    /// The index of the ticket or bound grant, for executable access.
    #[must_use]
    pub const fn grant(self) -> Option<u32> {
        self.grant
    }
    /// The address to map at.
    #[must_use]
    pub const fn address(self) -> u64 {
        self.address
    }
    /// The access.
    #[must_use]
    pub const fn access(self) -> Access {
        self.access
    }

    /// The two words that cross the boundary.
    #[must_use]
    pub const fn raw(self) -> [u64; 2] {
        let grant = match self.grant {
            Some(g) => g,
            None => NO_INDEX,
        };
        let access = self.access.raw();
        [
            join(self.frame, grant),
            self.address | u64::from_le_bytes([access, 0, 0, 0, 0, 0, 0, 0]),
        ]
    }

    /// The entry for two words, or `None` if any bit between the access
    /// and the page boundary is set, the access names nothing, or the
    /// grant does not go with the access.
    #[must_use]
    pub const fn from_raw(raw: [u64; 2]) -> Option<BatchEntry> {
        let (frame, grant) = halves(raw[0]);
        let low = raw[1] & (PAGE_SIZE - 1);
        if low > 3 {
            return None;
        }
        let Some(access) = Access::from_raw(low.to_le_bytes()[0]) else {
            return None;
        };
        BatchEntry::new(
            frame,
            if grant == NO_INDEX { None } else { Some(grant) },
            raw[1] & !(PAGE_SIZE - 1),
            access,
        )
    }
}

/// How many entries one `MapBatch` call can carry: one word names the
/// CNode, the rest are entries.
pub const MAX_BATCH_ENTRIES: u8 = (MAX_MESSAGE_WORDS - 1) / 2;

/// The place of a SchedContext in a pair
/// ([`Method::SchedControlSetSecond`]), as
/// [`Method::SchedContextConsumed`] says it.
pub mod pair {
    /// It is in none.
    pub const NONE: u64 = 0;
    /// It is the first: the one that is bound and lent.
    pub const FIRST: u64 = 1;
    /// It is the second: what the first's thread goes on on.
    pub const SECOND: u64 = 2;
}

pub mod aarch64;
pub mod arguments;
pub mod boot;
pub mod ports;
pub mod processors;
pub mod rate;

/// What a test image's kernel and its first program share, and no
/// kernel to run knows: trap numbers the kernel answers only when it
/// was built to test itself, made from the trap page like any other.
pub mod test_image {
    /// Say a line on the kernel's log. The capability register has
    /// how many bytes, at most [`SAY_BYTES`]; the bytes are in the
    /// registers named by [`crate::x86_64::SAY`], lowest byte first.
    pub const SAY: u64 = 0x7e57_0001;
    /// The most bytes one line has.
    pub const SAY_BYTES: u64 = 48;
    /// The next fault of this thread is expected: instead of ending
    /// it, the kernel has it go on at the address in the capability
    /// register, with what happened in three registers: a code in
    /// the trap register (the exception's number, or one of the two
    /// below), the processor's error code in the second (for the
    /// two codes below, the flags the processor saved), and the
    /// address of a page fault in the third
    /// ([`crate::x86_64::FAULT`]).
    pub const EXPECT: u64 = 0x7e57_0002;
    /// Start a thread: the thread in the capability register is
    /// given its first registers (where it begins in the first
    /// message word, its stack in the second, everything else as a
    /// new thread has it) and is resumed. It runs on the core its
    /// time is on, as any thread does. There is no answer: a thread
    /// that cannot be started stops the machine, said. Until
    /// `Thread.WriteRegisters` is a call this is the only way a
    /// program starts a second thread, and a kernel to run has none.
    pub const START: u64 = 0x7e57_0003;
    /// Look at the IOMMUs' logs (hardware layer design H5-10). The
    /// answer is how many events were read by this look, in the trap
    /// register, and of the last of them its code, the number its
    /// unit knows the device by, and its address, in the first three
    /// message words ([`crate::x86_64::WORDS`]); noughts if none was
    /// read. A program is told this of every device, which only a
    /// test image's program may be.
    pub const EVENTS: u64 = 0x7e57_0040;
    /// Say what the kernel measured since this was last asked, on
    /// its log, and begin again: how many interrupts of devices the
    /// kernel was told of and how long the kernel's lock was held
    /// for one, and how many entries from programs there were and
    /// how long one waited for the lock; of each the longest, and a
    /// power of two that half of them were under, in counts of the
    /// time counter. There is no answer.
    pub const MEASURE: u64 = 0x7e57_0041;
    /// The code of a trap made outside the trap page.
    pub const OUTSIDE: u64 = 0x100;
    /// The code of a trap whose number is none.
    pub const NO_SUCH_TRAP: u64 = 0x101;
}

/// The budget that is time without an end, for
/// `SchedControl.Configure`: no clock takes the core back from a
/// thread that runs on such a SchedContext. The thread is never
/// preempted and keeps its core until it waits, yields or is stopped,
/// so every such context is a core given away: whoever holds
/// `SchedControl` answers for each, and the kernel counts them for
/// each core.
pub const ENDLESS: u64 = u64::MAX;

/// The timeout that only asks: a trap that would block answers
/// `NotReady` instead.
pub const NO_WAIT: u64 = 0;

/// The timeout that never comes: the trap blocks until what it waits
/// for is there.
pub const FOREVER: u64 = u64::MAX;

/// How close the processors' time counters are to each other, as a
/// part of a second: within a 65536th, 15 µs. A deadline is a count
/// of the time counter and each core's timer is set against that
/// core's own, so a wait may end this much before its count on the
/// counter of the core that asked, or after; a processor whose
/// counter the kernel finds farther from the boot processor's does
/// not run ([`boot::left::UNLIKE`]).
pub const COUNTER_STEP_PART: u64 = 1 << 16;

/// Which register carries what on x86-64 (spec §5.2). The kernel is
/// entered by `SYSCALL`, which overwrites two registers with the
/// return address and the flags before the kernel sees anything: those
/// two carry nothing in either direction. A trap the kernel could not
/// make (hardware layer design §5) is made again from the registers
/// as they were, which works only because every argument is still in
/// its register then.
pub mod x86_64 {
    /// The page every address space has for making calls, as bytes:
    /// the instruction and a return. Only here may a `SYSCALL` be
    /// (kernel spec §5.2); the rest is breakpoints, so that running
    /// into it stops in the program. A program calls the address of
    /// its trap page plus [`TRAP_PAGE_CALL`].
    pub const TRAP_PAGE_CODE: [u8; 3] = [0x0f, 0x05, 0xc3];
    /// What the rest of the page is filled with: `INT3`.
    pub const TRAP_PAGE_FILL: u8 = 0xcc;
    /// Where in the page the one `SYSCALL` is.
    pub const TRAP_PAGE_CALL: u64 = 0;

    numbered! {
        /// What processors can do beyond what every x86-64 processor
        /// can, by the bit in [`crate::processors::Processors::can`].
        /// New ones are added at the end.
        pub enum Can: u32 {
            /// `SSE3`, the processor maker's name for it.
            Sse3 = 0, "SSE3";
            /// `PCLMULQDQ`, the processor maker's name for it.
            CarrylessMultiply = 1, "PCLMULQDQ";
            /// `SSSE3`, the processor maker's name for it.
            Ssse3 = 2, "SSSE3";
            /// `FMA`, the processor maker's name for it.
            FusedMultiplyAdd = 3, "FMA";
            /// `SSE4.1`, the processor maker's name for it.
            Sse41 = 4, "SSE4.1";
            /// `SSE4.2`, the processor maker's name for it.
            Sse42 = 5, "SSE4.2";
            /// `MOVBE`, the processor maker's name for it.
            MoveBigEndian = 6, "MOVBE";
            /// `POPCNT`, the processor maker's name for it.
            CountOnes = 7, "POPCNT";
            /// `AES`, the processor maker's name for it.
            Aes = 8, "AES";
            /// `AVX`, the processor maker's name for it.
            Avx = 9, "AVX";
            /// `F16C`, the processor maker's name for it.
            HalfFloats = 10, "F16C";
            /// `BMI1`, the processor maker's name for it.
            Bits1 = 11, "BMI1";
            /// `AVX2`, the processor maker's name for it.
            Avx2 = 12, "AVX2";
            /// `BMI2`, the processor maker's name for it.
            Bits2 = 13, "BMI2";
            /// `AVX512F`, the processor maker's name for it.
            Avx512 = 14, "AVX512F";
            /// `AVX512DQ`, the processor maker's name for it.
            Avx512Dq = 15, "AVX512DQ";
            /// `ADX`, the processor maker's name for it.
            LongCarry = 16, "ADX";
            /// `AVX512IFMA`, the processor maker's name for it.
            Avx512Ifma = 17, "AVX512IFMA";
            /// `AVX512CD`, the processor maker's name for it.
            Avx512Cd = 18, "AVX512CD";
            /// `SHA`, the processor maker's name for it.
            Sha256 = 19, "SHA";
            /// `AVX512BW`, the processor maker's name for it.
            Avx512Bw = 20, "AVX512BW";
            /// `AVX512VL`, the processor maker's name for it.
            Avx512Vl = 21, "AVX512VL";
            /// `AVX512VBMI`, the processor maker's name for it.
            Avx512Vbmi = 22, "AVX512VBMI";
            /// `AVX512VBMI2`, the processor maker's name for it.
            Avx512Vbmi2 = 23, "AVX512VBMI2";
            /// `GFNI`, the processor maker's name for it.
            GaloisField = 24, "GFNI";
            /// `VAES`, the processor maker's name for it.
            WideAes = 25, "VAES";
            /// `VPCLMULQDQ`, the processor maker's name for it.
            WideCarrylessMultiply = 26, "VPCLMULQDQ";
            /// `AVX512VNNI`, the processor maker's name for it.
            Avx512Vnni = 27, "AVX512VNNI";
            /// `AVX512BITALG`, the processor maker's name for it.
            Avx512Bitalg = 28, "AVX512BITALG";
            /// `AVX512VPOPCNTDQ`, the processor maker's name for it.
            Avx512CountOnes = 29, "AVX512VPOPCNTDQ";
            /// `SHA512`, the processor maker's name for it.
            Sha512 = 30, "SHA512";
            /// `AVX-VNNI`, the processor maker's name for it.
            AvxVnni = 31, "AVX-VNNI";
            /// `AVX-IFMA`, the processor maker's name for it.
            AvxIfma = 32, "AVX-IFMA";
            /// `LZCNT`, the processor maker's name for it.
            CountZeros = 33, "LZCNT";
        }
    }

    impl Can {
        /// The bit.
        #[must_use]
        pub const fn bit(self) -> u64 {
            // The numbers are below 64: `every_bit_fits` in the tests.
            1u64.wrapping_shl(self.raw())
        }
    }

    numbered! {
        /// The general registers, by their number in an instruction's
        /// encoding.
        pub enum Register: u8 {
            /// `rax`
            Rax = 0, "rax";
            /// `rcx`
            Rcx = 1, "rcx";
            /// `rdx`
            Rdx = 2, "rdx";
            /// `rbx`
            Rbx = 3, "rbx";
            /// `rsp`
            Rsp = 4, "rsp";
            /// `rbp`
            Rbp = 5, "rbp";
            /// `rsi`
            Rsi = 6, "rsi";
            /// `rdi`
            Rdi = 7, "rdi";
            /// `r8`
            R8 = 8, "r8";
            /// `r9`
            R9 = 9, "r9";
            /// `r10`
            R10 = 10, "r10";
            /// `r11`
            R11 = 11, "r11";
            /// `r12`
            R12 = 12, "r12";
            /// `r13`
            R13 = 13, "r13";
            /// `r14`
            R14 = 14, "r14";
            /// `r15`
            R15 = 15, "r15";
        }
    }

    /// In: the trap number ([`crate::Trap`]). Out: the status word.
    pub const TRAP: Register = Register::Rax;
    /// In: the capability the trap is made on, as a slot address. Out:
    /// the badge of the message received.
    pub const CAPABILITY: Register = Register::Rdi;
    /// In and out: the message header ([`crate::MessageInfo`]).
    pub const INFO: Register = Register::Rsi;
    /// In: the second capability of the traps that take two (the
    /// endpoint of `ReplyRecv`, the Reply object of `Recv`).
    pub const SECOND: Register = Register::Rdx;
    /// In: the timeout of a trap that blocks: the count of the
    /// processor's time at which the wait ends with `TimedOut`
    /// (kernel spec §8.1). [`crate::NO_WAIT`] only asks for what is
    /// there, and [`crate::FOREVER`] is no deadline. A program that
    /// leaves the register as it happens to be waits until whatever
    /// count is in it. The count is of the time the machine ran
    /// ([`crate::rate::Rate::time`] of the counter): no deadline
    /// passes while the machine sleeps, and a wait until a time of
    /// day is a date service's to give, not this register's.
    pub const TIMEOUT: Register = Register::R10;
    /// In and out: the message words carried in registers, in order.
    pub const WORDS: [Register; 6] = [
        Register::R8,
        Register::R9,
        Register::R12,
        Register::R13,
        Register::R14,
        Register::R15,
    ];
    const _: () = assert!(WORDS.len() == 6 && crate::REGISTER_WORDS == 6);
    /// What `SYSCALL` overwrites. They carry nothing into the kernel,
    /// and a thread must not expect anything in them afterwards.
    pub const LOST: [Register; 2] = [Register::Rcx, Register::R11];
    /// What a trap leaves as it was.
    pub const KEPT: [Register; 3] = [Register::Rbx, Register::Rbp, Register::Rsp];
    /// Where the bytes of a test image's line are
    /// ([`crate::test_image::SAY`]), eight to a register.
    pub const SAY: [Register; 6] = [
        Register::Rsi,
        Register::Rdx,
        Register::R8,
        Register::R9,
        Register::R10,
        Register::R12,
    ];
    /// How many words a thread's registers are for
    /// `Thread.ReadRegisters` and `Thread.WriteRegisters`: the
    /// sixteen general registers by their number ([`Register`]),
    /// where the thread runs next, the flags, the base of FS and the
    /// base of GS. They lie in the caller's message buffer from
    /// [`crate::buffer::MESSAGE`] on. A value no thread may have (an
    /// address that is not a program's as the instruction, the stack
    /// or a base) is refused with `BadArgument`; of the flags only
    /// those a program can set itself are kept. `Busy` means that
    /// another core still has the thread's registers loaded and has
    /// been asked to save them: try again. Each such answer costs
    /// that core at most one interrupt.
    pub const REGISTER_IMAGE: u16 = 20;
    /// The error code reported for a page fault at an address above
    /// every program's ([`crate::fault::ERROR`]): a protection fault
    /// from a program, whatever the access was and whether or not
    /// the kernel has anything there.
    pub const OUTSIDE_ERROR: u64 = 0b101;
    /// Where a test image's kernel puts what an expected fault was
    /// ([`crate::test_image::EXPECT`]): the code, the processor's
    /// error code, the address.
    pub const FAULT: [Register; 3] = [Register::Rax, Register::Rdx, Register::R8];
}
