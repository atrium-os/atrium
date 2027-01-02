//! What the lanes, the uplink and this cell say to each other
//! (docs/spec/columen-network-filter.md §3, §6).
//!
//! Slots are given as to the driver ([`columen_net::calls::give`]), but what
//! is in them is a packet and not a frame.

use crate::address::Address;
use crate::packet::Why;
use crate::rounds::{Done, LONGEST, MOST_LANE_SLOTS};

/// An instance of a lane, or of the uplink, begins: first of all. What the
/// one before had here is forgotten, and all slots are the lane's. Answer:
/// the epoch, how many slots the lane has, the longest packet, and the
/// number of changes ([`ABOUT`]). With it comes a capability to the notification that
/// wakes it, with the right to wait and no other; but to one that listens to
/// it from its start ([`columen_rt::record::Given::Listens`]) nothing more.
pub const BEGIN: u16 = 1;
/// Of a lane: give slots, and have back those that are done with. Words: the
/// epoch, what to be woken for ([`columen_net::calls::wakes`]), and one for
/// each slot given. It is answered when the lane had its turn: the epoch,
/// the number of changes ([`ABOUT`]), and one for each slot that comes back
/// ([`back`]), all there are.
pub const EXCHANGE: u16 = 2;
/// Of a lane: who it is, and what became of its packets ([`About`]). Each
/// change of the first rings its notification.
pub const ABOUT: u16 = 3;
/// Of the uplink: the network is this now, and nothing of what it was
/// before. Words: up to [`MOST_FACTS`] facts ([`Fact`]), of two each with
/// its word before. All or none are believed.
pub const NETWORK: u16 = 4;
/// Of the uplink: this is so too, in the same way.
pub const MORE: u16 = 5;
/// Of the uplink: how things are. It is rung for when one of these is new.
/// Answer: [`link`], how many lanes there are besides it, the card's address,
/// its first byte lowest, or nought without a card, and then two words
/// for each address that somebody wants to reach: those that nobody knows
/// yet, each once, and then those that were used since they were told last,
/// as many as there is room for.
pub const LOOK: u16 = 6;
/// Of the uplink: what it was told, of IPv4, as facts: until when, our
/// address, and the router. Nothing if there is no address. An instance that
/// came after another asks this first.
pub const TOLD: u16 = 7;

/// The answer: done.
pub const DONE: u16 = 0;
/// It is no request, not for whoever asks, about a slot that isn't the
/// lane's, or what an uplink can't say. Nothing was done. Also an
/// [`EXCHANGE`] that waited when another was made, or a [`BEGIN`].
pub const REFUSED: u16 = 1;
/// Of [`EXCHANGE`]: this is another epoch, which the word says, or the lane
/// did not begin. Nothing was done.
pub const ANOTHER: u16 = 2;

/// The numbers by which this cell knows the network driver, and the log.
pub const TO_NETWORK: u32 = 1;
/// See [`TO_NETWORK`].
pub const TO_LOG: u32 = 2;

/// The right in a badge to a lane. Who has it shares memory with this cell.
pub const LANE: u32 = 1;
/// The right to say what the network is. Its lane is one of frames: with
/// what stands before each packet, and of two forms ([`crate::frames`]).
pub const UPLINK: u32 = 2;
/// The right of a lane to begin TCP, UDP and echoes to the internet.
pub const INTERNET: u32 = 4;
/// And to who is around here.
pub const AROUND: u32 = 8;

/// The most facts in a message.
pub const MOST_FACTS: usize = 32;
/// How many words a fact has.
pub const FACT: usize = 3;
/// How many words [`About`] has.
pub const ABOUT_WORDS: usize = 31;
/// The most words of a request, and of an answer.
pub const ROOM: usize = MOST_FACTS * FACT;
/// How many words of an answer to [`LOOK`] come before the addresses.
pub const SEEN: usize = 3;
const _: () = assert!(ROOM >= 2 + MOST_LANE_SLOTS && ROOM >= ABOUT_WORDS);

const LENGTH_AT: u32 = 16;
const KIND_AT: u32 = 32;
const SENT: u64 = 0;
const FILLED: u64 = 1;
const WAS_REFUSED: u64 = 2;

/// The word for a slot that comes back to its lane.
#[must_use]
pub fn back(slot: u8, how: Done) -> u64 {
    let (kind, with) = match how {
        Done::Sent => (SENT, 0),
        Done::Filled(length) => (FILLED, length),
        Done::Refused(why) => (WAS_REFUSED, why.number().into()),
    };
    u64::from(slot) | u64::from(with) << LENGTH_AT | kind << KIND_AT
}

/// What it says, if it is one.
#[must_use]
pub fn came_back(word: u64) -> Option<(u8, Done)> {
    let slot = u8::try_from(word & 0xffff).ok()?;
    let with = u16::try_from(word >> LENGTH_AT & 0xffff).ok()?;
    let how = match (word >> KIND_AT, with) {
        (SENT, 0) => Done::Sent,
        (FILLED, 1..=LONGEST) => Done::Filled(with),
        (WAS_REFUSED, _) => Done::Refused(*Why::ALL.get(usize::from(with))?),
        _ => return None,
    };
    (usize::from(slot) < MOST_LANE_SLOTS).then_some((slot, how))
}

/// The cable: how often it changed, and whether it is in.
#[must_use]
pub const fn link(changes: u64, is_in: bool) -> u64 {
    changes << 1 | if is_in { 1 } else { 0 }
}

/// What it says.
#[must_use]
pub const fn cable(word: u64) -> (u64, bool) {
    (word >> 1, word & 1 != 0)
}

/// One thing that an uplink knows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fact {
    /// This address is the machine's, in a network of so many bits. One of
    /// IPv6 is this lane's alone.
    Address(Address, u8, Option<u8>),
    /// This one passes on what is for elsewhere.
    Router(Address),
    /// Whoever has this address has this hardware address.
    Neighbour(Address, [u8; 6]),
    /// Nobody has this address, or nobody any more.
    Gone(Address),
    /// All of it is so for so many seconds from now, and for a day at most.
    /// Without this a network is so for a day.
    Lasts(u32),
    /// These know names, by IPv4, and no others. Nought is none.
    Names([[u8; 4]; 3]),
    /// The longest packet that this network takes.
    Longest(u16),
}

const ADDRESS: u8 = 1;
const ROUTER: u8 = 2;
const NEIGHBOUR: u8 = 3;
const GONE: u8 = 4;
const LASTS: u8 = 5;
const NAMES: u8 = 6;
const MOST: u8 = 7;
const ALL_LANES: u8 = u8::MAX;

impl Fact {
    /// Its words.
    #[must_use]
    pub fn words(self) -> [u64; FACT] {
        let (address, first) = match self {
            Fact::Address(address, bits, lane) => {
                let lane = lane.unwrap_or(ALL_LANES);
                (address, [ADDRESS, bits, lane, 0, 0, 0, 0, 0])
            }
            Fact::Router(address) => (address, [ROUTER, 0, 0, 0, 0, 0, 0, 0]),
            Fact::Gone(address) => (address, [GONE, 0, 0, 0, 0, 0, 0, 0]),
            Fact::Lasts(seconds) => (Address(seconds.into()), [LASTS, 0, 0, 0, 0, 0, 0, 0]),
            Fact::Names([a, b, c]) => {
                let [a, b, c] = [a, b, c].map(u32::from_be_bytes);
                let rest = u128::from(a) << 64 | u128::from(b) << 32 | u128::from(c);
                (Address(rest), [NAMES, 0, 0, 0, 0, 0, 0, 0])
            }
            Fact::Longest(longest) => (Address(longest.into()), [MOST, 0, 0, 0, 0, 0, 0, 0]),
            Fact::Neighbour(address, [a, b, c, d, e, f]) => {
                (address, [NEIGHBOUR, 0, a, b, c, d, e, f])
            }
        };
        let [high, low] = halves(address);
        [u64::from_le_bytes(first), high, low]
    }

    /// What they say, if it is one.
    #[must_use]
    pub fn of([first, high, low]: [u64; FACT]) -> Option<Fact> {
        let address = whole([high, low]);
        match first.to_le_bytes() {
            [ADDRESS, bits, lane, 0, 0, 0, 0, 0] => {
                let lane = Some(lane).filter(|lane| *lane != ALL_LANES);
                Some(Fact::Address(address, bits, lane))
            }
            [ROUTER, 0, 0, 0, 0, 0, 0, 0] => Some(Fact::Router(address)),
            [GONE, 0, 0, 0, 0, 0, 0, 0] => Some(Fact::Gone(address)),
            [LASTS, 0, 0, 0, 0, 0, 0, 0] => u32::try_from(address.0).ok().map(Fact::Lasts),
            [NAMES, 0, 0, 0, 0, 0, 0, 0] => {
                let [0, 0, 0, 0, a, b, c, d, e, f, g, h, i, j, k, l] = address.0.to_be_bytes()
                else {
                    return None;
                };
                Some(Fact::Names([[a, b, c, d], [e, f, g, h], [i, j, k, l]]))
            }
            [MOST, 0, 0, 0, 0, 0, 0, 0] => u16::try_from(address.0).ok().map(Fact::Longest),
            [NEIGHBOUR, 0, a, b, c, d, e, f] => Some(Fact::Neighbour(address, [a, b, c, d, e, f])),
            _ => None,
        }
    }
}

/// An address in two words, the higher first.
#[must_use]
pub fn halves(Address(address): Address) -> [u64; 2] {
    let half = |part: u128| u64::try_from(part & u128::from(u64::MAX)).unwrap_or(0);
    [half(address >> 64), half(address)]
}

/// The address that they are.
#[must_use]
pub fn whole([high, low]: [u64; 2]) -> Address {
    Address(u128::from(high) << 64 | u128::from(low))
}

/// Who a lane is, and what became of its packets.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct About {
    /// It grows with each change of the next nine.
    pub changes: u64,
    /// The machine's IPv4 address, which all lanes have.
    pub four: Option<Address>,
    /// How many bits of it are the network's.
    pub bits: u8,
    /// The first IPv6 address that is this lane's alone.
    pub six: Option<Address>,
    /// Who knows names, by IPv4. Nought is none.
    pub names: [[u8; 4]; 3],
    /// The longest packet that the network takes.
    pub longest: u16,
    /// The cable: how often it changed, and whether it is in.
    pub cable: (u64, bool),
    /// A bit for each block of 1024 ports that is this lane's.
    pub blocks: u64,
    /// The ports that it has besides: nought for none.
    pub single: [u16; 16],
    /// Packets that went, and their bytes.
    pub sent: [u64; 2],
    /// Packets that came, and their bytes.
    pub came: [u64; 2],
    /// Packets that came when it had given no empty slot.
    pub lost: u64,
    /// Those that were refused, by [`Why`].
    pub refused: [u64; Why::ALL.len()],
}

impl About {
    /// Its words.
    #[must_use]
    pub fn words(&self) -> [u64; ABOUT_WORDS] {
        let address = |address: Option<Address>| halves(address.unwrap_or(Address(0)));
        let mut all = [0; ABOUT_WORDS];
        let head = [self.changes].into_iter().chain(address(self.four));
        let head = head.chain([self.bits.into()]);
        let names = Fact::Names(self.names).words().into_iter().skip(1);
        let (changes, is_in) = self.cable;
        let more = [self.longest.into(), link(changes, is_in), self.blocks];
        let head = head.chain(address(self.six)).chain(names).chain(more);
        let (single, _) = self.single.as_chunks::<4>();
        let single = single.iter().map(|[a, b, c, d]| {
            let low = u64::from(*a) | u64::from(*b) << 16;
            low | u64::from(*c) << 32 | u64::from(*d) << 48
        });
        let counts = self.sent.into_iter().chain(self.came).chain([self.lost]);
        let words = head.chain(single).chain(counts).chain(self.refused);
        for (to, from) in all.iter_mut().zip(words) {
            *to = from;
        }
        all
    }

    /// What they say.
    #[must_use]
    pub fn of(words: &[u64; ABOUT_WORDS]) -> About {
        let mut words = words.iter().copied();
        let mut next = || words.next().unwrap_or(0);
        let address = |next: &mut dyn FnMut() -> u64| {
            let address = whole([next(), next()]);
            Some(address).filter(|address| *address != Address(0))
        };
        let changes = next();
        let four = address(&mut next);
        let bits = u8::try_from(next()).unwrap_or(0);
        let six = address(&mut next);
        let names = match Fact::of([NAMES.into(), next(), next()]) {
            Some(Fact::Names(names)) => names,
            _ => [[0; 4]; 3],
        };
        let longest = u16::try_from(next()).unwrap_or(0);
        let cable = cable(next());
        let blocks = next();
        let mut single = [0; 16];
        for to in single.as_chunks_mut::<4>().0 {
            let word = next();
            let part = |at: u32| u16::try_from(word >> at & 0xffff).unwrap_or(0);
            *to = [part(0), part(16), part(32), part(48)];
        }
        About {
            changes,
            four,
            bits,
            six,
            names,
            longest,
            cable,
            blocks,
            single,
            sent: [next(), next()],
            came: [next(), next()],
            lost: next(),
            refused: core::array::from_fn(|_| next()),
        }
    }
}
