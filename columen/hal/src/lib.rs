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

pub mod acpi;
pub mod alike;
pub mod amdvi;
pub mod apic;
pub mod common;
pub mod descriptors;
pub mod devices;
pub mod elf;
pub mod extended;
pub mod features;
pub mod handover;
pub mod ioapic;
pub mod iommu;
pub mod legacy;
pub mod lock;
pub mod memory;
pub mod paging;
pub mod pci;
pub mod ports;
pub mod ram;
pub mod registers;
pub mod start;
pub mod stopping;
pub mod syscall;
pub mod time;
pub mod uart;
pub mod x86_64;
