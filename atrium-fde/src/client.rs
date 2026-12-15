//! Thin Arca IPC client for `fde_op` (`0xE0..=0xE6`).
//!
//! Never reads `arcad` private internals and zeroes sensitive buffers on drop.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use atrium_tpm::fde::{FDE_HDR_SIZE, FDE_HWM_SIZE};
use zeroize::Zeroizing;

pub const DEFAULT_ARCA_SOCKET: &str = "/atrium/sockets/arca/arcad.sock";
const MAX_FRAME: usize = 64 * 1024;

pub mod op {
    pub const FDE_STATUS: u16 = 0xE0;
    pub const FDE_IMPORT: u16 = 0xE1;
    pub const FDE_SET_PIN: u16 = 0xE2;
    pub const FDE_CLEAR_PIN: u16 = 0xE3;
    pub const FDE_CHANGE_PASSPHRASE: u16 = 0xE4;
    pub const FDE_ROTATE_RECOVERY: u16 = 0xE5;
    pub const FDE_UPDATE_HDR_MAC: u16 = 0xE6;
}

pub mod status {
    pub const OK: u8 = 0;
    pub const DENIED: u8 = 1;
    pub const LOCKED: u8 = 2;
    pub const MALFORMED: u8 = 4;
    pub const EXISTS: u8 = 10;
    pub const UNSUPPORTED: u8 = 12;
    pub const NO_STORE: u8 = 13;
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FdeArcaStatus {
    pub active: bool,
    pub enc_suite: u8,
    pub nvols: u8,
    pub exported: bool,
    pub flags: u32,
    pub fde_key_id: [u8; 16],
    pub mode: String,
    pub has_stored_mk: bool,
}

pub struct ArcaFdeClient {
    stream: UnixStream,
}

impl ArcaFdeClient {
    pub fn connect(sock: impl AsRef<Path>) -> io::Result<Self> {
        let stream = UnixStream::connect(sock)?;
        stream.set_read_timeout(Some(Duration::from_secs(30)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        Ok(Self { stream })
    }

    pub fn connect_default() -> io::Result<Self> {
        let p = std::env::var("ARCA_SOCKET").unwrap_or_else(|_| DEFAULT_ARCA_SOCKET.to_string());
        Self::connect(p)
    }

    fn call(&mut self, opcode: u16, body: &[u8]) -> io::Result<(u8, Zeroizing<Vec<u8>>)> {
        let frame_len = validate_frame_len(
            2usize
                .checked_add(body.len())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame overflow"))?,
        )
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        self.stream.write_all(&(frame_len as u32).to_le_bytes())?;
        self.stream.write_all(&opcode.to_le_bytes())?;
        self.stream.write_all(body)?;
        self.stream.flush()?;

        let mut len_b = [0u8; 4];
        self.stream.read_exact(&mut len_b)?;
        let n = validate_frame_len(u32::from_le_bytes(len_b) as usize)?;
        let mut st = [0u8; 1];
        self.stream.read_exact(&mut st)?;
        let mut rep = Zeroizing::new(vec![0u8; n - 1]);
        self.stream.read_exact(&mut rep)?;
        Ok((st[0], rep))
    }

    fn expect_ok(st: u8, what: &str) -> io::Result<()> {
        if st == status::OK {
            Ok(())
        } else {
            Err(io::Error::other(format!("{what}: arcad returned status {st}")))
        }
    }

    pub fn status(&mut self) -> io::Result<FdeArcaStatus> {
        let (st, rep) = self.call(op::FDE_STATUS, &[])?;
        Self::expect_ok(st, "FDE_STATUS")?;
        decode_status_reply(&rep)
    }

    pub fn import_once(&mut self) -> io::Result<bool> {
        let (st, rep) = self.call(op::FDE_IMPORT, &[])?;
        if st == status::EXISTS {
            return Ok(false);
        }
        Self::expect_ok(st, "FDE_IMPORT")?;
        decode_import_reply(&rep)?;
        Ok(true)
    }

    pub fn set_pin(
        &mut self,
        hdr_raw: &[u8],
        pin: &[u8],
        signer_x: &[u8; 32],
        signer_y: &[u8; 32],
        pcr7_bound: bool,
    ) -> io::Result<Vec<u8>> {
        let mut req = Zeroizing::new(Vec::with_capacity(FDE_HDR_SIZE + pin.len() + 80));
        put_bytes(&mut req, hdr_raw)?;
        put_bytes(&mut req, pin)?;
        req.extend_from_slice(signer_x);
        req.extend_from_slice(signer_y);
        req.push(u8::from(pcr7_bound));
        let (st, rep) = self.call(op::FDE_SET_PIN, &req)?;
        Self::expect_ok(st, "FDE_SET_PIN")?;
        decode_hdr_reply(&rep)
    }

    pub fn clear_pin(
        &mut self,
        hdr_raw: &[u8],
        signer_x: &[u8; 32],
        signer_y: &[u8; 32],
        pcr7_bound: bool,
    ) -> io::Result<Vec<u8>> {
        let mut req = Vec::with_capacity(FDE_HDR_SIZE + 72);
        put_bytes(&mut req, hdr_raw)?;
        req.extend_from_slice(signer_x);
        req.extend_from_slice(signer_y);
        req.push(u8::from(pcr7_bound));
        let (st, rep) = self.call(op::FDE_CLEAR_PIN, &req)?;
        Self::expect_ok(st, "FDE_CLEAR_PIN")?;
        decode_hdr_reply(&rep)
    }

    pub fn change_passphrase(
        &mut self,
        hdr_raw: &[u8],
        passphrase: &[u8],
        mem_kib: u32,
        time: u32,
    ) -> io::Result<Vec<u8>> {
        let mut req = Zeroizing::new(Vec::with_capacity(FDE_HDR_SIZE + passphrase.len() + 16));
        put_bytes(&mut req, hdr_raw)?;
        put_bytes(&mut req, passphrase)?;
        req.extend_from_slice(&mem_kib.to_le_bytes());
        req.extend_from_slice(&time.to_le_bytes());
        let (st, rep) = self.call(op::FDE_CHANGE_PASSPHRASE, &req)?;
        Self::expect_ok(st, "FDE_CHANGE_PASSPHRASE")?;
        decode_hdr_reply(&rep)
    }

    pub fn rotate_recovery(
        &mut self,
        hdr_raw: &[u8],
        mem_kib: u32,
        time: u32,
    ) -> io::Result<(Vec<u8>, Zeroizing<String>)> {
        let mut req = Vec::with_capacity(FDE_HDR_SIZE + 12);
        put_bytes(&mut req, hdr_raw)?;
        req.extend_from_slice(&mem_kib.to_le_bytes());
        req.extend_from_slice(&time.to_le_bytes());
        let (st, rep) = self.call(op::FDE_ROTATE_RECOVERY, &req)?;
        Self::expect_ok(st, "FDE_ROTATE_RECOVERY")?;
        decode_rotate_recovery_reply(&rep)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_hdr_mac(
        &mut self,
        hdr_raw: &[u8],
        nv_counter: u64,
        gen_root: u64,
        gen_root_a: u64,
        gen_root_b: u64,
        gen_data: u64,
        bump_tpm_nv: bool,
    ) -> io::Result<(Vec<u8>, Vec<u8>)> {
        let mut req = Vec::with_capacity(FDE_HDR_SIZE + 48);
        put_bytes(&mut req, hdr_raw)?;
        req.extend_from_slice(&nv_counter.to_le_bytes());
        req.extend_from_slice(&gen_root.to_le_bytes());
        req.extend_from_slice(&gen_root_a.to_le_bytes());
        req.extend_from_slice(&gen_root_b.to_le_bytes());
        req.extend_from_slice(&gen_data.to_le_bytes());
        req.push(u8::from(bump_tpm_nv));
        let (st, rep) = self.call(op::FDE_UPDATE_HDR_MAC, &req)?;
        Self::expect_ok(st, "FDE_UPDATE_HDR_MAC")?;
        decode_update_hdr_mac_reply(&rep)
    }
}

/// Validate an Arca IPC frame length (`1..=MAX_FRAME`).
pub fn validate_frame_len(n: usize) -> io::Result<usize> {
    if !(1..=MAX_FRAME).contains(&n) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad frame length"));
    }
    Ok(n)
}

/// Decode a `FDE_STATUS` reply body into [`FdeArcaStatus`], failing closed on
/// truncated, trailing, or non-boolean fields.
pub fn decode_status_reply(rep: &[u8]) -> io::Result<FdeArcaStatus> {
    let mut r = WireRd::new(rep);
    let active = r.bool_u8()?;
    let enc_suite = r.u8()?;
    let nvols = r.u8()?;
    let exported = r.bool_u8()?;
    let flags = r.u32()?;
    let mut fde_key_id = [0u8; 16];
    fde_key_id.copy_from_slice(r.exact(16)?);
    let mode = r.str(64)?;
    let has_stored_mk = r.bool_u8()?;
    r.end()?;
    Ok(FdeArcaStatus {
        active,
        enc_suite,
        nvols,
        exported,
        flags,
        fde_key_id,
        mode,
        has_stored_mk,
    })
}

/// Validate a `FDE_IMPORT` reply body (`16-byte key_id + 1-byte suite + 4-byte flags`).
pub fn decode_import_reply(rep: &[u8]) -> io::Result<()> {
    if rep.len() != 21 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bad FDE_IMPORT reply"));
    }
    Ok(())
}

/// Decode a reply containing an exact `FDE_HDR_SIZE` length-prefixed header.
pub fn decode_hdr_reply(rep: &[u8]) -> io::Result<Vec<u8>> {
    let mut r = WireRd::new(rep);
    let out = r.exact_bytes(FDE_HDR_SIZE)?.to_vec();
    r.end()?;
    Ok(out)
}

/// Decode a `FDE_ROTATE_RECOVERY` reply (`exact FDE_HDR_SIZE` + recovery string `<= 64`).
pub fn decode_rotate_recovery_reply(rep: &[u8]) -> io::Result<(Vec<u8>, Zeroizing<String>)> {
    let mut r = WireRd::new(rep);
    let out = r.exact_bytes(FDE_HDR_SIZE)?.to_vec();
    let code = Zeroizing::new(r.str(64)?);
    r.end()?;
    Ok((out, code))
}

/// Decode a `FDE_UPDATE_HDR_MAC` reply (`exact FDE_HDR_SIZE` + `exact FDE_HWM_SIZE`).
pub fn decode_update_hdr_mac_reply(rep: &[u8]) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut r = WireRd::new(rep);
    let new_hdr = r.exact_bytes(FDE_HDR_SIZE)?.to_vec();
    let new_hwm = r.exact_bytes(FDE_HWM_SIZE)?.to_vec();
    r.end()?;
    Ok((new_hdr, new_hwm))
}

fn put_bytes(buf: &mut Vec<u8>, b: &[u8]) -> io::Result<()> {
    let len = u32::try_from(b.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "wire field too large"))?;
    buf.extend_from_slice(&len.to_le_bytes());
    buf.extend_from_slice(b);
    Ok(())
}

struct WireRd<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> WireRd<'a> {
    fn new(b: &'a [u8]) -> Self {
        Self { b, p: 0 }
    }
    fn exact(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let end = self
            .p
            .checked_add(n)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "overflow"))?;
        if end > self.b.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated wire"));
        }
        let s = &self.b[self.p..end];
        self.p = end;
        Ok(s)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.exact(1)?[0])
    }
    fn bool_u8(&mut self) -> io::Result<bool> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(io::Error::new(io::ErrorKind::InvalidData, "non-boolean byte")),
        }
    }
    fn u32(&mut self) -> io::Result<u32> {
        let s = self.exact(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn bytes(&mut self, cap: usize) -> io::Result<&'a [u8]> {
        let n = self.u32()? as usize;
        if n > cap {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "wire cap exceeded"));
        }
        self.exact(n)
    }
    fn exact_bytes(&mut self, expected: usize) -> io::Result<&'a [u8]> {
        let n = self.u32()? as usize;
        if n != expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "wire length mismatch",
            ));
        }
        self.exact(n)
    }
    fn str(&mut self, cap: usize) -> io::Result<String> {
        let b = self.bytes(cap)?;
        std::str::from_utf8(b)
            .map(str::to_string)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid UTF-8"))
    }
    fn end(&self) -> io::Result<()> {
        if self.p == self.b.len() {
            Ok(())
        } else {
            Err(io::Error::new(io::ErrorKind::InvalidData, "trailing bytes"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_reply_roundtrip_and_rejects_bad_bool_and_trailing_bytes() {
        let mut rep = vec![
            1, // active
            2, // enc_suite
            1, // nvols
            0, // exported
        ];
        rep.extend_from_slice(&0x1234_5678u32.to_le_bytes()); // flags
        rep.extend_from_slice(&[0xAB; 16]); // fde_key_id
        put_bytes(&mut rep, b"tpm-pin").unwrap();
        rep.push(1); // has_stored_mk

        let st = decode_status_reply(&rep).unwrap();
        assert!(st.active);
        assert_eq!(st.enc_suite, 2);
        assert_eq!(st.nvols, 1);
        assert!(!st.exported);
        assert_eq!(st.flags, 0x1234_5678);
        assert_eq!(st.fde_key_id, [0xAB; 16]);
        assert_eq!(st.mode, "tpm-pin");
        assert!(st.has_stored_mk);

        // Positive control: non-0/1 boolean byte must be rejected.
        let mut bad_bool = rep.clone();
        bad_bool[0] = 2;
        assert!(decode_status_reply(&bad_bool).is_err());

        // Trailing bytes rejected.
        let mut trailing = rep.clone();
        trailing.push(0);
        assert!(decode_status_reply(&trailing).is_err());

        // Truncated rejected.
        assert!(decode_status_reply(&rep[..rep.len() - 1]).is_err());
    }

    #[test]
    fn hdr_and_hwm_replies_require_exact_sizes() {
        let hdr = vec![0x11u8; FDE_HDR_SIZE];
        let mut ok_hdr = Vec::new();
        put_bytes(&mut ok_hdr, &hdr).unwrap();
        assert_eq!(decode_hdr_reply(&ok_hdr).unwrap(), hdr);

        // Positive control: truncated length-prefixed header (< FDE_HDR_SIZE) must fail.
        let mut short_hdr = Vec::new();
        put_bytes(&mut short_hdr, &[0x11u8; 16]).unwrap();
        assert!(decode_hdr_reply(&short_hdr).is_err());

        // Rotate recovery requires exact FDE_HDR_SIZE + <= 64 byte code.
        let mut ok_rot = ok_hdr.clone();
        put_bytes(&mut ok_rot, b"AAAAA-BBBBB").unwrap();
        let (got_hdr, got_code) = decode_rotate_recovery_reply(&ok_rot).unwrap();
        assert_eq!(got_hdr, hdr);
        assert_eq!(&*got_code, "AAAAA-BBBBB");

        let mut short_rot = short_hdr.clone();
        put_bytes(&mut short_rot, b"AAAAA-BBBBB").unwrap();
        assert!(decode_rotate_recovery_reply(&short_rot).is_err());

        // Update HWM requires exact FDE_HDR_SIZE and exact FDE_HWM_SIZE.
        let hwm = vec![0x22u8; FDE_HWM_SIZE];
        let mut ok_hwm = ok_hdr.clone();
        put_bytes(&mut ok_hwm, &hwm).unwrap();
        let (got_h, got_w) = decode_update_hdr_mac_reply(&ok_hwm).unwrap();
        assert_eq!(got_h, hdr);
        assert_eq!(got_w, hwm);

        let mut short_hwm = ok_hdr;
        put_bytes(&mut short_hwm, &[0x22u8; 32]).unwrap();
        assert!(decode_update_hdr_mac_reply(&short_hwm).is_err());
    }
}
