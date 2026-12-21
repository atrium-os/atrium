//! The serial port: where the kernel says what it is doing while it
//! boots, and why it stopped if it stops.
//!
//! A 16550 at an I/O port base. Output only. The port is a debugging
//! aid and nothing waits on it without a bound: if the transmitter
//! never becomes ready the byte is dropped, and the kernel goes on.
//!
//! Registers: National Semiconductor PC16550D data sheet, §8.

use core::fmt;

/// The processor's I/O ports, a byte at a time.
pub trait Ports {
    /// Read a byte from a port.
    fn read(&mut self, port: u16) -> u8;
    /// Write a byte to a port.
    fn write(&mut self, port: u16, byte: u8);
}

/// The first serial port of a PC.
pub const COM1: u16 = 0x3f8;
/// How often the line status is read for one byte before the byte is
/// given up.
pub const SPINS: u32 = 1 << 16;

const DATA: u16 = 0;
const INTERRUPTS: u16 = 1;
const FIFO: u16 = 2;
const LINE_CONTROL: u16 = 3;
const MODEM_CONTROL: u16 = 4;
const LINE_STATUS: u16 = 5;
/// Line status: the transmitter takes a byte.
const READY: u8 = 1 << 5;

/// A serial port for output.
#[derive(Debug)]
pub struct Serial<P> {
    ports: P,
    base: u16,
    dropped: u64,
}

impl<P: Ports> Serial<P> {
    /// Set the port to 115200 baud, eight bits, no parity, one stop
    /// bit, no interrupts, FIFOs on and emptied.
    pub fn start(mut ports: P, base: u16) -> Serial<P> {
        let at = |offset: u16| base.wrapping_add(offset);
        ports.write(at(INTERRUPTS), 0);
        // The divisor latch: 115200 / 1.
        ports.write(at(LINE_CONTROL), 0x80);
        ports.write(at(DATA), 1);
        ports.write(at(INTERRUPTS), 0);
        ports.write(at(LINE_CONTROL), 0x03);
        ports.write(at(FIFO), 0x07);
        // Data terminal ready and request to send; no loopback and
        // no interrupt line.
        ports.write(at(MODEM_CONTROL), 0x03);
        Serial {
            ports,
            base,
            dropped: 0,
        }
    }

    /// A port that was set before, as it is: nothing is written to
    /// it. For code that interrupted whoever set it.
    pub const fn resume(ports: P, base: u16) -> Serial<P> {
        Serial {
            ports,
            base,
            dropped: 0,
        }
    }

    /// Send one byte, or drop it if the port does not take it within
    /// [`SPINS`] looks.
    pub fn byte(&mut self, byte: u8) {
        let status = self.base.wrapping_add(LINE_STATUS);
        let mut spins = 0u32;
        while self.ports.read(status) & READY == 0 {
            spins = spins.saturating_add(1);
            if spins >= SPINS {
                self.dropped = self.dropped.saturating_add(1);
                return;
            }
        }
        self.ports.write(self.base.wrapping_add(DATA), byte);
    }

    /// How many bytes were dropped.
    pub const fn dropped(&self) -> u64 {
        self.dropped
    }

    /// The ports, for whoever made the port.
    pub fn ports_mut(&mut self) -> &mut P {
        &mut self.ports
    }
}

impl<P: Ports> fmt::Write for Serial<P> {
    /// A line feed goes out as carriage return and line feed.
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                self.byte(b'\r');
            }
            self.byte(b);
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use core::fmt::Write;
    use std::vec::Vec;

    /// A port that is ready after `busy` looks at its status, every
    /// time, and records what is written.
    struct Fake {
        busy: u32,
        looks: u32,
        written: Vec<(u16, u8)>,
    }

    impl Ports for Fake {
        fn read(&mut self, port: u16) -> u8 {
            assert_eq!(port, COM1 + 5, "only the line status is read");
            self.looks += 1;
            if self.looks > self.busy {
                self.looks = 0;
                READY | 0x40
            } else {
                0x40
            }
        }
        fn write(&mut self, port: u16, byte: u8) {
            self.written.push((port, byte));
        }
    }

    fn fake(busy: u32) -> Fake {
        Fake {
            busy,
            looks: 0,
            written: Vec::new(),
        }
    }

    #[test]
    fn the_port_is_set_up_before_anything_is_sent() {
        let mut s = Serial::start(fake(0), COM1);
        assert_eq!(
            s.ports_mut().written,
            [
                (COM1 + 1, 0),
                (COM1 + 3, 0x80),
                (COM1, 1),
                (COM1 + 1, 0),
                (COM1 + 3, 0x03),
                (COM1 + 2, 0x07),
                (COM1 + 4, 0x03),
            ]
        );
    }

    #[test]
    fn text_goes_out_byte_by_byte_with_a_return_before_each_line_feed() {
        let mut s = Serial::start(fake(3), COM1);
        s.ports_mut().written.clear();
        write!(s, "a{}\nb", 7).unwrap();
        let sent: Vec<u8> = s
            .ports_mut()
            .written
            .iter()
            .map(|(port, b)| {
                assert_eq!(*port, COM1);
                *b
            })
            .collect();
        assert_eq!(sent, b"a7\r\nb");
        assert_eq!(s.dropped(), 0);
    }

    #[test]
    fn a_port_that_is_never_ready_drops_the_byte_and_does_not_hang() {
        let mut s = Serial::start(fake(u32::MAX), COM1);
        s.ports_mut().written.clear();
        s.byte(b'x');
        s.byte(b'y');
        assert!(s.ports_mut().written.is_empty());
        assert_eq!(s.dropped(), 2);
        // One look short of the bound still sends.
        let mut s = Serial::start(fake(SPINS - 1), COM1);
        s.ports_mut().written.clear();
        s.byte(b'x');
        assert_eq!(s.ports_mut().written, [(COM1, b'x')]);
        let mut s = Serial::start(fake(SPINS), COM1);
        s.ports_mut().written.clear();
        s.byte(b'x');
        assert!(s.ports_mut().written.is_empty());
    }

    /// A port taken up again is not set again: what was being sent
    /// is not thrown away, and the first thing written is a byte.
    #[test]
    fn a_port_taken_up_again_is_written_nothing_but_what_is_sent() {
        let mut s = Serial::resume(fake(0), COM1);
        assert_eq!(s.ports_mut().written, []);
        s.write_str("a\n").unwrap();
        assert_eq!(
            s.ports_mut().written,
            [(COM1, b'a'), (COM1, b'\r'), (COM1, b'\n')]
        );
        assert_eq!(s.dropped(), 0);
    }
}
