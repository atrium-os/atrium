//! The serial port: where the kernel says what it is doing while it
//! boots, and why it stopped if it stops.
//!
//! A 16550 at an I/O port base. Output only. The port is a debugging
//! aid and nothing waits on it without a bound: if the transmitter
//! never becomes ready the byte is dropped, and the kernel goes on.
//!
//! Registers: National Semiconductor PC16550D data sheet, §8.

use core::fmt;

use crate::x86_64::stopping::Stopping;

/// The processor's I/O ports, a byte at a time.
pub trait Ports {
    /// Read a byte from a port.
    fn read(&mut self, port: u16) -> u8;
    /// Write a byte to a port.
    fn write(&mut self, port: u16, byte: u8);
    /// How many looks a line waits for its turn: [`TURN_LOOKS`],
    /// except where a look is not a processor's (threads of a host,
    /// which the host may leave unscheduled for longer than any
    /// number of looks).
    const TURN_LOOKS: u32 = TURN_LOOKS;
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
pub struct Serial<P: Ports> {
    ports: P,
    base: u16,
    dropped: u64,
    /// Whose turn word a line waits for, and as which core
    /// ([`Serial::in_turn`]); without one every byte goes out as it
    /// comes.
    turn: Option<(&'static Stopping, u32)>,
    /// The line so far, where lines go out whole.
    line: [u8; LINE],
    used: usize,
}

/// The most bytes of a line that are kept to go out together; a
/// longer line goes out in pieces of this length.
pub const LINE: usize = 160;

/// The first byte of a piece that goes on with a line begun before.
pub const CONTINUES: u8 = b'+';

/// How often a core looks for the line's turn before it writes all
/// the same: a line that falls into another is better than a core
/// that hangs because one died with the turn.
pub const TURN_LOOKS: u32 = 1 << 24;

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
            turn: None,
            line: [0; LINE],
            used: 0,
        }
    }

    /// A port that was set before, as it is: nothing is written to
    /// it. For code that interrupted whoever set it.
    pub const fn resume(ports: P, base: u16) -> Serial<P> {
        Serial {
            ports,
            base,
            dropped: 0,
            turn: None,
            line: [0; LINE],
            used: 0,
        }
    }

    /// From now on lines go out whole: what is written is kept up
    /// to its line feed and then sent with the line's turn
    /// ([`Stopping::speak`]) as the core `core`. For every core once
    /// more than one runs, whether it has the kernel's lock or not.
    ///
    /// The turn is had only while one line is sent, and nothing is
    /// waited for with it: where a core has the kernel's lock and
    /// the turn, it took the lock first.
    pub fn in_turn(&mut self, turn: &'static Stopping, core: u32) {
        self.turn = Some((turn, core));
    }

    /// From now on every byte goes out as it comes, and what was
    /// kept goes out first: for the core that stops the machine,
    /// which waits for nobody.
    pub fn out_of_turn(&mut self) {
        self.turn = None;
        self.send();
    }

    /// Send what is kept, with the turn where there is one.
    fn send(&mut self) {
        if self.used == 0 {
            return;
        }
        let had = self.turn.map(|(turn, core)| {
            let mut looks = 0u32;
            turn.speak(core, || {
                core::hint::spin_loop();
                looks = looks.saturating_add(1);
                looks < P::TURN_LOOKS
            })
        });
        let line = self.line;
        for byte in line.iter().take(self.used) {
            self.byte(*byte);
        }
        self.used = 0;
        if let (Some(true), Some((turn, core))) = (had, self.turn) {
            turn.spoke(core);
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

    /// The ports, for whoever made the port. What was kept of a
    /// line goes out first.
    pub fn ports_mut(&mut self) -> &mut P {
        self.send();
        &mut self.ports
    }
}

impl<P: Ports> Drop for Serial<P> {
    /// A line that was begun is not lost.
    fn drop(&mut self) {
        self.send();
    }
}

/// A log written without `core::fmt`: text and numbers, each by a
/// call that calls nothing through a pointer. Everything the kernel
/// says on a path from a trap is said with this, so that how deep
/// that path goes on a core's stack can be read from the image
/// (review of 90426c2); `core::fmt` reaches its arguments through
/// pointers and stays where the kernel boots.
pub trait Log {
    /// Text as it is. A line feed ends a line.
    fn text(&mut self, text: &str);

    /// A number in hexadecimal: `0x`, then its digits without
    /// leading zeros.
    fn hex(&mut self, value: u64) {
        let mut digits = [b'0'; 16];
        let mut used = 0usize;
        for place in (0..16u32).rev() {
            let digit = value.checked_shr(place.saturating_mul(4)).unwrap_or(0) & 15;
            if digit == 0 && used == 0 && place != 0 {
                continue;
            }
            let digit = u8::try_from(digit).unwrap_or(0);
            let byte = if digit < 10 {
                b'0'.saturating_add(digit)
            } else {
                b'a'.saturating_add(digit.saturating_sub(10))
            };
            if let Some(to) = digits.get_mut(used) {
                *to = byte;
            }
            used = used.saturating_add(1);
        }
        self.text("0x");
        self.text(
            digits
                .get(..used)
                .and_then(|d| core::str::from_utf8(d).ok())
                .unwrap_or("?"),
        );
    }

    /// A number in decimal.
    fn decimal(&mut self, value: u64) {
        // The digits from the last: 20 are enough for any number.
        let mut digits = [b'0'; 20];
        let mut first = digits.len();
        let mut left = value;
        loop {
            first = first.saturating_sub(1);
            let digit = u8::try_from(left.checked_rem(10).unwrap_or(0)).unwrap_or(0);
            if let Some(to) = digits.get_mut(first) {
                *to = b'0'.saturating_add(digit);
            }
            left = left.checked_div(10).unwrap_or(0);
            if left == 0 || first == 0 {
                break;
            }
        }
        self.text(
            digits
                .get(first..)
                .and_then(|d| core::str::from_utf8(d).ok())
                .unwrap_or("?"),
        );
    }
}

/// Whatever takes text takes a log: the serial line, and a string in
/// a test. Only `write_str` is called, which formats nothing.
impl<W: fmt::Write> Log for W {
    fn text(&mut self, text: &str) {
        let _ = self.write_str(text);
    }
}

impl<P: Ports> fmt::Write for Serial<P> {
    /// A line feed goes out as carriage return and line feed.
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if self.turn.is_none() {
                if b == b'\n' {
                    self.byte(b'\r');
                }
                self.byte(b);
                continue;
            }
            // Kept: room is made first for a line feed's two bytes.
            // A line longer than is kept goes on in a piece that
            // says so with its first byte, so that two long lines
            // that take turns by the piece can be told apart.
            let goes_on = self.used.saturating_add(2) > LINE;
            if goes_on {
                self.send();
            }
            let mut keep = |byte: u8| {
                if let Some(place) = self.line.get_mut(self.used) {
                    *place = byte;
                    self.used = self.used.saturating_add(1);
                }
            };
            if goes_on {
                keep(CONTINUES);
            }
            if b == b'\n' {
                keep(b'\r');
            }
            keep(b);
            if b == b'\n' {
                self.send();
            }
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

    /// The log's numbers are the ones `core::fmt` would write.
    #[test]
    fn a_log_writes_numbers_as_the_formatter_does() {
        use std::string::String;
        for value in [
            0u64,
            1,
            9,
            10,
            15,
            16,
            255,
            0x1000,
            1_000_000,
            0xffff_8000_0000_0000,
            u64::MAX - 1,
            u64::MAX,
        ] {
            let mut ours = String::new();
            ours.hex(value);
            ours.text(" ");
            ours.decimal(value);
            assert_eq!(ours, std::format!("{value:#x} {value}"));
        }
    }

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

    /// With a turn to take, nothing goes out before the line feed,
    /// the line goes out with the turn and the turn is given back;
    /// a line longer than is kept goes out in pieces; what was begun
    /// goes out when the port is asked for, when the core leaves the
    /// turn to stop the machine, and when the port is let go.
    #[test]
    fn with_a_turn_a_line_goes_out_whole_and_the_turn_is_given_back() {
        use std::boxed::Box;
        let turn: &'static Stopping = Box::leak(Box::new(Stopping::new()));
        let text = |s: &mut Serial<Fake>| -> std::string::String {
            s.ports
                .written
                .iter()
                .map(|(_, b)| char::from(*b))
                .collect()
        };
        let mut s = Serial::resume(fake(0), COM1);
        s.in_turn(turn, 2);
        s.write_str("columen: core ").unwrap();
        s.decimal(2);
        assert_eq!(s.ports.written, []);
        s.write_str(" runs\nnext").unwrap();
        assert_eq!(text(&mut s), "columen: core 2 runs\r\n");
        // Given back: another core has it at once.
        assert!(turn.speak(3, || false));
        // While another core has it this one waits its looks out,
        // and then writes all the same; the other's turn is not
        // taken from it.
        s.write_str(" line\n").unwrap();
        assert_eq!(text(&mut s), "columen: core 2 runs\r\nnext line\r\n");
        assert!(!turn.speak(4, || false));
        turn.spoke(3);
        // A long line: every byte once, in order, in pieces.
        let long: std::string::String = (0..400)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        s.ports.written.clear();
        s.write_str(&long).unwrap();
        assert!(s.ports.written.len() >= 400 - LINE && s.ports.written.len() < 400);
        s.write_str("\n").unwrap();
        // Each piece after the first begins with the mark; without
        // the marks it is the line.
        let sent = text(&mut s);
        let pieces: Vec<&str> = sent.split('+').collect();
        assert_eq!(pieces.len(), 3);
        assert!(pieces.iter().all(|p| p.len() <= LINE));
        assert_eq!(pieces.concat(), std::format!("{long}\r\n"));
        // Begun, and the port is asked for.
        s.ports.written.clear();
        s.write_str("half").unwrap();
        assert_eq!(s.ports_mut().written.len(), 4);
        // Begun, and the core stops the machine: out at once, and
        // from then on byte by byte with no look at the turn.
        s.write_str("more").unwrap();
        assert!(turn.speak(5, || false));
        s.out_of_turn();
        s.write_str("\nSTOP").unwrap();
        assert_eq!(text(&mut s), "halfmore\r\nSTOP");
        assert!(!turn.speak(2, || false));
        turn.spoke(5);
    }

    /// Ports that say nothing of their own wait for a turn as long
    /// as a machine's do.
    #[test]
    fn ports_wait_for_a_turn_as_long_as_a_machine_unless_they_say_otherwise() {
        assert_eq!(<Fake as Ports>::TURN_LOOKS, 1 << 24);
        assert_eq!(TURN_LOOKS, 1 << 24);
    }

    /// Four cores that write lines at once: every line comes out
    /// whole.
    #[test]
    fn lines_of_cores_that_write_at_once_do_not_fall_into_each_other() {
        use std::boxed::Box;
        use std::sync::{Arc, Mutex};
        struct Shared(Arc<Mutex<Vec<u8>>>);
        impl Ports for Shared {
            // The holder of the turn is a thread the host may leave
            // unscheduled: no bound here.
            const TURN_LOOKS: u32 = u32::MAX;
            fn read(&mut self, _: u16) -> u8 {
                READY
            }
            fn write(&mut self, _: u16, byte: u8) {
                self.0.lock().unwrap().push(byte);
                std::thread::yield_now();
            }
        }
        let turn: &'static Stopping = Box::leak(Box::new(Stopping::new()));
        let out = Arc::new(Mutex::new(Vec::new()));
        std::thread::scope(|scope| {
            for core in 0..4u32 {
                let out = out.clone();
                scope.spawn(move || {
                    let mut s = Serial::resume(Shared(out), COM1);
                    s.in_turn(turn, core);
                    for n in 0..200u64 {
                        s.text("core ");
                        s.decimal(u64::from(core));
                        s.text(" says ");
                        s.decimal(n);
                        s.text("\n");
                    }
                });
            }
        });
        let out = out.lock().unwrap().clone();
        let text = std::string::String::from_utf8(out).unwrap();
        let mut next = [0u64; 4];
        for line in text.split("\r\n").filter(|l| !l.is_empty()) {
            let words: Vec<&str> = line.split(' ').collect();
            assert_eq!(words.len(), 4, "{line:?}");
            assert_eq!((words[0], words[2]), ("core", "says"), "{line:?}");
            let core: usize = words[1].parse().unwrap();
            assert_eq!(words[3].parse::<u64>().unwrap(), next[core], "{line:?}");
            next[core] += 1;
        }
        assert_eq!(next, [200; 4]);
    }
}
