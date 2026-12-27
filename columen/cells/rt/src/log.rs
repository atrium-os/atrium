//! Lines on a test image's kernel's log
//! (`columen_abi::test_image::SAY`). Only in a build for such a
//! kernel: the feature `test-kernel`. To any other the trap is a
//! fault.

use crate::{Gate, Registers};
use columen_abi::test_image::{SAY, SAY_BYTES};
use columen_abi::x86_64::{self, Register};

/// The bytes of a line.
const BYTES: usize = 48;
const _: () = assert!(SAY_BYTES == 48);

/// A line of plain text, cut at what the kernel takes.
#[derive(Clone, Copy)]
pub struct Line {
    bytes: [u8; BYTES],
    used: usize,
}

impl Default for Line {
    fn default() -> Self {
        Line::new()
    }
}

impl Line {
    /// An empty line.
    #[must_use]
    pub const fn new() -> Line {
        Line {
            bytes: [0; BYTES],
            used: 0,
        }
    }

    /// Add text.
    #[must_use]
    pub fn text(mut self, text: &str) -> Line {
        for byte in text.bytes() {
            if let Some(place) = self.bytes.get_mut(self.used) {
                *place = byte;
                self.used = self.used.saturating_add(1);
            }
        }
        self
    }

    /// Add a number, in hexadecimal, after a space.
    #[must_use]
    pub fn hex(self, number: u64) -> Line {
        let mut line = self.text(" ");
        let digits = 16u32.saturating_sub(number.leading_zeros() / 4).max(1);
        for place in (0..digits).rev() {
            let digit = number.checked_shr(place.saturating_mul(4)).unwrap_or(0) & 0xf;
            let digit = u32::try_from(digit)
                .ok()
                .and_then(|d| char::from_digit(d, 16));
            line = line.text(digit.unwrap_or('?').encode_utf8(&mut [0; 4]));
        }
        line
    }

    /// Say it.
    pub fn say<G: Gate>(&self, gate: &G) {
        let mut r = Registers {
            trap: SAY,
            capability: u64::try_from(self.used).unwrap_or(0),
            info: 0,
            second: 0,
            timeout: 0,
            words: [0; 6],
        };
        for (register, eight) in x86_64::SAY.iter().zip(self.bytes.as_chunks::<8>().0) {
            let word = u64::from_le_bytes(*eight);
            if let Some(place) = field(&mut r, *register) {
                *place = word;
            }
        }
        gate.enter(&mut r);
    }
}

/// The field of a trap's registers that is this register.
fn field(r: &mut Registers, register: Register) -> Option<&mut u64> {
    if register == x86_64::INFO {
        return Some(&mut r.info);
    }
    if register == x86_64::SECOND {
        return Some(&mut r.second);
    }
    if register == x86_64::TIMEOUT {
        return Some(&mut r.timeout);
    }
    let place = x86_64::WORDS.iter().position(|w| *w == register)?;
    r.words.get_mut(place)
}
