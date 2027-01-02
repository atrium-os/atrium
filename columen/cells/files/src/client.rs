//! A client's side of the calls.

use crate::calls::*;
use crate::names::is_name;
use crate::{words, Facts, How, Kind, Time};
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
    /// [`NO_ROOM`].
    NoRoom,
    /// [`READ_ONLY`].
    ReadOnly,
    /// [`LATER`], and that was too late.
    Later,
    /// [`THERE`].
    There,
    /// [`CHANGED`].
    Changed,
    /// [`NOT_EMPTY`].
    NotEmpty,
    /// An answer this does not know.
    Answer(u16),
}

/// A file or directory that was found.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct File {
    epoch: u64,
    number: u64,
}

/// A file that has no name yet. It can be read as one: [`Draft::file`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Draft(File);

impl Draft {
    /// It, to be read, asked about and closed.
    #[must_use]
    pub const fn file(self) -> File {
        self.0
    }
}

/// What a step of freeing has done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Tended {
    /// There is more to do at once.
    pub more: bool,
    /// How many bytes can be written now without anything being freed
    /// before, if the store knows it already.
    pub room: Option<u64>,
}

/// How often a change is asked for that isn't done yet: a store looks
/// through its volume before the first one.
const MOST_TIMES: u32 = 10_000;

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
            NO_ROOM => No::NoRoom,
            READ_ONLY => No::ReadOnly,
            LATER => No::Later,
            THERE => No::There,
            CHANGED => No::Changed,
            NOT_EMPTY => No::NotEmpty,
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

    /// Ask for a change until it is done, and answered with so many words.
    /// Each time has the patience that one call has.
    fn change<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        label: u16,
        words: Option<&[u64]>,
        now: impl Fn() -> u64,
    ) -> Result<Incoming, No> {
        let words = words.ok_or(No::Refused)?;
        for _ in 0..MOST_TIMES {
            match self.ask(k, (label, words), now()) {
                Err(No::Later) => {}
                other => return other,
            }
        }
        Err(No::Later)
    }

    /// Begin a draft, as this file or empty. It is there until it is
    /// closed ([`Self::close`]), and nobody else has it.
    ///
    /// # Errors
    /// [`No`].
    pub fn draft<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        file: Option<File>,
        now: impl Fn() -> u64,
    ) -> Result<Draft, No> {
        let file = file.unwrap_or(HERE);
        let words = [file.epoch, file.number];
        let answer = self.change(k, DRAFT, Some(&words), now)?;
        let word = |n| answer.word(k, n).ok_or(No::Answer(answer.label));
        Ok(Draft(File {
            epoch: word(0)?,
            number: word(1)?,
        }))
    }

    /// Write into a draft from this byte on. The answer: how many bytes
    /// were written, which may be fewer than there are, but one at least.
    ///
    /// # Errors
    /// [`No`].
    pub fn write<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        Draft(draft): Draft,
        at: u64,
        bytes: &[u8],
        now: impl Fn() -> u64,
    ) -> Result<usize, No> {
        let bytes = bytes.get(..MOST_WRITTEN).unwrap_or(bytes);
        let count = u64::try_from(bytes.len()).map_err(|_| No::Refused)?;
        let mut all = [0; ROOM];
        let head = [draft.epoch, draft.number, at, count];
        let words = with(&mut all, &head, &[bytes]);
        let answer = self.change(k, WRITE, words, now)?;
        written(k, &answer, bytes.len())
    }

    /// As [`Self::write`], `count` bytes of the memory that is shared with
    /// the store, from its byte `from` on.
    ///
    /// # Errors
    /// [`No`].
    pub fn write_from<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        Draft(draft): Draft,
        at: u64,
        (from, count): (u64, usize),
        now: impl Fn() -> u64,
    ) -> Result<usize, No> {
        let words = u64::try_from(count).map_err(|_| No::Refused)?;
        let words = [draft.epoch, draft.number, at, words, from];
        let answer = self.change(k, WRITE_FROM, Some(&words), now)?;
        written(k, &answer, count)
    }

    /// Have a draft end here.
    ///
    /// # Errors
    /// [`No`].
    pub fn cut<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        Draft(draft): Draft,
        size: u64,
        now: impl Fn() -> u64,
    ) -> Result<(), No> {
        let words = [draft.epoch, draft.number, size];
        self.change(k, CUT, Some(&words), now).map(drop)
    }

    /// Have the file of this path be what the draft is. When this is
    /// answered it is on the disk for certain; if it fails, the file is as
    /// it was, but after [`No::Failed`] and a failed call it may be either.
    ///
    /// # Errors
    /// [`No`].
    pub fn keep<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        Draft(draft): Draft,
        (directory, path): (File, &[u8]),
        (how, runs, time): (How, bool, Time),
        now: impl Fn() -> u64,
    ) -> Result<Facts, No> {
        let head = [
            draft.epoch,
            draft.number,
            within(draft, directory)?,
            word(how),
            time,
            if runs { RUNS } else { 0 },
            u64::try_from(path.len()).map_err(|_| No::Refused)?,
        ];
        let mut all = [0; ROOM];
        let words = with(&mut all, &head, &[path]);
        let answer = self.change(k, KEEP, words, now)?;
        facts(k, &answer, 1)
    }

    /// Make a directory of this path.
    ///
    /// # Errors
    /// [`No`], as for [`Self::keep`].
    pub fn make_directory<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        path: (File, &[u8]),
        time: Time,
        now: impl Fn() -> u64,
    ) -> Result<(), No> {
        self.names(k, MAKE_DIRECTORY, path, time, now)
    }

    /// Remove what has this path. A directory has to be empty.
    ///
    /// # Errors
    /// [`No`], as for [`Self::keep`].
    pub fn remove<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        path: (File, &[u8]),
        time: Time,
        now: impl Fn() -> u64,
    ) -> Result<(), No> {
        self.names(k, REMOVE, path, time, now)
    }

    fn names<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        label: u16,
        (directory, path): (File, &[u8]),
        time: Time,
        now: impl Fn() -> u64,
    ) -> Result<(), No> {
        let length = u64::try_from(path.len()).map_err(|_| No::Refused)?;
        let mut all = [0; ROOM];
        let head = [directory.epoch, directory.number, time, length];
        let words = with(&mut all, &head, &[path]);
        self.change(k, label, words, now).map(drop)
    }

    /// Have what has the first path have the second one instead. If there
    /// is a file it is replaced only with `replaces`.
    ///
    /// # Errors
    /// [`No`], as for [`Self::keep`]. [`No::Refused`] too if the paths are
    /// too long together: then a directory has to be found first.
    pub fn rename<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (from, path): (File, &[u8]),
        (to, new): (File, &[u8]),
        (replaces, time): (bool, Time),
        now: impl Fn() -> u64,
    ) -> Result<(), No> {
        let length = |path: &[u8]| u64::try_from(path.len()).map_err(|_| No::Refused);
        let epoch = if from.number == OWN { to } else { from };
        let head = [
            epoch.epoch,
            from.number,
            within(epoch, to)?,
            if replaces { ANY } else { NEW },
            time,
            length(path)?,
            length(new)?,
        ];
        let mut all = [0; ROOM];
        let words = with(&mut all, &head, &[path, new]);
        self.change(k, MOVE, words, now).map(drop)
    }

    /// Have the store go on for one step with freeing what nobody needs any
    /// more. The way to it needs the right [`MAY_TEND`].
    ///
    /// # Errors
    /// [`No`].
    pub fn tend<G: Gate>(self, k: &Kernel<'_, G>, now: u64) -> Result<Tended, No> {
        let answer = match self.ask(k, (TEND, &[]), now) {
            // The store is still finding out what is on the volume.
            Err(No::Later) => {
                return Ok(Tended {
                    more: true,
                    room: None,
                })
            }
            answer => answer?,
        };
        let word = |n| answer.word(k, n).ok_or(No::Answer(answer.label));
        Ok(Tended {
            more: word(1)? != 0,
            room: Some(word(2)?),
        })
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

/// The number of this file in a request of the other's epoch.
fn within(one: File, file: File) -> Result<u64, No> {
    if file.number != OWN && file.epoch != one.epoch {
        return Err(No::Stale);
    }
    Ok(file.number)
}

const fn word(how: How) -> u64 {
    match how {
        How::New => NEW,
        How::Any => ANY,
        How::Same => SAME,
    }
}

/// A request: these words, and behind them these bytes, each from a new
/// word on. Nothing if there is no room for that.
fn with<'a>(all: &'a mut [u64; ROOM], head: &[u64], parts: &[&[u8]]) -> Option<&'a [u64]> {
    let mut count = head.len();
    all.get_mut(..count)?.copy_from_slice(head);
    for part in parts {
        if !words::put(all.get_mut(count..)?, 0, part) {
            return None;
        }
        count = count.checked_add(part.len().div_ceil(8))?;
    }
    all.get(..count)
}

/// How many bytes were written, of so many.
fn written<G: Gate>(k: &Kernel<'_, G>, answer: &Incoming, most: usize) -> Result<usize, No> {
    let count = count(k, answer, 1, most).filter(|count| *count != 0);
    count.ok_or(No::Answer(answer.label))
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
