//! The two old interrupt controllers of a PC (8259A), which the
//! kernel does not use and has to quieten.
//!
//! Masking every line is not enough. A masked controller still
//! raises its lowest-priority interrupt when a line goes away before
//! it is taken (the "spurious" interrupt of lines 7 and 15), and it
//! raises it at whatever vectors the firmware left it with: from 8
//! on if it was never set up, which are the processor's own
//! exceptions. So the controllers are set up in full first, with
//! vectors of their own, and then masked; and the two vectors a
//! spurious interrupt can arrive at are known and passed over. Any
//! other vector of theirs would be a line that is not masked: a
//! fault of the kernel's, and a stop (review finding C-H4-15).

use crate::uart::Ports;

/// The first vector of the first controller's eight; the second
/// controller's follow.
pub const BASE: u8 = 0x20;

/// The command and the data port of each controller.
const PORTS: [(u16, u16); 2] = [(0x20, 0x21), (0xa0, 0xa1)];

/// A port a write to which does nothing but take the time of one
/// access to the old bus: the controllers want that between words.
const WAIT: u16 = 0x80;

/// Start the set-up, edge-triggered, cascaded, with a fourth word.
const BEGIN: u8 = 0x11;
/// The fourth word: the processor is an 8086, and the end of an
/// interrupt is said, not assumed.
const MODE: u8 = 0x01;
/// The first controller has the second on its line 2, and the second
/// is told that it is on line 2.
const CASCADE: [u8; 2] = [0x04, 0x02];
/// Every line masked.
pub const ALL: u8 = 0xff;

/// Whether `vector` is one a masked controller can still raise: line
/// 7 of either. Nothing is in service at the controller then, and it
/// is not told that the interrupt was handled.
#[must_use]
pub const fn spurious(vector: u8) -> bool {
    vector == BASE + 7 || vector == BASE + 15
}

/// Set both controllers up with the vectors from [`BASE`] on and
/// mask every line of both. What is given back is the mask of each
/// as it reads afterwards: [`ALL`] twice, or a line is not known to
/// be masked.
#[must_use]
pub fn quiet(io: &mut impl Ports) -> [u8; 2] {
    let mut put = |port: u16, byte: u8| {
        io.write(port, byte);
        io.write(WAIT, 0);
    };
    for (command, _) in PORTS {
        put(command, BEGIN);
    }
    for ((_, data), first) in PORTS.into_iter().zip([BASE, BASE + 8]) {
        put(data, first);
    }
    for ((_, data), cascade) in PORTS.into_iter().zip(CASCADE) {
        put(data, cascade);
    }
    for (_, data) in PORTS {
        put(data, MODE);
    }
    for (_, data) in PORTS {
        put(data, ALL);
    }
    PORTS.map(|(_, data)| io.read(data))
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
mod tests {
    use super::*;

    /// A controller as its data sheet has it: the words of the
    /// set-up are taken in order after the word that begins it, and
    /// a write to the data port outside a set-up is the mask.
    #[derive(Default, Clone, Copy)]
    struct Chip {
        /// Which word of the set-up comes next; 0 outside one.
        next: u8,
        first: Option<u8>,
        cascade: Option<u8>,
        mode: Option<u8>,
        mask: Option<u8>,
    }

    #[derive(Default)]
    struct Pc {
        chips: [Chip; 2],
        waits: usize,
        other: usize,
        reads: usize,
        /// Lines that read back masked whatever was written.
        open: u8,
    }

    impl Ports for Pc {
        fn read(&mut self, port: u16) -> u8 {
            // Outside a set-up the data port reads as the mask.
            let chip = match port {
                0x21 => self.chips[0],
                0xa1 => self.chips[1],
                _ => {
                    self.other += 1;
                    return 0;
                }
            };
            assert_eq!(chip.next, 0, "the mask is read outside a set-up");
            self.reads += 1;
            chip.mask.unwrap_or(0) | self.open
        }
        fn write(&mut self, port: u16, byte: u8) {
            let (chip, data) = match port {
                0x20 => (0, false),
                0x21 => (0, true),
                0xa0 => (1, false),
                0xa1 => (1, true),
                0x80 => {
                    self.waits += 1;
                    return;
                }
                _ => {
                    self.other += 1;
                    return;
                }
            };
            let c = &mut self.chips[chip];
            match (data, c.next) {
                (false, _) if byte & 0x10 != 0 => {
                    assert_eq!(
                        byte, 0x11,
                        "cascaded, edge-triggered, a fourth word follows"
                    );
                    *c = Chip {
                        next: 1,
                        ..Chip::default()
                    };
                }
                (false, _) => self.other += 1,
                (true, 1) => (c.first, c.next) = (Some(byte), 2),
                (true, 2) => (c.cascade, c.next) = (Some(byte), 3),
                (true, 3) => (c.mode, c.next) = (Some(byte), 0),
                (true, _) => c.mask = Some(byte),
            }
        }
    }

    #[test]
    fn both_controllers_are_set_up_in_full_and_then_masked() {
        let mut pc = Pc::default();
        assert_eq!(quiet(&mut pc), [ALL, ALL]);
        assert_eq!(pc.reads, 2);
        // A line that stays open is given back as open.
        let mut leaky = Pc {
            open: 0x04,
            ..Pc::default()
        };
        leaky.chips[0].mask = Some(0);
        assert_eq!(quiet(&mut leaky), [ALL, ALL]);
        struct Open(Pc);
        impl Ports for Open {
            fn read(&mut self, port: u16) -> u8 {
                self.0.read(port) & 0xfb
            }
            fn write(&mut self, port: u16, byte: u8) {
                self.0.write(port, byte);
            }
        }
        assert_eq!(quiet(&mut Open(Pc::default())), [0xfb, 0xfb]);
        let [first, second] = pc.chips;
        assert_eq!(
            (first.first, first.cascade, first.mode, first.mask),
            (Some(0x20), Some(0x04), Some(0x01), Some(0xff))
        );
        assert_eq!(
            (second.first, second.cascade, second.mode, second.mask),
            (Some(0x28), Some(0x02), Some(0x01), Some(0xff))
        );
        // No set-up is left half done, nothing else was touched, and
        // every word was given its time.
        assert_eq!((first.next, second.next, pc.other, pc.waits), (0, 0, 0, 10));
    }

    #[test]
    fn the_vectors_are_clear_of_the_exceptions_and_of_the_kernels_own() {
        // The processor's exceptions are below 32; the vector one
        // core asks another with and the controller's own spurious
        // one are far above.
        let theirs = BASE..=BASE + 15;
        let ours = [
            crate::x86_64::SERVE_VECTOR,
            crate::x86_64::TIMER_VECTOR,
            crate::x86_64::apic::SPURIOUS_VECTOR,
        ];
        for own in ours {
            assert!(!theirs.contains(&own), "{own}");
        }
        for exception in 0..32u8 {
            assert!(!theirs.contains(&exception), "{exception}");
        }
    }

    #[test]
    fn only_line_seven_of_each_is_passed_over() {
        let mut passed = (0..=255u8).filter(|v| spurious(*v));
        assert_eq!(
            (passed.next(), passed.next(), passed.next()),
            (Some(0x27), Some(0x2f), None)
        );
    }
}
