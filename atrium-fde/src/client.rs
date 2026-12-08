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
        let frame_len = 2usize
            .checked_add(body.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "frame overflow"))?;
        if frame_len > MAX_FRAME {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "request too large"));
        }
        self.stream.write_all(&(frame_len as u32).to_le_bytes())?;
        self.stream.write_all(&opcode.to_le_bytes())?;
        self.stream.write_all(body)?;
        self.stream.flush()?;

        let mut len_b = [0u8; 4];
        self.stream.read_exact(&mut len_b)?;
        let n = u32::from_le_bytes(len_b) as usize;
        if !(1..=MAX_FRAME).contains(&n) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad reply length"));
        }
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
        let mut r = WireRd::new(&rep);
        let active = r.u8()? != 0;
        let enc_suite = r.u8()?;
        let nvols = r.u8()?;
        let exported = r.u8()? != 0;
        let flags = r.u32()?;
        let mut fde_key_id = [0u8; 16];
        fde_key_id.copy_from_slice(r.exact(16)?);
        let mode = r.str(64)?;
        let has_stored_mk = r.u8()? != 0;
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

    pub fn import_once(&mut self) -> io::Result<bool> {
        let (st, rep) = self.call(op::FDE_IMPORT, &[])?;
        if st == status::EXISTS {
            return Ok(false);
        }
        Self::expect_ok(st, "FDE_IMPORT")?;
        if rep.len() != 21 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "bad FDE_IMPORT reply"));
        }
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
        put_bytes(&mut req, hdr_raw);
        put_bytes(&mut req, pin);
        req.extend_from_slice(signer_x);
        req.extend_from_slice(signer_y);
        req.push(u8::from(pcr7_bound));
        let (st, rep) = self.call(op::FDE_SET_PIN, &req)?;
        Self::expect_ok(st, "FDE_SET_PIN")?;
        let mut r = WireRd::new(&rep);
        let out = r.bytes(FDE_HDR_SIZE)?.to_vec();
        r.end()?;
        Ok(out)
    }

    pub fn clear_pin(
        &mut self,
        hdr_raw: &[u8],
        signer_x: &[u8; 32],
        signer_y: &[u8; 32],
        pcr7_bound: bool,
    ) -> io::Result<Vec<u8>> {
        let mut req = Vec::with_capacity(FDE_HDR_SIZE + 72);
        put_bytes(&mut req, hdr_raw);
        req.extend_from_slice(signer_x);
        req.extend_from_slice(signer_y);
        req.push(u8::from(pcr7_bound));
        let (st, rep) = self.call(op::FDE_CLEAR_PIN, &req)?;
        Self::expect_ok(st, "FDE_CLEAR_PIN")?;
        let mut r = WireRd::new(&rep);
        let out = r.bytes(FDE_HDR_SIZE)?.to_vec();
        r.end()?;
        Ok(out)
    }

    pub fn change_passphrase(
        &mut self,
        hdr_raw: &[u8],
        passphrase: &[u8],
        mem_kib: u32,
        time: u32,
    ) -> io::Result<Vec<u8>> {
        let mut req = Zeroizing::new(Vec::with_capacity(FDE_HDR_SIZE + passphrase.len() + 16));
        put_bytes(&mut req, hdr_raw);
        put_bytes(&mut req, passphrase);
        req.extend_from_slice(&mem_kib.to_le_bytes());
        req.extend_from_slice(&time.to_le_bytes());
        let (st, rep) = self.call(op::FDE_CHANGE_PASSPHRASE, &req)?;
        Self::expect_ok(st, "FDE_CHANGE_PASSPHRASE")?;
        let mut r = WireRd::new(&rep);
        let out = r.bytes(FDE_HDR_SIZE)?.to_vec();
        r.end()?;
        Ok(out)
    }

    pub fn rotate_recovery(
        &mut self,
        hdr_raw: &[u8],
        mem_kib: u32,
        time: u32,
    ) -> io::Result<(Vec<u8>, Zeroizing<String>)> {
        let mut req = Vec::with_capacity(FDE_HDR_SIZE + 12);
        put_bytes(&mut req, hdr_raw);
        req.extend_from_slice(&mem_kib.to_le_bytes());
        req.extend_from_slice(&time.to_le_bytes());
        let (st, rep) = self.call(op::FDE_ROTATE_RECOVERY, &req)?;
        Self::expect_ok(st, "FDE_ROTATE_RECOVERY")?;
        let mut r = WireRd::new(&rep);
        let out = r.bytes(FDE_HDR_SIZE)?.to_vec();
        let code = Zeroizing::new(r.str(64)?);
        r.end()?;
        Ok((out, code))
    }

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
        put_bytes(&mut req, hdr_raw);
        req.extend_from_slice(&nv_counter.to_le_bytes());
        req.extend_from_slice(&gen_root.to_le_bytes());
        req.extend_from_slice(&gen_root_a.to_le_bytes());
        req.extend_from_slice(&gen_root_b.to_le_bytes());
        req.extend_from_slice(&gen_data.to_le_bytes());
        req.push(u8::from(bump_tpm_nv));
        let (st, rep) = self.call(op::FDE_UPDATE_HDR_MAC, &req)?;
        Self::expect_ok(st, "FDE_UPDATE_HDR_MAC")?;
        let mut r = WireRd::new(&rep);
        let new_hdr = r.bytes(FDE_HDR_SIZE)?.to_vec();
        let new_hwm = r.bytes(FDE_HWM_SIZE)?.to_vec();
        r.end()?;
        Ok((new_hdr, new_hwm))
    }
}

fn put_bytes(buf: &mut Vec<u8>, b: &[u8]) {
    buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
    buf.extend_from_slice(b);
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
