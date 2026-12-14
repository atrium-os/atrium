//! Fuzz `aqueduct::envelope` header and message decoding.
//! Asserts bounded payload length (`<= MAX_PAYLOAD`), version enforcement,
//! and encode/decode round-trip consistency.
#![no_main]

use std::io::{self, Cursor};

use aqueduct::envelope::{
    read_message, read_message_alloc, write_message, Header, ENVELOPE_VERSION, HEADER_LEN,
    MAX_PAYLOAD,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let hdr_res = Header::decode(data);

    if data.len() < HEADER_LEN {
        assert_eq!(
            hdr_res.expect_err("truncated header must fail").kind(),
            io::ErrorKind::UnexpectedEof
        );
        return;
    }

    let version = data[0];
    let declared_len = u32::from_le_bytes([data[6], data[7], data[8], data[9]]);

    if version != ENVELOPE_VERSION || declared_len > MAX_PAYLOAD {
        assert_eq!(
            hdr_res.expect_err("invalid version or oversized payload must fail").kind(),
            io::ErrorKind::InvalidData
        );
        return;
    }

    let hdr = hdr_res.expect("valid header bytes must decode");
    assert_eq!(hdr.version, ENVELOPE_VERSION);
    assert!(hdr.length <= MAX_PAYLOAD);

    // Header encode -> decode must be an exact identity.
    let reencoded = hdr.encode();
    let decoded_again = Header::decode(&reencoded).expect("re-encoded header must decode");
    assert_eq!(hdr, decoded_again);
    assert_eq!(reencoded, data[..HEADER_LEN]);

    // Exercise bounded read_message into a fixed buffer.
    let mut fixed_buf = [0u8; 4096];
    let fixed_buf_len = fixed_buf.len();
    let mut cursor = Cursor::new(data);
    let read_res = read_message(&mut cursor, &mut fixed_buf);
    if hdr.length as usize > fixed_buf_len {
        assert_eq!(
            read_res.expect_err("payload exceeding caller buffer must fail").kind(),
            io::ErrorKind::InvalidData
        );
    } else if data.len() >= HEADER_LEN + hdr.length as usize {
        let (h2, payload) = read_res.expect("complete message within buffer must decode");
        assert_eq!(h2, hdr);
        assert_eq!(payload, &data[HEADER_LEN..HEADER_LEN + hdr.length as usize]);

        // Round-trip write_message -> read_message_alloc on bounded payloads.
        let mut wire = Vec::with_capacity(HEADER_LEN + payload.len());
        write_message(&mut wire, h2, payload).expect("write_message must succeed");
        let mut r2 = Cursor::new(wire);
        let (h3, p3) = read_message_alloc(&mut r2).expect("read_message_alloc must succeed");
        assert_eq!(h3, hdr);
        assert_eq!(p3, payload);
    } else {
        assert!(read_res.is_err());
    }
});
