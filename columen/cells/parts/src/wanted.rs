//! Which partitions there is a use for, and which places they are.

use crate::{Kind, Part};
use columen_disk::areas::{Area, LAST};

/// Which partition is meant.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Which {
    /// The one with this identity, as it is on the disk. If two have it, it
    /// is neither.
    Unique([u8; 16]),
    /// The first one that is said to have this in it.
    First(Kind),
    /// The one with this number.
    Number(u32),
}

/// A place, and the partition that it is to be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Want {
    /// The number of the place, 1 to [`LAST`].
    pub place: u8,
    /// Which partition.
    pub which: Which,
    /// Whether it may be written, if the table lets it.
    pub writable: bool,
}

/// What one was found to be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Found {
    Nothing,
    One(Area),
    /// More than one, so none.
    Several,
}

/// The partitions that are wanted, as far as they were seen.
#[derive(Clone, Copy, Debug)]
pub struct Finds<'a> {
    wants: &'a [Want],
    found: [Found; LAST],
}

impl<'a> Finds<'a> {
    /// Look for these, the first [`LAST`] of them.
    #[must_use]
    pub const fn new(wants: &'a [Want]) -> Finds<'a> {
        Finds {
            wants,
            found: [Found::Nothing; LAST],
        }
    }

    /// Forget what was found.
    pub fn clear(&mut self) {
        self.found = [Found::Nothing; LAST];
    }

    /// There is this partition.
    pub fn sees(&mut self, part: &Part) {
        for (want, found) in self.wants.iter().zip(&mut self.found) {
            let is = match want.which {
                Which::Unique(unique) => part.unique == Some(unique),
                Which::First(kind) => part.kind == kind,
                Which::Number(number) => part.number == number,
            };
            if !is {
                continue;
            }
            *found = match (*found, want.which) {
                (Found::Nothing, _) => Found::One(Area {
                    first: part.first,
                    count: part.count,
                    writable: want.writable && !part.read_only,
                }),
                (one, Which::First(_)) => one,
                _ => Found::Several,
            };
        }
    }

    /// Each place and where it is. One that isn't there has no sectors.
    pub fn all(&self) -> impl Iterator<Item = (u8, Area)> + '_ {
        let nothing = Area {
            first: 0,
            count: 0,
            writable: false,
        };
        let all = self.wants.iter().zip(&self.found);
        all.map(move |(want, found)| match found {
            Found::One(area) => (want.place, *area),
            Found::Nothing | Found::Several => (want.place, nothing),
        })
    }
}
