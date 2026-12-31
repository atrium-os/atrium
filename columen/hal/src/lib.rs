//! Columen's hardware layer: the part that decides (hardware layer
//! design, decision H-D1).
//!
//! Everything here is safe code over two traits: memory by physical
//! address and the processor's primitives. The architecture crate
//! implements them with the few unsafe instructions there are; the
//! tests implement them with arrays. What is read from firmware is
//! treated as any input from outside: every length is bounded before
//! it is used and nothing in a table can make this code panic.
#![no_std]

pub mod aarch64;
pub mod acpi;
pub mod devices;
pub mod elf;
pub mod handover;
pub mod lock;
pub mod memory;
pub mod pci;
pub mod ram;
pub mod time;
pub mod uart;
pub mod x86_64;
