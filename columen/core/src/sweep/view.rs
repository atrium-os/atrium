//! The sweep's own reading of a header. The kernel's helpers are right
//! or wrong in the kernel and in a sweep that asks them alike, so what
//! everything else rests on is read here a second time: from the words
//! as the design draws them (core spec §2), with numbers written out,
//! and with none of the fields of `layout.rs`.

use columen_abi::ObjectType;

use super::{must, Check, Rule};
use crate::handle::Header;
use crate::kernel::Kernel;
use crate::mem::Mem;

/// `n` bits of `word` from bit `from` up.
fn cut(word: u64, from: u32, n: u32) -> u64 {
    let above = 64u32.saturating_sub(from.saturating_add(n));
    let word = word.checked_shl(above).unwrap_or(0);
    word.checked_shr(above.saturating_add(from)).unwrap_or(0)
}

/// The sizes an object of this kind can have, as powers of two: the
/// least and the most.
fn sizes(kind: ObjectType) -> (u64, u64) {
    match kind {
        ObjectType::Untyped => (4, 40),
        ObjectType::Frame => (12, 21),
        ObjectType::AddressSpace | ObjectType::DmaDomain => (12, 12),
        ObjectType::PageTable | ObjectType::Thread => (13, 13),
        ObjectType::SchedContext => (7, 7),
        ObjectType::Endpoint => (8, 8),
        ObjectType::Notification => (4, 4),
        ObjectType::IrqHandler => (9, 9),
        // Slots of 128 bytes, two of them to 2^14.
        ObjectType::CNode => (8, 21),
        // What is only a name has its header for a body.
        _ => (6, 6),
    }
}

impl<M: Mem> Kernel<M> {
    /// The header says what the helpers read from it, and nothing that
    /// one of its kind can't: its size is one the kind has, only
    /// untyped memory is a device's, and only that was not zeroed when
    /// it was made.
    pub(super) fn sweep_view(&self, h: Header) -> Check {
        let mem = &self.mem;
        let at = h.at().raw();
        let word = |n| self.word_at(h.at(), n);
        let (first, marks, counts) = (word(0)?, word(1)?, word(3)?);
        let (body, bits, kind) = (cut(first, 0, 52), cut(first, 52, 6), cut(first, 58, 6));
        let mark = |n| cut(marks, n, 1) != 0;
        let helped = h.kind(mem)?;
        let parent = h.parent(mem, self.keys)?.map_or(0, |p| p.at().raw());
        must(
            kind == u64::from(helped.raw())
                && body == h.body(mem)?.raw()
                && bits == u64::from(h.bits(mem)?)
                && cut(marks, 0, 52) == parent
                && mark(52) == h.is_device(mem)?
                && mark(53) == h.is_zeroed(mem)?
                && mark(54) == h.is_dying(mem)?
                && mark(55) == h.is_parked(mem)?
                && (helped != ObjectType::Frame || mark(56) == h.is_sealed(mem)?)
                && cut(marks, 57, 7) == u64::from(h.holds(mem)?)
                && word(2)? == h.born(mem)?
                && cut(counts, 0, 32) == u64::from(h.caps(mem)?)
                && cut(counts, 32, 32) == u64::from(h.revokes(mem)?),
            Rule::Header,
            h.at(),
        )?;
        let (least, most) = sizes(helped);
        let name = matches!(helped, ObjectType::Device) || helped.raw() >= ObjectType::Core.raw();
        let untyped = helped == ObjectType::Untyped;
        // On its size, but for the root CNode, which boot puts on a
        // slot's.
        let on = match helped {
            ObjectType::CNode if parent == 0 => 7,
            _ => h.bits(mem)?.into(),
        };
        must(
            (least..=most).contains(&bits)
                && body.is_multiple_of(1u64.checked_shl(on).unwrap_or(1))
                && (body == at) == name
                && mark(53) != untyped
                && (untyped || !mark(52))
                && !(mark(52) && parent != 0),
            Rule::Header,
            h.at(),
        )
    }
}
