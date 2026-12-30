//! A client's side of the calls.

use crate::calls::{
    BEGINNING, CLOSE, DAMAGED, DIRECTORY, DONE, END, FAILED, FILE, FIND, FULL, IS, LINK, LIST,
    MOST_BYTES, MOST_NAMES, MOST_PATH, NOTHING, NOT_THAT, OTHER, OWN, READ, READ_TO, REFUSED, ROOM,
    RUNS, STALE, TOO_MUCH,
};
use crate::names::is_name;
use crate::{words, Facts, Kind};
use columen_abi::Taking;
use columen_rt::cap::Kernel;
use columen_rt::ipc::{self, Incoming, Message};
use columen_rt::start::Service;
use columen_rt::{Error, Gate};

/// Why it is not done. See the answers in [`crate::calls`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// The call itself failed.
    Call(Error),
    /// [`REFUSED`].
    Refused,
    /// [`NOTHING`].
    Nothing,
    /// [`NOT_THAT`].
    NotThat,
    /// [`FULL`].
    Full,
    /// [`STALE`]: it has to be found again.
    Stale,
    /// [`DAMAGED`].
    Damaged,
    /// [`FAILED`].
    Failed,
    /// [`TOO_MUCH`].
    TooMuch,
    /// An answer this does not know.
    Answer(u16),
}

/// A file or directory that was found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct File {
    epoch: u64,
    number: u64,
}

/// The client's own directory.
pub const HERE: File = File {
    epoch: 0,
    number: OWN,
};

/// How far a directory was listed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Place([u64; 2]);

impl Place {
    /// Its beginning.
    pub const FIRST: Place = Place(BEGINNING);

    /// Whether there is nothing more.
    #[must_use]
    pub fn is_end(self) -> bool {
        self.0 == END
    }
}

/// A way to a store.
#[derive(Clone, Copy, Debug)]
pub struct Files(pub Service);

impl Files {
    fn ask<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (label, words): (u16, &[u64]),
        now: u64,
    ) -> Result<Incoming, No> {
        let buffer = k.buffer.ok_or(No::Call(Error::NoBuffer))?;
        let nothing = Taking::new(0, false, false, 0);
        let nothing = nothing.ok_or(No::Call(Error::TooLong))?;
        buffer.take_into(&[], nothing).map_err(No::Call)?;
        let message = Message {
            label,
            words,
            caps: &[],
        };
        let until = now.saturating_add(self.0.patience);
        let answer = ipc::call(k, self.0.way, &message, until).map_err(No::Call)?;
        Err(match answer.label {
            DONE => return Ok(answer),
            REFUSED => No::Refused,
            NOTHING => No::Nothing,
            NOT_THAT => No::NotThat,
            FULL => No::Full,
            STALE => No::Stale,
            DAMAGED => No::Damaged,
            FAILED => No::Failed,
            TOO_MUCH => No::TooMuch,
            other => No::Answer(other),
        })
    }

    /// Find what has this path in that directory. It is open then, until
    /// [`Self::close`].
    ///
    /// # Errors
    /// [`No`].
    pub fn find<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        directory: File,
        path: &[u8],
        now: u64,
    ) -> Result<(File, Facts), No> {
        let mut all = [0u64; 3 + MOST_PATH / 8];
        let length = u64::try_from(path.len()).map_err(|_| No::Refused)?;
        for (to, word) in all
            .iter_mut()
            .zip([directory.epoch, directory.number, length])
        {
            *to = word;
        }
        let bytes = all.get_mut(3..).ok_or(No::Refused)?;
        if !words::put(bytes, 0, path) {
            return Err(No::Refused);
        }
        let count = path.len().div_ceil(8).saturating_add(3);
        let words = all.get(..count).ok_or(No::Refused)?;
        let answer = self.ask(k, (FIND, words), now)?;
        let word = |n| answer.word(k, n).ok_or(No::Answer(answer.label));
        let file = File {
            epoch: word(0)?,
            number: word(1)?,
        };
        Ok((file, facts(k, &answer, 2)?))
    }

    /// What it is.
    ///
    /// # Errors
    /// [`No`].
    pub fn is<G: Gate>(self, k: &Kernel<'_, G>, file: File, now: u64) -> Result<Facts, No> {
        let answer = self.ask(k, (IS, &[file.epoch, file.number]), now)?;
        facts(k, &answer, 1)
    }

    /// Read from this byte on into `into`. The answer: how many bytes there
    /// were, which may be fewer than it has room for, and none at the end
    /// alone.
    ///
    /// # Errors
    /// [`No`].
    pub fn read<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        file: File,
        from: u64,
        into: &mut [u8],
        now: u64,
    ) -> Result<usize, No> {
        let most = into.len().min(MOST_BYTES);
        let asked = u64::try_from(most).map_err(|_| No::Refused)?;
        let asked = [file.epoch, file.number, from, asked];
        let answer = self.ask(k, (READ, &asked), now)?;
        let odd = No::Answer(answer.label);
        let count = count(k, &answer, 1, most).ok_or(odd)?;
        let to = into.get_mut(..count).ok_or(odd)?;
        bytes(k, &answer, 2, to).then_some(count).ok_or(odd)
    }

    /// As [`Self::read`], `count` bytes into the memory that is shared with
    /// the store, from its byte `at` on.
    ///
    /// # Errors
    /// [`No`]. Nobody knows what is there then.
    pub fn read_to<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        file: File,
        (from, wanted): (u64, usize),
        at: u64,
        now: u64,
    ) -> Result<usize, No> {
        let asked = u64::try_from(wanted).map_err(|_| No::Refused)?;
        let asked = [file.epoch, file.number, from, asked, at];
        let answer = self.ask(k, (READ_TO, &asked), now)?;
        count(k, &answer, 1, wanted).ok_or(No::Answer(answer.label))
    }

    /// Give `each` the next names of a directory, as many as came with one
    /// answer. Where to go on is in `place` then.
    ///
    /// # Errors
    /// [`No`].
    pub fn list<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        directory: File,
        place: &mut Place,
        now: u64,
        mut each: impl FnMut(&[u8]),
    ) -> Result<(), No> {
        let [first, second] = place.0;
        let asked = [directory.epoch, directory.number, first, second];
        let answer = self.ask(k, (LIST, &asked), now)?;
        let odd = No::Answer(answer.label);
        let word = |n| answer.word(k, n).ok_or(odd);
        let next = [word(1)?, word(2)?];
        let count = count(k, &answer, 3, MOST_NAMES).ok_or(odd)?;
        let mut all = [0u8; MOST_NAMES];
        let there = usize::from(answer.words).checked_sub(4).ok_or(odd)?;
        let there = all.get_mut(..there.saturating_mul(8)).ok_or(odd)?;
        if !bytes(k, &answer, 4, there) {
            return Err(odd);
        }
        let mut rest: &[u8] = there;
        for _ in 0..count {
            let (length, more) = rest.split_first().ok_or(odd)?;
            let name = more.split_at_checked(usize::from(*length));
            let (name, more) = name.filter(|(name, _)| is_name(name)).ok_or(odd)?;
            each(name);
            rest = more;
        }
        place.0 = next;
        Ok(())
    }

    /// It is not needed any more.
    ///
    /// # Errors
    /// [`No`].
    pub fn close<G: Gate>(self, k: &Kernel<'_, G>, file: File, now: u64) -> Result<(), No> {
        let answer = self.ask(k, (CLOSE, &[file.epoch, file.number]), now);
        answer.map(|_| ())
    }
}

/// The word that says how many, if it is no more than that.
fn count<G: Gate>(k: &Kernel<'_, G>, answer: &Incoming, n: usize, most: usize) -> Option<usize> {
    let count = usize::try_from(answer.word(k, n)?).ok()?;
    (count <= most).then_some(count)
}

/// The bytes that begin with this word.
fn bytes<G: Gate>(k: &Kernel<'_, G>, answer: &Incoming, from: usize, into: &mut [u8]) -> bool {
    let mut all = [0u64; ROOM];
    let need = into.len().div_ceil(8);
    for (n, to) in (from..).zip(all.iter_mut().take(need)) {
        let Some(word) = answer.word(k, n) else {
            return false;
        };
        *to = word;
    }
    words::take(&all, into)
}

fn facts<G: Gate>(k: &Kernel<'_, G>, answer: &Incoming, from: usize) -> Result<Facts, No> {
    let odd = No::Answer(answer.label);
    let word = |n: usize| answer.word(k, from.saturating_add(n)).ok_or(odd);
    let kind = match word(0)? {
        FILE => Kind::File,
        DIRECTORY => Kind::Directory,
        LINK => Kind::Link,
        OTHER => Kind::Other,
        _ => return Err(odd),
    };
    Ok(Facts {
        kind,
        size: word(1)?,
        changed: word(2)?,
        runs: word(3)? & RUNS != 0,
    })
}
