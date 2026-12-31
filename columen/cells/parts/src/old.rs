//! Tables of the old kind (MBR): four rows at the end of the first sector,
//! one of which may have a chain of more within it.

use crate::wanted::Finds;
use crate::{word, Block, Disk, Kind, Missed, No, Part, SECTOR};

/// Where the rows are, and how long one is.
const ROWS: usize = 446;
const ROW: usize = 16;
/// The type of the row that says that there is a table of the new kind.
const GUARDS: u8 = 0xee;
/// The types of a row that has a chain within it.
const EXTENDED: [u8; 3] = [0x05, 0x0f, 0x85];
/// Where a disk has its identity.
const IDENTITY: usize = 440;
/// The number of the first one within another.
const WITHIN: u32 = 5;
/// How far a chain is followed.
const STEPS: u32 = 128;

/// A row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Row {
    status: u8,
    kind: u8,
    first: u64,
    count: u64,
}

impl Row {
    fn is_empty(self) -> bool {
        self.kind == 0
    }

    fn is_extended(self) -> bool {
        EXTENDED.contains(&self.kind)
    }

    /// Its first and its last sector, counted from `base`. Nothing if it
    /// has none, or begins at that one itself, or ends after `last`.
    fn span(self, base: u64, last: u64) -> Option<(u64, u64)> {
        let (first, count) = (self.first, self.count.checked_sub(1)?);
        let first = base.checked_add(first).filter(|_| first != 0)?;
        let end = first.checked_add(count)?;
        (end <= last).then_some((first, end))
    }
}

/// The rows of a sector, if it says that it has any.
fn rows(block: &Block) -> Option<[Row; 4]> {
    if !block.ends_with(&[0x55, 0xaa]) {
        return None;
    }
    let mut rows = [Row {
        status: 0,
        kind: 0,
        first: 0,
        count: 0,
    }; 4];
    let from = block.get(ROWS..)?.as_chunks::<ROW>().0;
    for (to, from) in rows.iter_mut().zip(from) {
        *to = Row {
            status: *from.first()?,
            kind: *from.get(4)?,
            first: word(from, 8)?.into(),
            count: word(from, 12)?.into(),
        };
    }
    Some(rows)
}

/// What the first sector is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum First {
    /// Nothing that is known here.
    Nothing,
    /// The first one of a file system, on a disk without a table.
    Whole,
    /// It says that there is a table of the new kind.
    Guards,
    /// A table of the old kind.
    Table,
    /// It would be one, but it is damaged.
    Damaged,
}

/// Whether a file system begins with this sector: it begins with a jump,
/// and what follows says how the file system is laid out. The table's rows
/// are code there, or words for whoever reads them.
fn is_volume(block: &Block) -> bool {
    let jumps = matches!(block, [0xeb, _, 0x90, ..] | [0xe9, ..]);
    let named = |name: &[u8; 8]| block.get(3..11) == Some(name);
    let [low, high, cluster, reserved, more, fats] = match block.get(11..17) {
        Some(&[a, b, c, d, e, f]) => [a, b, c, d, e, f],
        _ => return false,
    };
    let sector = u16::from_le_bytes([low, high]);
    let plausible = matches!(sector, 512 | 1024 | 2048 | 4096)
        && cluster.is_power_of_two()
        && (reserved, more) != (0, 0)
        && matches!(fats, 1 | 2)
        && block.get(21).is_some_and(|media| *media >= 0xf0);
    jumps && (plausible || named(b"EXFAT   ") || named(b"NTFS    "))
}

/// Look at the first sector of a disk of so many.
#[must_use]
pub fn first(block: &Block, sectors: u64) -> First {
    let Some(rows) = rows(block) else {
        return First::Nothing;
    };
    let volume = is_volume(block);
    // Of all rows: one that is not in order is enough to not know.
    let last = sectors.saturating_sub(1);
    let mut spans = [None; 4];
    let mut sane = true;
    for (span, row) in spans.iter_mut().zip(rows) {
        sane &= matches!(row.status, 0 | 0x80);
        if !row.is_empty() {
            *span = row.span(0, last);
            // The one that guards may say more than there is.
            sane &= span.is_some() || row.kind == GUARDS;
        }
    }
    let used = rows.iter().any(|row| !row.is_empty());
    if sane && rows.iter().any(|row| row.kind == GUARDS) {
        return First::Guards;
    }
    let mut n = 0usize;
    let apart = spans.iter().all(|one| {
        n = n.saturating_add(1);
        let mut others = spans.iter().skip(n).flatten();
        one.is_none_or(|(a, b)| others.all(|(c, d)| b < *c || *d < a))
    });
    match (sane && apart, used, volume) {
        (true, true, _) => First::Table,
        (_, _, true) => First::Whole,
        (true, false, false) => First::Table,
        (false, ..) => First::Damaged,
    }
}

/// Its identity, in the first four of these bytes.
#[must_use]
pub fn identity(block: &Block) -> [u8; 16] {
    let mut identity = [0; 16];
    let from = block.iter().skip(IDENTITY).take(4);
    for (to, from) in identity.iter_mut().zip(from) {
        *to = *from;
    }
    identity
}

/// The partitions of this first sector, which is [`First::Table`]. Whether
/// the chain within one of them was in order to its end: if not, those
/// before the fault are there.
///
/// # Errors
/// [`No`].
pub fn read(disk: &mut impl Disk, block: &Block, finds: &mut Finds<'_>) -> Result<bool, No> {
    let rows = rows(block).ok_or(No::Damaged)?;
    let last = disk.sectors().saturating_sub(1);
    let mut chain = None;
    let mut whole = true;
    for (number, row) in (1..).zip(rows) {
        if row.is_empty() {
            continue;
        }
        let (first, end) = row.span(0, last).ok_or(No::Damaged)?;
        if !row.is_extended() {
            finds.sees(&part(number, row.kind, (first, end)));
        } else if chain.is_none() {
            chain = Some((first, end));
        } else {
            // There is to be one of them.
            whole = false;
        }
    }
    match chain {
        Some(chain) => Ok(within(disk, chain, finds)? && whole),
        None => Ok(whole),
    }
}

fn part(number: u32, kind: u8, (first, last): (u64, u64)) -> Part {
    Part {
        number,
        kind: Kind::Old(kind),
        unique: None,
        first,
        // The last is not before the first, and no row counts further than
        // four bytes do.
        count: last.saturating_sub(first).saturating_add(1),
        read_only: false,
    }
}

/// Those within this one: each has a sector before it with a row for it and
/// one that leads to the next, which is always further on. So no two of
/// them meet.
fn within(disk: &mut impl Disk, all: (u64, u64), finds: &mut Finds<'_>) -> Result<bool, No> {
    let (base, last) = all;
    let mut at = base;
    let mut number = WITHIN;
    for _ in 0..STEPS {
        let mut block = [0; SECTOR];
        match disk.read(at, &mut block) {
            Ok(()) => {}
            Err(Missed::Failed) => return Ok(false),
            Err(Missed::Gone) => return Err(No::Gone),
        }
        let Some([here, next, ..]) = rows(&block) else {
            return Ok(false);
        };
        let mut end = at;
        if !here.is_empty() {
            let span = here.span(at, last).filter(|_| !here.is_extended());
            let Some(span) = span else {
                return Ok(false);
            };
            finds.sees(&part(number, here.kind, span));
            (_, end) = span;
            number = number.saturating_add(1);
        }
        if next.is_empty() {
            return Ok(true);
        }
        // Counted from the beginning of all of it.
        let Some((link, _)) = next.span(base, last).filter(|_| next.is_extended()) else {
            return Ok(false);
        };
        if link <= end {
            return Ok(false);
        }
        at = link;
    }
    Ok(false)
}
