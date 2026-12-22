//! The system's archive decoder (archive.md §2, §5, §6).
//!
//! `org.atrium.archive-decode`: portcullisd starts it for an app whose
//! manifest names `decoders = ["archive"]` (`SystemWorker`), in a one-shot
//! jail with no capability, as its own uid, in capability mode. A session
//! is one archive: [`Ask::Open`] with its descriptor, then
//! [`Ask::List`] pages and [`Ask::Read`] chunks. The app never parses the
//! archive; it checks every name and size again ([`names`]) before it
//! writes anything.
//!
//! This library is the wire and the name rules, which Archive uses
//! without the `decode` feature (it links no parser), and with `decode`
//! the decoder itself ([`decode`]).

use atrium_message::Message;

#[cfg(feature = "decode")]
pub mod decode;
pub mod names;
#[cfg(feature = "decode")]
pub mod tarwalk;

/// Entries in one [`Answer::Page`], at most.
pub const PAGE: usize = 4096;
/// The encoded entries of one page stop past this many bytes of names.
pub const PAGE_NAME_BYTES: usize = 1 << 20;
/// Bytes of one [`Answer::Bytes`], at most.
pub const CHUNK: usize = 1 << 20;
/// The largest answer frame: a full chunk, or a page, with room to spare.
pub const MAX_ANSWER: usize = 3 << 20;
/// Entries listed, at most; the list stops there with words.
pub const MAX_ENTRIES: usize = 1_000_000;
/// All names of the list together, at most (review AR-L1).
pub const MAX_NAME_BYTES_TOTAL: usize = 64 << 20;
/// A name as the decoder sends it is cut to this many bytes; the app
/// refuses anything past [`names::MAX_NAME`] anyway.
pub const WIRE_NAME: usize = 4096;
/// Bytes the decoder will decompress in one pass over the archive: this
/// many times its own size, once past [`RATIO_FLOOR`] (archive.md §5).
pub const RATIO: u64 = 1000;
/// Archives smaller than this are counted as this big for [`RATIO`].
pub const RATIO_FLOOR: u64 = 1 << 20;
/// Bytes out of one pass, at most, whatever the ratio allows.
pub const MAX_OUT: u64 = 64 << 30;

/// What one pass over an archive of `len` bytes may decompress.
pub fn out_budget(len: u64) -> u64 {
    len.max(RATIO_FLOOR).saturating_mul(RATIO).min(MAX_OUT)
}

/// A call to the decoder.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
#[message(version = 1)]
pub enum Ask {
    /// The archive comes with this call, as its descriptor. Answered with
    /// [`Answer::Opened`].
    Open,
    /// Entries from index `from`, answered with [`Answer::Page`].
    List { from: u32 },
    /// Entry `index`'s bytes from `at`, answered with [`Answer::Bytes`].
    /// Reading in order (each entry from 0, `at` as far as the last answer
    /// reached, indexes rising) never reads the archive twice.
    Read { index: u32, at: u64 },
}

/// The decoder's answer.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
#[message(version = 1)]
pub enum Answer {
    Opened { format: Format },
    /// `next`: where the next page starts, or None when this was the last.
    /// `stopped`: why the list ended before the archive did (damage, a
    /// bound), said once, on the last page.
    Page {
        #[message(max_len = 4096)]
        entries: Vec<Entry>,
        next: Option<u32>,
        #[message(max_len = 512)]
        stopped: Option<String>,
    },
    /// `end`: this entry has no bytes after these.
    Bytes {
        #[message(max_len = 1048576)]
        data: Vec<u8>,
        end: bool,
    },
}

/// What the archive is.
#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Zip,
    Tar,
    TarGz,
    TarXz,
    TarZst,
    TarBz2,
    /// One compressed file (`.gz`, `.xz`, `.zst`, `.bz2`): one entry with
    /// no name, which the app names after the archive.
    Gz,
    Xz,
    Zst,
    Bz2,
}

impl Format {
    /// Whether `\` separates a name's parts (zip only).
    pub fn backslash_separates(self) -> bool {
        self == Format::Zip
    }
}

/// One entry, as the archive declares it. Nothing here is trusted by the
/// app: names go through [`names::parts`], sizes are bounds the bytes must
/// keep to.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// UTF-8 (zip's CP437 decoded; any other byte as `%XX`), cut to
    /// [`WIRE_NAME`] bytes. Empty for a lone compressed file.
    #[message(max_len = 4096)]
    pub name: String,
    pub kind: Kind,
    /// The declared size, when the format has one.
    pub size: Option<u64>,
    /// Bytes in the archive, when known.
    pub packed: Option<u64>,
    /// The declared permission bits (the app keeps none of them as they
    /// are, archive.md §5).
    pub mode: u32,
    /// Seconds since 1970, when declared.
    pub mtime: Option<i64>,
    /// Zip's CRC-32 of the bytes, which the app checks itself.
    pub crc32: Option<u32>,
    pub encrypted: bool,
}

#[derive(Message, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// A symbolic or hard link: listed, never extracted.
    Link,
    /// A device, FIFO, socket or anything else: listed, never extracted.
    Other,
    /// A sparse file (GNU `S`, pax `GNU.sparse.*`): listed, not yet
    /// extracted, since its bytes are a map and pieces, not the file.
    Sparse,
}

/// Cut `s` to at most `max` bytes on a character boundary.
pub fn cut(s: &mut String, max: usize) {
    if s.len() > max {
        let mut at = max;
        while !s.is_char_boundary(at) {
            at -= 1;
        }
        s.truncate(at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_bounds_hold() {
        let e = Entry { name: "a/b.txt".into(), kind: Kind::File, size: Some(3), packed: Some(5), mode: 0o644, mtime: Some(1), crc32: Some(7), encrypted: false };
        let a = Answer::Page { entries: vec![e; 3], next: None, stopped: Some("damaged".into()) };
        assert_eq!(Answer::from_frame(&a.to_frame(), MAX_ANSWER).unwrap(), a);
        let big = Answer::Bytes { data: vec![0; CHUNK + 1], end: true };
        assert!(Answer::from_frame(&big.to_frame(), MAX_ANSWER).is_err(), "a chunk past CHUNK is refused");
        let full = Answer::Page { entries: vec![Entry { name: "x".repeat(WIRE_NAME), ..Entry { name: String::new(), kind: Kind::File, size: None, packed: None, mode: 0, mtime: None, crc32: None, encrypted: false } }; PAGE_NAME_BYTES / WIRE_NAME + 1], next: Some(1), stopped: None };
        assert!(full.to_frame().len() <= MAX_ANSWER, "a page the decoder sends fits an answer");
    }

    #[test]
    fn the_budget_is_the_ratio_with_a_floor_and_a_ceiling() {
        assert_eq!(out_budget(10), RATIO_FLOOR * RATIO);
        assert_eq!(out_budget(2 << 20), (2 << 20) * RATIO);
        assert_eq!(out_budget(u64::MAX), MAX_OUT);
    }

    #[test]
    fn cut_keeps_characters_whole() {
        let mut s = "aé".to_string();
        cut(&mut s, 2);
        assert_eq!(s, "a");
    }
}
