//! The way of whoever may manage to the supervisor.
use crate::calls::{self, CUT_OFFS, EVENTS, LIST, RESTART, START, STATE, STOP};
use crate::events::{Event, What};
use crate::manage::{How, MOST_NAME};
use columen_abi::Taking;
use columen_rt::cap::{Cap, Endpoint, Kernel};
use columen_rt::ipc::{self, Message};
use columen_rt::{Error, Gate};

/// The supervisor's endpoint with the badge [`calls::MANAGER`].
#[derive(Clone, Copy, Debug)]
pub struct Manager(pub Cap<Endpoint>);

/// Why a request was not done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// The call itself failed: whether it was done is not known.
    Call(Error),
    /// [`calls::REFUSED`]: there is no such entry, or another request
    /// waits already.
    Refused,
    /// An answer this does not know.
    Answer(u64),
}

/// An entry of the plan.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Named {
    /// How many entries there are.
    pub entries: u64,
    name: [u8; MOST_NAME],
    length: usize,
}

impl Named {
    /// Its name, or the first part of a long one.
    #[must_use]
    pub fn name(&self) -> &[u8] {
        self.name.get(..self.length).unwrap_or(&self.name)
    }
}

/// How an entry is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct State {
    /// How far.
    pub how: How,
    /// How manieth instance the last one is.
    pub epoch: u64,
    /// The number of that one.
    pub number: u64,
    /// How often it failed within the last minute that it ran, which is
    /// longer than one by the clock for one that was started again since:
    /// from each `READY` to the end.
    pub failures_by_run_time: u64,
    /// Since when it waits for its program from the store, by the time
    /// counter, or nought.
    pub waits: u64,
    /// In counts, the longest that one step of the supervisor's took so
    /// far, whichever entry it was for.
    pub longest: u64,
}

impl Manager {
    fn ask<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        label: u16,
        entry: u64,
        deadline: u64,
    ) -> Result<[u64; 6], No> {
        // No answer brings a capability.
        let buffer = k.buffer.ok_or(No::Call(Error::NoBuffer))?;
        let nothing = Taking::new(0, false, false, 0).ok_or(No::Call(Error::TooLong))?;
        buffer.take_into(&[], nothing).map_err(No::Call)?;
        let message = Message {
            label,
            words: &[entry],
            caps: &[],
        };
        let answer = ipc::call(k, self.0, &message, deadline).map_err(No::Call)?;
        match answer.label {
            calls::DONE_SO => Ok(answer.first),
            calls::REFUSED => Err(No::Refused),
            other => Err(No::Answer(other.into())),
        }
    }

    /// Which entry this is, from nought on.
    ///
    /// # Errors
    /// [`No::Refused`] behind the last.
    pub fn list<G: Gate>(self, k: &Kernel<'_, G>, n: u64, deadline: u64) -> Result<Named, No> {
        let [entries, length, words @ ..] = self.ask(k, LIST, n, deadline)?;
        let mut name = [0u8; MOST_NAME];
        let (parts, _) = name.as_chunks_mut::<8>();
        for (to, from) in parts.iter_mut().zip(words) {
            *to = from.to_le_bytes();
        }
        let length = usize::try_from(length).unwrap_or(MOST_NAME).min(MOST_NAME);
        Ok(Named {
            entries,
            name,
            length,
        })
    }

    /// How it is.
    ///
    /// # Errors
    /// [`No::Refused`] if there is none.
    pub fn state<G: Gate>(self, k: &Kernel<'_, G>, n: u64, deadline: u64) -> Result<State, No> {
        let [how, epoch, number, failures, waits, longest] = self.ask(k, STATE, n, deadline)?;
        let how = How::ALL.into_iter().find(|h| h.raw() == how);
        Ok(State {
            how: how.ok_or(No::Answer(0))?,
            epoch,
            number,
            failures_by_run_time: failures,
            waits,
            longest,
        })
    }

    /// Whom the supervisor cut off, the latest first: the client's
    /// instance and the service's, the client's names that lead there,
    /// who called, for whom, and when.
    ///
    /// # Errors
    /// [`No::Refused`] behind the last.
    pub fn cut_off<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        n: u64,
        deadline: u64,
    ) -> Result<[u64; 6], No> {
        self.ask(k, CUT_OFFS, n, deadline)
    }

    /// What happened: the first event from this number on.
    ///
    /// # Errors
    /// [`No::Refused`] if there is none yet.
    pub fn event<G: Gate>(self, k: &Kernel<'_, G>, from: u64, deadline: u64) -> Result<Event, No> {
        let [number, at, instance, what @ ..] = self.ask(k, EVENTS, from, deadline)?;
        let [which, ..] = what;
        Ok(Event {
            number,
            at,
            instance,
            what: What::from_raw(what).ok_or(No::Answer(which))?,
        })
    }

    /// End it, and start it no more.
    ///
    /// # Errors
    /// [`No::Refused`] if there is none.
    pub fn stop<G: Gate>(self, k: &Kernel<'_, G>, n: u64, deadline: u64) -> Result<(), No> {
        self.ask(k, STOP, n, deadline).map(|_| ())
    }

    /// Start it, if it is down. Who runs and has lost its way to it, a
    /// bit for each entry: those have it again from their next start on.
    ///
    /// # Errors
    /// [`No::Refused`] if there is none.
    pub fn start<G: Gate>(self, k: &Kernel<'_, G>, n: u64, deadline: u64) -> Result<u64, No> {
        let [without, ..] = self.ask(k, START, n, deadline)?;
        Ok(without)
    }

    /// End it and start it again, whose users keep their ways to it: by
    /// [`Manager::stop`] and then [`Manager::start`] it can be down in
    /// between, and they lose them. Answer as to `start`.
    ///
    /// # Errors
    /// [`No::Refused`] if there is none.
    pub fn restart<G: Gate>(self, k: &Kernel<'_, G>, n: u64, deadline: u64) -> Result<u64, No> {
        let [without, ..] = self.ask(k, RESTART, n, deadline)?;
        Ok(without)
    }
}
