//! The walk over the memory: every object, from the headers that boot
//! made down through what was made from each untyped object.

use columen_abi::ObjectType;

use super::{must, Check, Rule};
use crate::handle::Header;
use crate::kernel::{Boot, Kernel};
use crate::layout::{HEADER_BYTES, HEADER_WORDS};
use crate::mem::{Fault, Mem, Phys};

impl Boot<'_> {
    /// Where the headers of the objects made at boot are, and the
    /// places of the groups' Device objects, which hold one or
    /// nothing: where a sweep begins.
    pub fn headers(&self) -> impl Iterator<Item = Phys> + Clone + '_ {
        let controls = self.controls;
        let groups = self.groups;
        [
            Some(self.root_header),
            Some(self.untyped_header),
            self.sched_control,
            self.irq_control,
            self.io_ports,
            self.published.map(|p| p.header),
            controls.map(|c| c[0]),
            controls.map(|c| c[1]),
        ]
        .into_iter()
        .flatten()
        .chain(self.devices.iter().map(|d| d.header))
        .chain(self.more.iter().map(|m| m.header))
        .chain(
            groups
                .into_iter()
                .flat_map(|g| (0..g.count).filter_map(move |n| g.header_of(n))),
        )
    }
}

/// An untyped object's range.
struct Range {
    base: u64,
    /// The end of what was handed out.
    used: u64,
    /// Where the lowest header is, and the end of the object.
    headers: u64,
    limit: u64,
}

impl<M: Mem> Kernel<M> {
    /// Each object there is, once.
    pub(crate) fn each_object(
        &self,
        boot: impl Iterator<Item = Phys>,
        f: &mut impl FnMut(Header) -> Check,
    ) -> Check {
        for at in boot {
            let Some(root) = self.header_or_none(at)? else {
                continue;
            };
            must(
                root.parent(&self.mem, self.keys)?.is_none(),
                Rule::Place,
                at,
            )?;
            self.each_within(root, f)?;
        }
        Ok(())
    }

    /// The object and all that was made from it, at whatever remove.
    /// Goes down into an untyped object, along its headers from the
    /// first made, and back up by the parent each header names, which
    /// [`Kernel::next_made`] has compared with where the header lies.
    /// An untyped object is smaller than the one it was made from, so
    /// the way down ends.
    fn each_within(&self, root: Header, f: &mut impl FnMut(Header) -> Check) -> Check {
        let mut at = root;
        loop {
            let within = self.sweep_untyped(at)?;
            f(at)?;
            let mut next = match within {
                Some(range) => self.next_made(at, &range, None)?,
                None => None,
            };
            while next.is_none() {
                if at == root {
                    return Ok(());
                }
                let above = at
                    .parent(&self.mem, self.keys)?
                    .ok_or(Fault::Corrupt(at.at()))?;
                let range = self.range_of(above)?.ok_or(Fault::Corrupt(above.at()))?;
                next = self.next_made(above, &range, Some(at))?;
                at = above;
            }
            if let Some(n) = next {
                at = n;
            }
        }
    }

    /// The header at this place, or `None` for a place that is wiped.
    fn header_or_none(&self, at: Phys) -> Result<Option<Header>, super::Broken> {
        let mut any = 0;
        for n in 0..HEADER_WORDS {
            any |= self
                .mem
                .load(at.word(n).ok_or(Fault::BadAddress(at.raw()))?)?;
        }
        if any == 0 {
            return Ok(None);
        }
        let h = Header::find(&self.mem, self.keys, at)?;
        must(h.is_some(), Rule::Header, at)?;
        Ok(h)
    }

    /// Where an untyped object keeps what; `None` for another kind
    /// and for device memory, in which there is no header.
    fn range_of(&self, u: Header) -> Result<Option<Range>, super::Broken> {
        if u.kind(&self.mem)? != ObjectType::Untyped || u.is_device(&self.mem)? {
            return Ok(None);
        }
        let corrupt = Fault::Corrupt(u.at());
        let base = u.body(&self.mem)?.raw();
        let limit = 1u64
            .checked_shl(u32::from(u.bits(&self.mem)?))
            .and_then(|size| base.checked_add(size))
            .ok_or(corrupt)?;
        let bytes = u.header_bytes(&self.mem)?;
        let used = base.checked_add(u.watermark(&self.mem)?);
        let clean = base.checked_add(u.clean(&self.mem)?);
        let headers = limit.checked_sub(bytes);
        let (Some(used), Some(clean), Some(headers)) = (used, clean, headers) else {
            must(false, Rule::Marks, u.at())?;
            return Err(corrupt.into());
        };
        must(
            clean <= headers && bytes.is_multiple_of(HEADER_BYTES),
            Rule::Marks,
            u.at(),
        )?;
        Ok(Some(Range {
            base,
            used,
            headers,
            limit,
        }))
    }

    /// The first object made from `u`, or the one made after `last`,
    /// that is still there. It lies where it should: in the part that
    /// was handed out, on a multiple of its size, behind the last.
    fn next_made(
        &self,
        u: Header,
        range: &Range,
        last: Option<Header>,
    ) -> Result<Option<Header>, super::Broken> {
        let corrupt = Fault::Corrupt(u.at());
        let mut place = last.map_or(range.limit, |h| h.at().raw());
        let mut beside = true;
        while place > range.headers {
            place = place.checked_sub(HEADER_BYTES).ok_or(corrupt)?;
            let at = Phys::new(place).ok_or(corrupt)?;
            let Some(h) = self.header_or_none(at)? else {
                // One that was made between them is gone, and with it
                // where it ended.
                beside = false;
                continue;
            };
            let bits = h.bits(&self.mem)?;
            let body = h.body(&self.mem)?;
            let end = |h: Header| -> Result<u64, Fault> {
                1u64.checked_shl(u32::from(h.bits(&self.mem)?))
                    .and_then(|size| h.body(&self.mem).ok()?.raw().checked_add(size))
                    .ok_or(corrupt)
            };
            let from = match last {
                Some(l) => end(l)?,
                None => range.base,
            };
            // The first place on its size behind the last one's end, and
            // nothing was handed out behind the last of all.
            let first = 1u64
                .checked_shl(u32::from(bits))
                .and_then(|size| from.checked_next_multiple_of(size));
            must(
                h.parent(&self.mem, self.keys)? == Some(u)
                    && bits <= u.bits(&self.mem)?
                    && (h.kind(&self.mem)? != ObjectType::Untyped || bits < u.bits(&self.mem)?)
                    && !h.is_device(&self.mem)?
                    && body.aligned(u32::from(bits))
                    && first.is_some_and(|first| {
                        body.raw() == first || (!beside && body.raw() > first)
                    })
                    && (end(h)? == range.used || (place > range.headers && end(h)? < range.used)),
                Rule::Place,
                at,
            )?;
            return Ok(Some(h));
        }
        Ok(None)
    }

    /// The marks and the count of an untyped object, before the walk
    /// goes by them, and whether any object is one nobody has.
    fn sweep_untyped(&self, h: Header) -> Result<Option<Range>, super::Broken> {
        let children = h.children(&self.mem)?;
        must(
            h.caps(&self.mem)? != 0
                || h.holds(&self.mem)? != 0
                || h.is_dying(&self.mem)?
                || children != 0,
            Rule::Leak,
            h.at(),
        )?;
        let Some(range) = self.range_of(h)? else {
            return Ok(None);
        };
        // An object from which nothing is left is whole again.
        must(
            children != 0 || (range.used == range.base && range.headers == range.limit),
            Rule::Marks,
            h.at(),
        )?;
        let mut made = 0u32;
        let mut last = None;
        while let Some(n) = self.next_made(h, &range, last)? {
            super::add(&mut made, 1);
            last = Some(n);
        }
        must(made == children, Rule::Children, h.at())?;
        Ok(Some(range))
    }

    /// Whether the memory between the watermark and the clean mark is
    /// zero: what an object is made of without being zeroed again.
    pub(super) fn sweep_clean(&self, h: Header) -> Check {
        let Some(range) = self.range_of(h)? else {
            return Ok(());
        };
        let clean = h.clean(&self.mem)?;
        let ahead = clean.saturating_sub(h.watermark(&self.mem)?);
        let from = Phys::new(range.used).ok_or(Fault::Corrupt(h.at()))?;
        for n in 0..ahead >> 3 {
            let word = self.mem.load(from.word(n).ok_or(Fault::Corrupt(h.at()))?)?;
            must(word == 0, Rule::Marks, h.at())?;
        }
        Ok(())
    }
}
