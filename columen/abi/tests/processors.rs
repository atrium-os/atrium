//! What a program reads of what the processors can do.

#![allow(clippy::unwrap_used, clippy::indexing_slicing)]

use columen_abi::processors::{Processors, AT, WORDS};
use columen_abi::rate;
use columen_abi::x86_64::Can;

#[test]
fn every_bit_fits_and_is_its_own() {
    let mut seen = 0u64;
    for can in Can::ALL {
        assert!(can.raw() < 64);
        assert_eq!(seen & can.bit(), 0, "{can:?}");
        seen |= can.bit();
    }
    let mut seen = 0u64;
    for can in columen_abi::aarch64::Can::ALL {
        assert!(can.raw() < 64);
        assert_eq!(seen & can.bit(), 0, "{can:?}");
        seen |= can.bit();
    }
}

#[test]
fn the_words_are_read_as_written_and_only_when_said() {
    let said = Processors {
        can: Can::Aes.bit(),
        registers: 0xe7,
        saved: 2696,
    };
    let mut page = [0u64; 512];
    assert_eq!(AT, rate::WORDS);
    // The rate is there and the kernel has not asked yet.
    page[0] = 2;
    assert_eq!(Processors::read(|n| page[n]), None);
    page[AT..AT + WORDS].copy_from_slice(&said.words());
    assert_eq!(Processors::read(|n| page[n]), Some(said));
    // While it is written, for good: nothing, and an end.
    page[0] = 3;
    assert_eq!(Processors::read(|n| page[n]), None);
    // Written once between the words: read again.
    let mut looks = 0u64;
    let read = Processors::read(|n| {
        if n == 0 {
            looks += 1;
            return if looks == 1 { 2 } else { 4 };
        }
        page[n]
    });
    assert_eq!((read, looks), (Some(said), 4));
}
