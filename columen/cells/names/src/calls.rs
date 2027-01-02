//! What an app and the cell for names say to each other
//! (docs/spec/columen-names.md §3).

use crate::message::{Addresses, Kind, MOST_ADDRESSES};
use crate::questions::Told;
use columen_filter::address::Address;
use columen_filter::calls::{halves, whole};

/// Ask for a name. Words: [`FOUR`] or [`SIX`], how many bytes the name has,
/// and these, eight in a word, the first lowest. Answer: the epoch, and the
/// number of the question.
pub const LOOK: u16 = 1;
/// Hear of the next question that is over. Words: the epoch. It is answered
/// when there is one ([`Heard`]); until then a second call of this takes the
/// place of the first.
pub const HEAR: u16 = 2;

/// The answer: done.
pub const DONE: u16 = 0;
/// It is no request, not for whoever asks, or a name that isn't asked for.
/// Also a [`HEAR`] whose place another one took.
pub const REFUSED: u16 = 1;
/// Of [`HEAR`]: this is another epoch, which the word says, or this instance
/// has asked nothing yet.
pub const ANOTHER: u16 = 2;
/// Of [`LOOK`]: as many are open as may be, those among them that are over and
/// not heard of.
pub const FULL: u16 = 3;

/// The right in a badge to ask for a name of the internet: the numbers are
/// those of the stack's rights ([`columen_stack::calls`]).
pub const INTERNET: u32 = columen_stack::calls::INTERNET;
/// And for one that only the network around here knows.
pub const AROUND: u32 = columen_stack::calls::AROUND;

/// The numbers by which this cell knows its stack, and the log.
pub const TO_STACK: u32 = 1;
/// See [`TO_STACK`].
pub const TO_LOG: u32 = 2;

/// Addresses of IPv4 are wanted.
pub const FOUR: u64 = 4;
/// Of IPv6.
pub const SIX: u64 = 6;

/// The longest text of a name, with a dot at its end.
pub const MOST_TEXT: usize = 254;
const TEXT_WORDS: usize = MOST_TEXT.div_ceil(8);
/// The most words of a request.
pub const ASK_ROOM: usize = 2 + TEXT_WORDS;
/// And of an answer.
pub const ROOM: usize = 6 + 2 * MOST_ADDRESSES;

const ADDRESSES: u64 = 1;
const NOTHING: u64 = 2;
const NOBODY: u64 = 3;
const STRANGE: u64 = 4;
const LONGER: u64 = 5;

/// The words of a [`LOOK`], and how many they are. Nothing if it is too long.
#[must_use]
pub fn look(text: &[u8], kind: Kind) -> Option<([u64; ASK_ROOM], usize)> {
    let (many, _) = many_of(text.len())?;
    let what = match kind {
        Kind::Four => FOUR,
        Kind::Six => SIX,
    };
    let mut words = [0; ASK_ROOM];
    let (head, rest) = words.split_first_chunk_mut::<2>()?;
    *head = [what, u64::try_from(text.len()).ok()?];
    for (to, from) in rest.iter_mut().zip(text.chunks(8)) {
        let mut bytes = [0; 8];
        bytes.get_mut(..from.len())?.copy_from_slice(from);
        *to = u64::from_le_bytes(bytes);
    }
    Some((words, many))
}

/// How many words that is for so many bytes, and how many of these are for the
/// name.
fn many_of(length: usize) -> Option<(usize, usize)> {
    let text = length.div_ceil(8);
    (length <= MOST_TEXT).then_some((text.checked_add(2)?, text))
}

/// What they ask: the name in `to`, how long it is, and the kind.
pub fn looked(words: &[u64], to: &mut [u8; MOST_TEXT + 2]) -> Option<(usize, Kind)> {
    let ([kind, length], text) = words.split_first_chunk::<2>()?;
    let length = usize::try_from(*length).ok()?;
    let (_, many) = many_of(length)?;
    if text.len() != many {
        return None;
    }
    let kind = match *kind {
        FOUR => Kind::Four,
        SIX => Kind::Six,
        _ => return None,
    };
    for (to, from) in to.chunks_mut(8).zip(text) {
        to.copy_from_slice(&from.to_le_bytes());
    }
    Some((length, kind))
}

/// How a question ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Heard {
    /// Of the cell that says it.
    pub epoch: u64,
    /// It grows with each network: what was said under another number may not
    /// be so any more.
    pub network: u64,
    /// Which question.
    pub number: u64,
    /// How it ended.
    pub told: Told,
    /// A bit for each of the addresses: whether it is around here.
    pub around: u8,
}

impl Heard {
    /// Its words, and how many they are.
    #[must_use]
    pub fn words(&self) -> ([u64; ROOM], usize) {
        let (how, seconds, all) = match &self.told {
            Told::Addresses(all) => (ADDRESSES, all.seconds, all.all()),
            Told::Nothing(seconds) => (NOTHING, *seconds, &[][..]),
            Told::Nobody => (NOBODY, 0, &[][..]),
            Told::Strange => (STRANGE, 0, &[][..]),
            Told::Longer => (LONGER, 0, &[][..]),
        };
        let head = [self.epoch, self.network, self.number, how];
        let head = head.into_iter().chain([seconds.into(), self.around.into()]);
        let addresses = all.iter().flat_map(|address| halves(*address));
        let mut words = [0; ROOM];
        let mut count = 0usize;
        for (to, from) in words.iter_mut().zip(head.chain(addresses)) {
            *to = from;
            count = count.saturating_add(1);
        }
        (words, count)
    }

    /// What they say.
    #[must_use]
    pub fn of(words: &[u64]) -> Option<Heard> {
        let (head, rest) = words.split_first_chunk::<6>()?;
        let [epoch, network, number, how, seconds, around] = *head;
        let (addresses, []) = rest.as_chunks::<2>() else {
            return None;
        };
        let seconds = u32::try_from(seconds).ok()?;
        let told = match (how, addresses.is_empty()) {
            (ADDRESSES, false) => {
                let all = addresses.iter().map(|halves| whole(*halves));
                Told::Addresses(Addresses::of(all, seconds)?)
            }
            (NOTHING, true) => Told::Nothing(seconds),
            (NOBODY, true) => Told::Nobody,
            (STRANGE, true) => Told::Strange,
            (LONGER, true) => Told::Longer,
            _ => return None,
        };
        Some(Heard {
            epoch,
            network,
            number,
            told,
            around: u8::try_from(around).ok()?,
        })
    }

    /// Each address, and whether it is around here.
    pub fn addresses(&self) -> impl Iterator<Item = (Address, bool)> + '_ {
        let all = match &self.told {
            Told::Addresses(all) => all.all(),
            _ => &[],
        };
        let bits = (0..u8::BITS).map(|n| self.around >> n & 1 != 0);
        all.iter().copied().zip(bits)
    }
}
const _: () = assert!(MOST_ADDRESSES <= 8);
