//! Ask for a name's addresses: for an app.

use crate::calls::{look, Heard, ANOTHER, DONE, FULL, HEAR, LOOK, REFUSED, ROOM};
use crate::known::Known;
use crate::message::Kind;
use crate::name::Name;
use columen_rt::cap::Kernel;
use columen_rt::ipc::Incoming;
use columen_rt::start::Service;
use columen_rt::{Error, Gate};

/// Why it did not work.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// There is no answer. What was asked may have been done.
    Call(Error),
    /// It is no name that is asked for, or not by this app: see [`Name::of`].
    Refused,
    /// The cell was started again, and what was asked is lost.
    Anew,
    /// The app has as many questions open as it may, at the cell of this
    /// epoch: it has to hear of one first. There may be some of which it knows
    /// nothing, if a call had no answer.
    Full(u64),
    /// Nothing came in time.
    Late,
    /// An answer this does not know.
    Answer(u16),
}

/// How often [`Names::addresses`] asks a cell that ends under way.
const TRIES: u32 = 4;

/// A way to it.
#[derive(Clone, Copy, Debug)]
pub struct Names(pub Service);

impl Names {
    fn ask<G: Gate>(
        service: Service,
        k: &Kernel<'_, G>,
        what: (u16, &[u64]),
        now: u64,
    ) -> Result<Incoming, No> {
        let answer = service.ask(k, what, None, now).map_err(No::Call)?;
        match answer.label {
            DONE => Ok(answer),
            REFUSED => Err(No::Refused),
            ANOTHER => Err(No::Anew),
            FULL => Err(No::Full(answer.word(k, 0).ok_or(No::Answer(FULL))?)),
            other => Err(No::Answer(other)),
        }
    }

    /// Ask for this name, as it is written: the cell's epoch, and the number
    /// of the question.
    ///
    /// # Errors
    /// [`No`].
    pub fn look<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (text, kind): (&[u8], Kind),
        now: u64,
    ) -> Result<(u64, u64), No> {
        let (words, count) = look(text, kind).ok_or(No::Refused)?;
        let words = words.get(..count).ok_or(No::Refused)?;
        let answer = Self::ask(self.0, k, (LOOK, words), now)?;
        let word = |n| answer.word(k, n).ok_or(No::Answer(answer.label));
        Ok((word(0)?, word(1)?))
    }

    /// Wait until this time for the next of the questions that is over.
    ///
    /// # Errors
    /// [`No`].
    pub fn hear<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        epoch: u64,
        (now, until): (u64, u64),
    ) -> Result<Heard, No> {
        let service = Service {
            patience: until.saturating_sub(now),
            ..self.0
        };
        let answer = Self::ask(service, k, (HEAR, &[epoch]), now)?;
        let odd = No::Answer(answer.label);
        let mut words = [0; ROOM];
        let words = words.get_mut(..answer.words.into()).ok_or(odd)?;
        for (n, to) in words.iter_mut().enumerate() {
            *to = answer.word(k, n).ok_or(odd)?;
        }
        Heard::of(words).ok_or(odd)
    }

    /// The addresses of this name by this time, or how it ended: what is known
    /// already, or what the cell says. For an app that asks for one at a time:
    /// what it hears of another question is thrown away.
    ///
    /// # Errors
    /// [`No`].
    pub fn addresses<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        known: &mut Known,
        (text, kind): (&[u8], Kind),
        (clock, until): (impl Fn() -> u64, u64),
    ) -> Result<Heard, No> {
        let name = Name::of(text).map_err(|_| No::Refused)?;
        if let Some(heard) = known.get(&name, kind, clock()) {
            return Ok(heard);
        }
        let mut last = No::Late;
        for _ in 0..TRIES {
            if clock() >= until {
                return Err(No::Late);
            }
            match self.once(k, (text, kind), (&clock, until)) {
                Ok(heard) => {
                    known.put((name, kind), heard, clock());
                    return Ok(heard);
                }
                // The next one has to be asked again.
                Err(no @ (No::Anew | No::Call(_))) => last = no,
                Err(no) => return Err(no),
            }
        }
        Err(last)
    }

    fn once<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        what: (&[u8], Kind),
        (clock, until): (&impl Fn() -> u64, u64),
    ) -> Result<Heard, No> {
        let mut asked = None;
        loop {
            let now = clock();
            if now >= until {
                return Err(No::Late);
            }
            let (epoch, number) = match asked {
                Some((epoch, number)) => (epoch, Some(number)),
                None => match self.look(k, what, now) {
                    // What is open is left of calls that had no answer. Once
                    // one of them is heard of there is room.
                    Err(No::Full(epoch)) => (epoch, None),
                    looked => {
                        asked = Some(looked?);
                        continue;
                    }
                },
            };
            let heard = self.hear(k, epoch, (now, until))?;
            if number == Some(heard.number) {
                return Ok(heard);
            }
        }
    }
}
