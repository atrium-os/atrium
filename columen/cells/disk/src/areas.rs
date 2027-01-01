//! The places on the disk that partitions have
//! (docs/spec/columen-partitions.md §2): somebody who may say them says
//! each of them once, and a client whose badge names one reaches that one
//! and nothing else.

/// The largest number that a place can have. Nought is the whole disk.
pub const LAST: usize = 31;

/// Some sectors of the disk that follow each other.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Area {
    /// The first one.
    pub first: u64,
    /// How many. None: there is no such partition.
    pub count: u64,
    /// Whether they may be written.
    pub writable: bool,
}

impl Area {
    /// The sector after the last one, if there is a number for it.
    fn end(self) -> Option<u64> {
        self.first.checked_add(self.count)
    }

    /// The number on the disk of the first of these sectors of the area,
    /// if it has all of them, and there are any.
    #[must_use]
    pub fn on_disk(self, first: u64, count: u64) -> Option<u64> {
        let end = first.checked_add(count)?;
        let fits = count != 0 && end <= self.count;
        fits.then(|| self.first.checked_add(first))?
    }

    /// Whether the two have a sector in common. If that can't be told,
    /// they do.
    fn meets(self, other: Area) -> bool {
        let (Some(end), Some(others)) = (self.end(), other.end()) else {
            return true;
        };
        self.count != 0 && other.count != 0 && self.first < others && other.first < end
    }
}

/// All of them, as far as they were said since the driver was started.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Areas([Option<Area>; LAST]);

impl Areas {
    /// Nothing was said yet.
    pub const NONE: Areas = Areas([None; LAST]);

    /// The place of this number, if it was said.
    #[must_use]
    pub fn at(&self, number: usize) -> Option<Area> {
        *self.0.get(number.checked_sub(1)?)?
    }

    /// Whether this meets one of them. One that is not there meets none.
    #[must_use]
    pub fn meets(&self, area: Area) -> bool {
        self.0.iter().flatten().any(|other| other.meets(area))
    }

    /// Whether any was said that has a sector.
    #[must_use]
    pub fn any(&self) -> bool {
        self.0.iter().flatten().any(|area| area.count != 0)
    }

    /// The place of this number is there, on a disk of so many sectors. To
    /// say again what was said is fine. Whether it is so now: not if
    /// something else was said, or it isn't within the disk, or it meets
    /// another one.
    #[must_use]
    pub fn say(&mut self, number: usize, area: Area, sectors: u64) -> bool {
        if let Some(said) = self.at(number) {
            return said == area;
        }
        let within = area.end().is_some_and(|end| end <= sectors);
        if !within || self.meets(area) {
            return false;
        }
        let place = number.checked_sub(1).and_then(|n| self.0.get_mut(n));
        place.is_some_and(|place| {
            *place = Some(area);
            true
        })
    }
}
