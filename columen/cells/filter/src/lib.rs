//! What stands between the network card and the stacks
//! (docs/spec/columen-network-filter.md): whose each packet is, and
//! whether it may pass.
//!
//! [`packet`] reads what a packet says of itself, [`judge`] holds that
//! against what its lane is and may, and [`flows`] remembers what was asked
//! for. None of them changes a packet.
#![no_std]

pub mod address;
pub mod flows;
pub mod judge;
pub mod packet;
pub mod ports;
pub mod secret;

#[cfg(test)]
mod tests;

/// How many lanes there can be.
pub const MOST_LANES: usize = 8;
/// How many rules each has at most.
pub const MOST_RULES: usize = 32;
