//! Capabilities: the rows and the levels of the derivation tree, what
//! a slot holds, mappings, and destructions in progress.

use columen_abi::{Access, ObjectType, Rights, MAX_TABLE_LEVELS};

use super::{add, must, Check, Rule, Swept};
use crate::frames::shape;
use crate::handle::{CapWord, GrantFor, Header, SlotAt};
use crate::kernel::{has, Kernel, MAX_DEPTH, PAGE_BITS};
use crate::layout::{handler, header, slot, thread, SLOT_WORDS};
use crate::mem::{Fault, Mem};
use crate::numbers::take;
use crate::ports;
use crate::pte::{Architecture, Format};

impl<M: Mem> Kernel<M> {
    pub(super) fn sweep_slots(&self, h: Header, swept: &mut Swept) -> Check {
        self.each_slot(h, &mut |index, s| match self.cap(s)? {
            None => self.sweep_empty(h, s, index),
            Some(cap) => {
                add(&mut swept.caps, 1);
                self.sweep_place(h, index, s, &cap)?;
                self.sweep_cap(s, &cap)?;
                self.sweep_blank_slot(s, &cap)?;
                self.sweep_row(s, &cap, swept)?;
                self.sweep_mapping(s, &cap)
            }
        })
    }

    /// Nothing is left of what a slot held, but for the husk, which is
    /// a word of the kernel's own slot while that is empty and its
    /// object is being destroyed.
    fn sweep_empty(&self, h: Header, s: SlotAt, index: u32) -> Check {
        let dying = h.is_dying(&self.mem)?;
        for n in 0..SLOT_WORDS {
            let husk = dying && index == 0 && n == slot::HUSK;
            must(husk || self.word(s, n)? == 0, Rule::Slot, s.at())?;
        }
        Ok(())
    }

    /// The capability is one that this place holds: in a CNode any
    /// that says it is in no thread and no handler; in the kernel's own
    /// slot the zombie of the object itself; in a thread's and a
    /// handler's the kinds they have, with no more rights than those
    /// are given and with nothing derived.
    fn sweep_place(&self, h: Header, index: u32, s: SlotAt, cap: &CapWord) -> Check {
        let holder = s.holder(&self.mem, self.keys)?;
        let kind = h.kind(&self.mem)?;
        if index == 0 {
            return must(cap.zombie && cap.object == h, Rule::Slot, s.at());
        }
        let is = |k: ObjectType, rights: Rights| cap.kind == k && has(rights, cap.rights);
        let both = Rights::READ.union(Rights::WRITE);
        let own = match (kind, index) {
            (ObjectType::CNode, _) => return must(holder.is_none(), Rule::Slot, s.at()),
            (ObjectType::Thread, thread::SPACE) => {
                is(ObjectType::AddressSpace, both) && !cap.zombie
            }
            (ObjectType::Thread, thread::ROOT) => is(ObjectType::CNode, both),
            (ObjectType::Thread, thread::BUFFER) => {
                is(ObjectType::Frame, both)
                    && cap.device.is_none()
                    && cap.object.bits(&self.mem)? == PAGE_BITS
                    && !cap.object.is_published(&self.mem)?
            }
            (ObjectType::Thread, thread::FAULT) => is(ObjectType::Endpoint, Rights::WRITE),
            (ObjectType::Thread, thread::BOUND) => {
                is(ObjectType::Notification, Rights::READ) && !cap.zombie
            }
            (ObjectType::IrqHandler, handler::DEVICE) => is(ObjectType::Device, both),
            (ObjectType::IrqHandler, handler::NOTIFICATION) => is(ObjectType::Notification, both),
            _ => false,
        };
        // A zombie has let go of the thread it was in: it only lies
        // there until its object is gone.
        let held = holder == Some(h) || (cap.zombie && holder.is_none());
        must(
            own && held && !cap.revoking && self.first(s)?.is_none(),
            Rule::Slot,
            s.at(),
        )
    }

    /// Stamps, the badge, the zombie and the revoke of one capability.
    fn sweep_cap(&self, s: SlotAt, cap: &CapWord) -> Check {
        let mark = self.word(s, slot::MARK)?;
        must(
            s.born(&self.mem)? < self.clock() && mark < self.clock() && self.depth(s)? <= MAX_DEPTH,
            Rule::Stamp,
            s.at(),
        )?;
        let badge = s.badge(&self.mem)?;
        must(ports::badge_stands(cap.kind, badge), Rule::Derived, s.at())?;
        // One of a destruction's own capabilities, or none.
        let root = cap.object.is_dying(&self.mem)?
            && cap.object.zombie_slot(&self.mem, self.keys)? == Some(s);
        must(
            cap.zombie == root && !(cap.zombie && self.first(s)?.is_some()),
            Rule::Zombie,
            s.at(),
        )?;
        let revoker = match cap.zombie {
            true => None,
            false => s.revoker(&self.mem, self.keys)?,
        };
        let named = match revoker {
            None => true,
            Some(t) => {
                cap.revoking
                    && t.revoking(&self.mem, self.keys)? == Some(s)
                    && self.can_run(t)?
                    && self.thread_space(t)?.is_some()
            }
        };
        must(
            named
                && cap.revoking == (mark != 0)
                && !(cap.revoking && !has(cap.rights, Rights::REVOKE)),
            Rule::Revoke,
            s.at(),
        )
    }

    /// The row the capability begins, if it is the first one that
    /// nothing is above, and the row of those derived from it: each
    /// slot of a row names the one before it, so no row leads back
    /// into itself, and the last leads where the first came from.
    fn sweep_row(&self, s: SlotAt, cap: &CapWord, swept: &mut Swept) -> Check {
        let links = self.links(s)?;
        if links.prev.is_none() {
            let made = cap.object.parent(&self.mem, self.keys)?.is_some();
            // What was made from memory hangs under a capability, so
            // that a revoke reaches it; a zombie may outlast that.
            must(!made || cap.zombie, Rule::Row, s.at())?;
            self.along(s, None, swept, &mut |_, _| Ok(()))?;
        }
        must(
            links.first_child.is_some() == links.last_child.is_some(),
            Rule::Row,
            s.at(),
        )?;
        let Some(first) = links.first_child else {
            return Ok(());
        };
        must(
            self.links(first)?.prev == Some((s, true)),
            Rule::Row,
            first.at(),
        )?;
        let last = self.along(first, Some(s), swept, &mut |c, below| {
            self.sweep_derived(s, cap, c, below)
        })?;
        must(Some(last) == links.last_child, Rule::Row, last.at())
    }

    /// Go along a row from its first slot to its end, where it leads
    /// up to `parent`, or nowhere for a row that nothing is above.
    fn along(
        &self,
        first: SlotAt,
        parent: Option<SlotAt>,
        swept: &mut Swept,
        each: &mut impl FnMut(SlotAt, &CapWord) -> Check,
    ) -> Result<SlotAt, super::Broken> {
        let mut at = first;
        loop {
            add(&mut swept.in_rows, 1);
            let cap = self.cap(at)?.ok_or(Fault::Corrupt(at.at()))?;
            each(at, &cap)?;
            match self.links(at)?.next {
                Some((next, false)) => {
                    must(
                        self.links(next)?.prev == Some((at, false)),
                        Rule::Row,
                        next.at(),
                    )?;
                    at = next;
                }
                end => {
                    must(end == parent.map(|p| (p, true)), Rule::Row, at.at())?;
                    return Ok(at);
                }
            }
        }
    }

    /// `child` lies below `above`: a narrowed copy of it, or made from
    /// the memory it names.
    fn sweep_derived(&self, above: SlotAt, a: &CapWord, child: SlotAt, c: &CapWord) -> Check {
        must(
            child.born(&self.mem)? > above.born(&self.mem)?
                && self.depth(child)? > self.depth(above)?,
            Rule::Stamp,
            child.at(),
        )?;
        let badge = above.badge(&self.mem)?;
        let copy = c.object == a.object
            && c.kind == a.kind
            && c.device == a.device
            && has(a.rights, c.rights)
            && ports::badge_follows(a.kind, badge, child.badge(&self.mem)?);
        let carved = a.kind == ObjectType::Untyped
            && if c.device.is_some() {
                c.object == a.object
            } else {
                c.object != a.object && self.within(c.object, Some(a.object))?
            };
        must(copy || carved, Rule::Derived, child.at())?;
        // What a grant is bound to, or a ticket for, it passes on.
        if copy && c.kind == ObjectType::ExecGrant {
            let from = above.grant(&self.mem)?;
            must(
                from.is_none() || from == child.grant(&self.mem)?,
                Rule::Derived,
                child.at(),
            )?;
        }
        Ok(())
    }

    /// The mapping made through the capability, and the other end of
    /// one that is run.
    fn sweep_mapping(&self, s: SlotAt, cap: &CapWord) -> Check {
        if cap.kind == ObjectType::ExecGrant {
            if let Some(GrantFor::Frame { at, born }) = s.grant(&self.mem)? {
                if let Some(f) = Header::lookup(&self.mem, self.keys, at, born)? {
                    must(f.is_sealed(&self.mem)?, Rule::Ticket, s.at())?;
                }
            }
            if let Some(frame) = s.peer(&self.mem, self.keys)? {
                let runs = frame.mapping(&self.mem)?;
                must(
                    runs.is_some_and(|r| r.access == Access::Exec),
                    Rule::Mapping,
                    s.at(),
                )?;
            }
            return Ok(());
        }
        if cap.kind != ObjectType::Frame || s.holder(&self.mem, self.keys)?.is_some() {
            return Ok(());
        }
        let peer = s.peer(&self.mem, self.keys)?;
        let Some(r) = s.mapping(&self.mem)? else {
            return must(peer.is_none(), Rule::Mapping, s.at());
        };
        let through = match peer {
            Some(g) => self
                .cap(g)?
                .is_some_and(|g| g.kind == ObjectType::ExecGrant),
            None => false,
        };
        must(
            has(cap.rights, Rights::READ)
                && (r.access != Access::Write || has(cap.rights, Rights::WRITE))
                && !(r.access == Access::Exec && r.dma)
                && r.uncached == cap.device.is_some()
                && !(cap.device.is_some() && (r.dma || r.access == Access::Exec))
                && through == (r.access == Access::Exec)
                && !cap.zombie,
            Rule::Mapping,
            s.at(),
        )?;
        must(
            r.table_born < self.clock() && r.space_born < self.clock(),
            Rule::Stamp,
            s.at(),
        )?;
        // The space is of the kind the mapping says.
        let space = Header::lookup(&self.mem, self.keys, r.space, r.space_born)?;
        if let Some(space) = space {
            let kind = space.kind(&self.mem)?;
            must(
                (kind == ObjectType::DmaDomain) == r.dma
                    && (kind == ObjectType::AddressSpace) != r.dma,
                Rule::Mapping,
                s.at(),
            )?;
        }
        // The table still has what was put there.
        let Some(t) = Header::lookup(&self.mem, self.keys, r.table, r.table_born)? else {
            return Ok(());
        };
        // The way up from the table, if it is whole, ends at that space.
        let mut on = t;
        for _ in 0..MAX_TABLE_LEVELS {
            let Some((up, place)) = self.above(on)? else {
                break;
            };
            on = up;
            if place.level == 1 {
                must(
                    self.stamped(up)? == (r.space, r.space_born),
                    Rule::Mapping,
                    s.at(),
                )?;
                break;
            }
        }
        let f = cap.object;
        let (bits, offset) = match cap.device {
            None => (f.bits(&self.mem)?, 0),
            Some(place) => (place.bits, place.offset),
        };
        let corrupt = Fault::Corrupt(s.at());
        let (level, pages) = shape(bits).ok_or(corrupt)?;
        let body = f
            .body(&self.mem)?
            .raw()
            .checked_add(offset)
            .ok_or(corrupt)?;
        for k in 0..pages {
            let page = k
                .checked_shl(u32::from(PAGE_BITS))
                .and_then(|more| body.checked_add(more))
                .ok_or(corrupt)?;
            let entry = Format::of(r.dma).leaf_entry::<M::Arch>(
                page,
                level,
                r.access == Access::Write,
                r.access == Access::Exec,
                r.uncached,
            );
            let index = r.index.checked_add(k).ok_or(corrupt)?;
            let there = t.entry(&self.mem, index)? & !M::Arch::USED;
            must(there == entry, Rule::Mapping, s.at())?;
        }
        Ok(())
    }

    /// No frame is written and run at once, a sealed one is not
    /// written, and what the kernel publishes is neither.
    pub(super) fn sweep_frame(&self, h: Header) -> Check {
        let written = h.cpu_writers(&self.mem)? != 0 || h.dma_writers(&self.mem)? != 0;
        let run = h.executors(&self.mem)? != 0;
        let sealed = h.is_sealed(&self.mem)?;
        let published = h.is_published(&self.mem)?;
        must(
            !(written && (run || sealed || published)) && !(published && (run || sealed)),
            Rule::Frame,
            h.at(),
        )?;
        // Never made without being zeroed (kernel spec §3.4a).
        must(h.is_zeroed(&self.mem)?, Rule::Frame, h.at())
    }

    /// A space and its top table name each other, and a table lies in
    /// the entry its record says.
    pub(super) fn sweep_table(&self, h: Header, swept: &mut Swept) -> Check {
        if h.kind(&self.mem)? != ObjectType::PageTable {
            if h.kind(&self.mem)? == ObjectType::AddressSpace {
                let number = h.space_number(&self.mem)?;
                let one = number == 0 || take(&mut swept.numbers, number);
                must(one, Rule::Number, h.at())?;
            }
            if let Some(p) = h.trap_page(&self.mem)? {
                must(
                    p.frame != 0 && p.frame_born < self.clock(),
                    Rule::Stamp,
                    h.at(),
                )?;
            }
            let Some(top) = h.top(&self.mem, self.keys)? else {
                return Ok(());
            };
            let place = self.table_place(top)?;
            return must(
                place.is_some_and(|(up, p)| p.level == 1 && up == h) && top.caps(&self.mem)? != 0,
                Rule::Mapping,
                h.at(),
            );
        }
        let Some((up, p)) = self.table_place(h)? else {
            // It is installed nowhere, or what it was installed in is
            // gone.
            let left =
                self.word_at(h.at(), header::PLACE)? | self.word_at(h.at(), header::ABOVE_BORN)?;
            return must(
                h.place(&self.mem)?.is_some() || left == 0,
                Rule::Blank,
                h.at(),
            );
        };
        let there = if p.level == 1 {
            up.top(&self.mem, self.keys)? == Some(h)
        } else {
            {
                let entry = up.entry(&self.mem, p.index)? & !M::Arch::USED;
                let page = h.body(&self.mem)?;
                up.below(&self.mem, p.index)? == h.at().raw()
                    && [Format::Cpu, Format::Iommu]
                        .iter()
                        .any(|f| f.table_entry::<M::Arch>(page, p.level) == Some(entry))
            }
        };
        must(there && h.caps(&self.mem)? != 0, Rule::Mapping, h.at())
    }

    /// An object that is being destroyed is the root of that, with one
    /// capability, its zombie, or on one root's list, with none.
    pub(super) fn sweep_destruction(&self, h: Header, swept: &mut Swept) -> Check {
        if !h.is_dying(&self.mem)? {
            return Ok(());
        }
        // What its destruction has passed is empty, but for its own
        // zombie, which goes last.
        let kind = h.kind(&self.mem)?;
        if matches!(kind, ObjectType::CNode | ObjectType::Thread) {
            for index in 1..=h.scan(&self.mem)? {
                let s = SlotAt::holding(&self.mem, h, index)?.ok_or(Fault::Corrupt(h.at()))?;
                let last = self.cap(s)?.is_none_or(|c| c.zombie);
                must(last, Rule::Zombie, s.at())?;
            }
        }
        must(
            matches!(
                kind,
                ObjectType::CNode | ObjectType::Thread | ObjectType::Endpoint
            ),
            Rule::Zombie,
            h.at(),
        )?;
        let husk = h.husk(&self.mem, self.keys)?;
        let Some(zombie) = h.zombie_slot(&self.mem, self.keys)? else {
            add(&mut swept.members, 1);
            let alone = h.caps(&self.mem)? == 0 && husk.is_none();
            return must(alone, Rule::Zombie, h.at());
        };
        let names = self.cap(zombie)?.is_some_and(|c| c.zombie && c.object == h);
        must(names && h.caps(&self.mem)? == 1, Rule::Zombie, h.at())?;
        if let Some(k) = husk {
            must(k.is_dying(&self.mem)?, Rule::Zombie, k.at())?;
            if k.is_parked(&self.mem)? {
                add(&mut swept.listed, 1);
            }
        }
        // Each member is on one list, so no list is longer than there
        // are objects that die; one that leads back into itself is
        // cut off by that count.
        let mut at = h.head(&self.mem, self.keys)?;
        let mut last = None;
        let mut steps = 0u32;
        while let Some(m) = at {
            add(&mut steps, 1);
            must(
                steps < MOST_MEMBERS
                    && m.is_dying(&self.mem)?
                    && !m.is_parked(&self.mem)?
                    && m.zombie_slot(&self.mem, self.keys)?.is_none(),
                Rule::Zombie,
                m.at(),
            )?;
            last = Some(m);
            at = m.next_member(&self.mem, self.keys)?;
        }
        add(&mut swept.listed, steps);
        must(last == h.tail(&self.mem, self.keys)?, Rule::Zombie, h.at())
    }
}

/// Where a list of members is taken to lead back into itself.
const MOST_MEMBERS: u32 = 1 << 20;
