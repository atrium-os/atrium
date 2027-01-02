//! Ask the stack: for an app.

use crate::calls::{
    came_back, About, ABOUT, ABOUT_WORDS, ANOTHER, BEGIN, CLOSE, DONE, ECHO, EXCHANGE, FULL, LATER,
    OPEN, REFUSED, ROOM, UDP,
};
use crate::work::{Done, MOST_APP_SLOTS};
use columen_abi::SlotAddr;
use columen_filter::address::Address;
use columen_filter::calls::halves;
use columen_filter::packet::Kind;
use columen_net::calls::{give, wakes};
use columen_net::{Give, Wakes};
use columen_rt::cap::{Cap, Kernel, Notification};
use columen_rt::ipc::Incoming;
use columen_rt::start::Service;
use columen_rt::{Error, Gate};

/// Why it did not work.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// There is no answer. What was asked may have been done:
    /// [`Stack::begin`] begins anew.
    Call(Error),
    /// [`REFUSED`]: nothing was done.
    Refused,
    /// The stack was started again: what it had is lost, all slots are the
    /// app's, its sockets are gone, and it begins anew.
    Anew,
    /// The app has as many sockets as it may.
    Full,
    /// Not now: there is no network, or too many ports of the app's wait.
    Later,
    /// An answer this does not know.
    Answer(u16),
}

/// What there is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Begun {
    /// For every call from now on.
    pub epoch: u64,
    /// How many slots the app has.
    pub many: u8,
    /// How often the network changed.
    pub changes: u64,
}

/// The slots that came back.
#[derive(Clone, Copy, Debug)]
pub struct Backs {
    /// How often the network changed.
    pub changes: u64,
    words: [u64; MOST_APP_SLOTS],
    count: usize,
}

impl Backs {
    /// Each of them.
    pub fn iter(&self) -> impl Iterator<Item = (u8, Done)> + '_ {
        let words = self.words.iter().take(self.count);
        words.filter_map(|word| came_back(*word))
    }
}

/// A way to it.
#[derive(Clone, Copy, Debug)]
pub struct Stack(pub Service);

impl Stack {
    fn ask<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        what: (u16, &[u64]),
        into: Option<SlotAddr>,
        now: u64,
    ) -> Result<Incoming, No> {
        let answer = self.0.ask(k, what, into, now).map_err(No::Call)?;
        match answer.label {
            DONE => Ok(answer),
            REFUSED => Err(No::Refused),
            ANOTHER => Err(No::Anew),
            FULL => Err(No::Full),
            LATER => Err(No::Later),
            other => Err(No::Answer(other)),
        }
    }

    /// Begin, and have the notification that wakes this cell in the empty
    /// slot `into`. It wakes nobody once the stack has ended: a wait fails
    /// then.
    ///
    /// # Errors
    /// [`No`].
    pub fn begin<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        into: SlotAddr,
        now: u64,
    ) -> Result<(Begun, Cap<Notification>), No> {
        Ok((self.begins(k, Some(into), now)?, Cap::at(into)))
    }

    /// The same, for a cell that listens to the notification from its start
    /// ([`columen_rt::record::Given::Listens`]). It hears of the next stack by
    /// it, once that one is there.
    ///
    /// # Errors
    /// [`No`].
    pub fn begin_listening<G: Gate>(self, k: &Kernel<'_, G>, now: u64) -> Result<Begun, No> {
        self.begins(k, None, now)
    }

    fn begins<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        into: Option<SlotAddr>,
        now: u64,
    ) -> Result<Begun, No> {
        let answer = self.ask(k, (BEGIN, &[]), into, now)?;
        let odd = No::Answer(answer.label);
        let word = |n| answer.word(k, n).ok_or(odd);
        Ok(Begun {
            epoch: word(0)?,
            many: u8::try_from(word(1)?).map_err(|_| odd)?,
            changes: word(2)?,
        })
    }

    /// Give these slots, and have back what is done with. To be woken, all
    /// bits are taken from the notification before this, and not after.
    ///
    /// # Errors
    /// [`No`].
    pub fn exchange<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (epoch, wake): (u64, Wakes),
        gives: &[(u8, Give)],
        now: u64,
    ) -> Result<Backs, No> {
        let mut words = [0u64; ROOM];
        let first = [epoch, wakes(wake)].into_iter();
        let all = first.chain(gives.iter().map(|(slot, what)| give(*slot, *what)));
        for (to, from) in words.iter_mut().zip(all) {
            *to = from;
        }
        let words = words.get(..gives.len().saturating_add(2));
        let words = words.ok_or(No::Refused)?;
        let answer = self.ask(k, (EXCHANGE, words), None, now)?;
        let odd = No::Answer(answer.label);
        let count = usize::from(answer.words).checked_sub(2).ok_or(odd)?;
        let mut backs = Backs {
            changes: answer.word(k, 1).ok_or(odd)?,
            words: [0; MOST_APP_SLOTS],
            count,
        };
        let to = backs.words.get_mut(..count).ok_or(odd)?;
        for (n, word) in (2..).zip(to) {
            *word = answer.word(k, n).ok_or(odd)?;
        }
        Ok(backs)
    }

    /// What the network is.
    ///
    /// # Errors
    /// [`No`].
    pub fn about<G: Gate>(self, k: &Kernel<'_, G>, now: u64) -> Result<About, No> {
        let answer = self.ask(k, (ABOUT, &[]), None, now)?;
        let mut words = [0; ABOUT_WORDS];
        for (n, word) in words.iter_mut().enumerate() {
            *word = answer.word(k, n).ok_or(No::Answer(answer.label))?;
        }
        Ok(About::of(words))
    }

    /// A new socket, for everybody or for this one alone: its number and its
    /// port. Of an echo the port of the other end is nought.
    ///
    /// # Errors
    /// [`No`].
    pub fn open<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        epoch: u64,
        (kind, only): (Kind, Option<(Address, u16)>),
        now: u64,
    ) -> Result<(u64, u16), No> {
        let what = match kind {
            Kind::Udp => UDP,
            Kind::Echo => ECHO,
            Kind::Tcp => return Err(No::Refused),
        };
        let (address, port) = only.unwrap_or((Address(0), 0));
        let [high, low] = halves(address);
        let words = [epoch, what, high, low, port.into()];
        let answer = self.ask(k, (OPEN, &words), None, now)?;
        let odd = No::Answer(answer.label);
        let word = |n| answer.word(k, n).ok_or(odd);
        let port = u16::try_from(word(1)?).map_err(|_| odd)?;
        Ok((word(0)?, port))
    }

    /// The socket of this number isn't needed any more.
    ///
    /// # Errors
    /// [`No`]; [`No::Refused`] if there is none.
    pub fn close<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (epoch, number): (u64, u64),
        now: u64,
    ) -> Result<(), No> {
        self.ask(k, (CLOSE, &[epoch, number]), None, now)
            .map(|_| ())
    }
}
