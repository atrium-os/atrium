//! Ask this cell: for a stack, which has a lane, and for the uplink.

use crate::calls::{
    came_back, About, Fact, ABOUT, ABOUT_WORDS, ANOTHER, BEGIN, DONE, EXCHANGE, FACT, MORE,
    MOST_FACTS, NETWORK, REFUSED, ROOM,
};
use crate::rounds::{Done, MOST_LANE_SLOTS};
use columen_abi::SlotAddr;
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
    /// [`Filter::begin`] begins anew.
    Call(Error),
    /// [`REFUSED`]: nothing was done.
    Refused,
    /// The cell was started again: what it had is lost, all slots are the
    /// lane's, and it begins anew.
    Anew,
    /// An answer this does not know.
    Answer(u16),
}

/// What there is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Begun {
    /// For every exchange from now on.
    pub epoch: u64,
    /// How many slots the lane has; for the uplink how many lanes there are.
    pub many: u8,
    /// The longest packet.
    pub longest: u16,
    /// How often the addresses became others.
    pub changes: u64,
}

/// The slots that came back.
#[derive(Clone, Copy, Debug)]
pub struct Backs {
    words: [u64; MOST_LANE_SLOTS],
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
pub struct Filter(pub Service);

impl Filter {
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
            other => Err(No::Answer(other)),
        }
    }

    /// Begin, and have the notification that wakes this cell in the empty
    /// slot `into`. It wakes nobody once the filter has ended: a wait fails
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
        let answer = self.ask(k, (BEGIN, &[]), Some(into), now)?;
        let odd = No::Answer(answer.label);
        let word = |n| answer.word(k, n).ok_or(odd);
        let begun = Begun {
            epoch: word(0)?,
            many: u8::try_from(word(1)?).map_err(|_| odd)?,
            longest: u16::try_from(word(2)?).map_err(|_| odd)?,
            changes: word(3)?,
        };
        Ok((begun, Cap::at(into)))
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
        let count = usize::from(answer.words).checked_sub(1).ok_or(odd)?;
        let mut backs = Backs {
            words: [0; MOST_LANE_SLOTS],
            count,
        };
        let to = backs.words.get_mut(..count).ok_or(odd)?;
        for (n, word) in (1..).zip(to) {
            *word = answer.word(k, n).ok_or(odd)?;
        }
        Ok(backs)
    }

    /// Who this lane is, and what became of its packets.
    ///
    /// # Errors
    /// [`No`].
    pub fn about<G: Gate>(self, k: &Kernel<'_, G>, now: u64) -> Result<About, No> {
        let answer = self.ask(k, (ABOUT, &[]), None, now)?;
        let mut words = [0; ABOUT_WORDS];
        for (n, word) in words.iter_mut().enumerate() {
            *word = answer.word(k, n).ok_or(No::Answer(answer.label))?;
        }
        Ok(About::of(&words))
    }

    /// Of the uplink: this is the network, and nothing of what it was before
    /// if `anew`.
    ///
    /// # Errors
    /// [`No`]; [`No::Refused`] if one of them can't be, and for more than
    /// [`MOST_FACTS`].
    pub fn tell<G: Gate>(
        self,
        k: &Kernel<'_, G>,
        facts: &[Fact],
        anew: bool,
        now: u64,
    ) -> Result<(), No> {
        let mut words = [0u64; MOST_FACTS * FACT];
        let (places, _) = words.as_chunks_mut::<FACT>();
        for (to, fact) in places.iter_mut().zip(facts) {
            *to = fact.words();
        }
        let count = facts.len().checked_mul(FACT).ok_or(No::Refused)?;
        let words = words.get(..count).ok_or(No::Refused)?;
        let label = if anew { NETWORK } else { MORE };
        self.ask(k, (label, words), None, now).map(|_| ())
    }
}
