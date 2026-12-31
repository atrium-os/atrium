//! What the entries of a directory say, 32 bytes each.

use crate::chains::Chain;
use crate::names::{of_short, sum, Units};
use crate::times::{time, zoned};
use crate::{byte, long, short, word};

/// The bytes of an entry.
pub const ENTRY: usize = 32;
/// One of them.
pub type Entry = [u8; ENTRY];

/// Of what an entry says that it is: it can't be written, it is the volume's
/// name, it is a directory.
pub const ONLY_READ: u16 = 1;
const LABEL: u16 = 8;
/// See [`ONLY_READ`].
pub const DIRECTORY: u16 = 16;
/// What a piece of a long name says that it is.
const PIECE: u8 = 15;
/// The most pieces of a long name, and the units in each.
const PIECES: usize = 20;
const IN_PIECE: usize = 13;
/// The first byte of an entry that is struck out.
const STRUCK: u8 = 0xe5;

/// Where the entries of something are on the disk: each run of them that
/// follow each other by the byte at which it begins.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Spot {
    runs: [(u64, u8); 3],
}

impl Spot {
    /// None.
    pub const NONE: Spot = Spot { runs: [(0, 0); 3] };

    /// One more. Whether there was room; there is for as many as anything
    /// has, whatever the size of a cluster.
    pub fn push(&mut self, at: u64) -> bool {
        for (begin, count) in &mut self.runs {
            let end = begin.saturating_add(u64::from(*count).saturating_mul(32));
            if *count == 0 {
                (*begin, *count) = (at, 1);
                return true;
            }
            if end == at {
                *count = count.saturating_add(1);
                return true;
            }
        }
        false
    }

    /// The bytes at which they begin.
    pub fn all(&self) -> impl Iterator<Item = u64> + '_ {
        let each = |(begin, count): &(u64, u8)| {
            let begin = *begin;
            (0..u64::from(*count)).map(move |n| begin.saturating_add(n.saturating_mul(32)))
        };
        self.runs.iter().flat_map(each)
    }

    /// How many they are.
    #[must_use]
    pub fn count(&self) -> usize {
        let counts = self.runs.iter().map(|(_, count)| usize::from(*count));
        counts.fold(0, usize::saturating_add)
    }

    /// The sector that all of them are in, if it is one.
    #[must_use]
    pub fn sector(&self) -> Option<u64> {
        let mut all = self.all().map(|at| at / 512);
        let first = all.next()?;
        all.all(|sector| sector == first).then_some(first)
    }
}

/// Something that a directory has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Item {
    /// What its entry says that it is ([`ONLY_READ`] and so on).
    pub says: u16,
    /// Its content.
    pub chain: Chain,
    /// How many bytes that has.
    pub size: u64,
    /// How many of them were ever written: what is behind them is noughts,
    /// whatever is on the disk.
    pub written: u64,
    /// When it was changed, in nanoseconds since 1970.
    pub changed: u64,
    /// Its short name, in the older formats.
    pub short: [u8; 11],
    /// Where its entries are.
    pub spot: Spot,
}

/// What came of one more entry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Heard {
    /// There are no more in this directory.
    End,
    /// Nothing yet, or nothing that can be had.
    Nothing,
    /// This, by the name in [`Names::name`]; and whether that is a long
    /// one.
    Is(Item, bool),
}

/// Reads the entries of a FAT directory in order: the pieces of a long name
/// come first, the last of them before all others, and then what they are the
/// name of.
#[derive(Clone, Debug)]
pub struct Names {
    /// The units, by their place in the name.
    units: [[u16; IN_PIECE]; PIECES],
    /// How many pieces there are, and how many are still to come. None is
    /// under way if the first of these is nought.
    pieces: u8,
    left: u8,
    /// The sum that they say the short name has.
    sum: u8,
    /// The name of what was heard last.
    name: Units,
}

impl Names {
    /// None yet.
    pub const NONE: Names = Names {
        units: [[0; IN_PIECE]; PIECES],
        pieces: 0,
        left: 0,
        sum: 0,
        name: Units::NONE,
    };

    /// See [`Heard::Is`].
    #[must_use]
    pub const fn name(&self) -> &Units {
        &self.name
    }

    /// The next entry. `wide` says that the numbers of clusters have
    /// thirty-two bits.
    pub fn hears(&mut self, entry: &Entry, wide: bool) -> Heard {
        let [first, ..] = *entry;
        let says = byte(entry, 11);
        if first == 0 {
            return Heard::End;
        }
        if first == STRUCK {
            self.pieces = 0;
            return Heard::Nothing;
        }
        if says & 0x3f == PIECE {
            self.piece(first, entry);
            return Heard::Nothing;
        }
        let whole = self.pieces != 0 && self.left == 0;
        let pieces = usize::from(self.pieces);
        self.pieces = 0;
        let name = entry.first_chunk::<11>().copied().unwrap_or_default();
        // The volume's own name, and the ways to itself and up.
        let is_way = name.starts_with(b".          ") || name.starts_with(b"..         ");
        if u16::from(says) & LABEL != 0 || is_way {
            return Heard::Nothing;
        }
        let long = whole.then(|| self.long(pieces)).flatten();
        let long = long.filter(|_| self.sum == sum(&name));
        // One that can't be a name here counts as if there were none.
        let long = long.filter(|units| units.text().is_some());
        let is_long = long.is_some();
        self.name = long.unwrap_or_else(|| of_short(&name, byte(entry, 12)));
        let high = if wide { short(entry, 20) } else { 0 };
        let first = (u32::from(high) << 16 | u32::from(short(entry, 26))) & 0x0fff_ffff;
        let size = word(entry, 28).into();
        let item = Item {
            says: says.into(),
            chain: Chain { first, flat: false },
            size,
            written: size,
            changed: time(short(entry, 24), short(entry, 22), 0),
            short: name,
            spot: Spot::NONE,
        };
        Heard::Is(item, is_long)
    }

    /// How many pieces of a long name there were, up to now.
    #[must_use]
    pub const fn got(&self) -> u8 {
        self.pieces.saturating_sub(self.left)
    }

    fn piece(&mut self, first: u8, entry: &Entry) {
        const PLACES: [usize; IN_PIECE] = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
        let number = first & 0x1f;
        if first & 0x40 != 0 {
            // The last one, which says how many there are.
            self.pieces = if usize::from(number) <= PIECES {
                number
            } else {
                0
            };
            self.left = self.pieces;
            self.sum = byte(entry, 13);
        }
        if self.pieces == 0 || number == 0 || number != self.left || byte(entry, 13) != self.sum {
            self.pieces = 0;
            return;
        }
        self.left = number.saturating_sub(1);
        if let Some(units) = self.units.get_mut(usize::from(self.left)) {
            *units = PLACES.map(|at| short(entry, at));
        }
    }

    /// The name out of so many pieces: it ends with a nought, if there is
    /// room for one, and behind that is nothing but filling.
    fn long(&self, pieces: usize) -> Option<Units> {
        let mut units = Units::NONE;
        let mut all = self.units.iter().take(pieces).flatten().copied();
        for unit in all.by_ref().take_while(|unit| *unit != 0) {
            if unit == 0xffff || !units.push(unit) {
                return None;
            }
        }
        all.all(|unit| unit == 0xffff).then_some(units)
    }
}

/// The most entries of a set in exFAT: the file, what is in it, and its name
/// in up to seventeen.
pub const MOST_SET: usize = 19;
/// The kinds of entries, by their first byte.
const FILE: u8 = 0x85;
const STREAM: u8 = 0xc0;
const NAME: u8 = 0xc1;
/// The volume's map of which clusters are used, and its table of case.
pub const MAP: u8 = 0x81;
/// See [`MAP`].
pub const CASE: u8 = 0x82;

/// The sum over a set of entries, but for the two bytes that have it.
#[must_use]
pub fn set_sum(set: &[Entry]) -> u16 {
    let bytes = set.as_flattened().iter().enumerate();
    let bytes = bytes.filter(|(at, _)| !matches!(at, 2 | 3));
    bytes.fold(0u16, |sum, (_, byte)| {
        sum.rotate_right(1).wrapping_add((*byte).into())
    })
}

/// How many entries the set has that begins with this one, itself among
/// them: nothing if none begins here.
#[must_use]
pub fn set_length(entry: &Entry) -> Option<usize> {
    let count = usize::from(byte(entry, 1)).saturating_add(1);
    let fits = byte(entry, 0) == FILE && (3..=MOST_SET).contains(&count);
    fits.then_some(count)
}

/// What a whole set of entries says, with its name. Nothing if any of it is
/// not in order.
#[must_use]
pub fn of_set(set: &[Entry]) -> Option<(Item, Units)> {
    let [file, stream, names @ ..] = set else {
        return None;
    };
    if short(file, 2) != set_sum(set) || byte(stream, 0) != STREAM {
        return None;
    }
    let count = usize::from(byte(stream, 3));
    let mut units = Units::NONE;
    for part in names.get(..count.div_ceil(15))? {
        if byte(part, 0) != NAME {
            return None;
        }
        for at in (2..ENTRY).step_by(2) {
            if units.all().len() < count {
                units.push(short(part, at));
            }
        }
    }
    let (written, size) = (long(stream, 8), long(stream, 24));
    let changed = word(file, 12);
    let [clock, date] = [changed & 0xffff, changed >> 16];
    let two = |word: u32| u16::try_from(word).unwrap_or(0);
    let item = Item {
        says: short(file, 4),
        chain: Chain {
            first: word(stream, 20),
            flat: byte(stream, 1) & 2 != 0,
        },
        size,
        written: written.min(size),
        changed: zoned(two(date), two(clock), byte(file, 21), byte(file, 23)),
        short: [0; 11],
        spot: Spot::NONE,
    };
    (count != 0).then_some((item, units))
}
