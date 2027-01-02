//! Who has which slot, and whose turn it is
//! (docs/spec/columen-network-filter.md §3, §7).
//!
//! The lanes put down what they want sent, the card what came. [`Work::step`]
//! does one turn of one of them: up to [`SHARE`] of what it costs, and then
//! it is the next one's. Between two steps the cell hears who calls.

use crate::address::Address;
use crate::credit::Credit;
use crate::flows::Flows;
use crate::frames::{self, Form, ARPS, DECLINES, DHCPS, LONGEST_OUT};
use crate::judge::{Comes, Goes, World};
use crate::pace::Pace;
use crate::packet::{bytes, short, Why, HEADS};
use crate::proof::Proof;
use crate::queue::Queue;
use crate::uplink::Told;
use crate::wants::Wants;
use crate::MOST_LANES;
use columen_net::{Back, Give, Wakes, AROUND, MOST_SLOTS, SHORTEST};
use columen_rt::secret::Secret;

/// What one of them may cost in a turn.
pub const SHARE: usize = 16384;
/// What a packet costs besides its bytes.
pub const EACH: usize = 512;
/// The most slots of a lane.
pub const MOST_LANE_SLOTS: usize = 64;
/// The longest packet.
pub const LONGEST: u16 = 1500;
/// The shortest: a header of IPv4, and nothing.
pub const LEAST: u16 = 20;

/// The card, among those that have turns. The lanes come before it.
const CARD: usize = MOST_LANES;

/// A slot: whose memory it is in, and which.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Place {
    /// What we share with the driver.
    Card(u8),
    /// What we share with this lane.
    Lane(u8, u8),
}

/// The memory of all the slots, which the card and the lanes may write to at
/// any time.
pub trait Slots {
    /// Read from so many bytes after the slot's start.
    fn read(&self, from: Place, at: usize, into: &mut [u8]) -> Option<()>;
    /// Write there.
    fn write(&mut self, to: Place, at: usize, bytes: &[u8]) -> Option<()>;
    /// The bytes from `start` up to `end` of one slot are in the other.
    fn copy(&mut self, from: Place, to: Place, start: usize, end: usize) -> Option<()>;
}

/// How a slot comes back to a lane.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Done {
    /// The packet is on its way.
    Sent,
    /// It did not go.
    Refused(Why),
    /// A packet of so many bytes came.
    Filled(u16),
}

/// What became of a lane's packets, and of those for it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Counts {
    /// Packets that went, and their bytes.
    pub sent: [u64; 2],
    /// Packets that came, and their bytes.
    pub came: [u64; 2],
    /// Packets that came for it when it had no empty slot.
    pub lost: u64,
    /// Those that didn't go, by [`Why`].
    pub refused: [u64; Why::ALL.len()],
}

fn add(count: &mut [u64; 2], length: u16) {
    let [packets, bytes] = count;
    *packets = packets.wrapping_add(1);
    *bytes = bytes.wrapping_add(length.into());
}

/// One that a lane wants sent: the slot, its length, and if it waited for
/// its receiver until when.
#[derive(Clone, Copy, Debug)]
struct Packet {
    slot: u8,
    length: u16,
    until: Option<u64>,
}

/// What there is of a lane.
#[derive(Clone, Copy, Debug)]
pub struct Lane {
    /// How many slots it has.
    slots: u8,
    /// A bit for each that is ours: in one of the four below.
    ours: u64,
    /// To be sent.
    sends: Queue<Packet, MOST_LANE_SLOTS>,
    /// To be sent once it is known to whom.
    waits: Queue<Packet, MOST_LANE_SLOTS>,
    /// Empty.
    empty: Queue<u8, MOST_LANE_SLOTS>,
    /// To be told.
    done: Queue<(u8, Done), MOST_LANE_SLOTS>,
    /// It has called, and waits for the answer.
    calls: bool,
    /// What it wants to be woken for.
    wakes: Wakes,
    /// What it may still cost.
    credit: Credit,
    counts: Counts,
}

const QUIET: Wakes = Wakes {
    filled: false,
    sent: false,
};

impl Lane {
    /// Nobody has it.
    pub const NONE: Lane = Lane {
        slots: 0,
        ours: 0,
        sends: Queue::NONE,
        waits: Queue::NONE,
        empty: Queue::NONE,
        done: Queue::NONE,
        calls: false,
        wakes: QUIET,
        credit: Credit::NONE,
        counts: Counts {
            sent: [0; 2],
            came: [0; 2],
            lost: 0,
            refused: [0; Why::ALL.len()],
        },
    };
}

/// What there is of the card's slots. The first ones are filled, and the
/// others sent.
#[derive(Clone, Copy, Debug)]
struct Card {
    /// The card's address.
    address: [u8; 6],
    /// How many slots are to be filled.
    fills: u8,
    /// A bit for each that the driver has.
    given: u128,
    /// Empty ones that it is to have.
    empty: Queue<u8, MOST_SLOTS>,
    /// Those that came, to be judged.
    came: Queue<(u8, u16), MOST_SLOTS>,
    /// Those in which something can be sent.
    free: Queue<u8, MOST_SLOTS>,
    /// Those that are to be sent.
    sends: Queue<(u8, u16), MOST_SLOTS>,
    credit: Credit,
    /// Frames that were for nobody here, or may not come in.
    strange: u64,
}

impl Card {
    const NONE: Card = Card {
        address: [0; 6],
        fills: 0,
        given: 0,
        empty: Queue::NONE,
        came: Queue::NONE,
        free: Queue::NONE,
        sends: Queue::NONE,
        credit: Credit::NONE,
        strange: 0,
    };
}

/// What a step did.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
    /// A turn of somebody.
    Did,
    /// The same, and with it everybody has had theirs: now the card is to
    /// hear of it.
    Round,
    /// There is nothing to do until the card, or a lane, gives something.
    Nothing,
}

/// Memory, or the driver, is not as it can be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Broken;

/// By what it is decided.
pub struct Ground<'a, 'f, S> {
    /// Who we are, and who may what.
    pub world: &'a World,
    /// Who is next on the way.
    pub told: &'a Told,
    /// For where a flow is looked for.
    pub secret: &'a Secret,
    /// What each lane asked for.
    pub flows: &'a mut [Flows<'f>; MOST_LANES],
    /// The slots.
    pub slots: &'a mut S,
    /// The time, in counts.
    pub now: u64,
}

/// All of it.
pub struct Work {
    /// Not in here, as it is most of it: a cell makes this on its stack.
    lanes: &'static mut [Lane; MOST_LANES],
    card: Card,
    /// Whose turn it is.
    turn: usize,
    /// Who has it was interrupted for want of a slot to send in, and gets no
    /// new share when it goes on.
    goes_on: bool,
    /// A bit for each lane that is to be answered.
    pub(crate) answers: u8,
    /// And for each that is to be woken.
    woken: u8,
    uplink: Option<Uplink>,
    /// Whom somebody wants to reach.
    wants: Wants,
    /// A bit for each neighbour, by its place, that somebody sent to since
    /// the uplink heard of it.
    used: u64,
}

/// The lane of the uplink, and how many of each it may still send.
#[derive(Clone, Copy, Debug)]
struct Uplink {
    lane: u8,
    second: u64,
    arps: Pace<ARPS>,
    dhcps: Pace<DHCPS>,
    declines: Pace<1>,
    proof: Proof,
}

/// What becomes of a packet of a lane's.
enum Fate {
    /// It is in the card's slot, with what stands before it.
    Goes,
    /// Who it goes to next is to be found out, until then.
    Waits(u64),
    /// It doesn't go.
    Not(Why),
}

fn bit(slot: u8) -> u64 {
    1u64.checked_shl(slot.into()).unwrap_or(0)
}

fn card_bit(slot: u8) -> u128 {
    1u128.checked_shl(slot.into()).unwrap_or(0)
}

/// The bytes of a frame before its packet: to whom, from whom, and what it is.
pub const BEFORE: usize = 14;
const _: () = assert!(AROUND == 14 && SHORTEST == 14);

/// What it is.
const FOUR: u16 = 0x0800;
const SIX: u16 = 0x86dd;

impl Work {
    /// Nobody is there yet: each of these is [`Lane::NONE`].
    #[must_use]
    pub const fn new(lanes: &'static mut [Lane; MOST_LANES]) -> Work {
        Work {
            lanes,
            card: Card::NONE,
            turn: 0,
            goes_on: false,
            answers: 0,
            woken: 0,
            uplink: None,
            wants: Wants::NONE,
            used: 0,
        }
    }

    // --- The uplink. ---

    /// This lane is the uplink's, by a clock that counts so much in a second.
    /// It has heard of nobody that is wanted, and is to hear of all that are
    /// known.
    pub(crate) fn is_uplinks(&mut self, lane: u8, second: u64) {
        // What it sent in this second it can't send once more by beginning
        // again.
        let same = self.uplink.filter(|uplink| uplink.lane == lane);
        self.uplink = same.or(Some(Uplink {
            lane,
            second,
            arps: Pace::new(second),
            dhcps: Pace::new(second),
            declines: Pace::new(second.saturating_mul(DECLINES)),
            proof: Proof::new(second),
        }));
        self.wants.again();
        self.used = u64::MAX;
    }

    /// The uplink's lane.
    #[must_use]
    pub(crate) fn uplink(&self) -> Option<u8> {
        self.uplink.map(|uplink| uplink.lane)
    }

    /// The card's address, or nought.
    #[must_use]
    pub(crate) const fn card(&self) -> [u8; 6] {
        self.card.address
    }

    /// The uplink has something to look at.
    pub(crate) fn rings_uplink(&mut self) {
        let is = self.uplink().map_or(0, bit);
        self.woken |= u8::try_from(is).unwrap_or(0);
    }

    /// One that somebody wants to reach, for the uplink: nobody is told
    /// twice, and not before it is so again.
    pub(crate) fn wanted(&mut self, told: &Told) -> Option<Address> {
        if let Some(address) = self.wants.say() {
            return Some(address);
        }
        while self.used != 0 {
            let place = self.used.trailing_zeros();
            self.used &= self.used.wrapping_sub(1);
            let known = usize::try_from(place).ok();
            if let Some(address) = known.and_then(|place| told.neighbour_at(place)) {
                return Some(address);
            }
        }
        None
    }

    /// Nobody needs to wait for this one any more: it is known, or nobody is
    /// there.
    pub(crate) fn is_found(&mut self, address: Address) {
        self.wants.is_over(address);
        self.goes_on();
    }

    /// It is another network now.
    pub(crate) fn is_elsewhere(&mut self) {
        (self.wants, self.used) = (Wants::NONE, 0);
        self.goes_on();
    }

    /// All that waited are judged once more, each when its lane has its turn.
    fn goes_on(&mut self) {
        for lane in self.lanes.iter_mut() {
            while let Some(packet) = lane.waits.take() {
                // There is a place for each slot.
                let _ = lane.sends.put(packet);
            }
        }
    }

    /// When the next one waited long enough.
    #[must_use]
    pub fn next(&self) -> u64 {
        let all = self.lanes.iter().flat_map(|lane| lane.waits.iter());
        let all = all.filter_map(|packet| packet.until);
        all.min().unwrap_or(u64::MAX)
    }

    /// Who waited long enough is told.
    pub fn is_late(&mut self, now: u64) {
        if now >= self.next() {
            self.goes_on();
        }
    }

    // --- What the driver says. ---

    /// The driver begins anew, and has the slots of `given`. Of all that
    /// there are, so many may be given to be filled and to be sent.
    ///
    /// # Errors
    /// There aren't enough.
    pub fn card_begins(
        &mut self,
        address: [u8; 6],
        (slots, sends, fills): (u8, u8, u8),
        given: u128,
    ) -> Result<(), Broken> {
        // Two halves, each no more than may be given at a time.
        let half = slots.checked_div(2).unwrap_or(0);
        let fills = half.min(fills);
        let end = fills.saturating_add(half.min(sends));
        if fills == 0 || end == fills || usize::from(end) > MOST_SLOTS {
            return Err(Broken);
        }
        self.card = Card {
            address,
            fills,
            given,
            strange: self.card.strange,
            ..Card::NONE
        };
        for slot in (0..end).filter(|slot| given & card_bit(*slot) == 0) {
            self.card_has(slot)?;
        }
        Ok(())
    }

    /// This one is ours again, with nothing in it.
    fn card_has(&mut self, slot: u8) -> Result<(), Broken> {
        let to = if slot < self.card.fills {
            &mut self.card.empty
        } else {
            &mut self.card.free
        };
        to.put(slot).ok_or(Broken)
    }

    /// Whether there is anything to give to the driver.
    #[must_use]
    pub const fn gives(&self) -> bool {
        !self.card.empty.is_empty() || !self.card.sends.is_empty()
    }

    /// Whether the driver has this one.
    #[cfg(test)]
    pub(crate) fn card_gave(&self, slot: u8) -> bool {
        self.card.given & card_bit(slot) != 0
    }

    /// Whether the driver has any, and so may have something for us.
    #[must_use]
    pub const fn awaits(&self) -> bool {
        self.card.given != 0
    }

    /// The next slot that the driver is to have. It has it from now on.
    pub fn give(&mut self) -> Option<(u8, Give)> {
        let (slot, give) = match self.card.sends.take() {
            Some((slot, length)) => (slot, Give::Send(length)),
            None => (self.card.empty.take()?, Give::Fill),
        };
        self.card.given |= card_bit(slot);
        Some((slot, give))
    }

    /// What the driver is to wake us for. That a slot was sent only if
    /// somebody waits for it.
    #[must_use]
    pub fn card_wakes(&self) -> Wakes {
        let waits = self.lanes.iter().any(|lane| !lane.sends.is_empty());
        Wakes {
            filled: true,
            sent: self.card.free.is_empty() && waits,
        }
    }

    /// The driver gives this one back.
    ///
    /// # Errors
    /// It hadn't it, or not for that.
    pub fn back(&mut self, slot: u8, how: Back) -> Result<(), Broken> {
        let is = card_bit(slot);
        if self.card.given & is == 0 {
            return Err(Broken);
        }
        let filled = slot < self.card.fills;
        self.card.given &= !is;
        match how {
            Back::Filled(length) if filled => self.card.came.put((slot, length)).ok_or(Broken),
            Back::Sent if !filled => self.card_has(slot),
            Back::Empty if filled => self.card_has(slot),
            _ => Err(Broken),
        }
    }

    // --- What a lane says. ---

    fn lane(&mut self, lane: u8) -> Option<&mut Lane> {
        self.lanes.get_mut(usize::from(lane))
    }

    /// A lane begins, and has all of its slots, of which there are so many.
    /// Nothing of what it gave before is ours any more: nothing is ever
    /// half done between two steps.
    pub fn begin(&mut self, lane: u8, slots: u8) -> Option<()> {
        let is = bit(lane);
        let to = self.lane(lane)?;
        let counts = to.counts;
        *to = Lane {
            slots: slots.min(u8::try_from(MOST_LANE_SLOTS).unwrap_or(0)),
            counts,
            ..Lane::NONE
        };
        // What stands for it is the old one's.
        let others = !u8::try_from(is).unwrap_or(0);
        self.answers &= others;
        self.woken &= others;
        Some(())
    }

    /// A lane gives these slots, and waits for its turn. All or none: none
    /// if one isn't its own, is there twice, or has a length that no packet
    /// has.
    pub fn exchange(
        &mut self,
        lane: u8,
        wakes: Wakes,
        gives: impl Iterator<Item = Option<(u8, Give)>> + Clone,
    ) -> Option<()> {
        let to = self.lane(lane)?;
        let mut ours = to.ours;
        for give in gives.clone() {
            let (slot, what) = give?;
            if slot >= to.slots || ours & bit(slot) != 0 {
                return None;
            }
            if matches!(what, Give::Send(length) if !(LEAST..=LONGEST).contains(&length)) {
                return None;
            }
            ours |= bit(slot);
        }
        for (slot, what) in gives.flatten() {
            // There is a place for each slot in each of them.
            match what {
                Give::Send(length) => to.sends.put(Packet {
                    slot,
                    length,
                    until: None,
                })?,
                Give::Fill => to.empty.put(slot)?,
            }
        }
        to.ours = ours;
        to.wakes = wakes;
        to.calls = true;
        Some(())
    }

    /// The next slot that comes back to this lane. Once it was answered with
    /// all there are, it is woken for the next.
    pub fn done(&mut self, lane: u8) -> Option<(u8, Done)> {
        let to = self.lane(lane)?;
        let (slot, how) = to.done.take()?;
        to.ours &= !bit(slot);
        Some((slot, how))
    }

    /// A lane that is to be answered now.
    pub fn answers(&mut self) -> Option<u8> {
        next_of(&mut self.answers)
    }

    /// A lane that is to be woken now.
    pub fn wakes(&mut self) -> Option<u8> {
        next_of(&mut self.woken)
    }

    /// What became of a lane's packets.
    #[must_use]
    pub fn counts(&self, lane: u8) -> Counts {
        let lane = self.lanes.get(usize::from(lane));
        lane.map_or(Counts::default(), |lane| lane.counts)
    }

    /// How many frames came that were for nobody here, or may not come in.
    #[must_use]
    pub const fn strange(&self) -> u64 {
        self.card.strange
    }

    /// How many empty slots we have of a lane.
    #[must_use]
    pub fn empty(&self, lane: u8) -> usize {
        let lane = self.lanes.get(usize::from(lane));
        lane.map_or(0, |lane| lane.empty.len())
    }

    /// A slot goes back to its lane, which may have to be woken for it.
    fn tell(&mut self, lane: u8, slot: u8, how: Done) -> Result<(), Broken> {
        let to = self.lane(lane).ok_or(Broken)?;
        to.done.put((slot, how)).ok_or(Broken)?;
        match how {
            Done::Sent => {}
            Done::Filled(length) => add(&mut to.counts.came, length),
            Done::Refused(why) => {
                let count = to.counts.refused.get_mut(usize::from(why.number()));
                let count = count.ok_or(Broken)?;
                *count = count.wrapping_add(1);
            }
        }
        let wants = match how {
            Done::Filled(_) => to.wakes.filled,
            Done::Sent | Done::Refused(_) => to.wakes.sent,
        };
        if wants && !to.calls {
            to.wakes = QUIET;
            self.woken |= u8::try_from(bit(lane)).unwrap_or(0);
        }
        Ok(())
    }

    // --- Whose turn it is. ---

    /// Do one turn.
    ///
    /// # Errors
    /// [`Broken`]: nothing that is known of the slots can be relied on.
    pub fn step<S: Slots>(&mut self, ground: &mut Ground<'_, '_, S>) -> Result<Step, Broken> {
        let mut round = false;
        for _ in 0..=CARD {
            if self.turn == CARD {
                let did = self.card_turn(ground)?;
                self.turn = 0;
                round = true;
                if did {
                    return Ok(Step::Round);
                }
                continue;
            }
            let lane = u8::try_from(self.turn).map_err(|_| Broken)?;
            let full = self.card.free.is_empty();
            let to = self.lane(lane).ok_or(Broken)?;
            let waits = !to.sends.is_empty();
            if waits && full {
                // Nobody can send. It stays this one's turn, or whoever is
                // lucky with the next free slot would have them all. Who has
                // called needn't wait for that.
                for (lane, _) in (0u8..).zip(0..MOST_LANES) {
                    self.answer(lane);
                }
                let did = self.card_turn(ground)?;
                let some = did || self.answers != 0;
                return Ok(if some { Step::Round } else { Step::Nothing });
            }
            let did = !waits || self.lane_turn(lane, ground)?;
            if did {
                let called = self.answer(lane);
                self.turn = self.turn.saturating_add(1);
                self.goes_on = false;
                if !waits && !called {
                    continue;
                }
            }
            return Ok(if round { Step::Round } else { Step::Did });
        }
        Ok(Step::Nothing)
    }

    /// If it has called it is to be answered: whether it has.
    fn answer(&mut self, lane: u8) -> bool {
        let is = u8::try_from(bit(lane)).unwrap_or(0);
        let Some(to) = self.lane(lane) else {
            return false;
        };
        let called = core::mem::take(&mut to.calls);
        if called {
            self.answers |= is;
        }
        called
    }

    /// Send what this lane has, up to its share: whether that is all for now,
    /// or a slot to send in is wanting.
    fn lane_turn<S: Slots>(
        &mut self,
        lane: u8,
        ground: &mut Ground<'_, '_, S>,
    ) -> Result<bool, Broken> {
        let new = !core::mem::replace(&mut self.goes_on, true);
        let to = self.lane(lane).ok_or(Broken)?;
        if new {
            // What is left is less than a packet costs, or nothing.
            to.credit.gets(SHARE);
        }
        loop {
            let to = self.lane(lane).ok_or(Broken)?;
            let Some(packet) = to.sends.first() else {
                to.credit = Credit::NONE;
                return Ok(true);
            };
            let (slot, length) = (packet.slot, packet.length);
            let Some(left) = to.credit.after(cost(length)) else {
                return Ok(true);
            };
            let Some(free) = self.card.free.first() else {
                return Ok(false);
            };
            let to = self.lane(lane).ok_or(Broken)?;
            to.credit = left;
            let _ = to.sends.take();
            let fate = if self.uplink() == Some(lane) {
                self.says(packet, free, ground)?
            } else {
                self.send(lane, packet, free, ground)?
            };
            let how = match fate {
                Fate::Goes => {
                    let _ = self.card.free.take();
                    let frame = length.saturating_add(AROUND);
                    self.card.sends.put((free, frame)).ok_or(Broken)?;
                    let to = self.lane(lane).ok_or(Broken)?;
                    add(&mut to.counts.sent, length);
                    Done::Sent
                }
                Fate::Waits(until) => {
                    let until = Some(until);
                    let to = self.lane(lane).ok_or(Broken)?;
                    to.waits.put(Packet { until, ..packet }).ok_or(Broken)?;
                    continue;
                }
                Fate::Not(why) => Done::Refused(why),
            };
            self.tell(lane, slot, how)?;
        }
    }

    /// Judge a frame of the uplink, and if it may go put it in this slot of
    /// the card.
    fn says<S: Slots>(
        &mut self,
        packet: Packet,
        free: u8,
        ground: &mut Ground<'_, '_, S>,
    ) -> Result<Fate, Broken> {
        let uplink = self.uplink.as_mut().ok_or(Broken)?;
        let (from, to) = (Place::Lane(uplink.lane, packet.slot), Place::Card(free));
        let mut all = [0u8; LONGEST_OUT];
        let long = usize::from(packet.length).saturating_add(BEFORE);
        let Some(all) = all.get_mut(..long) else {
            return Ok(Fate::Not(Why::Uplinks));
        };
        // Only the copy counts.
        ground.slots.read(from, 0, all).ok_or(Broken)?;
        let ours = ground.told.four().map(|(address, _)| address);
        let four = ours.and_then(Address::as_four);
        let may = match frames::out(all, self.card.address, ours) {
            Ok(Form::Asks(address)) => {
                let may = uplink.arps.may(ground.now);
                if may {
                    uplink.proof.asks(ground.now, address, four);
                }
                may
            }
            // It may be that another has it.
            Ok(Form::Arp) if !four.is_some_and(|four| uplink.proof.may(ground.now, four)) => {
                return Ok(Fate::Not(Why::Source));
            }
            Ok(Form::Arp) => uplink.arps.may(ground.now),
            Ok(Form::Dhcp) => uplink.dhcps.may(ground.now),
            Ok(Form::Declines) => uplink.dhcps.may(ground.now) && uplink.declines.may(ground.now),
            Err(why) => return Ok(Fate::Not(why)),
        };
        if !may {
            return Ok(Fate::Not(Why::NoRule));
        }
        ground.slots.write(to, 0, all).ok_or(Broken)?;
        Ok(Fate::Goes)
    }

    /// Who this goes to next is not known: whether to wait for that.
    fn finds(&mut self, lane: u8, packet: Packet, next: Option<Address>, now: u64) -> Fate {
        let no = Fate::Not(Why::NoWay);
        let (Some(next), Some(uplink)) = (next, self.uplink) else {
            return no;
        };
        // It waited already, and as long as somebody looks it goes on.
        if let Some(until) = packet.until {
            let looks = now < until && self.wants.has(next, now);
            return if looks { Fate::Waits(until) } else { no };
        }
        let Some((until, is_new)) = self.wants.want(next, lane, (now, uplink.second)) else {
            return no;
        };
        if is_new {
            self.rings_uplink();
        }
        Fate::Waits(until)
    }

    /// Judge a packet of a lane, and if it may go put it in this slot of the
    /// card.
    fn send<S: Slots>(
        &mut self,
        lane: u8,
        packet: Packet,
        free: u8,
        ground: &mut Ground<'_, '_, S>,
    ) -> Result<Fate, Broken> {
        let (slot, long) = (packet.slot, usize::from(packet.length));
        let around = BEFORE;
        let (from, to) = (Place::Lane(lane, slot), Place::Card(free));
        let mut head = [0u8; HEADS];
        let head = head.get_mut(..long.min(HEADS)).ok_or(Broken)?;
        ground.slots.read(from, around, head).ok_or(Broken)?;
        // From here on only the copy counts.
        let goes = match ground.world.out(lane, head, long) {
            Ok(goes) => goes,
            Err(why) => return Ok(Fate::Not(why)),
        };
        let Some((there, kind)) = where_to(head) else {
            return Ok(Fate::Not(Why::Broken));
        };
        let hop = ground.told.hop(there);
        let Some((place, next)) = hop.and_then(|hop| ground.told.card(hop)) else {
            return Ok(self.finds(lane, packet, hop, ground.now));
        };
        self.used |= u8::try_from(place).map_or(0, bit);
        if let Goes::Asks(key, turn) = goes {
            let flows = ground.flows.get_mut(usize::from(lane)).ok_or(Broken)?;
            flows.went(ground.secret, key, turn, ground.now);
        }
        let mut before = [0u8; BEFORE];
        let parts = next.iter().chain(&self.card.address);
        let bytes = parts.copied().chain(kind.to_be_bytes());
        for (to, byte) in before.iter_mut().zip(bytes) {
            *to = byte;
        }
        let slots = &mut *ground.slots;
        slots.write(to, 0, &before).ok_or(Broken)?;
        slots.write(to, around, head).ok_or(Broken)?;
        let (start, end) = (head.len(), long);
        if start < end {
            let (start, end) = (start.saturating_add(around), end.saturating_add(around));
            slots.copy(from, to, start, end).ok_or(Broken)?;
        }
        Ok(Fate::Goes)
    }

    /// Hand out what came, up to the card's share: whether there was
    /// anything.
    fn card_turn<S: Slots>(&mut self, ground: &mut Ground<'_, '_, S>) -> Result<bool, Broken> {
        if self.card.came.is_empty() {
            return Ok(false);
        }
        self.card.credit.gets(SHARE);
        while let Some((slot, length)) = self.card.came.first() {
            let Some(left) = self.card.credit.after(cost(length)) else {
                break;
            };
            self.card.credit = left;
            let _ = self.card.came.take();
            if self.bring((slot, length), ground)?.is_none() {
                self.card.strange = self.card.strange.wrapping_add(1);
            }
            self.card_has(slot)?;
        }
        if self.card.came.is_empty() {
            self.card.credit = Credit::NONE;
        }
        Ok(true)
    }

    /// Judge a frame that came, and put its packet in a slot of whose it is.
    /// Nothing if it is nobody's.
    fn bring<S: Slots>(
        &mut self,
        (slot, length): (u8, u16),
        ground: &mut Ground<'_, '_, S>,
    ) -> Result<Option<()>, Broken> {
        let around = BEFORE;
        let Some(long) = usize::from(length).checked_sub(around) else {
            return Ok(None);
        };
        let from = Place::Card(slot);
        let mut before = [0u8; BEFORE];
        ground.slots.read(from, 0, &mut before).ok_or(Broken)?;
        let to: Result<[u8; 6], Why> = bytes(&before, 0);
        let mut head = [0u8; HEADS];
        let head = head.get_mut(..long.min(HEADS)).ok_or(Broken)?;
        ground.slots.read(from, around, head).ok_or(Broken)?;
        if let Some(lane) = self.uplink() {
            if frames::is_for_it(&before, head, long, self.card.address) {
                self.hears(short(&before, 12).ok(), head, ground.now);
                let long = u16::try_from(long).ok().filter(|long| *long <= LONGEST);
                let Some(long) = long else {
                    return Ok(None);
                };
                // It is a whole frame that the uplink is given.
                return self.puts(from, lane, (&before, head, long), ground);
            }
        }
        let kind = where_to(head).map(|(_, kind)| kind);
        if to != Ok(self.card.address) || kind.is_none() || short(&before, 12).ok() != kind {
            return Ok(None);
        }
        let Ok((lane, how, says)) = ground.world.back(head, long) else {
            return Ok(None);
        };
        let flows = ground.flows.get_mut(usize::from(lane)).ok_or(Broken)?;
        let may = match how {
            Comes::Served => true,
            Comes::If(key, turn) => flows.came(ground.secret, &key, turn, ground.now),
            Comes::Tells(key) => flows.has(ground.secret, &key, ground.now),
        };
        let says = u16::try_from(says).ok().filter(|says| *says <= LONGEST);
        let Some(says) = says.filter(|_| may) else {
            return Ok(None);
        };
        let head = head.get(..head.len().min(says.into())).ok_or(Broken)?;
        // Nobody needs to know the router's hardware address.
        self.puts(from, lane, (&[0; BEFORE], head, says), ground)
    }

    /// Who speaks for an address, whatever the uplink makes of it.
    fn hears(&mut self, kind: Option<u16>, head: &[u8], now: u64) {
        let arp = kind.filter(|kind| *kind == frames::ARP);
        let address = arp.and_then(|_| frames::speaks_for(head, self.card.address));
        if let (Some(address), Some(uplink)) = (address, &mut self.uplink) {
            uplink.proof.claims(now, address);
        }
    }

    /// The uplink said that this is our address of IPv4, or that none is.
    pub(crate) fn is_ours(&mut self, ours: Option<Address>) {
        if let Some(uplink) = &mut self.uplink {
            uplink.proof.is_ours(ours.and_then(Address::as_four));
        }
    }

    /// The cable was pulled or put in.
    pub(crate) fn another_cable(&mut self) {
        if let Some(uplink) = &mut self.uplink {
            uplink.proof.forgets();
        }
        self.rings_uplink();
    }

    /// Put what came in an empty slot of the lane that it is for: what stands
    /// before the packet, its first bytes, and its length.
    fn puts<S: Slots>(
        &mut self,
        from: Place,
        lane: u8,
        (before, head, length): (&[u8; BEFORE], &[u8], u16),
        ground: &mut Ground<'_, '_, S>,
    ) -> Result<Option<()>, Broken> {
        let around = BEFORE;
        let whose = self.lane(lane).ok_or(Broken)?;
        let Some(empty) = whose.empty.take() else {
            whose.counts.lost = whose.counts.lost.wrapping_add(1);
            return Ok(Some(()));
        };
        let to = Place::Lane(lane, empty);
        let long = usize::from(length);
        let slots = &mut *ground.slots;
        slots.write(to, 0, before).ok_or(Broken)?;
        slots.write(to, around, head).ok_or(Broken)?;
        let (start, end) = (head.len(), long);
        if start < end {
            let (start, end) = (start.saturating_add(around), end.saturating_add(around));
            slots.copy(from, to, start, end).ok_or(Broken)?;
        }
        self.tell(lane, empty, Done::Filled(length))?;
        Ok(Some(()))
    }
}

/// The lowest of these, which is gone then.
fn next_of(bits: &mut u8) -> Option<u8> {
    let first = u8::try_from(bits.trailing_zeros()).ok()?;
    let is = 1u8.checked_shl(first.into())?;
    *bits &= !is;
    Some(first)
}

/// What a packet of this length costs.
fn cost(length: u16) -> usize {
    usize::from(length).saturating_add(EACH)
}

/// To whom a packet is that was judged, and what a frame says that has it.
fn where_to(head: &[u8]) -> Option<(Address, u16)> {
    let [first, ..] = head else {
        return None;
    };
    match first >> 4 {
        4 => Some((Address::four(bytes(head, 16).ok()?), FOUR)),
        6 => Some((Address::six(bytes(head, 24).ok()?), SIX)),
        _ => None,
    }
}
