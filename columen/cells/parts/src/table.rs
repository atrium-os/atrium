//! The table, of whatever kind.

use crate::new::{Header, FIRST};
use crate::old::{self, First};
use crate::wanted::Finds;
use crate::{Disk, Kind, Missed, No, Part, Spans, SECTOR};

/// Which table a disk has.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Is {
    /// None, and no file system from the first sector on that is known
    /// here.
    Nothing,
    /// None: the whole disk is one partition.
    Whole,
    /// One of the old kind.
    Old,
    /// One of the new kind.
    New,
}

/// What is not as it should be, though the partitions can be used.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Odd {
    /// Nothing.
    Nothing,
    /// The chain of an old table breaks off: there may have been more.
    Chain,
    /// The first of two is damaged, and the second one was used.
    First,
    /// The second one is damaged.
    Second,
    /// Both are in order but tell of different partitions. The first one
    /// was used.
    Unlike,
}

/// What was read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Table {
    /// Which it is.
    pub is: Is,
    /// How many sectors the disk has.
    pub sectors: u64,
    /// The disk's identity, or noughts.
    pub identity: [u8; 16],
    /// What is wrong with it.
    pub odd: Odd,
}

/// Read a disk's table, and find in it what is wanted. After an error
/// nothing is found.
///
/// # Errors
/// [`No`].
pub fn read(
    disk: &mut impl Disk,
    spans: &mut Spans<'_>,
    finds: &mut Finds<'_>,
) -> Result<Table, No> {
    finds.clear();
    let read = begin(disk, spans, finds);
    if read.is_err() {
        finds.clear();
    }
    read
}

fn begin(disk: &mut impl Disk, spans: &mut Spans<'_>, finds: &mut Finds<'_>) -> Result<Table, No> {
    let sectors = disk.sectors();
    let mut table = Table {
        is: Is::Nothing,
        sectors,
        identity: [0; 16],
        odd: Odd::Nothing,
    };
    if sectors == 0 {
        return Ok(table);
    }
    let mut block = [0; SECTOR];
    disk.read(0, &mut block)?;
    match old::first(&block, sectors) {
        First::Nothing => {}
        First::Damaged => return Err(No::Damaged),
        First::Whole => {
            table.is = Is::Whole;
            finds.sees(&Part {
                number: 1,
                kind: Kind::Whole,
                unique: None,
                first: 0,
                count: sectors,
                read_only: false,
            });
        }
        First::Table => {
            table.is = Is::Old;
            table.identity = old::identity(&block);
            if !old::read(disk, &block, finds)? {
                table.odd = Odd::Chain;
            }
        }
        First::Guards => {
            table.is = Is::New;
            (table.identity, table.odd) = two(disk, spans, finds)?;
        }
    }
    Ok(table)
}

/// A header, if there is one there that is in order.
fn header(disk: &mut impl Disk, at: u64) -> Result<Option<Header>, No> {
    let sectors = disk.sectors();
    if at >= sectors {
        return Ok(None);
    }
    let mut block = [0; SECTOR];
    match disk.read(at, &mut block) {
        Ok(()) => Ok(Header::of(&block, at, sectors)),
        Err(Missed::Failed) => Ok(None),
        Err(Missed::Gone) => Err(No::Gone),
    }
}

/// One table of two.
fn two(
    disk: &mut impl Disk,
    spans: &mut Spans<'_>,
    finds: &mut Finds<'_>,
) -> Result<([u8; 16], Odd), No> {
    let first = header(disk, FIRST)?;
    // A disk may have grown, and only the first one knows then where the
    // second is.
    let last = disk.sectors().saturating_sub(1);
    let at = first.map_or(last, |first| first.other);
    let second = if at == FIRST { None } else { header(disk, at)? };
    if let Some(first) = first {
        match first.read(disk, spans, finds) {
            Ok(()) => {
                // The second one's rows are not read: if they are damaged,
                // that is seen when they are needed.
                let odd = match second {
                    None => Odd::Second,
                    Some(second) if first.is_like(&second) => Odd::Nothing,
                    Some(_) => Odd::Unlike,
                };
                return Ok((first.identity, odd));
            }
            Err(No::Damaged) => finds.clear(),
            Err(no) => return Err(no),
        }
    }
    let second = second.ok_or(No::Damaged)?;
    second.read(disk, spans, finds)?;
    Ok((second.identity, Odd::First))
}
