//! A workspace's asks of a system service (passwords.md §12.1): portcullisd
//! relays an op and its body, after the person's press, adding who is
//! asking. The service decides what a workspace may do; portcullisd only
//! knows which services take asks at all, and frames the relay.

use std::io::{self, Read, Write};

/// Services that take a workspace's asks, and their sockets.
pub const SERVICES: &[(&str, &str)] = &[("arca", "/atrium/sockets/arca/arcad.sock")];

/// arcad's relay op (`arcad::proto::ws_op::WS_ASK`).
pub const ARCA_WS_ASK: u16 = 0x110;

/// The most body bytes one ask carries, and one answer.
pub const MAX_BODY: usize = 60 * 1024;
/// The relay's frame bound (arcad's `MAX_FRAME`).
pub const MAX_FRAME: usize = 64 * 1024;

/// The socket of a service that takes asks.
pub fn socket_for(service: &str) -> Option<&'static str> {
    SERVICES.iter().find(|(n, _)| *n == service).map(|(_, s)| *s)
}

fn str_into(w: &mut Vec<u8>, s: &str) {
    w.extend_from_slice(&(s.len() as u32).to_le_bytes());
    w.extend_from_slice(s.as_bytes());
}

/// The envelope for arcad: `str user | str persona | str workspace | u16
/// op | body`. Names come from portcullisd's own records, never the asker.
pub fn arca_envelope(user: &str, persona: &str, workspace: &str, op: u16, body: &[u8]) -> Result<Vec<u8>, &'static str> {
    if body.len() > MAX_BODY {
        return Err("the ask is too long");
    }
    if [user, persona, workspace].iter().any(|s| s.is_empty() || s.len() > 64) {
        return Err("bad name");
    }
    let mut w = Vec::with_capacity(body.len() + 3 * 68 + 2);
    str_into(&mut w, user);
    str_into(&mut w, persona);
    str_into(&mut w, workspace);
    w.extend_from_slice(&op.to_le_bytes());
    w.extend_from_slice(body);
    Ok(w)
}

/// One request to arcad and its answer: `(status, body)`, the body bounded.
pub fn arca_round_trip<S: Read + Write>(s: &mut S, op: u16, body: &[u8]) -> io::Result<(u8, Vec<u8>)> {
    let n = 2 + body.len();
    if n > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "request too large"));
    }
    let mut frame = Vec::with_capacity(4 + n);
    frame.extend_from_slice(&(n as u32).to_le_bytes());
    frame.extend_from_slice(&op.to_le_bytes());
    frame.extend_from_slice(body);
    s.write_all(&frame)?;
    s.flush()?;
    let mut len = [0u8; 4];
    s.read_exact(&mut len)?;
    let n = u32::from_le_bytes(len) as usize;
    if n == 0 || n > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "answer length"));
    }
    let mut st = [0u8; 1];
    s.read_exact(&mut st)?;
    let mut b = vec![0u8; n - 1];
    s.read_exact(&mut b)?;
    if b.len() > MAX_BODY + 64 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "answer too long"));
    }
    Ok((st[0], b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_services_and_bounded_envelopes() {
        assert_eq!(socket_for("arca"), Some("/atrium/sockets/arca/arcad.sock"));
        assert_eq!(socket_for("arcad"), None);
        assert_eq!(socket_for(""), None);
        let e = arca_envelope("alice", "personal", "scratch", 0x100, b"xy").unwrap();
        assert_eq!(&e[..9], b"\x05\0\0\0alice");
        assert_eq!(&e[e.len() - 4..], b"\x00\x01xy");
        assert!(arca_envelope("alice", "personal", "scratch", 0x100, &vec![0; MAX_BODY + 1]).is_err());
        assert!(arca_envelope("", "personal", "scratch", 0x100, b"").is_err());
    }

    #[test]
    fn the_round_trip_is_framed_and_bounded() {
        struct Pipe { out: Vec<u8>, inp: std::io::Cursor<Vec<u8>> }
        impl Read for Pipe { fn read(&mut self, b: &mut [u8]) -> io::Result<usize> { self.inp.read(b) } }
        impl Write for Pipe { fn write(&mut self, b: &[u8]) -> io::Result<usize> { self.out.extend_from_slice(b); Ok(b.len()) } fn flush(&mut self) -> io::Result<()> { Ok(()) } }
        let mut p = Pipe { out: vec![], inp: std::io::Cursor::new(vec![3, 0, 0, 0, 0, b'o', b'k']) };
        assert_eq!(arca_round_trip(&mut p, 0x110, b"q").unwrap(), (0, b"ok".to_vec()));
        assert_eq!(p.out, vec![3, 0, 0, 0, 0x10, 0x01, b'q']);
        let mut huge = Pipe { out: vec![], inp: std::io::Cursor::new(((MAX_FRAME + 1) as u32).to_le_bytes().to_vec()) };
        assert!(arca_round_trip(&mut huge, 0x110, b"").is_err());
    }
}
