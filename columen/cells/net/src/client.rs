//! The client's side of the calls.

use crate::calls::{
    came_back, give, wakes, ANOTHER, BEGIN, DONE, ENDS, EXCHANGE, LINK, MAY, REFUSED, ROOM,
};
use crate::{Back, Give, Wakes, MOST_SLOTS};
use columen_abi::{ObjectType, SlotAddr, Taking};
use columen_rt::cap::{Cap, Kernel, Notification};
use columen_rt::ipc::{self, Incoming, Message};
use columen_rt::start::Service;
use columen_rt::{Error, Gate};

/// The right that the client has to have in the plan.
pub const RIGHT: u32 = MAY;

/// Why it is not done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum No {
    /// The call itself failed. Nobody knows who has which slot then, until
    /// [`Network::begin`] says it.
    Call(Error),
    /// [`REFUSED`]: nothing was done.
    Refused,
    /// The driver was started again, or will be: what it had is lost, all
    /// slots are the client's, and it begins anew.
    Anew,
    /// An answer this does not know.
    Answer(u16),
}

/// What there is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Begun {
    /// For every exchange from now on.
    pub epoch: u64,
    /// The card's address.
    pub address: [u8; 6],
    /// The longest frame that it sends.
    pub longest: u16,
    /// How many slots there are.
    pub slots: u8,
    /// How many of them may be given to be sent at a time.
    pub sends: u8,
    /// And how many to be filled.
    pub fills: u8,
    /// A bit for each that the driver has.
    pub given: u128,
}

/// What went over the wire since the epoch began.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Link {
    /// The epoch.
    pub epoch: u64,
    /// The cable is in.
    pub is_in: bool,
    /// Frames sent, and their bytes.
    pub sent: [u64; 2],
    /// Frames received, and their bytes.
    pub came: [u64; 2],
    /// Slots that came back with no frame in them.
    pub empty: u64,
}

/// The slots that came back.
#[derive(Clone, Copy, Debug)]
pub struct Backs {
    words: [u64; MOST_SLOTS],
    count: usize,
}

impl Backs {
    /// Each of them.
    pub fn iter(&self) -> impl Iterator<Item = (u8, Back)> + '_ {
        let words = self.words.iter().take(self.count);
        words.filter_map(|word| came_back(*word))
    }
}

/// A way to the network driver.
#[derive(Clone, Copy, Debug)]
pub struct Network(pub Service);

impl Network {
    fn ask<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        (label, words): (u16, &[u64]),
        into: Option<SlotAddr>,
        now: u64,
    ) -> Result<Incoming, No> {
        let buffer = k.buffer.ok_or(No::Call(Error::NoBuffer))?;
        let kind = 1 << ObjectType::Notification.raw();
        let (slots, kinds) = into.map_or((0, 0), |_| (1, kind));
        let taking = Taking::new(slots, false, false, kinds);
        let taking = taking.ok_or(No::Call(Error::TooLong))?;
        buffer
            .take_into(into.as_slice(), taking)
            .map_err(No::Call)?;
        let message = Message {
            label,
            words,
            caps: &[],
        };
        let until = now.saturating_add(self.0.patience);
        let answer = ipc::call(k, self.0.way, &message, until);
        // The slot is full now, or another's to use: no later message is
        // to name it.
        let nothing = Taking::new(0, false, false, 0);
        let nothing = nothing.ok_or(No::Call(Error::TooLong))?;
        buffer.take_into(&[], nothing).map_err(No::Call)?;
        let answer = answer.map_err(No::Call)?;
        match answer.label {
            DONE => Ok(answer),
            REFUSED => Err(No::Refused),
            ANOTHER | ENDS => Err(No::Anew),
            other => Err(No::Answer(other)),
        }
    }

    /// Who has what, and the notification that wakes this cell, into the
    /// empty slot `into`. It wakes nobody once the driver has ended: a wait
    /// fails then.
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
    /// ([`columen_rt::record::Given::Listens`]). It hears of the next driver by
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
        let byte = |n| u8::try_from(word(n)?).map_err(|_| odd);
        let [a, b, c, d, e, f, ..] = word(1)?.to_le_bytes();
        Ok(Begun {
            epoch: word(0)?,
            address: [a, b, c, d, e, f],
            longest: u16::try_from(word(2)?).map_err(|_| odd)?,
            slots: byte(3)?,
            sends: byte(4)?,
            fills: byte(5)?,
            given: u128::from(word(6)?) | u128::from(word(7)?) << 64,
        })
    }

    /// Give these slots, and have back what the card is done with. To be
    /// woken, all bits are taken from the notification before this, and
    /// not after.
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
        let count = usize::from(answer.words).checked_sub(1).ok_or(odd)?;
        let mut backs = Backs {
            words: [0; MOST_SLOTS],
            count,
        };
        let to = backs.words.get_mut(..count).ok_or(odd)?;
        for (n, word) in (1..).zip(to) {
            *word = answer.word(k, n).ok_or(odd)?;
        }
        Ok(backs)
    }

    /// The cable, and what went over it.
    ///
    /// # Errors
    /// [`No`].
    pub fn link<G: Gate>(self, k: &Kernel<'_, G>, now: u64) -> Result<Link, No> {
        let answer = self.ask(k, (LINK, &[]), None, now)?;
        let word = |n| answer.word(k, n).ok_or(No::Answer(answer.label));
        Ok(Link {
            epoch: word(0)?,
            is_in: word(1)? != 0,
            sent: [word(2)?, word(3)?],
            came: [word(4)?, word(5)?],
            empty: word(6)?,
        })
    }
}
