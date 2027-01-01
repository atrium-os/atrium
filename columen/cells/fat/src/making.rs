//! The entries of what is new or changed.

use crate::directory::{set_sum, Entry, Item, DIRECTORY, ENTRY, MOST_SET};
use crate::names::{sum, Case, Units};
use crate::times::fields;

/// The most entries that something has: twenty pieces of a long name and the
/// short one.
pub const MOST: usize = 21;
const _: () = assert!(MOST_SET <= MOST);
/// How many short names are tried beside a long one.
pub const TRIES: usize = 16;
/// Letters that no name may have on such a volume.
const BAD: &[u8] = b"\"*/:<>?\\|";
/// And those that a short one can't have either.
const BAD_SHORT: &[u8] = b"+,;=[] .";

/// Some entries that follow each other.
#[derive(Clone, Copy, Debug)]
pub struct Entries {
    all: [Entry; MOST],
    count: usize,
}

impl Entries {
    /// None.
    pub const NONE: Entries = Entries {
        all: [[0; ENTRY]; MOST],
        count: 0,
    };

    /// One more, if there is room.
    pub fn push(&mut self, entry: Entry) {
        if let Some(place) = self.all.get_mut(self.count) {
            *place = entry;
            self.count = self.count.saturating_add(1);
        }
    }

    /// All.
    #[must_use]
    pub fn all(&self) -> &[Entry] {
        self.all.get(..self.count).unwrap_or(&[])
    }

    /// All, to be changed.
    pub fn all_mut(&mut self) -> &mut [Entry] {
        self.all.get_mut(..self.count).unwrap_or(&mut [])
    }
}

fn put(entry: &mut Entry, at: usize, bytes: &[u8]) {
    for (to, from) in entry.iter_mut().skip(at).zip(bytes) {
        *to = *from;
    }
}

/// Whether something new may have this name on such a volume. Other systems
/// take a dot or a space from the end of a name, so it can't have one there.
#[must_use]
pub fn is_good(name: &[u8]) -> bool {
    let bad = |byte: &u8| *byte < 32 || *byte == 127 || BAD.contains(byte);
    !name.iter().any(bad) && !matches!(name.last(), None | Some(b'.' | b' '))
}

/// The name of eight letters and three that this is, but for its case; and
/// whether that is right too.
#[must_use]
pub fn short_of(name: &[u8]) -> Option<([u8; 11], bool)> {
    let dot = name.iter().rposition(|byte| *byte == b'.');
    let (eight, three) = match dot {
        Some(dot) => (name.get(..dot)?, name.get(dot.checked_add(1)?..)?),
        None => (name, &[][..]),
    };
    let good =
        |byte: &u8| byte.is_ascii_graphic() && !BAD_SHORT.contains(byte) && !BAD.contains(byte);
    let fits = (1..=8).contains(&eight.len())
        && three.len() <= 3
        && (dot.is_none() || !three.is_empty())
        && eight.iter().chain(three).all(good);
    if !fits {
        return None;
    }
    let mut short = [b' '; 11];
    for (to, from) in short.iter_mut().zip(eight) {
        *to = from.to_ascii_uppercase();
    }
    for (to, from) in short.iter_mut().skip(8).zip(three) {
        *to = from.to_ascii_uppercase();
    }
    Some((short, !name.iter().any(u8::is_ascii_lowercase)))
}

/// Short names that may stand beside this long one, those to be taken first
/// at the beginning.
#[must_use]
pub fn shorts(name: &[u8]) -> [[u8; 11]; TRIES] {
    let mut all = [[b' '; 11]; TRIES];
    let text = core::str::from_utf8(name).unwrap_or("_");
    let mut letters = [b'_'; 8];
    let mut three = [b' '; 3];
    let puts = |to: &mut [u8], part: &str| {
        let kept = part.chars().filter(|letter| !matches!(letter, ' ' | '.'));
        let mut count = 0usize;
        for (to, letter) in to.iter_mut().zip(kept) {
            let byte = u8::try_from(letter).unwrap_or(b'_');
            let good =
                byte.is_ascii_graphic() && !BAD_SHORT.contains(&byte) && !BAD.contains(&byte);
            *to = if good {
                byte.to_ascii_uppercase()
            } else {
                b'_'
            };
            count = count.saturating_add(1);
        }
        count
    };
    let inner = text.trim_start_matches('.');
    let (eight, last) = match inner.rsplit_once('.') {
        Some((eight, last)) if !eight.is_empty() => (eight, last),
        _ => (inner, ""),
    };
    let has = puts(&mut letters, eight).max(1);
    puts(&mut three, last);
    // The name in 32 bits, for those behind the first few: many names that
    // begin alike are to find a free one nevertheless.
    let hash = name.iter().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    });
    for ((n, digit), short) in (0usize..).zip(b"1234123456789ABC").zip(&mut all) {
        let mut begin = [b' '; 8];
        let mut used = 0usize;
        let mut push = |byte: u8| {
            if let Some(place) = begin.get_mut(used) {
                *place = byte;
                used = used.saturating_add(1);
            }
        };
        if n < 4 {
            letters.iter().take(has.min(6)).for_each(|byte| push(*byte));
        } else {
            letters.iter().take(has.min(2)).for_each(|byte| push(*byte));
            for part in 0..4u32 {
                let part = hash >> part.saturating_mul(4) & 15;
                let hex = char::from_digit(part, 16).unwrap_or('0');
                push(u8::try_from(hex.to_ascii_uppercase()).unwrap_or(b'0'));
            }
        }
        push(b'~');
        push(*digit);
        for (to, from) in short.iter_mut().zip(begin.iter().chain(&three)) {
            *to = *from;
        }
    }
    all
}

/// Have an entry of the older formats say this of its content.
pub fn says_old(entry: &mut Entry, item: &Item) {
    let (date, clock, _) = fields(item.changed);
    let [low, high, higher, highest] = item.chain.first.to_le_bytes();
    let size = u32::try_from(item.size).unwrap_or(u32::MAX);
    let [says, _] = item.says.to_le_bytes();
    put(entry, 11, &[says]);
    put(entry, 18, &date.to_le_bytes());
    put(entry, 20, &[higher, highest]);
    put(entry, 22, &clock.to_le_bytes());
    put(entry, 24, &date.to_le_bytes());
    put(entry, 26, &[low, high]);
    put(entry, 28, &size.to_le_bytes());
}

/// The entries of the older formats for this name: the pieces of the long
/// one, if it needs one, and the short one with `entry`'s content.
#[must_use]
pub fn old(units: Option<&Units>, short: &[u8; 11], entry: &Entry) -> Entries {
    let mut entries = Entries::NONE;
    let units = units.map_or(&[][..], Units::all);
    let pieces = units.len().div_ceil(13);
    for n in (0..pieces).rev() {
        let mut piece = [0; ENTRY];
        let number = u8::try_from(n.saturating_add(1)).unwrap_or(0);
        let last = if n.saturating_add(1) == pieces {
            0x40
        } else {
            0
        };
        put(&mut piece, 0, &[number | last]);
        put(&mut piece, 11, &[15]);
        put(&mut piece, 13, &[sum(short)]);
        let begins = n.saturating_mul(13);
        let places = (1usize..11).step_by(2);
        let places = places.chain((14..26).step_by(2)).chain((28..32).step_by(2));
        for (at, place) in (begins..).zip(places) {
            let filling = if at == units.len() { 0 } else { 0xffff };
            let unit = units.get(at).copied().unwrap_or(filling);
            put(&mut piece, place, &unit.to_le_bytes());
        }
        entries.push(piece);
    }
    let mut entry = *entry;
    put(&mut entry, 0, short);
    // The case of a short name, which the long one says now.
    put(&mut entry, 12, &[0]);
    entries.push(entry);
    entries
}

/// An entry of the older formats for something new, without its name.
#[must_use]
pub fn new_old(item: &Item) -> Entry {
    let mut entry = [0; ENTRY];
    says_old(&mut entry, item);
    let (date, clock, hundredths) = fields(item.changed);
    put(&mut entry, 13, &[hundredths]);
    put(&mut entry, 14, &clock.to_le_bytes());
    put(&mut entry, 16, &date.to_le_bytes());
    entry
}

/// Have a set of exFAT say this of its content, and its sum be right.
pub fn says_ex(set: &mut [Entry], item: &Item) {
    if let [file, stream, ..] = set {
        let (date, clock, hundredths) = fields(item.changed);
        let [a, b] = clock.to_le_bytes();
        let [c, d] = date.to_le_bytes();
        put(file, 4, &item.says.to_le_bytes());
        for (at, part) in [(12, 21), (16, usize::MAX)] {
            put(file, at, &[a, b, c, d]);
            put(file, part, &[hundredths]);
        }
        // UTC, for when it was changed and when it was read.
        put(file, 23, &[0x80, 0x80]);
        put(stream, 1, &[if item.chain.flat { 3 } else { 1 }]);
        put(stream, 8, &item.written.to_le_bytes());
        put(stream, 20, &item.chain.first.to_le_bytes());
        put(stream, 24, &item.size.to_le_bytes());
    }
    sums(set);
}

fn sums(set: &mut [Entry]) {
    let sum = set_sum(set);
    if let Some(file) = set.first_mut() {
        put(file, 2, &sum.to_le_bytes());
    }
}

/// The set of exFAT for this name, with what the two entries before the name
/// say of everything else.
#[must_use]
pub fn ex(units: &Units, case: &Case<'_>, file: &Entry, stream: &Entry) -> Entries {
    let mut entries = Entries::NONE;
    let (mut file, mut stream) = (*file, *stream);
    let all = units.all();
    let parts = all.len().div_ceil(15);
    let byte = |n: usize| u8::try_from(n).unwrap_or(0);
    put(&mut file, 0, &[0x85, byte(parts.saturating_add(1))]);
    let letters = all.iter().map(|unit| case.upper(*unit));
    let hash = letters.flat_map(u16::to_le_bytes).fold(0u16, |hash, byte| {
        hash.rotate_right(1).wrapping_add(byte.into())
    });
    put(&mut stream, 0, &[0xc0]);
    put(&mut stream, 3, &[byte(all.len())]);
    put(&mut stream, 4, &hash.to_le_bytes());
    entries.push(file);
    entries.push(stream);
    for part in all.chunks(15) {
        let mut entry = [0; ENTRY];
        put(&mut entry, 0, &[0xc1]);
        for (at, unit) in (2usize..).step_by(2).zip(part) {
            put(&mut entry, at, &unit.to_le_bytes());
        }
        entries.push(entry);
    }
    sums(entries.all_mut());
    entries
}

/// The first two entries of a set of exFAT for something new.
#[must_use]
pub fn new_ex(item: &Item) -> [Entry; 2] {
    let mut set = [[0; ENTRY]; 2];
    says_ex(&mut set, item);
    let [file, _] = &mut set;
    let (date, clock, hundredths) = fields(item.changed);
    let [a, b] = clock.to_le_bytes();
    let [c, d] = date.to_le_bytes();
    put(file, 8, &[a, b, c, d]);
    put(file, 20, &[hundredths]);
    put(file, 22, &[0x80]);
    set
}

/// What is in a new directory of the older formats: itself, and the one
/// above, whose first cluster is nought if it is the first of all.
#[must_use]
pub fn ways(own: &Item, above: u32) -> [Entry; 2] {
    let of = |name: &[u8; 11], first| {
        let mut item = *own;
        item.says = DIRECTORY;
        item.chain.first = first;
        let mut entry = new_old(&item);
        put(&mut entry, 0, name);
        entry
    };
    [
        of(b".          ", own.chain.first),
        of(b"..         ", above),
    ]
}
