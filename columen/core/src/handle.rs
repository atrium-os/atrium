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
//! occupied slot carries a self-check word computed from its own address,
//! its birth stamp and a key drawn at boot. A link that leads anywhere
//! else (a frame's contents, freed memory, the middle of a slot) fails
//! the check and the kernel stops with a [`Fault`], in every build
//! (design review, question 4). The check is against the kernel's own
//! mistakes. It is not a cryptographic seal: it makes a forged header in
//! user memory need the key, and nothing here claims more than that.

use crate::layout::{header, slot, ADDRESS, HEADER_WORDS, SLOT_BITS, SLOT_WORDS};
use crate::mem::{Fault, Mem, Phys};
use columen_abi::{ObjectType, Rights};

/// The key of the self-check words, drawn once at boot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Keys {
    secret: u64,
}

impl Keys {
    /// Keys from boot entropy.
    #[must_use]
    pub const fn new(secret: u64) -> Keys {
        Keys { secret }
    }

    /// The self-check word of the thing at `at` born at `born`. Never 0,
    /// so zeroed memory never passes.
    const fn check(self, at: Phys, born: u64) -> u64 {
        const fn fold(x: u64) -> u64 {
            match x.checked_shr(33) {
                Some(high) => x ^ high,
                None => x,
            }
        }
        let x = self.secret ^ at.raw().rotate_left(29) ^ born.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let x = fold(x).wrapping_mul(0xFF51_AFD7_ED55_8CCD);
        let x = fold(x).wrapping_mul(0xC4CE_B9FE_1A85_EC53);
        fold(x) | 1
    }
}

fn word<M: Mem>(m: &M, base: Phys, n: u64) -> Result<u64, Fault> {
    m.load(base.word(n).ok_or(Fault::BadAddress(base.raw()))?)
}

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
        set_word(m, at, header::CHECK, keys.check(at, new.born))?;
        Ok(Header(at))
    }

    /// The header a stored link leads to, verified.
    ///
    /// # Errors
    /// `BadAddress` if `raw` is not an aligned address, `NotAnObject` if
    /// what is there does not carry the self-check of a header at that
    /// address, `NoMemory` from the memory.
    pub(crate) fn from_link<M: Mem>(m: &M, keys: Keys, raw: u64) -> Result<Header, Fault> {
        let at = Phys::new(raw)
            .filter(|at| at.aligned(u32::from(columen_abi::OBJECT_HEADER_BITS)))
            .ok_or(Fault::BadAddress(raw))?;
        let born = word(m, at, header::BORN)?;
        if word(m, at, header::CHECK)? != keys.check(at, born) {
            return Err(Fault::NotAnObject(at));
        }
        Ok(Header(at))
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
        if index == columen_abi::PARK_INDEX {
            return Ok(None);
        }
        Self::any_in_cnode(m, cnode, index)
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
        if cnode.kind(m)? != ObjectType::CNode {
            return Err(corrupt);
        }
        let slots = cnode
            .bits(m)?
            .checked_sub(SLOT_BITS)
            .and_then(|bits| 1u64.checked_shl(u32::from(bits)))
            .ok_or(corrupt)?;
        if u64::from(index) >= slots {
            return Ok(None);
        }
        let body = cnode.body(m)?;
        if !body.aligned(u32::from(SLOT_BITS)) {
            return Err(corrupt);
        }
        u64::from(index)
            .checked_mul(SLOT_WORDS)
            .and_then(|words| body.word(words))
            .map(|at| Some(SlotAt(at)))
            .ok_or(corrupt)
    }

    /// The occupied slot a stored link leads to, verified.
    ///
    /// # Errors
    /// `BadAddress` if `raw` is not a slot-aligned address, `NotAnObject`
    /// if what is there is not an occupied slot written at that address,
    /// `NoMemory` from the memory.
    pub(crate) fn from_link<M: Mem>(m: &M, keys: Keys, raw: u64) -> Result<SlotAt, Fault> {
        let at = Phys::new(raw)
            .filter(|at| at.aligned(u32::from(SLOT_BITS)))
            .ok_or(Fault::BadAddress(raw))?;
        let born = word(m, at, slot::BORN)?;
        if word(m, at, slot::CAP)? == 0 || word(m, at, slot::CHECK)? != keys.check(at, born) {
            return Err(Fault::NotAnObject(at));
        }
        Ok(SlotAt(at))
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
        let kind = u8::try_from(slot::KIND.get(w))
            .ok()
            .and_then(ObjectType::from_raw)
            .ok_or(corrupt)?;
        let rights = u8::try_from(slot::RIGHTS.get(w))
            .ok()
            .and_then(Rights::from_raw)
            .ok_or(corrupt)?;
        let object = Header::from_link(m, keys, ADDRESS.get(w))?;
        Ok(Some(CapWord {
            object,
            kind,
            rights,
            zombie: slot::ZOMBIE.get(w) != 0,
            revoking: slot::REVOKING.get(w) != 0,
        }))
    }

    /// Put a capability born at `born` into the slot, which must be
    /// empty: every word of it is written.
    ///
    /// # Errors
    /// `Corrupt` if the slot is not empty; `NoMemory` from the memory.
    pub(crate) fn fill<M: Mem>(
        self,
        m: &mut M,
        keys: Keys,
        cap: CapWord,
        badge: u64,
        born: u64,
    ) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(self.0);
        if word(m, self.0, slot::CAP)? != 0 {
            return Err(corrupt);
        }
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
        set_word(m, self.0, slot::CHECK, keys.check(self.0, born))?;
        set_word(m, self.0, slot::CAP, w)
    }

    /// Empty the slot: every word zero, so that no link to it verifies.
    ///
    /// # Errors
    /// `NoMemory` from the memory.
    pub(crate) fn clear<M: Mem>(self, m: &mut M) -> Result<(), Fault> {
        m.zero(self.0, SLOT_WORDS)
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

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::arithmetic_side_effects)]
mod tests {
    use super::{CapWord, Header, Keys, NewHeader, SlotAt};
    use crate::layout::{slot, SLOT_WORDS};
    use crate::mem::{ArrayMem, Fault, Mem, Phys};
    use columen_abi::{ObjectType, Rights};

    const BASE: u64 = 0x10_0000;
    const KEYS: Keys = Keys::new(0x5eed_1234_abcd_ef01);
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
            Header::from_link(&m, Keys::new(1), good),
            Err(Fault::NotAnObject(cnode.at()))
        );
        m.store(cnode.at().word(2).unwrap(), 8).unwrap();
        assert_eq!(
            Header::from_link(&m, KEYS, good),
            Err(Fault::NotAnObject(cnode.at()))
        );
        m.store(cnode.at().word(2).unwrap(), 7).unwrap();
        assert_eq!(Header::from_link(&m, KEYS, good), Ok(cnode));
        // A kind no code writes.
        let w0 = m.load(cnode.at()).unwrap();
        m.store(cnode.at(), w0 | (63 << 58)).unwrap();
        assert_eq!(cnode.kind(&m), Err(Fault::Corrupt(cnode.at())));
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
}
