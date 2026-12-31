//! The page a started processor begins on (hardware layer design
//! §5c, H4-4; quirks register §5d, Q-3 and Q-4).
//!
//! A processor that is started begins in 16-bit code at the first
//! byte of a page below 1 MiB. The code is the architecture crate's
//! and knows no address: everything it needs is in words at the end
//! of the same page, which it reaches by the page's own address, and
//! this module says which words. The processor that starts the
//! others writes the page; nobody writes it afterwards but the
//! started processor's one word, before it has any page tables.

use crate::memory::PAGE;
use crate::x86_64::paging::IMAGE;

/// Where in the page the code for 32 bits begins, and for 64.
pub const PROTECTED: u64 = 0x60;
/// See [`PROTECTED`].
pub const LONG: u64 = 0xc0;
/// The code ends before this; the words begin here.
pub const TABLE: u64 = 0xf80;

/// Where each word is in the page.
pub mod at {
    /// The four segments: none, code and data for 32 bits, code for
    /// 64.
    pub const SEGMENTS: u64 = 0xf80;
    /// What `LGDT` reads: 16 bits of size, 32 of address.
    pub const SEGMENT_TABLE: u64 = 0xfa0;
    /// Where the 32-bit code goes on, as a far jump reads it: 32
    /// bits of address, 16 of segment.
    pub const FAR_32: u64 = 0xfa8;
    /// The same for the 64-bit code.
    pub const FAR_64: u64 = 0xfb0;
    /// The top table, in 32 bits.
    pub const ROOT: u64 = 0xfb8;
    /// The stack the processor takes.
    pub const STACK: u64 = 0xfc0;
    /// Where it goes on in the kernel.
    pub const ENTRY: u64 = 0xfc8;
    /// What it is handed there.
    pub const ARGUMENT: u64 = 0xfd0;
    /// The word a processor exchanges for 1 as the first thing it
    /// does: one that finds 1 halts (quirks register, Q-3).
    pub const ONCE: u64 = 0xfd8;
}

/// The segments' selectors, as the code loads them.
pub mod selector {
    /// Code, 32 bits.
    pub const CODE_32: u16 = 0x08;
    /// Data.
    pub const DATA: u16 = 0x10;
    /// Code, 64 bits.
    pub const CODE_64: u16 = 0x18;
}

/// The four segments: flat, the second and fourth to run, the third
/// to read and write. Each is marked accessed already ([`ACCESSED`]):
/// a processor that loads a segment not so marked writes the mark
/// into the table, and the table lies in the start page, which the
/// start table maps to be read and run only. The write would be a
/// fault with nothing to take it: the machine resets (quirks
/// register, Q-31a).
pub const SEGMENTS: [u64; 4] = [
    0,
    0x00cf_9b00_0000_ffff,
    0x00cf_9300_0000_ffff,
    0x00af_9b00_0000_ffff,
];

/// The bit of a code or data segment's descriptor that says it has
/// been loaded.
pub const ACCESSED: u64 = 1 << 40;

/// A page that halts whoever begins on it: `CLI`, `HLT`, and a jump
/// back, over and over. What the start page holds whenever no
/// processor is being started (quirks register, Q-3).
pub const QUIET: u64 = u64::from_le_bytes([0xfa, 0xf4, 0xeb, 0xfc, 0xfa, 0xf4, 0xeb, 0xfc]);

/// What one processor is started with.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Start {
    /// The page, below 1 MiB.
    pub page: u64,
    /// The top table it loads ([`crate::x86_64::paging::start_table`]),
    /// below 4 GiB.
    pub root: u64,
    /// The top of its stack, in the kernel's half.
    pub stack: u64,
    /// Where it goes on, in the kernel's image.
    pub entry: u64,
    /// What it is handed there.
    pub argument: u64,
}

/// Why a page is not written.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    /// The code is none, reaches the words, or does not reach its
    /// own two places.
    Code(usize),
    /// Not a page's address below 1 MiB, or 0.
    Page(u64),
    /// Not a page's address below 4 GiB, or 0.
    Root(u64),
    /// Not a multiple of 16 in the kernel's half.
    Stack(u64),
    /// Not in the kernel's image.
    Entry(u64),
}

impl Start {
    /// Whether a page can be written for this.
    ///
    /// # Errors
    /// [`Refused`], with what was wrong.
    pub fn check(&self, code: &[u8]) -> Result<(), Refused> {
        let long = usize::try_from(LONG).unwrap_or(usize::MAX);
        let table = usize::try_from(TABLE).unwrap_or(0);
        if code.len() <= long || code.len() > table {
            return Err(Refused::Code(code.len()));
        }
        if self.page == 0 || !self.page.is_multiple_of(PAGE) || self.page >= 1 << 20 {
            return Err(Refused::Page(self.page));
        }
        if self.root == 0 || !self.root.is_multiple_of(PAGE) || self.root >= 1 << 32 {
            return Err(Refused::Root(self.root));
        }
        if self.stack < 1 << 63 || !self.stack.is_multiple_of(16) {
            return Err(Refused::Stack(self.stack));
        }
        if self.entry < IMAGE {
            return Err(Refused::Entry(self.entry));
        }
        Ok(())
    }

    /// The word of the page at byte `at`, a multiple of 8 below a
    /// page: the code, zeros after it, and the words at the end.
    /// Only for what [`Start::check`] accepted.
    #[must_use]
    pub fn word(&self, code: &[u8], at: u64) -> u64 {
        if at >= TABLE {
            return self.table(at);
        }
        let mut bytes = [0u8; 8];
        let from = usize::try_from(at).unwrap_or(usize::MAX);
        for (to, byte) in bytes.iter_mut().zip(code.iter().skip(from)) {
            *to = *byte;
        }
        u64::from_le_bytes(bytes)
    }

    fn table(&self, at: u64) -> u64 {
        let far = |to: u64, segment: u16| {
            (self.page.wrapping_add(to) & 0xffff_ffff) | u64::from(segment) << 32
        };
        let segment = |n: usize| SEGMENTS.get(n).copied().unwrap_or(0);
        match at {
            at::SEGMENTS => segment(0),
            0xf88 => segment(1),
            0xf90 => segment(2),
            0xf98 => segment(3),
            // Size less one, then the address.
            at::SEGMENT_TABLE => 31 | (self.page.wrapping_add(at::SEGMENTS) & 0xffff_ffff) << 16,
            at::FAR_32 => far(PROTECTED, selector::CODE_32),
            at::FAR_64 => far(LONG, selector::CODE_64),
            at::ROOT => self.root,
            at::STACK => self.stack,
            at::ENTRY => self.entry,
            at::ARGUMENT => self.argument,
            _ => 0,
        }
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
    use std::vec::Vec;

    fn start() -> Start {
        Start {
            page: 0x9_f000,
            root: 0x7fff_c000,
            stack: 0xffff_fffe_c000_5000,
            entry: IMAGE + 0x1230,
            argument: 0xffff_8000_0123_4000,
        }
    }

    fn code() -> Vec<u8> {
        (0..0x100u32).map(|n| (n % 251) as u8 + 1).collect()
    }

    fn page(s: &Start, code: &[u8]) -> Vec<u8> {
        (0..PAGE / 8)
            .flat_map(|i| s.word(code, i * 8).to_le_bytes())
            .collect()
    }

    fn bytes<const N: usize>(page: &[u8], at: u64) -> [u8; N] {
        page[at as usize..at as usize + N].try_into().unwrap()
    }

    /// The processor never has to write to the table of segments,
    /// which it reaches through a page it may only read: every
    /// segment that is one says it was loaded before. The emulator's
    /// translator does not make that write and so does not show the
    /// fault; a processor does, and resets.
    #[test]
    fn no_segment_is_left_for_the_processor_to_mark() {
        assert_eq!(SEGMENTS.first(), Some(&0));
        for (n, segment) in SEGMENTS.iter().enumerate().skip(1) {
            // Present, and a code or data segment (bit 44), not one
            // of the system's.
            assert_ne!(segment & (1 << 47), 0, "{n}");
            assert_ne!(segment & (1 << 44), 0, "{n}");
            assert_ne!(segment & ACCESSED, 0, "{n}");
        }
    }

    #[test]
    fn the_page_is_the_code_then_zeros_then_the_words_the_code_reads() {
        let (s, code) = (start(), code());
        s.check(&code).unwrap();
        let page = page(&s, &code);
        assert_eq!(page.len(), 4096);
        assert_eq!(&page[..code.len()], &code[..]);
        assert!(page[code.len()..TABLE as usize].iter().all(|b| *b == 0));
        // The segments, and the six bytes `LGDT` reads.
        for (n, segment) in SEGMENTS.iter().enumerate() {
            assert_eq!(
                u64::from_le_bytes(bytes(&page, at::SEGMENTS + 8 * n as u64)),
                *segment
            );
        }
        assert_eq!(u16::from_le_bytes(bytes(&page, at::SEGMENT_TABLE)), 31);
        assert_eq!(
            u32::from_le_bytes(bytes(&page, at::SEGMENT_TABLE + 2)),
            0x9_ff80
        );
        // The far jumps: an address in the page, then the segment.
        assert_eq!(u32::from_le_bytes(bytes(&page, at::FAR_32)), 0x9_f060);
        assert_eq!(u16::from_le_bytes(bytes(&page, at::FAR_32 + 4)), 0x08);
        assert_eq!(u32::from_le_bytes(bytes(&page, at::FAR_64)), 0x9_f0c0);
        assert_eq!(u16::from_le_bytes(bytes(&page, at::FAR_64 + 4)), 0x18);
        assert_eq!(u64::from_le_bytes(bytes(&page, at::ROOT)), s.root);
        assert_eq!(u64::from_le_bytes(bytes(&page, at::STACK)), s.stack);
        assert_eq!(u64::from_le_bytes(bytes(&page, at::ENTRY)), s.entry);
        assert_eq!(u64::from_le_bytes(bytes(&page, at::ARGUMENT)), s.argument);
        // Nobody has begun on it.
        assert_eq!(u64::from_le_bytes(bytes(&page, at::ONCE)), 0);
        assert!(page[at::ONCE as usize + 8..].iter().all(|b| *b == 0));
    }

    #[test]
    fn the_segments_are_flat_and_only_the_last_is_for_64_bits() {
        let long = |s: u64| s >> 53 & 1 == 1;
        let wide = |s: u64| s >> 54 & 1 == 1;
        let runs = |s: u64| s >> 43 & 1 == 1;
        let present = |s: u64| s >> 47 & 1 == 1;
        let [none, code_32, data, code_64] = SEGMENTS;
        assert_eq!(none, 0);
        for s in [code_32, data, code_64] {
            assert!(present(s));
            // Base 0, ring 0.
            assert_eq!(s >> 16 & 0xff_ffff, 0);
            assert_eq!(s >> 56, 0);
            assert_eq!(s >> 45 & 3, 0);
        }
        assert!(runs(code_32) && wide(code_32) && !long(code_32));
        assert!(!runs(data) && wide(data));
        assert!(runs(code_64) && long(code_64) && !wide(code_64));
        assert_eq!(usize::from(selector::CODE_32), 8);
        assert_eq!(usize::from(selector::DATA), 16);
        assert_eq!(usize::from(selector::CODE_64), 24);
    }

    #[test]
    fn what_a_processor_cannot_begin_with_is_refused() {
        let code = code();
        let ok = start();
        let with = |change: fn(&mut Start)| {
            let mut s = ok;
            change(&mut s);
            s.check(&code)
        };
        assert_eq!(with(|_| {}), Ok(()));
        assert_eq!(with(|s| s.page = 0), Err(Refused::Page(0)));
        assert_eq!(with(|s| s.page = 0x9_f800), Err(Refused::Page(0x9_f800)));
        assert_eq!(with(|s| s.page = 1 << 20), Err(Refused::Page(1 << 20)));
        assert_eq!(with(|s| s.root = 0), Err(Refused::Root(0)));
        assert_eq!(with(|s| s.root = 1 << 32), Err(Refused::Root(1 << 32)));
        assert_eq!(with(|s| s.root = 0x1001), Err(Refused::Root(0x1001)));
        assert_eq!(with(|s| s.stack = 0x7000), Err(Refused::Stack(0x7000)));
        assert_eq!(with(|s| s.stack += 8), Err(Refused::Stack(ok.stack + 8)));
        assert_eq!(
            with(|s| s.entry = IMAGE - 1),
            Err(Refused::Entry(IMAGE - 1))
        );
        // Code that would lie over the words, or has no 64-bit part.
        assert_eq!(ok.check(&[]), Err(Refused::Code(0)));
        assert_eq!(
            ok.check(&[0x90; LONG as usize]),
            Err(Refused::Code(LONG as usize))
        );
        assert_eq!(ok.check(&[0x90; TABLE as usize]), Ok(()));
        assert_eq!(
            ok.check(&[0x90; TABLE as usize + 1]),
            Err(Refused::Code(TABLE as usize + 1))
        );
    }

    #[test]
    fn a_quiet_page_halts_wherever_a_multiple_of_four_is_begun_on() {
        let bytes = QUIET.to_le_bytes();
        for begin in [0, 4] {
            // CLI, HLT, and a short jump back to the CLI.
            assert_eq!(bytes[begin], 0xfa);
            assert_eq!(bytes[begin + 1], 0xf4);
            assert_eq!(bytes[begin + 2], 0xeb);
            let after = begin as i64 + 4;
            assert_eq!(after + i64::from(bytes[begin + 3] as i8), begin as i64);
        }
    }
}
