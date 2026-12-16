//! `sigillumd`, Sigillum's broker (sigillum.md §7), as a pure state machine.
//!
//! Every input (a client request with the label the kernel's peer uid
//! resolved to, a press on the sheet, a PIN, a driver record, the clock)
//! goes into [`broker::Broker`], which answers with [`broker::Action`]s for
//! the daemon's I/O loop to carry out. So every rule is a host test, like
//! arcad's `server.rs`. [`daemon`] is the I/O around it: sockets,
//! peer uids, the launch registry ([`resolve`]).
#![forbid(unsafe_code)]

pub mod bio;
pub mod broker;
pub mod cert;
pub mod daemon;
pub mod keys;
pub mod label;
pub mod platform;
pub mod resolve;
pub mod rp;

#[cfg(test)]
mod w15_tests {
    use super::*;

    #[test]
    fn cert_der_user_and_ceremony_bounds() {
        // Non-minimal 1-byte and 2-byte DER lengths must be refused.
        assert!(cert::parse_der_tl(&[0x30, 0x81, 0x7f]).is_err());
        assert!(cert::parse_der_tl(&[0x30, 0x82, 0x00, 0xff]).is_err());
        assert_eq!(cert::parse_der_tl(&[0x06, 0x02, 0x55, 0x04]), Ok((0x06, 2, 4)));

        assert!(keys::valid_user_bytes(b"alice_1"));
        assert!(!keys::valid_user_bytes(b".hidden"));
        assert!(!keys::valid_user_bytes(b"a/b"));
        assert!(!keys::valid_user_bytes(&[b'a'; 33]));

        assert_eq!(broker::ceremony_limit(0, 123_456), 123_456);
        assert_eq!(broker::ceremony_limit(1, 123_456), broker::MIN_CEREMONY_MS);
        assert_eq!(broker::ceremony_limit(u32::MAX, 123_456), broker::MAX_CEREMONY_MS);

        // Attested credential length check must reject missing AT and length mismatch.
        let mut ad = vec![0u8; 60];
        ad[54] = 5;
        ad[55..60].copy_from_slice(b"cred1");
        assert!(!broker::auth_data_attested_cred_ok(0x01, &ad, b"cred1"));
        assert!(broker::auth_data_attested_cred_ok(0x41, &ad, b"cred1"));
        assert!(!broker::auth_data_attested_cred_ok(0x41, &ad, b"cred2"));
        assert!(!broker::auth_data_attested_cred_ok(0x41, &ad, &[]));
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    #[kani::proof]
    fn prove_der_parse_tl_bounds_and_minimal_lengths() {
        let buf: [u8; 10] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let slice = &buf[..len];
        if let Ok((tag, start, end)) = cert::parse_der_tl(slice) {
            assert!(tag & 0x1F != 0x1F);
            assert!(start >= 2 && start <= 4);
            assert!(end >= start && end <= len);
        }
    }

    #[kani::proof]
    #[kani::unwind(36)]
    fn prove_valid_user_bytes_blocks_traversal_and_dotfile() {
        let buf: [u8; 34] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let s = &buf[..len];
        if keys::valid_user_bytes(s) {
            assert!(len >= 1 && len <= 32);
            assert!(buf[0] != b'.');
            for i in 0..34 {
                if i < len {
                    let c = buf[i];
                    assert!(c != b'/' && c != 0);
                }
            }
        }
    }

    #[kani::proof]
    fn prove_ceremony_limit_clamps_nonzero_timeouts() {
        let req: u32 = kani::any();
        let default: u64 = kani::any();
        let out = broker::ceremony_limit(req, default);
        if req == 0 {
            assert_eq!(out, default);
        } else {
            assert!(out >= broker::MIN_CEREMONY_MS && out <= broker::MAX_CEREMONY_MS);
        }
    }
}
