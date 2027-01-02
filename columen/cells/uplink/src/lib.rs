//! Who the machine is in a network (docs/spec/columen-uplink.md): what ARP
//! and DHCP say, and what comes of it.
//!
//! [`arp`] and [`dhcp`] read and write frames and keep nothing. [`table`] and
//! [`lease`] are told what was read and the time, which is in milliseconds
//! from any beginning, and say what to send and when they want to be asked
//! again. None of them knows a machine.
#![cfg_attr(not(test), no_std)]

pub mod arp;
pub mod calls;
pub mod dhcp;
pub mod lease;
pub mod table;
pub mod uplink;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_lease;
#[cfg(test)]
mod tests_network;

/// An IPv4 address, as it goes over the cable.
pub type Four = [u8; 4];
/// A card's address.
pub type Hardware = [u8; 6];

/// Nobody's address yet, or any.
pub const NOBODY: Four = [0; 4];
/// How many of this crate's times a second has.
pub const SECOND: u64 = 1_000;
/// To all in this network.
pub const ALL: Four = [0xff; 4];
/// See [`ALL`].
pub const ALL_CARDS: Hardware = [0xff; 6];

/// Whether one host can have this address, in whatever network: not nought
/// and what follows it, this machine's own, one that somebody gives itself, a
/// group's, nor what is kept back.
#[must_use]
pub const fn is_hosts(address: Four) -> bool {
    !matches!(address, [0 | 127 | 224..=255, ..] | [169, 254, ..])
}

/// Whether one card can have this one.
#[must_use]
pub const fn is_cards([first, rest @ ..]: Hardware) -> bool {
    first & 1 == 0 && !matches!((first, rest), (0, [0, 0, 0, 0, 0]))
}

/// The first and the last address of the network of so many bits that this
/// one is in.
#[must_use]
pub fn ends(address: Four, bits: u8) -> (Four, Four) {
    let all = u32::from_be_bytes(address);
    let rest = u32::MAX.checked_shr(bits.into()).unwrap_or(0);
    ((all & !rest).to_be_bytes(), (all | rest).to_be_bytes())
}

/// Whether both can be hosts of one network of so many bits.
#[must_use]
pub fn are_near(a: Four, b: Four, bits: u8) -> bool {
    let (first, last) = ends(a, bits);
    let inside = |host| is_hosts(host) && host != first && host != last;
    (first, last) == ends(b, bits) && inside(a) && inside(b)
}

/// So many bytes at this place.
pub(crate) fn some<const N: usize>(bytes: &[u8], at: usize) -> Option<[u8; N]> {
    bytes.get(at..)?.first_chunk::<N>().copied()
}

pub(crate) fn put(room: &mut [u8], at: usize, bytes: &[u8]) -> Option<()> {
    let end = at.checked_add(bytes.len())?;
    room.get_mut(at..end)?.copy_from_slice(bytes);
    Some(())
}
