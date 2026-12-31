//! The inspector's wire (dev-tools.md §3.6, D23–D25): an IDE that started
//! a dev build of an app reads its UI, read-only. It asks for the node
//! list (each node's kind, box, colours and fonts, and the app's source
//! line that made it), outlines a node or every box, and picks the node
//! under the next press. Pergola (`pergola::inspect`) and libatrium answer;
//! Artifex asks.
//!
//! The app finds the IDE's socket at the descriptor `ATRIUM_INSPECT_FD`
//! names, which portcullisd puts there for a Run from Artifex and nothing
//! else does. Frames are a little-endian `u32` length then postcard, each
//! way, bounded by [`MAX_FRAME`]; the IDE is a peer like any other.

#![deny(clippy::undocumented_unsafe_blocks)]

use serde::{Deserialize, Serialize};

pub mod stutter;

/// The largest frame either side takes.
pub const MAX_FRAME: usize = 8 << 20;
/// The most nodes a tree answer lists.
pub const MAX_ITEMS: usize = 20_000;
/// The most boxes "every box" outlines.
pub const MAX_BOUNDS: usize = 1_500;

/// What the IDE asks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Ask {
    /// The node tree as last drawn: answered with [`Tell::Tree`].
    Tree,
    /// Take the next press for the inspector (not the app), and answer
    /// [`Tell::Picked`]; `false` stops waiting for one.
    Pick(bool),
    /// Outline this node (`None`: none).
    Highlight(Option<u32>),
    /// Outline every box.
    Bounds(bool),
    /// To a game that told [`Tell::Game`]: the level's value `name` is now
    /// this. One it does not take is answered with [`Tell::Kept`].
    Value { name: String, value: Value },
    /// To a game: tell where its things are ([`Tell::Places`]), all of them
    /// now and then those that move, until `false`.
    Follow(bool),
    /// To a game: play this one of its levels, named as [`Tell::Game`] names
    /// them. The first thing asked, it is the one the game begins with. One
    /// the game has not is answered with [`Tell::Kept`].
    Level(String),
}

/// A value a level gives a game's code by name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Value {
    Number(f64),
    Flag(bool),
    Text(String),
    Numbers(Vec<f64>),
}

/// Where a game has one of its things: metres, a quaternion (x, y, z, w)
/// and how large it is.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Place {
    /// Which of [`Tell::Game`]'s things, from nought.
    pub thing: u32,
    pub at: [f32; 3],
    pub turn: [f32; 4],
    pub size: [f32; 3],
}

/// What the app tells.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Tell {
    /// First on the socket: which process this is.
    Hello { pid: u32 },
    Tree(Vec<Item>),
    /// The node under the press a [`Ask::Pick`] waited for.
    Picked(u32),
    /// What is drawn changed since the last [`Tell::Tree`].
    Changed,
    /// This is a game (`ludus::live`), which has no tree: which of its
    /// levels it has open (a further one by its file's name without
    /// `.toml`, the first by nothing), the values of that level as it has
    /// them, and its things by their names. Two of one name are in the
    /// level's own order. Told again when it opens another.
    Game { level: String, values: Vec<(String, Value)>, things: Vec<String> },
    /// The game did not take the value `name`, and why.
    Kept { name: String, why: String },
    /// Where things are now that were elsewhere when last told.
    Places(Vec<Place>),
}

/// One node of the tree, parents before children.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: u32,
    pub parent: Option<u32>,
    pub depth: u16,
    /// `Rect`, `Text`, `Stack`, ...
    pub kind: String,
    /// Its box in the window, in points (x, y, w, h); `None` when it is
    /// scrolled out of view or has no size.
    pub rect: Option<[f32; 4]>,
    /// Its colours, fonts and text, in a line.
    pub detail: String,
    /// The app's source line that made it.
    pub site: Option<Site>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Site {
    pub file: String,
    pub line: u32,
    pub col: u32,
}

/// A frame: length, then the message.
pub fn encode<T: Serialize>(msg: &T) -> Option<Vec<u8>> {
    let body = postcard::to_allocvec(msg).ok()?;
    if body.len() > MAX_FRAME {
        return None;
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    Some(out)
}

/// Frames out of a byte stream. A frame over [`MAX_FRAME`] or one that
/// does not decode is an error: drop the peer.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// Bytes waiting for the rest of their frame.
    pub fn pending(&self) -> usize { self.buf.len() }

    pub fn next<T: for<'de> Deserialize<'de>>(&mut self) -> Result<Option<T>, String> {
        let Some(head) = self.buf.get(..4) else { return Ok(None) };
        let hdr = [head[0], head[1], head[2], head[3]];
        let Some(end) = parse_frame_end(self.buf.len(), hdr).map_err(|n| {
            format!("a frame of {n} bytes (at most {MAX_FRAME})")
        })? else {
            return Ok(None);
        };
        let body = &self.buf[4..end];
        let msg = postcard::from_bytes(body).map_err(|e| format!("a frame that does not decode: {e}"))?;
        self.buf.drain(..end);
        Ok(Some(msg))
    }
}

pub(crate) fn parse_frame_end(buf_len: usize, head: [u8; 4]) -> Result<Option<usize>, usize> {
    let n = u32::from_le_bytes(head) as usize;
    if n > MAX_FRAME {
        return Err(n);
    }
    let Some(end) = 4usize.checked_add(n) else {
        return Err(n);
    };
    if buf_len < end {
        return Ok(None);
    }
    Ok(Some(end))
}

/// The app's end of the IDE's socket.
pub struct Link {
    stream: std::os::unix::net::UnixStream,
    rx: Decoder,
    tx: Vec<u8>,
    /// A press goes to the inspector, not the app.
    pub picking: bool,
    /// The IDE has a tree and wants to hear when it changes.
    pub following: bool,
    /// The node to outline ([`Ask::Highlight`]).
    pub highlight: Option<u32>,
    /// Outline every box ([`Ask::Bounds`]).
    pub bounds: bool,
}

impl Link {
    /// The socket `ATRIUM_INSPECT_FD` names, once per process.
    pub fn from_env() -> Option<Self> {
        use std::os::fd::FromRawFd;
        static TAKEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        let fd: i32 = std::env::var("ATRIUM_INSPECT_FD").ok()?.parse().ok()?;
        if fd < 3 || TAKEN.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return None;
        }
        // SAFETY: `libc::stat` is a plain C struct valid when zero-initialized.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fstat` only queries status of `fd` into our stack `st`.
        if unsafe { libc::fstat(fd, &mut st) } != 0 || (st.st_mode & libc::S_IFMT) != libc::S_IFSOCK {
            return None;
        }
        // SAFETY: a socket this process was started with and nothing else
        // owns: `TAKEN` lets it be taken once.
        let stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
        let mut l = Self::new(stream).ok()?;
        l.send(&Tell::Hello { pid: std::process::id() });
        Some(l)
    }

    pub fn new(stream: std::os::unix::net::UnixStream) -> std::io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self { stream, rx: Decoder::default(), tx: Vec::new(), picking: false, following: false, highlight: None, bounds: false })
    }

    /// Queue `msg` and send what the socket takes now. One that is too
    /// large, or for which there is no room, is left out and said so on
    /// the app's own output.
    pub fn send(&mut self, msg: &Tell) {
        match encode(msg) {
            Some(f) if self.tx.len().checked_add(f.len()).is_some_and(|n| n <= 2 * MAX_FRAME) => self.tx.extend_from_slice(&f),
            Some(_) => eprintln!("inspector: the IDE is {} bytes behind; it was not told something", self.tx.len()),
            None => eprintln!("inspector: more than a frame of {MAX_FRAME} bytes holds; the IDE was not told"),
        }
        self.flush();
    }

    /// Bytes the IDE has not taken yet: one who tells again and again
    /// waits until there are none.
    pub fn waiting(&mut self) -> usize {
        self.flush();
        self.tx.len()
    }

    fn flush(&mut self) {
        use std::io::Write;
        while !self.tx.is_empty() {
            match self.stream.write(&self.tx) {
                Ok(0) => break,
                Ok(n) => { self.tx.drain(..n); }
                Err(_) => break,
            }
        }
    }

    /// What the IDE asked since the last call; `Err` when it went or
    /// broke the protocol (drop the link).
    pub fn poll(&mut self) -> Result<Vec<Ask>, String> {
        use std::io::Read;
        self.flush();
        let mut buf = [0u8; 4096];
        loop {
            match self.stream.read(&mut buf) {
                Ok(0) => return Err("the inspector went".into()),
                Ok(n) => {
                    self.rx.push(&buf[..n]);
                    if self.rx.buf.len() > MAX_FRAME + 4 {
                        return Err("the inspector sent too much".into());
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
        let mut asks = Vec::new();
        while let Some(a) = self.rx.next::<Ask>()? {
            asks.push(a);
        }
        Ok(asks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_a_bad_one_is_an_error() {
        let mut d = Decoder::default();
        let f = encode(&Ask::Highlight(Some(7))).unwrap();
        d.push(&f[..3]);
        assert_eq!(d.next::<Ask>().unwrap(), None, "half a frame waits");
        d.push(&f[3..]);
        assert_eq!(d.next::<Ask>().unwrap(), Some(Ask::Highlight(Some(7))));
        let mut big = Decoder::default();
        big.push(&((MAX_FRAME as u32) + 1).to_le_bytes());
        assert!(big.next::<Ask>().is_err(), "an oversize length drops the peer");
        let mut junk = Decoder::default();
        junk.push(&[1, 0, 0, 0, 0xff]);
        assert!(junk.next::<Ask>().is_err());
    }

    #[test]
    fn the_link_says_hello_hears_asks_and_notices_the_ide_go() {
        use std::io::{Read, Write};
        let (app, mut ide) = std::os::unix::net::UnixStream::pair().unwrap();
        let mut l = Link::new(app).unwrap();
        l.send(&Tell::Hello { pid: 9 });
        let mut buf = [0u8; 64];
        let n = ide.read(&mut buf).unwrap();
        let mut d = Decoder::default();
        d.push(&buf[..n]);
        assert_eq!(d.next::<Tell>().unwrap(), Some(Tell::Hello { pid: 9 }));
        ide.write_all(&encode(&Ask::Tree).unwrap()).unwrap();
        ide.write_all(&encode(&Ask::Bounds(true)).unwrap()).unwrap();
        assert_eq!(l.poll().unwrap(), vec![Ask::Tree, Ask::Bounds(true)]);
        drop(ide);
        assert!(l.poll().is_err());
    }
}

#[cfg(kani)]
mod verification {
    use super::{parse_frame_end, MAX_FRAME};
    use crate::stutter::{io_throttle_score_bp, valid_token_bytes};

    #[kani::proof]
    fn prove_parse_frame_end_bounds_and_never_wraps() {
        let buf_len: usize = kani::any();
        let head: [u8; 4] = kani::any();
        match parse_frame_end(buf_len, head) {
            Ok(None) => {
                let n = u32::from_le_bytes(head) as usize;
                assert!(n <= MAX_FRAME);
                assert!(buf_len < 4 + n);
            }
            Ok(Some(end)) => {
                assert!((4..=4 + MAX_FRAME).contains(&end));
                assert!(end <= buf_len);
            }
            Err(n) => {
                assert!(n > MAX_FRAME);
            }
        }
    }

    #[kani::proof]
    fn prove_io_throttle_score_bp_range() {
        let io_wait_us: u64 = kani::any();
        let read_ns: u64 = kani::any();
        let write_ns: u64 = kani::any();
        let iops_ns: u64 = kani::any();
        if let Some(score) = io_throttle_score_bp(io_wait_us, read_ns, write_ns, iops_ns) {
            assert!((1_200..=10_000).contains(&score));
        }
    }

    #[kani::proof]
    #[kani::unwind(12)]
    fn prove_stutter_token_validator_rejects_control_chars() {
        let buf: [u8; 10] = kani::any();
        let len: usize = kani::any();
        let max_len: usize = kani::any();
        kani::assume(len <= buf.len());
        let s = &buf[..len];
        if valid_token_bytes(s, max_len) {
            assert!(len > 0 && len <= max_len);
            let mut i = 0;
            while i < len {
                let b = s[i];
                assert!(b >= 0x21 && b != 0x7f && b != b'/' && b != b'"' && b != b'\\');
                i += 1;
            }
        }
    }
}
