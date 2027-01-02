//! Which card each neighbour has, by what was asked and by nothing else
//! (§3 of the note).

use crate::arp::Arp;
use crate::{Four, Hardware, ALL_CARDS, NOBODY};

/// The most neighbours that are known or asked for.
pub const MOST: usize = 64;
/// How often somebody is asked for, and how long apart, until nobody is
/// there: a packet waits for no longer than the three together.
const ASKS: u32 = 3;
const APART: u64 = 333;
/// The same for one that was there, which is asked directly.
const APART_DIRECT: u64 = 1_000;
/// How long one is known before it is asked again.
const KNOWN: u64 = 19 * 60_000;
/// How soon the router is asked for again, if it isn't there.
const AGAIN: u64 = 5_000;
/// An answer counts for so long after the question.
const COUNTS: u64 = 1_000;
/// The most questions in a second. With what else this cell says in ARP it is
/// less than the filter lets through.
const PACE: usize = 5;
/// How often two may claim one address before it is looked into again.
const CLAIMS: u64 = 60_000;

/// What is to be done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Do {
    /// Ask this card, or all, who has the address.
    Ask(Four, Hardware),
    /// It is this one's, or still is.
    Is(Four, Hardware),
    /// It is nobody's, or nobody's any more.
    IsNot(Four),
    /// This card says that it is its, and it is another's.
    Claims(Four, Hardware),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    /// All were asked so many times.
    Asked(u32),
    /// It is this card's.
    Known(Hardware),
    /// It was, and that one was asked so many times whether it still is.
    Checks(Hardware, u32),
}

#[derive(Clone, Copy, Debug)]
struct Row {
    address: Four,
    state: State,
    /// When something is to be done with it.
    next: u64,
    /// When it was last asked for.
    asked: u64,
    /// When somebody last had a packet for it, and whether that was after it
    /// was heard of.
    used: u64,
    is_used: bool,
    /// When to hear of other claims again.
    claims: u64,
}

impl Row {
    fn is_asked(&self, now: u64) -> bool {
        now < self.asked.saturating_add(COUNTS)
    }

    /// What is next for it is a question.
    fn asks(&self, is_router: bool) -> bool {
        match self.state {
            State::Asked(times) | State::Checks(_, times) => times < ASKS,
            State::Known(_) => is_router || self.is_used,
        }
    }
}

/// Those around here.
#[derive(Debug)]
pub struct Table {
    rows: [Option<Row>; MOST],
    /// It is asked for whether somebody wants it or not.
    router: Option<Four>,
    pace: Pace<PACE>,
}

impl Table {
    /// Nobody, in a network with this router.
    #[must_use]
    pub const fn new(router: Option<Four>) -> Table {
        Table {
            rows: [None; MOST],
            router,
            pace: Pace::NEW,
        }
    }

    /// Ask for the router, as soon as there is an address to ask from.
    pub fn begins(&mut self, now: u64) {
        if let Some(router) = self.router {
            // Nobody has to make place for the first one.
            let _ = self.wants(now, router);
        }
    }

    /// Somebody has a packet for this one. Another may be forgotten for it.
    pub fn wants(&mut self, now: u64, address: Four) -> Option<Do> {
        let mut rows = self.rows.iter_mut().flatten();
        if let Some(row) = rows.find(|row| row.address == address) {
            (row.used, row.is_used) = (now, true);
            return None;
        }
        let new = Row {
            address,
            state: State::Asked(0),
            next: now,
            asked: 0,
            used: now,
            is_used: false,
            claims: 0,
        };
        // An empty place, or else that of the one used longest ago.
        let router = self.router;
        let is_router = |row: &Row| Some(row.address) == router;
        let oldest = self
            .rows
            .iter_mut()
            .filter(|place| !place.as_ref().is_some_and(is_router))
            .min_by_key(|place| place.as_ref().map(|row| row.used));
        let before = oldest?.replace(new)?;
        Some(Do::IsNot(before.address))
    }

    /// It may be another network now: ask all that are known whether they are
    /// there.
    pub fn doubts(&mut self, now: u64) {
        for row in self.rows.iter_mut().flatten() {
            if let State::Known(card) | State::Checks(card, _) = row.state {
                (row.state, row.next) = (State::Checks(card, 0), now);
            }
        }
    }

    /// Somebody said this. Only an answer to what was asked puts a card here.
    pub fn heard(&mut self, now: u64, says: &Arp) -> Option<Do> {
        let (card, address) = says.from;
        if address == NOBODY {
            return None;
        }
        let mut rows = self.rows.iter_mut().flatten();
        let row = rows.find(|row| row.address == address)?;
        let answers = !says.asks && row.is_asked(now);
        match row.state {
            State::Asked(times) if times != 0 && answers => {
                (row.state, row.next) = (State::Known(card), now.saturating_add(KNOWN));
                row.is_used = false;
                Some(Do::Is(address, card))
            }
            State::Checks(known, times) if known == card && times != 0 && answers => {
                (row.state, row.next) = (State::Known(card), now.saturating_add(KNOWN));
                row.is_used = false;
                Some(Do::Is(address, card))
            }
            State::Known(known) if known != card && now >= row.claims => {
                row.claims = now.saturating_add(CLAIMS);
                (row.state, row.next) = (State::Checks(known, 0), now);
                Some(Do::Claims(address, card))
            }
            _ => None,
        }
    }

    /// What is to be done by now, one after the other until there is nothing.
    pub fn step(&mut self, now: u64) -> Option<Do> {
        let (router, paced) = (self.router, self.pace.next());
        // The router first, then whoever waits longest.
        let order = |row: &Row| {
            let is_router = Some(row.address) == router;
            (Self::when(row, is_router, paced) <= now).then_some((!is_router, row.next))
        };
        let due = self.rows.iter_mut().filter_map(|place| {
            let order = order(place.as_ref()?)?;
            Some((order, place))
        });
        let (_, place) = due.min_by_key(|(order, _)| *order)?;
        let row = place.as_mut()?;
        let address = row.address;
        let is_router = Some(address) == router;
        if row.asks(is_router) {
            let _ = self.pace.may(now);
            row.asked = now;
        }
        match row.state {
            State::Asked(times) if times < ASKS => {
                row.state = State::Asked(times.saturating_add(1));
                row.next = now.saturating_add(APART);
                Some(Do::Ask(address, ALL_CARDS))
            }
            State::Asked(_) => {
                if is_router {
                    (row.state, row.next) = (State::Asked(0), now.saturating_add(AGAIN));
                } else {
                    *place = None;
                }
                Some(Do::IsNot(address))
            }
            State::Known(card) if is_router || row.is_used => {
                row.state = State::Checks(card, 1);
                row.next = now.saturating_add(APART_DIRECT);
                Some(Do::Ask(address, card))
            }
            State::Checks(card, times) if times < ASKS => {
                row.state = State::Checks(card, times.saturating_add(1));
                row.next = now.saturating_add(APART_DIRECT);
                Some(Do::Ask(address, card))
            }
            // Nobody wants it, or it is there no more. Whoever wants it then
            // has it asked for anew.
            State::Known(_) | State::Checks(..) => {
                if is_router {
                    (row.state, row.next) = (State::Asked(0), now);
                } else {
                    *place = None;
                }
                Some(Do::IsNot(address))
            }
        }
    }

    /// When [`Table::step`] has something again.
    #[must_use]
    pub fn next(&self) -> Option<u64> {
        let paced = self.pace.next();
        let when = |row: &Row| Self::when(row, Some(row.address) == self.router, paced);
        self.rows.iter().flatten().map(when).min()
    }

    fn when(row: &Row, is_router: bool, paced: u64) -> u64 {
        match row.asks(is_router) {
            true => row.next.max(paced),
            false => row.next,
        }
    }

    /// The card that is known for this one.
    #[must_use]
    pub fn card(&self, address: Four) -> Option<Hardware> {
        let mut rows = self.rows.iter().flatten();
        match rows.find(|row| row.address == address)?.state {
            State::Known(card) | State::Checks(card, _) => Some(card),
            State::Asked(_) => None,
        }
    }
}

/// No more than so many of something in any second.
#[derive(Clone, Copy, Debug)]
pub struct Pace<const MOST: usize> {
    /// When each of the last ones was, the oldest first.
    last: [Option<u64>; MOST],
}

impl<const MOST: usize> Pace<MOST> {
    /// None yet.
    pub const NEW: Pace<MOST> = Pace { last: [None; MOST] };

    /// When there may be the next one.
    #[must_use]
    pub fn next(&self) -> u64 {
        match self.last.first() {
            Some(Some(at)) => at.saturating_add(1_000),
            Some(None) => 0,
            None => u64::MAX,
        }
    }

    /// Whether there may be one now, which then counts.
    pub fn may(&mut self, now: u64) -> bool {
        let may = now >= self.next();
        if let Some(oldest) = self.last.first_mut().filter(|_| may) {
            *oldest = Some(now);
            self.last.rotate_left(1);
        }
        may
    }
}

/// The answer to a question for our address, which goes to who asked.
#[must_use]
pub fn answer(says: &Arp, us: (Hardware, Four)) -> Option<(Arp, Hardware)> {
    let (card, address) = says.from;
    let ours = says.asks && says.to == us.1 && us.1 != NOBODY && address != us.1;
    ours.then_some((
        Arp {
            asks: false,
            from: us,
            to: address,
        },
        card,
    ))
}
