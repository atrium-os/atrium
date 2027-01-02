//! TCP (design: `docs/spec/columen-tcp.md`), without a cell, and without a
//! clock of its own.
#![no_std]

pub mod connection;
pub mod gaps;
mod goes;
mod hears;
pub mod minute;
pub mod numbers;
pub mod pace;
pub mod rings;
pub mod segment;
pub mod sent;
#[cfg(test)]
mod tests_connection;
#[cfg(test)]
mod tests_other;
#[cfg(test)]
mod tests_pace;
#[cfg(test)]
mod tests_parts;
#[cfg(test)]
mod tests_sent;
pub mod trip;
