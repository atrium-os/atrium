//! Fuzz `portcullis_ipc` request parsing and line-length bounding.
//! Asserts no panics, strict rejection of oversized lines (> MAX_REQUEST_LINE),
//! and round-trip stability of decoded requests.
#![no_main]

use std::io::{self, BufReader, Read};

use libfuzzer_sys::fuzz_target;
use portcullis_ipc::{read_request, Request, MAX_REQUEST_LINE};

fuzz_target!(|data: &[u8]| {
    // Exercise bounded newline-framed reader directly.
    let mut reader = BufReader::new(data);
    let res = read_request(&mut reader);

    if data.is_empty() {
        assert!(res.is_err());
        return;
    }

    // Any frame whose first MAX_REQUEST_LINE + 1 bytes have no newline must be rejected.
    if data.len() > MAX_REQUEST_LINE && !data[..=MAX_REQUEST_LINE].contains(&b'\n') {
        let err = res.expect_err("oversized request line without newline must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        return;
    }

    // Periodically exercise the > MAX_REQUEST_LINE rejection using a zero-copy repeating tail.
    if data.first() == Some(&0xff) && !data.contains(&b'\n') {
        let oversized = io::Cursor::new(data).chain(io::repeat(b' ').take((MAX_REQUEST_LINE + 16) as u64));
        let mut br = BufReader::new(oversized);
        let err = read_request(&mut br).expect_err("oversized stream must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    if let Ok(req) = res {
        let reencoded = serde_json::to_vec(&req).expect("decoded Request must serialize");
        assert!(
            reencoded.len() <= MAX_REQUEST_LINE,
            "serialized request exceeded line bound"
        );
    }

    // Also exercise raw JSON Request deserialization without requiring a trailing newline.
    if let Ok(req) = serde_json::from_slice::<Request>(data) {
        let mut framed = serde_json::to_vec(&req).expect("decoded Request must serialize");
        framed.push(b'\n');
        if framed.len() <= MAX_REQUEST_LINE {
            let mut br = BufReader::new(framed.as_slice());
            assert!(read_request(&mut br).is_ok());
        }
    }
});
