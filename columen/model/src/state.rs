//! Types and storage of the model.

/// Size of a CNode object, as a power of two of abstract memory units.
pub const CNODE_BITS: u8 = 6;
/// Size of an Endpoint object, as a power of two.
pub const ENDPOINT_BITS: u8 = 4;
/// Size of a Notification object, as a power of two.
pub const NOTIFICATION_BITS: u8 = 4;
/// Size of a Frame object, as a power of two.
pub const FRAME_BITS: u8 = 12;
/// Smallest untyped object that can be made by `retype`.
pub const MIN_UNTYPED_BITS: u8 = 4;
/// Largest untyped object the model represents.
pub const MAX_UNTYPED_BITS: u8 = 40;
/// Most objects one `retype` may create.
pub const MAX_RETYPE: usize = 8;

/// Index of an object in the model's object table.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ObjId(pub u16);

/// A capability slot: a CNode and an index into it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SlotRef {
    /// The CNode object that holds the slot.
    pub cnode: ObjId,
    /// Index of the slot inside that CNode.
    pub index: u16,
}

/// Kinds of object in this model.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// A range of memory objects can be made from.
    Untyped,
    /// A table of capability slots.
    CNode,
    /// A rendezvous point for messages (a leaf here).
    Endpoint,
    /// A word of event bits (a leaf here).
    Notification,
    /// A page of memory (a leaf here).
    Frame,
}

impl Kind {
    /// Size of a fixed-size object, or `None` for `Untyped`, whose size is
    /// chosen at `retype`.
    pub const fn fixed_bits(self) -> Option<u8> {
        match self {
            Kind::Untyped => None,
            Kind::CNode => Some(CNODE_BITS),
            Kind::Endpoint => Some(ENDPOINT_BITS),
            Kind::Notification => Some(NOTIFICATION_BITS),
            Kind::Frame => Some(FRAME_BITS),
        }
    }

    /// Whether capabilities to this kind may carry a badge.
    pub const fn badgeable(self) -> bool {
        matches!(self, Kind::Endpoint | Kind::Notification)
    }
}

/// A set of rights. Copies can only remove rights.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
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
    /// Every right.
    pub const ALL: Rights = Rights(7);

    /// Rights from raw bits; bits outside [`Rights::ALL`] are dropped.
    pub const fn from_bits(bits: u8) -> Rights {
        Rights(bits & Rights::ALL.0)
    }
    /// The raw bits.
    pub const fn bits(self) -> u8 {
        self.0
    }
    /// The rights present in both sets.
    pub const fn intersect(self, other: Rights) -> Rights {
        Rights(self.0 & other.0)
    }
    /// The rights present in either set.
    pub const fn union(self, other: Rights) -> Rights {
        Rights(self.0 | other.0)
    }
    /// Whether every right in `self` is also in `other`.
    pub const fn subset_of(self, other: Rights) -> bool {
        self.0 & !other.0 == 0
    }
    /// Whether every right in `other` is in `self`.
    pub const fn contains(self, other: Rights) -> bool {
        other.subset_of(self)
    }
}

/// A capability: which object, what may be done with it, and its badge.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cap {
    /// The object named.
    pub obj: ObjId,
    /// The object's kind, repeated here as the kernel's capability does.
    pub kind: Kind,
    /// What the holder may do.
    pub rights: Rights,
    /// 0 for an unbadged capability; set once by `mint`.
    pub badge: u64,
}

/// Why an operation was refused. A refused operation changes nothing except
/// that pending destruction may have advanced.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// The slot reference does not name a slot of a live CNode.
    InvalidSlot,
    /// The source slot holds no capability.
    EmptySlot,
    /// The destination slot already holds a capability.
    OccupiedSlot,
    /// The capability is of the wrong kind for the operation.
    WrongKind,
    /// The capability lacks a right the operation needs.
    NoRights,
    /// The untyped object has too little room left.
    NoMemory,
    /// The model's object table is full (a limit of the model, not the kernel).
    NoObjects,
    /// A size, count or badge argument is out of range.
    BadArgument,
    /// The capability is already badged, or its kind cannot be badged.
    NotBadgeable,
    /// The source capability is being revoked.
    RevokeInProgress,
    /// The model found its own state inconsistent. Never returned when the
    /// invariants hold; the proofs exist to show this cannot be reached.
    Internal,
}

/// Outcome of an operation that did not fail.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Progress {
    /// The operation completed.
    Done,
    /// The step budget ran out. The state is consistent; call the same
    /// operation again to continue.
    Preempted,
}

/// Why an internal step sequence stopped early.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Halt {
    Preempted,
    Fault(Error),
}

impl From<Error> for Halt {
    fn from(e: Error) -> Halt {
        Halt::Fault(e)
    }
}

/// A count of steps an operation may still take.
pub(crate) struct Budget(u32);

impl Budget {
    pub(crate) fn new(steps: u32) -> Budget {
        Budget(steps)
    }
    /// Spend one step, or stop if none is left.
    pub(crate) fn tick(&mut self) -> Result<(), Halt> {
        match self.0.checked_sub(1) {
            Some(left) => {
                self.0 = left;
                Ok(())
            }
            None => Err(Halt::Preempted),
        }
    }
}

/// One entry of the object table.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Obj {
    /// `None` when the entry is free.
    pub(crate) kind: Option<Kind>,
    /// Start of the object's memory.
    pub(crate) base: u64,
    /// Size of the object's memory, as a power of two.
    pub(crate) bits: u8,
    /// The untyped object this one was made from; `None` for boot objects.
    pub(crate) parent: Option<ObjId>,
    /// Number of capability slots that name this object.
    pub(crate) caps: u32,
    /// Untyped only: live objects made from it.
    pub(crate) children: u32,
    /// Untyped only: bytes handed out, measured from `base`.
    pub(crate) watermark: u64,
    /// CNode only: next slot to clear while the CNode is being destroyed.
    pub(crate) scan: u16,
    /// Whether the object is in the destruction queue.
    pub(crate) dying: bool,
}

impl Obj {
    pub(crate) const FREE: Obj = Obj {
        kind: None,
        base: 0,
        bits: 0,
        parent: None,
        caps: 0,
        children: 0,
        watermark: 0,
        scan: 0,
        dying: false,
    };
}

/// One capability slot with its links in the derivation tree.
///
/// `prev` is the previous sibling, or the parent when `prev_is_parent` is
/// set (the slot is then its parent's first child). A slot with no `prev`
/// has no parent. No slot stores its parent otherwise, so moving a slot or
/// splicing its children touches a constant number of slots.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Slot {
    pub(crate) cap: Option<Cap>,
    pub(crate) first_child: Option<SlotRef>,
    pub(crate) next: Option<SlotRef>,
    pub(crate) prev: Option<SlotRef>,
    pub(crate) prev_is_parent: bool,
    /// A revoke of this slot has started and not finished.
    pub(crate) revoking: bool,
}

impl Slot {
    pub(crate) const EMPTY: Slot = Slot {
        cap: None,
        first_child: None,
        next: None,
        prev: None,
        prev_is_parent: false,
        revoking: false,
    };
}

/// The whole capability space: `OBJS` object-table entries, each of which
/// has room for a CNode of `CN` slots.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct State<const OBJS: usize, const CN: usize> {
    pub(crate) objs: [Obj; OBJS],
    pub(crate) slots: [[Slot; CN]; OBJS],
    /// Objects whose last capability is gone, most recent last.
    pub(crate) dying: [ObjId; OBJS],
    pub(crate) dying_len: usize,
}

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// The root CNode made at boot. It holds a capability to itself in
    /// [`State::ROOT_CNODE_SLOT`] and the boot untyped in
    /// [`State::BOOT_UNTYPED_SLOT`].
    pub const ROOT_CNODE: ObjId = ObjId(0);
    /// The untyped object made at boot.
    pub const BOOT_UNTYPED: ObjId = ObjId(1);
    /// Where the root CNode's capability to itself lives.
    pub const ROOT_CNODE_SLOT: SlotRef = SlotRef {
        cnode: ObjId(0),
        index: 0,
    };
    /// Where the boot untyped capability lives.
    pub const BOOT_UNTYPED_SLOT: SlotRef = SlotRef {
        cnode: ObjId(0),
        index: 1,
    };

    /// The state after boot: a root CNode and one untyped object of
    /// `2^untyped_bits` units.
    ///
    /// # Errors
    /// `BadArgument` if the table sizes or `untyped_bits` are out of range.
    pub fn boot(untyped_bits: u8) -> Result<Self, Error> {
        if OBJS < 2
            || CN < 2
            || OBJS > usize::from(u16::MAX)
            || CN > usize::from(u16::MAX)
            || !(MIN_UNTYPED_BITS..=MAX_UNTYPED_BITS).contains(&untyped_bits)
        {
            return Err(Error::BadArgument);
        }
        let mut s = State {
            objs: [Obj::FREE; OBJS],
            slots: [[Slot::EMPTY; CN]; OBJS],
            dying: [ObjId(0); OBJS],
            dying_len: 0,
        };
        *s.obj_mut(Self::ROOT_CNODE)? = Obj {
            kind: Some(Kind::CNode),
            base: 0,
            bits: CNODE_BITS,
            caps: 1,
            ..Obj::FREE
        };
        *s.obj_mut(Self::BOOT_UNTYPED)? = Obj {
            kind: Some(Kind::Untyped),
            // Placed far from the root CNode so the two never overlap.
            base: 1u64 << 48,
            bits: untyped_bits,
            caps: 1,
            ..Obj::FREE
        };
        s.slot_mut(Self::ROOT_CNODE_SLOT)?.cap = Some(Cap {
            obj: Self::ROOT_CNODE,
            kind: Kind::CNode,
            rights: Rights::ALL,
            badge: 0,
        });
        s.slot_mut(Self::BOOT_UNTYPED_SLOT)?.cap = Some(Cap {
            obj: Self::BOOT_UNTYPED,
            kind: Kind::Untyped,
            rights: Rights::ALL,
            badge: 0,
        });
        Ok(s)
    }

    pub(crate) fn obj(&self, id: ObjId) -> Result<&Obj, Error> {
        self.objs.get(usize::from(id.0)).ok_or(Error::Internal)
    }

    pub(crate) fn obj_mut(&mut self, id: ObjId) -> Result<&mut Obj, Error> {
        self.objs.get_mut(usize::from(id.0)).ok_or(Error::Internal)
    }

    pub(crate) fn slot(&self, r: SlotRef) -> Result<&Slot, Error> {
        self.slots
            .get(usize::from(r.cnode.0))
            .and_then(|row| row.get(usize::from(r.index)))
            .ok_or(Error::Internal)
    }

    pub(crate) fn slot_mut(&mut self, r: SlotRef) -> Result<&mut Slot, Error> {
        self.slots
            .get_mut(usize::from(r.cnode.0))
            .and_then(|row| row.get_mut(usize::from(r.index)))
            .ok_or(Error::Internal)
    }

    /// Check that `r` names a slot a caller could reach: inside a CNode that
    /// is alive and not being destroyed.
    pub(crate) fn validate(&self, r: SlotRef) -> Result<(), Error> {
        let o = self
            .objs
            .get(usize::from(r.cnode.0))
            .ok_or(Error::InvalidSlot)?;
        if o.kind != Some(Kind::CNode) || o.dying || usize::from(r.index) >= CN {
            return Err(Error::InvalidSlot);
        }
        Ok(())
    }

    /// The capability in a slot, if any.
    ///
    /// # Errors
    /// `InvalidSlot` if `r` does not name a slot of a live CNode.
    pub fn cap(&self, r: SlotRef) -> Result<Option<Cap>, Error> {
        self.validate(r)?;
        Ok(self.slot(r)?.cap)
    }

    /// The kind of a live object, or `None` if the table entry is free or
    /// out of range.
    pub fn object_kind(&self, id: ObjId) -> Option<Kind> {
        self.objs.get(usize::from(id.0)).and_then(|o| o.kind)
    }

    /// Whether no destruction is pending. Every operation that returns
    /// [`Progress::Done`] leaves the state quiescent.
    pub fn is_quiescent(&self) -> bool {
        self.dying_len == 0
    }

    /// Whether the slot holds a capability whose revoke has started and not
    /// finished.
    ///
    /// # Errors
    /// `InvalidSlot` if `r` does not name a slot of a live CNode.
    pub fn is_revoking(&self, r: SlotRef) -> Result<bool, Error> {
        self.validate(r)?;
        Ok(self.slot(r)?.revoking)
    }

    /// Whether the slot holds a capability that has at least one child in
    /// the derivation tree.
    ///
    /// # Errors
    /// `InvalidSlot` if `r` does not name a slot of a live CNode.
    pub fn has_children(&self, r: SlotRef) -> Result<bool, Error> {
        self.validate(r)?;
        Ok(self.slot(r)?.first_child.is_some())
    }
}
