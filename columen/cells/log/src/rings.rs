//! The lines themselves: a ring for each entry, so that one that says
//! too much pushes out its own old lines and nobody else's.
use crate::calls::{About, EPOCH_AT, MOST_TEXT_WORDS};

/// The words of a ring.
pub const RING: usize = 2048;
/// The words of a line before its text: when, who, about, code.
const HEAD: usize = 4;
/// The words of the longest line.
const MOST: usize = HEAD + MOST_TEXT_WORDS;
const _: () = assert!(RING.is_multiple_of(8) && MOST * 8 <= RING);

/// A line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Line {
    /// When it came, by the time counter.
    pub at: u64,
    /// The number of the instance that said it.
    pub who: u64,
    /// What it says of itself.
    pub about: About,
    /// A number of the cell's own.
    pub code: u64,
    /// Its text, with noughts behind.
    pub text: [u64; MOST_TEXT_WORDS],
}

/// Where the lines of one ring are.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Row {
    /// Where the oldest begins.
    first: usize,
    /// How many words are used from there on.
    used: usize,
    /// The number of the oldest, and what the next one gets.
    oldest: u64,
    next: u64,
    /// How many were pushed out.
    pushed: u64,
    /// How many were lost before they came here.
    lost: u64,
}

impl Row {
    /// Of a ring without a line, in this epoch.
    #[must_use]
    pub fn new(epoch: u64) -> Row {
        let first = epoch << EPOCH_AT;
        Row {
            first: 0,
            used: 0,
            oldest: first,
            next: first,
            pushed: 0,
            lost: 0,
        }
    }

    /// The oldest line's number, the next one's, how many were pushed
    /// out and how many lost.
    #[must_use]
    pub fn bounds(&self) -> [u64; 4] {
        [self.oldest, self.next, self.pushed, self.lost]
    }
}

/// A ring: its row and its words.
pub struct Ring<'a> {
    row: &'a mut Row,
    words: &'a mut [u64],
}

impl<'a> Ring<'a> {
    /// The ring of this row over [`RING`] words.
    pub fn over(row: &'a mut Row, words: &'a mut [u64]) -> Option<Ring<'a>> {
        (words.len() == RING).then_some(Ring { row, words })
    }

    fn word(&self, at: usize) -> u64 {
        let at = at.checked_rem(RING);
        at.and_then(|at| self.words.get(at)).copied().unwrap_or(0)
    }

    /// The words of the line that begins there, if one can.
    fn size(&self, at: usize) -> Option<(About, usize)> {
        let about = About::from_raw(self.word(at.saturating_add(2)))?;
        Some((about, HEAD.saturating_add(about.text_words())))
    }

    /// Keep it as the last one, in place of as many of the first as it
    /// takes.
    pub fn say(&mut self, line: &Line) {
        let size = HEAD.saturating_add(line.about.text_words()).min(MOST);
        while RING.saturating_sub(self.row.used) < size {
            let Some((_, gone)) = self.size(self.row.first).filter(|_| self.row.used != 0) else {
                // It never comes to this. The ring is emptied, and that
                // too can be seen by the numbers.
                let all = self.row.next.saturating_sub(self.row.oldest);
                self.row.pushed = self.row.pushed.saturating_add(all);
                (self.row.used, self.row.oldest) = (0, self.row.next);
                break;
            };
            self.row.first = self.row.first.saturating_add(gone) % RING;
            self.row.used = self.row.used.saturating_sub(gone);
            self.row.oldest = self.row.oldest.saturating_add(1);
            self.row.pushed = self.row.pushed.saturating_add(1);
        }
        let to = self.row.first.saturating_add(self.row.used);
        let head = [line.at, line.who, line.about.raw(), line.code];
        for (n, word) in head.into_iter().chain(line.text).take(size).enumerate() {
            let at = to.saturating_add(n) % RING;
            if let Some(place) = self.words.get_mut(at) {
                *place = word;
            }
        }
        self.row.used = self.row.used.saturating_add(size);
        self.row.next = self.row.next.saturating_add(1);
        let lost = u64::from(line.about.lost);
        self.row.lost = self.row.lost.saturating_add(lost);
    }

    /// The first line from this number on, and its number. As many steps
    /// at most as a ring holds lines.
    #[must_use]
    pub fn read(&self, from: u64) -> Option<(u64, Line)> {
        let (mut at, mut number) = (self.row.first, self.row.oldest);
        while number < self.row.next {
            let (about, size) = self.size(at)?;
            if number >= from {
                let mut text = [0; MOST_TEXT_WORDS];
                for (n, word) in text.iter_mut().take(about.text_words()).enumerate() {
                    *word = self.word(at.saturating_add(HEAD).saturating_add(n));
                }
                let line = Line {
                    at: self.word(at),
                    who: self.word(at.saturating_add(1)),
                    about,
                    code: self.word(at.saturating_add(3)),
                    text,
                };
                return Some((number, line));
            }
            at = at.saturating_add(size) % RING;
            number = number.saturating_add(1);
        }
        None
    }
}
