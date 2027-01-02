//! What stands between the network card and the stacks
//! (docs/spec/columen-network-filter.md): whose each packet is, and
//! whether it may pass.
//!
//! [`packet`] reads what a packet says of itself, [`judge`] holds that
//! against what its lane is and may, and [`flows`] remembers what was asked
//! for. None of them changes a packet. [`uplink`] is what we know of the
//! network, [`frames`] what may be said to find it out, and [`wants`] whom
//! somebody wants to reach there. [`rounds`] is who has which slot, and whose
//! turn it is.
//! [`service`] is what may be asked, [`calls`] the words for that, and
//! [`client`] the other side.
#![no_std]

pub mod address;
pub mod calls;
pub mod client;
pub mod credit;
pub mod flows;
pub mod frames;
pub mod judge;
pub mod lines;
pub mod pace;
pub mod packet;
pub mod ports;
pub mod proof;
pub mod queue;
pub mod rounds;
pub mod service;
pub mod uplink;
pub mod wants;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_rounds;
#[cfg(test)]
mod tests_service;
#[cfg(test)]
mod tests_uplink;

/// How many lanes there can be.
pub const MOST_LANES: usize = 8;
/// How many rules each has at most.
pub const MOST_RULES: usize = 32;
