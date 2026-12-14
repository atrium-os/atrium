//! Length-prefixed postcard frames: how prelumd and a worker talk over the
//! worker's one socket (its stdin and stdout). A frame is a `u32`
//! little-endian length, then that many bytes of postcard. The length is
//! checked against [`MAX_FRAME`] before anything is allocated.

use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::Serialize;

/// The largest frame either side accepts: a data frame carries at most
/// [`DATA_CHUNK`] bytes, everything else is far smaller.
pub const MAX_FRAME: usize = 1 << 20;
/// How much document data one frame carries.
pub const DATA_CHUNK: usize = 256 * 1024;

/// Validate a frame body length against [`MAX_FRAME`] before writing.
pub(crate) const fn check_frame_len(len: usize) -> Option<[u8; 4]> {
    if len > MAX_FRAME {
        None
    } else {
        Some((len as u32).to_le_bytes())
    }
}

/// Validate and decode a 4-byte little-endian frame length prefix against [`MAX_FRAME`].
pub(crate) const fn decode_frame_len(len: [u8; 4]) -> Option<usize> {
    let n = u32::from_le_bytes(len) as usize;
    if n > MAX_FRAME {
        None
    } else {
        Some(n)
    }
}

pub fn write<T: Serialize>(w: &mut impl Write, v: &T) -> io::Result<()> {
    let body = postcard::to_stdvec(v).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    let hdr = check_frame_len(body.len())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    let mut buf = Vec::with_capacity(4 + body.len());
    buf.extend_from_slice(&hdr);
    buf.extend_from_slice(&body);
    w.write_all(&buf)?;
    w.flush()
}

/// The next frame, or `None` at a clean end of stream (between frames).
pub fn read<T: DeserializeOwned>(r: &mut impl Read) -> io::Result<Option<T>> {
    let mut len = [0u8; 4];
    let mut got = 0;
    while got < 4 {
        match r.read(&mut len[got..]) {
            Ok(0) if got == 0 => return Ok(None),
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let n = decode_frame_len(len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "frame too large"))?;
    let mut body = vec![0u8; n];
    r.read_exact(&mut body)?;
    let (val, rest) = postcard::take_from_bytes(&body)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid postcard frame"))?;
    if !rest.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "trailing bytes in frame"));
    }
    Ok(Some(val))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipp::Req;

    #[test]
    fn frames() {
        let mut b = Vec::new();
        write(&mut b, &Req::Data(vec![7; 1000])).unwrap();
        write(&mut b, &Req::End).unwrap();
        let mut r = &b[..];
        assert_eq!(read::<Req>(&mut r).unwrap(), Some(Req::Data(vec![7; 1000])));
        assert_eq!(read::<Req>(&mut r).unwrap(), Some(Req::End));
        assert_eq!(read::<Req>(&mut r).unwrap(), None);
        // Cut anywhere inside a frame: an error, never a short value.
        let first = 4 + u32::from_le_bytes(b[..4].try_into().unwrap()) as usize;
        for cut in 1..first {
            let mut r = &b[..cut];
            assert!(read::<Req>(&mut r).is_err(), "cut {cut}");
        }
        // A length past the limit is refused before allocating.
        let mut r: &[u8] = &(MAX_FRAME as u32 + 1).to_le_bytes();
        assert!(read::<Req>(&mut r).is_err());
        assert!(write(&mut Vec::new(), &Req::Data(vec![0; MAX_FRAME + 1])).is_err());
    }

    #[test]
    fn trailing_bytes_in_frame_are_rejected() {
        let mut b = Vec::new();
        let mut body = postcard::to_stdvec(&Req::End).unwrap();
        body.push(0xAA);
        b.extend_from_slice(&(body.len() as u32).to_le_bytes());
        b.extend_from_slice(&body);
        let mut r = &b[..];
        let err = read::<Req>(&mut r).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn small_frame_roundtrip_cuts_and_cap() {
        let mut b = Vec::new();
        write(&mut b, &Req::Data(vec![3; 8])).unwrap();
        let mut r = &b[..];
        assert_eq!(read::<Req>(&mut r).unwrap(), Some(Req::Data(vec![3; 8])));
        assert_eq!(read::<Req>(&mut r).unwrap(), None);
        for cut in 1..b.len() {
            assert!(read::<Req>(&mut &b[..cut]).is_err());
        }
        assert!(read::<Req>(&mut &(MAX_FRAME as u32 + 1).to_le_bytes()[..]).is_err());
        assert!(check_frame_len(MAX_FRAME).is_some());
        assert!(check_frame_len(MAX_FRAME + 1).is_none());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn prove_frame_len_cap_enforced() {
        let len_bytes: [u8; 4] = kani::any();
        let n = u32::from_le_bytes(len_bytes) as usize;
        match decode_frame_len(len_bytes) {
            Some(v) => {
                assert_eq!(v, n);
                assert!(v <= MAX_FRAME);
                assert_eq!(check_frame_len(v), Some(len_bytes));
            }
            None => {
                assert!(n > MAX_FRAME);
            }
        }

        let raw_len: usize = kani::any();
        match check_frame_len(raw_len) {
            Some(hdr) => {
                assert!(raw_len <= MAX_FRAME);
                assert_eq!(decode_frame_len(hdr), Some(raw_len));
            }
            None => {
                assert!(raw_len > MAX_FRAME);
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_frame_read_rejects_oversize_header_before_alloc() {
        let len_bytes: [u8; 4] = kani::any();
        let n = u32::from_le_bytes(len_bytes) as usize;
        kani::assume(n > MAX_FRAME);
        let mut r: &[u8] = &len_bytes;
        match read::<crate::browse::Req>(&mut r) {
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::InvalidData),
            Ok(_) => panic!("oversized header must fail"),
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_frame_read_empty_and_short_header() {
        let mut empty: &[u8] = &[];
        assert!(matches!(read::<crate::browse::Req>(&mut empty), Ok(None)));

        let buf: [u8; 3] = kani::any();
        let len: usize = kani::any();
        kani::assume(len >= 1 && len <= 3);
        let mut short = &buf[..len];
        match read::<crate::browse::Req>(&mut short) {
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::UnexpectedEof),
            Ok(_) => panic!("short header must fail"),
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_frame_read_bounded_no_panic() {
        let buf: [u8; 5] = kani::any();
        let total: usize = kani::any();
        kani::assume(total <= buf.len());
        if total >= 4 {
            let declared = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            kani::assume(declared <= 1);
        }
        let mut r = &buf[..total];
        if let Ok(Some(req)) = read::<crate::browse::Req>(&mut r) {
            assert_eq!(req, crate::browse::Req::Query);
        }
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn prove_frame_roundtrip_browse_and_render_header() {
        let req = crate::browse::Req::Query;
        let Ok(body) = postcard::to_stdvec(&req) else {
            panic!("Query serializes");
        };
        let Some(hdr) = check_frame_len(body.len()) else {
            panic!("Query fits MAX_FRAME");
        };
        assert_eq!(decode_frame_len(hdr), Some(body.len()));
        let Ok((back, rest)) = postcard::take_from_bytes::<crate::browse::Req>(&body) else {
            panic!("Query deserializes");
        };
        assert!(rest.is_empty());
        assert_eq!(back, req);

        let ev = crate::render::Ev::Sheet(kani::any());
        let Ok(ev_body) = postcard::to_stdvec(&ev) else {
            panic!("Sheet serializes");
        };
        assert!(check_frame_len(ev_body.len()).is_some());
    }
}
