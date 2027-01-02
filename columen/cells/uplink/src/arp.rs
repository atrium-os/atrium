//! Who has which address (RFC 826): one form of 42 bytes, for Ethernet and
//! IPv4.

use crate::{is_cards, some, Four, Hardware, ALL_CARDS, NOBODY};

/// How long such a frame is. Those that come in may be filled up.
pub const LENGTH: usize = 42;

/// The kind of frame; then Ethernet, IPv4, and how long their addresses are.
const HEAD: [u8; 8] = [0x08, 0x06, 0, 1, 0x08, 0, 6, 4];
const ASKS: [u8; 2] = [0, 1];
const ANSWERS: [u8; 2] = [0, 2];

/// What one says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Arp {
    /// Somebody asks who has the address of `to`; else it is the answer, to
    /// that one.
    pub asks: bool,
    /// Who says it: its card, and its address, or [`NOBODY`]'s if it has none
    /// yet.
    pub from: (Hardware, Four),
    /// The address that is asked for, or who is answered.
    pub to: Four,
}

/// What this frame says, if it is one for the card `us`, and from a card that
/// says the same of itself in both places.
#[must_use]
pub fn read(frame: &[u8], us: Hardware) -> Option<Arp> {
    let to: Hardware = some(frame, 0)?;
    let from: Hardware = some(frame, 6)?;
    let head: [u8; 8] = some(frame, 12)?;
    let asks = match some::<2>(frame, 20)? {
        ASKS => true,
        ANSWERS => false,
        _ => return None,
    };
    let (sender, address) = (some::<6>(frame, 22)?, some::<4>(frame, 28)?);
    let (asked, target) = (some::<6>(frame, 32)?, some::<4>(frame, 38)?);
    let for_us = to == us || asks && to == ALL_CARDS;
    // An answer names who it is for, which is nobody if nobody asked, as we do
    // while an address isn't ours yet. A question doesn't know the card.
    let whole = head == HEAD && sender == from && is_cards(from);
    let names = if asks { target != NOBODY } else { asked == us };
    (for_us && whole && from != us && names).then_some(Arp {
        asks,
        from: (from, address),
        to: target,
    })
}

/// The frame that says it, to this card, or a question to all.
#[must_use]
pub fn write(says: &Arp, to: Hardware) -> [u8; LENGTH] {
    let (card, address) = says.from;
    let (kind, target) = match says.asks {
        true => (ASKS, [0; 6]),
        false => (ANSWERS, to),
    };
    let mut frame = [0; LENGTH];
    let all = to.into_iter().chain(card).chain(HEAD).chain(kind);
    let all = all.chain(card).chain(address).chain(target).chain(says.to);
    for (place, byte) in frame.iter_mut().zip(all) {
        *place = byte;
    }
    frame
}
