//! Whoever reads the files of the boot test
//! (`columen_supervisor::trial::volume`): what it finds is held against
//! what the script put there.

use columen_files::client::{File, Files, No, Place, HERE};
use columen_files::{Facts, Kind};
use columen_rt::arch::own::counter;
use columen_rt::cap::Kernel;
use columen_rt::start::{Mapped, Service};
use columen_rt::Gate;
use columen_supervisor::trial::volume::{CHANGED, EMPTY, FILES, HURT, LINK, MANY, PROGRAM};
use columen_supervisor::trial::{sector_word, FILES_SHARE};

/// The bytes that it shares with the store.
const SHARED: usize = 1 << FILES_SHARE;
const CHUNK: usize = 4096;

/// What is not so, by a number; nought if whoever was asked was not there,
/// and it is to be tried again.
pub type Is<T> = Result<T, u64>;

/// The reader.
pub struct Reads<'a, G: Gate> {
    k: Kernel<'a, G>,
    files: Files,
    shared: Mapped,
}

pub fn is(good: bool, n: u64) -> Is<()> {
    good.then_some(()).ok_or(n)
}

/// What came of it, or by which number it is wrong.
pub fn done<T>(result: Result<T, No>, n: u64) -> Is<T> {
    result.map_err(|no| match no {
        No::Call(_) | No::Stale | No::Failed | No::TooMuch => 0,
        _ => n,
    })
}

/// That it was refused, and so.
fn refused<T>(result: Result<T, No>, why: No, n: u64) -> Is<()> {
    match result {
        Err(no) if no == why => Ok(()),
        Err(no) => done(Err(no), n),
        Ok(_) => Err(n),
    }
}

/// The byte of that file, unless it is in a hole.
fn byte(file: usize, at: usize) -> u8 {
    let file = u64::try_from(file).unwrap_or(u64::MAX);
    let word = u64::try_from(at / 8).unwrap_or(u64::MAX);
    let [.., last] = sector_word(file, word)
        .rotate_right(shift(at))
        .to_be_bytes();
    last
}

/// How far a byte is from the lowest of its eight, in bits.
fn shift(at: usize) -> u32 {
    u32::try_from(at % 8).unwrap_or(0).saturating_mul(8)
}

impl<'a, G: Gate> Reads<'a, G> {
    /// By this way, with this memory that is shared.
    pub const fn new(k: Kernel<'a, G>, files: Service, shared: Mapped) -> Reads<'a, G> {
        Reads {
            k,
            files: Files(files),
            shared,
        }
    }

    fn find(&self, path: &[u8]) -> Result<(File, Facts), No> {
        self.files.find(&self.k, HERE, path, counter())
    }

    fn close(&self, file: File, n: u64) -> Is<()> {
        done(self.files.close(&self.k, file, counter()), n)
    }

    /// Look at everything once.
    pub fn round(&self) -> Is<()> {
        for (number, (path, size, hole)) in FILES.into_iter().enumerate() {
            let is_noughts = |at: usize| hole.contains(&(at / CHUNK));
            let wanted = |at: usize| if is_noughts(at) { 0 } else { byte(number, at) };
            self.file(path, number == PROGRAM, (size, 1), &wanted)?;
        }
        self.small()?;
        self.others()?;
        self.many()?;
        self.outside()?;
        self.hurt()
    }

    /// Read a file from there on to its end, a piece at a time, each to
    /// another place in what is shared.
    fn file(
        &self,
        path: &[u8],
        runs: bool,
        (size, from): (usize, usize),
        wanted: &impl Fn(usize) -> u8,
    ) -> Is<()> {
        let (file, facts) = done(self.find(path), 1)?;
        let length = u64::try_from(size).map_err(|_| 2u64)?;
        let good = Facts {
            kind: Kind::File,
            size: length,
            changed: CHANGED,
            runs,
        };
        is(facts == good, 3)?;
        is(done(self.files.is(&self.k, file, counter()), 4)? == good, 5)?;
        let mut from = from;
        while from < size {
            // Where it begins in the shared memory is no multiple of
            // anything, and what is around it stays.
            let at = from % 61 + 5;
            let room = SHARED.saturating_sub(at).saturating_sub(1);
            self.shared.write8(at.saturating_sub(1), 0xa5).ok_or(6u64)?;
            let piece = (u64::try_from(from).map_err(|_| 6u64)?, room);
            let to = u64::try_from(at).map_err(|_| 6u64)?;
            let read = self.files.read_to(&self.k, file, piece, to, counter());
            let count = done(read, 7)?;
            is(count != 0 && count <= size.saturating_sub(from), 8)?;
            is(self.shared.read8(at.saturating_sub(1)) == Some(0xa5), 9)?;
            is(
                self.shows(at, count, |n| wanted(from.saturating_add(n))),
                10,
            )?;
            from = from.saturating_add(count);
        }
        let end = self
            .files
            .read_to(&self.k, file, (length, 100), 0, counter());
        is(done(end, 11)? == 0, 12)?;
        // Beyond what is shared.
        let beyond = u64::try_from(SHARED).map_err(|_| 13u64)?;
        let read = self.files.read_to(&self.k, file, (0, 1), beyond, counter());
        refused(read, No::Refused, 13)?;
        self.close(file, 14)?;
        let gone = self.files.is(&self.k, file, counter());
        refused(gone, No::Refused, 15)
    }

    /// Whether so many bytes there are these. Four at a time where that can
    /// be, since a megabyte takes long enough.
    fn shows(&self, at: usize, count: usize, wanted: impl Fn(usize) -> u8) -> bool {
        let mut n = 0usize;
        while n < count {
            let here = at.saturating_add(n);
            let whole = here.is_multiple_of(4) && count.saturating_sub(n) >= 4;
            let good = if whole {
                let four = [0usize, 1, 2, 3].map(|more| wanted(n.saturating_add(more)));
                self.shared.read32(here) == Some(u32::from_le_bytes(four))
            } else {
                self.shared.read8(here) == Some(wanted(n))
            };
            if !good {
                return false;
            }
            n = n.saturating_add(if whole { 4 } else { 1 });
        }
        true
    }

    /// One that comes with the answer.
    fn small(&self) -> Is<()> {
        let [(path, size, _), ..] = FILES;
        let (file, _) = done(self.find(path), 20)?;
        let mut bytes = [0u8; 200];
        let read = self.files.read(&self.k, file, 0, &mut bytes, counter());
        is(done(read, 21)? == size, 22)?;
        let good = |(at, is): (usize, &u8)| *is == byte(0, at);
        is(bytes.iter().take(size).enumerate().all(good), 23)?;
        self.close(file, 24)
    }

    /// What has no bytes, or no file's.
    fn others(&self) -> Is<()> {
        let (file, facts) = done(self.find(EMPTY), 30)?;
        let mut bytes = [0u8; 64];
        let read = self.files.read(&self.k, file, 0, &mut bytes, counter());
        is((facts.size, done(read, 31)?) == (0, 0), 32)?;
        self.close(file, 33)?;

        let (path, to) = LINK;
        let (link, facts) = done(self.find(path), 34)?;
        let read = self.files.read(&self.k, link, 0, &mut bytes, counter());
        let count = done(read, 35)?;
        let good = facts.kind == Kind::Link && bytes.get(..count) == Some(to);
        is(good, 36)?;
        self.close(link, 37)?;
        refused(self.find(b"link/anything"), No::NotThat, 38)
    }

    /// A directory with many names, each of them once.
    fn many(&self) -> Is<()> {
        let (path, count) = MANY;
        let (directory, facts) = done(self.find(path), 40)?;
        is(facts.kind == Kind::Directory, 41)?;
        let (mut there, mut odd) = (0u128, false);
        let mut place = Place::FIRST;
        let mut calls = 0u32;
        while !place.is_end() {
            let each = |name: &[u8]| {
                let number = core::str::from_utf8(name).ok();
                let number = number.and_then(|name| name.parse::<u32>().ok());
                let bit = number.and_then(|n| 1u128.checked_shl(n)).unwrap_or(0);
                odd |= bit == 0 || there & bit != 0;
                there |= bit;
            };
            let next = self
                .files
                .list(&self.k, directory, &mut place, counter(), each);
            done(next, 42)?;
            calls = calls.saturating_add(1);
            is(calls < 1000, 43)?;
        }
        is(!odd && u64::from(there.count_ones()) == count, 44)?;
        self.close(directory, 45)
    }

    /// There is no way out of its own directory.
    fn outside(&self) -> Is<()> {
        for path in [
            &b"../secret"[..],
            b"/secret",
            b"..",
            b".",
            b"",
            b"in/../small",
        ] {
            refused(self.find(path), No::Refused, 50)?;
        }
        for path in [&b"secret"[..], b"other", b"own", b"trial/own/small"] {
            refused(self.find(path), No::Nothing, 51)?;
        }
        Ok(())
    }

    /// Of one that is damaged, what is before that is good, and it is said
    /// where it is damaged.
    fn hurt(&self) -> Is<()> {
        let (path, _, spoiled) = HURT;
        let (file, _) = done(self.find(path), 60)?;
        let mut from = 0;
        while from < spoiled {
            let at = u64::try_from(from).map_err(|_| 61u64)?;
            let read = self
                .files
                .read_to(&self.k, file, (at, 2 * spoiled), 0, counter());
            let count = done(read, 62)?;
            let number = FILES.len();
            let good = self.shows(0, count, |n| byte(number, from.saturating_add(n)));
            is(count != 0 && good, 63)?;
            from = from.saturating_add(count);
        }
        is(from == spoiled, 64)?;
        let at = u64::try_from(from).map_err(|_| 65u64)?;
        let read = self.files.read_to(&self.k, file, (at, 100), 0, counter());
        refused(read, No::Damaged, 66)?;
        self.close(file, 67)
    }
}
