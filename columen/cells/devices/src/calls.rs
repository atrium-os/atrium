//! What the device manager is asked by drivers, and what it answers
//! (docs/spec/columen-devices.md §3). What the supervisor says to it is
//! in [`columen_supervisor::devices`].
//!
//! Who asks, the badge says, and with it which device: a driver names
//! none.

pub use columen_supervisor::devices::MAY_CLAIM;

/// What the driver's device is. Answer: its vendor and the vendor's
/// number for it, its revision and class, a bit for each of its ranges of
/// registers, how many interrupts it can send, and where it is
/// ([`columen_supervisor::devices::place_of`]).
pub const CLAIM: u16 = 1;
/// Four bytes of its configuration space. Word: from where, a multiple of
/// four below 4096. There is no call to write there.
pub const CONFIG: u16 = 2;
/// A piece of its registers. Word: which, from nought until there is
/// none. Answer: which of its ranges it is of, from which byte of that,
/// how many bytes as a power of two; and a frame, for the driver to map.
pub const REGISTERS: u16 = 3;
/// An interrupt of its device. Word: which, from nought. Answer: a
/// capability to its handler, to set a notification and to answer it. How
/// many there are is as many as the device can send ([`CLAIM`]) and as the
/// plan allows, and of a device without a table for them a power of two.
pub const INTERRUPT: u16 = 4;

/// The answer: done.
pub const DONE: u16 = columen_supervisor::devices::DONE;
/// The answer to whoever has no device, and to what is no request.
pub const REFUSED: u16 = columen_supervisor::devices::REFUSED;
