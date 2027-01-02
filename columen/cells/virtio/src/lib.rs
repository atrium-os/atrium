//! What the drivers of virtio devices share (virtio 1.x): [`ring`] is how
//! such a device is given requests, [`pci`] where its registers are on PCI
//! and how it is begun, and [`pieces`] the registers that a driver has.
//! The first two know no machine: each asks through a trait.
//!
//! The device is trusted with nothing (docs/spec/columen-network.md §5).
#![no_std]

pub mod pci;
pub mod pieces;
pub mod ring;

#[cfg(test)]
mod tests;

/// Memory for the driver and at one place for the device.
#[derive(Clone, Copy, Debug)]
pub struct Buffer<S> {
    /// For the driver.
    pub here: S,
    /// For the device.
    pub there: u64,
}

/// A number of four bytes as a device has it, whatever the processor's
/// order is.
#[must_use]
pub const fn of_device(word: u32) -> u32 {
    u32::from_le(word)
}

/// The lower and the upper half.
#[must_use]
pub const fn halves(word: u64) -> [u32; 2] {
    let [a, b, c, d, e, f, g, h] = word.to_le_bytes();
    [
        u32::from_le_bytes([a, b, c, d]),
        u32::from_le_bytes([e, f, g, h]),
    ]
}

/// The lower and the upper half of four bytes.
#[must_use]
pub const fn shorts(word: u32) -> [u16; 2] {
    let [a, b, c, d] = word.to_le_bytes();
    [u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d])]
}

/// Of these halves, the lower one first.
#[must_use]
pub const fn long([low, high]: [u32; 2]) -> u64 {
    let ([a, b, c, d], [e, f, g, h]) = (low.to_le_bytes(), high.to_le_bytes());
    u64::from_le_bytes([a, b, c, d, e, f, g, h])
}
