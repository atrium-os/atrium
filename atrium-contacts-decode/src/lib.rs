//! The system's vCard decoder (contacts.md §4, §12).
//!
//! `org.atrium.contacts-decode`: portcullisd starts it for an app whose
//! manifest names `decoders = ["contacts"]` (`SystemWorker`), in a
//! one-shot jail with no capability, as its own uid, in capability mode.
//! A session is one file: [`Ask::Open`] with its descriptor, then
//! [`Ask::Page`]s of cards. The app checks every card again
//! ([`album::card::Card::check`], which Album does on every put anyway).
//!
//! Without the `decode` feature this is the wire and the writer
//! ([`write`]), which Contacts uses: writing a vCard parses nothing.

use atrium_message::Message;

#[cfg(feature = "decode")]
pub mod decode;
pub mod write;

/// The largest file read, in bytes (contacts.md §3).
pub const MAX_FILE: u64 = 64 << 20;
/// The most cards read from one file.
pub const MAX_CARDS: usize = 100_000;
/// The JSON of one page's cards, at most (a page stops before this).
pub const PAGE_BYTES: usize = 4 << 20;
/// The largest answer frame.
pub const MAX_ANSWER: usize = 6 << 20;

/// A call to the decoder.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
#[message(version = 1)]
pub enum Ask {
    /// The file comes with this call, as its descriptor; answered with
    /// [`Answer::Opened`].
    Open,
    /// Cards from index `from`, answered with [`Answer::Page`].
    Page { from: u32 },
}

/// The decoder's answer.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
#[message(version = 1)]
pub enum Answer {
    /// `cards`: how many were read. `notes`: what was left out and why,
    /// in words, a line each (at most 16 lines).
    Opened {
        cards: u32,
        #[message(max_len = 16)]
        notes: Vec<Note>,
    },
    /// `cards`: JSON of a `Vec<album::card::Card>`, ids and revisions 0.
    /// `next`: where the next page starts, or None after the last.
    Page {
        #[message(max_len = 6291456)]
        cards: Vec<u8>,
        next: Option<u32>,
    },
}

/// One thing the reading left out, and how often.
#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub struct Note {
    #[message(max_len = 256)]
    pub what: String,
    pub times: u32,
}
