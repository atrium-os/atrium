//! What the sweep of the checking build (design §4w) asks of each
//! core's block: its queues, its timer, what it runs and its record.

use columen_abi::{Access, ObjectType, MAX_TABLE_LEVELS};

use crate::cores::What;
use crate::handle::{Header, SlotAt};
use crate::irq::{MOST_UNANSWERED, NO_VECTOR};
use crate::kernel::Kernel;
use crate::layout::{core_block as cb, handler, slot, ADDRESS};
use crate::mem::{Fault, Mem, Phys};
use crate::object::IrqState;
use crate::pte;
use crate::rank::MOST_LEVEL;
use crate::sweep::{must, spare, Check, Rule, Swept};
use crate::tree::MOST_HEIGHT;

impl<M: Mem> Kernel<M> {
    /// What every core runs, alone: that no core goes on with a thread
    /// whose stop is done and which it has nothing left to answer for.
    /// Small enough to be asked at every entry, where the whole sweep
    /// is made at one of many, and the core may have come in and
    /// stopped by then.
    ///
    /// # Errors
    /// The first rule found broken, and where.
    pub fn sweep_runs(&self) -> Result<(), crate::sweep::Broken> {
        for core in self.telling() {
            self.sweep_run(core, self.block(core)?)?;
        }
        Ok(())
    }

    pub(crate) fn sweep_cores(
        &self,
        boot: impl Iterator<Item = Phys> + Clone,
        swept: &Swept,
    ) -> Check {
        let (mut ready, mut timed) = (0u32, 0u32);
        for core in self.telling() {
            let block = self.block(core)?;
            self.sweep_queues(core, block, &mut ready)?;
            self.sweep_run(core, block)?;
            self.sweep_loaded(core, block)?;
            self.sweep_record(core, block)?;
            self.sweep_vectors(core, block)?;
            timed = timed.saturating_add(self.sweep_timer(core, block)?);
            // Time without an end on this core.
            let mut endless = 0u64;
            self.each_object(boot.clone(), &mut |h| {
                if h.kind(&self.mem)? == ObjectType::SchedContext
                    && self.endless_of(h)? == Some(core)
                {
                    endless = endless.saturating_add(1);
                }
                Ok(())
            })?;
            must(self.endless_on(core)? == endless, Rule::Counts, block)?;
        }
        let Some(first) = self.cores.map(|c| c.base) else {
            return Ok(());
        };
        must(ready == swept.ready, Rule::Ready, first)?;
        must(timed == swept.timed, Rule::Timer, first)
    }

    /// A level is marked if and only if its queue has a first and a
    /// last thread, and the one leads to the other.
    fn sweep_queues(&self, core: u32, block: Phys, ready: &mut u32) -> Check {
        let levels = self.block_word(block, cb::READY_LEVELS)?;
        for level in 0..=MOST_LEVEL {
            let marked = levels.checked_shr(u32::from(level)).unwrap_or(0) & 1 != 0;
            let first = self.ready_end(block, core, level, false)?;
            let last = self.ready_end(block, core, level, true)?;
            must(
                first.is_some() == marked && last.is_some() == marked,
                Rule::Ready,
                block,
            )?;
            // Each thread names the one before it (`sweep_ready`), so
            // the way from one that has none before it ends.
            let mut at = first;
            if let Some(t) = first {
                let before = t.queued_beside(&self.mem, self.keys, false)?;
                must(before.is_none(), Rule::Ready, t.at())?;
            }
            let mut end = None;
            while let Some(t) = at {
                *ready = ready.saturating_add(1);
                end = Some(t);
                at = t.queued_beside(&self.mem, self.keys, true)?;
            }
            must(end == last, Rule::Ready, block)?;
        }
        Ok(())
    }

    /// The first of the core's deadlines is the leftmost of its tree;
    /// how many the tree has.
    fn sweep_timer(&self, core: u32, block: Phys) -> Result<u32, crate::sweep::Broken> {
        let root = self.block_word(block, cb::TIMER_ROOT)?;
        let first = self.block_word(block, cb::TIMER_FIRST)?;
        if root == 0 {
            must(first == 0, Rule::Timer, block)?;
            return Ok(0);
        }
        // Down to the leftmost, then from each to the next in order.
        let corrupt = Fault::Corrupt(block);
        let mut at = root;
        for _ in 0..MOST_HEIGHT {
            match self.timer_links(at, core)?.0 {
                0 => break,
                left => at = left,
            }
        }
        must(at == first, Rule::Timer, block)?;
        let mut n = 1u32;
        loop {
            let (_, right, mut up) = self.timer_links(at, core)?;
            if right == 0 {
                // Up to the first above that this lies to the left of.
                let mut from = at;
                for _ in 0..MOST_HEIGHT {
                    if up == 0 || self.timer_links(up, core)?.0 == from {
                        break;
                    }
                    (from, up) = (up, self.timer_links(up, core)?.2);
                }
                if up == 0 {
                    return Ok(n);
                }
                at = up;
            } else {
                at = right;
                for _ in 0..MOST_HEIGHT {
                    match self.timer_links(at, core)?.0 {
                        0 => break,
                        left => at = left,
                    }
                }
            }
            n = n.checked_add(1).ok_or(corrupt)?;
        }
    }

    /// What the core runs is a thread, in a space, that no other core
    /// runs or has the registers of; if it can no longer run there, the
    /// core has been told, or finds it at its next look.
    fn sweep_run(&self, core: u32, block: Phys) -> Check {
        // Names are written and taken away whole.
        let runs = self.block_word(block, cb::RUN_THREAD)? != 0;
        for n in [
            cb::RUN_THREAD,
            cb::RUN_SPACE,
            cb::RUN_ROOT,
            cb::RUN_SCHED,
            cb::REGISTERS,
            cb::COUNT_SCHED,
            cb::COUNT_CUT,
        ] {
            let at = self.block_word(block, n)?;
            let born = self.block_word(block, n.saturating_add(1))?;
            let of_run = !matches!(n, cb::REGISTERS | cb::COUNT_SCHED | cb::COUNT_CUT);
            must(
                (at == 0) == (born == 0) && born < self.clock() && (runs || !of_run || at == 0),
                Rule::Core,
                block,
            )?;
        }
        must(
            self.block_word(block, cb::SERIAL)? <= self.posted,
            Rule::Core,
            block,
        )?;
        let owner = self.registers_of(block)?;
        if let Some(r) = self.run_of(block)? {
            let t = Header::lookup(&self.mem, self.keys, r.thread.0, r.thread.1)?;
            let is = match t {
                Some(t) => t.kind(&self.mem)? == ObjectType::Thread,
                None => false,
            };
            must(is && owner == Some(r.thread), Rule::Core, block)?;
            // Who owes what it counts is who the thread goes on for,
            // unless it has been told that the thread's time went.
            let counted = self.pair(block, cb::COUNT_SCHED)?;
            must(
                self.pair(block, cb::COUNT_CUT)? == self.cut_owner(r.thread, counted)?
                    || self.has_record(block)?
                    || self.told_of(core, r.thread)?,
                Rule::Core,
                block,
            )?;
            // By a reading of the records of its own: a call that took
            // an answered record for one still to come would tell the
            // core nothing, and be believed here too.
            must(
                self.still_runs(core, r)? || self.told_of(core, r.thread)?,
                Rule::Core,
                block,
            )?;
        }
        if let Some((at, born)) = owner {
            let t = Header::lookup(&self.mem, self.keys, at, born)?;
            must(t.is_some(), Rule::Core, block)?;
            for other in self.telling() {
                must(
                    other == core || self.registers_of(self.block(other)?)? != owner,
                    Rule::Core,
                    block,
                )?;
            }
        }
        // It counts a wait only while it waits in a call.
        must(
            self.block_word(block, cb::WAITS_FROM)? == 0 || self.has_record(block)?,
            Rule::Core,
            block,
        )
    }

    /// What the core has loaded and goes on using with no lock is there
    /// for as long as it does: each object is one that capabilities
    /// name, or one that a record names which this core has yet to
    /// answer. Those are the thread it runs, the address space and the
    /// top table it runs it in, and the thread whose registers it has.
    fn sweep_loaded(&self, core: u32, block: Phys) -> Check {
        for (n, kind) in [
            (cb::RUN_THREAD, ObjectType::Thread),
            (cb::RUN_SPACE, ObjectType::AddressSpace),
            (cb::RUN_ROOT, ObjectType::PageTable),
            (cb::REGISTERS, ObjectType::Thread),
        ] {
            let at = self.block_word(block, n)?;
            let born = self.block_word(block, n.saturating_add(1))?;
            if at == 0 {
                continue;
            }
            let Some(h) = Header::lookup(&self.mem, self.keys, at, born)? else {
                return must(false, Rule::Core, block);
            };
            // A thread that no longer runs may be part of the way
            // through its destruction for as long as a slot still has
            // it. The destruction ends by taking that last capability,
            // and there it is named, which holds its memory.
            let dying = h.is_dying(&self.mem)? && n != cb::REGISTERS;
            let lives = h.caps(&self.mem)? != 0 && !dying;
            must(
                h.kind(&self.mem)? == kind && (lives || self.told_of(core, (at, born))?),
                Rule::Core,
                block,
            )?;
        }
        Ok(())
    }

    /// Whether a record this core has yet to answer names the object.
    fn told_of(&self, core: u32, name: (u64, u64)) -> Result<bool, Fault> {
        for other in self.telling() {
            let block = self.block(other)?;
            let waiting = self.block_word(block, cb::WAITING)?;
            if waiting.checked_shr(core).unwrap_or(0) & 1 == 0 {
                continue;
            }
            let state = self.block_word(block, cb::STATE)?;
            for i in 0..cb::ENTRIES.get(state) {
                let e = self.entry(block, i)?;
                if (e.object, e.born) == name {
                    return Ok(true);
                }
            }
            for i in 0..cb::THREADS.get(state) {
                if self.thread_name(block, i)? == name {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// The record waits for parties there are and says nothing past
    /// its entries and its names; without one, nothing at all. What is
    /// a yes or a no is one of the two, and an idle core runs nothing.
    fn sweep_record(&self, core: u32, block: Phys) -> Check {
        let config = self.cores.ok_or(Fault::Corrupt(block))?;
        let state = self.block_word(block, cb::STATE)?;
        let parties = 1u64
            .checked_shl(u32::from(config.cores))
            .map_or(u64::MAX, |n| n.saturating_sub(1));
        let waiting = self.block_word(block, cb::WAITING)?;
        let none = !self.has_record(block)?;
        // Whoever has yet to answer was told by a record that was
        // posted, never by the core itself, and the IOMMU only of what
        // is a device's.
        let own = 1u64.checked_shl(core).unwrap_or(0);
        let posted = self.block_word(block, cb::SERIAL)? != 0 && cb::THEN.get(state) != 0;
        let device = cb::IOMMU.get(waiting) == 0 || cb::DEVICE.get(state) != 0;
        must(
            (waiting == 0 || posted) && waiting & own == 0 && device,
            Rule::Core,
            block,
        )?;
        // Whether the registers it was asked for are still there is
        // not judged: a core that comes in by itself lets them go
        // with its answer, and the interrupt that asked comes after.
        must(
            cb::IOMMU.set(waiting, 0).unwrap_or(waiting) & !parties == 0
                && (!none || self.block_word(block, cb::SERIAL)? == 0),
            Rule::Core,
            block,
        )?;
        let entries = cb::ENTRIES.get(state).saturating_mul(cb::ENTRY_WORDS);
        let names = cb::THREADS.get(state).saturating_mul(cb::NAME_WORDS);
        let past_entries = cb::FIRST_ENTRY.saturating_add(entries)..config.first_name();
        let past_names = config.first_name().saturating_add(names)..config.first_vector();
        for i in 0..cb::ENTRIES.get(state) {
            self.sweep_entry(block, i)?;
        }
        for i in 0..cb::THREADS.get(state) {
            let (at, born) = self.thread_name(block, i)?;
            let named = Header::lookup(&self.mem, self.keys, at, born)?;
            let named = named.map(|t| t.kind(&self.mem)).transpose()?;
            must(named == Some(ObjectType::Thread), Rule::Core, block)?;
        }
        let mut left = 0;
        for n in past_entries.chain(past_names) {
            left |= self.block_word(block, n)?;
        }
        for n in [cb::STARTED, cb::IDLE, cb::ASKED] {
            left |= self.block_word(block, n)? & !1;
        }
        let idle = self.block_word(block, cb::IDLE)? != 0;
        let runs = self.block_word(block, cb::RUN_THREAD)? != 0;
        must(left == 0 && !(idle && runs), Rule::Core, block)
    }

    /// An entry of a record names an object there is, since the record
    /// holds it, of the kind the entry says; and says what one of that
    /// kind has and no more.
    fn sweep_entry(&self, block: Phys, i: u64) -> Check {
        let at = Self::entry_at(block, i)?;
        let e = self.entry(block, i)?;
        let object = Header::lookup(&self.mem, self.keys, e.object, e.born)?;
        let object = object.ok_or(Fault::Corrupt(at))?;
        let kind = object.kind(&self.mem)?;
        let device = kind == ObjectType::Untyped && object.is_device(&self.mem)?;
        let (of_kind, bare) = match e.what {
            What::Mapping => (device || kind == ObjectType::Frame, false),
            What::Table => (kind == ObjectType::PageTable, true),
            What::Space => (
                kind == if e.dma {
                    ObjectType::DmaDomain
                } else {
                    ObjectType::AddressSpace
                },
                true,
            ),
            What::Handler => (kind == ObjectType::IrqHandler, true),
        };
        let says = if bare {
            let none = (e.space, e.space_born, e.bits, e.device) == (0, 0, 0, 0);
            // A table that was reached left a place: an aligned range
            // of addresses, as many as go through a table of one of
            // the levels. One that was not has none.
            let range = 1u64
                .checked_shl(u32::from(e.bits))
                .and_then(|n| n.checked_sub(1));
            let left = e.what == What::Table
                && e.space != 0
                && e.space_born < self.clock()
                && (1..=MAX_TABLE_LEVELS).any(|l| pte::table_bits(l) == Some(e.bits))
                && range.is_some_and(|r| e.vaddr & r == 0)
                && e.vaddr >> 48 == 0
                && e.device == 0;
            // From what a handler was unbound is in the word of the
            // address.
            !e.placed
                && e.access == Access::Read
                && (left || none && (e.vaddr != 0) == (e.what == What::Handler))
        } else {
            let place = slot::DEVICE_SIZE.get(e.device);
            let bits = match device {
                true => slot::DEVICE_FRAME.get(e.device).saturating_mul(place),
                false => u64::from(object.bits(&self.mem)?),
            };
            e.space != 0
                && e.space_born < self.clock()
                && u64::from(e.bits) == bits
                && device == (e.device != 0)
                && (e.placed || e.vaddr == 0)
        };
        // Nothing in the bits no field has.
        let (first, space) = (
            self.block_word(at, cb::OBJECT)?,
            self.block_word(at, cb::IN_SPACE)?,
        );
        let fields = [
            ADDRESS,
            cb::WHAT,
            cb::ACCESS,
            cb::DMA,
            cb::PLACED,
            cb::HOLDS,
        ];
        let past = spare(first, &fields) | spare(space, &[ADDRESS, cb::SIZE_BITS]);
        must(of_kind && says && past == 0, Rule::Core, at)
    }

    /// A handler a vector names is bound to that vector of this core.
    fn sweep_vectors(&self, core: u32, block: Phys) -> Check {
        for vector in 0..self.handler_vectors() {
            let Some((at, born)) = self.vector_names(core, vector)? else {
                // Nothing is named, not even half.
                let born = self.block_word(self.vector_at(core, vector)?, 1)?;
                must(born == 0, Rule::Core, block)?;
                continue;
            };
            must(born < self.clock(), Rule::Core, block)?;
            let Some(h) = Header::lookup(&self.mem, self.keys, at, born)? else {
                continue;
            };
            let there = match h.irq(&self.mem)? {
                Some(i) => u32::from(i.core) == core && i.vector == vector,
                None => true,
            };
            must(there, Rule::Core, block)?;
        }
        Ok(())
    }

    /// The handler a group names for what the IOMMU refuses it is
    /// there, and bound to that.
    pub(crate) fn sweep_hears(&self, n: u16) -> Check {
        let Some((at, born)) = self.hears(n)? else {
            return Ok(());
        };
        let named = Header::lookup(&self.mem, self.keys, at, born)?;
        let bound = match named {
            Some(h) => h.irq(&self.mem)?,
            None => None,
        };
        let place = Phys::new(at).ok_or(Fault::BadAddress(at))?;
        must(
            bound.is_some_and(|i| i.of_refusals() && i.group == n),
            Rule::Core,
            place,
        )
    }

    /// A bound handler has its copy of its device's capability, and is
    /// the one its vector names; only one that is bound and has
    /// somebody to tell has arrivals nobody answered.
    pub(crate) fn sweep_handler(&self, h: Header) -> Check {
        let own = |index| self.cap(SlotAt::in_handler(&self.mem, h, index)?);
        let (device, listener) = (own(handler::DEVICE)?, own(handler::NOTIFICATION)?);
        let irq = h.irq(&self.mem)?;
        if let Some(i) = irq {
            let group = device.and_then(|d| self.groups?.group_of(d.object.at()));
            must(
                h.caps(&self.mem)? != 0
                    && group == Some(i.group)
                    && (!i.of_line() || (i.count == 1 && self.is_line(i.group, i.index)?))
                    && match i.of_refusals() {
                        true => {
                            (i.count, i.core, i.vector) == (1, 0, NO_VECTOR)
                                && self.hears(i.group)? == Some(self.stamped(h)?)
                        }
                        false => {
                            self.vector_names(u32::from(i.core), i.vector)?
                                == Some(self.stamped(h)?)
                        }
                    },
                Rule::Core,
                h.at(),
            )?;
        }
        let state = h.irq_state(&self.mem)?;
        let tells = irq.is_some() && listener.is_some();
        must(
            (tells || state == IrqState::default())
                && (state.pending || (!state.stormed && state.arrivals == 0))
                && match irq.is_some_and(|i| i.of_line()) {
                    true => state.arrivals == 0 && state.stormed == state.pending,
                    false => state.stormed == (state.arrivals >= MOST_UNANSWERED),
                },
            Rule::Core,
            h.at(),
        )
    }

    /// How many records hold the object: one hold for each that names
    /// it, however often.
    pub(crate) fn held_by_records(&self, h: Header) -> Result<u32, Fault> {
        let me = self.stamped(h)?;
        let mut n = 0u32;
        for core in self.telling() {
            let block = self.block(core)?;
            let state = self.block_word(block, cb::STATE)?;
            for i in 0..cb::ENTRIES.get(state) {
                let e = self.entry(block, i)?;
                if e.holds && (e.object, e.born) == me {
                    n = n.saturating_add(1);
                }
            }
            for i in 0..cb::THREADS.get(state) {
                if self.thread_name(block, i)? == me {
                    n = n.saturating_add(1);
                }
            }
        }
        Ok(n)
    }
}
