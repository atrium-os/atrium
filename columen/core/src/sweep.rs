//! The sweep of the checking build (design §4w): one walk over
//! everything the kernel keeps, that asks whether it is whole.
//!
//! A call finds a damaged link only where it passes. The sweep looks
//! at what nobody loads. It starts from the memory: every object's
//! header lies in the untyped object it was made from, in the order in
//! which they were made, so that every object is found whether or not
//! a capability leads to it, and one that nothing accounts for is a
//! leak. It reads and never writes, needs no memory of its own and does
//! not recurse. It says that the state is whole, not that it is the
//! right one: that is the comparison with the model.

use columen_abi::ObjectType;

use crate::handle::{Header, SlotAt};
use crate::kernel::Kernel;
use crate::layout::Field;
use crate::mem::{Fault, Mem, Phys};

mod blank;
mod counts;
mod memory;
mod slots;
mod threads;
mod view;
mod waits;

/// What a sweep asks. One line each in the table of the core spec
/// §4w, which a test compares with this list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Rule {
    /// Everything read along the way verifies.
    Reads,
    /// A header's place holds a header or nothing, and the header,
    /// read a second way, says the same and nothing its kind can't.
    Header,
    /// An object lies where the sizes of those made before it put it,
    /// in the part of its untyped object that was handed out.
    Place,
    /// The marks of an untyped object leave room for each other.
    Marks,
    /// An untyped object counts what was made from it.
    Children,
    /// Each object is accounted for: a capability, a record, a
    /// destruction, or something made from it.
    Leak,
    /// An empty slot is empty, and a slot holds what its place may.
    Slot,
    /// The rows of the derivation tree link both ways, and every
    /// capability is in one.
    Row,
    /// A capability gives no more than the one above it.
    Derived,
    /// Birth stamps lie in the past, a child's behind its parent's,
    /// and depth grows downwards.
    Stamp,
    /// A zombie and the object that is being destroyed name each
    /// other, and every member of a destruction is on a list.
    Zombie,
    /// A revoke, its slot and its thread name each other.
    Revoke,
    /// No frame can be written and run, and a sealed one not written.
    Frame,
    /// A mapping is one its capability allows, and the table says it.
    Mapping,
    /// A ticket is for a sealed frame.
    Ticket,
    /// A thread that waits is one that may, where it says it does.
    Wait,
    /// The queue at an endpoint is a tree in order.
    Line,
    /// A thread that can run is run or in its core's queue, and the
    /// queues link both ways.
    Ready,
    /// Each core's tree of deadlines holds those that have one.
    Timer,
    /// What an object's kind or state gives no meaning to is zero, and
    /// a page table has no entry that nothing put there.
    Blank,
    /// A level is that of the time it comes from.
    Level,
    /// A budget's words agree, and no more is owed, or owed by nobody,
    /// than was run.
    Budget,
    /// A reserve and its thread, and a pair of contexts.
    Pair,
    /// Lent time and the Reply objects it went through.
    Lent,
    /// What a core says it runs, what its record names, and its
    /// handlers, are there.
    Core,
    /// The counts of one object, or of all: capabilities, revokes,
    /// holds, writers, runners, entries, tables, devices.
    Counts,
    /// No two address spaces have one number, other than the one that
    /// is shared, and each that is given out is a space's.
    Number,
}

impl Rule {
    /// Every rule.
    pub const ALL: [Rule; 27] = [
        Rule::Reads,
        Rule::Header,
        Rule::Place,
        Rule::Marks,
        Rule::Children,
        Rule::Leak,
        Rule::Slot,
        Rule::Row,
        Rule::Derived,
        Rule::Stamp,
        Rule::Zombie,
        Rule::Revoke,
        Rule::Frame,
        Rule::Mapping,
        Rule::Ticket,
        Rule::Wait,
        Rule::Line,
        Rule::Ready,
        Rule::Timer,
        Rule::Blank,
        Rule::Level,
        Rule::Budget,
        Rule::Pair,
        Rule::Lent,
        Rule::Core,
        Rule::Counts,
        Rule::Number,
    ];
}

/// What a sweep found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Broken {
    /// The rule that does not hold.
    pub rule: Rule,
    /// The header or slot at which it does not; 0 for no one place.
    pub at: u64,
    /// The fault met on the way, for [`Rule::Reads`].
    pub fault: Option<Fault>,
}

impl From<Fault> for Broken {
    fn from(fault: Fault) -> Broken {
        Broken {
            rule: Rule::Reads,
            at: 0,
            fault: Some(fault),
        }
    }
}

pub(crate) type Check = Result<(), Broken>;

pub(crate) fn must(holds: bool, rule: Rule, at: Phys) -> Check {
    if holds {
        return Ok(());
    }
    Err(Broken {
        rule,
        at: at.raw(),
        fault: None,
    })
}

/// Of which objects a sweep counts what the whole state says of them:
/// each costs one more walk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Count {
    /// Of all.
    All,
    /// Of the one the walk comes to as this number, from 0; of none if
    /// it does not come so far.
    One(u32),
}

/// What a sweep went over.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Swept {
    /// Objects.
    pub objects: u32,
    /// Capabilities.
    pub caps: u32,
    /// Threads in queues of ready threads.
    pub ready: u32,
    /// Threads that wait, in anything.
    pub waiting: u32,
    /// Threads and contexts with a deadline.
    pub timed: u32,
    /// Of the capabilities, those the walk came to along a row.
    in_rows: u32,
    /// Objects being destroyed that are no destruction's root, and
    /// how many the roots' lists have.
    members: u32,
    listed: u32,
    /// The numbers of the address spaces it came to.
    numbers: crate::numbers::Numbers,
}

fn add(n: &mut u32, more: u32) {
    *n = n.saturating_add(more);
}

impl<M: Mem> Kernel<M> {
    /// Ask of the whole state whether every [`Rule`] holds. `boot`
    /// says where the headers of the objects made at boot are
    /// ([`Boot::headers`](crate::Boot::headers)).
    ///
    /// The state is whole when the kernel's lock is free: a caller
    /// that is in the middle of a call is not to ask.
    ///
    /// # Errors
    /// The first rule found broken, and where.
    pub fn sweep(
        &self,
        boot: impl Iterator<Item = Phys> + Clone,
        count: Count,
    ) -> Result<Swept, Broken> {
        let mut swept = Swept::default();
        self.each_object(boot.clone(), &mut |h| {
            let number = swept.objects;
            add(&mut swept.objects, 1);
            let mut found = self.sweep_object(h, &mut swept);
            if found.is_ok() && (count == Count::All || count == Count::One(number)) {
                found = self.sweep_counts(boot.clone(), h);
            }
            // A fault says where it was; this says on whose behalf.
            found.map_err(|broken| match broken.at {
                0 => Broken {
                    at: h.at().raw(),
                    ..broken
                },
                _ => broken,
            })
        })?;
        let nowhere = Broken {
            rule: Rule::Row,
            at: 0,
            fault: None,
        };
        // Rows that lead back into themselves are in no other.
        if swept.in_rows != swept.caps {
            return Err(nowhere);
        }
        if swept.members != swept.listed {
            return Err(Broken {
                rule: Rule::Zombie,
                ..nowhere
            });
        }
        if swept.numbers != self.numbers {
            return Err(Broken {
                rule: Rule::Number,
                ..nowhere
            });
        }
        self.sweep_cores(boot, &swept)?;
        for n in 0..self.groups.map_or(0, |g| g.count) {
            self.sweep_hears(n)?;
        }
        Ok(swept)
    }

    fn sweep_object(&self, h: Header, swept: &mut Swept) -> Check {
        must(h.born(&self.mem)? < self.clock(), Rule::Stamp, h.at())?;
        self.sweep_view(h)?;
        self.sweep_blank_header(h)?;
        self.sweep_slots(h, swept)?;
        self.sweep_destruction(h, swept)?;
        match h.kind(&self.mem)? {
            ObjectType::Frame => self.sweep_frame(h),
            ObjectType::Thread => self.sweep_thread(h, swept),
            ObjectType::SchedContext => self.sweep_sched(h, swept),
            ObjectType::Endpoint => self.sweep_endpoint(h),
            ObjectType::Notification => self.sweep_notification(h),
            ObjectType::Reply => self.sweep_reply(h),
            ObjectType::AddressSpace | ObjectType::DmaDomain | ObjectType::PageTable => {
                self.sweep_table(h, swept)
            }
            ObjectType::IrqHandler => self.sweep_handler(h),
            _ => Ok(()),
        }
    }

    /// Each slot of an object that has any, the kernel's own first.
    fn each_slot(&self, h: Header, f: &mut impl FnMut(u32, SlotAt) -> Check) -> Check {
        let slots = match h.kind(&self.mem)? {
            ObjectType::CNode
            | ObjectType::Thread
            | ObjectType::Endpoint
            | ObjectType::IrqHandler => h.slots(&self.mem)?,
            _ => return Ok(()),
        };
        f(0, SlotAt::park(&self.mem, h)?)?;
        for index in 1..slots {
            let s = SlotAt::holding(&self.mem, h, index)?.ok_or(Fault::Corrupt(h.at()))?;
            f(index, s)?;
        }
        Ok(())
    }
}

/// What a word has in none of these fields.
pub(crate) fn spare(word: u64, fields: &[Field]) -> u64 {
    fields
        .iter()
        .fold(word, |word, f| f.set(word, 0).unwrap_or(word))
}
