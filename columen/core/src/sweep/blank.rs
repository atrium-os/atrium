//! Words that say nothing hold nothing: what an object's kind or state
//! gives no meaning to is zero, so that nothing is left there of what
//! was, and no entry of a page table leads to memory no mapping is of.

use columen_abi::ObjectType;

use super::{add, must, spare, Check, Rule};
use crate::frames::shape;
use crate::handle::{CapWord, Header, SlotAt};
use crate::kernel::Kernel;
use crate::layout::{header, sched, slot, thread, ADDRESS};
use crate::mem::{Fault, Mem, Phys};
use crate::pte::{KERNEL_HALF, KERNEL_HALF_MARK, TABLE_ENTRIES, USED};

impl<M: Mem> Kernel<M> {
    /// The word `n` of the header or slot at `at`.
    pub(super) fn word_at(&self, at: Phys, n: u64) -> Result<u64, Fault> {
        self.mem
            .load(at.word(n).ok_or(Fault::BadAddress(at.raw()))?)
    }

    /// The words of a header that its kind needs for nothing, and the
    /// marks only another kind or state has.
    pub(super) fn sweep_blank_header(&self, h: Header) -> Check {
        let kind = h.kind(&self.mem)?;
        let dying = h.is_dying(&self.mem)?;
        let word = |n| self.word_at(h.at(), n);
        let (a, b, c) = (
            word(header::KIND_A)?,
            word(header::KIND_B)?,
            word(header::KIND_C)?,
        );
        let blank = match kind {
            // The list it is on or the root of, while it is destroyed.
            ObjectType::CNode | ObjectType::Thread | ObjectType::Endpoint => {
                (dying && spare(a, &[ADDRESS, header::ROOT]) == 0) || (a, b, c) == (0, 0, 0)
            }
            ObjectType::Reply | ObjectType::Notification => (a, b, c) == (0, 0, 0),
            ObjectType::SchedContext => {
                let fields = [ADDRESS, header::HAS_TIME, header::SCHED_CORE];
                (b, c) == (0, 0) && spare(a, &fields) == 0
            }
            // A link and the stamp of what it leads to.
            ObjectType::AddressSpace | ObjectType::Device => {
                c == 0 && (a != 0 || b == 0) && spare(a, &[ADDRESS]) == 0
            }
            ObjectType::DmaDomain => (a != 0 || b == 0) && spare(a, &[ADDRESS]) == 0,
            ObjectType::Frame => {
                let published = header::PUBLISHED.get(b);
                // The kernel's own page was made from nothing.
                let own = published == 0 || h.parent(&self.mem, self.keys)?.is_none();
                own && spare(b, &[header::PUBLISHED, header::EXECUTORS]) == 0 && c == 0
            }
            ObjectType::IrqHandler => c == 0,
            ObjectType::Untyped => !h.is_device(&self.mem)? || b == 0,
            ObjectType::PageTable => true,
            // The control objects, which are only names.
            _ => (a, b, c) == (0, 0, 0),
        };
        let marks = word(header::PARENT)?;
        let parked = header::PARKED.get(marks) != 0;
        let sealed = header::SEALED.get(marks) != 0;
        must(
            blank && (dying || !parked) && (kind == ObjectType::Frame || !sealed),
            Rule::Blank,
            h.at(),
        )
    }

    /// The words of an occupied slot that its capability needs for
    /// nothing: those of a mapping it has not made, of a grant it does
    /// not have, of the husk beside what is not being destroyed.
    pub(super) fn sweep_blank_slot(&self, s: SlotAt, cap: &CapWord) -> Check {
        let word = |n| self.word_at(s.at(), n);
        let used = if s.holder(&self.mem, self.keys)?.is_some() {
            1
        } else {
            match cap.kind {
                ObjectType::Frame if s.mapping(&self.mem)?.is_some() => 4,
                ObjectType::ExecGrant if s.grant(&self.mem)?.is_some() => 2,
                _ => 0,
            }
        };
        let mut left = 0;
        for n in slot::KIND_A.saturating_add(used)..slot::PEER {
            left |= word(n)?;
        }
        if used == 4 {
            let fields = [ADDRESS, slot::MAP_DMA, slot::MAP_UNCACHED];
            left |= spare(word(slot::MAP_SPACE)?, &fields);
        }
        if cap.device.is_some() {
            let fields = [ADDRESS, slot::DEVICE_SIZE, slot::DEVICE_FRAME];
            left |= spare(word(slot::DEVICE_PLACE)?, &fields);
        }
        // A link ends at the address, but for the mark of one that
        // leads up.
        let mut beside = 0;
        for n in [slot::PREV, slot::NEXT] {
            let link = word(n)?;
            beside |= match ADDRESS.get(link) {
                0 => link,
                _ => spare(link, &[ADDRESS, slot::IS_PARENT]),
            };
        }
        for n in [slot::FIRST_CHILD, slot::LAST_CHILD] {
            beside |= spare(word(n)?, &[ADDRESS]);
        }
        // Nobody revokes here, and it is no root's husk.
        let idle = cap.revoking || word(slot::REVOKER)? == 0;
        let ends = matches!(cap.kind, ObjectType::Frame | ObjectType::ExecGrant);
        must(
            (left, beside) == (0, 0)
                && idle
                && (ends || cap.device.is_some() || word(slot::PEER)? == 0),
            Rule::Blank,
            s.at(),
        )
    }

    /// The links of a queue or a tree it is not in. A queue of ready
    /// threads is a row, and an endpoint's a tree.
    pub(super) fn sweep_blank_thread(
        &self,
        t: Header,
        timed: bool,
        (in_line, ready): (bool, bool),
    ) -> Check {
        let mut left = 0;
        if !timed {
            for n in [thread::TIMER_LEFT, thread::TIMER_RIGHT, thread::TIMER_UP] {
                left |= self.thread_load(t, n)?;
            }
            let word = self.thread_load(t, thread::TIMER)?;
            left |= thread::TIMER_HEIGHT.get(word) | thread::TIMER_CORE.get(word);
        }
        if !in_line {
            left |= self.thread_load(t, thread::QUEUE_UP)?;
            if !ready {
                left |= self.thread_load(t, thread::QUEUE_PREV)?;
                left |= self.thread_load(t, thread::QUEUE_NEXT)?;
            }
        }
        let had = [
            (
                thread::RANK,
                &[thread::LEVEL, thread::MOST, thread::TURNS_OWED][..],
            ),
            (
                thread::TIMER,
                &[
                    thread::TIMED,
                    thread::TIMER_CORE,
                    thread::TIMER_HEIGHT,
                    thread::LAST_CORE,
                ],
            ),
            (thread::READY, &[thread::QUEUED, thread::READY_CORE]),
            (
                thread::FAULTS,
                &[
                    thread::FAULT_COUNT,
                    thread::FAULT_WAIT,
                    thread::HEARD,
                    thread::UNTOLD,
                ],
            ),
        ];
        for (n, fields) in had {
            left |= spare(self.thread_load(t, n)?, fields);
        }
        must(left == 0, Rule::Blank, t.at())
    }

    /// The links of the tree of deadlines it is not in.
    pub(super) fn sweep_blank_sched(&self, s: Header, timed: bool) -> Check {
        let mut left = 0;
        if !timed {
            for n in [sched::TIMER_LEFT, sched::TIMER_RIGHT, sched::TIMER_UP] {
                left |= self.sched_load(s, n)?;
            }
            let word = self.sched_load(s, sched::TIMER)?;
            left |= thread::TIMER_HEIGHT.get(word) | thread::TIMER_CORE.get(word);
        }
        let word = self.sched_load(s, sched::TIMER)?;
        let fields = [
            sched::TIMED,
            thread::TIMER_CORE,
            thread::TIMER_HEIGHT,
            sched::SLICED,
            sched::PERIOD_RUNS,
            sched::FIRST,
            sched::RESTS,
            sched::TURNS_OWED,
            sched::CUT_LEFT,
        ];
        left |= spare(word, &fields);
        must(left == 0, Rule::Blank, s.at())
    }

    /// A table has an entry for each page a mapping put there and for
    /// each table installed in it, and for nothing else but the
    /// kernel's own half: each of those is compared with its mapping,
    /// so that as many entries are the same ones.
    pub(super) fn sweep_entries(&self, h: Header, pages: u32, tables: u32) -> Check {
        // The word beside entry 256 is a link in a table that lies below
        // another: only a top table, or one that is in none, has the
        // half.
        let half = h.below(&self.mem, KERNEL_HALF)? == KERNEL_HALF_MARK;
        let lower = h.place(&self.mem)?.is_some_and(|p| p.level != 1);
        must(!(half && lower), Rule::Blank, h.at())?;
        let end = if half { KERNEL_HALF } else { TABLE_ENTRIES };
        // Beside the kernel's entries only the first word says anything.
        for n in 1..if half { KERNEL_HALF } else { 0 } {
            let i = n.saturating_add(KERNEL_HALF);
            must(h.below(&self.mem, i)? == 0, Rule::Blank, h.at())?;
        }
        for n in 0..if half { KERNEL_HALF } else { 0 } {
            // The one the hardware layer made at boot, but for what the
            // processor marks in either.
            let boot = match self.kernel_half {
                Some(half) => self.word_at(half, n)?,
                None => 0,
            };
            let entry = h.entry(&self.mem, n.saturating_add(KERNEL_HALF))?;
            must((entry ^ boot) & !USED == 0, Rule::Mapping, h.at())?;
        }
        let (mut entries, mut below) = (0, 0);
        for n in 0..end {
            add(&mut entries, u32::from(h.entry(&self.mem, n)? != 0));
            add(&mut below, u32::from(h.below(&self.mem, n)? != 0));
        }
        must(
            below == tables && Some(entries) == pages.checked_add(tables),
            Rule::Blank,
            h.at(),
        )
    }

    /// How many entries a mapping made through this capability has.
    pub(super) fn pages_of(&self, cap: &CapWord) -> Result<u32, Fault> {
        let bits = match cap.device {
            None => cap.object.bits(&self.mem)?,
            Some(place) => place.bits,
        };
        let corrupt = Fault::Corrupt(cap.object.at());
        let (_, pages) = shape(bits).ok_or(corrupt)?;
        u32::try_from(pages).map_err(|_| corrupt)
    }
}
