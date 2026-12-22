//! Album's wire (contacts.md §2): one bounded request and one reply per
//! connection, an Aqueduct envelope (`CLASS_CONTACTS`) around JSON, with
//! one deadline for each whole frame so a slow peer can't hold Album.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use aqueduct::{classes::CLASS_CONTACTS, envelope, flag, Header};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::card::{Card, Id};
use crate::store::{Error, Store, Summary};

const OP_V1: u16 = 1;
const WAIT: Duration = Duration::from_secs(2);
/// A request: one card at most, with room for JSON's escaping.
pub const MAX_REQUEST: usize = 256 << 10;
/// Ids in one GetMany, at most.
pub const MAX_GET_MANY: usize = 500;

/// GetMany's answer, kept under [`MAX_REPLY`] with room for one more card.
fn get_many(store: &Store, ids: &[Id]) -> Result<Reply, Error> {
    let room = MAX_REPLY - (256 << 10);
    let (mut cards, mut size) = (Vec::new(), 0usize);
    for (i, id) in ids.iter().enumerate() {
        if size > room {
            return Ok(Reply::Cards { cards, next: u32::try_from(i).ok() });
        }
        match store.get(*id) {
            Ok(c) => {
                size += serde_json::to_vec(&c).map_or(room, |v| v.len());
                cards.push(c);
            }
            Err(Error::NotFound) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Reply::Cards { cards, next: None })
}

/// Cards in one PutMany, at most; the request's own bound (256 KiB)
/// holds too.
pub const MAX_PUT_MANY: usize = 500;
/// A reply: a page of summaries or one card.
pub const MAX_REPLY: usize = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Request {
    Count,
    List { after: Option<Id>, n: u32 },
    Get { id: Id },
    /// Several cards, at most [`MAX_GET_MANY`] ids (export).
    GetMany { ids: Vec<Id> },
    /// The cards (live or deleted) an id prefix names, at most two.
    Prefix { hex: String },
    Find { text: String, n: u32 },
    Put { card: Card },
    /// New cards together, at most [`MAX_PUT_MANY`] (import).
    PutMany { cards: Vec<Card>, keep_both: bool },
    Delete { id: Id, rev: u64 },
    Deleted,
    Restore { id: Id },
    Groups,
    SamePerson { card: Card },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Reply {
    Count(u64),
    Page { rows: Vec<Summary>, next: Option<Id> },
    Card(Card),
    Rows(Vec<Summary>),
    Done,
    Deleted(Vec<(i64, Summary)>),
    Groups(Vec<(String, u64)>),
    Ids(Vec<Id>),
    /// GetMany's cards, in order, ids gone meanwhile left out; `next`:
    /// the index in the ids to ask again from, when the reply's room ran
    /// out first.
    Cards { cards: Vec<Card>, next: Option<u32> },
    /// One answer for each card of a PutMany, in order.
    Each(Vec<Result<Id, Error>>),
    Failed(Error),
}

fn ready(fd: RawFd, events: libc::c_short, deadline: Instant) -> io::Result<()> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let mut p = libc::pollfd { fd, events, revents: 0 };
        let ms = i32::try_from(left.as_millis()).unwrap_or(i32::MAX).max(1);
        // SAFETY: one initialized pollfd for a descriptor the caller holds.
        let r = unsafe { libc::poll(&mut p, 1, ms) };
        if r > 0 {
            return Ok(());
        }
        if r == 0 {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn send<T: Serialize>(s: &mut UnixStream, flags: u16, value: &T, limit: usize) -> io::Result<()> {
    let payload = serde_json::to_vec(value)?;
    if payload.len() > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "too big for Album's wire"));
    }
    let len = u32::try_from(payload.len()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut frame = Vec::with_capacity(envelope::HEADER_LEN + payload.len());
    envelope::write_message(&mut frame, Header::new(CLASS_CONTACTS, OP_V1, flags, len), &payload)?;
    let deadline = Instant::now() + WAIT;
    let mut bytes = frame.as_slice();
    while !bytes.is_empty() {
        ready(s.as_raw_fd(), libc::POLLOUT, deadline)?;
        match s.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => bytes = &bytes[n..],
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_exact(s: &mut UnixStream, mut bytes: &mut [u8], deadline: Instant) -> io::Result<()> {
    while !bytes.is_empty() {
        ready(s.as_raw_fd(), libc::POLLIN, deadline)?;
        match s.read(bytes) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => bytes = &mut bytes[n..],
            Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read<T: DeserializeOwned>(s: &mut UnixStream, flags: u16, limit: usize) -> io::Result<T> {
    let deadline = Instant::now() + WAIT;
    let mut head = [0; envelope::HEADER_LEN];
    read_exact(s, &mut head, deadline)?;
    let h = Header::decode(&head)?;
    // The length is bounded before anything is allocated for it.
    let len = usize::try_from(h.length).unwrap_or(usize::MAX);
    if h.opcode_class != CLASS_CONTACTS || h.op != OP_V1 || h.flags != flags || len > limit {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "not an Album frame"));
    }
    let mut payload = vec![0; len];
    read_exact(s, &mut payload, deadline)?;
    serde_json::from_slice(&payload).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Ask Album at `socket`.
pub fn call(socket: &Path, req: &Request) -> Result<Reply, String> {
    let mut s = UnixStream::connect(socket).map_err(|e| format!("the contacts store isn't reachable ({e})"))?;
    s.set_nonblocking(true).map_err(|e| e.to_string())?;
    send(&mut s, flag::RESPONSE_EXPECTED, req, MAX_REQUEST).map_err(|e| e.to_string())?;
    read(&mut s, flag::IS_RESPONSE, MAX_REPLY).map_err(|e| e.to_string())
}

/// Answer one request on `s` from `store`. `now`: Unix seconds.
pub fn serve(s: &mut UnixStream, store: &mut Store, now: i64) -> io::Result<()> {
    s.set_nonblocking(true)?;
    let req: Request = read(s, flag::RESPONSE_EXPECTED, MAX_REQUEST)?;
    let reply = answer(store, req, now);
    send(s, flag::IS_RESPONSE, &reply, MAX_REPLY)
}

/// As [`serve`], on the read-only socket a pinned role's provider has
/// (contacts.md §14, C3-L1): only requests that change nothing.
pub fn serve_read(s: &mut UnixStream, store: &mut Store) -> io::Result<()> {
    s.set_nonblocking(true)?;
    let req: Request = read(s, flag::RESPONSE_EXPECTED, MAX_REQUEST)?;
    let reply = if req.reads_only() {
        // Nothing here writes; the time is only Deleted's purge, refused.
        answer(store, req, 0)
    } else {
        Reply::Failed(Error::Refused("this socket only reads".into()))
    };
    send(s, flag::IS_RESPONSE, &reply, MAX_REPLY)
}

impl Request {
    /// Whether answering it changes nothing in the store.
    pub fn reads_only(&self) -> bool {
        match self {
            Request::Count | Request::List { .. } | Request::Get { .. } | Request::GetMany { .. }
            | Request::Prefix { .. } | Request::Find { .. } | Request::Groups | Request::SamePerson { .. } => true,
            Request::Put { .. } | Request::PutMany { .. } | Request::Delete { .. } | Request::Deleted | Request::Restore { .. } => false,
        }
    }
}

/// What Album answers to `req` (the store's part of [`serve`]).
pub fn answer(store: &mut Store, req: Request, now: i64) -> Reply {
    let n = |n: u32| usize::try_from(n).unwrap_or(usize::MAX);
    let r = match req {
        Request::Count => store.count().map(Reply::Count),
        Request::List { after, n: k } => store.list(after, n(k)).map(|(rows, next)| Reply::Page { rows, next }),
        Request::Get { id } => store.get(id).map(Reply::Card),
        Request::GetMany { ids } if ids.len() <= MAX_GET_MANY => get_many(store, &ids),
        Request::GetMany { .. } => Err(Error::Refused(format!("at most {MAX_GET_MANY} cards at once"))),
        Request::Prefix { hex } => store.with_prefix(&hex).map(Reply::Ids),
        Request::Find { text, n: k } if text.len() <= 256 => store.find(&text, n(k)).map(Reply::Rows),
        Request::Find { .. } => Err(Error::Refused("the search is too long".into())),
        Request::Put { card } => store.put(card).map(Reply::Card),
        Request::PutMany { cards, keep_both } if cards.len() <= MAX_PUT_MANY => store.put_new(cards, keep_both).map(Reply::Each),
        Request::PutMany { .. } => Err(Error::Refused(format!("at most {MAX_PUT_MANY} cards at once"))),
        Request::Delete { id, rev } => store.delete(id, rev, now).map(|()| Reply::Done),
        Request::Deleted => store.purge(now).and_then(|_| store.deleted()).map(Reply::Deleted),
        Request::Restore { id } => store.restore(id).map(Reply::Card),
        Request::Groups => store.groups().map(Reply::Groups),
        Request::SamePerson { card } => store.same_person(&card).map(Reply::Ids),
    };
    r.unwrap_or_else(Reply::Failed)
}

/// Every card of `ids` that still exists, in order, by GetMany calls
/// through `ask` (each at most [`MAX_GET_MANY`], following `next`).
pub fn fetch(ids: &[Id], ask: &mut dyn FnMut(&Request) -> Result<Reply, String>) -> Result<Vec<Card>, String> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < ids.len() {
        let end = (at + MAX_GET_MANY).min(ids.len());
        let asked = ids.get(at..end).ok_or("past the ids")?;
        match ask(&Request::GetMany { ids: asked.to_vec() })? {
            Reply::Cards { cards, next } => {
                out.extend(cards);
                // A next that doesn't move on is a broken Album.
                at = match next.and_then(|n| usize::try_from(n).ok()) {
                    Some(n) if n > 0 && n <= asked.len() => at + n,
                    Some(_) => return Err("Album's answer went nowhere".into()),
                    None => end,
                };
            }
            Reply::Failed(e) => return Err(e.to_string()),
            _ => return Err("Album answered something else".into()),
        }
    }
    Ok(out)
}
