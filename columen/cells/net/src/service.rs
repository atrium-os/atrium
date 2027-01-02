//! The calls, over any card.

use crate::calls::{
    back, given, woken, ANOTHER, BEGIN, DONE, ENDS, EXCHANGE, LINK, MAY, REFUSED, ROOM,
};
use crate::{Back, Give, Wire, Wrong, MOST_SLOTS, SLOT};
use columen_rt::badge::InstanceBadge;

/// A request, whose words are in the same place that the answer's come to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Request {
    /// Who asks.
    pub badge: u64,
    /// Which call.
    pub label: u16,
    /// How many words it came with.
    pub count: usize,
}

/// The answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Answer {
    /// How it went.
    pub label: u16,
    /// How many words it has.
    pub count: usize,
    /// The capability to the notification goes with it.
    pub wakes: bool,
    /// Why the card can't be relied on, if so: the driver is to answer, and
    /// then to stop.
    pub ends: Option<Wrong>,
}

const NO: Answer = Answer {
    label: REFUSED,
    count: 0,
    wakes: false,
    ends: None,
};

/// What went each way.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
struct Counts {
    sent: u64,
    sent_bytes: u64,
    came: u64,
    came_bytes: u64,
    empty: u64,
}

/// What the driver knows of its client.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Slots {
    /// The epoch.
    pub epoch: u64,
    /// The client, by its entry in the plan.
    client: usize,
    /// How many slots there are.
    count: u8,
    /// A bit for each that the card has to be sent, and to be filled. The
    /// others are the client's.
    sending: u128,
    filling: u128,
    counts: Counts,
}

fn bit(slot: u8) -> Option<u128> {
    1u128.checked_shl(slot.into())
}

impl Slots {
    /// In memory of so many bytes that is shared with this entry of the
    /// plan, all of them the client's.
    #[must_use]
    pub fn of(client: usize, bytes: u64) -> Option<Slots> {
        let count = bytes.checked_div(SLOT.into())?;
        let count = usize::try_from(count).ok()?;
        let fits = (1..=MOST_SLOTS).contains(&count);
        Some(Slots {
            epoch: 0,
            client,
            count: u8::try_from(count).ok().filter(|_| fits)?,
            sending: 0,
            filling: 0,
            counts: Counts::default(),
        })
    }

    /// A bit for each slot that the card has.
    #[must_use]
    pub const fn given(&self) -> u128 {
        self.sending | self.filling
    }

    /// The slots that the card would have then, if all of these may be
    /// given.
    fn may_give(&self, room: (usize, usize), gives: &[u64]) -> Option<()> {
        let (mut sending, mut filling) = (self.sending, self.filling);
        for word in gives {
            let (slot, what) = given(*word)?;
            let is = bit(slot).filter(|_| slot < self.count)?;
            if (sending | filling) & is != 0 {
                return None;
            }
            match what {
                Give::Send(_) => sending |= is,
                Give::Fill => filling |= is,
            }
        }
        let many = |slots: u128| usize::try_from(slots.count_ones()).ok();
        (many(sending)? <= room.0 && many(filling)? <= room.1).then_some(())
    }

    fn give(&mut self, wire: &mut impl Wire, slot: u8, what: Give) -> Result<(), Wrong> {
        let is = bit(slot).ok_or(Wrong::Broken)?;
        match what {
            Give::Send(length) => {
                self.sending |= is;
                self.counts.sent = self.counts.sent.wrapping_add(1);
                let bytes = self.counts.sent_bytes.wrapping_add(length.into());
                self.counts.sent_bytes = bytes;
            }
            Give::Fill => self.filling |= is,
        }
        wire.gives(slot, what)
    }

    /// The card says that it is done with this one: if it has it, and for
    /// that, it is the client's again.
    fn take(&mut self, slot: u8, how: Back) -> Option<()> {
        let is = bit(slot)?;
        let from = match how {
            Back::Sent => &mut self.sending,
            Back::Filled(_) | Back::Empty => &mut self.filling,
        };
        if *from & is == 0 {
            return None;
        }
        *from &= !is;
        match how {
            Back::Sent => {}
            Back::Filled(length) => {
                self.counts.came = self.counts.came.wrapping_add(1);
                let bytes = self.counts.came_bytes.wrapping_add(length.into());
                self.counts.came_bytes = bytes;
            }
            Back::Empty => self.counts.empty = self.counts.empty.wrapping_add(1),
        }
        Some(())
    }

    /// How many words the answer has.
    fn exchange(
        &mut self,
        wire: &mut impl Wire,
        count: usize,
        room: &mut [u64; ROOM],
    ) -> Result<Option<usize>, Wrong> {
        let words = room.get(..count);
        let Some(&[_, wakes, ref gives @ ..]) = words else {
            return Ok(None);
        };
        let may = woken(wakes).filter(|_| self.may_give(wire.room(), gives).is_some());
        let Some(wakes) = may else {
            return Ok(None);
        };
        // First, so that whatever comes from here on wakes the client.
        wire.heard()?;
        for word in gives {
            let (slot, what) = given(*word).ok_or(Wrong::Broken)?;
            self.give(wire, slot, what)?;
        }
        wire.tells()?;
        let mut count = 1usize;
        let mut to = room.iter_mut().skip(1);
        // It ends once nothing came back after it was told what to wake the
        // client for. Each turn before that has something, of no more than
        // the card had.
        loop {
            let before = count;
            wire.listens(wakes)?;
            while let Some((slot, how)) = wire.back()? {
                self.take(slot, how).ok_or(Wrong::Broken)?;
                *to.next().ok_or(Wrong::Broken)? = back(slot, how);
                count = count.saturating_add(1);
            }
            if count == before {
                break;
            }
        }
        wire.in_time()?;
        Ok(Some(count))
    }
}

/// Do what is asked. The words of the request are the first `count` of
/// `room`, and those of the answer the first of its count.
pub fn handle(
    wire: &mut impl Wire,
    slots: &mut Slots,
    request: Request,
    room: &mut [u64; ROOM],
) -> Answer {
    let badge = InstanceBadge::from_raw(request.badge);
    if !badge.may(MAY) || badge.entry() != slots.client {
        return NO;
    }
    let first = room.first().copied().filter(|_| request.count != 0);
    let epoch = slots.epoch;
    let done = |count| Answer {
        label: DONE,
        count,
        ..NO
    };
    let went = match (request.label, request.count) {
        (BEGIN, 0) => {
            let is = wire.is();
            let [a, b, c, d, e, f] = is.address;
            let (sends, fills) = wire.room();
            let many = |n: usize| u64::try_from(n).unwrap_or(0);
            let given = slots.given().to_le_bytes();
            let (low, high) = given.split_at(8);
            let half = |bytes: &[u8]| bytes.try_into().map_or(0, u64::from_le_bytes);
            let words = [
                epoch,
                u64::from_le_bytes([a, b, c, d, e, f, 0, 0]),
                is.longest.into(),
                slots.count.into(),
                many(sends),
                many(fills),
                half(low),
                half(high),
            ];
            say(room, &words);
            return Answer {
                wakes: true,
                ..done(words.len())
            };
        }
        (LINK, 0) => wire.cable().map(|is_in| {
            let Counts {
                sent,
                sent_bytes,
                came,
                came_bytes,
                empty,
            } = slots.counts;
            let words = [
                epoch,
                is_in.into(),
                sent,
                sent_bytes,
                came,
                came_bytes,
                empty,
            ];
            say(room, &words);
            Some(words.len())
        }),
        (EXCHANGE, 2..) if first != Some(epoch) => {
            say(room, &[epoch]);
            return Answer {
                label: ANOTHER,
                ..done(1)
            };
        }
        (EXCHANGE, count) => slots.exchange(wire, count, room),
        _ => return NO,
    };
    match went {
        Ok(Some(count)) => {
            say(room, &[epoch]);
            done(count)
        }
        Ok(None) => NO,
        Err(wrong) => {
            say(room, &[epoch]);
            Answer {
                label: ENDS,
                ends: Some(wrong),
                ..done(1)
            }
        }
    }
}

fn say(room: &mut [u64; ROOM], words: &[u64]) {
    for (to, from) in room.iter_mut().zip(words) {
        *to = *from;
    }
}
