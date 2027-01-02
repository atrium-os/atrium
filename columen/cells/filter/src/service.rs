//! The calls of the lanes and of the uplink, over what there is.

use crate::address::Address;
use crate::calls::{
    back, About, Fact, ABOUT, ANOTHER, AROUND, BEGIN, DONE, EXCHANGE, FACT, INTERNET, LANE, MORE,
    NETWORK, REFUSED, ROOM, UPLINK,
};
use crate::flows::Flows;
use crate::judge::{Remote, Rule, Way, World};
use crate::packet::Kind;
use crate::ports::{Ports, MOST_SINGLE};
use crate::rounds::{Broken, Ground, Slots, Step, Work, LONGEST, MOST_LANE_SLOTS};
use crate::uplink::{Not, Told};
use crate::{MOST_LANES, MOST_RULES};
use columen_net::calls::{given, woken};
use columen_net::SLOT;
use columen_rt::badge::InstanceBadge;
use columen_rt::secret::Secret;

pub use columen_net::service::Request;

/// Who is to be answered, and how.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Answer {
    /// This one, now, with the first so many words.
    Now(u16, usize),
    /// This one, now, and with it a capability to the bell of this one
    /// ([`MOST_LANES`] is the uplink's).
    Bell(usize, usize),
    /// This one later, when the lane had its turn.
    Later(u8),
}

/// What came of a request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Heard {
    /// To whoever asked.
    pub answer: Answer,
    /// A call of this lane waited, which is now over: it is refused.
    pub ends: Option<u8>,
}

/// A lane, by who may have it.
#[derive(Clone, Copy, Debug)]
struct Lane {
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
pub struct Filter<'f> {
    /// The number of this instance.
    pub epoch: u64,
    /// Who has which slot, and whose turn it is.
    pub work: &'f mut Work,
    lanes: [Option<Lane>; MOST_LANES],
    world: &'f mut World,
    told: Told,
    flows: [Flows<'f>; MOST_LANES],
    secret: Secret,
    /// How often the lanes' addresses and ports became others.
    changes: u64,
    /// A bit for each lane that has not heard of the last change.
    rings: u8,
}

const KINDS: [Kind; 3] = [Kind::Tcp, Kind::Udp, Kind::Echo];

/// What a lane with these rights may.
fn rules(rights: u32) -> [Option<Rule>; MOST_RULES] {
    let places = [(INTERNET, Remote::Internet), (AROUND, Remote::Around)];
    let places = places.into_iter().filter(|(may, _)| rights & may != 0);
    let all = places.flat_map(|(_, remote)| {
        KINDS.map(|kind| Rule {
            way: Way::Out,
            kind,
            remote,
            ports: if kind == Kind::Echo {
                (0, 0)
            } else {
                (1, u16::MAX)
            },
        })
    });
    let mut rules = [None; MOST_RULES];
    for (to, rule) in rules.iter_mut().zip(all) {
        *to = Some(rule);
    }
    rules
}

impl<'f> Filter<'f> {
    /// With these lanes, by the entry in the plan and how many bytes are
    /// shared with it, in the order of the plan. Nothing if they are too
    /// many. `work` and `world` are new ones, which are large.
    pub fn new(
        (work, world): (&'f mut Work, &'f mut World),
        lanes: impl Iterator<Item = (usize, u64)>,
        flows: [Flows<'f>; MOST_LANES],
        secret: Secret,
    ) -> Option<Filter<'f>> {
        let mut all = [None; MOST_LANES];
        let mut free = all.iter_mut();
        for (entry, bytes) in lanes {
            let slots = bytes.checked_div(SLOT.into())?;
            let most = u64::try_from(MOST_LANE_SLOTS).ok()?;
            *free.next()? = Some(Lane {
                entry,
                slots: u8::try_from(slots.min(most)).ok()?,
                instance: 0,
                waits: false,
            });
        }
        Some(Filter {
            epoch: 0,
            work,
            lanes: all,
            world,
            told: Told::NOTHING,
            flows,
            secret,
            changes: 0,
            rings: 0,
        })
    }

    fn lane(&mut self, n: u8) -> Option<&mut Lane> {
        self.lanes.get_mut(usize::from(n))?.as_mut()
    }

    /// Which lane is this entry's.
    fn lane_of(&self, entry: usize) -> Option<u8> {
        let mut all = (0u8..).zip(&self.lanes);
        all.find_map(|(n, lane)| (lane.as_ref()?.entry == entry).then_some(n))
    }

    /// Do what is asked. The words of the request are the first `count` of
    /// `room`, and those of an answer the first of its count.
    pub fn handle(&mut self, request: Request, room: &mut [u64; ROOM]) -> Heard {
        let mut ends = None;
        let answer = self.answer(request, room, &mut ends);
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
    ) -> Option<Answer> {
        let badge = InstanceBadge::from_raw(request.badge);
        let words = room.get(..request.count)?;
        let count = match request.label {
            BEGIN if badge.may(UPLINK) && request.count == 0 => {
                let lanes = self.lanes.iter().flatten().count();
                let count = self.begun(u64::try_from(lanes).ok()?, room);
                return Some(Answer::Bell(MOST_LANES, count));
            }
            NETWORK | MORE if badge.may(UPLINK) => {
                self.tell(words, request.label == NETWORK).ok()?;
                0
            }
            BEGIN | EXCHANGE | ABOUT if badge.may(LANE) => {
                let n = self.lane_of(badge.entry())?;
                return self.ask(n, badge, request, room, ends);
            }
            _ => return None,
        };
        Some(Answer::Now(DONE, count))
    }

    fn begun(&self, many: u64, room: &mut [u64; ROOM]) -> usize {
        let words = [self.epoch, many, LONGEST.into(), self.changes];
        say(room, words)
    }

    /// What a lane asks.
    fn ask(
        &mut self,
        n: u8,
        badge: InstanceBadge,
        request: Request,
        room: &mut [u64; ROOM],
        ends: &mut Option<u8>,
    ) -> Option<Answer> {
        let epoch = self.epoch;
        let lane = self.lane(n)?;
        let (slots, began) = (lane.slots, lane.instance == badge.number());
        match request.label {
            BEGIN if request.count == 0 => {
                lane.instance = badge.number();
                if core::mem::take(&mut lane.waits) {
                    *ends = Some(n);
                }
                self.work.begin(n, slots)?;
                // Answers to the one before are for nobody.
                self.flows.get_mut(usize::from(n))?.forget();
                *self.world.rules.get_mut(usize::from(n))? = rules(badge.rights());
                let count = self.begun(slots.into(), room);
                Some(Answer::Bell(n.into(), count))
            }
            ABOUT if request.count == 0 => {
                let about = self.about(n);
                Some(Answer::Now(DONE, say(room, about.words())))
            }
            EXCHANGE => {
                let words = room.get(..request.count)?;
                let [said, wakes, gives @ ..] = words else {
                    return None;
                };
                if *said != epoch || !began {
                    return Some(Answer::Now(ANOTHER, say(room, [epoch])));
                }
                // One thread of it at a time.
                if lane.waits {
                    return None;
                }
                lane.waits = true;
                let wakes = woken(*wakes);
                let gives = gives.iter().map(|word| given(*word));
                let went = wakes.and_then(|wakes| self.work.exchange(n, wakes, gives));
                if went.is_none() {
                    self.lane(n)?.waits = false;
                }
                went.map(|()| Answer::Later(n))
            }
            _ => None,
        }
    }

    /// Who a lane is, and what became of its packets.
    fn about(&self, n: u8) -> About {
        let own = || self.world.own.iter().flatten();
        let mut single = [0; MOST_SINGLE];
        for (to, port) in single.iter_mut().zip(self.world.ports.single_of(n)) {
            *to = port;
        }
        let counts = self.work.counts(n);
        About {
            changes: self.changes,
            four: own().find(|own| own.lane.is_none()).map(|own| own.address),
            six: own().find(|own| own.lane == Some(n)).map(|own| own.address),
            blocks: self.world.ports.blocks_of(n),
            single,
            sent: counts.sent,
            came: counts.came,
            lost: counts.lost,
            refused: counts.refused,
        }
    }

    /// The uplink says what the network is, or more of it.
    fn tell(&mut self, words: &[u64], anew: bool) -> Result<(), Not> {
        let (facts, rest) = words.as_chunks::<FACT>();
        if !rest.is_empty() {
            return Err(Not::Full);
        }
        let mut told = if anew { Told::NOTHING } else { self.told };
        for fact in facts {
            match Fact::of(*fact).ok_or(Not::Address)? {
                Fact::Address(address, bits, lane) => {
                    let there = |n| self.lanes.get(usize::from(n)).is_some_and(Option::is_some);
                    if !lane.is_none_or(there) || self.is_anothers(address, lane) {
                        return Err(Not::Address);
                    }
                    told.address(address, bits.into(), lane)?;
                }
                Fact::Router(address) => told.router(address)?,
                Fact::Neighbour(address, hardware) => told.neighbour(address, hardware)?,
            }
        }
        let other = *told.own() != self.world.own || told.network() != self.told.network();
        self.told = told;
        if other {
            self.world.own = *self.told.own();
            let parts = self.lanes.each_ref().map(|lane| lane.is_some().into());
            let network = self.told.network();
            self.world.ports = Ports::drawn(&self.secret, network, parts, [None; MOST_SINGLE]);
            for flows in &mut self.flows {
                flows.forget();
            }
            self.changes = self.changes.saturating_add(1);
            self.rings = u8::MAX;
        }
        Ok(())
    }

    /// Whether another lane has this address now.
    fn is_anothers(&self, address: Address, lane: Option<u8>) -> bool {
        let mut own = self.world.own.iter().flatten();
        own.any(|own| own.address == address && own.lane != lane)
    }

    /// How often the addresses or the network became others: each time all
    /// ports are drawn anew, and who asked for what is forgotten.
    #[must_use]
    pub const fn changes(&self) -> u64 {
        self.changes
    }

    /// Do one turn ([`Work::step`]).
    ///
    /// # Errors
    /// Those of that.
    pub fn step<S: Slots>(&mut self, slots: &mut S, now: u64) -> Result<Step, Broken> {
        self.work.step(&mut Ground {
            world: self.world,
            told: &self.told,
            secret: &self.secret,
            flows: &mut self.flows,
            slots,
            now,
        })
    }

    /// A lane that is to be answered now, and with how many words of `room`.
    pub fn answers(&mut self, room: &mut [u64; ROOM]) -> Option<(u8, usize)> {
        let n = self.work.answers()?;
        self.lane(n)?.waits = false;
        let mut count = say(room, [self.epoch]);
        for to in room.iter_mut().skip(count).take(MOST_LANE_SLOTS) {
            let Some((slot, how)) = self.work.done(n) else {
                break;
            };
            *to = back(slot, how);
            count = count.saturating_add(1);
        }
        Some((n, count))
    }

    /// A lane whose bell is to be rung now.
    pub fn wakes(&mut self) -> Option<u8> {
        if let Some(n) = self.work.wakes() {
            return Some(n);
        }
        let n = u8::try_from(self.rings.trailing_zeros()).ok()?;
        self.rings &= !1u8.checked_shl(n.into())?;
        Some(n)
    }
}

/// How many words these are, which are in `room` now.
fn say<const N: usize>(room: &mut [u64; ROOM], words: [u64; N]) -> usize {
    for (to, from) in room.iter_mut().zip(words) {
        *to = from;
    }
    N
}
