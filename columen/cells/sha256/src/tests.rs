//! Against the published examples, against itself cut in pieces, and
//! against the build host's tool.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]
use super::*;
use std::io::Write;
use std::process::{Command, Stdio};

fn hex(digest: [u8; LENGTH]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The examples NIST publishes with the standard.
#[test]
fn the_published_examples() {
    let long = vec![b'a'; 1_000_000];
    let of: [(&[u8], &str); 5] = [
        (
            b"",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            b"abc",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        ),
        (
            b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmn\
              hijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu",
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1",
        ),
        (
            &long,
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0",
        ),
    ];
    for (bytes, digest) in of {
        assert_eq!(hex(Sha256::of(bytes)), digest, "{} bytes", bytes.len());
    }
}

/// Bytes with no pattern a wrong place would not show in.
fn bytes(length: usize) -> Vec<u8> {
    let mut x = 0x9e37_79b9_7f4a_7c15u64;
    (0..length)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[3]
        })
        .collect()
}

/// However it is cut, in two at every place and in pieces of every
/// size to past two blocks, the digest is the same.
#[test]
fn the_pieces_do_not_matter() {
    let all = bytes(300);
    let whole = Sha256::of(&all);
    for cut in 0..=all.len() {
        let mut hash = Sha256::new();
        hash.take(&all[..cut]);
        hash.take(&all[cut..]);
        assert_eq!(hash.done(), whole, "cut at {cut}");
    }
    for size in 1..=130 {
        let mut hash = Sha256::new();
        for piece in all.chunks(size) {
            hash.take(piece);
            hash.take(&[]);
        }
        assert_eq!(hash.done(), whole, "pieces of {size}");
    }
}

/// Every length to past three blocks, and a few long ones, as another
/// implementation has them: the build host's `sha256sum`.
#[test]
fn as_the_hosts_tool_has_them() {
    let all = bytes(1 << 20);
    let mut lengths: Vec<usize> = (0..200).collect();
    lengths.extend([4095, 4096, 65_537, (1 << 20) - 9, 1 << 20]);
    for length in lengths {
        let mut tool = Command::new("sha256sum")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("sha256sum is part of the build host");
        tool.stdin
            .take()
            .unwrap()
            .write_all(&all[..length])
            .unwrap();
        let said = String::from_utf8(tool.wait_with_output().unwrap().stdout).unwrap();
        assert_eq!(
            said.split_whitespace().next(),
            Some(hex(Sha256::of(&all[..length])).as_str()),
            "{length} bytes"
        );
    }
}
