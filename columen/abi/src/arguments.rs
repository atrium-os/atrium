//! Where the arguments of each method are (kernel spec §4.2a).
//!
//! A method is invoked with [`crate::Trap::Call`] on a capability, and
//! its arguments are the message words after the header. This is the
//! one list of what each word is, for every method: the kernel reads a
//! call by it and a library writes one by it, and its test compares it
//! with the spec's table word for word.

use crate::{Method, Rights};

/// What a call does with a slot it names. A slot reached through a
/// capability to a second CNode ([`crate::SlotAddr`]) needs that
/// capability to carry the rights of the reach.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Reach {
    /// Use or copy the capability in the slot.
    Use,
    /// Put a capability into the slot.
    Place,
    /// Copy the capability in the slot, keeping the owner's right.
    Own,
    /// Delete the capability in the slot.
    Remove,
    /// Revoke through the capability in the slot.
    Revoke,
    /// Move the capability out of the slot.
    Take,
}

impl Reach {
    /// Every reach.
    pub const ALL: &'static [Reach] = &[
        Reach::Use,
        Reach::Place,
        Reach::Own,
        Reach::Remove,
        Reach::Revoke,
        Reach::Take,
    ];

    /// The rights a CNode capability must carry for this to be done to
    /// a slot reached through it.
    #[must_use]
    pub const fn needs(self) -> Rights {
        match self {
            Reach::Use => Rights::READ,
            Reach::Own => Rights::READ.union(Rights::REVOKE),
            Reach::Place | Reach::Remove => Rights::WRITE,
            Reach::Revoke | Reach::Take => Rights::READ.union(Rights::WRITE),
        }
    }

    /// The name, as the kernel spec spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Reach::Use => "use",
            Reach::Place => "place",
            Reach::Own => "own",
            Reach::Remove => "remove",
            Reach::Revoke => "revoke",
            Reach::Take => "take",
        }
    }
}

/// What one message word of a method is.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Word {
    /// A slot of the caller, as a [`crate::SlotAddr`], and what the
    /// call does with it.
    Slot(Reach),
    /// The same, or the word of all ones for none.
    SlotOrNone(Reach),
    /// An index in the CNode the call is made on, and what the call
    /// does with that slot: the capability the call is made on has to
    /// carry the rights of the reach, and to lie in the caller's root
    /// CNode.
    Index(Reach),
    /// A number that the method reads and judges itself.
    Value,
    /// A set of rights ([`crate::Rights`]): any other bit set is
    /// `BadArgument`.
    Rights,
    /// Every word from here to the end of the message is a slot, and
    /// there is at least one. Only ever the last of a method's words.
    Slots(Reach),
}

/// The word of a [`Word::SlotOrNone`] that names no slot: no slot has
/// this address, since no CNode has an index of all ones
/// ([`crate::NO_INDEX`]).
pub const NO_SLOT: u64 = u64::MAX;

impl Word {
    /// The name, as the kernel spec spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Word::Slot(Reach::Use) => "slot use",
            Word::Slot(Reach::Place) => "slot place",
            Word::Slot(Reach::Own) => "slot own",
            Word::Slot(Reach::Remove) => "slot remove",
            Word::Slot(Reach::Revoke) => "slot revoke",
            Word::Slot(Reach::Take) => "slot take",
            Word::SlotOrNone(Reach::Use) => "slot use or none",
            Word::SlotOrNone(Reach::Place) => "slot place or none",
            Word::SlotOrNone(Reach::Own) => "slot own or none",
            Word::SlotOrNone(Reach::Remove) => "slot remove or none",
            Word::SlotOrNone(Reach::Revoke) => "slot revoke or none",
            Word::SlotOrNone(Reach::Take) => "slot take or none",
            Word::Index(Reach::Use) => "index use",
            Word::Index(Reach::Place) => "index place",
            Word::Index(Reach::Own) => "index own",
            Word::Index(Reach::Remove) => "index remove",
            Word::Index(Reach::Revoke) => "index revoke",
            Word::Index(Reach::Take) => "index take",
            Word::Value => "value",
            Word::Rights => "rights",
            Word::Slots(Reach::Use) => "slots use",
            Word::Slots(Reach::Place) => "slots place",
            Word::Slots(Reach::Own) => "slots own",
            Word::Slots(Reach::Remove) => "slots remove",
            Word::Slots(Reach::Revoke) => "slots revoke",
            Word::Slots(Reach::Take) => "slots take",
        }
    }
}

/// How one method is called.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Layout {
    /// The method.
    pub method: Method,
    /// What the call does with the slot of the capability it is made
    /// on.
    pub on: Reach,
    /// Its message words in order, or `None` for a method whose
    /// arguments are not laid out yet: the kernel answers
    /// `Unsupported`.
    pub words: Option<&'static [Word]>,
}

impl Layout {
    /// Whether a message of `count` words is one this method takes:
    /// exactly its words, or, with a list at the end, those before the
    /// list and at least one word of it. `false` for a method not
    /// laid out.
    #[must_use]
    pub fn takes(&self, count: u8) -> bool {
        let Some(words) = self.words else {
            return false;
        };
        let count = usize::from(count);
        match words.last() {
            Some(Word::Slots(_)) => count >= words.len(),
            _ => count == words.len(),
        }
    }

    /// What the word at `index` of a message is, the words of a list
    /// at the end included.
    #[must_use]
    pub fn word(&self, index: usize) -> Option<Word> {
        let words = self.words?;
        words.get(index).copied().or(match words.last() {
            Some(Word::Slots(reach)) => Some(Word::Slots(*reach)),
            _ => None,
        })
    }
}

const fn row(method: Method, on: Reach, words: &'static [Word]) -> Layout {
    Layout {
        method,
        on,
        words: Some(words),
    }
}

const fn not_yet(method: Method) -> Layout {
    Layout {
        method,
        on: Reach::Use,
        words: None,
    }
}

use Reach::{Own, Place, Remove, Revoke, Take, Use};
use Word::{Index, Rights as Mask, Slot, SlotOrNone, Slots, Value};

/// Every method, in the order of [`Method::ALL`].
///
/// A CNode method is made on a capability to the CNode that holds the
/// slot it changes: where a copy goes, what is deleted or revoked
/// through. That slot is an index in it, and what is done there needs
/// the rights on that capability. Where a copy comes from is a slot
/// address like any other.
pub const LAYOUTS: &[Layout] = &[
    // The object type, the size in bits, where the new capabilities go.
    row(Method::UntypedRetype, Use, &[Value, Value, Slots(Place)]),
    // The address space; the address with the access in its two
    // lowest bits; the ticket or bound grant of an executable mapping.
    row(Method::FrameMap, Use, &[Slot(Use), Value, SlotOrNone(Use)]),
    row(Method::FrameUnmap, Use, &[]),
    row(Method::FrameSeal, Use, &[]),
    not_yet(Method::AddressSpaceAssignAsid),
    // The frame; the offset of the dispatch stub in it, or all ones.
    row(Method::AddressSpaceSetTrapPage, Use, &[Slot(Use), Value]),
    // The table; the address; the level.
    row(
        Method::AddressSpaceMapTable,
        Use,
        &[Slot(Use), Value, Value],
    ),
    not_yet(Method::AddressSpaceMapBatch),
    not_yet(Method::AddressSpaceFlush),
    not_yet(Method::ThreadConfigure),
    row(Method::ThreadSetSpace, Use, &[Slot(Use)]),
    row(Method::ThreadSetIpcBuffer, Use, &[Slot(Use)]),
    // The endpoint capability the thread gets a copy of to report its
    // faults through, or all ones for none.
    row(Method::ThreadSetFaultEndpoint, Use, &[SlotOrNone(Use)]),
    not_yet(Method::ThreadSetTimeoutEndpoint),
    // The level; the thread whose most it may not be above.
    row(Method::ThreadSetPriority, Use, &[Value, Slot(Use)]),
    row(Method::ThreadBindSchedContext, Use, &[Slot(Use)]),
    // The notification the thread gets a copy of to listen to while it
    // receives, or all ones for none.
    row(Method::ThreadBindNotification, Use, &[SlotOrNone(Use)]),
    row(Method::ThreadResume, Use, &[]),
    row(Method::ThreadSuspend, Use, &[]),
    // No words: the registers are the first words of the caller's
    // message buffer, as many as the architecture's image has, read
    // from there by the one call and written there by the other.
    row(Method::ThreadReadRegisters, Use, &[]),
    row(Method::ThreadWriteRegisters, Use, &[]),
    row(Method::ThreadSetRoot, Use, &[Slot(Use)]),
    row(Method::ThreadReadFaults, Use, &[]),
    row(Method::ThreadSetReserve, Use, &[Slot(Use)]),
    // No words: three are written into the caller's message buffer.
    row(Method::SchedContextConsumed, Use, &[]),
    not_yet(Method::SchedContextYieldTo),
    row(Method::SchedContextUnbind, Use, &[]),
    // From, to, the rights to keep.
    row(Method::ReplyMeeting, Use, &[]),
    row(Method::ReplyLost, Use, &[]),
    row(Method::CNodeCopy, Use, &[Slot(Use), Index(Place), Mask]),
    row(
        Method::CNodeCopyOwner,
        Use,
        &[Slot(Own), Index(Place), Mask],
    ),
    // And the badge.
    row(
        Method::CNodeMint,
        Use,
        &[Slot(Use), Index(Place), Mask, Value],
    ),
    row(Method::CNodeMove, Use, &[Slot(Take), Index(Place)]),
    row(Method::CNodeDelete, Use, &[Index(Remove)]),
    row(Method::CNodeRevoke, Use, &[Index(Revoke)]),
    // The notification.
    row(Method::IrqHandlerSetNotification, Use, &[Slot(Use)]),
    row(Method::IrqHandlerAck, Use, &[]),
    not_yet(Method::IrqHandlerSetAffinity),
    not_yet(Method::IrqHandlerSetWake),
    // The device.
    row(Method::DmaDomainAttach, Use, &[Slot(Use)]),
    not_yet(Method::DmaDomainMap),
    not_yet(Method::DmaDomainUnmap),
    row(Method::DmaDomainDetach, Use, &[Slot(Use)]),
    // As `AddressSpace.MapTable`: the table; the address; the level.
    row(Method::DmaDomainMapTable, Use, &[Slot(Use), Value, Value]),
    row(Method::PageTableUnmap, Use, &[]),
    row(Method::DeviceRefused, Use, &[]),
    row(Method::DeviceRefusedAddress, Use, &[]),
    not_yet(Method::CoreSetOnline),
    not_yet(Method::CoreSetIdleLimit),
    not_yet(Method::CoreSetPerf),
    not_yet(Method::CoreReadCounters),
    not_yet(Method::PlatformSuspend),
    not_yet(Method::PlatformSetWakeSource),
    not_yet(Method::UpdateStage),
    not_yet(Method::UpdateCommit),
    not_yet(Method::UpdateConfirm),
    not_yet(Method::UpdateAbandon),
    // The address space; where the bound capability goes.
    row(Method::ExecGrantBind, Use, &[Slot(Use), Slot(Place)]),
    // The sealed frame; where its ticket goes.
    row(Method::ExecGrantEndorse, Use, &[Slot(Use), Slot(Place)]),
    // The untyped memory; where the capability to the domain goes.
    row(
        Method::IommuControlMakeDomain,
        Use,
        &[Slot(Use), Slot(Place)],
    ),
    // The number of the group; where the capability to its device goes.
    row(Method::IommuControlIssueDevice, Use, &[Value, Slot(Place)]),
    // The untyped memory; the device; the first entry of the group's
    // table; how many; the core; where the capability goes.
    row(
        Method::IrqControlIssueHandler,
        Use,
        &[Slot(Use), Slot(Use), Value, Value, Value, Slot(Place)],
    ),
    // The SchedContext; the budget and the period, in counts of the
    // time counter (a budget of nought for no time, of `ENDLESS` with
    // a period of nought for time without an end); the core the time
    // is on, which is the core its thread runs on.
    row(
        Method::SchedControlConfigure,
        Use,
        &[Slot(Use), Value, Value, Value],
    ),
    // The core.
    row(Method::SchedControlInterruptTime, Use, &[Value]),
    // The SchedContext; the level; the most.
    row(
        Method::SchedControlSetPriority,
        Use,
        &[Slot(Use), Value, Value],
    ),
    // The first SchedContext; the second, or none to end the link.
    row(
        Method::SchedControlSetSecond,
        Use,
        &[Slot(Use), SlotOrNone(Use)],
    ),
    row(Method::SchedControlSetNumber, Use, &[Slot(Use), Value]),
    // The port; how many bytes.
    row(Method::IoPortsRead, Use, &[Value, Value]),
    // The port; how many bytes; what is written.
    row(Method::IoPortsWrite, Use, &[Value, Value, Value]),
];

/// How `method` is called.
#[must_use]
pub fn layout(method: Method) -> Option<&'static Layout> {
    LAYOUTS.iter().find(|l| l.method == method)
}
