//! The calls of the apps, over what there is.

use crate::calls::{
    back, About, ABOUT, ANOTHER, APP, AROUND, BEGIN, CLOSE, DONE, ECHO, ECHOES, EXCHANGE, FULL,
    INTERNET, LATER, NAMES, OPEN, REFUSED, ROOM, UDP,
};
use crate::sockets::No;
use crate::work::{Work, MOST_APP_SLOTS};
use crate::MOST_APPS;
use columen_filter::address::Address;
use columen_filter::calls::{whole, About as Lane};
use columen_filter::packet::Kind;
use columen_net::calls::{given, woken};
use columen_net::SLOT;
use columen_rt::badge::InstanceBadge;

pub use columen_net::service::Request;

/// Who is to be answered, and how.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Answer {
    /// This one, now, with this label and the first so many words.
    Now(u16, usize),
    /// This one, now, and with it a capability to the bell of this app.
    Bell(usize, usize),
    /// This one later, when the app had its turn.
    Later(u8),
}

/// What came of a request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Heard {
    /// To whoever asked.
    pub answer: Answer,
    /// A call of this app waited, which is now over: it is refused.
    pub ends: Option<u8>,
}

/// An app, by who may have its place.
#[derive(Clone, Copy, Debug)]
struct App {
    /// Its entry in the plan.
    entry: usize,
    /// How many slots there are in the memory that is shared with it.
    slots: u8,
    /// The instance that began, or nought.
    instance: u64,
    /// A call of its waits.
    waits: bool,
}

/// All that this cell knows.
pub struct Stack {
    /// The number of this instance.
    pub epoch: u64,
    /// Who has which slot, and whose turn it is.
    pub work: Work,
    apps: [Option<App>; MOST_APPS],
    about: About,
    /// A bit for each app that has not heard of the last change: at first all,
    /// as they may wait for what the stack before this one had.
    rings: u32,
}

const NOTHING: About = About {
    changes: 0,
    networks: 0,
    four: None,
    bits: 0,
    names: [[0; 4]; 3],
    longest: 0,
    is_in: false,
};

impl Stack {
    /// With these apps, by the entry in the plan and how many bytes are
    /// shared with it, in the order of the plan. Nothing if they are too
    /// many.
    pub fn new(work: Work, apps: impl Iterator<Item = (usize, u64)>, epoch: u64) -> Option<Stack> {
        let mut all = [None; MOST_APPS];
        let mut free = all.iter_mut();
        for (entry, bytes) in apps {
            let slots = bytes.checked_div(SLOT.into())?;
            let most = u64::try_from(MOST_APP_SLOTS).ok()?;
            *free.next()? = Some(App {
                entry,
                slots: u8::try_from(slots.min(most)).ok()?,
                instance: 0,
                waits: false,
            });
        }
        Some(Stack {
            epoch,
            work,
            apps: all,
            about: NOTHING,
            rings: u32::MAX,
        })
    }

    fn app(&mut self, n: u8) -> Option<&mut App> {
        self.apps.get_mut(usize::from(n))?.as_mut()
    }

    /// Which app is this entry's.
    fn app_of(&self, entry: usize) -> Option<u8> {
        let mut all = (0u8..).zip(&self.apps);
        all.find_map(|(n, app)| (app.as_ref()?.entry == entry).then_some(n))
    }

    /// What the filter says of the network. Whoever is to hear of it is woken
    /// if anything of it is new.
    pub fn network(&mut self, lane: &Lane) {
        let other = self.work.network(lane);
        let (_, is_in) = lane.cable;
        let before = self.about;
        let about = About {
            changes: before.changes,
            networks: before.networks.saturating_add(other.into()),
            four: lane.four.and_then(Address::as_four),
            bits: lane.bits,
            names: lane.names,
            longest: self.work.longest(),
            is_in,
        };
        if about != before {
            self.about = About {
                changes: before.changes.saturating_add(1),
                ..about
            };
            self.rings = u32::MAX;
        }
    }

    /// Do what is asked, in this `second`. The words of the request are the
    /// first `count` of `room`, and those of an answer the first of its
    /// count.
    pub fn handle(&mut self, request: Request, room: &mut [u64; ROOM], second: u32) -> Heard {
        let mut ends = None;
        let answer = self.answer(request, room, &mut ends, second);
        Heard {
            answer: answer.unwrap_or(Answer::Now(REFUSED, 0)),
            ends,
        }
    }

    fn answer(
        &mut self,
        request: Request,
        room: &mut [u64; ROOM],
        ends: &mut Option<u8>,
        second: u32,
    ) -> Option<Answer> {
        let badge = InstanceBadge::from_raw(request.badge);
        if !badge.may(APP) {
            return None;
        }
        let (epoch, about) = (self.epoch, self.about);
        let n = self.app_of(badge.entry())?;
        let app = self.app(n)?;
        let began = app.instance == badge.number();
        match request.label {
            BEGIN if request.count == 0 => {
                app.instance = badge.number();
                if core::mem::take(&mut app.waits) {
                    *ends = Some(n);
                }
                let slots = app.slots;
                self.work.begin(n, slots, badge.rights(), second)?;
                let count = say(room, [epoch, slots.into(), about.changes]);
                return Some(Answer::Bell(n.into(), count));
            }
            ABOUT if request.count == 0 => {
                return Some(Answer::Now(DONE, say(room, about.words())));
            }
            EXCHANGE | OPEN | CLOSE => {}
            _ => return None,
        }
        let (said, words) = room.get(..request.count)?.split_first()?;
        if *said != epoch || !began {
            return Some(Answer::Now(ANOTHER, say(room, [epoch])));
        }
        match (request.label, words) {
            (EXCHANGE, [wakes, gives @ ..]) => {
                // One thread of it at a time.
                if app.waits {
                    return None;
                }
                let wakes = woken(*wakes)?;
                let gives = gives.iter().map(|word| given(*word));
                self.work.exchange(n, wakes, gives)?;
                self.app(n)?.waits = true;
                Some(Answer::Later(n))
            }
            (OPEN, [kind, high, low, port]) => {
                let kind = match *kind {
                    UDP if badge.rights() & (INTERNET | AROUND | NAMES) != 0 => Kind::Udp,
                    ECHO if badge.may(ECHOES) => Kind::Echo,
                    _ => return None,
                };
                let only = only(kind, whole([*high, *low]), *port)?;
                let opened = self.work.sockets().open(n.into(), kind, only, second);
                Some(match opened {
                    Ok((number, port)) => Answer::Now(DONE, say(room, [number, port.into()])),
                    Err(No::Full) => Answer::Now(FULL, 0),
                    Err(No::Later) => Answer::Now(LATER, 0),
                })
            }
            (CLOSE, [number]) => {
                let closed = self.work.sockets().close(n.into(), *number, second);
                closed.then_some(Answer::Now(DONE, 0))
            }
            _ => None,
        }
    }

    /// An app that is to be answered now, and with how many words of `room`.
    pub fn answers(&mut self, room: &mut [u64; ROOM]) -> Option<(u8, usize)> {
        let n = self.work.answers()?;
        self.app(n)?.waits = false;
        let mut count = say(room, [self.epoch, self.about.changes]);
        for to in room.iter_mut().skip(count).take(MOST_APP_SLOTS) {
            let Some((slot, how)) = self.work.done(n) else {
                break;
            };
            *to = back(slot, how);
            count = count.saturating_add(1);
        }
        Some((n, count))
    }

    /// An app whose bell is to be rung now.
    pub fn wakes(&mut self) -> Option<u8> {
        if let Some(n) = self.work.wakes() {
            return Some(n);
        }
        let n = u8::try_from(self.rings.trailing_zeros()).ok()?;
        self.rings &= !1u32.checked_shl(n.into())?;
        Some(n)
    }
}

/// Who alone a socket is to be for, if anybody: nothing if that can't be.
#[allow(clippy::option_option)]
fn only(kind: Kind, address: Address, port: u64) -> Option<Option<(Address, u16)>> {
    let port = u16::try_from(port).ok()?;
    if address == Address(0) {
        return (port == 0).then_some(None);
    }
    let needs = kind == Kind::Udp;
    let is = address.is_four() && (port != 0) == needs;
    is.then_some(Some((address, port)))
}

/// How many words these are, which are in `room` now.
fn say<const N: usize>(room: &mut [u64; ROOM], words: [u64; N]) -> usize {
    for (to, from) in room.iter_mut().zip(words) {
        *to = from;
    }
    N
}
