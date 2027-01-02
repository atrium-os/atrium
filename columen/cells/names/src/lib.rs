//! Looks up which addresses a name has, by DNS over UDP
//! (design: `docs/spec/columen-names.md`).
//!
//! What servers say is written by strangers, and so may be what an app asks.
//! All of this is without a cell, and without a clock of its own.
#![no_std]

pub mod calls;
pub mod client;
pub mod known;
pub mod message;
pub mod name;
pub mod post;
pub mod questions;
pub mod service;
#[cfg(test)]
mod tests_cell;
#[cfg(test)]
mod tests_message;
#[cfg(test)]
mod tests_name;
#[cfg(test)]
mod tests_questions;

/// The most apps that ask: as many as a stack has.
pub const MOST_APPS: usize = 32;
