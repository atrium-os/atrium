//! Keep the disk's driver told where the places are: once for each time
//! that it was started, and only as long as it is the same disk.

use crate::table::{self, Odd, Table};
use crate::wanted::{Finds, Want};
use crate::{Block, Disk, Missed, No, Spans};
use columen_disk::areas::{Area, LAST};

/// The disk's driver.
pub trait Driver {
    /// Its epoch, and how many sectors the disk has. Nothing if it does not
    /// answer now.
    fn asks(&mut self) -> Option<(u64, u64)>;
    /// Read a sector. The epoch in which that was.
    ///
    /// # Errors
    /// [`Missed`]. One that lies in a place that was said is
    /// [`Missed::Gone`]: the driver does not let anybody read it by this
    /// way, until it was started again.
    fn read(&mut self, sector: u64, into: &mut Block) -> Result<u64, Missed>;
    /// Say where this place is, by what was read in this epoch. In another
    /// one the driver does nothing and answers with its own.
    fn says(&mut self, place: u8, area: Area, epoch: u64) -> Said;
}

/// What came of saying it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Said {
    /// It was heard in this epoch, and done if that is the one it was for.
    In(u64),
    /// Something else was said of this place before, or of another that
    /// meets it.
    Otherwise,
    /// There was no answer.
    Gone,
}

/// What there is to tell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum News {
    /// The places were said by this table.
    Said(Table),
    /// The table is damaged. No place is there.
    Damaged,
    /// It is not the disk that it was, or no longer the same table. No
    /// place is there.
    Another,
    /// Somebody had said other places since the driver was started. Those
    /// stay.
    Otherwise,
}

/// The disk in one epoch: nothing of what is read is from another one.
struct Within<'a, D> {
    driver: &'a mut D,
    epoch: u64,
    sectors: u64,
}

impl<D: Driver> Disk for Within<'_, D> {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn read(&mut self, sector: u64, into: &mut Block) -> Result<(), Missed> {
        let epoch = self.driver.read(sector, into)?;
        (epoch == self.epoch).then_some(()).ok_or(Missed::Gone)
    }
}

/// The places that are said, each with its number.
type Places = [Option<(u8, Area)>; LAST];

/// Who keeps it told.
#[derive(Debug)]
pub struct Keeper<'a> {
    finds: Finds<'a>,
    spans: Spans<'a>,
    /// The table that was good first, and the places by it.
    knows: Option<(Table, Places)>,
    /// The epoch in which all of them were said.
    said: Option<u64>,
}

impl<'a> Keeper<'a> {
    /// For these wants.
    #[must_use]
    pub const fn new(wants: &'a [Want], spans: Spans<'a>) -> Keeper<'a> {
        Keeper {
            finds: Finds::new(wants),
            spans,
            knows: None,
            said: None,
        }
    }

    /// Whether all was said, when it was last seen.
    #[must_use]
    pub const fn has_said(&self) -> bool {
        self.said.is_some()
    }

    /// Look whether the driver is to be told, and tell it. Whoever calls
    /// this does so again after a while, whatever came of it.
    pub fn looks(&mut self, driver: &mut impl Driver) -> Option<News> {
        let (epoch, sectors) = driver.asks()?;
        if self.said == Some(epoch) {
            return None;
        }
        // Before anything is said, since a sector that lies in a place is
        // not to be read any more then.
        self.said = None;
        let mut disk = Within {
            driver: &mut *driver,
            epoch,
            sectors,
        };
        let read = table::read(&mut disk, &mut self.spans, &mut self.finds);
        let mut places = [None; LAST];
        for (to, place) in places.iter_mut().zip(self.finds.all()) {
            *to = Some(place);
        }
        let mut news = match read {
            Ok(table) => {
                // What is odd about it may be another thing each time.
                let same = |table: &Table| Table {
                    odd: Odd::Nothing,
                    ..*table
                };
                let (knew, then) = self.knows.get_or_insert((table, places));
                if same(knew) == same(&table) && *then == places {
                    News::Said(table)
                } else {
                    News::Another
                }
            }
            Err(No::Damaged) => News::Damaged,
            Err(No::Gone) => return None,
        };
        let is_there = matches!(news, News::Said(_));
        for (place, area) in places.into_iter().flatten() {
            let nothing = Area {
                first: 0,
                count: 0,
                writable: false,
            };
            match driver.says(place, if is_there { area } else { nothing }, epoch) {
                Said::In(then) if then == epoch => {}
                Said::Otherwise => news = News::Otherwise,
                // It begins anew: so does this, the next time.
                Said::In(_) | Said::Gone => return None,
            }
        }
        self.said = Some(epoch);
        Some(news)
    }
}
