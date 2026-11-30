//! Fuzz the AVCTP/AVRCP pass-through parser with hostile PDU sequences.
#![no_main]
use libfuzzer_sys::fuzz_target;
use vinculum_audio::avrcp::{Target, MAX_AVCTP_SDU};

fuzz_target!(|data: &[u8]| {
    let mut target = Target::new();
    let mut rest = data;
    while let Some((&len, tail)) = rest.split_first() {
        let take = usize::from(len).min(tail.len());
        let (pdu, next) = tail.split_at(take);
        rest = next;
        if let Ok(resp) = target.handle(pdu) {
            assert!(resp.pdu.len() <= MAX_AVCTP_SDU);
        }
    }
});
