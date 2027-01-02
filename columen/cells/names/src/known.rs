//! What an app has heard of names, for as long as it may be kept. It is in
//! the app's own memory, so nobody learns from it what somebody else asked.

use crate::calls::Heard;
use crate::message::Kind;
use crate::name::Name;
use crate::questions::Told;

/// How many names are kept.
pub const MOST_KNOWN: usize = 32;
/// The seconds that one is kept at least, and at most.
const LEAST: u64 = 5;
const MOST: u64 = 3600;
/// And one that isn't there.
const MOST_NOTHING: u64 = 300;

#[derive(Clone, Copy, Debug)]
struct One {
    name: Name,
    kind: Kind,
    heard: Heard,
    ends: u64,
}

/// What is known.
pub struct Known {
    all: [Option<One>; MOST_KNOWN],
    /// The epoch and the network of all these.
    of: (u64, u64),
    hz: u64,
}

impl Known {
    /// Nothing yet, by a clock that counts so much in a second.
    #[must_use]
    pub const fn new(hz: u64) -> Known {
        Known {
            all: [None; MOST_KNOWN],
            of: (0, 0),
            hz,
        }
    }

    /// The network is another one, as the stack says it to who has one: what
    /// was heard may not be so any more.
    pub fn forget(&mut self) {
        self.all = [None; MOST_KNOWN];
    }

    /// What is known of this name.
    #[must_use]
    pub fn get(&self, name: &Name, kind: Kind, now: u64) -> Option<Heard> {
        let mut all = self.all.iter().flatten();
        let one = all.find(|one| one.kind == kind && one.name == *name && now < one.ends)?;
        Some(one.heard)
    }

    /// That was heard of this name. It takes the place of whoever ends first
    /// if there is none.
    pub fn put(&mut self, (name, kind): (Name, Kind), heard: Heard, now: u64) {
        if self.of != (heard.epoch, heard.network) {
            self.forget();
            self.of = (heard.epoch, heard.network);
        }
        let seconds = match heard.told {
            Told::Addresses(all) => u64::from(all.seconds).clamp(LEAST, MOST),
            Told::Nothing(seconds) => u64::from(seconds).clamp(LEAST, MOST_NOTHING),
            _ => return,
        };
        let is = |one: &One| one.kind == kind && one.name == name;
        let order = |place: &Option<One>| match place {
            Some(one) if is(one) => (0, 0),
            Some(one) => (1, one.ends),
            None => (1, 0),
        };
        if let Some(place) = self.all.iter_mut().min_by_key(|place| order(place)) {
            *place = Some(One {
                name,
                kind,
                heard,
                ends: now.saturating_add(seconds.saturating_mul(self.hz)),
            });
        }
    }
}
