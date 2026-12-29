//! The log cell, the part that decides (design:
//! `docs/spec/columen-log.md`).
//!
//! It keeps the last lines of each entry of the supervisor's plan. Who
//! said a line is told by the badge it came with, and never by the line.
//! It is a passive server: whoever asks pays for it with time of its
//! own. It parses nothing, and what a line says is bytes to it.
#![no_std]

pub mod calls;
pub mod client;
pub mod rings;
#[cfg(test)]
mod tests;

use calls::{About, BOUNDS, DONE, MAY_READ, MOST_TEXT_WORDS, NOTHING, READ, REFUSED, SAY};
use columen_rt::badge::{InstanceBadge, ENTRY_BITS};
use columen_rt::ipc::Incoming;
use columen_rt::{cap::Kernel, Gate};
use rings::{Line, Ring, Row, RING};

/// How many entries a plan can have, each of which has a ring.
pub const ENTRIES: usize = 1 << ENTRY_BITS;
/// The words of all rings.
pub const ALL_RINGS: usize = ENTRIES * RING;
/// The most words of a request.
pub const ASKED: usize = 2 + MOST_TEXT_WORDS;
/// The most words of an answer.
pub const TOLD: usize = 5 + MOST_TEXT_WORDS;

/// A message, as it came.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Request {
    /// Whom it is from.
    pub who: InstanceBadge,
    /// Its label.
    pub label: u16,
    /// How many words it has.
    pub count: usize,
    /// The first of them, with noughts behind.
    pub words: [u64; ASKED],
    /// How many capabilities.
    pub caps: u8,
}

impl Request {
    /// What this message asks.
    #[must_use]
    pub fn of<G: Gate>(k: &Kernel<'_, G>, m: &Incoming) -> Request {
        let mut words = [0; ASKED];
        for (n, word) in words.iter_mut().enumerate() {
            *word = m.word(k, n).unwrap_or(0);
        }
        Request {
            who: InstanceBadge::from_raw(m.badge),
            label: m.label,
            count: usize::from(m.words),
            words,
            caps: m.caps,
        }
    }
}

/// What to answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Answer {
    /// Its label.
    pub label: u16,
    count: usize,
    words: [u64; TOLD],
}

impl Answer {
    fn new(label: u16, told: &[u64]) -> Answer {
        let mut words = [0; TOLD];
        for (to, from) in words.iter_mut().zip(told) {
            *to = *from;
        }
        Answer {
            label,
            count: told.len().min(TOLD),
            words,
        }
    }

    /// Its words.
    #[must_use]
    pub fn words(&self) -> &[u64] {
        self.words.get(..self.count).unwrap_or(&[])
    }
}

/// The log.
pub struct Log<'a> {
    rows: &'a mut [Row],
    words: &'a mut [u64],
    epoch: u64,
}

impl<'a> Log<'a> {
    /// One without a line, over a row for each entry and the words of
    /// all rings. Nothing if they are not so many.
    pub fn over(epoch: u64, rows: &'a mut [Row], words: &'a mut [u64]) -> Option<Log<'a>> {
        if (rows.len(), words.len()) != (ENTRIES, ALL_RINGS) {
            return None;
        }
        rows.fill(Row::new(epoch));
        Some(Log { rows, words, epoch })
    }

    fn ring(&mut self, entry: usize) -> Option<Ring<'_>> {
        let from = entry.checked_mul(RING)?;
        let words = self.words.get_mut(from..from.checked_add(RING)?)?;
        Ring::over(self.rows.get_mut(entry)?, words)
    }

    /// Do what is asked, now.
    pub fn handle(&mut self, request: &Request, now: u64) -> Answer {
        let done = match request.label {
            _ if request.caps != 0 => None,
            SAY => self.say(request, now),
            READ if request.who.may(MAY_READ) => self.read(request),
            BOUNDS if request.who.may(MAY_READ) => self.bounds(request),
            _ => None,
        };
        done.unwrap_or(Answer::new(REFUSED, &[]))
    }

    fn say(&mut self, request: &Request, now: u64) -> Option<Answer> {
        // Who has no start is no instance.
        if request.who.number() >> ENTRY_BITS == 0 {
            return None;
        }
        let (first, said) = request.words.split_first_chunk()?;
        let [about, code] = *first;
        let about = About::from_raw(about)?;
        if request.count != about.text_words().checked_add(first.len())? {
            return None;
        }
        let mut text = [0u64; MOST_TEXT_WORDS];
        // Nothing of what is behind its end is kept.
        let mut left = usize::from(about.length);
        for (to, from) in text.iter_mut().zip(said) {
            let mut bytes = from.to_le_bytes();
            for behind in bytes.iter_mut().skip(left) {
                *behind = 0;
            }
            *to = u64::from_le_bytes(bytes);
            left = left.saturating_sub(bytes.len());
        }
        let line = Line {
            at: now,
            who: request.who.number(),
            about,
            code,
            text,
        };
        self.ring(request.who.entry())?.say(&line);
        Some(Answer::new(DONE, &[self.epoch]))
    }

    fn read(&mut self, request: &Request) -> Option<Answer> {
        let ([entry, from], 2) = (request.words.first_chunk()?, request.count) else {
            return None;
        };
        let ring = self.ring(usize::try_from(*entry).ok()?)?;
        let Some((number, line)) = ring.read(*from) else {
            return Some(Answer::new(NOTHING, &[]));
        };
        let head = [number, line.at, line.who, line.about.raw(), line.code];
        let mut words = [0; TOLD];
        for (to, from) in words.iter_mut().zip(head.into_iter().chain(line.text)) {
            *to = from;
        }
        let count = line.about.text_words().checked_add(head.len())?;
        Some(Answer::new(DONE, words.get(..count)?))
    }

    fn bounds(&mut self, request: &Request) -> Option<Answer> {
        let (&[entry], 1) = (request.words.first_chunk()?, request.count) else {
            return None;
        };
        let row = self.rows.get(usize::try_from(entry).ok()?)?;
        Some(Answer::new(DONE, &row.bounds()))
    }
}
