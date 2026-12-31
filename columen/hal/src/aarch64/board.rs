//! The one machine the first image knows, until it reads its forma
//! (the note on arm64 §4): Vaahana's arm64 board. Each range here is
//! checked against the machine by `places::check` before it is used as
//! anything but the serial line.

/// The PL011's registers.
pub const VAAHANA_PL011: u64 = 0x0b00_0000;
