//! The network stack of one persona, above a lane of the filter
//! (design: `docs/spec/columen-stack.md`): UDP and echoes over IPv4.
//!
//! What an app may is decided here, and what the persona may by the filter.
//! All of this is without a cell, and without a clock of its own.
#![no_std]

pub mod calls;
pub mod client;
pub mod datagrams;
pub mod service;
pub mod sockets;
#[cfg(test)]
mod tests_chain;
#[cfg(test)]
mod tests_datagrams;
#[cfg(test)]
mod tests_service;
#[cfg(test)]
mod tests_sockets;
pub mod work;

/// The most apps of a persona that use the network at a time.
pub const MOST_APPS: usize = 32;
