//! The network driver (docs/spec/columen-network.md): one card, whose
//! frames one client sends and gets, in memory that the two share.
//!
//! [`service`] is the same for every card: the calls, and who has which
//! slot of that memory. [`card`] is what a virtio card wants for a frame.
//! Neither knows a machine: each asks through a trait.
#![no_std]

pub mod calls;
pub mod card;
pub mod client;
pub mod service;

#[cfg(test)]
mod tests;

/// What the boot test's plan says of this driver is so.
#[cfg(test)]
const _: () = {
    use columen_supervisor::trial;
    assert!(trial::NETWORKS_DEVICES == calls::TO_DEVICES && trial::NETWORKS_LOG == calls::TO_LOG);
    assert!(trial::NETWORK_ALL == calls::MAY);
};

/// The bytes of a slot.
pub const SLOT: u32 = 2048;
/// The most slots, and so the most memory that is shared.
pub const MOST_SLOTS: usize = 128;
/// The shortest frame: two addresses and a kind.
pub const SHORTEST: u16 = 14;
/// The longest that a card brings: 1500 bytes, and a tag, without the
/// checksum.
pub const LONGEST: u16 = 1518;
/// What a frame has besides what the network layer calls its size, without
/// a tag.
pub const AROUND: u16 = 14;

/// What the card is to do with a slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Give {
    /// Send the frame of so many bytes at its start.
    Send(u16),
    /// Put the next frame that comes there.
    Fill,
}

/// How a slot comes back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Back {
    /// The card is done with the frame: it is on its way, or was dropped.
    Sent,
    /// A frame of so many bytes came.
    Filled(u16),
    /// To be filled, but there is no frame there.
    Empty,
}

/// What the client wants to be woken for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Wakes {
    /// A frame came.
    pub filled: bool,
    /// The card is done with one to be sent.
    pub sent: bool,
}

/// Why the card can't be relied on any more.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wrong {
    /// It said what it can't say.
    Broken,
    /// It did not send in time, with the cable in.
    Late,
    /// It asks for a reset.
    Lost,
}

/// What the card is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Is {
    /// Its address, the first byte first.
    pub address: [u8; 6],
    /// The longest frame that it sends, one with a tag.
    pub longest: u16,
}

/// A card, whatever kind it is. Of slots it knows their numbers.
pub trait Wire {
    /// What it is.
    fn is(&self) -> Is;
    /// How many slots it can have at a time to be sent, and how many to be
    /// filled.
    fn room(&self) -> (usize, usize);
    /// The interrupt that may have come was heard, and the next one may
    /// come.
    ///
    /// # Errors
    /// See [`Wrong`], also for all below.
    fn heard(&mut self) -> Result<(), Wrong>;
    /// The card has this slot from now on. It may not look before
    /// [`Wire::tells`].
    ///
    /// # Errors
    /// [`Wrong::Broken`] also if it has no room.
    fn gives(&mut self, slot: u8, what: Give) -> Result<(), Wrong>;
    /// It is told of all that it was given.
    ///
    /// # Errors
    /// See [`Wrong`].
    fn tells(&mut self) -> Result<(), Wrong>;
    /// The next slot that it is done with.
    ///
    /// # Errors
    /// See [`Wrong`].
    fn back(&mut self) -> Result<Option<(u8, Back)>, Wrong>;
    /// It is to wake the client for these, and is done with nothing that
    /// [`Wire::back`] did not say. What it does before it sees this may
    /// wake nobody: so this is said again and again, until there is nothing
    /// that came back after it.
    ///
    /// # Errors
    /// See [`Wrong`].
    fn listens(&mut self, wakes: Wakes) -> Result<(), Wrong>;
    /// Whether it is late with something.
    ///
    /// # Errors
    /// [`Wrong::Late`] then.
    fn in_time(&mut self) -> Result<(), Wrong>;
    /// Whether the cable is in.
    ///
    /// # Errors
    /// See [`Wrong`].
    fn cable(&mut self) -> Result<bool, Wrong>;
}
