//! Handles: the only way the kernel reaches an object's header or a
//! capability slot.
//!
//! A handle is an address that has been checked. It is made in three
//! ways and no other: when `Retype` or boot writes a new header
//! ([`Header::create`]); by following a link the kernel itself stored
//! ([`Header::from_link`], [`SlotAt::from_link`]); and by an index into a
//! CNode whose header is already a handle ([`SlotAt::in_cnode`]). No
//! handle comes from a number a user supplied.
//!
//! Following a link verifies what is there: each header and each
//! occupied slot carries a self-check word, a keyed hash (SipHash-1-3,
//! key drawn at boot) of its own address, its birth stamp and, for a
//! header, the words that never change after it is made: where the body
//! is, its size, the kind, the parent, and whether it is device memory.
//! A link that leads anywhere else (a frame's contents, freed memory,
//! the middle of a slot), or to a header whose fixed words were
//! overwritten, fails the check and the kernel stops with a [`Fault`],
//! in every build (design review, question 4).
//!
//! Two kinds of link (review finding C-K3). One the kernel's invariants
//! say must hold: a tree link, a capability's object. Those are followed
//! with `from_link`, and a failure is a [`Fault`]. The other may
//! rightly lead nowhere any more: a thread's note of the slot it is
//! revoking, a queued call's root CNode, a record's table. Those carry
//! the birth stamp they were made for and are followed with `lookup`,
//! which answers `None` when the slot is empty or something else has
//! been born at that address since.

use crate::check::Keys;
use crate::kernel::PAGE_BITS;
use crate::layout::{
    handler, header, slot, thread, Field, ADDRESS, HEADER_WORDS, SLOT_BITS, SLOT_WORDS,
};
use crate::mem::{within, Fault, Mem, Phys};
use columen_abi::{Access, ObjectType, Rights, MAX_FRAME_BITS};

#[inline]
fn word<M: Mem>(m: &M, base: Phys, n: u64) -> Result<u64, Fault> {
    m.load(base.word(n).ok_or(Fault::BadAddress(base.raw()))?)
}

#[inline]
fn set_word<M: Mem>(m: &mut M, base: Phys, n: u64, value: u64) -> Result<(), Fault> {
    m.store(base.word(n).ok_or(Fault::BadAddress(base.raw()))?, value)
}

/// The header of an object.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Header(Phys);

/// What `Retype` or boot knows of an object it is making.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct NewHeader {
    /// The kind.
    pub kind: ObjectType,
    /// Where the body is. For an object with no body, the header itself.
    pub body: Phys,
    /// The body's size as a power of two.
    pub bits: u8,
    /// The untyped object it is made from; `None` for what boot makes.
    pub parent: Option<Header>,
    /// The birth stamp, from the kernel's clock.
    pub born: u64,
    /// Whether it is device memory.
    pub device: bool,
    /// Whether the body was zeroed.
    pub zeroed: bool,
}

impl Header {
    /// Write a new header at `at` and return its handle. The caller has
    /// taken the 64 bytes from an untyped object's header range (or from
    /// boot's static memory); nothing else may be there.
    ///
    /// # Errors
    /// `BadAddress` if `at` is not aligned to a header or a field does
    /// not fit; `NoMemory` from the memory.
    pub(crate) fn create<M: Mem>(
        m: &mut M,
        keys: Keys,
        at: Phys,
        new: NewHeader,
    ) -> Result<Header, Fault> {
        let bad = Fault::BadAddress(at.raw());
        if !at.aligned(u32::from(columen_abi::OBJECT_HEADER_BITS)) {
            return Err(bad);
        }
        let w0 = ADDRESS
            .set(0, new.body.raw())
            .and_then(|w| header::BODY_BITS.set(w, u64::from(new.bits)))
            .and_then(|w| header::KIND.set(w, u64::from(new.kind.raw())))
            .ok_or(bad)?;
        let w1 = ADDRESS
            .set(0, new.parent.map_or(0, |p| p.0.raw()))
            .and_then(|w| header::DEVICE.set(w, u64::from(new.device)))
            .and_then(|w| header::ZEROED.set(w, u64::from(new.zeroed)))
            .ok_or(bad)?;
        m.zero(at, HEADER_WORDS)?;
        set_word(m, at, header::BODY, w0)?;
        set_word(m, at, header::PARENT, w1)?;
        set_word(m, at, header::BORN, new.born)?;
        set_word(
            m,
            at,
            header::CHECK,
            Self::check(keys, at, new.born, w0, w1, false),
        )?;
        Ok(Header(at))
    }

    /// The self-check of a header: its address, its birth stamp, and of
    /// words 0 and 1 everything that is fixed when the header is made,
    /// and the sealed flag, which is set once and never cleared (`seal`
    /// writes the check again). The flags of a destruction are left out.
    ///
    /// A frame the kernel publishes has that in its check as well (in
    /// a bit of the fixed word that nothing of word 1 takes), so a
    /// header that lost or gained the mark no longer verifies.
    fn check(keys: Keys, at: Phys, born: u64, w0: u64, w1: u64, published: bool) -> u64 {
        let fixed = ADDRESS.get(w1)
            | header::DEVICE.set(0, header::DEVICE.get(w1)).unwrap_or(0)
            | header::ZEROED.set(0, header::ZEROED.get(w1)).unwrap_or(0)
            | header::SEALED.set(0, header::SEALED.get(w1)).unwrap_or(0)
            | header::PUBLISHED.set(0, u64::from(published)).unwrap_or(0);
        keys.check([at.raw(), born, w0, fixed])
    }

    /// Whether the header at `at`, whose first word is `w0`, is
    /// marked as a frame the kernel publishes.
    fn marked<M: Mem>(m: &M, at: Phys, w0: u64) -> Result<bool, Fault> {
        if header::KIND.get(w0) != u64::from(ObjectType::Frame.raw()) {
            return Ok(false);
        }
        Ok(header::PUBLISHED.get(word(m, at, header::EXECUTORS_WORD)?) != 0)
    }

    /// Mark a frame made at boot as one the kernel publishes: for
    /// good, like a seal, and with the check written again.
    ///
    /// # Errors
    /// `NotAnObject` if the header does not verify as it stands or is
    /// no frame; `Corrupt` if the word cannot hold the mark;
    /// `NoMemory` from the memory.
    pub(crate) fn publish<M: Mem>(self, m: &mut M, keys: Keys) -> Result<(), Fault> {
        if !Self::verified(m, keys, self.0)? || self.kind(m)? != ObjectType::Frame {
            return Err(Fault::NotAnObject(self.0));
        }
        let executors = header::PUBLISHED
            .set(word(m, self.0, header::EXECUTORS_WORD)?, 1)
            .ok_or(Fault::Corrupt(self.0))?;
        let born = word(m, self.0, header::BORN)?;
        let w0 = word(m, self.0, header::BODY)?;
        let w1 = word(m, self.0, header::PARENT)?;
        // The check first, as where a frame is sealed.
        set_word(
            m,
            self.0,
            header::CHECK,
            Self::check(keys, self.0, born, w0, w1, true),
        )?;
        set_word(m, self.0, header::EXECUTORS_WORD, executors)
    }

    /// Whether the object is a frame the kernel publishes.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn is_published<M: Mem>(self, m: &M) -> Result<bool, Fault> {
        Self::marked(m, self.0, word(m, self.0, header::BODY)?)
    }

    fn verified<M: Mem>(m: &M, keys: Keys, at: Phys) -> Result<bool, Fault> {
        let born = word(m, at, header::BORN)?;
        let w0 = word(m, at, header::BODY)?;
        let w1 = word(m, at, header::PARENT)?;
        let published = Self::marked(m, at, w0)?;
        Ok(word(m, at, header::CHECK)? == Self::check(keys, at, born, w0, w1, published))
    }

    /// Write the check that goes with the words as they are now.
    #[cfg(feature = "test-memory")]
    pub(crate) fn recheck<M: Mem>(m: &mut M, keys: Keys, at: Phys) -> Result<(), Fault> {
        let w0 = word(m, at, header::BODY)?;
        let (w1, born) = (word(m, at, header::PARENT)?, word(m, at, header::BORN)?);
        let published = Self::marked(m, at, w0)?;
        let check = Self::check(keys, at, born, w0, w1, published);
        set_word(m, at, header::CHECK, check)
    }

    fn aligned(raw: u64) -> Result<Phys, Fault> {
        Phys::new(raw)
            .filter(|at| at.aligned(u32::from(columen_abi::OBJECT_HEADER_BITS)))
            .ok_or(Fault::BadAddress(raw))
    }

    /// The header that a link which may dangle leads to: the one born
    /// at `born`, or `None` if nothing is there any more or something
    /// else has been made at the address since.
    ///
    /// # Errors
    /// `BadAddress` if `raw` is not an aligned address: the kernel never
    /// stores such a link, dangling or not. `NoMemory` from the memory.
    pub(crate) fn lookup<M: Mem>(
        m: &M,
        keys: Keys,
        raw: u64,
        born: u64,
    ) -> Result<Option<Header>, Fault> {
        let at = Self::aligned(raw)?;
        Ok(
            (word(m, at, header::BORN)? == born && Self::verified(m, keys, at)?)
                .then_some(Header(at)),
        )
    }

    /// The header at `at`, if one is there.
    ///
    /// # Errors
    /// `BadAddress` if `at` is not an aligned address; `NoMemory`.
    pub(crate) fn find<M: Mem>(m: &M, keys: Keys, at: Phys) -> Result<Option<Header>, Fault> {
        let at = Self::aligned(at.raw())?;
        Ok(Self::verified(m, keys, at)?.then_some(Header(at)))
    }

    /// The header a stored link leads to, verified.
    ///
    /// # Errors
    /// `BadAddress` if `raw` is not an aligned address, `NotAnObject` if
    /// what is there does not carry the self-check of a header at that
    /// address, `NoMemory` from the memory.
    pub(crate) fn from_link<M: Mem>(m: &M, keys: Keys, raw: u64) -> Result<Header, Fault> {
        let at = Self::aligned(raw)?;
        if !Self::verified(m, keys, at)? {
            return Err(Fault::NotAnObject(at));
        }
        Ok(Header(at))
    }

    /// The header at `at` if one that verifies is there: for a place
    /// the kernel keeps beside the links, where a header that was
    /// wiped is an answer and not a fault.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub(crate) fn found<M: Mem>(m: &M, keys: Keys, at: Phys) -> Result<Option<Header>, Fault> {
        Ok(Self::verified(m, keys, at)?.then_some(Header(at)))
    }

    /// Where the header is.
    #[must_use]
    pub const fn at(self) -> Phys {
        self.0
    }

    /// Wipe the header, so that no link to it verifies again.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub(crate) fn destroy<M: Mem>(self, m: &mut M) -> Result<(), Fault> {
        m.zero(self.0, HEADER_WORDS)
    }

    /// The kind of object.
    ///
    /// # Errors
    /// `Corrupt` if the field names no kind; `NoMemory` from the memory.
    pub fn kind<M: Mem>(self, m: &M) -> Result<ObjectType, Fault> {
        let raw = header::KIND.get(word(m, self.0, header::BODY)?);
        u8::try_from(raw)
            .ok()
            .and_then(ObjectType::from_raw)
            .ok_or(Fault::Corrupt(self.0))
    }

    /// Where the body is.
    ///
    /// # Errors
    /// `Corrupt` if the field is no address; `NoMemory` from the memory.
    pub fn body<M: Mem>(self, m: &M) -> Result<Phys, Fault> {
        Phys::new(ADDRESS.get(word(m, self.0, header::BODY)?)).ok_or(Fault::Corrupt(self.0))
    }

    /// The body's size as a power of two.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn bits<M: Mem>(self, m: &M) -> Result<u8, Fault> {
        u8::try_from(header::BODY_BITS.get(word(m, self.0, header::BODY)?))
            .map_err(|_| Fault::Corrupt(self.0))
    }

    /// The birth stamp.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn born<M: Mem>(self, m: &M) -> Result<u64, Fault> {
        word(m, self.0, header::BORN)
    }

    /// The untyped object this one was made from, verified; `None` for
    /// what boot made.
    ///
    /// # Errors
    /// `BadAddress`, `NotAnObject` or `NoMemory` if the link does not lead to a header.
    pub fn parent<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        match ADDRESS.get(word(m, self.0, header::PARENT)?) {
            0 => Ok(None),
            raw => Header::from_link(m, keys, raw).map(Some),
        }
    }

    /// Whether the object is device memory.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn is_device<M: Mem>(self, m: &M) -> Result<bool, Fault> {
        Ok(header::DEVICE.get(word(m, self.0, header::PARENT)?) != 0)
    }

    /// Whether the body was zeroed when the object was made.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn is_zeroed<M: Mem>(self, m: &M) -> Result<bool, Fault> {
        Ok(header::ZEROED.get(word(m, self.0, header::PARENT)?) != 0)
    }

    /// Whether the frame is sealed.
    ///
    /// # Errors
    /// `Corrupt` for any kind but a frame: only a frame is ever sealed,
    /// and a caller that asks it of the untyped object a device
    /// frame's capability names has taken that for a frame.
    /// `NoMemory` from the memory.
    pub fn is_sealed<M: Mem>(self, m: &M) -> Result<bool, Fault> {
        if self.kind(m)? != ObjectType::Frame {
            return Err(Fault::Corrupt(self.0));
        }
        Ok(header::SEALED.get(word(m, self.0, header::PARENT)?) != 0)
    }

    /// Seal the object, for good. The check word is written again with
    /// the flag in it, so that a header whose flag was cleared by
    /// anything else no longer verifies. The caller holds the lock.
    ///
    /// # Errors
    /// `NotAnObject` if the header does not verify as it stands;
    /// `Corrupt` if the word cannot hold the flag; `NoMemory` from the
    /// memory.
    pub(crate) fn seal<M: Mem>(self, m: &mut M, keys: Keys) -> Result<(), Fault> {
        if !Self::verified(m, keys, self.0)? {
            return Err(Fault::NotAnObject(self.0));
        }
        let w1 = header::SEALED
            .set(word(m, self.0, header::PARENT)?, 1)
            .ok_or(Fault::Corrupt(self.0))?;
        let born = word(m, self.0, header::BORN)?;
        let w0 = word(m, self.0, header::BODY)?;
        // The check first: between the two stores the header fails to
        // verify, which is the safe way to be caught half done.
        set_word(
            m,
            self.0,
            header::CHECK,
            Self::check(keys, self.0, born, w0, w1, Self::marked(m, self.0, w0)?),
        )?;
        set_word(m, self.0, header::PARENT, w1)
    }

    /// How many capabilities name the object.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn caps<M: Mem>(self, m: &M) -> Result<u32, Fault> {
        u32::try_from(header::CAPS.get(word(m, self.0, header::COUNTS)?))
            .map_err(|_| Fault::Corrupt(self.0))
    }

    /// Set the number of capabilities that name the object.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub(crate) fn set_caps<M: Mem>(self, m: &mut M, caps: u32) -> Result<(), Fault> {
        let w = word(m, self.0, header::COUNTS)?;
        let w = header::CAPS
            .set(w, u64::from(caps))
            .ok_or(Fault::Corrupt(self.0))?;
        set_word(m, self.0, header::COUNTS, w)
    }
}

/// What a slot's first word says: the capability.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CapWord {
    /// The object's header.
    pub object: Header,
    /// The kind, as the capability records it.
    pub kind: ObjectType,
    /// The rights.
    pub rights: Rights,
    /// Whether this is what is left of the last capability to an object
    /// being destroyed.
    pub zombie: bool,
    /// Whether a revoke is in progress here.
    pub revoking: bool,
    /// For a capability to a frame of device memory, which part of the
    /// device untyped object the frame is. `object` is then that
    /// untyped object: such a frame has no header (the kernel keeps
    /// nothing of its own in a device's memory). `None` for every other
    /// capability.
    pub device: Option<DevicePlace>,
}

/// Which part of a device untyped object a frame of device memory is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DevicePlace {
    /// The offset of the frame's first byte from the object's.
    pub offset: u64,
    /// The frame's size as a power of two.
    pub bits: u8,
}

/// A capability slot.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct SlotAt(Phys);

impl SlotAt {
    /// The slot with index `index` of the CNode whose header is `cnode`:
    /// `None` if the index is 0 (the kernel's own slot, kernel spec
    /// §3.3) or beyond the CNode. The index is a user's number; the
    /// address it gives lies inside the CNode's body by this check.
    ///
    /// # Errors
    /// `Corrupt` if `cnode` is not a CNode's header or its fields make
    /// no sense; `NoMemory` from the memory.
    pub fn in_cnode<M: Mem>(m: &M, cnode: Header, index: u32) -> Result<Option<SlotAt>, Fault> {
        // The one way from a user's index to a slot: a CNode and
        // nothing else, whatever the caller checked before.
        if cnode.kind(m)? != ObjectType::CNode {
            return Err(Fault::Corrupt(cnode.at()));
        }
        Self::holding(m, cnode, index)
    }

    /// The slot with index `index` of an object that has slots, a CNode
    /// or a thread, for the kernel's own walks over them (a
    /// destruction): `None` for index 0 and beyond the object's slots.
    /// Never given a user's index.
    pub(crate) fn holding<M: Mem>(
        m: &M,
        holder: Header,
        index: u32,
    ) -> Result<Option<SlotAt>, Fault> {
        if index == columen_abi::PARK_INDEX {
            return Ok(None);
        }
        Self::any_in_cnode(m, holder, index)
    }

    /// The kernel's own slot of a CNode, index 0.
    ///
    /// # Errors
    /// As [`SlotAt::in_cnode`].
    pub(crate) fn park<M: Mem>(m: &M, cnode: Header) -> Result<SlotAt, Fault> {
        Self::any_in_cnode(m, cnode, columen_abi::PARK_INDEX)?.ok_or(Fault::Corrupt(cnode.at()))
    }

    fn any_in_cnode<M: Mem>(m: &M, cnode: Header, index: u32) -> Result<Option<SlotAt>, Fault> {
        let corrupt = Fault::Corrupt(cnode.at());
        let slots = match cnode.kind(m)? {
            ObjectType::CNode => cnode
                .bits(m)?
                .checked_sub(SLOT_BITS)
                .and_then(|bits| 1u64.checked_shl(u32::from(bits)))
                .ok_or(corrupt)?,
            // A thread's body begins like a CNode of six slots: the
            // kernel's own, its address space, its root CNode, its
            // message buffer, its fault endpoint, its bound
            // notification.
            ObjectType::Thread => u64::from(thread::SLOTS),
            // An endpoint's body begins with the kernel's own slot and
            // has no other.
            ObjectType::Endpoint => 1,
            // An interrupt handler's body begins like a thread's: the
            // kernel's own slot and its two.
            ObjectType::IrqHandler => u64::from(handler::SLOTS),
            _ => return Err(corrupt),
        };
        let Some(index) = within(u64::from(index), slots) else {
            return Ok(None);
        };
        let body = cnode.body(m)?;
        if !body.aligned(u32::from(SLOT_BITS)) {
            return Err(corrupt);
        }
        index
            .checked_mul(SLOT_WORDS)
            .and_then(|words| body.word(words))
            .map(|at| Some(SlotAt(at)))
            .ok_or(corrupt)
    }

    /// One of a thread's own slots: `thread::SPACE`, `thread::ROOT`,
    /// `thread::BUFFER`, `thread::FAULT` or `thread::BOUND`. The index is
    /// the kernel's, never a user's.
    ///
    /// # Errors
    /// `Corrupt` if `thread` is not a thread's header or has no such
    /// slot.
    pub(crate) fn in_thread<M: Mem>(m: &M, thread: Header, index: u32) -> Result<SlotAt, Fault> {
        if thread.kind(m)? != ObjectType::Thread {
            return Err(Fault::Corrupt(thread.at()));
        }
        Self::holding(m, thread, index)?.ok_or(Fault::Corrupt(thread.at()))
    }

    /// One of an interrupt handler's own two slots:
    /// `handler::DEVICE` or `handler::NOTIFICATION`. The index is the
    /// kernel's, never a user's.
    ///
    /// # Errors
    /// `Corrupt` if `at` is not a handler's header or has no such
    /// slot.
    pub(crate) fn in_handler<M: Mem>(m: &M, at: Header, index: u32) -> Result<SlotAt, Fault> {
        if at.kind(m)? != ObjectType::IrqHandler {
            return Err(Fault::Corrupt(at.at()));
        }
        Self::holding(m, at, index)?.ok_or(Fault::Corrupt(at.at()))
    }

    /// The occupied slot a stored link leads to, verified.
    ///
    /// # Errors
    /// `BadAddress` if `raw` is not a slot-aligned address, `NotAnObject`
    /// if what is there is not an occupied slot written at that address,
    /// `NoMemory` from the memory.
    pub(crate) fn from_link<M: Mem>(m: &M, keys: Keys, raw: u64) -> Result<SlotAt, Fault> {
        let at = Self::aligned(raw)?;
        if !Self::occupied(m, keys, at)? {
            return Err(Fault::NotAnObject(at));
        }
        Ok(SlotAt(at))
    }

    fn aligned(raw: u64) -> Result<Phys, Fault> {
        Phys::new(raw)
            .filter(|at| at.aligned(u32::from(SLOT_BITS)))
            .ok_or(Fault::BadAddress(raw))
    }

    /// The self-check of an occupied slot: its address, its birth
    /// stamp, its badge, and of the capability word everything that is
    /// fixed when the slot is filled (object, kind, rights; not the two
    /// flags that change later).
    fn check(keys: Keys, at: Phys, born: u64, cap: u64, badge: u64, fixed: [u64; 2]) -> u64 {
        let flags = slot::ZOMBIE.set(0, 1).unwrap_or(0) | slot::REVOKING.set(0, 1).unwrap_or(0);
        let [a, b] = fixed;
        keys.check([at.raw(), born, cap & !flags, badge, a, b])
    }

    /// The two words that say what an ExecGrant capability is bound to
    /// or vouches for. They are under the check; for every other kind
    /// those words are a mapping's record, which changes, and count as
    /// zero.
    fn grant_words<M: Mem>(m: &M, at: Phys, cap: u64) -> Result<[u64; 2], Fault> {
        if cap != 0 && slot::KIND.get(cap) == u64::from(ObjectType::ExecGrant.raw()) {
            Ok([word(m, at, slot::GRANT)?, word(m, at, slot::GRANT_BORN)?])
        } else {
            Ok([0, 0])
        }
    }

    /// The word that says which part of a device untyped object a
    /// device frame's capability names; 0 for every other capability.
    fn device_word<M: Mem>(m: &M, at: Phys, cap: u64) -> Result<u64, Fault> {
        if cap != 0 && slot::KIND.get(cap) == u64::from(ObjectType::Frame.raw()) {
            let w = word(m, at, slot::DEVICE_PLACE)?;
            if slot::DEVICE_FRAME.get(w) != 0 {
                return Ok(w);
            }
        }
        Ok(0)
    }

    /// What of a slot, besides its first words, is fixed when it is
    /// filled and so is under the check: what a grant is for, or which
    /// part of its device a device frame is.
    fn fixed_words<M: Mem>(m: &M, at: Phys, cap: u64) -> Result<[u64; 2], Fault> {
        match Self::device_word(m, at, cap)? {
            0 => Self::grant_words(m, at, cap),
            w => Ok([w, 0]),
        }
    }

    fn is_grant<M: Mem>(m: &M, at: Phys) -> Result<bool, Fault> {
        let cap = word(m, at, slot::CAP)?;
        Ok(slot::KIND.get(cap) == u64::from(ObjectType::ExecGrant.raw()))
    }

    /// Write the check that goes with the words as they are now.
    #[cfg(feature = "test-memory")]
    pub(crate) fn recheck<M: Mem>(m: &mut M, keys: Keys, at: Phys) -> Result<(), Fault> {
        let (cap, badge) = (word(m, at, slot::CAP)?, word(m, at, slot::BADGE)?);
        let fixed = Self::fixed_words(m, at, cap)?;
        let check = Self::check(keys, at, word(m, at, slot::BORN)?, cap, badge, fixed);
        set_word(m, at, slot::CHECK, check)
    }

    fn occupied<M: Mem>(m: &M, keys: Keys, at: Phys) -> Result<bool, Fault> {
        let born = word(m, at, slot::BORN)?;
        let cap = word(m, at, slot::CAP)?;
        let badge = word(m, at, slot::BADGE)?;
        let fixed = Self::fixed_words(m, at, cap)?;
        Ok(cap != 0 && word(m, at, slot::CHECK)? == Self::check(keys, at, born, cap, badge, fixed))
    }

    /// The slot that a link which may dangle leads to, if the capability
    /// born at `born` is still in it; `None` if the slot was emptied or
    /// holds a later capability.
    ///
    /// # Errors
    /// `BadAddress` if `raw` is not a slot-aligned address; `NoMemory`
    /// from the memory.
    // Not called yet: as for `Header::lookup`. Tested here.
    #[allow(dead_code)]
    pub(crate) fn lookup<M: Mem>(
        m: &M,
        keys: Keys,
        raw: u64,
        born: u64,
    ) -> Result<Option<SlotAt>, Fault> {
        let at = Self::aligned(raw)?;
        Ok(
            (word(m, at, slot::BORN)? == born && Self::occupied(m, keys, at)?)
                .then_some(SlotAt(at)),
        )
    }

    /// Where the slot is.
    #[must_use]
    pub const fn at(self) -> Phys {
        self.0
    }

    /// The capability in the slot, its object's header verified; `None`
    /// if the slot is empty.
    ///
    /// # Errors
    /// `Corrupt` if the word holds what no code path writes;
    /// `BadAddress`, `NotAnObject` or `NoMemory` if the object is not there.
    pub fn cap<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<CapWord>, Fault> {
        let w = word(m, self.0, slot::CAP)?;
        if w == 0 {
            return Ok(None);
        }
        let corrupt = Fault::Corrupt(self.0);
        if !Self::occupied(m, keys, self.0)? {
            return Err(corrupt);
        }
        let kind = u8::try_from(slot::KIND.get(w))
            .ok()
            .and_then(ObjectType::from_raw)
            .ok_or(corrupt)?;
        let rights = u8::try_from(slot::RIGHTS.get(w))
            .ok()
            .and_then(Rights::from_raw)
            .ok_or(corrupt)?;
        let object = Header::from_link(m, keys, ADDRESS.get(w))?;
        let device = match Self::device_word(m, self.0, w)? {
            0 => None,
            d => Some(DevicePlace {
                offset: ADDRESS.get(d),
                bits: u8::try_from(slot::DEVICE_SIZE.get(d)).map_err(|_| corrupt)?,
            }),
        };
        // The header is the object. A capability that says otherwise
        // was not written by this kernel. A frame of device memory
        // has no header: its capability names the device untyped
        // object, and a part of it that lies inside.
        let fits = match device {
            None => object.kind(m)? == kind,
            Some(place) => Self::device_fits(m, object, place)?,
        };
        if !fits {
            return Err(corrupt);
        }
        Ok(Some(CapWord {
            object,
            kind,
            rights,
            zombie: slot::ZOMBIE.get(w) != 0,
            revoking: slot::REVOKING.get(w) != 0,
            device,
        }))
    }

    /// Whether `place` is a frame's worth of the device untyped object
    /// `object`: a power of two the kernel makes frames of, at a
    /// multiple of its size, wholly inside.
    fn device_fits<M: Mem>(m: &M, object: Header, place: DevicePlace) -> Result<bool, Fault> {
        if object.kind(m)? != ObjectType::Untyped || !object.is_device(m)? {
            return Ok(false);
        }
        let size = (PAGE_BITS..=MAX_FRAME_BITS)
            .contains(&place.bits)
            .then(|| 1u64.checked_shl(u32::from(place.bits)))
            .flatten();
        let whole = 1u64.checked_shl(u32::from(object.bits(m)?));
        Ok(match (size, whole) {
            (Some(size), Some(whole)) => {
                place.offset.checked_rem(size) == Some(0)
                    && place
                        .offset
                        .checked_add(size)
                        .is_some_and(|end| end <= whole)
            }
            _ => false,
        })
    }

    /// Put a capability born at `born` into the slot, which must be
    /// empty: every word of it is written.
    ///
    /// # Errors
    /// `Corrupt` if the slot is not empty or the capability's kind is not
    /// its object's; `NoMemory` from the memory.
    pub(crate) fn fill<M: Mem>(
        self,
        m: &mut M,
        keys: Keys,
        cap: CapWord,
        badge: u64,
        born: u64,
    ) -> Result<(), Fault> {
        self.fill_grant(m, keys, cap, badge, born, None)
    }

    /// As `fill`, and if the capability is to the ExecGrant, with what
    /// it is bound to or a ticket for (`None`: the unbound grant).
    ///
    /// # Errors
    /// As `fill`; `Corrupt` also for a binding on any other kind.
    pub(crate) fn fill_grant<M: Mem>(
        self,
        m: &mut M,
        keys: Keys,
        cap: CapWord,
        badge: u64,
        born: u64,
        grant: Option<GrantFor>,
    ) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(self.0);
        let fits = match cap.device {
            None => cap.object.kind(m)? == cap.kind,
            Some(place) => {
                cap.kind == ObjectType::Frame && Self::device_fits(m, cap.object, place)?
            }
        };
        if word(m, self.0, slot::CAP)? != 0
            || !fits
            || (grant.is_some() && cap.kind != ObjectType::ExecGrant)
        {
            return Err(corrupt);
        }
        let place = match cap.device {
            None => 0,
            Some(p) => ADDRESS
                .set(0, p.offset)
                .and_then(|w| slot::DEVICE_SIZE.set(w, u64::from(p.bits)))
                .and_then(|w| slot::DEVICE_FRAME.set(w, 1))
                .ok_or(corrupt)?,
        };
        let words = match grant {
            None => [place, 0],
            Some(GrantFor::Space { at, born }) => [
                ADDRESS
                    .set(0, at)
                    .and_then(|w| slot::GRANT_BOUND.set(w, 1))
                    .ok_or(corrupt)?,
                born,
            ],
            Some(GrantFor::Frame { at, born }) => [
                ADDRESS
                    .set(0, at)
                    .and_then(|w| slot::GRANT_TICKET.set(w, 1))
                    .ok_or(corrupt)?,
                born,
            ],
        };
        let w = ADDRESS
            .set(0, cap.object.at().raw())
            .and_then(|w| slot::KIND.set(w, u64::from(cap.kind.raw())))
            .and_then(|w| slot::RIGHTS.set(w, u64::from(cap.rights.raw())))
            .and_then(|w| slot::ZOMBIE.set(w, u64::from(cap.zombie)))
            .and_then(|w| slot::REVOKING.set(w, u64::from(cap.revoking)))
            .ok_or(corrupt)?;
        m.zero(self.0, SLOT_WORDS)?;
        set_word(m, self.0, slot::BADGE, badge)?;
        set_word(m, self.0, slot::BORN, born)?;
        if place == 0 {
            let [a, b] = words;
            set_word(m, self.0, slot::GRANT, a)?;
            set_word(m, self.0, slot::GRANT_BORN, b)?;
        } else {
            set_word(m, self.0, slot::DEVICE_PLACE, place)?;
        }
        set_word(
            m,
            self.0,
            slot::CHECK,
            Self::check(keys, self.0, born, w, badge, words),
        )?;
        set_word(m, self.0, slot::CAP, w)
    }

    /// Empty the slot: every word zero, so that no link to it verifies.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub(crate) fn clear<M: Mem>(self, m: &mut M) -> Result<(), Fault> {
        m.zero(self.0, SLOT_WORDS)
    }

    /// Whether the slot holds nothing.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn is_empty<M: Mem>(self, m: &M) -> Result<bool, Fault> {
        Ok(word(m, self.0, slot::CAP)? == 0)
    }

    /// Set or clear one of the two flags of the capability word that
    /// change while the capability stays (they are outside the check).
    fn set_flag<M: Mem>(self, m: &mut M, flag: Field, on: bool) -> Result<(), Fault> {
        let w = word(m, self.0, slot::CAP)?;
        if w == 0 {
            return Err(Fault::Corrupt(self.0));
        }
        let w = flag.set(w, u64::from(on)).ok_or(Fault::Corrupt(self.0))?;
        set_word(m, self.0, slot::CAP, w)
    }

    /// Mark the capability a zombie, or not.
    ///
    /// # Errors
    /// `Corrupt` if the slot is empty; `NoMemory` from the memory.
    pub(crate) fn set_zombie<M: Mem>(self, m: &mut M, on: bool) -> Result<(), Fault> {
        self.set_flag(m, slot::ZOMBIE, on)
    }

    /// Mark the capability as having a revoke in progress, or not.
    ///
    /// # Errors
    /// `Corrupt` if the slot is empty; `NoMemory` from the memory.
    pub(crate) fn set_revoking<M: Mem>(self, m: &mut M, on: bool) -> Result<(), Fault> {
        self.set_flag(m, slot::REVOKING, on)
    }

    /// Move everything in this slot to the empty slot `to` and leave
    /// this one all zero. The check word is made again, since the
    /// address is part of it. The links of other slots to this one are
    /// the caller's business.
    ///
    /// # Errors
    /// `Corrupt` if this slot does not verify or `to` is not empty;
    /// `NoMemory` from the memory.
    pub(crate) fn move_to<M: Mem>(self, m: &mut M, keys: Keys, to: SlotAt) -> Result<(), Fault> {
        if !Self::occupied(m, keys, self.0)? || !to.is_empty(m)? || to == self {
            return Err(Fault::Corrupt(self.0));
        }
        let mut n = 1;
        while n < SLOT_WORDS {
            if n != slot::CHECK {
                let w = word(m, self.0, n)?;
                set_word(m, to.0, n, w)?;
            }
            n = n.saturating_add(1);
        }
        let cap = word(m, self.0, slot::CAP)?;
        let born = word(m, self.0, slot::BORN)?;
        let badge = word(m, self.0, slot::BADGE)?;
        let fixed = Self::fixed_words(m, self.0, cap)?;
        set_word(
            m,
            to.0,
            slot::CHECK,
            Self::check(keys, to.0, born, cap, badge, fixed),
        )?;
        // The capability word last: until it is there the slot is empty.
        set_word(m, to.0, slot::CAP, cap)?;
        self.clear(m)
    }

    /// The badge.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn badge<M: Mem>(self, m: &M) -> Result<u64, Fault> {
        word(m, self.0, slot::BADGE)
    }

    /// The capability's birth stamp.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub fn born<M: Mem>(self, m: &M) -> Result<u64, Fault> {
        word(m, self.0, slot::BORN)
    }
}

/// What an ExecGrant capability other than the unbound grant is: bound
/// to one address space, or a ticket for one frame. The object is
/// named by header address and birth stamp, and may be gone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GrantFor {
    /// Bound to this address space: executable mappings only there.
    Space {
        /// The address space's header.
        at: u64,
        /// Its birth stamp.
        born: u64,
    },
    /// A ticket for this frame: it runs anywhere.
    Frame {
        /// The frame's header.
        at: u64,
        /// Its birth stamp.
        born: u64,
    },
}

impl SlotAt {
    /// What the ExecGrant capability in this slot is bound to or a
    /// ticket for; `None` for the unbound grant and for a capability of
    /// any other kind.
    ///
    /// # Errors
    /// `Corrupt` if the slot is empty or the words are not ones the
    /// kernel writes; `NoMemory`.
    pub fn grant<M: Mem>(self, m: &M) -> Result<Option<GrantFor>, Fault> {
        let corrupt = Fault::Corrupt(self.0);
        let cap = word(m, self.0, slot::CAP)?;
        if cap == 0 {
            return Err(corrupt);
        }
        let [w, born] = Self::grant_words(m, self.0, cap)?;
        let at = ADDRESS.get(w);
        match (
            slot::GRANT_BOUND.get(w) != 0,
            slot::GRANT_TICKET.get(w) != 0,
        ) {
            (false, false) if w == 0 && born == 0 => Ok(None),
            (true, false) => Ok(Some(GrantFor::Space { at, born })),
            (false, true) => Ok(Some(GrantFor::Frame { at, born })),
            _ => Err(corrupt),
        }
    }

    /// The other end of an executable mapping: for a frame capability
    /// the ticket or bound grant it runs through, for one of those the
    /// frame capability. The link is one the kernel keeps true, at
    /// both ends: the slot it leads to must name this one back. An
    /// occupied slot alone proves nothing, since another capability
    /// may have been put where the peer was (review finding C-K2c-1).
    ///
    /// # Errors
    /// `NotAnObject`, `BadAddress` or `NoMemory` if the slot named is
    /// not an occupied slot; `Corrupt` if it does not name this one.
    pub fn peer<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<SlotAt>, Fault> {
        let cap = word(m, self.0, slot::CAP)?;
        // A device frame's capability has no other end: the word says
        // where the frame is.
        if Self::device_word(m, self.0, cap)? != 0 {
            return Ok(None);
        }
        match word(m, self.0, slot::PEER)? {
            0 => Ok(None),
            raw => {
                let peer = SlotAt::from_link(m, keys, raw)?;
                if word(m, peer.0, slot::PEER)? != self.0.raw() {
                    return Err(Fault::Corrupt(self.0));
                }
                Ok(Some(peer))
            }
        }
    }

    /// Name the other end, or forget it.
    pub(crate) fn set_peer<M: Mem>(self, m: &mut M, peer: Option<SlotAt>) -> Result<(), Fault> {
        let cap = word(m, self.0, slot::CAP)?;
        if cap == 0 {
            return Err(Fault::Corrupt(self.0));
        }
        // A device frame's capability keeps its place in this word,
        // and is never one end of an executable mapping.
        if Self::device_word(m, self.0, cap)? != 0 {
            return match peer {
                None => Ok(()),
                Some(_) => Err(Fault::Corrupt(self.0)),
            };
        }
        set_word(m, self.0, slot::PEER, peer.map_or(0, |p| p.0.raw()))
    }
}

impl SlotAt {
    /// The thread or the interrupt handler this slot is one of the
    /// own slots of; `None` for a slot of a CNode. Both ends are
    /// checked: the word names a thread or a handler, the capability
    /// is of a kind such a slot holds, and this slot lies where that
    /// object's slots are.
    ///
    /// # Errors
    /// `Corrupt` if the word names anything else; `NoMemory`.
    pub fn holder<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        let corrupt = Fault::Corrupt(self.0);
        let cap = word(m, self.0, slot::CAP)?;
        let kind = slot::KIND.get(cap);
        let is = |k: ObjectType| kind == u64::from(k.raw());
        let raw = word(m, self.0, slot::HELD_BY)?;
        // A frame capability keeps the record of its mapping in the
        // same word. One that is a thread's message buffer says so
        // with a bit of its own; without the bit the word is a
        // mapping's or nothing, whatever else it holds.
        let buffer = is(ObjectType::Frame) && slot::HELD_BUFFER.get(raw) != 0;
        if is(ObjectType::Frame) && !buffer {
            return Ok(None);
        }
        let raw = if buffer {
            crate::layout::ADDRESS.get(raw)
        } else {
            raw
        };
        let of_thread = is(ObjectType::AddressSpace)
            || is(ObjectType::CNode)
            || is(ObjectType::Endpoint)
            || buffer;
        // (Of a thread's kinds the last is a handler's as well.)
        let of_handler = is(ObjectType::Device) || is(ObjectType::Notification);
        if cap == 0 || !(of_thread || of_handler) {
            return Ok(None);
        }
        if raw == 0 {
            return Ok(None);
        }
        let t = Header::from_link(m, keys, raw)?;
        let own = match t.kind(m)? {
            ObjectType::Thread if buffer => thread::BUFFER,
            ObjectType::Thread if is(ObjectType::AddressSpace) => thread::SPACE,
            ObjectType::Thread if is(ObjectType::CNode) => thread::ROOT,
            ObjectType::Thread if is(ObjectType::Endpoint) => thread::FAULT,
            ObjectType::Thread if is(ObjectType::Notification) => thread::BOUND,
            ObjectType::IrqHandler if is(ObjectType::Device) => handler::DEVICE,
            ObjectType::IrqHandler if is(ObjectType::Notification) => handler::NOTIFICATION,
            _ => return Err(corrupt),
        };
        if self != Self::holding(m, t, own)?.ok_or(corrupt)? {
            return Err(corrupt);
        }
        Ok(Some(t))
    }

    /// Say that this occupied slot is one of `thread`'s own (a
    /// thread's or an interrupt handler's), or (`None`) that it is
    /// not.
    pub(crate) fn set_holder<M: Mem>(self, m: &mut M, thread: Option<Header>) -> Result<(), Fault> {
        if self.is_empty(m)? || Self::is_grant(m, self.0)? {
            return Err(Fault::Corrupt(self.0));
        }
        let kind = slot::KIND.get(word(m, self.0, slot::CAP)?);
        let buffer = kind == u64::from(ObjectType::Frame.raw());
        let link = match thread {
            None => 0,
            Some(t) => slot::HELD_BUFFER
                .set(t.at().raw(), u64::from(buffer))
                .ok_or(Fault::Corrupt(self.0))?,
        };
        set_word(m, self.0, slot::HELD_BY, link)
    }

    /// The thread whose revoke is in progress on the capability in this
    /// slot, as the slot says it; the caller checks the thread's end.
    ///
    /// # Errors
    /// `NotAnObject` if the word names no header; `NoMemory`.
    pub fn revoker<M: Mem>(self, m: &M, keys: Keys) -> Result<Option<Header>, Fault> {
        if self.is_empty(m)? {
            return Ok(None);
        }
        match word(m, self.0, slot::REVOKER)? {
            0 => Ok(None),
            raw => Header::from_link(m, keys, raw).map(Some),
        }
    }

    pub(crate) fn set_revoker<M: Mem>(
        self,
        m: &mut M,
        thread: Option<Header>,
    ) -> Result<(), Fault> {
        if self.is_empty(m)? {
            return Err(Fault::Corrupt(self.0));
        }
        set_word(m, self.0, slot::REVOKER, thread.map_or(0, |t| t.at().raw()))
    }
}

/// The mapping a frame capability records: where its entries are and
/// what they allow. The table and the address space are named by
/// header address and birth stamp, and either may be gone.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MapRecord {
    /// The header of the table that holds the entries.
    pub table: u64,
    /// That table's birth stamp.
    pub table_born: u64,
    /// The index of the first entry.
    pub index: u64,
    /// The access the entries give.
    pub access: Access,
    /// The header of the address space or DMA domain.
    pub space: u64,
    /// That object's birth stamp.
    pub space_born: u64,
    /// Whether it is a DMA domain.
    pub dma: bool,
    /// Whether the entries have the uncached memory type.
    pub uncached: bool,
}

impl SlotAt {
    /// The mapping made through the capability in this slot, if any.
    ///
    /// # Errors
    /// `Corrupt` if the record is not one the kernel writes; `NoMemory`.
    pub fn mapping<M: Mem>(self, m: &M) -> Result<Option<MapRecord>, Fault> {
        let corrupt = Fault::Corrupt(self.0);
        // An ExecGrant capability keeps something else in these words.
        if Self::is_grant(m, self.0)? {
            return Ok(None);
        }
        let w = word(m, self.0, slot::MAP_TABLE)?;
        let Some(code) = slot::MAP_ACCESS.get(w).checked_sub(1) else {
            return Ok(None);
        };
        let access = u8::try_from(code)
            .ok()
            .and_then(Access::from_raw)
            .ok_or(corrupt)?;
        let space = word(m, self.0, slot::MAP_SPACE)?;
        Ok(Some(MapRecord {
            table: ADDRESS.get(w),
            table_born: word(m, self.0, slot::MAP_TABLE_BORN)?,
            index: slot::MAP_INDEX.get(w),
            access,
            space: ADDRESS.get(space),
            space_born: word(m, self.0, slot::MAP_SPACE_BORN)?,
            dma: slot::MAP_DMA.get(space) != 0,
            uncached: slot::MAP_UNCACHED.get(space) != 0,
        }))
    }

    /// Record a mapping in the slot, or clear the record.
    pub(crate) fn set_mapping<M: Mem>(
        self,
        m: &mut M,
        record: Option<MapRecord>,
    ) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(self.0);
        if self.is_empty(m)? || Self::is_grant(m, self.0)? {
            return Err(corrupt);
        }
        let (table, table_born, space, space_born) = match record {
            None => (0, 0, 0, 0),
            Some(r) => (
                ADDRESS
                    .set(0, r.table)
                    .and_then(|w| {
                        slot::MAP_ACCESS.set(w, u64::from(r.access.raw()).saturating_add(1))
                    })
                    .and_then(|w| slot::MAP_INDEX.set(w, r.index))
                    .ok_or(corrupt)?,
                r.table_born,
                ADDRESS
                    .set(0, r.space)
                    .and_then(|w| slot::MAP_DMA.set(w, u64::from(r.dma)))
                    .and_then(|w| slot::MAP_UNCACHED.set(w, u64::from(r.uncached)))
                    .ok_or(corrupt)?,
                r.space_born,
            ),
        };
        set_word(m, self.0, slot::MAP_TABLE, table)?;
        set_word(m, self.0, slot::MAP_TABLE_BORN, table_born)?;
        set_word(m, self.0, slot::MAP_SPACE, space)?;
        set_word(m, self.0, slot::MAP_SPACE_BORN, space_born)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]
mod tests {
    use super::{CapWord, DevicePlace, GrantFor, Header, Keys, NewHeader, SlotAt};
    use crate::layout::{slot, SLOT_WORDS};
    use crate::mem::{ArrayMem, Fault, Mem, Phys};
    use columen_abi::{ObjectType, Rights};

    const BASE: u64 = 0x10_0000;
    const KEYS: Keys = Keys::new(0x5eed_1234_abcd_ef01, 0x0bad_cafe_f00d_d00d);
    type M = ArrayMem<1024>;

    fn at(offset: u64) -> Phys {
        Phys::new(BASE + offset).unwrap()
    }

    /// Memory nobody zeroed, and in it a CNode of eight slots whose
    /// header is at 0x1f80 (the far end) and whose body is at 0.
    fn world() -> (M, Header) {
        let mut m = M::new(at(0), 0xa5a5_a5a5_a5a5_a5a5);
        m.zero(at(0), 8 * SLOT_WORDS).unwrap();
        let cnode = Header::create(
            &mut m,
            KEYS,
            at(0x1f80),
            NewHeader {
                kind: ObjectType::CNode,
                body: at(0),
                bits: 10,
                parent: None,
                born: 7,
                device: false,
                zeroed: true,
            },
        )
        .unwrap();
        (m, cnode)
    }

    #[test]
    fn a_header_reads_back_what_was_written() {
        let (mut m, cnode) = world();
        assert_eq!(cnode.kind(&m), Ok(ObjectType::CNode));
        assert_eq!(cnode.body(&m), Ok(at(0)));
        assert_eq!(cnode.body_of(&m, ObjectType::CNode), Ok(at(0)));
        assert_eq!(
            cnode.body_of(&m, ObjectType::Thread),
            Err(Fault::Corrupt(cnode.at()))
        );
        assert_eq!(cnode.bits(&m), Ok(10));
        assert_eq!(cnode.born(&m), Ok(7));
        assert_eq!(cnode.parent(&m, KEYS), Ok(None));
        assert_eq!(
            (cnode.is_device(&m), cnode.is_zeroed(&m)),
            (Ok(false), Ok(true))
        );
        assert_eq!(cnode.caps(&m), Ok(0));
        cnode.set_caps(&mut m, u32::MAX).unwrap();
        assert_eq!(cnode.caps(&m), Ok(u32::MAX));
        // The neighbours of the count are as they were.
        assert_eq!(cnode.born(&m), Ok(7));
        assert_eq!(Header::from_link(&m, KEYS, cnode.at().raw()), Ok(cnode));
        // A child names its parent, and the link is verified.
        let child = Header::create(
            &mut m,
            KEYS,
            at(0x1f40),
            NewHeader {
                kind: ObjectType::Endpoint,
                body: at(0x1f40),
                bits: 6,
                parent: Some(cnode),
                born: 8,
                device: true,
                zeroed: false,
            },
        )
        .unwrap();
        assert_eq!(child.parent(&m, KEYS), Ok(Some(cnode)));
        assert_eq!(
            (child.is_device(&m), child.is_zeroed(&m)),
            (Ok(true), Ok(false))
        );
        cnode.destroy(&mut m).unwrap();
        assert_eq!(child.parent(&m, KEYS), Err(Fault::NotAnObject(cnode.at())));
    }

    #[test]
    fn a_link_to_anything_but_a_header_is_refused() {
        let (mut m, cnode) = world();
        let good = cnode.at().raw();
        // Not aligned, not an address, not memory.
        assert_eq!(
            Header::from_link(&m, KEYS, good + 8),
            Err(Fault::BadAddress(good + 8))
        );
        assert_eq!(
            Header::from_link(&m, KEYS, good + 1),
            Err(Fault::BadAddress(good + 1))
        );
        assert_eq!(
            Header::from_link(&m, KEYS, 1 << 60),
            Err(Fault::BadAddress(1 << 60))
        );
        let outside = Phys::new(BASE + 0x4000).unwrap();
        assert_eq!(
            Header::from_link(&m, KEYS, outside.raw()),
            Err(Fault::NoMemory(outside.word(2).unwrap()))
        );
        // Memory nobody wrote, and zeroed memory.
        assert_eq!(
            Header::from_link(&m, KEYS, BASE + 0x1000),
            Err(Fault::NotAnObject(at(0x1000)))
        );
        assert_eq!(
            Header::from_link(&m, KEYS, BASE),
            Err(Fault::NotAnObject(at(0)))
        );
        // A copy of a real header's bytes at another address: what a
        // user could put in a frame after reading nothing but luck.
        for n in 0..8 {
            let w = m.load(cnode.at().word(n).unwrap()).unwrap();
            m.store(at(0x1000).word(n).unwrap(), w).unwrap();
        }
        assert_eq!(
            Header::from_link(&m, KEYS, BASE + 0x1000),
            Err(Fault::NotAnObject(at(0x1000)))
        );
        // Another key, another birth stamp.
        assert_eq!(
            Header::from_link(&m, Keys::new(1, 2), good),
            Err(Fault::NotAnObject(cnode.at()))
        );
        m.store(cnode.at().word(2).unwrap(), 8).unwrap();
        assert_eq!(
            Header::from_link(&m, KEYS, good),
            Err(Fault::NotAnObject(cnode.at()))
        );
        m.store(cnode.at().word(2).unwrap(), 7).unwrap();
        assert_eq!(Header::from_link(&m, KEYS, good), Ok(cnode));
        // A flag that changes during an object's life is no part of
        // the check; whether it is device memory is.
        let w1 = m.load(cnode.at().word(1).unwrap()).unwrap();
        m.store(cnode.at().word(1).unwrap(), w1 | (1 << 54))
            .unwrap();
        assert_eq!(Header::from_link(&m, KEYS, good), Ok(cnode));
        m.store(cnode.at().word(1).unwrap(), w1 | (1 << 52))
            .unwrap();
        assert_eq!(
            Header::from_link(&m, KEYS, good),
            Err(Fault::NotAnObject(cnode.at()))
        );
        m.store(cnode.at().word(1).unwrap(), w1).unwrap();
        // Where the body is, how large, what kind: a header that says
        // something else than when it was made is no header.
        let w0 = m.load(cnode.at()).unwrap();
        for changed in [w0 ^ 0x1000, w0 ^ (1 << 52), w0 ^ (3 << 58)] {
            m.store(cnode.at(), changed).unwrap();
            assert_eq!(
                Header::from_link(&m, KEYS, good),
                Err(Fault::NotAnObject(cnode.at()))
            );
        }
        // A kind no code writes, read through a handle made before.
        m.store(cnode.at(), w0 | (63 << 58)).unwrap();
        assert_eq!(cnode.kind(&m), Err(Fault::Corrupt(cnode.at())));
    }

    /// Review finding C-K3: a link that may dangle carries the birth
    /// stamp it was made for. Memory is used again; the stamp is not.
    /// Review finding C-IPC-3: a frame capability in a CNode is no
    /// thread's buffer whatever its mapping word holds. Only the bit
    /// that says "a thread's buffer" has the word read as a thread's
    /// link; without it no value of the word is a fault, and with it
    /// a word that names no thread's own slot is one.
    #[test]
    fn only_the_buffer_bit_makes_a_frame_slot_a_threads() {
        let (mut m, cnode) = world();
        let s = SlotAt::in_cnode(&m, cnode, 2).unwrap().unwrap();
        let frame = Header::create(
            &mut m,
            KEYS,
            at(0x1f40),
            NewHeader {
                kind: ObjectType::Frame,
                body: at(0x1000),
                bits: 12,
                parent: None,
                born: 9,
                device: false,
                zeroed: true,
            },
        )
        .unwrap();
        let cap = CapWord {
            object: frame,
            kind: ObjectType::Frame,
            rights: Rights::ALL,
            zombie: false,
            revoking: false,
            device: None,
        };
        s.fill(&mut m, KEYS, cap, 0, 50).unwrap();
        let word9 = s.at().word(slot::HELD_BY).unwrap();
        let link = cnode.at().raw();
        // Not mapped, with a table named and no access; with an
        // index; with every access; with all of it at once.
        for held in [
            0,
            link,
            link | 1 << 55,
            link | 1 << 52,
            link | 2 << 52,
            link | 3 << 52,
            !(1 << 54),
            0x1000,
        ] {
            m.store(word9, held).unwrap();
            assert_eq!(s.holder(&m, KEYS), Ok(None), "{held:#x}");
        }
        // With the bit, the word must name a thread, and this slot
        // must be that thread's.
        m.store(word9, link | 1 << 54).unwrap();
        assert_eq!(s.holder(&m, KEYS), Err(Fault::Corrupt(s.at())));
    }

    #[test]
    fn a_link_that_may_dangle_finds_only_what_it_was_made_for() {
        let (mut m, cnode) = world();
        let raw = cnode.at().raw();
        assert_eq!(Header::lookup(&m, KEYS, raw, 7), Ok(Some(cnode)));
        assert_eq!(Header::lookup(&m, KEYS, raw, 8), Ok(None));
        cnode.destroy(&mut m).unwrap();
        assert_eq!(Header::lookup(&m, KEYS, raw, 7), Ok(None));
        // Something else is made at the same address.
        let later = NewHeader {
            kind: ObjectType::CNode,
            body: at(0),
            bits: 10,
            parent: None,
            born: 40,
            device: false,
            zeroed: true,
        };
        let new = Header::create(&mut m, KEYS, cnode.at(), later).unwrap();
        // A link that must hold finds whatever is there; the one made
        // for the old object finds nothing.
        assert_eq!(Header::from_link(&m, KEYS, raw), Ok(new));
        assert_eq!(Header::lookup(&m, KEYS, raw, 7), Ok(None));
        assert_eq!(Header::lookup(&m, KEYS, raw, 40), Ok(Some(new)));
        // A stale stamp written over the new one does not bring the old
        // object back.
        m.store(new.at().word(2).unwrap(), 7).unwrap();
        assert_eq!(Header::lookup(&m, KEYS, raw, 7), Ok(None));
        m.store(new.at().word(2).unwrap(), 40).unwrap();
        // Dangling is allowed; nonsense is not.
        assert_eq!(
            Header::lookup(&m, KEYS, raw + 8, 40),
            Err(Fault::BadAddress(raw + 8))
        );

        // The same for a slot: emptied, then filled with a later
        // capability.
        let s = SlotAt::in_cnode(&m, new, 2).unwrap().unwrap();
        let cap = CapWord {
            object: new,
            kind: ObjectType::CNode,
            rights: Rights::ALL,
            zombie: false,
            revoking: false,
            device: None,
        };
        let link = s.at().raw();
        assert_eq!(SlotAt::lookup(&m, KEYS, link, 50), Ok(None));
        s.fill(&mut m, KEYS, cap, 0, 50).unwrap();
        assert_eq!(SlotAt::lookup(&m, KEYS, link, 50), Ok(Some(s)));
        s.clear(&mut m).unwrap();
        assert_eq!(SlotAt::lookup(&m, KEYS, link, 50), Ok(None));
        s.fill(&mut m, KEYS, cap, 0, 51).unwrap();
        assert_eq!(SlotAt::lookup(&m, KEYS, link, 50), Ok(None));
        assert_eq!(SlotAt::lookup(&m, KEYS, link, 51), Ok(Some(s)));
        assert_eq!(
            SlotAt::lookup(&m, KEYS, link + 64, 51),
            Err(Fault::BadAddress(link + 64))
        );
    }

    #[test]
    fn the_mark_of_a_published_page_is_under_the_check_word() {
        let (mut m, cnode) = world();
        // Only a frame is marked; anything else is never one.
        assert_eq!(cnode.is_published(&m), Ok(false));
        assert_eq!(
            cnode.publish(&mut m, KEYS),
            Err(Fault::NotAnObject(cnode.at()))
        );
        let h = Header::create(
            &mut m,
            KEYS,
            at(0x1f40),
            NewHeader {
                kind: ObjectType::Frame,
                body: at(0x1000),
                bits: 12,
                parent: None,
                born: 3,
                device: false,
                zeroed: true,
            },
        )
        .unwrap();
        assert_eq!(h.is_published(&m), Ok(false));
        let word = h.at().word(crate::layout::header::EXECUTORS_WORD).unwrap();
        // The mark set by anything but `publish` is a header that
        // does not verify.
        let open = m.load(word).unwrap();
        let marked = crate::layout::header::PUBLISHED.set(open, 1).unwrap();
        m.store(word, marked).unwrap();
        assert_eq!(
            Header::from_link(&m, KEYS, h.at().raw()),
            Err(Fault::NotAnObject(h.at()))
        );
        assert_eq!(Header::found(&m, KEYS, h.at()), Ok(None));
        m.store(word, open).unwrap();
        h.publish(&mut m, KEYS).unwrap();
        assert_eq!(h.is_published(&m), Ok(true));
        assert_eq!(Header::from_link(&m, KEYS, h.at().raw()), Ok(h));
        assert_eq!(Header::found(&m, KEYS, h.at()), Ok(Some(h)));
        // The count beside it is counted as before, and the mark
        // stays.
        h.set_executors(&mut m, 5).unwrap();
        assert_eq!((h.executors(&m), h.is_published(&m)), (Ok(5), Ok(true)));
        h.set_executors(&mut m, 0).unwrap();
        // And the mark cleared is caught the same way.
        m.store(word, open).unwrap();
        assert_eq!(
            Header::from_link(&m, KEYS, h.at().raw()),
            Err(Fault::NotAnObject(h.at()))
        );
    }

    #[test]
    fn a_seal_is_under_the_check_word() {
        let (mut m, cnode) = world();
        // Only a frame is sealed or asked whether it is.
        assert_eq!(cnode.is_sealed(&m), Err(Fault::Corrupt(cnode.at())));
        let h = Header::create(
            &mut m,
            KEYS,
            at(0x1f40),
            NewHeader {
                kind: ObjectType::Frame,
                body: at(0x1000),
                bits: 12,
                parent: None,
                born: 3,
                device: false,
                zeroed: true,
            },
        )
        .unwrap();
        assert_eq!(h.is_sealed(&m), Ok(false));
        let w1 = h.at().word(crate::layout::header::PARENT).unwrap();
        // The flag set by anything but `seal` is a header that does not verify.
        let open = m.load(w1).unwrap();
        m.store(w1, crate::layout::header::SEALED.set(open, 1).unwrap())
            .unwrap();
        assert_eq!(
            Header::from_link(&m, KEYS, h.at().raw()),
            Err(Fault::NotAnObject(h.at()))
        );
        assert_eq!(h.seal(&mut m, KEYS), Err(Fault::NotAnObject(h.at())));
        m.store(w1, open).unwrap();
        h.seal(&mut m, KEYS).unwrap();
        assert_eq!(h.is_sealed(&m), Ok(true));
        assert_eq!(Header::from_link(&m, KEYS, h.at().raw()), Ok(h));
        // Sealing again changes nothing.
        let sealed = m.clone();
        h.seal(&mut m, KEYS).unwrap();
        assert!(m == sealed);
        // And the flag cleared is caught the same way.
        m.store(w1, open).unwrap();
        assert_eq!(
            Header::from_link(&m, KEYS, h.at().raw()),
            Err(Fault::NotAnObject(h.at()))
        );
    }

    #[test]
    fn a_users_index_reaches_only_the_slots_of_its_cnode() {
        let (m, cnode) = world();
        assert_eq!(SlotAt::in_cnode(&m, cnode, 0), Ok(None));
        assert_eq!(SlotAt::park(&m, cnode).map(SlotAt::at), Ok(at(0)));
        for index in 1..8u32 {
            let s = SlotAt::in_cnode(&m, cnode, index).unwrap().unwrap();
            assert_eq!(s.at(), at(u64::from(index) * 128));
        }
        for index in [8, 9, 1 << 14, u32::MAX] {
            assert_eq!(SlotAt::in_cnode(&m, cnode, index), Ok(None), "{index}");
        }
        // Only a CNode has slots.
        let mut other = m.clone();
        let frame = Header::create(
            &mut other,
            KEYS,
            at(0x1f40),
            NewHeader {
                kind: ObjectType::Frame,
                body: at(0x1000),
                bits: 12,
                parent: None,
                born: 9,
                device: false,
                zeroed: true,
            },
        )
        .unwrap();
        assert_eq!(
            SlotAt::in_cnode(&other, frame, 1),
            Err(Fault::Corrupt(frame.at()))
        );
    }

    #[test]
    fn a_slot_holds_a_capability_and_a_link_to_it_is_verified() {
        let (mut m, cnode) = world();
        let s = SlotAt::in_cnode(&m, cnode, 3).unwrap().unwrap();
        assert_eq!(s.cap(&m, KEYS), Ok(None));
        // A link to an empty slot is no link.
        assert_eq!(
            SlotAt::from_link(&m, KEYS, s.at().raw()),
            Err(Fault::NotAnObject(s.at()))
        );
        let cap = CapWord {
            object: cnode,
            kind: ObjectType::CNode,
            rights: Rights::READ.union(Rights::REVOKE),
            zombie: false,
            revoking: true,
            device: None,
        };
        s.fill(&mut m, KEYS, cap, 0xbad9e, 11).unwrap();
        assert_eq!(s.cap(&m, KEYS), Ok(Some(cap)));
        assert_eq!((s.badge(&m), s.born(&m)), (Ok(0xbad9e), Ok(11)));
        assert_eq!(SlotAt::from_link(&m, KEYS, s.at().raw()), Ok(s));
        // Not twice.
        assert_eq!(
            s.fill(&mut m, KEYS, cap, 0, 12),
            Err(Fault::Corrupt(s.at()))
        );
        // A capability that lies about its object's kind is not written,
        // and a slot whose kind is not its object's does not read.
        let free = SlotAt::in_cnode(&m, cnode, 6).unwrap().unwrap();
        let lie = CapWord {
            kind: ObjectType::Frame,
            ..cap
        };
        assert_eq!(
            free.fill(&mut m, KEYS, lie, 0, 13),
            Err(Fault::Corrupt(free.at()))
        );
        assert_eq!(free.cap(&m, KEYS), Ok(None));
        let honest = m.load(s.at()).unwrap();
        let frame = slot::KIND
            .set(honest, u64::from(ObjectType::Frame.raw()))
            .unwrap();
        m.store(s.at(), frame).unwrap();
        assert_eq!(s.cap(&m, KEYS), Err(Fault::Corrupt(s.at())));
        m.store(s.at(), honest).unwrap();
        // Nor one whose rights or badge changed since it was filled;
        // the two flags may change.
        let more = honest | slot::RIGHTS.set(0, u64::from(Rights::WRITE.raw())).unwrap();
        assert_ne!(more, honest);
        m.store(s.at(), more).unwrap();
        assert_eq!(s.cap(&m, KEYS), Err(Fault::Corrupt(s.at())));
        m.store(s.at(), honest).unwrap();
        m.store(s.at().word(slot::BADGE).unwrap(), 0xbad9f).unwrap();
        assert_eq!(s.cap(&m, KEYS), Err(Fault::Corrupt(s.at())));
        m.store(s.at().word(slot::BADGE).unwrap(), 0xbad9e).unwrap();
        m.store(s.at(), slot::REVOKING.set(honest, 0).unwrap())
            .unwrap();
        assert_eq!(
            s.cap(&m, KEYS),
            Ok(Some(CapWord {
                revoking: false,
                device: None,
                ..cap
            }))
        );
        m.store(s.at(), honest).unwrap();
        // The middle of a slot, and a slot's bytes somewhere else.
        let mid = s.at().raw() + 64;
        assert_eq!(
            SlotAt::from_link(&m, KEYS, mid),
            Err(Fault::BadAddress(mid))
        );
        let elsewhere = SlotAt::in_cnode(&m, cnode, 5).unwrap().unwrap();
        for n in 0..SLOT_WORDS {
            let w = m.load(s.at().word(n).unwrap()).unwrap();
            m.store(elsewhere.at().word(n).unwrap(), w).unwrap();
        }
        assert_eq!(
            SlotAt::from_link(&m, KEYS, elsewhere.at().raw()),
            Err(Fault::NotAnObject(elsewhere.at()))
        );
        // Rights no code writes cannot be there: the field has four
        // bits and every value of them is a set of rights. A kind can.
        let w = m.load(s.at()).unwrap();
        m.store(s.at().word(slot::CAP).unwrap(), w | (63 << 52))
            .unwrap();
        assert_eq!(s.cap(&m, KEYS), Err(Fault::Corrupt(s.at())));
        m.store(s.at(), w).unwrap();
        // The object gone: the capability no longer reads.
        cnode.destroy(&mut m).unwrap();
        assert_eq!(s.cap(&m, KEYS), Err(Fault::NotAnObject(cnode.at())));
        // Emptied, the slot is all zeros and no link finds it.
        s.clear(&mut m).unwrap();
        for n in 0..SLOT_WORDS {
            assert_eq!(m.load(s.at().word(n).unwrap()), Ok(0));
        }
        assert_eq!(
            SlotAt::from_link(&m, KEYS, s.at().raw()),
            Err(Fault::NotAnObject(s.at()))
        );
    }
    /// What an ExecGrant capability is bound to or vouches for is part
    /// of the capability: fixed when the slot is filled, under the
    /// check, carried by a move, and never read as a mapping.
    #[test]
    fn where_a_device_frame_is_is_under_the_check_word() {
        let (mut m, cnode) = world();
        let region = |m: &mut M, at_: u64, device| {
            Header::create(
                m,
                KEYS,
                at(at_),
                NewHeader {
                    kind: ObjectType::Untyped,
                    // Far outside the memory: nothing here reads it.
                    body: Phys::new(1 << 40).unwrap(),
                    bits: 14,
                    parent: None,
                    born: 0,
                    device,
                    zeroed: false,
                },
            )
            .unwrap()
        };
        let device = region(&mut m, 0x1f40, true);
        let plain = region(&mut m, 0x1f00, false);
        let place = DevicePlace {
            offset: 0x2000,
            bits: 13,
        };
        let cap = CapWord {
            object: device,
            kind: ObjectType::Frame,
            rights: Rights::ALL,
            zombie: false,
            revoking: false,
            device: Some(place),
        };
        let slot_at = |m: &M, i| SlotAt::in_cnode(m, cnode, i).unwrap().unwrap();
        let (s, other) = (slot_at(&m, 1), slot_at(&m, 2));
        // Only a frame's worth of a device untyped object: not of
        // ordinary memory, not past its end, not off its own size, not
        // a size frames do not have, and not as any other kind.
        for lie in [
            CapWord {
                object: plain,
                ..cap
            },
            CapWord {
                kind: ObjectType::Untyped,
                ..cap
            },
            CapWord {
                device: Some(DevicePlace {
                    offset: 0x4000,
                    bits: 12,
                }),
                ..cap
            },
            CapWord {
                device: Some(DevicePlace {
                    offset: 0x1000,
                    bits: 13,
                }),
                ..cap
            },
            CapWord {
                device: Some(DevicePlace {
                    offset: 0,
                    bits: 11,
                }),
                ..cap
            },
            // And a frame capability to it says which part.
            CapWord {
                device: None,
                ..cap
            },
        ] {
            assert_eq!(
                s.fill(&mut m, KEYS, lie, 0, 30),
                Err(Fault::Corrupt(s.at())),
                "{lie:?}"
            );
            assert_eq!(s.is_empty(&m), Ok(true));
        }
        s.fill(&mut m, KEYS, cap, 0, 30).unwrap();
        assert_eq!(s.cap(&m, KEYS), Ok(Some(cap)));
        // It has no other end, and takes none.
        assert_eq!(s.peer(&m, KEYS), Ok(None));
        assert_eq!(s.set_peer(&mut m, None), Ok(()));
        assert_eq!(s.set_peer(&mut m, Some(other)), Err(Fault::Corrupt(s.at())));
        assert_eq!(s.cap(&m, KEYS), Ok(Some(cap)));
        // Moved, it says the same.
        s.move_to(&mut m, KEYS, other).unwrap();
        assert_eq!(other.cap(&m, KEYS), Ok(Some(cap)));
        // Every bit of the word is under the check: another offset,
        // another size, or the flag gone.
        let w = m
            .load(other.at().word(slot::DEVICE_PLACE).unwrap())
            .unwrap();
        for changed in [w ^ 0x1000, w ^ (1 << 52), w ^ (1 << 63), 0] {
            m.store(other.at().word(slot::DEVICE_PLACE).unwrap(), changed)
                .unwrap();
            assert_eq!(
                other.cap(&m, KEYS),
                Err(Fault::Corrupt(other.at())),
                "{changed:#x}"
            );
        }
        m.store(other.at().word(slot::DEVICE_PLACE).unwrap(), w)
            .unwrap();
        assert_eq!(other.cap(&m, KEYS), Ok(Some(cap)));
        // A capability to an ordinary object has no such word: the
        // flag set in it is a slot the kernel did not write.
        let third = slot_at(&m, 3);
        let cnode_cap = CapWord {
            object: cnode,
            kind: ObjectType::CNode,
            device: None,
            ..cap
        };
        third.fill(&mut m, KEYS, cnode_cap, 0, 31).unwrap();
        assert_eq!(third.cap(&m, KEYS), Ok(Some(cnode_cap)));
        assert_eq!(
            third.fill(&mut m, KEYS, cap, 0, 32),
            Err(Fault::Corrupt(third.at()))
        );
    }

    #[test]
    fn what_a_grant_is_for_is_under_the_check_word() {
        let (mut m, cnode) = world();
        let grant = Header::create(
            &mut m,
            KEYS,
            at(0x1f40),
            NewHeader {
                kind: ObjectType::ExecGrant,
                body: at(0x1f40),
                bits: 6,
                parent: None,
                born: 0,
                device: false,
                zeroed: true,
            },
        )
        .unwrap();
        let cap = CapWord {
            object: grant,
            kind: ObjectType::ExecGrant,
            rights: Rights::READ,
            zombie: false,
            revoking: false,
            device: None,
        };
        let slot_at = |m: &M, i| SlotAt::in_cnode(m, cnode, i).unwrap().unwrap();
        let (plain, ticket, bound) = (slot_at(&m, 1), slot_at(&m, 2), slot_at(&m, 3));
        let frame = GrantFor::Frame {
            at: 0x7000,
            born: 41,
        };
        let space = GrantFor::Space {
            at: 0x7000,
            born: 41,
        };
        plain.fill(&mut m, KEYS, cap, 0, 20).unwrap();
        ticket
            .fill_grant(&mut m, KEYS, cap, 0, 21, Some(frame))
            .unwrap();
        bound
            .fill_grant(&mut m, KEYS, cap, 0, 22, Some(space))
            .unwrap();
        assert_eq!(plain.grant(&m), Ok(None));
        assert_eq!(ticket.grant(&m), Ok(Some(frame)));
        assert_eq!(bound.grant(&m), Ok(Some(space)));
        for s in [plain, ticket, bound] {
            assert_eq!(s.cap(&m, KEYS), Ok(Some(cap)));
            assert_eq!(s.mapping(&m), Ok(None));
            assert_eq!(
                s.set_mapping(&mut m, None),
                Err(Fault::Corrupt(s.at())),
                "a grant records no mapping"
            );
        }
        // Only an ExecGrant capability is for anything.
        let other = slot_at(&m, 4);
        let cnode_cap = CapWord {
            object: cnode,
            kind: ObjectType::CNode,
            ..cap
        };
        assert_eq!(
            other.fill_grant(&mut m, KEYS, cnode_cap, 0, 23, Some(frame)),
            Err(Fault::Corrupt(other.at()))
        );
        // Each word that says what it is for, changed in any way, and
        // the slot no longer reads: a ticket for another frame, for
        // the same address born at another time, a ticket turned into
        // a binding, the unbound grant turned into either.
        for (s, n, value) in [
            (ticket, slot::GRANT, 0x8000 | 1 << 53),
            (ticket, slot::GRANT_BORN, 42),
            (ticket, slot::GRANT, 0x7000 | 1 << 52),
            (ticket, slot::GRANT, 0),
            (bound, slot::GRANT, 0x7000 | 1 << 53),
            (plain, slot::GRANT, 0x7000 | 1 << 53),
            (plain, slot::GRANT, 0x7000 | 1 << 52),
        ] {
            let word = s.at().word(n).unwrap();
            let honest = m.load(word).unwrap();
            assert_ne!(honest, value);
            m.store(word, value).unwrap();
            assert_eq!(s.cap(&m, KEYS), Err(Fault::Corrupt(s.at())));
            assert_eq!(
                SlotAt::from_link(&m, KEYS, s.at().raw()),
                Err(Fault::NotAnObject(s.at()))
            );
            m.store(word, honest).unwrap();
            assert_eq!(s.cap(&m, KEYS), Ok(Some(cap)));
        }
        // A move carries it, and the other end of a mapping too.
        let to = slot_at(&m, 5);
        ticket.set_peer(&mut m, Some(plain)).unwrap();
        // A link is one only if the other end names this one back.
        assert_eq!(ticket.peer(&m, KEYS), Err(Fault::Corrupt(ticket.at())));
        plain.set_peer(&mut m, Some(ticket)).unwrap();
        assert_eq!(ticket.peer(&m, KEYS), Ok(Some(plain)));
        assert_eq!(plain.peer(&m, KEYS), Ok(Some(ticket)));
        ticket.move_to(&mut m, KEYS, to).unwrap();
        assert_eq!(to.grant(&m), Ok(Some(frame)));
        assert_eq!(to.cap(&m, KEYS), Ok(Some(cap)));
        assert_eq!(ticket.cap(&m, KEYS), Ok(None));
        // The move carried the word; the other end is the caller's to
        // rewrite, and until then neither end is followed.
        assert_eq!(to.peer(&m, KEYS), Err(Fault::Corrupt(to.at())));
        assert_eq!(plain.peer(&m, KEYS), Err(Fault::NotAnObject(ticket.at())));
        plain.set_peer(&mut m, Some(to)).unwrap();
        assert_eq!(to.peer(&m, KEYS), Ok(Some(plain)));
        // Another capability where the other end was is not the other
        // end.
        bound.set_peer(&mut m, Some(to)).unwrap();
        assert_eq!(bound.peer(&m, KEYS), Err(Fault::Corrupt(bound.at())));
        // And it must be an occupied slot.
        plain.clear(&mut m).unwrap();
        assert_eq!(to.peer(&m, KEYS), Err(Fault::NotAnObject(plain.at())));
    }
}
