//! Whoever fetches programs from the store (design:
//! `docs/spec/columen-store-programs.md`). It is told by the supervisor which
//! file is wanted and from which byte on, reads that in the directory that
//! has the programs, and brings it, part by part.
//!
//! **Nothing here is believed.** The loader starts a cell only of the file
//! that the plan names, by its hash, so a mistake here can keep a cell from
//! starting and no more. What it remembers from one part to the next is what
//! it has read already, and is there to save reads alone.
#![no_std]

use columen_abi::Error as Status;
use columen_files::client::No;
use columen_files::{Facts, Kind};
use columen_loader::calls::MOST_PART;
use columen_rt::Error;
use columen_supervisor::fetch::NoFile;

#[cfg(test)]
mod tests;

/// How it knows the store, and the log.
pub const TO_STORE: u32 = 1;
/// See [`TO_STORE`].
pub const TO_LOG: u32 = 2;

/// The longest it tries to have a part, in milliseconds: with one last call
/// that is as long, shorter than the supervisor waits.
pub const PATIENCE: u64 = 10_000;
/// How often it asks at most within that.
const MOST_TIMES: u32 = 1_000;

/// How long a program's name is: the digits of its hash.
pub const NAME: usize = 64;

/// What is wanted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Wanted {
    /// From which byte on.
    pub from: u64,
    /// How long the whole file is.
    pub length: u64,
    /// Its hash, the first byte the lowest.
    pub hash: [u64; 4],
}

impl Wanted {
    /// Out of the supervisor's answer. Nothing if there is nothing to bring.
    #[must_use]
    pub fn read([from, length, a, b, c, d]: [u64; 6]) -> Option<Wanted> {
        (from < length).then_some(Wanted {
            from,
            length,
            hash: [a, b, c, d],
        })
    }

    /// What its file is called.
    #[must_use]
    pub fn name(&self) -> [u8; NAME] {
        let mut name = [0; NAME];
        let bytes = self.hash.iter().flat_map(|word| word.to_le_bytes());
        for (digits, byte) in name.as_chunks_mut::<2>().0.iter_mut().zip(bytes) {
            let digit = |n: u8| match n {
                0..=9 => n.saturating_add(b'0'),
                _ => n.saturating_add(b'a').saturating_sub(10),
            };
            *digits = [digit(byte >> 4), digit(byte & 15)];
        }
        name
    }
}

/// The store, and the memory that is shared with it.
pub trait Shop {
    /// A file that is open.
    type File: Copy;
    /// How many bytes the memory has.
    fn room(&self) -> u64;
    /// Find a program by its name.
    ///
    /// # Errors
    /// As the store's client.
    fn find(&mut self, name: &[u8]) -> Result<(Self::File, Facts), No>;
    /// Read from this byte on, so many, into the memory from its byte `at`
    /// on: how many it were.
    ///
    /// # Errors
    /// As the store's client.
    fn read(&mut self, file: Self::File, part: (u64, u64), at: u64) -> Result<u64, No>;
    /// The eight bytes there, from a multiple of eight on. Nothing behind
    /// the end.
    fn word(&self, at: u64) -> Option<u64>;
    /// The file is not needed any more.
    fn close(&mut self, file: Self::File);
    /// Wait for a little while. Whether there is time to ask once more,
    /// since the last [`Shop::begins`].
    fn pause(&mut self) -> bool;
    /// It begins with a part.
    fn begins(&mut self);
}

/// The file it is at, and what of it is in the memory.
#[derive(Clone, Copy, Debug)]
struct Open<F> {
    file: F,
    hash: [u64; 4],
    from: u64,
    count: u64,
}

/// What it remembers.
#[derive(Debug)]
pub struct Fetches<S: Shop> {
    shop: S,
    open: Option<Open<S::File>>,
}

/// What becomes of a try that failed.
enum Then {
    /// It is over.
    Ends(NoFile),
    /// The store may have been started again, or had no time.
    Again,
}

/// What an error of the store's says about the file.
fn then(no: No) -> Then {
    match no {
        No::Nothing | No::NotThat => Then::Ends(NoFile::Absent),
        No::Damaged => Then::Ends(NoFile::Damaged),
        // The name was taken away, or it is not one that this may have.
        No::Call(Error::Kernel(Status::EmptySlot)) | No::Refused => Then::Ends(NoFile::Gone),
        _ => Then::Again,
    }
}

impl<S: Shop> Fetches<S> {
    /// One that has read nothing.
    pub const fn new(shop: S) -> Fetches<S> {
        Fetches { shop, open: None }
    }

    /// Bring the next part of what is wanted into `part`: how many words of
    /// it.
    ///
    /// # Errors
    /// Why it can't be had.
    pub fn bring(&mut self, wanted: &Wanted, part: &mut [u64; MOST_PART]) -> Result<usize, NoFile> {
        self.shop.begins();
        for _ in 0..MOST_TIMES {
            let why = match self.tries(wanted, part) {
                Ok(count) => return Ok(count),
                Err(why) => why,
            };
            // Whatever it was, the next try begins with the name.
            if let Some(open) = self.open.take() {
                self.shop.close(open.file);
            }
            if let Then::Ends(not) = why {
                return Err(not);
            }
            if !self.shop.pause() {
                break;
            }
        }
        Err(NoFile::Later)
    }

    fn tries(&mut self, wanted: &Wanted, part: &mut [u64; MOST_PART]) -> Result<usize, Then> {
        let length = Then::Ends(NoFile::Length);
        let most = u64::try_from(MOST_PART.saturating_mul(8)).unwrap_or(0);
        let needs = wanted.length.saturating_sub(wanted.from).min(most);
        let mut open = match self.open.take_if(|open| open.hash == wanted.hash) {
            Some(open) => open,
            None => {
                if let Some(other) = self.open.take() {
                    self.shop.close(other.file);
                }
                let (file, facts) = self.shop.find(&wanted.name()).map_err(then)?;
                Open {
                    file,
                    hash: wanted.hash,
                    from: 0,
                    count: self.is_it(file, &facts, wanted)?,
                }
            }
        };
        // It is closed with whatever fails from here on.
        self.open = Some(open);
        let end = wanted.from.saturating_add(needs);
        let has = open.from.saturating_add(open.count);
        let in_words = wanted.from.checked_sub(open.from).map(|at| at % 8) == Some(0);
        if !(in_words && end <= has) {
            (open.from, open.count) = (wanted.from, 0);
            let left = wanted.length.saturating_sub(wanted.from);
            let room = self.shop.room().min(left);
            if room < needs {
                return Err(Then::Ends(NoFile::Gone));
            }
            // The store may give fewer than it was asked for, but one.
            while open.count < needs {
                let part = (
                    open.from.saturating_add(open.count),
                    room.saturating_sub(open.count),
                );
                let count = self.shop.read(open.file, part, open.count);
                let count = count.map_err(then)?;
                if count == 0 {
                    return Err(length);
                }
                open.count = open.count.saturating_add(count.min(part.1));
            }
            self.open = Some(open);
        }
        let at = wanted.from.saturating_sub(open.from);
        let words = usize::try_from(needs.div_ceil(8)).unwrap_or(0);
        let places = (0u64..).map(|n| n.saturating_mul(8).saturating_add(at));
        for (word, at) in part.iter_mut().zip(places).take(words) {
            *word = self.shop.word(at).ok_or(Then::Ends(NoFile::Gone))?;
        }
        Ok(words)
    }

    /// Whether what was found can be the file: nought, for what of it was
    /// read.
    fn is_it(&mut self, file: S::File, facts: &Facts, wanted: &Wanted) -> Result<u64, Then> {
        let not = if facts.kind != Kind::File {
            NoFile::Absent
        } else if facts.size != wanted.length {
            NoFile::Length
        } else {
            return Ok(0);
        };
        self.shop.close(file);
        Err(Then::Ends(not))
    }
}
