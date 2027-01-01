//! What happened of late (`docs/spec/columen-log.md` §6): the lines the
//! supervisor would say if it could wait for a log.
use crate::fetch::NoFile;
use crate::Why;

/// How many are kept of each entry: whatever happens to one, and however
/// often, pushes out nothing of another's.
pub const EVENTS: usize = 16;

/// Why something was put down to a cell though it did not stop.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wrong {
    /// It could not be started.
    Start,
    /// It did not say in time that it is ready.
    Late,
    /// It said what it had not to say then: that label.
    Said(u16),
    /// The supervisor asked it something, and had no answer or none that
    /// is one.
    Silent,
    /// Its program could not be had from the store.
    File(NoFile),
    /// The loader or the scheduler gave no answer in time while it was
    /// started.
    Unanswered,
    /// The scheduler gives no time like the one of its entry.
    Time,
}

/// What happened to an instance.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum What {
    /// It is ready. How manieth of its entry it is.
    Runs(u64),
    /// It stopped by a fault: at that instruction, and at work for a call
    /// of that instance, or nought.
    Fault(u64, u64),
    /// Whose call the fault was at that comes next could not be found
    /// out, so nobody is blamed for it.
    Unknown,
    /// It is ended for that.
    Wrong(Wrong),
    /// It was cut off from that instance, by these of its names: a bit
    /// for each.
    CutOff(u64, u32),
    /// Its entry is down.
    Down(Why),
    /// Whoever may manage says that its entry is to stop.
    ToStop,
    /// Or to start.
    ToStart,
    /// Its device wanted to reach what is not its driver's: how many times
    /// at least, and the last address.
    Strayed(u64, u64),
    /// It waits for its program from the store, for a long time already.
    Waits,
}

impl What {
    /// As it is told: which of these, and two words.
    #[must_use]
    pub fn raw(self) -> [u64; 3] {
        match self {
            What::Runs(epoch) => [1, epoch, 0],
            What::Fault(instruction, caller) => [2, instruction, caller],
            What::Wrong(Wrong::Start) => [3, 1, 0],
            What::Wrong(Wrong::Late) => [3, 2, 0],
            What::Wrong(Wrong::Said(label)) => [3, 3, label.into()],
            What::Wrong(Wrong::Silent) => [3, 4, 0],
            What::Wrong(Wrong::File(not)) => [3, 5, not.raw()],
            What::Wrong(Wrong::Unanswered) => [3, 6, 0],
            What::Wrong(Wrong::Time) => [3, 7, 0],
            What::CutOff(server, ways) => [4, server, ways.into()],
            What::Down(Why::Done) => [5, 1, 0],
            What::Down(Why::Failed) => [5, 2, 0],
            What::Down(Why::Stopped) => [5, 3, 0],
            What::Down(Why::Absent) => [5, 4, 0],
            What::ToStop => [6, 0, 0],
            What::ToStart => [7, 0, 0],
            What::Unknown => [8, 0, 0],
            What::Strayed(count, address) => [9, count, address],
            What::Waits => [10, 0, 0],
        }
    }

    /// Which this is, or nothing if it is none.
    #[must_use]
    pub fn from_raw(raw: [u64; 3]) -> Option<What> {
        Some(match raw {
            [1, epoch, 0] => What::Runs(epoch),
            [2, instruction, caller] => What::Fault(instruction, caller),
            [3, 1, 0] => What::Wrong(Wrong::Start),
            [3, 2, 0] => What::Wrong(Wrong::Late),
            [3, 3, label] => What::Wrong(Wrong::Said(u16::try_from(label).ok()?)),
            [3, 4, 0] => What::Wrong(Wrong::Silent),
            [3, 5, not] => What::Wrong(Wrong::File(NoFile::from_raw(not)?)),
            [3, 6, 0] => What::Wrong(Wrong::Unanswered),
            [3, 7, 0] => What::Wrong(Wrong::Time),
            [4, server, ways] => What::CutOff(server, u32::try_from(ways).ok()?),
            [5, 1, 0] => What::Down(Why::Done),
            [5, 2, 0] => What::Down(Why::Failed),
            [5, 3, 0] => What::Down(Why::Stopped),
            [5, 4, 0] => What::Down(Why::Absent),
            [6, 0, 0] => What::ToStop,
            [7, 0, 0] => What::ToStart,
            [8, 0, 0] => What::Unknown,
            [9, count, address] if count != 0 => What::Strayed(count, address),
            [10, 0, 0] => What::Waits,
            _ => return None,
        })
    }
}

/// An event.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Event {
    /// Its number: each has the next one, and a supervisor's begin behind
    /// all of one before it.
    pub number: u64,
    /// When, by the time counter.
    pub at: u64,
    /// The number of the instance, which says the entry too; before an
    /// entry's first, that of its start nought.
    pub instance: u64,
    /// What.
    pub what: What,
}

/// The last ones of an entry.
#[derive(Clone, Copy, Debug)]
pub struct Ring([Option<Event>; EVENTS]);

impl Ring {
    /// None yet.
    pub const NEW: Ring = Ring([None; EVENTS]);
}

/// The last ones of all entries.
#[derive(Debug)]
pub(crate) struct Events<'a> {
    rings: &'a mut [Ring],
    /// The number of the last.
    last: u64,
}

impl<'a> Events<'a> {
    /// None yet; the first gets the number after this.
    pub(crate) fn after(last: u64, rings: &'a mut [Ring]) -> Events<'a> {
        Events { rings, last }
    }

    /// This happened to entry `n`.
    pub(crate) fn add(&mut self, n: usize, at: u64, instance: u64, what: What) {
        self.last = self.last.saturating_add(1);
        let Some(Ring(ring)) = self.rings.get_mut(n) else {
            return;
        };
        ring.rotate_left(1);
        if let Some(newest) = ring.last_mut() {
            *newest = Some(Event {
                number: self.last,
                at,
                instance,
                what,
            });
        }
    }

    /// The first there is from this number on.
    pub(crate) fn from(&self, number: u64) -> Option<Event> {
        let all = self.rings.iter().flat_map(|Ring(ring)| ring).flatten();
        let later = all.filter(|event| event.number >= number);
        later.min_by_key(|event| event.number).copied()
    }
}
