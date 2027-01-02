//! Which frames the uplink may send, and which are for it
//! (docs/spec/columen-uplink.md §2): two forms, each compared with what it
//! must be. So an uplink that was taken over harms the local network no more
//! than one client that looks honest.

use crate::address::Address;
use crate::packet::{bytes, short, sum, Why};
use crate::rounds::BEFORE;

/// The longest that goes out.
pub const LONGEST_OUT: usize = 342;
const ARP_LENGTH: usize = 42;

/// How many of each may go out in a second.
pub const ARPS: usize = 10;
/// See [`ARPS`].
pub const DHCPS: usize = 4;
/// Of those one that declines an address is the only one in so many seconds:
/// a server gives that address to nobody for a while, whoever had it.
pub const DECLINES: u64 = 10;

/// The two forms.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Form {
    /// By ARP, that our card has the address that is ours.
    Arp,
    /// Who has this address, by ARP, as nobody.
    Asks([u8; 4]),
    /// What a client says to a server that gives addresses.
    Dhcp,
    /// Likewise, that an address is not free.
    Declines,
}

pub(crate) const ARP: u16 = 0x0806;
const FOUR: u16 = 0x0800;
/// Ethernet, IPv4, and how long their addresses are.
const ARP_HEAD: [u8; 6] = [0, 1, 0x08, 0, 6, 4];
const ASKS: u16 = 1;
const ANSWERS: u16 = 2;
const SERVER: u16 = 67;
const CLIENT: u16 = 68;
const ALL_CARDS: [u8; 6] = [0xff; 6];
const ALL: [u8; 4] = [0xff; 4];

fn is(good: bool) -> Result<(), Why> {
    if good {
        Ok(())
    } else {
        Err(Why::Uplinks)
    }
}

/// Whether the uplink may send this frame, of which this is the whole, from
/// this card, when this address is ours.
///
/// # Errors
/// [`Why::Uplinks`] for what has neither form, [`Why::Source`] for what is
/// said in another's name, and [`Why::Broken`] for what ends too early.
pub fn out(frame: &[u8], card: [u8; 6], ours: Option<Address>) -> Result<Form, Why> {
    let to: [u8; 6] = bytes(frame, 0)?;
    let [first, ..] = to;
    // To one, or to all, and to no other group.
    is(first & 1 == 0 || to == ALL_CARDS)?;
    if bytes(frame, 6)? != card {
        return Err(Why::Source);
    }
    match short(frame, 12)? {
        ARP => arp(frame, to, card, ours),
        FOUR => dhcp(frame, to, card, ours),
        _ => Err(Why::Uplinks),
    }
}

/// Nought, or our own.
fn ours_or_none(says: [u8; 4], ours: Option<Address>) -> Result<(), Why> {
    if says == [0; 4] || Some(Address::four(says)) == ours {
        Ok(())
    } else {
        Err(Why::Source)
    }
}

fn arp(frame: &[u8], to: [u8; 6], card: [u8; 6], ours: Option<Address>) -> Result<Form, Why> {
    is(frame.len() == ARP_LENGTH && bytes(frame, 14)? == ARP_HEAD)?;
    let (sender, address): ([u8; 6], [u8; 4]) = (bytes(frame, 22)?, bytes(frame, 28)?);
    if sender != card {
        return Err(Why::Source);
    }
    ours_or_none(address, ours)?;
    let target: [u8; 6] = bytes(frame, 32)?;
    match short(frame, 20)? {
        ASKS => is(target == [0; 6]),
        ANSWERS => is(target == to && to != ALL_CARDS && address != [0; 4]),
        _ => Err(Why::Uplinks),
    }?;
    Ok(if address == [0; 4] {
        Form::Asks(bytes(frame, 38)?)
    } else {
        Form::Arp
    })
}

fn dhcp(frame: &[u8], to: [u8; 6], card: [u8; 6], ours: Option<Address>) -> Result<Form, Why> {
    is(frame.len() <= LONGEST_OUT)?;
    let packet = frame.get(BEFORE..).ok_or(Why::Broken)?;
    let (from, there) = (bytes(packet, 12)?, bytes::<4>(packet, 16)?);
    is(ports(packet, packet.len())? == (CLIENT, SERVER))?;
    ours_or_none(from, ours)?;
    // To all by both addresses, or to one.
    is((there == ALL) == (to == ALL_CARDS))?;
    is(there == ALL || !Address::four(there).is_nobody())?;
    // A question by Ethernet, with six bytes of address, that nobody passed
    // on.
    let says = packet.get(28..).ok_or(Why::Broken)?;
    is(bytes(says, 0)? == [1, 1, 6, 0])?;
    if bytes(says, 12)? != from {
        return Err(Why::Source);
    }
    is(bytes(says, 16)? == [0; 12])?;
    if bytes(says, 28)? != card || bytes(says, 34)? != [0; 10] {
        return Err(Why::Source);
    }
    // No names of a server or a file, which could hold options too.
    let (room, options) = says.split_at_checked(OPTIONS).ok_or(Why::Broken)?;
    is(room.iter().skip(44).all(|byte| *byte == 0))?;
    match kind(options)? {
        DISCOVERS | REQUESTS => Ok(Form::Dhcp),
        DECLINES_IT => Ok(Form::Declines),
        _ => Err(Why::Uplinks),
    }
}

/// Where the magic word is, and behind it the options.
const OPTIONS: usize = 236;
const MAGIC: [u8; 4] = [99, 130, 83, 99];
const DISCOVERS: u8 = 1;
const REQUESTS: u8 = 3;
const DECLINES_IT: u8 = 4;
const KIND: u8 = 53;
/// The options there may be, and how long each is: the address that is
/// wanted, what kind of message it is, whose offer it was, which options are
/// asked for, and the longest message. Not among them is who asks (61): a
/// server gives an address to each who has another name there, whatever card
/// it is from.
const MAY: [(u8, u8); 5] = [(50, 4), (KIND, 1), (54, 4), (55, 8), (57, 2)];

/// What kind of message it is, of which these are the options: each at most
/// once, and after their end nothing but noughts.
fn kind(options: &[u8]) -> Result<u8, Why> {
    is(bytes(options, 0)? == MAGIC)?;
    let mut rest = options.get(MAGIC.len()..).ok_or(Why::Broken)?;
    let mut kind = None;
    let mut may = MAY.map(Some);
    for _ in 0..=MAY.len() {
        let (what, more) = rest.split_first().ok_or(Why::Broken)?;
        if *what == 0xff {
            is(more.iter().all(|byte| *byte == 0))?;
            return kind.ok_or(Why::Uplinks);
        }
        let (length, more) = more.split_first().ok_or(Why::Broken)?;
        let one = may.iter_mut().find(|one| **one == Some((*what, *length)));
        one.ok_or(Why::Uplinks)?.take();
        let inside = more.split_at_checked(usize::from(*length));
        let (inside, more) = inside.ok_or(Why::Broken)?;
        if *what == KIND {
            kind = inside.first().copied();
        }
        rest = more;
    }
    Err(Why::Uplinks)
}

/// The ports of a packet of UDP that is whole and plain, by its first bytes,
/// where `length` has come.
fn ports(packet: &[u8], length: usize) -> Result<(u16, u16), Why> {
    let head: [u8; 20] = bytes(packet, 0)?;
    let says = usize::from(short(packet, 2)?);
    let [next] = bytes::<1>(packet, 9)?;
    is(bytes(packet, 0)? == [0x45] && next == 17 && short(packet, 6)? & 0xbfff == 0)?;
    let long = usize::from(short(packet, 24)?);
    if !sum(&head) || says > length || Some(long) != says.checked_sub(20) || long < 8 {
        return Err(Why::Broken);
    }
    Ok((short(packet, 20)?, short(packet, 22)?))
}

/// Which address another card has by this packet of ARP that came, if it says
/// one.
#[must_use]
pub fn speaks_for(head: &[u8], card: [u8; 6]) -> Option<[u8; 4]> {
    let (sender, address): ([u8; 6], [u8; 4]) = (bytes(head, 8).ok()?, bytes(head, 14).ok()?);
    (sender != card && address != [0; 4]).then_some(address)
}

/// Whether a frame that came is one for the uplink: to this card or to all,
/// of what stands before the packet, the packet's first bytes, and its
/// length.
#[must_use]
pub fn is_for_it(before: &[u8], head: &[u8], length: usize, card: [u8; 6]) -> bool {
    let to = bytes(before, 0);
    if to != Ok(card) && to != Ok(ALL_CARDS) {
        return false;
    }
    match short(before, 12) {
        Ok(ARP) => length >= ARP_LENGTH.saturating_sub(BEFORE) && bytes(head, 0) == Ok(ARP_HEAD),
        Ok(FOUR) => ports(head, length) == Ok((SERVER, CLIENT)),
        _ => false,
    }
}
