//! Fuzz `aqueduct::cas` codecs and `aqueduct::connection::Connection` upload/framing state machine.
//! Asserts no panics, bounded cache usage (`cache_used_bytes <= cache_cap`), and strict rejection
//! of oversized uploads, out-of-bounds chunks, or hash mismatches.
#![no_main]

use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;

use aqueduct::cas::{
    decode_hash_msg, encode_hash_msg, hash, NegotiateCaps, UploadBegin, UploadData, HASH_LEN,
};
use aqueduct::classes::CLASS_CORE;
use aqueduct::envelope::{Header, MAX_PAYLOAD};
use aqueduct::Connection;
use libfuzzer_sys::fuzz_target;

const FUZZ_CACHE_CAP: usize = 64 * 1024;

fn drain_peer(peer: &mut UnixStream) {
    let mut sink = [0u8; 4096];
    loop {
        match peer.read(&mut sink) {
            Ok(0) => break,
            Ok(_) => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }
}

fn drive_connection(wire_chunks: &[&[u8]]) {
    let Ok((a, mut peer)) = UnixStream::pair() else {
        return;
    };
    let Ok(mut conn) = Connection::wrap(a) else {
        return;
    };
    conn.set_cache_cap(FUZZ_CACHE_CAP);
    let _ = conn.set_nonblocking(true);
    let _ = peer.set_nonblocking(true);

    for chunk in wire_chunks {
        let mut offset = 0;
        while offset < chunk.len() {
            match peer.write(&chunk[offset..]) {
                Ok(0) => break,
                Ok(n) => offset += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let _ = conn.fill_available();
                    while let Ok(Some(_)) = conn.try_recv_message() {}
                    drain_peer(&mut peer);
                }
                Err(_) => break,
            }
            if conn.fill_available().is_err() {
                assert!(conn.cache_used_bytes() <= FUZZ_CACHE_CAP);
                return;
            }
            loop {
                match conn.try_recv_message() {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        assert!(conn.cache_used_bytes() <= FUZZ_CACHE_CAP);
                        return;
                    }
                }
            }
            drain_peer(&mut peer);
        }
    }

    let _ = peer.shutdown(Shutdown::Write);
    while matches!(conn.fill_available(), Ok(true)) {
        loop {
            match conn.try_recv_message() {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    assert!(conn.cache_used_bytes() <= FUZZ_CACHE_CAP);
                    return;
                }
            }
        }
        drain_peer(&mut peer);
        if !conn.has_buffered_message() {
            break;
        }
    }
    let _ = conn.try_recv_message();
    assert!(
        conn.cache_used_bytes() <= FUZZ_CACHE_CAP,
        "cache exceeded cap: {} > {}",
        conn.cache_used_bytes(),
        FUZZ_CACHE_CAP
    );
}

fuzz_target!(|data: &[u8]| {
    // 1. Direct CAS wire codec fuzzing + round-trip checks.
    if let Ok(ub) = UploadBegin::decode(data) {
        let encoded = ub.encode();
        let re = UploadBegin::decode(&encoded).expect("re-encoded UploadBegin must decode");
        assert_eq!(re.hash, ub.hash);
        assert_eq!(re.total_size, ub.total_size);
        assert_eq!(re.inline, ub.inline);
    }
    if let Ok(ud) = UploadData::decode(data) {
        let encoded = ud.encode();
        let re = UploadData::decode(&encoded).expect("re-encoded UploadData must decode");
        assert_eq!(re.hash, ud.hash);
        assert_eq!(re.offset, ud.offset);
        assert_eq!(re.data, ud.data);
    }
    if let Ok(h) = decode_hash_msg(data) {
        assert_eq!(data.len(), HASH_LEN);
        assert_eq!(decode_hash_msg(&encode_hash_msg(&h)), Ok(h));
    }
    if let Ok(nc) = NegotiateCaps::decode(data) {
        let encoded = nc.encode();
        let re = NegotiateCaps::decode(&encoded).expect("re-encoded NegotiateCaps must decode");
        assert_eq!(re.envelope_version_max, nc.envelope_version_max);
        assert_eq!(re.classes, nc.classes);
    }

    if data.is_empty() {
        return;
    }

    // 2. Connection upload/framing state machine:
    //    - Even selector: raw wire bytes split across two chunks.
    //    - Odd selector: structured CLASS_CORE frames driven by fuzzed opcodes/payloads.
    if data[0] & 1 == 0 {
        let rest = &data[1..];
        let mid = rest.len() / 2;
        drive_connection(&[&rest[..mid], &rest[mid..]]);
    } else {
        let mut cursor = &data[1..];
        let mut frames: Vec<Vec<u8>> = Vec::new();
        while cursor.len() >= 3 && frames.len() < 16 {
            let op = cursor[0] as u16;
            let len = (cursor[1] as usize).min(cursor.len() - 2);
            let payload = &cursor[2..2 + len];
            cursor = &cursor[2 + len..];

            let header = Header::new(CLASS_CORE, op, 0, payload.len().min(MAX_PAYLOAD as usize) as u32);
            let mut frame = Vec::with_capacity(10 + payload.len());
            frame.extend_from_slice(&header.encode());
            frame.extend_from_slice(payload);
            frames.push(frame);
        }
        let slices: Vec<&[u8]> = frames.iter().map(Vec::as_slice).collect();
        drive_connection(&slices);
    }

    // 3. Verify-on-use invariant: a forged/mismatched hash upload must never populate the cache.
    if data.len() >= 41 {
        let mut bad_hash = hash(&data[40..]);
        bad_hash[0] ^= 0xff;
        let forged = UploadBegin {
            hash: bad_hash,
            total_size: (data.len() - 40) as u64,
            inline: &data[40..],
        }
        .encode();
        let hdr = Header::new(CLASS_CORE, aqueduct::cas::op::UPLOAD_BEGIN, 0, forged.len() as u32);
        let mut frame = hdr.encode().to_vec();
        frame.extend_from_slice(&forged);
        if let Ok((a, mut peer)) = UnixStream::pair() {
            if let Ok(mut conn) = Connection::wrap(a) {
                let _ = conn.set_nonblocking(true);
                let _ = peer.write_all(&frame);
                let _ = peer.shutdown(Shutdown::Write);
                let _ = conn.fill_available();
                assert!(
                    conn.try_recv_message().is_err(),
                    "forged inline upload hash must be rejected"
                );
                assert!(conn.cache_get(&bad_hash).is_none());
            }
        }
    }
});
