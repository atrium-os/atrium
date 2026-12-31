//! Whoever changes files in the boot test
//! (`columen_supervisor::trial::changes`), and whoever tidies up after it.
//! What was said to be done has to be there still, whichever of the store
//! and the disk's driver ended since.

use crate::reads::{done, is, Is};
use columen_files::calls::{MAY_READ, MAY_TEND, MAY_WRITE};
use columen_files::client::{Draft, File, Files, No, Tended, HERE};
use columen_files::{How, Time};
use columen_rt::arch::own::counter;
use columen_rt::cap::Kernel;
use columen_rt::start::{Mapped, Service};
use columen_rt::Gate;
use columen_supervisor::trial::changes::{size, COUNT, FILES, NEW};
use columen_supervisor::trial::{
    sector_word, FILES_CHANGES, FILES_READS, FILES_SHARE, FILES_TIDIES,
};

// What the trial's plan says in numbers is what the store takes it for.
const _: () = assert!(
    FILES_READS == MAY_READ
        && FILES_CHANGES % (1 << 8) == MAY_READ | MAY_WRITE
        && FILES_TIDIES == MAY_TEND
);

/// The bytes that it shares with the store.
const SHARED: usize = 1 << FILES_SHARE;
/// When everything of it was changed.
const NOW: Time = 1_800_000_000_000_000_000;

/// Whoever changes files.
pub struct Changes<'a, G: Gate> {
    k: Kernel<'a, G>,
    files: Files,
    shared: Mapped,
    /// How many rounds were said to be done.
    told: u64,
}

/// The name of something of a round, by this letter.
fn name(letter: u8, number: u64) -> [u8; 9] {
    let mut name = [letter; 9];
    let mut left = number;
    for digit in name.iter_mut().skip(1).rev() {
        let [low, ..] = (left % 10).to_le_bytes();
        *digit = low.saturating_add(b'0');
        left /= 10;
    }
    name
}

impl<'a, G: Gate> Changes<'a, G> {
    /// By this way, with this memory that is shared.
    pub const fn new(k: Kernel<'a, G>, files: Service, shared: Mapped) -> Changes<'a, G> {
        Changes {
            k,
            files: Files(files),
            shared,
            told: 0,
        }
    }

    fn find(&self, path: &[u8]) -> Result<Option<(File, u64)>, No> {
        match self.files.find(&self.k, HERE, path, counter()) {
            Ok((file, facts)) => Ok(Some((file, facts.size))),
            Err(No::Nothing) => Ok(None),
            Err(no) => Err(no),
        }
    }

    /// Do something with a file and close it, however that went.
    fn with<T>(&self, file: File, it: impl FnOnce() -> Is<T>) -> Is<T> {
        let is = it();
        let closed = done(self.files.close(&self.k, file, counter()), 1);
        is.and_then(|is| closed.map(|()| is))
    }

    /// How many rounds are done, by what is there. The file that says so,
    /// if there is one, stays open.
    fn count(&self) -> Is<(Option<File>, u64)> {
        let Some((file, size)) = done(self.find(COUNT), 2)? else {
            return Ok((None, 0));
        };
        let rounds = size / 8;
        let good = || {
            is(size.is_multiple_of(8) && rounds != 0, 3)?;
            let mut last = [0u8; 8];
            let at = size.saturating_sub(8);
            let read = self.files.read(&self.k, file, at, &mut last, counter());
            is(done(read, 4)? == 8, 5)?;
            is(u64::from_le_bytes(last) == rounds, 6)
        };
        match good() {
            Ok(()) => Ok((Some(file), rounds)),
            Err(wrong) => self.with(file, || Err(wrong)),
        }
    }

    /// One round more. How many are done then.
    pub fn round(&mut self) -> Is<u64> {
        let (count, rounds) = self.count()?;
        if let Some(count) = count {
            self.with(count, || Ok(()))?;
        }
        // What was said to be done is there, and at most one more that
        // nobody heard of.
        let known = self.told;
        is(
            known == 0 || rounds == known || Some(rounds) == known.checked_add(1),
            10,
        )?;
        self.told = rounds;
        // What was done last is as it was made, and the oldest but one: in
        // place of the oldest there may be the next, if that was begun.
        for back in [0, FILES.saturating_sub(2)] {
            if let Some(round) = rounds.checked_sub(back).filter(|round| *round != 0) {
                self.looks(round)?;
            }
        }
        let round = rounds.saturating_add(1);
        self.makes(round)?;
        self.moves(round)?;
        self.notes(round)?;
        self.told = round;
        Ok(round)
    }

    /// One step of tidying up, for one that is alone on its volume. Whether
    /// there is more to do.
    pub fn tidies(&self) -> Is<bool> {
        done(self.files.tend(&self.k, counter()), 60).map(|tended| tended.more)
    }

    /// Make the new file of this round.
    fn makes(&self, round: u64) -> Is<()> {
        let size = size(round);
        let draft = done(self.files.draft(&self.k, None, counter), 20)?;
        self.with(draft.file(), || {
            let mut at = 0;
            while at < size {
                at = at.saturating_add(self.writes(draft, round, at)?);
            }
            // It has a little too much, that is cut off again.
            let more = self.files.write(&self.k, draft, size, b"too much", counter);
            is(done(more, 21)? == 8, 22)?;
            done(self.files.cut(&self.k, draft, size, counter), 23)?;
            let how = (How::Any, false, NOW);
            let kept = self.files.keep(&self.k, draft, (HERE, NEW), how, counter);
            is(done(kept, 24)?.size == size, 25)
        })
    }

    /// Write the next bytes of a round's file from the shared memory.
    fn writes(&self, draft: Draft, round: u64, at: u64) -> Is<u64> {
        let left = size(round).saturating_sub(at);
        let count = usize::try_from(left).unwrap_or(SHARED).min(SHARED);
        for (n, word) in (0..count).step_by(8).zip(at / 8..) {
            let word = sector_word(round, word).to_le_bytes();
            let (halves, _) = word.as_chunks::<4>();
            for (at, half) in (n..).step_by(4).zip(halves) {
                let half = u32::from_le_bytes(*half);
                self.shared.write32(at, half).ok_or(26u64)?;
            }
        }
        let from = self
            .files
            .write_from(&self.k, draft, at, (0, count), counter);
        // Eight at a time is easier for whoever writes the next.
        let count = u64::try_from(done(from, 27)?).map_err(|_| 28u64)?;
        is(count != 0 && (count.is_multiple_of(8) || count == left), 29)?;
        Ok(count)
    }

    /// Give it its name, in place of an older one's, and have another
    /// directory in place of the last.
    fn moves(&self, round: u64) -> Is<()> {
        let file = name(b'f', round % FILES);
        let (from, to) = ((HERE, NEW), (HERE, &file[..]));
        done(
            self.files.rename(&self.k, from, to, (true, NOW), counter),
            30,
        )?;
        let made = name(b'd', round);
        // It may have been made when this round was begun before.
        match self
            .files
            .make_directory(&self.k, (HERE, &made), NOW, counter)
        {
            Err(No::There) => {}
            other => done(other, 31)?,
        }
        let old = name(b'd', round.saturating_sub(1));
        match self.files.remove(&self.k, (HERE, &old), NOW, counter) {
            Err(No::Nothing) => Ok(()),
            other => done(other, 32),
        }
    }

    /// Note that this round is done.
    fn notes(&self, round: u64) -> Is<()> {
        let (count, rounds) = self.count()?;
        let make = || {
            is(rounds.checked_add(1) == Some(round), 40)?;
            let draft = done(self.files.draft(&self.k, count, counter), 41)?;
            self.with(draft.file(), || {
                let (at, word) = (rounds.saturating_mul(8), round.to_le_bytes());
                let wrote = self.files.write(&self.k, draft, at, &word, counter);
                is(done(wrote, 42)? == 8, 43)?;
                let how = if count.is_some() { How::Same } else { How::New };
                let kept = (how, false, NOW);
                let kept = self
                    .files
                    .keep(&self.k, draft, (HERE, COUNT), kept, counter);
                done(kept, 44).map(drop)
            })
        };
        match count {
            Some(file) => self.with(file, make),
            None => make(),
        }
    }

    /// Whether the file of this round is what it was made.
    fn looks(&self, round: u64) -> Is<()> {
        let path = name(b'f', round % FILES);
        let (file, length) = done(self.find(&path), 50)?.ok_or(51u64)?;
        self.with(file, || {
            is(length == size(round), 52)?;
            let mut at = 0;
            while at < length {
                let read = self
                    .files
                    .read_to(&self.k, file, (at, SHARED), 0, counter());
                let count = done(read, 53)?;
                is(count != 0, 54)?;
                for n in (0..count).step_by(4) {
                    // The last may have fewer than four.
                    let from = at.saturating_add(u64::try_from(n).unwrap_or(0));
                    let word = sector_word(round, from / 8);
                    let wanted = if from.is_multiple_of(8) {
                        word
                    } else {
                        word >> 32
                    };
                    let left = count.saturating_sub(n);
                    let mask = if left < 4 {
                        (1u64 << (left % 4 * 8)).wrapping_sub(1)
                    } else {
                        0xffff_ffff
                    };
                    let has = self.shared.read32(n).map(u64::from);
                    is(has.map(|has| has & mask) == Some(wanted & mask), 55)?;
                }
                at = at.saturating_add(u64::try_from(count).map_err(|_| 56u64)?);
                is(at.is_multiple_of(4) || at == length, 57)?;
            }
            Ok(())
        })
    }
}

/// One step of tidying up.
pub fn tidies<G: Gate>(k: &Kernel<'_, G>, files: Service) -> Is<Tended> {
    done(Files(files).tend(k, counter()), 1)
}
