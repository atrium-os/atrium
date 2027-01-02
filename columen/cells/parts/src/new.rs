//! Tables of the new kind (GPT; UEFI Specification, "GUID Partition Table
//! Disk Layout"): a header in the second sector and another in the last,
//! each with rows of its own and sums over all of it.

use crate::wanted::Finds;
use crate::{bytes, long, word, Block, Disk, Kind, No, Part, Spans, MOST, SECTOR};

/// Where the first header is.
pub const FIRST: u64 = 1;
const SIGNATURE: &[u8] = b"EFI PART";
const REVISION: u32 = 0x1_0000;
/// The least bytes of a header, and where its own sum is among them.
const LEAST: usize = 92;
const SUM: usize = 16;
/// The most bytes that all rows have together.
const MOST_BYTES: u64 = 128 * 1024;
/// Of a row's attributes: it is not to be written.
const READ_ONLY: u64 = 1 << 60;

/// A sum over bytes as they come: CRC-32 as Ethernet has it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sum(u32);

impl Sum {
    /// Of nothing.
    pub const NONE: Sum = Sum(u32::MAX);

    /// And of these bytes after those before.
    #[must_use]
    pub fn and(self, more: &[u8]) -> Sum {
        Sum(more.iter().fold(self.0, |sum, byte| {
            (0..8).fold(sum ^ u32::from(*byte), |sum, _| {
                let odd = sum & 1 != 0;
                sum >> 1 ^ if odd { 0xedb8_8320 } else { 0 }
            })
        }))
    }

    /// What it comes to.
    #[must_use]
    pub const fn done(self) -> u32 {
        !self.0
    }
}

/// A header that is in order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    /// Where the other one is.
    pub other: u64,
    /// The disk's identity.
    pub identity: [u8; 16],
    /// The first and the last sector that a partition may have.
    usable: (u64, u64),
    /// Where the rows begin, how many there are, how long each is, and
    /// their sum.
    rows: u64,
    count: usize,
    each: usize,
    sum: u32,
}

impl Header {
    /// The header that this sector is, if it is one, of a disk of so many.
    #[must_use]
    pub fn of(block: &Block, here: u64, sectors: u64) -> Option<Header> {
        let length = usize::try_from(word(block, 12)?).ok()?;
        let covered = block.get(..length).filter(|_| length >= LEAST)?;
        let (before, rest) = covered.split_at_checked(SUM)?;
        let (sum, after) = rest.split_first_chunk()?;
        let is = Sum::NONE.and(before).and(&[0; 4]).and(after);
        let right = block.starts_with(SIGNATURE)
            && word(block, 8)? == REVISION
            && is.done() == u32::from_le_bytes(*sum)
            && long(block, 24)? == here;
        let header = Header {
            other: long(block, 32)?,
            identity: bytes(block, 56)?,
            usable: (long(block, 40)?, long(block, 48)?),
            rows: long(block, 72)?,
            count: usize::try_from(word(block, 80)?).ok()?,
            each: usize::try_from(word(block, 84)?).ok()?,
            sum: word(block, 88)?,
        };
        (right && header.is_sane(here, sectors)?).then_some(header)
    }

    /// How many sectors the rows have.
    fn length(&self) -> Option<u64> {
        let bytes = u64::try_from(self.count.checked_mul(self.each)?).ok()?;
        let sector = u64::try_from(SECTOR).ok()?;
        (bytes <= MOST_BYTES).then(|| bytes.div_ceil(sector))
    }

    /// Whether what it says can be, and nothing of the table lies where a
    /// partition may.
    fn is_sane(&self, here: u64, sectors: u64) -> Option<bool> {
        let (first, last) = self.usable;
        let end = self.rows.checked_add(self.length()?)?;
        // The first sector is the old kind's.
        let rows_over = |sector: u64| self.rows <= sector && sector < end;
        let usable = |sector: u64| first <= sector && sector <= last;
        let rows_apart = end <= first || last < self.rows;
        let sized = self.each.is_power_of_two() && (128..=4096).contains(&self.each);
        Some(
            sized
                && self.count <= MOST
                && first <= last
                && last < sectors
                && end <= sectors
                && rows_apart
                && self.rows != 0
                && ![0, FIRST, here, self.other].into_iter().any(usable)
                && ![FIRST, here, self.other].into_iter().any(rows_over),
        )
    }

    /// Whether the other header tells of the same partitions.
    #[must_use]
    pub fn is_like(&self, other: &Header) -> bool {
        let what = |header: &Header| Header {
            other: 0,
            rows: 0,
            ..*header
        };
        what(self) == what(other)
    }

    /// Read its rows. The sum is over the same bytes that the partitions
    /// are taken from, and is known only at the end: what was found before
    /// an error is nothing.
    ///
    /// # Errors
    /// [`No`].
    pub fn read(
        &self,
        disk: &mut impl Disk,
        spans: &mut Spans<'_>,
        finds: &mut Finds<'_>,
    ) -> Result<(), No> {
        spans.clear();
        let mut sum = Sum::NONE;
        let mut left = self.count.checked_mul(self.each).ok_or(No::Damaged)?;
        let mut number = 0u32;
        // How much of a row has gone by.
        let mut gone = 0usize;
        let mut at = self.rows;
        while left != 0 {
            let mut block = [0; SECTOR];
            disk.read(at, &mut block)?;
            at = at.checked_add(1).ok_or(No::Damaged)?;
            let count = left.min(SECTOR);
            let here = block.get(..count).ok_or(No::Damaged)?;
            left = left.saturating_sub(count);
            sum = sum.and(here);
            // All that is looked at is in the first 128 bytes of a row, and
            // a sector has whole pieces of those.
            for piece in here.as_chunks::<128>().0 {
                if gone == 0 {
                    number = number.saturating_add(1);
                    self.row(number, piece, spans, finds).ok_or(No::Damaged)?;
                }
                gone = gone.saturating_add(128);
                if gone == self.each {
                    gone = 0;
                }
            }
        }
        if sum.done() == self.sum && spans.are_apart() {
            Ok(())
        } else {
            Err(No::Damaged)
        }
    }

    /// One row. Nothing if it is not in order.
    fn row(
        &self,
        number: u32,
        row: &[u8],
        spans: &mut Spans<'_>,
        finds: &mut Finds<'_>,
    ) -> Option<()> {
        let kind = bytes(row, 0)?;
        if kind == [0; 16] {
            return Some(());
        }
        let (first, last) = (long(row, 32)?, long(row, 40)?);
        let (from, to) = self.usable;
        if first < from || last < first || to < last {
            return None;
        }
        spans.add(first, last)?;
        finds.sees(&Part {
            number,
            kind: Kind::New(kind),
            unique: bytes(row, 16),
            first,
            count: last.checked_sub(first)?.checked_add(1)?,
            read_only: long(row, 48)? & READ_ONLY != 0,
        });
        Some(())
    }
}
