//! TCP (design: `docs/spec/columen-tcp.md`), without a cell, and without a
//! clock of its own.
#![no_std]

pub mod gaps;
pub mod numbers;
pub mod segment;
#[cfg(test)]
mod tests_parts;
