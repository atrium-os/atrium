//! What the client and the network driver say to each other
//! (docs/spec/columen-network.md §3). There is one client.

use crate::{Back, Give, Wakes, LONGEST, MOST_SLOTS, SHORTEST};

/// Who has what. Answer: the epoch; the card's address, its first byte
/// lowest; the longest frame that can be sent; how many slots there are;
/// how many of them can be given to be sent at a time, and how many to be
/// filled; and a bit for each slot that the driver has, in two words. With
/// it comes a capability to the notification that wakes the client, with
/// the right to wait and no other; but to one that listens to it from its
/// start ([`columen_rt::record::Given::Listens`]) nothing more.
///
/// At the start of an epoch the client has all slots. An instance of the
/// client asks this first: the driver may still have some from the one
/// before.
pub const BEGIN: u16 = 1;
/// Give slots, and have back those that the card is done with. Words: the
/// epoch, what to be woken for ([`wakes`]), and one for each slot given
/// ([`give`]). Answer: the epoch, and one for each slot that comes back
/// ([`back`]), all there are.
pub const EXCHANGE: u16 = 2;
/// Answer: the epoch; 1 if the cable is in, or 0; and since the epoch
/// began how many frames were sent, and their bytes; how many came, and
/// their bytes; and how many slots came back empty.
pub const LINK: u16 = 3;

/// The answer: done.
pub const DONE: u16 = 0;
/// It is no request, not for whoever asks, or about a slot that isn't the
/// client's. Nothing was done.
pub const REFUSED: u16 = 1;
/// Of [`EXCHANGE`]: this is another epoch, which the word says, and all
/// slots are the client's. Nothing was done.
pub const ANOTHER: u16 = 2;
/// The card is broken, and this was the driver's last answer. All slots are
/// the client's once there is another epoch.
pub const ENDS: u16 = 3;

/// The numbers by which the driver knows whoever manages the devices, and
/// the log.
pub const TO_DEVICES: u32 = 1;
/// See [`TO_DEVICES`].
pub const TO_LOG: u32 = 2;

/// The right in a badge to all of it.
pub const MAY: u32 = 1;

/// The most words of a request, and of an answer.
pub const ROOM: usize = 2 + MOST_SLOTS;

const LENGTH_AT: u32 = 16;
const KIND_AT: u32 = 32;

/// The kinds of a slot that is given, and of one that comes back.
const SEND: u64 = 0;
const FILL: u64 = 1;
const SENT: u64 = 0;
const FILLED: u64 = 1;
const EMPTY: u64 = 2;

fn word(slot: u8, length: u16, kind: u64) -> u64 {
    u64::from(slot) | u64::from(length) << LENGTH_AT | kind << KIND_AT
}

/// The slot, the length and the kind, if it is such a word.
fn parts(word: u64) -> Option<(u8, u16, u64)> {
    let slot = u8::try_from(word & 0xffff).ok()?;
    let length = u16::try_from(word >> LENGTH_AT & 0xffff).ok()?;
    let is = usize::from(slot) < MOST_SLOTS;
    is.then_some((slot, length, word >> KIND_AT))
}

/// The word for a slot that is given.
#[must_use]
pub fn give(slot: u8, what: Give) -> u64 {
    match what {
        Give::Send(length) => word(slot, length, SEND),
        Give::Fill => word(slot, 0, FILL),
    }
}

/// What it says, if it is one. Of a length [`SHORTEST`] is the least and
/// [`LONGEST`] the most.
#[must_use]
pub fn given(word: u64) -> Option<(u8, Give)> {
    let (slot, length, kind) = parts(word)?;
    let what = match (kind, length) {
        (SEND, SHORTEST..=LONGEST) => Give::Send(length),
        (FILL, 0) => Give::Fill,
        _ => return None,
    };
    Some((slot, what))
}

/// The word for a slot that comes back.
#[must_use]
pub fn back(slot: u8, how: Back) -> u64 {
    match how {
        Back::Sent => word(slot, 0, SENT),
        Back::Filled(length) => word(slot, length, FILLED),
        Back::Empty => word(slot, 0, EMPTY),
    }
}

/// What it says, if it is one.
#[must_use]
pub fn came_back(word: u64) -> Option<(u8, Back)> {
    let (slot, length, kind) = parts(word)?;
    let how = match (kind, length) {
        (SENT, 0) => Back::Sent,
        (FILLED, SHORTEST..=LONGEST) => Back::Filled(length),
        (EMPTY, 0) => Back::Empty,
        _ => return None,
    };
    Some((slot, how))
}

/// The word for what the client wants to be woken for.
#[must_use]
pub fn wakes(wakes: Wakes) -> u64 {
    u64::from(wakes.filled) | u64::from(wakes.sent) << 1
}

/// What it says, if it is one.
#[must_use]
pub const fn woken(word: u64) -> Option<Wakes> {
    if word > 3 {
        return None;
    }
    Some(Wakes {
        filled: word & 1 != 0,
        sent: word & 2 != 0,
    })
}
