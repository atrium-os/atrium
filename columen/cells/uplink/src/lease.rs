//! How we come to an address, keep it, and lose it (§4 and §6 of the note).

use crate::arp::Arp;
use crate::dhcp::{Answer, Grant, Heard, Says};
use crate::{Four, Hardware, NOBODY};
use columen_rt::secret::Secret;

/// The first wait for an answer, which doubles each time, and the longest.
const WAITS: (u64, u64) = (4_000, 64_000);
/// By how much each is longer or shorter at most.
const ROUGHLY: u64 = 1_000;
/// How often an offer is taken without an answer.
const TAKES: u32 = 4;
/// How often the address of before is asked for, and how long apart.
const AGAIN: u32 = 2;
const AGAIN_APART: u64 = 2_000;
/// How often it is asked whether an address is free, how long apart, and how
/// long after the last one it is.
const PROBES: u32 = 3;
const PROBES_APART: u64 = 1_000;
const FREE_AFTER: u64 = 2_000;
/// How long until all begins again after an address that isn't free, or a
/// server that changed its mind.
const RESTS: u64 = 10_000;
/// How soon one is asked again to let us keep an address, at the earliest.
const LONGER: u64 = 60_000;
/// How often an address is defended.
const DEFENDS: u64 = 10_000;

/// What is to be done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Do {
    /// Say this to a server, in this transaction, which began so many seconds
    /// ago.
    Send(Says, u32, u16),
    /// Ask whether somebody has this address, as nobody.
    Probe(Four),
    /// Say that it is ours.
    Announce(Four),
    /// This is ours now, or still, until then.
    Has(Grant, u64),
    /// We have no address any more.
    Lost,
    /// Another card says that it has ours.
    Claimed(Hardware),
}

/// What is ours, and since when: by the time of the question that it answers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Ours {
    grant: Grant,
    /// Who brought it: the server, or who passes on what is for it.
    card: Hardware,
    began: u64,
}

impl Ours {
    fn after(&self, seconds: u32) -> u64 {
        let wait = u64::from(seconds).saturating_mul(1_000);
        self.began.saturating_add(wait)
    }

    fn end(&self) -> u64 {
        self.after(self.grant.lasts)
    }
}

#[derive(Clone, Copy, Debug)]
enum State {
    /// The cable is out; what we had then.
    Out(Option<Ours>),
    /// Any server is asked, so many times by now.
    Seeks(u32),
    /// This one's offer is taken.
    Takes(Grant, u32),
    /// It is asked for what we had.
    Again(Ours, u32),
    /// It is asked whether what was granted is free.
    Probes(Ours, u32),
    /// It is ours, and who gave it, or anybody, is asked for more.
    Has(Ours, Asks),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Asks {
    Nobody,
    Its,
    Any,
}

/// The most that is to be done at once.
const MOST: usize = 3;

/// The address of one card.
pub struct Lease {
    state: State,
    next: u64,
    does: [Option<Do>; MOST],
    /// The transaction, and when it began.
    number: u32,
    asked: u64,
    /// From when on counts what is granted: the first time it was asked for.
    counts: u64,
    /// The filter believes that we have an address.
    is_said: bool,
    /// The router answered as before since the cable is in.
    is_same: bool,
    defends: u64,
    secret: Secret,
    /// When this instance began, by a counter that never says the same twice,
    /// and how many numbers it has drawn.
    drawn: [u64; 2],
}

impl Lease {
    /// Without a cable and without an address. `began` is no other
    /// instance's.
    #[must_use]
    pub const fn new(secret: Secret, began: u64) -> Lease {
        Lease {
            state: State::Out(None),
            next: u64::MAX,
            does: [None; MOST],
            number: 0,
            asked: 0,
            counts: 0,
            is_said: false,
            is_same: false,
            defends: 0,
            secret,
            drawn: [began, 0],
        }
    }

    /// The filter still has this, which the instance before this one had, for
    /// so many seconds. Only before the cable is in.
    pub fn had(&mut self, now: u64, grant: Grant) {
        let (card, began) = ([0; 6], now);
        let ours = Ours { grant, card, began };
        (self.state, self.next) = (State::Out(Some(ours)), ours.end());
        self.is_said = true;
    }

    fn draws(&mut self) -> u64 {
        let [_, count] = &mut self.drawn;
        *count = count.wrapping_add(1);
        self.secret.of(&self.drawn)
    }

    fn transaction(&mut self, now: u64) {
        let [a, b, c, d, ..] = self.draws().to_le_bytes();
        (self.number, self.asked) = (u32::from_le_bytes([a, b, c, d]), now);
        self.counts = now;
    }

    fn does(&mut self, what: Do) {
        // There is a place, as there is none of these without its step.
        if let Some(place) = self.does.iter_mut().find(|place| place.is_none()) {
            *place = Some(what);
        }
    }

    fn sends(&mut self, now: u64, says: Says) {
        let seconds = now.saturating_sub(self.asked) / 1_000;
        let seconds = u16::try_from(seconds).unwrap_or(u16::MAX);
        self.does(Do::Send(says, self.number, seconds));
    }

    /// How long to wait after the question of this number, from nought.
    fn waits(&mut self, times: u32) -> u64 {
        let (first, most) = WAITS;
        let wait = first.saturating_mul(1u64.checked_shl(times).unwrap_or(most));
        let about = self
            .draws()
            .checked_rem(ROUGHLY.saturating_mul(2))
            .unwrap_or(0);
        let wait = wait.min(most).saturating_sub(ROUGHLY);
        wait.saturating_add(about)
    }

    fn seeks(&mut self, now: u64, after: u64) {
        if core::mem::take(&mut self.is_said) {
            self.does(Do::Lost);
        }
        self.state = State::Seeks(0);
        self.next = now.saturating_add(after);
    }

    fn has(&mut self, ours: Ours) {
        self.state = State::Has(ours, Asks::Nobody);
        self.next = ours.after(ours.grant.asks.0);
        self.is_said = true;
        self.does(Do::Has(ours.grant, ours.end()));
    }

    /// Say once more what is ours, to one who has heard nothing.
    pub fn says(&mut self) {
        if let State::Has(ours, _) | State::Again(ours, _) | State::Out(Some(ours)) = self.state {
            self.does(Do::Has(ours.grant, ours.end()));
        }
    }

    /// The cable is in, or out.
    pub fn cable(&mut self, now: u64, is_in: bool) {
        match (is_in, self.state) {
            (true, State::Out(had)) => {
                self.is_same = false;
                match had.filter(|ours| now < ours.end()) {
                    Some(ours) => {
                        self.transaction(now);
                        (self.state, self.next) = (State::Again(ours, 0), now);
                    }
                    None => self.seeks(now, 0),
                }
            }
            (false, State::Has(ours, _) | State::Again(ours, _)) => {
                (self.state, self.next) = (State::Out(Some(ours)), ours.end());
            }
            (false, State::Seeks(_) | State::Takes(..) | State::Probes(..)) => {
                (self.state, self.next) = (State::Out(None), u64::MAX);
            }
            (true, _) | (false, State::Out(_)) => {}
        }
    }

    /// The router of before answered from the card of before: it is the same
    /// network, though no server may be there just now.
    pub fn same(&mut self) {
        self.is_same = true;
    }

    /// The number that a server has to answer with.
    #[must_use]
    pub const fn number(&self) -> u32 {
        self.number
    }

    /// Our address, if we may use it: also while it is asked again whether we
    /// may.
    #[must_use]
    pub const fn address(&self) -> Four {
        match self.state {
            State::Has(ours, _) | State::Again(ours, _) => ours.grant.address,
            _ => NOBODY,
        }
    }

    /// A server said this, in the transaction of [`Lease::number`].
    pub fn heard(&mut self, now: u64, answer: &Answer) {
        let (began, card) = (self.counts, answer.card);
        let new = |grant: &Grant| Ours {
            grant: *grant,
            card,
            began,
        };
        match (self.state, &answer.says) {
            (State::Seeks(times), Heard::Offers(offer)) if times != 0 => {
                (self.state, self.next) = (State::Takes(*offer, 0), now);
                self.counts = now;
            }
            (State::Takes(offer, times), Heard::Grants(grant))
                if times != 0 && (grant.server, grant.address) == (offer.server, offer.address) =>
            {
                (self.state, self.next) = (State::Probes(new(grant), 0), now);
            }
            (State::Takes(offer, times), Heard::Refuses(server))
                if times != 0 && *server == offer.server =>
            {
                self.seeks(now, RESTS);
            }
            // We had it all the while: nobody else can.
            (State::Again(had, times), Heard::Grants(grant))
                if times != 0 && grant.address == had.grant.address =>
            {
                self.has(new(grant));
            }
            (State::Again(_, times), Heard::Refuses(_)) if times != 0 => self.seeks(now, 0),
            (State::Has(ours, asks), Heard::Grants(grant))
                if Self::may_say(&ours, asks, grant.server, answer)
                    && grant.address == ours.grant.address =>
            {
                self.has(new(grant));
            }
            (State::Has(ours, asks), Heard::Refuses(server))
                if Self::may_say(&ours, asks, *server, answer) =>
            {
                self.seeks(now, 0);
            }
            _ => {}
        }
    }

    /// Whose word counts when we ask for more time.
    fn may_say(ours: &Ours, asks: Asks, server: Four, answer: &Answer) -> bool {
        match asks {
            Asks::Nobody => false,
            Asks::Its => server == ours.grant.server && answer.is_direct,
            Asks::Any => true,
        }
    }

    /// Another card said this, to us or to all.
    pub fn claims(&mut self, now: u64, says: &Arp) {
        let (card, address) = says.from;
        match self.state {
            State::Probes(ours, _) => {
                let wants = ours.grant.address;
                // It has it, or asks for the same reason as we do.
                let probes = says.asks && address == NOBODY && says.to == wants;
                if address == wants || probes {
                    let server = ours.grant.server;
                    let address = wants;
                    self.sends(now, Says::Declines { server, address });
                    self.seeks(now, RESTS);
                }
            }
            State::Has(ours, _) if address == ours.grant.address && now >= self.defends => {
                self.defends = now.saturating_add(DEFENDS);
                self.does(Do::Claimed(card));
                self.does(Do::Announce(address));
            }
            _ => {}
        }
    }

    /// What is to be done by now, one after the other until there is nothing:
    /// to be asked for after each call of any of the others.
    pub fn step(&mut self, now: u64) -> Option<Do> {
        // One state may end in the next, which then has something to say.
        for _ in 0..MOST {
            if self.does == [None; MOST] && now >= self.next {
                self.due(now);
            }
        }
        let first = self.does.first_mut()?.take();
        self.does.rotate_left(1);
        first
    }

    fn due(&mut self, now: u64) {
        match self.state {
            // It is over while the cable is out.
            State::Out(_) => {
                if core::mem::take(&mut self.is_said) {
                    self.does(Do::Lost);
                }
                (self.state, self.next) = (State::Out(None), u64::MAX);
            }
            State::Seeks(times) => {
                if times == 0 {
                    self.transaction(now);
                }
                self.sends(now, Says::Discover);
                self.state = State::Seeks(times.saturating_add(1));
                self.next = now.saturating_add(self.waits(times));
            }
            State::Takes(_, TAKES..) => self.seeks(now, 0),
            State::Takes(offer, times) => {
                let (server, address) = (offer.server, offer.address);
                self.sends(now, Says::Takes { server, address });
                self.state = State::Takes(offer, times.saturating_add(1));
                self.next = now.saturating_add(self.waits(times));
            }
            State::Again(ours, _) if now >= ours.end() => self.seeks(now, 0),
            State::Again(ours, AGAIN..) => {
                if self.is_same {
                    self.has(ours);
                    self.longer(now, ours);
                } else {
                    self.seeks(now, 0);
                }
            }
            State::Again(ours, times) => {
                self.sends(now, Says::Again(ours.grant.address));
                self.state = State::Again(ours, times.saturating_add(1));
                self.next = now.saturating_add(AGAIN_APART).min(ours.end());
            }
            State::Probes(ours, PROBES..) => {
                self.has(ours);
                self.does(Do::Announce(ours.grant.address));
            }
            State::Probes(ours, times) => {
                self.does(Do::Probe(ours.grant.address));
                let times = times.saturating_add(1);
                self.state = State::Probes(ours, times);
                let wait = if times == PROBES {
                    FREE_AFTER
                } else {
                    PROBES_APART
                };
                self.next = now.saturating_add(wait);
            }
            State::Has(ours, _) => self.longer(now, ours),
        }
    }

    /// Ask for more time, or it is over.
    fn longer(&mut self, now: u64, ours: Ours) {
        let (State::Has(_, before), end) = (self.state, ours.end()) else {
            return;
        };
        if now >= end {
            self.seeks(now, 0);
            return;
        }
        let (_, any) = ours.grant.asks;
        let any = ours.after(any);
        // Who gave it isn't known to an instance that came after.
        let knows = ours.grant.server != NOBODY;
        let (asks, until) = if now < any && knows {
            (Asks::Its, any)
        } else {
            (Asks::Any, end)
        };
        if asks != before {
            self.transaction(now);
        }
        let server = (asks == Asks::Its).then_some((ours.grant.server, ours.card));
        self.sends(now, Says::Longer(ours.grant.address, server));
        self.state = State::Has(ours, asks);
        let half = until.saturating_sub(now) / 2;
        self.next = now.saturating_add(half.max(LONGER)).min(until);
    }

    /// When [`Lease::step`] has something again.
    #[must_use]
    pub const fn next(&self) -> u64 {
        self.next
    }
}
