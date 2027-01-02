//! A client's side of the calls.

use crate::areas::Area;
use crate::calls::{
    DONE, FAILED, FLUSH, MOST_SECTORS, MOST_WORDS, PLACE, READ, READ_ONLY, READ_TO, REFUSED, SIZE,
    WAITS, WRITE, WRITE_FROM,
};
use crate::SECTOR_WORDS;
use columen_abi::Taking;
use columen_rt::cap::Kernel;
use columen_rt::ipc::{self, Incoming, Message};
use columen_rt::start::{Mapped, Service};
use columen_rt::{Error, Gate};

/// Why it is not done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// The call itself failed. Of a write nobody knows then how much of it
    /// is done.
    Call(Error),
    /// [`REFUSED`]: nothing was done.
    Refused,
    /// [`WAITS`]: nobody has said yet where this client's place is.
    Waits,
    /// [`FAILED`], in this epoch.
    Failed(u64),
    /// An answer this does not know.
    Answer(u16),
}

/// What disk it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Size {
    /// Another one after the driver was started again: what was written
    /// before that and not flushed may be gone.
    pub epoch: u64,
    /// How many sectors it has.
    pub sectors: u64,
    /// It can't be written.
    pub read_only: bool,
}

/// A way to the disk.
#[derive(Clone, Copy, Debug)]
pub struct Sectors(pub Service);

impl Sectors {
    fn ask<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (label, words): (u16, &[u64]),
        now: u64,
    ) -> Result<(u64, Incoming), No> {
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
        let epoch = answer.word(k, 0);
        match (answer.label, epoch) {
            (DONE, Some(epoch)) => Ok((epoch, answer)),
            (FAILED, Some(epoch)) => Err(No::Failed(epoch)),
            (REFUSED, _) => Err(No::Refused),
            (WAITS, _) => Err(No::Waits),
            (other, _) => Err(No::Answer(other)),
        }
    }

    /// What disk it is.
    ///
    /// # Errors
    /// [`No`].
    pub fn size<G: Gate>(self, k: &Kernel<'_, G>, now: u64) -> Result<Size, No> {
        let (epoch, answer) = self.ask(k, (SIZE, &[]), now)?;
        let word = |n| answer.word(k, n).ok_or(No::Answer(answer.label));
        Ok(Size {
            epoch,
            sectors: word(1)?,
            read_only: word(2)? & READ_ONLY != 0,
        })
    }

    /// Read the sectors from this one on, as many as `into` has:
    /// [`MOST_SECTORS`] at most. The answer: the epoch.
    ///
    /// # Errors
    /// [`No`]; nothing in `into` is good then.
    pub fn read<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        first: u64,
        into: &mut [u64],
        now: u64,
    ) -> Result<u64, No> {
        let count = sectors(into).ok_or(No::Refused)?;
        let (epoch, answer) = self.ask(k, (READ, &[first, count]), now)?;
        let odd = No::Answer(answer.label);
        if Some(usize::from(answer.words)) != into.len().checked_add(1) {
            return Err(odd);
        }
        for (n, word) in (1..).zip(into) {
            *word = answer.word(k, n).ok_or(odd)?;
        }
        Ok(epoch)
    }

    /// Write these sectors from this one on, as many as for
    /// [`Self::read`]. The answer: the epoch. They are on the disk for
    /// certain when a [`Self::flush`] answers with the same one.
    ///
    /// # Errors
    /// [`No`]. If it is not [`No::Refused`] an unknown part is written.
    pub fn write<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        first: u64,
        from: &[u64],
        now: u64,
    ) -> Result<u64, No> {
        let count = sectors(from).ok_or(No::Refused)?;
        let mut words = [0u64; 2 + MOST_WORDS];
        let all = [first, count].into_iter().chain(from.iter().copied());
        for (to, from) in words.iter_mut().zip(all) {
            *to = from;
        }
        let words = words.get(..from.len().saturating_add(2));
        let words = words.ok_or(No::Refused)?;
        self.ask(k, (WRITE, words), now).map(|(epoch, _)| epoch)
    }

    /// Have everything on the disk for certain that was written before in
    /// the epoch that this answers.
    ///
    /// # Errors
    /// [`No`].
    pub fn flush<G: Gate>(self, k: &Kernel<'_, G>, now: u64) -> Result<u64, No> {
        self.ask(k, (FLUSH, &[]), now).map(|(epoch, _)| epoch)
    }

    /// The place of this number is there. The answer: the epoch in which
    /// it is.
    ///
    /// # Errors
    /// [`No`]. [`No::Refused`] if something else was said of it, or it
    /// can't be there.
    pub fn place<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        number: u8,
        area: Area,
        epoch: u64,
        now: u64,
    ) -> Result<u64, No> {
        let words = [
            number.into(),
            area.first,
            area.count,
            area.writable.into(),
            epoch,
        ];
        self.ask(k, (PLACE, &words), now).map(|(epoch, _)| epoch)
    }
}

/// The disk, with memory that is shared with its driver: for more sectors
/// at a time, and without a copy.
#[derive(Clone, Copy, Debug)]
pub struct Wide {
    disk: Sectors,
    memory: Mapped,
}

impl Wide {
    /// With this memory, which is shared with that service. What disk it is
    /// is asked first: until something was answered, the driver may still be
    /// at work there for the instance before this one.
    ///
    /// # Errors
    /// [`No`].
    pub fn over<G: Gate>(
        k: &Kernel<'_, G>,
        disk: Sectors,
        memory: Mapped,
        now: u64,
    ) -> Result<(Size, Wide), No> {
        let size = disk.size(k, now)?;
        Ok((size, Wide { disk, memory }))
    }

    /// What is shared. The driver's device may write there at any time.
    #[must_use]
    pub const fn memory(&self) -> &Mapped {
        &self.memory
    }

    /// Read `count` sectors from `first` on to the byte `at` of the memory
    /// and what follows it. The answer: the epoch.
    ///
    /// # Errors
    /// [`No`]. If it is not [`No::Refused`] nobody knows what is there; and
    /// after [`No::Call`] the driver may be at work still, until it answers
    /// something else.
    pub fn read<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        (first, count): (u64, u64),
        at: u64,
        now: u64,
    ) -> Result<u64, No> {
        let answer = self.disk.ask(k, (READ_TO, &[first, count, at]), now);
        answer.map(|(epoch, _)| epoch)
    }

    /// Write `count` sectors from `first` on, from there. As
    /// [`Sectors::write`].
    ///
    /// # Errors
    /// [`No`], as for [`Sectors::write`].
    pub fn write<G: Gate>(
        &self,
        k: &Kernel<'_, G>,
        (first, count): (u64, u64),
        at: u64,
        now: u64,
    ) -> Result<u64, No> {
        let answer = self.disk.ask(k, (WRITE_FROM, &[first, count, at]), now);
        answer.map(|(epoch, _)| epoch)
    }
}

/// How many sectors these words are, if one call can have them.
fn sectors(words: &[u64]) -> Option<u64> {
    let count = words.len().checked_div(SECTOR_WORDS)?;
    let whole = words.len().is_multiple_of(SECTOR_WORDS) && (1..=MOST_SECTORS).contains(&count);
    whole.then(|| u64::try_from(count).ok())?
}
