//! The one machine the first image knows, until it reads its forma
//! (the note on arm64 §4): Vaahana's arm64 board. Each range here is
//! checked against the machine by `places::check` before it is used as
//! anything but the serial line.

/// The PL011's registers.
#[cfg(not(feature = "qemu-virt"))]
pub const VAAHANA_PL011: u64 = 0x0b00_0000;
/// The PL011's registers on QEMU's `virt` machine (`qemu-virt`).
#[cfg(feature = "qemu-virt")]
pub const VAAHANA_PL011: u64 = 0x0900_0000;
