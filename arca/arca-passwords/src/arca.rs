//! Passwords' side of arcad's `PW_*` ops (arcad::proto::pw_op): one
//! connection, one request at a time. Lists come in pages and are read in
//! full up to [`MAX_ROWS`]. A shown password is read straight into a
//! [`Secret`] made before it is asked for.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use arca_store::codec::Writer;
use arcad::proto::{pw_op, status, write_request, MAX_FRAME};

use crate::{parse_list, parse_passkeys, BadAnswer, Entry, Passkey, Secret};

pub const SOCKET: &str = "/atrium/sockets/arca/arcad.sock";
/// The most rows the window reads of one list.
pub const MAX_ROWS: usize = 16_384;
/// How long a request may wait: the person may be on Sigillum's sheet.
const WAIT: Duration = Duration::from_secs(300);

#[derive(Debug)]
pub enum Fail {
    Io(io::Error),
    /// arcad's status, not OK.
    Status(u8),
    Bad(BadAnswer),
    /// No memory for the password.
    NoMemory,
}

impl Fail {
    /// For the status bar.
    pub fn words(&self) -> String {
        match self {
            Fail::Io(e) => format!("Arca isn't answering ({e})"),
            Fail::Status(status::LOCKED) => "Arca is locked".into(),
            Fail::Status(status::DENIED) => "not allowed, or it is gone".into(),
            Fail::Status(status::NEEDS_VERIFICATION) => "you didn't confirm it".into(),
            Fail::Status(status::UNSUPPORTED) => "Passwords works in the Personal persona only for now".into(),
            Fail::Status(status::UNKNOWN_PEER) => "Arca doesn't know this copy of Passwords".into(),
            Fail::Status(status::MALFORMED) => "Arca refused that site or account".into(),
            Fail::Status(status::FULL) => "Arca is full".into(),
            Fail::Status(s) => format!("Arca said no ({s})"),
            Fail::Bad(_) => "Arca's answer didn't read".into(),
            Fail::NoMemory => "out of memory".into(),
        }
    }
}

pub struct Arca<S> {
    s: S,
}

impl Arca<UnixStream> {
    pub fn connect() -> io::Result<Arca<UnixStream>> {
        let s = UnixStream::connect(SOCKET)?;
        s.set_read_timeout(Some(WAIT))?;
        s.set_write_timeout(Some(Duration::from_secs(10)))?;
        Ok(Arca { s })
    }
}

impl<S: Read + Write> Arca<S> {
    pub fn over(s: S) -> Arca<S> {
        Arca { s }
    }

    /// The reply's status and body length, bounded by one frame.
    fn header(&mut self) -> Result<(u8, usize), Fail> {
        let mut len = [0u8; 4];
        self.s.read_exact(&mut len).map_err(Fail::Io)?;
        let n = usize::try_from(u32::from_le_bytes(len)).unwrap_or(usize::MAX);
        if n == 0 || n > MAX_FRAME {
            return Err(Fail::Io(io::Error::new(io::ErrorKind::InvalidData, "frame length")));
        }
        let mut st = [0u8; 1];
        self.s.read_exact(&mut st).map_err(Fail::Io)?;
        Ok((st[0], n - 1))
    }

    /// A reply with no secret in it.
    fn call(&mut self, op: u16, body: &[u8]) -> Result<Vec<u8>, Fail> {
        write_request(&mut self.s, op, body).map_err(Fail::Io)?;
        let (st, n) = self.header()?;
        let mut b = vec![0u8; n];
        self.s.read_exact(&mut b).map_err(Fail::Io)?;
        if st != status::OK {
            return Err(Fail::Status(st));
        }
        Ok(b)
    }

    /// Every page, each asked for after the last row of the one before
    /// (`key` is the row's `(u64, id)` arcad orders by).
    fn pages<T>(&mut self, op: u16, parse: fn(&[u8]) -> Result<(Vec<T>, bool), BadAnswer>, key: fn(&T) -> (u64, [u8; 16])) -> Result<(Vec<T>, bool), Fail> {
        let mut all: Vec<T> = Vec::new();
        loop {
            let after = all.last().map(|t| {
                let (k, id) = key(t);
                [k.to_le_bytes().as_slice(), &id].concat()
            });
            let (page, more) = parse(&self.call(op, after.as_deref().unwrap_or(&[]))?).map_err(Fail::Bad)?;
            // Each page must go on from the last: a peer that answers the
            // same rows again would keep this loop going.
            if let (Some(prev), Some(first)) = (all.last(), page.first()) {
                if key(first) <= key(prev) {
                    return Err(Fail::Bad(BadAnswer::Short));
                }
            }
            let got = page.len();
            all.extend(page);
            if !more {
                return Ok((all, false));
            }
            if got == 0 || all.len() >= MAX_ROWS {
                all.truncate(MAX_ROWS);
                return Ok((all, true));
            }
        }
    }

    pub fn list(&mut self) -> Result<(Vec<Entry>, bool), Fail> {
        self.pages(pw_op::PW_LIST, parse_list, |e| (e.created, e.id))
    }

    pub fn deleted(&mut self) -> Result<(Vec<Entry>, bool), Fail> {
        self.pages(pw_op::PW_DELETED, parse_list, |e| (e.updated, e.id))
    }

    pub fn passkeys(&mut self) -> Result<(Vec<Passkey>, bool), Fail> {
        self.pages(pw_op::PW_PASSKEYS, parse_passkeys, |p| (p.created, p.id))
    }

    /// The password, after the person said yes on Sigillum's sheet.
    pub fn reveal(&mut self, id: &[u8; 16]) -> Result<Secret, Fail> {
        let mut buf = Secret::zeroed(pw_op::MAX_VALUE).ok_or(Fail::NoMemory)?;
        write_request(&mut self.s, pw_op::PW_REVEAL, id).map_err(Fail::Io)?;
        let (st, n) = self.header()?;
        if st != status::OK {
            // A refusal carries no body; anything else is a broken peer.
            if n != 0 {
                return Err(Fail::Bad(BadAnswer::Short));
            }
            return Err(Fail::Status(st));
        }
        if n == 0 || n > pw_op::MAX_VALUE {
            return Err(Fail::Bad(BadAnswer::TooMany));
        }
        self.s.read_exact(&mut buf.as_mut()[..n]).map_err(Fail::Io)?;
        Secret::from_slice(&buf.as_ref()[..n]).ok_or(Fail::NoMemory)
    }

    pub fn delete(&mut self, id: &[u8; 16]) -> Result<(), Fail> {
        self.call(pw_op::PW_DELETE, id).map(drop)
    }

    pub fn restore(&mut self, id: &[u8; 16]) -> Result<(), Fail> {
        self.call(pw_op::PW_RESTORE, id).map(drop)
    }

    pub fn delete_passkey(&mut self, id: &[u8; 16]) -> Result<(), Fail> {
        self.call(pw_op::PW_DELETE_PASSKEY, id).map(drop)
    }

    /// A new sign-in (`id` None) or a change to one; `strong` has Arca make
    /// a new password (always, for a new one). Typed passwords wait for
    /// Arca's own credential field.
    pub fn set(&mut self, id: Option<&[u8; 16]>, site: &str, account: &str, strong: bool) -> Result<[u8; 16], Fail> {
        let mut w = Writer::new();
        match id {
            None => w.u8(1),
            Some(id) => {
                w.u8(0);
                w.raw(id);
            }
        }
        w.str(site);
        w.str(account);
        w.u8(if strong || id.is_none() { 2 } else { 0 });
        let b = self.call(pw_op::PW_SET, &w.buf)?;
        b.as_slice().try_into().map_err(|_| Fail::Bad(BadAnswer::Short))
    }
}
