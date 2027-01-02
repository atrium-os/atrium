//! Ask this cell: for a stack, which has a lane, and for the uplink.

use crate::address::Address;
use crate::calls::{
    cable, came_back, whole, About, Fact, ABOUT, ABOUT_WORDS, ANOTHER, BEGIN, DONE, EXCHANGE, FACT,
    LOOK, MORE, MOST_FACTS, NETWORK, REFUSED, ROOM, SEEN, TOLD,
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
    /// How many slots the lane has.
    pub many: u8,
    /// The longest packet.
    pub longest: u16,
    /// How often the addresses became others.
    pub changes: u64,
}

/// How many addresses an answer to [`LOOK`] has at most.
const MOST_SEEN: usize = (ROOM - SEEN) / 2;

/// How things are, for the uplink.
#[derive(Clone, Copy, Debug)]
pub struct Seen {
    /// How often the cable was put in or pulled.
    pub changes: u64,
    /// It is in.
    pub is_in: bool,
    /// How many stacks there are.
    pub stacks: u64,
    /// The card's address, if there is a card.
    pub card: Option<[u8; 6]>,
    wanted: [Option<Address>; MOST_SEEN],
}

impl Seen {
    /// Whom somebody wants to reach, or sends to.
    pub fn wanted(&self) -> impl Iterator<Item = Address> + '_ {
        self.wanted.iter().flatten().copied()
    }
}

/// The slots that came back.
#[derive(Clone, Copy, Debug)]
pub struct Backs {
    /// How often the addresses became others.
    pub changes: u64,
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
        Ok((self.begins(k, Some(into), now)?, Cap::at(into)))
    }

    /// The same, for a cell that listens to the notification from its start
    /// ([`columen_rt::record::Given::Listens`]). It hears of the next filter by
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
            longest: u16::try_from(word(2)?).map_err(|_| odd)?,
            changes: word(3)?,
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
            words: [0; MOST_LANE_SLOTS],
            count,
        };
        let to = backs.words.get_mut(..count).ok_or(odd)?;
        for (n, word) in (2..).zip(to) {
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

    /// Of the uplink: how things are, and who is wanted since the last time.
    ///
    /// # Errors
    /// [`No`].
    pub fn look<G: Gate>(self, k: &Kernel<'_, G>, now: u64) -> Result<Seen, No> {
        let answer = self.ask(k, (LOOK, &[]), None, now)?;
        let word = |n| answer.word(k, n).ok_or(No::Answer(answer.label));
        let (changes, is_in) = cable(word(0)?);
        let count = usize::from(answer.words);
        let places = (SEEN..count).step_by(2).map(|n| (n, n.saturating_add(1)));
        let mut wanted = [None; MOST_SEEN];
        for (to, (high, low)) in wanted.iter_mut().zip(places) {
            *to = Some(whole([word(high)?, word(low)?]));
        }
        let [a, b, c, d, e, f, ..] = word(2)?.to_le_bytes();
        let card = [a, b, c, d, e, f];
        Ok(Seen {
            changes,
            is_in,
            stacks: word(1)?,
            card: (card != [0; 6]).then_some(card),
            wanted,
        })
    }

    /// Of the uplink: what one before it told of IPv4.
    ///
    /// # Errors
    /// [`No`].
    pub fn told<G: Gate>(self, k: &Kernel<'_, G>, now: u64) -> Result<[Option<Fact>; 3], No> {
        let answer = self.ask(k, (TOLD, &[]), None, now)?;
        let odd = No::Answer(answer.label);
        let mut facts = [None; 3];
        let places = (0..usize::from(answer.words)).step_by(FACT);
        for (to, at) in facts.iter_mut().zip(places) {
            let mut words = [0; FACT];
            for (n, word) in (at..).zip(&mut words) {
                *word = answer.word(k, n).ok_or(odd)?;
            }
            *to = Some(Fact::of(words).ok_or(odd)?);
        }
        Ok(facts)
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
