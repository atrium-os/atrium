//! Sigillum's wires (sigillum.md §14).
//!
//! Both are `u32 LE length | postcard`, capped: [`client::MAX_MESSAGE`] for
//! clients, [`driver::MAX_MESSAGE`] for drivers. The driver records are the
//! only device-derived data `sigillumd` reads, so every field has a cap that
//! [`driver::FromDriver::check_caps`] enforces after decoding.
#![forbid(unsafe_code)]
#![no_std]
extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

#[cfg(feature = "std")]
use std::io::{self, Read, Write};
#[cfg(feature = "std")]
use std::{string::ToString, vec};

use serde::{de::DeserializeOwned, Serialize};

pub mod client;
pub mod driver;
pub mod ui;
pub mod rp;

/// One message as it goes on the wire: `u32 LE length | postcard`.
pub fn encode<T: Serialize>(msg: &T, max: usize) -> Option<alloc::vec::Vec<u8>> {
    let body = postcard::to_allocvec(msg).ok()?;
    let len = u32::try_from(body.len()).ok()?;
    if body.len() > max {
        return None;
    }
    let mut out = alloc::vec::Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&body);
    Some(out)
}

/// Decode one message body (the bytes after the length word).
pub fn decode<T: DeserializeOwned>(body: &[u8]) -> Option<T> {
    let (msg, rest) = postcard::take_from_bytes(body).ok()?;
    if !rest.is_empty() {
        return None;
    }
    Some(msg)
}

/// Write one message.
#[cfg(feature = "std")]
pub fn write_msg<T: Serialize>(w: &mut impl Write, msg: &T, max: usize) -> io::Result<()> {
    let body = postcard::to_stdvec(msg).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let len = u32::try_from(body.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "message too large"))?;
    if body.len() > max {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "message too large"));
    }
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&body)?;
    w.flush()
}

/// Read one message; `Ok(None)` at a clean end of stream.
#[cfg(feature = "std")]
pub fn read_msg<T: DeserializeOwned>(r: &mut impl Read, max: usize) -> io::Result<Option<T>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let n = u32::from_le_bytes(len) as usize;
    if n > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "message too large"));
    }
    let mut buf = zeroize::Zeroizing::new(vec![0u8; n]);
    r.read_exact(&mut buf)?;
    let (msg, rest) = postcard::take_from_bytes(&buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    if !rest.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "trailing bytes in frame"));
    }
    Ok(Some(msg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::Request;

    #[test]
    fn decode_rejects_trailing_bytes() {
        let req = Request::Cancel { ceremony: 42 };
        let framed = encode(&req, client::MAX_MESSAGE).unwrap();
        let mut body_with_trailing = framed[4..].to_vec();
        body_with_trailing.push(0xaa);
        assert!(decode::<Request>(&body_with_trailing).is_none());
    }

    #[cfg(feature = "std")]
    #[test]
    fn read_msg_rejects_trailing_bytes() {
        let req = Request::Cancel { ceremony: 42 };
        let framed = encode(&req, client::MAX_MESSAGE).unwrap();
        let mut body_with_trailing = framed[4..].to_vec();
        body_with_trailing.push(0xaa);

        let mut wire_with_trailing = alloc::vec::Vec::with_capacity(4 + body_with_trailing.len());
        wire_with_trailing.extend_from_slice(&(body_with_trailing.len() as u32).to_le_bytes());
        wire_with_trailing.extend_from_slice(&body_with_trailing);
        let mut cursor = io::Cursor::new(wire_with_trailing);
        assert_eq!(read_msg::<Request>(&mut cursor, client::MAX_MESSAGE).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;
    use crate::client::{self, AuthenticatorClass, Refusal, Uv};
    use crate::driver::{cap, DeviceClass, DriverError, FromDriver, HashAlg, SignScheme};

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_frame_encode_decode_roundtrip() {
        let alg = match kani::any::<u8>() % 3 {
            0 => HashAlg::Sha256,
            1 => HashAlg::Sha384,
            _ => HashAlg::Sha512,
        };
        let msg = match kani::any::<u8>() % 3 {
            0 => SignScheme::RsaPkcs1(alg),
            1 => SignScheme::RsaPss(alg),
            _ => SignScheme::Ecdsa(alg),
        };
        let framed = encode(&msg, client::MAX_MESSAGE).expect("SignScheme fits MAX_MESSAGE");
        assert!(framed.len() >= 4);
        let hdr_len = u32::from_le_bytes([framed[0], framed[1], framed[2], framed[3]]) as usize;
        assert_eq!(hdr_len, framed.len() - 4);
        assert_eq!(decode::<SignScheme>(&framed[4..]), Some(msg));
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_decode_rejects_trailing_bytes() {
        let msg = match kani::any::<u8>() % 3 {
            0 => Refusal::Denied,
            1 => Refusal::Excluded,
            _ => Refusal::Malformed,
        };
        let framed = encode(&msg, client::MAX_MESSAGE).unwrap();
        let mut with_trailing = framed[4..].to_vec();
        with_trailing.push(kani::any());
        assert_eq!(decode::<Refusal>(&with_trailing), None);
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_encode_enforces_max_cap() {
        let msg = match kani::any::<u8>() % 3 {
            0 => Refusal::Denied,
            1 => Refusal::Excluded,
            _ => Refusal::Malformed,
        };
        let max: usize = kani::any();
        kani::assume(max <= 4);
        let res = encode(&msg, max);
        assert_eq!(res.is_some(), max >= 1);
        if let Some(framed) = res {
            assert_eq!(framed.len(), 5);
            assert_eq!(u32::from_le_bytes([framed[0], framed[1], framed[2], framed[3]]), 1);
        }
    }

    #[kani::proof]
    #[kani::unwind(4)]
    fn prove_decode_arbitrary_bytes_never_panics() {
        let buf: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        let _ = decode::<SignScheme>(&buf[..len]);
        let _ = decode::<DriverError>(&buf[..len]);
        let _ = decode::<AuthenticatorClass>(&buf[..len]);
        let _ = decode::<DeviceClass>(&buf[..len]);
        let _ = decode::<Uv>(&buf[..len]);
    }

    #[kani::proof]
    fn prove_from_driver_registered_caps() {
        let cred_len: usize = kani::any();
        let pk_len: usize = kani::any();
        let ad_len: usize = kani::any();
        let att_len: usize = kani::any();
        let ok = FromDriver::check_registered_caps(cred_len, pk_len, ad_len, att_len).is_ok();
        assert_eq!(
            ok,
            cred_len > 0
                && cred_len <= cap::CRED_ID
                && pk_len <= cap::PUBLIC_KEY
                && ad_len <= cap::AUTH_DATA
                && att_len <= cap::ATT_OBJ
        );
    }

    #[kani::proof]
    fn prove_from_driver_asserted_signed_hello_caps() {
        let name_len: usize = kani::any();
        assert_eq!(FromDriver::check_hello_caps(name_len).is_ok(), name_len <= cap::NAME);

        let sig_len: usize = kani::any();
        assert_eq!(FromDriver::check_signed_caps(sig_len).is_ok(), sig_len > 0 && sig_len <= cap::SIGNATURE);

        let cred_len: usize = kani::any();
        let ad_len: usize = kani::any();
        let uh_len: usize = kani::any();
        assert_eq!(
            FromDriver::check_asserted_caps(cred_len, ad_len, sig_len, uh_len).is_ok(),
            cred_len > 0
                && cred_len <= cap::CRED_ID
                && ad_len <= cap::AUTH_DATA
                && sig_len <= cap::SIGNATURE
                && uh_len <= cap::USER_HANDLE
        );
    }

    #[kani::proof]
    fn prove_from_driver_certificates_caps() {
        let token_label_len: usize = kani::any();
        let certs_len: usize = kani::any();
        assert_eq!(
            FromDriver::check_certificates_header_caps(token_label_len, certs_len).is_ok(),
            token_label_len <= cap::LABEL && certs_len <= cap::CERTS
        );

        let key_id_len: usize = kani::any();
        let label_len: usize = kani::any();
        let cert_len: usize = kani::any();
        assert_eq!(
            FromDriver::check_cert_entry_caps(key_id_len, label_len, cert_len).is_ok(),
            key_id_len > 0 && cert_len > 0 && key_id_len <= cap::KEY_ID && label_len <= cap::LABEL && cert_len <= cap::CERT
        );
    }
}
