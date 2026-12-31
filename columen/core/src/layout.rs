//! Where each field of an object's header and of a capability slot is
//! (design decisions C-D1 and C-D2). Every position is written out here
//! and nowhere else, with the assertions that the fields fit.

/// Physical addresses have at most this many bits (x86-64 and arm64).
pub const MAX_PHYS_BITS: u32 = 52;

/// Words in an object's header.
pub const HEADER_WORDS: u64 = 8;
/// Bytes in an object's header.
pub const HEADER_BYTES: u64 = 64;
/// Words in a capability slot.
pub const SLOT_WORDS: u64 = 16;
/// Bytes in a capability slot.
pub const SLOT_BYTES: u64 = 128;
/// A slot's size as a power of two.
pub const SLOT_BITS: u8 = 7;

const _: () = assert!(HEADER_BYTES == 1 << columen_abi::OBJECT_HEADER_BITS);
const _: () = assert!(HEADER_BYTES == HEADER_WORDS * 8 && SLOT_BYTES == SLOT_WORDS * 8);
const _: () = assert!(SLOT_BYTES == 1 << SLOT_BITS);

/// The most cores: each has a bit in a record's word of parties that
/// have yet to answer, and the last bit is the IOMMU's.
pub const MAX_CORES: u8 = 63;

/// A field of a word: `width` bits from bit `lo`.
#[derive(Clone, Copy)]
pub(crate) struct Field {
    lo: u32,
    width: u32,
}

impl Field {
    pub(crate) const fn new(lo: u32, width: u32) -> Field {
        assert!(width >= 1 && lo.saturating_add(width) <= 64);
        Field { lo, width }
    }

    #[inline]
    const fn mask(self) -> u64 {
        match 1u64.checked_shl(self.width) {
            Some(top) => top.wrapping_sub(1),
            None => u64::MAX,
        }
    }

    /// The field's value in `word`.
    #[inline]
    pub(crate) const fn get(self, word: u64) -> u64 {
        match word.checked_shr(self.lo) {
            Some(v) => v & self.mask(),
            None => 0,
        }
    }

    /// `word` with the field set to `value`, or `None` if the value does
    /// not fit: nothing is ever cut to size.
    #[inline]
    pub(crate) const fn set(self, word: u64, value: u64) -> Option<u64> {
        if value & !self.mask() != 0 {
            return None;
        }
        match (self.mask().checked_shl(self.lo), value.checked_shl(self.lo)) {
            (Some(mask), Some(v)) => Some((word & !mask) | v),
            _ => None,
        }
    }

    /// The number of the field's lowest bit.
    pub(crate) const fn lo(self) -> u32 {
        self.lo
    }

    const fn end(self) -> u32 {
        self.lo.saturating_add(self.width)
    }
}

/// One-bit field.
pub(crate) const fn flag(bit: u32) -> Field {
    Field::new(bit, 1)
}

/// An address in the low bits of a word.
pub(crate) const ADDRESS: Field = Field::new(0, MAX_PHYS_BITS);

/// The words of a header.
pub(crate) mod header {
    use super::{flag, Field, ADDRESS};

    /// Word 0: where the body is, its size as a power of two, the kind.
    pub(crate) const BODY: u64 = 0;
    pub(crate) const BODY_BITS: Field = Field::new(52, 6);
    pub(crate) const KIND: Field = Field::new(58, 6);
    /// Word 1: the header of the untyped object this one was made from,
    /// and the flags.
    pub(crate) const PARENT: u64 = 1;
    pub(crate) const DEVICE: Field = flag(52);
    pub(crate) const ZEROED: Field = flag(53);
    pub(crate) const DYING: Field = flag(54);
    pub(crate) const PARKED: Field = flag(55);
    pub(crate) const SEALED: Field = flag(56);
    /// How many records name the object: it stays, and its memory with
    /// it, until each has been answered by every core (and by the
    /// IOMMU), whatever becomes of its capabilities. One for each
    /// record, and a core has one record, so the cores bound it.
    pub(crate) const HOLDS: Field = Field::new(57, 7);
    /// Word 2: the birth stamp.
    pub(crate) const BORN: u64 = 2;
    /// Word 3: capabilities to the object, and holds by records.
    pub(crate) const COUNTS: u64 = 3;
    pub(crate) const CAPS: Field = Field::new(0, 32);
    /// Capabilities to the object with a revoke in progress.
    pub(crate) const REVOKES: Field = Field::new(32, 32);
    /// Words 4 to 6: what the kind needs.
    pub(crate) const KIND_A: u64 = 4;
    pub(crate) const KIND_B: u64 = 5;
    pub(crate) const KIND_C: u64 = 6;
    /// Word 7: the self-check.
    /// Untyped: bytes handed out from the start, bytes taken from the
    /// end for headers, live objects made from it.
    pub(crate) const WATERMARK: u64 = KIND_A;
    /// In the watermark's word: the bytes handed out, and how many
    /// bytes beyond them are zero already (`core` spec §4p). The second
    /// is less than two of the most one `Retype` makes: the gap before
    /// an aligned object and the object.
    pub(crate) const HANDED_OUT_BITS: u32 = 41;
    pub(crate) const CLEAN_AHEAD_BITS: u32 = 23;
    pub(crate) const HANDED_OUT: Field = Field::new(0, HANDED_OUT_BITS);
    pub(crate) const CLEAN_AHEAD: Field = Field::new(HANDED_OUT_BITS, CLEAN_AHEAD_BITS);
    pub(crate) const HEADERS: u64 = KIND_B;
    pub(crate) const CHILDREN_WORD: u64 = KIND_C;
    pub(crate) const CHILDREN: Field = Field::new(0, 32);
    /// Holds on the objects made from it, and from untyped objects
    /// made from it, and on itself if it is device memory: while there
    /// are any, memory of it is about to come back.
    pub(crate) const HELD_WITHIN: Field = Field::new(32, 32);

    /// CNode being destroyed. A root has the slot of its zombie here
    /// (`ROOT` set); a member the next member.
    pub(crate) const LINK: u64 = KIND_A;
    pub(crate) const ROOT: Field = flag(63);
    /// The next slot to look at, and the first member: a header's
    /// address without its six low bits, which are zero.
    pub(crate) const SCAN_WORD: u64 = KIND_B;
    pub(crate) const SCAN: Field = Field::new(0, 18);
    pub(crate) const HEAD: Field = Field::new(18, 46);
    /// The last member.
    pub(crate) const TAIL: u64 = KIND_C;

    /// Address space or DMA domain: the header of its top table, and
    /// that table's birth stamp.
    pub(crate) const TOP: u64 = KIND_A;
    pub(crate) const TOP_BORN: u64 = KIND_B;
    /// DMA domain: how many devices are attached to it.
    pub(crate) const ATTACHED_DEVICES: u64 = KIND_C;

    /// Device: the header of the DMA domain it is attached to, 0 for
    /// none, and that domain's birth stamp.
    pub(crate) const ATTACHED: u64 = KIND_A;
    pub(crate) const ATTACHED_BORN: u64 = KIND_B;

    /// Page table: where it is installed. The header of what is above
    /// it (a table, an address space or a DMA domain), its own level
    /// (1 for a top table; 0 while it is installed nowhere) and the
    /// index of its entry in the table above.
    pub(crate) const PLACE: u64 = KIND_A;
    pub(crate) const LEVEL: Field = Field::new(52, 3);
    pub(crate) const INDEX: Field = Field::new(55, 9);
    /// The birth stamp of what is above it.
    pub(crate) const ABOVE_BORN: u64 = KIND_B;
    /// Mappings entered in it, and tables installed in it.
    pub(crate) const TABLE_COUNTS: u64 = KIND_C;
    pub(crate) const ENTRIES: Field = Field::new(0, 32);
    pub(crate) const TABLES: Field = Field::new(32, 32);

    /// Frame: capabilities that record a writable mapping into an
    /// address space, and into a DMA domain; and an executable mapping.
    pub(crate) const WRITERS: u64 = KIND_A;
    pub(crate) const CPU_WRITERS: Field = Field::new(0, 32);
    pub(crate) const DMA_WRITERS: Field = Field::new(32, 32);
    pub(crate) const EXECUTORS_WORD: u64 = KIND_B;
    pub(crate) const EXECUTORS: Field = Field::new(0, 32);
    /// Frame, in the same word: a page the kernel publishes (the rate
    /// page). Made at boot of the kernel's own memory and of no
    /// untyped object; mapped to be read and in no other way; the
    /// kernel alone writes it. Set once where the header is made and
    /// part of the header's self-check.
    pub(crate) const PUBLISHED: Field = flag(63);
    // The count beside it never reaches the mark.
    const _: () = assert!(EXECUTORS.end() <= 63);

    /// Interrupt handler: what it is bound to (all zero for nothing):
    /// the group of devices, the first entry of the group's table and
    /// how many entries, the core its interrupts arrive on and which
    /// of that core's vectors they arrive at.
    pub(crate) const IRQ: u64 = KIND_A;
    pub(crate) const IRQ_BOUND: Field = flag(0);
    pub(crate) const IRQ_GROUP: Field = Field::new(1, 12);
    pub(crate) const IRQ_INDEX: Field = Field::new(13, 7);
    pub(crate) const IRQ_COUNT: Field = Field::new(20, 6);
    pub(crate) const IRQ_CORE: Field = Field::new(26, 6);
    pub(crate) const IRQ_VECTOR: Field = Field::new(32, 8);
    /// Interrupt handler: whether an arrival is unacknowledged, how
    /// many more came since, and whether its entries are switched off
    /// for that.
    pub(crate) const IRQ_STATE: u64 = KIND_B;
    pub(crate) const IRQ_PENDING: Field = flag(0);
    pub(crate) const IRQ_STORMED: Field = flag(1);
    pub(crate) const IRQ_ARRIVALS: Field = Field::new(8, 8);

    /// SchedContext: the header of the thread it is bound to, and
    /// whether the SchedControl has put time in it.
    pub(crate) const BOUND_THREAD: u64 = KIND_A;
    pub(crate) const HAS_TIME: Field = flag(52);
    /// SchedContext: the core its time is on, which is the core its
    /// thread runs on.
    pub(crate) const SCHED_CORE: Field = Field::new(53, 6);
    /// SchedContext: the number its threads work for (kernel spec
    /// §4.3c), which is the word of whoever holds the SchedControl.
    pub(crate) const SCHED_NUMBER: u64 = KIND_B;
    pub(crate) const CHECK: u64 = 7;

    const _: () = assert!(ADDRESS.end() <= 52 && KIND.end() == 64 && SEALED.end() <= 57);
    const _: () = assert!(HOLDS.end() == 64 && HELD_WITHIN.end() == 64);
    const _: () = assert!(CLEAN_AHEAD.end() == 64 && HANDED_OUT.end() == CLEAN_AHEAD.lo());
    // A hold for each core's record fits the field.
    const _: () = assert!(super::MAX_CORES < 1 << 7);
    const _: () = assert!(
        CHECK < super::HEADER_WORDS
            && CAPS.end() == 32
            && REVOKES.end() == 64
            && HEAD.end() == 64
            && SCAN.end() == 18
            && INDEX.end() == 64
            && TABLES.end() == 64
    );
}

/// The words of a slot.
pub(crate) mod slot {
    use super::{flag, Field, ADDRESS};

    /// Word 0: the object's header, the kind, the rights, two states.
    /// Zero means the slot is empty: no kind has the number 0.
    pub(crate) const CAP: u64 = 0;
    pub(crate) const KIND: Field = Field::new(52, 6);
    pub(crate) const RIGHTS: Field = Field::new(58, 4);
    pub(crate) const ZOMBIE: Field = flag(62);
    pub(crate) const REVOKING: Field = flag(63);
    /// Word 1: the badge.
    pub(crate) const BADGE: u64 = 1;
    /// Words 2 to 5: the derivation tree. `prev` and `next` end at the
    /// parent, and say so with a flag.
    pub(crate) const PREV: u64 = 2;
    pub(crate) const NEXT: u64 = 3;
    pub(crate) const FIRST_CHILD: u64 = 4;
    pub(crate) const LAST_CHILD: u64 = 5;
    pub(crate) const IS_PARENT: Field = flag(63);
    /// Word 6: how many derivations lie between this capability and a
    /// boot capability.
    pub(crate) const DEPTH: u64 = 6;
    /// Word 7: the capability's own birth stamp.
    pub(crate) const BORN: u64 = 7;
    /// Word 8: the mark of a revoke in progress here.
    pub(crate) const MARK: u64 = 8;
    /// Words 9 to 12: what the kind needs (a mapping, a ticket, a
    /// binding). Words 13 and 14 are spare.
    pub(crate) const KIND_A: u64 = 9;
    /// Frame capability, the mapping made through it. Word 9: the
    /// header of the table that holds the entries, how the frame is
    /// mapped (0 for "not mapped") and the index of the first entry.
    pub(crate) const MAP_TABLE: u64 = KIND_A;
    pub(crate) const MAP_ACCESS: Field = Field::new(52, 2);
    pub(crate) const MAP_INDEX: Field = Field::new(55, 9);
    /// Word 10: that table's birth stamp.
    pub(crate) const MAP_TABLE_BORN: u64 = 10;
    /// Word 11: the header of the address space or DMA domain, and two
    /// facts about the entries.
    pub(crate) const MAP_SPACE: u64 = 11;
    pub(crate) const MAP_DMA: Field = flag(52);
    pub(crate) const MAP_UNCACHED: Field = flag(53);
    /// Word 12: that object's birth stamp.
    pub(crate) const MAP_SPACE_BORN: u64 = 12;
    /// An ExecGrant capability has no mapping, and uses the same two
    /// words for what it is: word 9 the header of the address space it
    /// is bound to, or of the frame it is a ticket for (neither flag:
    /// the unbound grant), word 10 that object's birth stamp. Both are
    /// fixed when the slot is filled and are under the self-check.
    pub(crate) const GRANT: u64 = KIND_A;
    pub(crate) const GRANT_BOUND: Field = flag(52);
    pub(crate) const GRANT_TICKET: Field = flag(53);
    pub(crate) const GRANT_BORN: u64 = 10;
    /// Word 13: the other end of an executable mapping. In the frame
    /// capability's slot, the slot of the ticket or bound grant that
    /// allowed it; in that capability's slot, the frame capability's.
    /// Both ends exist for as long as either names the other.
    pub(crate) const PEER: u64 = 13;
    /// A capability to a frame of device memory has no such other end
    /// (a device's memory is never run), and no header of its own to
    /// name: its first word names the device untyped object. The same
    /// word says which part of that object the frame is: the offset of
    /// its first byte from the object's, its size as a power of two,
    /// and a flag that is set in no other slot. Fixed when the slot is
    /// filled and under the self-check.
    pub(crate) const DEVICE_PLACE: u64 = PEER;
    pub(crate) const DEVICE_SIZE: Field = Field::new(52, 6);
    pub(crate) const DEVICE_FRAME: Field = flag(63);
    /// One of a thread's own slots: the header of the thread. Two of
    /// them hold a capability to an address space or to a CNode,
    /// which have no mapping to record. The third holds a capability
    /// to a frame, the thread's message buffer, and says so with a
    /// bit that no record of a mapping has (review finding C-IPC-3:
    /// the kind of the word is read, never inferred from what a
    /// mapping leaves unset); nothing is mapped through that slot, so
    /// `MAP_ACCESS` is nought there. Zero in every slot of a CNode
    /// whose capability is not mapped.
    pub(crate) const HELD_BY: u64 = KIND_A;
    pub(crate) const HELD_BUFFER: Field = flag(54);
    /// The kernel's own slot (index 0) of a CNode or a thread only,
    /// and only while it is empty: the member that holds the zombie of
    /// this object's destruction.
    pub(crate) const HUSK: u64 = 14;
    /// In an occupied slot the same word names the thread whose
    /// revoke is in progress here, if it is a thread's: that thread's
    /// header. A zombie has no revoke, so the two uses never meet.
    pub(crate) const REVOKER: u64 = HUSK;
    /// Word 15: the self-check.
    pub(crate) const CHECK: u64 = 15;

    const _: () = assert!(ADDRESS.end() <= 52 && REVOKING.end() == 64 && RIGHTS.end() == 62);
    const _: () = assert!(CHECK < super::SLOT_WORDS && KIND_A + 4 <= 13);
    const _: () = assert!(MAP_SPACE_BORN < 13 && MAP_INDEX.end() == 64 && MAP_ACCESS.end() <= 54);
    const _: () = assert!(HELD_BUFFER.end() == 55 && ADDRESS.end() <= 52);
    const _: () = assert!(MAP_SPACE_BORN < PEER && PEER < HUSK && GRANT_TICKET.end() <= 64);
}

/// A thread's body: the kernel's own slot, the slot of its address
/// space, the slot of its root CNode, the slot of its message buffer
/// the slot of its fault endpoint and that of its bound notification, as
/// the first six slots of a CNode would lie; then the words below. The rest is for the saved
/// registers, which come with the hardware layer.
pub(crate) mod thread {
    use super::{flag, Field, SLOT_WORDS};
    /// The slots a thread has, the kernel's own included.
    pub(crate) const SLOTS: u32 = 6;
    /// The index of the slot that holds its address space.
    pub(crate) const SPACE: u32 = 1;
    /// The index of the slot that holds its root CNode.
    pub(crate) const ROOT: u32 = 2;
    /// The index of the slot that holds the frame that is its message
    /// buffer.
    pub(crate) const BUFFER: u32 = 3;
    /// The index of the slot that holds the endpoint its faults are
    /// reported at (kernel spec §4.3a).
    pub(crate) const FAULT: u32 = 4;
    /// The index of the slot that holds the notification it also
    /// listens to while it waits to receive (kernel spec §6.3a).
    pub(crate) const BOUND: u32 = 5;
    /// The header of its SchedContext.
    pub(crate) const SCHED: u64 = 96;
    /// The slot of its revoke in progress.
    pub(crate) const REVOKING: u64 = 97;
    /// Whether it has been resumed and not suspended since.
    pub(crate) const STARTED: u64 = 98;
    /// What it waits in (0 for nothing), and the header of the
    /// endpoint in whose queue it is.
    pub(crate) const WAIT: u64 = 99;
    pub(crate) const WAIT_STATE: Field = Field::new(52, 3);
    pub(crate) const CALLING: u64 = 1;
    pub(crate) const RECEIVING: u64 = 2;
    pub(crate) const ANSWERING: u64 = 3;
    /// At a notification: the word's address is the notification's.
    pub(crate) const NOTIFIED: u64 = 4;
    /// Ready: the thread before it and the thread after it in its
    /// core's queue. In an endpoint's queue, which is a tree: the
    /// thread to its left and the thread to its right.
    pub(crate) const QUEUE_PREV: u64 = 100;
    pub(crate) const QUEUE_NEXT: u64 = 101;
    /// Its root CNode when it began to wait, by header and birth
    /// stamp. Every name below is an address from there.
    pub(crate) const WAIT_ROOT: u64 = 102;
    pub(crate) const WAIT_ROOT_BORN: u64 = 103;
    /// The address of its endpoint capability.
    pub(crate) const WAIT_VIA: u64 = 104;
    /// Receiving: the address of its capability to the Reply object.
    pub(crate) const WAIT_BY: u64 = 105;
    /// Calling: the addresses of the capabilities offered.
    pub(crate) const WAIT_ITEMS: u64 = 106;
    /// What it does with each: eight bits an item, from the lowest.
    pub(crate) const WAIT_GIVES: u64 = 109;
    pub(crate) const GIVE_BITS: u32 = 8;
    pub(crate) const GIVEN: Field = flag(0);
    pub(crate) const GIVE_MOVE: Field = flag(1);
    pub(crate) const GIVE_RIGHTS: Field = Field::new(2, 4);
    /// The addresses of the slots it receives into.
    pub(crate) const WAIT_INTO: u64 = 110;
    /// Which of those it named, and what it accepts.
    pub(crate) const WAIT_ACCEPT: u64 = 113;
    pub(crate) const INTO_NAMED: Field = Field::new(0, 3);
    pub(crate) const ACCEPT_MOVED: Field = flag(3);
    pub(crate) const ACCEPT_OWNER: Field = flag(4);
    pub(crate) const ACCEPT_KINDS: Field = Field::new(8, 56);
    /// How its last wait ended: nothing yet, a message or an answer
    /// (the badge is in the next word), or an error.
    pub(crate) const ANSWER: u64 = 114;
    pub(crate) const ANSWER_STATE: Field = Field::new(0, 2);
    pub(crate) const ANSWER_OK: u64 = 1;
    pub(crate) const ANSWER_ERROR: u64 = 2;
    pub(crate) const ANSWER_CODE: Field = Field::new(8, 16);
    pub(crate) const ANSWER_BADGE: u64 = 115;
    /// Receiving or answering: the header of the Reply object that
    /// holds it.
    pub(crate) const REPLY: u64 = 116;
    /// Whether it is in a core's queue of ready threads, and which
    /// core's. While it is, the two queue words above link it there:
    /// a thread that is ready waits in nothing.
    pub(crate) const READY: u64 = 117;
    pub(crate) const QUEUED: Field = flag(0);
    pub(crate) const READY_CORE: Field = Field::new(8, 6);
    /// The deadline of the wait it is in, and the number of that wait
    /// among all that ever had a deadline, which orders two deadlines
    /// that are alike. Both 0 for a wait with none and for no wait.
    pub(crate) const UNTIL: u64 = 118;
    pub(crate) const UNTIL_NUMBER: u64 = 119;
    /// Whether it is in a core's tree of deadlines, and which core's;
    /// how high the tree below and with it is; and the core its time
    /// was on when it last lost its SchedContext, where the deadline
    /// of a thread with none is kept.
    pub(crate) const TIMER: u64 = 120;
    pub(crate) const TIMED: Field = flag(0);
    pub(crate) const TIMER_CORE: Field = Field::new(8, 6);
    pub(crate) const TIMER_HEIGHT: Field = Field::new(16, 8);
    pub(crate) const LAST_CORE: Field = Field::new(24, 6);
    /// In that tree: the thread to its left, the thread to its right
    /// and the thread above it, by header (0 for none).
    pub(crate) const TIMER_LEFT: u64 = 121;
    pub(crate) const TIMER_RIGHT: u64 = 122;
    pub(crate) const TIMER_UP: u64 = 123;
    /// The number of the kernel entry in which it last joined a
    /// queue of ready threads: a thread that joins as its core stops
    /// running it and whose budget is found ended at the end of that
    /// entry gives the queue's core nothing to look at.
    pub(crate) const JOINED: u64 = 124;
    /// The message it carries: of a caller in an endpoint's queue,
    /// what it sends; of a thread a message or an answer was
    /// delivered to, what it has not taken into its registers yet.
    /// The header with the mark that there is one, then the words
    /// that travel in registers.
    pub(crate) const MESSAGE_INFO: u64 = 125;
    pub(crate) const MESSAGE_THERE: Field = flag(63);
    /// In that header, as the ABI has it: how many words the message
    /// has, those in registers included.
    pub(crate) const MESSAGE_COUNT: Field = Field::new(16, 8);
    pub(crate) const MESSAGE: u64 = 126;
    /// How many faults it has had that were reported or stopped it
    /// (kernel spec §4.3a), and whether the wait it is in is a
    /// fault's, which no end of gives an answer.
    pub(crate) const FAULTS: u64 = 132;
    pub(crate) const FAULT_COUNT: Field = Field::new(0, 32);
    pub(crate) const FAULT_WAIT: Field = flag(62);
    /// In the same word: whether its last receive was answered at once by that
    /// notification's bits (review finding C-N-3).
    pub(crate) const HEARD: Field = flag(60);
    /// And how the answer of its last `ReplyRecv` went, where the
    /// thread has yet to be told: 0 for nothing to tell, 1 for
    /// without what it carried, 2 for to nobody. Said with how its
    /// receive ends, and not kept after (review findings C-IPC-5,
    /// C-IPC-8).
    pub(crate) const UNTOLD: Field = Field::new(58, 2);
    /// The notification it listens to while it waits to receive at
    /// an endpoint, by header (0 for none): that notification names
    /// the thread back as its one waiter.
    pub(crate) const LISTENS: u64 = 133;
    /// The SchedContext that is its reserve, by header (0 for none):
    /// that SchedContext names the thread back (kernel spec §6.2b).
    pub(crate) const RESERVE: u64 = 134;
    /// Its level, which queue of its core it joins, and its most, the
    /// highest level its authority gives (kernel spec §8.3). A
    /// SchedContext has the same two in a word of the same form.
    pub(crate) const RANK: u64 = 135;
    pub(crate) const LEVEL: Field = Field::new(0, 8);
    pub(crate) const MOST: Field = Field::new(8, 8);
    /// In the same word, for a caller that waits with the time it lent:
    /// how many turns of its level that time will owe when it comes
    /// back.
    pub(crate) const TURNS_OWED: Field = Field::new(16, 8);
    /// In an endpoint's queue: the thread above it in the tree, by
    /// header (0 for none); its number among all that ever joined
    /// that queue, which orders two of one level (and says nothing
    /// once it has left); and how high the tree below and with it
    /// is.
    pub(crate) const QUEUE_UP: u64 = 136;
    pub(crate) const QUEUE_NUMBER: u64 = 137;
    pub(crate) const QUEUE_HEIGHT: u64 = 138;
    /// Since when it has been in a queue of ready threads without a
    /// break, by the time counter; says nothing in none.
    pub(crate) const READY_AT: u64 = 139;
    /// The SchedContext a call was cut from that this server goes on
    /// with on its reserve, by address and birth stamp: it owes what
    /// that costs (kernel spec §6.2e). Nought for none.
    pub(crate) const CUT_FOR: u64 = 140;
    /// Who called it, by the badge of the message it took last, and
    /// for whom (kernel spec §4.3c); nought while it waits to receive.
    pub(crate) const CALLED_BY: u64 = 142;
    pub(crate) const WORKS_FOR: u64 = 143;
    /// And the birth stamp of the Reply object it took that message
    /// with, if there is an answer to give; `ANSWERED` once it was
    /// given. A stamp is never nought and never so high.
    pub(crate) const TOOK: u64 = 144;
    pub(crate) const ANSWERED: u64 = u64::MAX;
    const _: () = assert!(CUT_FOR + 2 == CALLED_BY && MESSAGE + 6 == FAULTS);
    const _: () = assert!((TOOK + 1) * 8 <= crate::kernel::THREAD_REGISTERS);
    const _: () = assert!(SCHED == 6 * SLOT_WORDS && REVOKING < STARTED);
    const _: () = assert!(
        crate::wait::MESSAGE_WORDS == 6 && (MESSAGE + 6) * 8 <= crate::kernel::THREAD_REGISTERS
    );
    const _: () = assert!(crate::tree::MOST_HEIGHT < u8::MAX && LAST_CORE.end() <= 64);
    const _: () = assert!(WAIT_ITEMS + 3 == WAIT_GIVES && WAIT_INTO + 3 == WAIT_ACCEPT);
    const _: () = assert!(WAIT_STATE.end() <= 64 && ACCEPT_KINDS.end() == 64);
    const _: () = assert!((READY + 1) * 8 <= crate::kernel::THREAD_REGISTERS);
    const _: () = assert!(super::MAX_CORES < 1 << 6);
}

/// The words of a SchedContext's body (kernel spec §8.2).
pub(crate) mod sched {
    use super::{flag, thread, Field};

    /// The budget and the period the SchedControl gave it, in counts
    /// of the time counter, and how much of the budget is left.
    /// Meaningful while `SLICED` is set.
    pub(crate) const BUDGET: u64 = 0;
    pub(crate) const PERIOD: u64 = 1;
    pub(crate) const LEFT: u64 = 2;
    /// The count at which the period that runs ends (while
    /// `PERIOD_RUNS` is set), which is the key by which a context
    /// out of time is in its core's tree of deadlines; and the number
    /// that orders it among deadlines that are alike. While no period
    /// runs, the count at which the last one ended, before which the
    /// next does not start (0 where there was none).
    pub(crate) const UNTIL: u64 = 3;
    pub(crate) const UNTIL_NUMBER: u64 = 4;
    /// As a thread's word of the same name, with the same fields:
    /// whether it is in a core's tree of deadlines (it is out of
    /// time), which core's, and the height. And whether it has a
    /// budget and a period at all, and whether a period runs.
    pub(crate) const TIMER: u64 = 5;
    pub(crate) const TIMED: Field = thread::TIMED;
    pub(crate) const SLICED: Field = flag(32);
    pub(crate) const PERIOD_RUNS: Field = flag(33);
    pub(crate) const TIMER_LEFT: u64 = 6;
    pub(crate) const TIMER_RIGHT: u64 = 7;
    pub(crate) const TIMER_UP: u64 = 8;
    /// The Reply object through which it reached the thread that has
    /// it, by header (0 when it is not lent), and through how many
    /// Reply objects it is lent (kernel spec §6.2).
    pub(crate) const LENT: u64 = 9;
    pub(crate) const DEPTH: u64 = 10;
    pub(crate) const THROUGH: Field = Field::new(0, 8);
    /// In the same word: the counts threads ran on it past the ends
    /// of its budgets that nobody owes (review finding C-B-14). The
    /// field is full after a hundred days of them, and stays so.
    pub(crate) const FORGIVEN: Field = Field::new(8, 56);
    /// The thread whose reserve it is, by header (0 for none), or the
    /// other of the pair of SchedContexts it is in: a reserve is in
    /// none (kernel spec §8.4). In the word `TIMER`: whether it is
    /// the first of that pair, and whether it rests while the other
    /// is current.
    pub(crate) const RESERVE: u64 = 11;
    pub(crate) const FIRST: Field = flag(34);
    pub(crate) const RESTS: Field = flag(35);
    /// How many turns of its level whoever has it has yet to give up
    /// (kernel spec §8.3 point 7).
    pub(crate) const TURNS_OWED: Field = Field::new(40, 8);
    /// How much more reserves may charge it for calls cut from it, in
    /// parts of its budget (`cut_unit`, kernel spec §6.2e).
    pub(crate) const CUT_LEFT: Field = Field::new(48, 16);
    /// The budget the period that runs counts by. `BUDGET` may have
    /// been changed since: a larger one counts from the next period
    /// on, a smaller one at once (review finding C-B-10).
    pub(crate) const WHOLE: u64 = 12;
    /// The level and the most that go to the thread it is given to:
    /// the fields are those of a thread's word of the same name. And
    /// how many times nothing was left of its budget: at a period of a
    /// microsecond the field lasts nine years, at 250 of them two
    /// thousand.
    pub(crate) const RANK: u64 = 13;
    pub(crate) const EMPTIED: Field = Field::new(16, 48);
    /// What threads ran on it past the end of its budget, as far as
    /// it has not come off a later one (review finding C-B-11), and
    /// what reserves ran for calls cut from it (kernel spec §6.2e).
    pub(crate) const OWES: u64 = 14;
    /// How many counts threads have run on it since it was made.
    pub(crate) const RAN: u64 = 15;
    /// A node of the tree is a thread or a SchedContext: the words
    /// are these many apart, in the same order.
    const _: () = assert!(
        thread::UNTIL_NUMBER - thread::UNTIL == UNTIL_NUMBER - UNTIL
            && thread::TIMER - thread::UNTIL == TIMER - UNTIL
            && thread::TIMER_LEFT - thread::UNTIL == TIMER_LEFT - UNTIL
            && thread::TIMER_RIGHT - thread::UNTIL == TIMER_RIGHT - UNTIL
            && thread::TIMER_UP - thread::UNTIL == TIMER_UP - UNTIL
    );
    const _: () = assert!(thread::MOST.end() <= 16);
    const _: () = assert!((RAN + 1) * 8 <= 1 << crate::kernel::SCHED_CONTEXT_BITS);
    const _: () = assert!(thread::LAST_CORE.end() <= 32);
}

/// An interrupt handler's body: the kernel's own slot, the slot of
/// its copy of the capability to its device and the slot of its copy
/// of the capability to its notification, as the first three slots of
/// a CNode would lie. The rest is spare.
pub(crate) mod handler {
    use super::SLOT_WORDS;
    /// The slots a handler has, the kernel's own included.
    pub(crate) const SLOTS: u32 = 3;
    /// The index of the slot that holds its device's capability.
    pub(crate) const DEVICE: u32 = 1;
    /// The index of the slot that holds its notification's.
    pub(crate) const NOTIFICATION: u32 = 2;
    /// The word after the slots: the counts the kernel has spent on
    /// this handler's interrupts while it held the lock. It only
    /// grows, and wraps.
    pub(crate) const SPENT: u64 = 3 * SLOT_WORDS;
    const _: () = assert!((SPENT + 1) * 8 <= 1 << crate::kernel::IRQ_HANDLER_BITS);
}

/// An endpoint's body: the kernel's own slot, as the first slot of a
/// CNode, and the two ends of its queue.
pub(crate) mod endpoint {
    use super::{flag, Field, SLOT_WORDS};
    /// The thread to be served first, by header, and whether the
    /// threads waiting are receivers (callers otherwise). Zero when
    /// none waits.
    pub(crate) const HEAD: u64 = 16;
    pub(crate) const RECEIVERS: Field = flag(52);
    /// The root of the tree the threads that wait are in.
    pub(crate) const ROOT: u64 = 17;
    /// How many threads ever joined it.
    pub(crate) const JOINED: u64 = 18;
    const _: () = assert!(HEAD == SLOT_WORDS);
    const _: () = assert!(JOINED < 1 << (crate::kernel::ENDPOINT_BITS - 3));
}

/// A core's block, in the memory boot is given for the cores: the
/// record of what the core's call has taken away, which the other
/// cores and the IOMMU answer (design decision C-D6). Nothing links to
/// a block, and a block names objects only by address and birth stamp.
pub(crate) mod core_block {
    use super::{flag, Field, ADDRESS};
    /// Word 0: the parties that have yet to answer, a bit for each
    /// core and the last for the IOMMU. Zero before the record is
    /// posted and once all have answered.
    pub(crate) const WAITING: u64 = 0;
    pub(crate) const IOMMU: Field = flag(63);
    /// Word 1: how many entries the record has, what the call returns
    /// when it is retired (0 while the call is still at work), and
    /// whether it names anything of a device.
    pub(crate) const STATE: u64 = 1;
    pub(crate) const ENTRIES: Field = Field::new(0, 8);
    pub(crate) const THEN: Field = Field::new(8, 2);
    pub(crate) const THEN_DONE: u64 = 1;
    pub(crate) const THEN_PREEMPTED: u64 = 2;
    pub(crate) const DEVICE: Field = flag(10);
    /// How many threads the record names (they follow the entries).
    pub(crate) const THREADS: Field = Field::new(11, 7);
    /// Word 2: which record this is, of all that were ever posted.
    pub(crate) const SERIAL: u64 = 2;
    /// Word 3, which is not part of the record and is never cleared:
    /// whether the core has started. Until it has, it does nothing:
    /// it has loaded no table of any cell and has nothing to forget.
    pub(crate) const STARTED: u64 = 3;
    /// Words 4 to 11, which are not part of the record and stay when
    /// it is retired: the thread the core runs, the address space it
    /// runs it in and the top table it loaded for that, and the thread
    /// whose floating-point registers are loaded on the core; each by
    /// header and birth stamp, 0 for none.
    pub(crate) const RUN_THREAD: u64 = 4;
    pub(crate) const RUN_SPACE: u64 = 6;
    pub(crate) const RUN_ROOT: u64 = 8;
    pub(crate) const REGISTERS: u64 = 10;
    /// Words 12 and 14, which stay as well: the levels at which the
    /// core has ready threads, a bit each, and whether the core has
    /// set its idle word: it runs nothing, found nothing it could run
    /// and is to be told when there is.
    pub(crate) const READY_LEVELS: u64 = 12;
    /// Word 13, which stays: of what was run past the budgets of the
    /// contexts on this core, the counts nobody owes (review finding
    /// C-B-14).
    pub(crate) const FORGIVEN: u64 = 13;
    pub(crate) const IDLE: u64 = 14;
    /// Word 15, which stays too: the vector the core's next interrupt
    /// handler is looked for from.
    pub(crate) const VECTOR_TURN: u64 = 15;
    /// The entries follow, each of this many words. After the room
    /// for entries come the threads the record names: for each, its
    /// header and its birth stamp.
    /// Words 16 to 18, which stay: the root of the core's tree of
    /// deadlines and the thread in it whose deadline is the earliest,
    /// by header (0 for none), and what the core's timer is set for:
    /// one more than the count, 0 for a timer that will not fire.
    pub(crate) const TIMER_ROOT: u64 = 16;
    pub(crate) const TIMER_FIRST: u64 = 17;
    pub(crate) const ARMED: u64 = 18;
    /// Words 19 to 23, which stay: the SchedContext with a budget
    /// that the core read when it took the thread it runs, by header
    /// and birth stamp (0 for a thread whose time has no end, and
    /// for no thread), the budget and the period it read there, and
    /// the count from which what the thread runs has yet to be taken
    /// from that budget.
    pub(crate) const COUNT_SCHED: u64 = 19;
    pub(crate) const COUNT_BUDGET: u64 = 21;
    pub(crate) const COUNT_PERIOD: u64 = 22;
    pub(crate) const SINCE: u64 = 23;
    /// How many SchedContexts have time without an end on this
    /// core: time that no clock takes back, so each of them can keep
    /// the core for good (kernel spec §8.2).
    pub(crate) const ENDLESS: u64 = 24;
    /// Of the counts since `SINCE`, those the kernel spent on
    /// interrupts: not the thread's, and not taken from its budget.
    pub(crate) const UNCOUNTED: u64 = 25;
    /// The earliest count the core has set its timer for since the
    /// timer last fired, plus one; zero for none. An interrupt of
    /// the timer that comes before it came early.
    pub(crate) const FLOOR: u64 = 26;
    /// How many interrupts of the timer came early: none, unless the
    /// timer counts at another rate than the kernel was told.
    pub(crate) const EARLY: u64 = 27;
    /// The counts the kernel has spent on interrupts on this core
    /// while it held the lock: the timer's, other cores' and every
    /// device's. It only grows, and wraps.
    pub(crate) const INTERRUPTS: u64 = 28;
    /// By how many counts the earliest of the early interrupts of
    /// the timer came before its count.
    pub(crate) const EARLY_BY: u64 = 29;
    /// The time at which `FLOOR` was set: what lay between the two
    /// is the wait an early interrupt is judged against.
    pub(crate) const FLOOR_SET: u64 = 30;
    /// By how many counts the earliest came early of those that
    /// came early by more than a 1024th of their wait: a timer at
    /// another rate is early in proportion to the wait, a
    /// hypervisor's by an amount.
    pub(crate) const EARLY_FAR: u64 = 31;
    /// By how many counts the latest was late of the waits and
    /// budgets this core's timer has ended: the time when the kernel
    /// ended it, less the count it was to end at (review finding
    /// C-T-6: a number, where a bound was only argued).
    pub(crate) const LATE_BY: u64 = 32;
    /// By how many counts the furthest ran past its budget of the
    /// contexts on this core: what a charge took less what was left
    /// (the lateness of a budget's end, where `LATE_BY` is a
    /// wait's and an out-of-time context's).
    pub(crate) const OVERRUN: u64 = 33;
    /// Whether a call on another core has asked for the registers
    /// this core has loaded of a thread it does not run: the core
    /// saves them when it next serves (review of the registers'
    /// calls: `Busy` is never for good).
    pub(crate) const ASKED: u64 = 34;
    /// Words 35 and 36, which stay: the SchedContext the thread the
    /// core runs was bound to when the core took it, by header and
    /// birth stamp, with a budget or without (0 for none).
    pub(crate) const RUN_SCHED: u64 = 35;
    /// Words 37 and 38, which stay. While the core waits in a call for
    /// the other cores: one more than the count from which on the
    /// wait has yet to be counted; 0 while it waits for nobody. And
    /// of the counts since `SINCE`, those it waited, as far as they are
    /// counted (review findings C-SC-14 and C-SC-15).
    pub(crate) const WAITS_FROM: u64 = 37;
    pub(crate) const WAITED: u64 = 38;
    /// The SchedContext that owes what the core counts, if it counts
    /// on the reserve of a server that goes on with a call cut from it:
    /// the thread's `CUT_FOR` as the core last counted.
    pub(crate) const COUNT_CUT: u64 = 39;
    /// Words 39 to 166, which stay: for each level the first and the
    /// last thread of the core's queue of ready threads of that
    /// level, by header (0 for none).
    pub(crate) const READY_ENDS: u64 = 41;
    pub(crate) const FIRST_ENTRY: u64 = 169;
    pub(crate) const NAME_WORDS: u64 = 2;
    /// After the names, and no part of the record: for each of the
    /// core's vectors for interrupt handlers the handler that
    /// interrupts arriving there are for, by header and birth stamp, 0
    /// for none.
    pub(crate) const VECTOR_WORDS: u64 = 2;
    pub(crate) const ENTRY_WORDS: u64 = 6;
    /// An entry's word 0: the header of the object it holds (a frame,
    /// or for a frame of device memory its device untyped object; a
    /// page table; an address space or DMA domain), what the entry is,
    /// and for a mapping how the frame was mapped.
    pub(crate) const OBJECT: u64 = 0;
    pub(crate) const WHAT: Field = Field::new(52, 2);
    /// An interrupt handler that was unbound: its word 4 says from
    /// what, as the handler's own header said it.
    pub(crate) const HANDLER: u64 = 0;
    pub(crate) const MAPPING: u64 = 1;
    pub(crate) const TABLE: u64 = 2;
    pub(crate) const SPACE: u64 = 3;
    pub(crate) const ACCESS: Field = Field::new(54, 2);
    /// The mapping, or the space, is a device's.
    pub(crate) const DMA: Field = flag(56);
    /// The mapping was live when it was removed: its address is known.
    pub(crate) const PLACED: Field = flag(57);
    /// This entry is the one that counts the record's hold on the
    /// object: a record holds an object once, however often it names it.
    pub(crate) const HOLDS: Field = flag(58);
    /// Word 1: the object's birth stamp.
    pub(crate) const BORN: u64 = 1;
    /// A mapping's words 2 to 5: the address space or DMA domain with
    /// the frame's size as a power of two, that object's birth stamp,
    /// the address, and for a frame of device memory where in its
    /// untyped object it is (the capability's word). A table's words 2
    /// to 4, if a walk still reached it: the space, how many addresses
    /// went through it as a power of two (48 for a top table), the
    /// space's birth stamp and the first of them; else nought.
    pub(crate) const IN_SPACE: u64 = 2;
    pub(crate) const SIZE_BITS: Field = Field::new(52, 6);
    pub(crate) const IN_SPACE_BORN: u64 = 3;
    pub(crate) const VADDR: u64 = 4;
    pub(crate) const DEVICE_PLACE: u64 = 5;
    const _: () = assert!(ADDRESS.end() <= 52 && HOLDS.end() <= 64 && SIZE_BITS.end() <= 64);
    const _: () = assert!(DEVICE_PLACE < ENTRY_WORDS && SERIAL < STARTED && STARTED < RUN_THREAD);
    const _: () = assert!(
        REGISTERS + 2 == READY_LEVELS
            && READY_LEVELS < FORGIVEN
            && FORGIVEN < IDLE
            && IDLE < VECTOR_TURN
            && THREADS.end() <= 64
    );
    const _: () = assert!(VECTOR_TURN < TIMER_ROOT && ARMED < COUNT_SCHED);
    const _: () = assert!(COUNT_SCHED + 2 == COUNT_BUDGET && SINCE < ENDLESS);
    const _: () = assert!(ENDLESS < UNCOUNTED && UNCOUNTED < FLOOR && EARLY < INTERRUPTS);
    const _: () = assert!(
        INTERRUPTS < EARLY_BY
            && EARLY_BY < FLOOR_SET
            && EARLY_FAR < LATE_BY
            && LATE_BY < OVERRUN
            && OVERRUN < ASKED
            && ASKED < RUN_SCHED
            && RUN_SCHED + 2 == WAITS_FROM
            && WAITS_FROM + 1 == WAITED
            && WAITED + 1 == COUNT_CUT
            && COUNT_CUT + 2 == READY_ENDS
            && crate::rank::MOST_LEVEL == 63
            && READY_ENDS + 2 * 64 == FIRST_ENTRY
    );
    // Two names for each other core fit the count.
    const _: () = assert!(super::MAX_CORES <= 64);
    const _: () = assert!(IOMMU.end() == 64 && super::MAX_CORES == 63);
}

/// A Reply object's body.
/// The body of an address space: zero until its page of trap stubs is
/// registered, and never changed after.
pub(crate) mod space {
    use super::{flag, Field};
    /// Word 0: whether a page is registered, whether a trap from
    /// elsewhere goes to an entry in it, the page's number (its address
    /// without the twelve low bits) and the entry's offset in the page.
    pub(crate) const TRAP: u64 = 0;
    pub(crate) const SET: Field = flag(0);
    pub(crate) const DISPATCH: Field = flag(1);
    pub(crate) const PAGE: Field = Field::new(12, 36);
    pub(crate) const OFFSET: Field = Field::new(48, 12);
    /// Words 1 and 2: the header of the frame that is the page, and
    /// that frame's birth stamp.
    pub(crate) const FRAME: u64 = 1;
    pub(crate) const FRAME_BORN: u64 = 2;
    /// Word 3: the space's number (`numbers.rs`).
    pub(crate) const NUMBER: u64 = 3;
    const _: () = assert!(PAGE.end() == crate::pte::LEVELS_BITS && OFFSET.end() <= 64);
}

pub(crate) mod notification {
    /// The bits signalled and not yet taken.
    pub(crate) const SIGNALLED: u64 = 0;
    /// The one thread waiting there, by header.
    pub(crate) const HOLDS: u64 = 1;
}

pub(crate) mod reply {
    /// The thread it holds, by header: a receiver waiting with it, or
    /// a caller to be answered.
    pub(crate) const HOLDS: u64 = 0;
    /// The SchedContext lent through it, by header, and the Reply
    /// object that SchedContext named before (0 for none): the chain
    /// of passive servers is a stack through these (kernel spec
    /// §6.2).
    pub(crate) const LENT: u64 = 1;
    pub(crate) const OUTER: u64 = 2;
    /// How many callers it has come to hold, and how many of them
    /// were answered (kernel spec §6.2c).
    pub(crate) const MET: u64 = 3;
    pub(crate) const ANSWERED: u64 = 4;
    /// While it holds a caller: the thread that took that caller in
    /// its receive, by header and birth stamp (0 for none). The
    /// thread may be gone before the caller is: the link is looked up
    /// by its stamp and never followed blindly (kernel spec §6.2d).
    pub(crate) const TAKER: u64 = 5;
    pub(crate) const TAKER_BORN: u64 = 6;
    const _: () = assert!((TAKER_BORN + 1) * 8 <= 1 << crate::kernel::REPLY_BITS);
}

#[cfg(test)]
mod tests {
    use super::Field;

    #[test]
    fn a_field_never_cuts_a_value_and_never_touches_its_neighbours() {
        let f = Field::new(52, 6);
        let word = 0xffff_ffff_ffff_ffff;
        assert_eq!(f.get(word), 63);
        assert_eq!(f.set(word, 64), None);
        let w = f.set(word, 5).unwrap_or(0);
        assert_eq!(f.get(w), 5);
        assert_eq!(w | (63 << 52), word);
        let whole = Field::new(0, 64);
        assert_eq!(whole.set(7, u64::MAX), Some(u64::MAX));
        assert_eq!(whole.get(9), 9);
        let top = Field::new(63, 1);
        assert_eq!(top.set(0, 1), Some(1 << 63));
        assert_eq!(top.set(0, 2), None);
    }
}
