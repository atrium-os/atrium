//! What an app and its stack say to each other
//! (docs/spec/columen-stack.md §3).
//!
//! Slots are given as to the driver ([`columen_net::calls::give`]). The
//! length of one is that of its head ([`crate::datagrams::Head`]) and of the
//! datagram together.

use crate::datagrams::{HEAD, LONGEST};
use crate::work::{Done, Not, MOST_APP_SLOTS};

/// An instance of an app begins: first of all. The sockets of the one before
/// are closed, and all slots are the app's. Answer: the epoch, how many slots
/// there are, and the number of changes ([`ABOUT`]). With it comes a
/// capability to the notification that wakes it, with the right to wait and
/// no other; but none to an app that listens to one from its start.
pub const BEGIN: u16 = 1;
/// Give slots, and have back those that are done with. Words: the epoch, what
/// to be woken for ([`columen_net::calls::wakes`]), and one for each slot
/// given. It is answered when the app had its turn: the epoch, the number of
/// changes ([`ABOUT`]), and one for each slot that comes back ([`back`]), all
/// there are.
pub const EXCHANGE: u16 = 2;
/// What the network is ([`About`]). Each change rings the app's
/// notification.
pub const ABOUT: u16 = 3;
/// A new socket. Words: the epoch, [`UDP`] or [`ECHO`], and who alone it is
/// for: an address in two words, the higher first, and a port. All noughts if
/// it is for everybody. An echo has no port. Answer: its number, and its
/// port.
pub const OPEN: u16 = 4;
/// A socket isn't needed any more. Words: the epoch, and its number.
pub const CLOSE: u16 = 5;

/// The answer: done.
pub const DONE: u16 = 0;
/// It is no request, not for whoever asks, or about a slot or a socket that
/// isn't the app's. Nothing was done. Also an [`EXCHANGE`] that waited when
/// another instance began.
pub const REFUSED: u16 = 1;
/// This is another epoch, which the word says, or the app did not begin.
/// Nothing was done.
pub const ANOTHER: u16 = 2;
/// Of [`OPEN`]: the app has as many sockets as it may.
pub const FULL: u16 = 3;
/// Of [`OPEN`]: not now. There is no network, or too many of the app's ports
/// wait.
pub const LATER: u16 = 4;

/// What a socket is for.
pub const UDP: u64 = 1;
/// See [`UDP`].
pub const ECHO: u64 = 2;

/// The numbers by which the stack knows the filter, and the log.
pub const TO_FILTER: u32 = 1;
/// See [`TO_FILTER`].
pub const TO_LOG: u32 = 2;

/// The right in a badge to ask at all. Who has it shares memory with the
/// stack.
pub const APP: u32 = 1;
/// The right to ask whether somebody is there.
pub const ECHOES: u32 = 2;
/// The right to begin with the internet.
pub const INTERNET: u32 = 4;
/// And with who is around here.
pub const AROUND: u32 = 8;

/// The right to ask the servers that the network named for names: no others
/// than those in [`About`], and at port 53 alone.
pub const NAMES: u32 = 16;

/// How many words [`About`] has.
pub const ABOUT_WORDS: usize = 7;
/// The most words of a request, and of an answer.
pub const ROOM: usize = 2 + MOST_APP_SLOTS;
const _: () = assert!(ROOM >= ABOUT_WORDS);

const WITH_AT: u32 = 16;
const KIND_AT: u32 = 32;
const SENT: u64 = 0;
const FILLED: u64 = 1;
const WAS_REFUSED: u64 = 2;
const TOO_LONG: u64 = 3;
const UNREACHABLE: u64 = 4;

const IN_AT: u32 = 16;
const BITS_AT: u32 = 24;

/// The word for a slot that comes back.
#[must_use]
pub fn back(slot: u8, how: Done) -> u64 {
    let (kind, with) = match how {
        Done::Sent => (SENT, 0),
        Done::Filled(length) => (FILLED, length),
        Done::Refused(not) => (WAS_REFUSED, not.number().into()),
        Done::TooLong(longest) => (TOO_LONG, longest),
        Done::Unreachable => (UNREACHABLE, 0),
    };
    u64::from(slot) | u64::from(with) << WITH_AT | kind << KIND_AT
}

/// What it says, if it is one.
#[must_use]
pub fn came_back(word: u64) -> Option<(u8, Done)> {
    let slot = u8::try_from(word & 0xffff).ok()?;
    let with = u16::try_from(word >> WITH_AT & 0xffff).ok()?;
    let long = usize::from(with);
    let how = match word >> KIND_AT {
        SENT if with == 0 => Done::Sent,
        FILLED if (HEAD..=HEAD.saturating_add(LONGEST)).contains(&long) => Done::Filled(with),
        WAS_REFUSED => Done::Refused(*Not::ALL.get(long)?),
        TOO_LONG if long <= LONGEST => Done::TooLong(with),
        UNREACHABLE if with == 0 => Done::Unreachable,
        _ => return None,
    };
    (usize::from(slot) < MOST_APP_SLOTS).then_some((slot, how))
}

/// What the network is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct About {
    /// It grows with each change of the others.
    pub changes: u64,
    /// How often the address or the ports became others: a socket that was
    /// opened before the last time has no port any more.
    pub networks: u64,
    /// The machine's address, if there is a network.
    pub four: Option<[u8; 4]>,
    /// How many bits of it are the network's.
    pub bits: u8,
    /// Who knows names. Nought is none.
    pub names: [[u8; 4]; 3],
    /// The longest datagram that can be sent from here.
    pub longest: u16,
    /// Whether the cable is in.
    pub is_in: bool,
}

impl About {
    /// Its words.
    #[must_use]
    pub fn words(&self) -> [u64; ABOUT_WORDS] {
        let word = |address: [u8; 4]| u64::from(u32::from_be_bytes(address));
        let [a, b, c] = self.names.map(word);
        let link = u64::from(self.longest) | u64::from(self.is_in) << IN_AT;
        let link = link | u64::from(self.bits) << BITS_AT;
        let four = word(self.four.unwrap_or([0; 4]));
        [self.changes, self.networks, four, a, b, c, link]
    }

    /// What they say.
    #[must_use]
    pub fn of([changes, networks, four, a, b, c, link]: [u64; ABOUT_WORDS]) -> About {
        let address = |word: u64| u32::try_from(word).unwrap_or(0).to_be_bytes();
        About {
            changes,
            networks,
            four: Some(address(four)).filter(|four| *four != [0; 4]),
            names: [a, b, c].map(address),
            longest: u16::try_from(link & 0xffff).unwrap_or(0),
            is_in: link >> IN_AT & 1 != 0,
            bits: u8::try_from(link >> BITS_AT & 0xff).unwrap_or(0),
        }
    }
}
