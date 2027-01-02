//! Both together: what one card's network says, and what comes of it for the
//! filter.

use crate::arp::{self, Arp};
use crate::dhcp::{self, Grant};
use crate::lease::{self, Lease};
use crate::table::{self, Table};
use crate::{are_near, put, Four, Hardware, ALL_CARDS, NOBODY, SECOND};
use columen_filter::pace::Pace;
use columen_rt::secret::Secret;

/// The most answers in a second, to whoever asks for our address.
const ANSWERS: usize = 3;

/// How often the filter has to see that nobody answers for our address before
/// it lets us speak for it, how long apart, and how long after the last one.
const SHOWS: u32 = 3;
const SHOWS_APART: u64 = SECOND;
const SHOWN_AFTER: u64 = 2 * SECOND;
/// How long after another card said that it has our address it is shown anew.
const RESTS: u64 = 10 * SECOND;

/// A frame to go out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Frame {
    bytes: [u8; dhcp::MOST],
    length: usize,
}

impl Frame {
    fn new(frame: &[u8]) -> Option<Frame> {
        let mut bytes = [0; dhcp::MOST];
        put(&mut bytes, 0, frame)?;
        let length = frame.len();
        Some(Frame { bytes, length })
    }

    /// What is in it.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or(&[])
    }
}

/// What this says to the world.
// There is no heap to put a frame on, and there is one of these at a time.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Say {
    /// To the network.
    Sends(Frame),
    /// To the filter: this is our address, and the rest, until then.
    Network(Grant, u64),
    /// To the filter: we have none.
    Lost,
    /// To the filter: this one has that card, or none.
    Neighbour(Four, Option<Hardware>),
    /// To the log: this card says that it has an address that is another's,
    /// or ours.
    Claims(Four, Hardware),
}

/// What is left to say of what came last.
#[derive(Clone, Copy)]
enum Left {
    Answer(Arp, Hardware),
    Of(table::Do),
}

/// One card's network.
pub struct Uplink {
    us: Hardware,
    is_in: bool,
    lease: Lease,
    /// Those around our address, as long as we have one.
    table: Option<Table>,
    /// Which network they are in.
    network: (Four, u8, Option<Four>),
    answers: Pace<ANSWERS>,
    left: [Option<Left>; 2],
    /// How often it was asked for our address, for the filter to see, and
    /// when it is the next time, if it may not have seen it.
    shows: Option<(u32, u64)>,
}

impl Uplink {
    /// For the card `us`, without a cable. `began` is no other instance's.
    #[must_use]
    pub const fn new(us: Hardware, secret: Secret, began: u64) -> Uplink {
        Uplink {
            us,
            is_in: false,
            lease: Lease::new(secret, began),
            table: None,
            network: (NOBODY, 0, None),
            answers: Pace::new(SECOND),
            left: [None; 2],
            shows: None,
        }
    }

    /// The filter still goes on with this, for so many seconds. Only before
    /// the cable is in.
    pub fn had(&mut self, now: u64, grant: Grant) {
        self.lease.had(now, grant);
        self.is_around(now, &grant);
    }

    /// The network of this address, which may be the one that it was.
    fn is_around(&mut self, now: u64, grant: &Grant) {
        let network = (grant.address, grant.bits, grant.router);
        if self.table.is_none() || network != self.network {
            self.network = network;
            self.table.insert(Table::new(grant.router)).begins(now);
        }
    }

    /// Another filter is there, which knows nothing.
    pub fn another_filter(&mut self, now: u64) {
        self.lease.says();
        self.shows = Some((0, now));
    }

    /// The filter kept a frame back: perhaps since it heard more of our
    /// address than this did.
    pub fn is_kept(&mut self, now: u64) {
        self.shows = self.shows.or(Some((0, now)));
    }

    /// Say everything once more, as the filter may have lost it.
    pub fn says(&mut self) {
        self.lease.says();
    }

    /// The cable is in, or out.
    pub fn cable(&mut self, now: u64, is_in: bool) {
        if let Some(table) = self.table.as_mut().filter(|_| is_in && !self.is_in) {
            table.doubts(now);
        }
        // To the filter it is another network.
        if is_in && !self.is_in {
            self.shows = Some((0, now));
        }
        self.is_in = is_in;
        self.lease.cable(now, is_in);
    }

    /// Somebody has a packet for this one. It is nobody's if it can't be
    /// around here.
    pub fn wants(&mut self, now: u64, address: Four) {
        let (ours, bits, _) = self.network;
        let near = address != ours && are_near(ours, address, bits);
        let what = match self.table.as_mut().filter(|_| near) {
            Some(table) => table.wants(now, address),
            None => Some(table::Do::IsNot(address)),
        };
        self.leaves(what.map(Left::Of));
    }

    fn leaves(&mut self, what: Option<Left>) {
        if let Some(place) = self.left.iter_mut().find(|place| place.is_none()) {
            *place = what;
        }
    }

    /// This came in.
    pub fn heard(&mut self, now: u64, frame: &[u8]) {
        if !self.is_in {
            return;
        }
        if let Some(says) = arp::read(frame, self.us) {
            self.arp(now, &says);
        } else if let Some(answer) = dhcp::read(frame, self.us, self.lease.number()) {
            self.lease.heard(now, &answer);
        }
    }

    fn arp(&mut self, now: u64, says: &Arp) {
        self.lease.claims(now, says);
        let ours = self.lease.address();
        if ours != NOBODY && says.from.1 == ours && self.shows.is_none_or(|(times, _)| times != 0) {
            self.shows = Some((0, now.saturating_add(RESTS)));
        }
        let us = (self.us, self.lease.address());
        if let Some((answer, to)) = table::answer(says, us) {
            if self.answers.may(now) {
                self.leaves(Some(Left::Answer(answer, to)));
            }
        }
        let (_, _, router) = self.network;
        let Some(table) = &mut self.table else {
            return;
        };
        let before = router.and_then(|router| table.card(router));
        let what = table.heard(now, says);
        if let Some(table::Do::Is(address, card)) = what {
            if Some(address) == router && Some(card) == before {
                self.lease.same();
            }
        }
        self.leaves(what.map(Left::Of));
    }

    /// What is to be said by now, one after the other until there is nothing:
    /// to be asked for after each call of any of the others.
    pub fn step(&mut self, now: u64) -> Option<Say> {
        // What can't be written is left out, and the next thing is said. Each
        // turn ends something, and there is not much.
        for _ in 0..8 {
            let left = self.left.iter_mut().find_map(Option::take);
            let what = if let Some(left) = left {
                match left {
                    Left::Answer(answer, to) => self.frame(&arp::write(&answer, to)),
                    Left::Of(what) => self.of_table(what),
                }
            } else if let Some(what) = self.lease.step(now) {
                self.of_lease(now, what)
            } else if let Some(address) = self.shows(now) {
                address
            } else {
                let table = self.table.as_mut().filter(|_| self.is_in)?;
                let what = table.step(now)?;
                self.of_table(what)
            };
            if what.is_some() {
                return what;
            }
        }
        None
    }

    /// Ask for our own address as nobody, and in the end say that it is ours.
    fn shows(&mut self, now: u64) -> Option<Option<Say>> {
        let address = self.lease.address();
        // Before it is ours the lease does it.
        let shows = self.shows.filter(|_| address != NOBODY);
        self.shows = shows;
        let (times, _) = shows.filter(|(_, next)| self.is_in && now >= *next)?;
        if times == SHOWS {
            self.shows = None;
            return Some(self.asks(address, address, ALL_CARDS));
        }
        let times = times.saturating_add(1);
        let wait = if times == SHOWS {
            SHOWN_AFTER
        } else {
            SHOWS_APART
        };
        self.shows = Some((times, now.saturating_add(wait)));
        Some(self.asks(NOBODY, address, ALL_CARDS))
    }

    fn frame(&self, bytes: &[u8]) -> Option<Say> {
        Frame::new(bytes).filter(|_| self.is_in).map(Say::Sends)
    }

    fn asks(&self, from: Four, to: Four, card: Hardware) -> Option<Say> {
        let from = (self.us, from);
        self.frame(&arp::write(
            &Arp {
                asks: true,
                from,
                to,
            },
            card,
        ))
    }

    fn of_table(&self, what: table::Do) -> Option<Say> {
        match what {
            table::Do::Ask(address, card) => {
                // While the filter doesn't let us speak for ours nobody asks,
                // and is answered as well.
                let from = match self.shows {
                    Some(_) => NOBODY,
                    None => self.lease.address(),
                };
                self.asks(from, address, card)
            }
            table::Do::Is(address, card) => Some(Say::Neighbour(address, Some(card))),
            table::Do::IsNot(address) => Some(Say::Neighbour(address, None)),
            table::Do::Claims(address, card) => Some(Say::Claims(address, card)),
        }
    }

    fn of_lease(&mut self, now: u64, what: lease::Do) -> Option<Say> {
        match what {
            lease::Do::Send(says, number, seconds) => {
                self.frame(&dhcp::write(says, self.us, number, seconds)?)
            }
            lease::Do::Probe(address) => self.asks(NOBODY, address, ALL_CARDS),
            lease::Do::Announce(address) => self.asks(address, address, ALL_CARDS),
            lease::Do::Has(grant, until) => {
                self.is_around(now, &grant);
                Some(Say::Network(grant, until))
            }
            lease::Do::Lost => {
                (self.table, self.network) = (None, (NOBODY, 0, None));
                Some(Say::Lost)
            }
            lease::Do::Claimed(card) => Some(Say::Claims(self.lease.address(), card)),
        }
    }

    /// The number of the transaction that a server has to answer.
    #[cfg(test)]
    pub(crate) const fn number(&self) -> u32 {
        self.lease.number()
    }

    /// When [`Uplink::step`] has something again.
    #[must_use]
    pub fn next(&self) -> u64 {
        let table = self.table.as_ref().filter(|_| self.is_in);
        let table = table.and_then(Table::next).unwrap_or(u64::MAX);
        let shows = self.shows.filter(|_| self.is_in);
        let shows = shows.map_or(u64::MAX, |(_, next)| next);
        self.lease.next().min(table).min(shows)
    }
}
