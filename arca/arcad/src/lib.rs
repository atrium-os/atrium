//! arcad, Arca's daemon (docs/spec/arca.md).
//!
//! - [`proto`]: the fixed binary wire.
//! - [`label`]: who is connected, from the kernel peer uid and the launch
//!   registry (§4.1).
//! - [`server`]: the rules, as one function from (label, op, body) to a
//!   reply.
//!
//! What arcad holds at A0: per-user stores (arca-store), Vestibulum's
//! unlock and lock, keys an app minted (used, never read), and bearer
//! secrets an app stored for itself, released back only after the user
//! granted it (app-held, §4.3). Couriers (A1) and the web profile (A2) come
//! next.

#![deny(clippy::undocumented_unsafe_blocks)]

pub mod client;
pub mod cookie;
pub mod courier;
pub mod guess;
pub mod handles;
pub mod horreum;
pub mod jar;
pub mod label;
pub mod oauth;
pub mod passkey;
pub mod proto;
pub mod recovery;
pub mod server;
pub mod share;
pub mod ssh;
pub mod tickets;
pub mod tpm;
pub mod verify;
pub mod volume;

use std::io;
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::time::Duration;

/// Serve one connection until it closes or misbehaves. `label` was resolved
/// from the kernel's peer uid before the first byte was read.
pub fn serve_conn(stream: UnixStream, label: &label::Label, state: &Mutex<server::State>) -> io::Result<()> {
    serve_conn_with(stream, label, state, None)
}

/// As [`serve_conn`], asking `verifier` (Sigillum) when a request needs
/// the user verified for a verify-each-use item, with the state unlocked
/// while the user answers.
pub fn serve_conn_with(stream: UnixStream, label: &label::Label, state: &Mutex<server::State>, verifier: Option<&dyn verify::Verify>) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(300)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut rd = stream.try_clone()?;
    let mut wr = stream;
    while let Some(frame) = proto::read_frame(&mut rd)? {
        let b = frame.as_ref();
        let op = u16::from_le_bytes([b[0], b[1]]);
        let lock = || state.lock().unwrap_or_else(|p| p.into_inner());
        #[cfg(all(feature = "legacy-smime-integration", any(target_os = "freebsd", all(test, feature = "host-openssl-tests"))))]
        if op == proto::op::U_SMIME_SYNTHETIC_RESERVE && *label == label::Label::TrustedUi {
            return server::integration::serve_synthetic_open(state, &rd, &b[2..]);
        }
        #[cfg(all(target_os = "freebsd", feature = "legacy-jmap-worker"))]
        if op == proto::op::U_SMIME_SYNTHETIC_JMAP && *label == label::Label::TrustedUi {
            return server::integration::serve_jmap_proof(state, &rd, &b[2..]);
        }
        let mut r = lock().handle(label, op, &b[2..]);
        if r.status == proto::status::NEEDS_VERIFICATION {
            let prompt = verifier.and_then(|v| Some((v, lock().verify_prompt(label, op, &b[2..])?)));
            if let Some((v, (user, description))) = prompt {
                let verified = if op == proto::ssh_op::SA_SIGN {
                    v.verify_ssh(&user, &description)
                } else {
                    v.verify(&user, &description)
                };
                if verified {
                    r = lock().handle_verified(label, op, &b[2..]);
                }
            }
        }
        drop(frame);
        proto::write_reply(&mut wr, r.status, r.body.bytes())?;
    }
    Ok(())
}

#[cfg(test)]
mod w16_tests {
    use crate::proto::{app_reply_valid_len, checked_frame_len, status, AppReply, MAX_FRAME};
    use crate::ssh::valid_workspace_bytes;

    #[test]
    fn frame_len_app_reply_and_workspace_guards() {
        assert_eq!(checked_frame_len(1u32.to_le_bytes(), 2), None);
        assert_eq!(checked_frame_len(2u32.to_le_bytes(), 2), Some(2));
        assert_eq!(
            checked_frame_len(((MAX_FRAME as u32) + 1).to_le_bytes(), 1),
            None
        );

        assert!(app_reply_valid_len(status::LOCKED, &AppReply::Ticket, 0));
        assert!(!app_reply_valid_len(status::LOCKED, &AppReply::Ticket, 16));
        assert!(app_reply_valid_len(status::OK, &AppReply::SmimeContentKey, 32));
        assert!(!app_reply_valid_len(status::OK, &AppReply::SmimeContentKey, 24));

        assert!(!valid_workspace_bytes(b""));
        assert!(!valid_workspace_bytes(b"-ws"));
        assert!(!valid_workspace_bytes(&[b'a'; 33]));
        assert!(valid_workspace_bytes(b"dev-01"));
    }
}

#[cfg(kani)]
mod verification {
    use crate::proto::{
        app_reply_valid_len, checked_frame_len, status, AppReply, MAX_FRAME, SMIME_CERTS_MAX,
        SMIME_CERT_MAX,
    };
    use crate::ssh::valid_workspace_bytes;

    #[kani::proof]
    fn prove_checked_frame_len_bounds_and_no_wrap() {
        let raw: [u8; 4] = kani::any();
        let val = u32::from_le_bytes(raw) as usize;
        match checked_frame_len(raw, 2) {
            Some(n) => {
                assert!(n >= 2 && n <= MAX_FRAME && n == val);
            }
            None => {
                assert!(val < 2 || val > MAX_FRAME);
            }
        }
        match checked_frame_len(raw, 1) {
            Some(n) => {
                assert!(n >= 1 && n <= MAX_FRAME && n == val);
            }
            None => {
                assert!(val == 0 || val > MAX_FRAME);
            }
        }
    }

    #[kani::proof]
    fn prove_app_reply_valid_len_fail_closed() {
        let st: u8 = kani::any();
        let len: usize = kani::any();
        let kind = match kani::any::<u8>() % 7 {
            0 => AppReply::Empty,
            1 => AppReply::MailItems,
            2 => AppReply::Ticket,
            3 => AppReply::Count,
            4 => AppReply::AuthorizationUrl,
            5 => AppReply::SmimeContentKey,
            _ => AppReply::SmimeCertificates,
        };
        if app_reply_valid_len(st, &kind, len) {
            if st != status::OK {
                assert_eq!(len, 0);
            } else {
                let max_cert_bytes = 4 + SMIME_CERTS_MAX * (4 + SMIME_CERT_MAX);
                assert!(len <= max_cert_bytes);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(36)]
    fn prove_ssh_valid_workspace_bytes_invariants() {
        let len: usize = kani::any();
        kani::assume(len <= 34);
        let buf: [u8; 34] = kani::any();
        let slice = &buf[..len];
        if valid_workspace_bytes(slice) {
            assert!((1..=32).contains(&len));
            assert!(slice[0] != b'-');
            assert!(slice
                .iter()
                .all(|&b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));
        }
    }
}
