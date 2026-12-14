//! btsnoop trace files (datalink 1002, "HCI UART (H4)"), the format
//! Wireshark and Android's tools read.
//!
//! Used for recorded-trace tests (a trace from Rootcanal + Bumble is replayed
//! through the parsers on any host, no controller needed) and for the dev-only
//! HCI log. The writer zeroes key material before it reaches the file
//! (spec §7: HCI logs never carry keys).

use crate::h4::{Frame, Kind};
use std::io::{self, Read, Write};

const MAGIC: &[u8; 8] = b"btsnoop\0";
const VERSION: u32 = 1;
const DATALINK_H4: u32 = 1002;
/// Microseconds from 0000-01-01 to 1970-01-01, as btsnoop counts time.
const EPOCH_DELTA_US: i64 = 0x00dc_ddb3_0f2f_8000;
/// A record larger than this is refused by the reader (an H4 frame is at most
/// 1 + 4 + 64 KiB even with an unbounded ACL length field).
const MAX_RECORD: u32 = 70_000;

/// Which way a packet went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    HostToController,
    ControllerToHost,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub direction: Direction,
    /// Microseconds since the Unix epoch.
    pub unix_us: i64,
    pub frame: Frame,
}

pub struct Writer<W: Write> {
    out: W,
}

/// Encodes a 24-byte btsnoop record header for `frame_len` bytes.
fn encode_record_header(
    direction: Direction,
    kind: Kind,
    frame_len: usize,
    unix_us: i64,
) -> io::Result<[u8; 24]> {
    let len = u32::try_from(frame_len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "btsnoop frame too large"))?;
    let ts = unix_us
        .checked_add(EPOCH_DELTA_US)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "btsnoop timestamp out of range"))?;
    let mut flags: u32 = match direction {
        Direction::HostToController => 0,
        Direction::ControllerToHost => 1,
    };
    if matches!(kind, Kind::Command | Kind::Event) {
        flags |= 2;
    }
    let mut hdr = [0u8; 24];
    hdr[0..4].copy_from_slice(&len.to_be_bytes()); // original length
    hdr[4..8].copy_from_slice(&len.to_be_bytes()); // included length
    hdr[8..12].copy_from_slice(&flags.to_be_bytes());
    // hdr[12..16] cumulative drops = 0
    hdr[16..24].copy_from_slice(&ts.to_be_bytes());
    Ok(hdr)
}

impl<W: Write> Writer<W> {
    pub fn new(mut out: W) -> io::Result<Writer<W>> {
        out.write_all(MAGIC)?;
        out.write_all(&VERSION.to_be_bytes())?;
        out.write_all(&DATALINK_H4.to_be_bytes())?;
        Ok(Writer { out })
    }

    /// Writes one record, with key material zeroed (see [`redact`]).
    pub fn write(&mut self, r: &Record) -> io::Result<()> {
        let mut bytes = r.frame.to_bytes();
        redact(&mut bytes);
        let hdr = encode_record_header(r.direction, r.frame.kind, bytes.len(), r.unix_us)?;
        self.out.write_all(&hdr)?;
        self.out.write_all(&bytes)
    }

    pub fn into_inner(self) -> W {
        self.out
    }
}

fn read_exact_or_eof<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..])? {
            0 if got == 0 => return Ok(false),
            0 => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated btsnoop record")),
            n => got += n,
        }
    }
    Ok(true)
}

fn btsnoop_invalid_data(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Validates a 16-byte btsnoop file header (magic + H4 datalink).
fn parse_file_header(hdr: &[u8; 16]) -> io::Result<()> {
    if &hdr[..8] != MAGIC {
        return Err(btsnoop_invalid_data("not a btsnoop file"));
    }
    if u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) != DATALINK_H4 {
        return Err(btsnoop_invalid_data("btsnoop datalink is not H4 (1002)"));
    }
    Ok(())
}

/// Validates a 24-byte btsnoop record header, returning `(included_len, direction, unix_us)`.
fn parse_record_header(rec: &[u8; 24]) -> io::Result<(u32, Direction, i64)> {
    let incl = u32::from_be_bytes([rec[4], rec[5], rec[6], rec[7]]);
    if incl > MAX_RECORD {
        return Err(btsnoop_invalid_data("btsnoop record too large"));
    }
    let flags = u32::from_be_bytes([rec[8], rec[9], rec[10], rec[11]]);
    let ts = i64::from_be_bytes([rec[16], rec[17], rec[18], rec[19], rec[20], rec[21], rec[22], rec[23]]);
    let unix_us = ts
        .checked_sub(EPOCH_DELTA_US)
        .ok_or_else(|| btsnoop_invalid_data("btsnoop timestamp out of range"))?;
    let direction = if flags & 1 == 0 {
        Direction::HostToController
    } else {
        Direction::ControllerToHost
    };
    Ok((incl, direction, unix_us))
}

/// Reads every record of a btsnoop file. Each record's bytes must be one
/// well-formed H4 frame ([`Frame::parse`]).
pub fn read_all<R: Read>(mut r: R) -> io::Result<Vec<Record>> {
    let mut hdr = [0u8; 16];
    r.read_exact(&mut hdr)?;
    parse_file_header(&hdr)?;
    let mut out = Vec::new();
    let mut rec = [0u8; 24];
    while read_exact_or_eof(&mut r, &mut rec)? {
        let (incl, direction, unix_us) = parse_record_header(&rec)?;
        let mut data = vec![0u8; incl as usize];
        r.read_exact(&mut data)?;
        let frame = Frame::parse(&data)
            .map_err(|e| btsnoop_invalid_data(&format!("btsnoop record: {e}")))?;
        out.push(Record { direction, unix_us, frame });
    }
    Ok(out)
}

/// Zeroes key material in an H4 frame (type byte included), in place:
/// PIN codes and link keys (BR/EDR), LTKs and IRKs (LE), and LE Encrypt's
/// key. Unknown or short packets are left alone.
pub fn redact(h4: &mut [u8]) {
    fn zero(b: &mut [u8], from: usize, len: usize) {
        if let Some(s) = from.checked_add(len).and_then(|end| b.get_mut(from..end)) {
            s.fill(0);
        }
    }
    match h4.first() {
        Some(0x01) if h4.len() >= 4 => {
            let op = u16::from_le_bytes([h4[1], h4[2]]);
            let p = 4; // parameters start after type, opcode, length
            match op {
                0x040B => zero(h4, p + 6, 16),     // Link_Key_Request_Reply: bdaddr, key
                0x040D => zero(h4, p + 7, 16),     // PIN_Code_Request_Reply: bdaddr, len, pin
                0x2017 => zero(h4, p, 16),         // LE_Encrypt: key, plaintext
                0x2019 => zero(h4, p + 12, 16),    // LE_Enable_Encryption: handle, rand, ediv, ltk
                0x201A => zero(h4, p + 2, 16),     // LE_Long_Term_Key_Request_Reply: handle, ltk
                0x2027 => zero(h4, p + 7, 32),     // LE_Add_Device_To_Resolving_List: type, addr, peer irk, local irk
                _ => {}
            }
        }
        Some(0x04) if h4.len() >= 3 => {
            if h4[1] == 0x18 {
                zero(h4, 3 + 6, 16); // Link_Key_Notification: bdaddr, key, type
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let recs = vec![
            Record {
                direction: Direction::HostToController,
                unix_us: 1_762_538_000_000_000,
                frame: Frame::parse(&[0x01, 0x03, 0x0c, 0x00]).unwrap(),
            },
            Record {
                direction: Direction::ControllerToHost,
                unix_us: 1_762_538_000_000_123,
                frame: Frame::parse(&[0x04, 0x0e, 0x04, 0x01, 0x03, 0x0c, 0x00]).unwrap(),
            },
        ];
        let mut w = Writer::new(Vec::new()).unwrap();
        for r in &recs {
            w.write(r).unwrap();
        }
        assert_eq!(read_all(&w.into_inner()[..]).unwrap(), recs);
    }

    #[test]
    fn keys_never_reach_the_file() {
        // Link_Key_Notification with a key of 0xAA bytes.
        let mut ev = vec![0x04, 0x18, 23];
        ev.extend_from_slice(&[1, 2, 3, 4, 5, 6]);
        ev.extend_from_slice(&[0xAA; 16]);
        ev.push(0x07);
        // LE_Long_Term_Key_Request_Reply with an LTK of 0xBB bytes.
        let mut cmd = vec![0x01, 0x1A, 0x20, 18, 0x40, 0x00];
        cmd.extend_from_slice(&[0xBB; 16]);
        let mut w = Writer::new(Vec::new()).unwrap();
        for (d, b) in [(Direction::ControllerToHost, &ev), (Direction::HostToController, &cmd)] {
            w.write(&Record { direction: d, unix_us: 0, frame: Frame::parse(b).unwrap() }).unwrap();
        }
        let file = w.into_inner();
        assert!(!file.windows(4).any(|x| x == [0xAA; 4] || x == [0xBB; 4]));
        let back = read_all(&file[..]).unwrap();
        assert_eq!(back[0].frame.packet[2..8], [1, 2, 3, 4, 5, 6]); // address kept
        assert_eq!(back[0].frame.packet[24], 0x07); // key type kept
    }

    #[test]
    fn refuses_garbage() {
        assert!(read_all(&b"notsnoop00000000"[..]).is_err());
        let mut w = Writer::new(Vec::new()).unwrap().into_inner();
        w.extend_from_slice(&[0, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]); // huge included length
        w.extend_from_slice(&[0; 16]);
        assert!(read_all(&w[..]).is_err());
    }

    #[test]
    fn refuses_timestamp_overflow() {
        let mut w = Writer::new(Vec::new()).unwrap();
        let frame = Frame::parse(&[0x01, 0x03, 0x0c, 0x00]).unwrap();
        let err = w.write(&Record {
            direction: Direction::HostToController,
            unix_us: i64::MAX,
            frame: frame.clone(),
        });
        assert!(err.is_err());

        w.write(&Record {
            direction: Direction::HostToController,
            unix_us: 0,
            frame,
        })
        .unwrap();
        let mut raw = w.into_inner();
        // Overwrite the record's 8-byte timestamp (bytes 32..40) with i64::MIN.
        raw[32..40].copy_from_slice(&i64::MIN.to_be_bytes());
        assert!(read_all(&raw[..]).is_err());
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_btsnoop_file_and_record_headers_no_panic_and_bounds() {
        let hdr: [u8; 16] = kani::any();
        let hdr_res = parse_file_header(&hdr);
        if &hdr[..8] != MAGIC || u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]) != DATALINK_H4 {
            assert!(hdr_res.is_err());
        } else {
            assert!(hdr_res.is_ok());
        }

        let rec: [u8; 24] = kani::any();
        let incl = u32::from_be_bytes([rec[4], rec[5], rec[6], rec[7]]);
        let ts = i64::from_be_bytes([rec[16], rec[17], rec[18], rec[19], rec[20], rec[21], rec[22], rec[23]]);
        match parse_record_header(&rec) {
            Ok((got_incl, _, unix_us)) => {
                assert_eq!(got_incl, incl);
                assert!(got_incl <= MAX_RECORD);
                assert_eq!(unix_us.checked_add(EPOCH_DELTA_US), Some(ts));
            }
            Err(_) => {
                assert!(incl > MAX_RECORD || ts.checked_sub(EPOCH_DELTA_US).is_none());
            }
        }
    }

    #[kani::proof]
    #[kani::unwind(10)]
    fn prove_btsnoop_encode_decode_record_header_roundtrip() {
        let dir = if kani::any() {
            Direction::HostToController
        } else {
            Direction::ControllerToHost
        };
        let kind = match kani::any::<u8>() % 5 {
            0 => Kind::Command,
            1 => Kind::Acl,
            2 => Kind::Sco,
            3 => Kind::Event,
            _ => Kind::Iso,
        };
        let frame_len: usize = kani::any();
        let unix_us: i64 = kani::any();

        match encode_record_header(dir, kind, frame_len, unix_us) {
            Ok(hdr) => {
                assert!(frame_len <= u32::MAX as usize);
                assert!(unix_us.checked_add(EPOCH_DELTA_US).is_some());
                match parse_record_header(&hdr) {
                    Ok((incl, got_dir, got_us)) => {
                        assert_eq!(incl as usize, frame_len);
                        assert!(incl <= MAX_RECORD);
                        assert_eq!(got_dir, dir);
                        assert_eq!(got_us, unix_us);
                    }
                    Err(_) => {
                        assert!(frame_len > MAX_RECORD as usize);
                    }
                }
            }
            Err(_) => {
                assert!(frame_len > u32::MAX as usize || unix_us.checked_add(EPOCH_DELTA_US).is_none());
            }
        }
    }

    #[kani::proof]
    fn prove_btsnoop_redact_no_panic() {
        let mut buf: [u8; 48] = kani::any();
        let len: usize = kani::any();
        kani::assume(len <= buf.len());
        redact(&mut buf[..len]);
    }

    #[kani::proof]
    fn prove_btsnoop_redact_zeroes_key_material() {
        let mut cmd: [u8; 22] = kani::any();
        cmd[0] = 0x01;
        cmd[1] = 0x1A;
        cmd[2] = 0x20; // LE_Long_Term_Key_Request_Reply
        redact(&mut cmd);
        assert_eq!(&cmd[6..22], &[0u8; 16]);

        let mut ev: [u8; 26] = kani::any();
        ev[0] = 0x04;
        ev[1] = 0x18; // Link_Key_Notification
        redact(&mut ev);
        assert_eq!(&ev[9..25], &[0u8; 16]);
    }
}
