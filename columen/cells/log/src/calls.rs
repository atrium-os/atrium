//! What a cell and the log say to each other
//! (docs/spec/columen-log.md §3). A line's text is its bytes, eight in a
//! word, the first one lowest.

/// The most bytes of a line.
pub const MOST_TEXT: usize = 224;
/// The words those are.
pub const MOST_TEXT_WORDS: usize = MOST_TEXT / 8;

/// Keep a line. Words: its [`About`]; its code; its text. Answer: the
/// log's epoch. Whoever has the name may.
pub const SAY: u16 = 1;
/// The first line of an entry from a number on. Words: the entry, the
/// number. Answer: its number, when it came, the instance that said it,
/// its [`About`], its code, its text; or [`NOTHING`].
pub const READ: u16 = 2;
/// Which lines of an entry there are. Word: the entry. Answer: the
/// number of the oldest, the number the next one gets, how many were
/// pushed out, and how many its cells said they lost.
pub const BOUNDS: u16 = 3;

/// The answer to what was done.
pub const DONE: u16 = 0;
/// There is no line from that number on.
pub const NOTHING: u16 = 1;
/// It is no request, or not for whoever asks. Nothing changed.
pub const REFUSED: u16 = 2;

/// The right in a badge to read every entry's lines.
pub const MAY_READ: u32 = 1;

/// Where the epoch begins in a line's number.
pub const EPOCH_AT: u32 = 40;

/// How bad it is, the worst first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Severity {
    /// Something did not work, and somebody will notice.
    Error,
    /// Something went on in another way than it should.
    Warning,
    /// What an ordinary run says.
    Note,
    /// For whoever looks for a mistake.
    Detail,
}

impl Severity {
    /// All of them.
    pub const ALL: [Severity; 4] = [
        Severity::Error,
        Severity::Warning,
        Severity::Note,
        Severity::Detail,
    ];

    /// Its number.
    #[must_use]
    pub const fn raw(self) -> u8 {
        match self {
            Severity::Error => 1,
            Severity::Warning => 2,
            Severity::Note => 3,
            Severity::Detail => 4,
        }
    }

    /// What this number stands for, if anything.
    #[must_use]
    pub fn from_raw(raw: u8) -> Option<Severity> {
        Severity::ALL.into_iter().find(|s| s.raw() == raw)
    }
}

/// What a line says of itself, in one word: the severity in the lowest
/// byte, the bytes of its text in the next, and from bit 32 on how many
/// lines before it were lost.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct About {
    /// How bad it is.
    pub severity: Severity,
    /// The bytes of its text, [`MOST_TEXT`] at most.
    pub length: u8,
    /// How many lines the cell could not say since the last one.
    pub lost: u32,
}

const _: () = assert!(MOST_TEXT <= 0xff);

impl About {
    /// The word.
    #[must_use]
    pub fn raw(self) -> u64 {
        u64::from(self.lost) << 32 | u64::from(self.length) << 8 | u64::from(self.severity.raw())
    }

    /// What a word says. Nothing for one that says anything else.
    #[must_use]
    pub fn from_raw(raw: u64) -> Option<About> {
        let [severity, length, 0, 0, a, b, c, d] = raw.to_le_bytes() else {
            return None;
        };
        let severity = Severity::from_raw(severity)?;
        let lost = u32::from_le_bytes([a, b, c, d]);
        (usize::from(length) <= MOST_TEXT).then_some(About {
            severity,
            length,
            lost,
        })
    }

    /// How many words its text has.
    #[must_use]
    pub fn text_words(self) -> usize {
        usize::from(self.length).div_ceil(8)
    }
}
