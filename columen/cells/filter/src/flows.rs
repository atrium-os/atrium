//! What a lane asked for, and so what may come in to it. Only what goes out
//! makes a flow (docs/spec/columen-network-filter.md §5).

use crate::address::Address;
use crate::packet::{Ends, Kind, Turn};
use columen_rt::secret::Secret;

/// How many a lane can have.
pub const FLOWS: usize = 2048;
/// Among how many places one is looked for.
pub const PLACES: usize = 8;

/// One, by who is there and which ports.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Key {
    /// Who is there.
    pub remote: Address,
    /// At which port.
    pub remote_port: u16,
    /// Our port.
    pub own_port: u16,
    /// What it is.
    pub kind: Kind,
}

impl Key {
    /// Of a packet that goes out.
    #[must_use]
    pub const fn out(ends: &Ends) -> Key {
        Key {
            remote: ends.to,
            remote_port: ends.to_port,
            own_port: ends.from_port,
            kind: ends.kind,
        }
    }

    /// Of a packet that comes in.
    #[must_use]
    pub const fn back(ends: &Ends) -> Key {
        Key {
            remote: ends.from,
            remote_port: ends.from_port,
            own_port: ends.to_port,
            kind: ends.kind,
        }
    }
}

/// One that is remembered.
#[derive(Clone, Copy, Debug)]
pub struct Flow {
    remote: Address,
    remote_port: u16,
    own_port: u16,
    kind: Kind,
    /// Somebody answered.
    answered: bool,
    /// The lane said that it has nothing more to say.
    over: bool,
    /// Until when it stands, in counts.
    until: u64,
}

/// How long one stands, in counts.
#[derive(Clone, Copy, Debug)]
pub struct Times {
    /// A connection, after the last that went out: 2 hours and 4 minutes.
    pub long: u64,
    /// One that is over, or that somebody said is: 4 minutes.
    pub short: u64,
    /// One that began and that nobody answered yet: 30 seconds.
    pub new: u64,
    /// Everything but TCP: 2 minutes.
    pub other: u64,
}

impl Times {
    /// With a counter that counts so much in a second.
    #[must_use]
    pub const fn new(hz: u64) -> Times {
        Times {
            long: hz.saturating_mul(7440),
            short: hz.saturating_mul(240),
            new: hz.saturating_mul(30),
            other: hz.saturating_mul(120),
        }
    }
}

/// Those of one lane.
pub struct Flows<'a> {
    rows: &'a mut [Option<Flow>],
    times: Times,
}

impl Flow {
    fn is(&self, key: &Key) -> bool {
        let own = Key {
            remote: self.remote,
            remote_port: self.remote_port,
            own_port: self.own_port,
            kind: self.kind,
        };
        own == *key
    }

    /// For how long it stands after a packet that went out.
    const fn stands(&self, times: &Times) -> u64 {
        match self.kind {
            Kind::Tcp if self.over => times.short,
            Kind::Tcp if self.answered => times.long,
            Kind::Tcp => times.new,
            Kind::Udp | Kind::Echo => times.other,
        }
    }
}

impl<'a> Flows<'a> {
    /// None yet, with this room.
    pub fn new(rows: &'a mut [Option<Flow>], times: Times) -> Flows<'a> {
        rows.fill(None);
        Flows { rows, times }
    }

    /// Those that are there already.
    pub fn again(rows: &'a mut [Option<Flow>], times: Times) -> Flows<'a> {
        Flows { rows, times }
    }

    /// Forget all.
    pub fn forget(&mut self) {
        self.rows.fill(None);
    }

    /// The places where this one may be.
    fn places(&self, secret: &Secret, key: &Key) -> impl Iterator<Item = usize> {
        let Address(remote) = key.remote;
        let [high, low] = [remote >> 64, remote & u128::from(u64::MAX)];
        let ports = u64::from(key.remote_port) << 16 | u64::from(key.own_port);
        let kind = match key.kind {
            Kind::Tcp => 1u64,
            Kind::Udp => 2,
            Kind::Echo => 3,
        };
        let words = [
            u64::try_from(high).unwrap_or(0),
            u64::try_from(low).unwrap_or(0),
            ports | kind << 32,
        ];
        let many = self.rows.len();
        let first = usize::try_from(secret.of(&words) >> 32).unwrap_or(0);
        (0..PLACES.min(many)).filter_map(move |n| first.checked_add(n)?.checked_rem(many))
    }

    fn find(&mut self, secret: &Secret, key: &Key, now: u64) -> Option<&mut Flow> {
        let mut places = self.places(secret, key);
        let is = |f: &Flow| f.is(key) && now < f.until;
        let place = places.find(|n| matches!(self.rows.get(*n), Some(Some(f)) if is(f)))?;
        self.rows.get_mut(place)?.as_mut()
    }

    /// Whether there is one.
    #[must_use]
    pub fn has(&mut self, secret: &Secret, key: &Key, now: u64) -> bool {
        self.find(secret, key, now).is_some()
    }

    /// A packet of it goes out. If there is no room, one goes that is worth
    /// the least: over or never answered, and then the one that was quiet for
    /// the longest.
    pub fn went(&mut self, secret: &Secret, key: Key, turn: Turn, now: u64) {
        let times = self.times;
        if let Some(flow) = self.find(secret, &key, now) {
            // The same ports again for another connection.
            if turn.begins {
                (flow.answered, flow.over) = (false, false);
            }
            flow.over |= turn.ends;
            flow.until = now.saturating_add(flow.stands(&times));
            return;
        }
        let mut flow = Flow {
            remote: key.remote,
            remote_port: key.remote_port,
            own_port: key.own_port,
            kind: key.kind,
            // In the middle of a connection it was answered before this cell
            // was started again.
            answered: key.kind == Kind::Tcp && !turn.begins,
            over: turn.ends,
            until: 0,
        };
        flow.until = now.saturating_add(flow.stands(&times));
        let worth = |n: &usize| match self.rows.get(*n) {
            Some(Some(f)) if now < f.until => {
                let good = f.answered && !f.over;
                // By when the last went out, and not by when it ends: each
                // kind stands for another time.
                let less = times.long.saturating_sub(f.stands(&times));
                (if good { 2 } else { 1 }, f.until.saturating_add(less))
            }
            _ => (0, 0),
        };
        let place = self.places(secret, &key).min_by_key(worth);
        if let Some(row) = place.and_then(|n| self.rows.get_mut(n)) {
            *row = Some(flow);
        }
    }

    /// A packet of it comes in, if there is such a one: whether there is.
    pub fn came(&mut self, secret: &Secret, key: &Key, turn: Turn, now: u64) -> bool {
        let times = self.times;
        let Some(flow) = self.find(secret, key, now) else {
            return false;
        };
        if !flow.answered && !flow.over {
            // Once only: after that nobody but the lane makes it longer.
            flow.answered = true;
            if flow.kind == Kind::Tcp {
                flow.until = now.saturating_add(flow.stands(&times));
            }
        }
        if turn.ends {
            // That may be anybody's word. The next that goes out undoes it.
            flow.until = flow.until.min(now.saturating_add(times.short));
        }
        true
    }

    /// How many stand.
    #[must_use]
    pub fn count(&self, now: u64) -> usize {
        self.rows.iter().flatten().filter(|f| now < f.until).count()
    }
}
