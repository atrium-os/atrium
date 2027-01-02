//! The machine's memory map, turned into what the kernel takes for
//! itself at boot and what becomes untyped memory.
//!
//! The map comes from the firmware by way of the loader. It is used
//! the careful way round: memory is free only where the map says so
//! *and* nothing else in the map touches it. Firmware maps overlap,
//! are unsorted and are not page-aligned on real machines; an entry
//! that says "reserved" always wins over one that says "free", and a
//! free entry is cut inward to whole pages. Memory lost this way is
//! lost; memory wrongly taken is a capability into the firmware's
//! tables (review finding C30-4).
//!
//! The kernel takes its own memory once, here, and has none
//! afterwards (kernel specification §3.2). What it took is named to
//! [`columen_core::Boot`] as `owned`, so that no capability leads
//! into it.

use columen_core::MAX_PHYS_BITS;

/// One entry of the firmware's memory map, as the firmware gave it:
/// the loader passes the numbers on and decides nothing (review
/// finding C-H1-4).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Region {
    /// Where it begins.
    pub base: u64,
    /// How many bytes.
    pub bytes: u64,
    /// The firmware's type for it (UEFI specification, memory types).
    pub kind: u32,
    /// The firmware's attributes for it.
    pub attributes: u64,
}

/// The one type of memory that is free: ordinary memory nothing
/// uses. Not the loader's (the kernel's image and what the loader
/// made for it), not the firmware's code and data of either kind,
/// not ACPI's tables or storage, not device registers, not
/// persistent memory, not a type this kernel has not heard of.
pub const CONVENTIONAL: u32 = 7;
/// The type the firmware gives what it reserves without saying why.
pub const RESERVED: u32 = 0;
/// The attribute ordinary memory has: it can be cached write-back.
pub const WRITE_BACK: u64 = 0x8;
/// An attribute it must not have: memory the firmware sets aside for
/// a special purpose, which the operating system is asked to leave.
pub const SPECIAL_PURPOSE: u64 = 0x4_0000;

impl Region {
    /// Whether the firmware calls this memory, of any use: the
    /// loader's and the firmware's own code and data, ordinary
    /// memory, and the two kinds that hold ACPI's tables. Not what it
    /// calls reserved, unusable, a device's registers or persistent,
    /// and no kind this code does not know. The kernel maps this and
    /// nothing else (review finding C-H2-5): a cached mapping of a
    /// device's registers lets the processor read them by guessing.
    #[must_use]
    pub const fn ram(&self) -> bool {
        matches!(self.kind, 1..=7 | 9 | 10)
    }

    /// Whether the firmware calls this reserved and says no more: not
    /// memory to use, and not a device's registers by its word. Some
    /// firmware keeps its tables there; the kernel reads them through
    /// a window of its own ([`crate::x86_64::paging::map_window`]) and maps
    /// nothing else of it.
    #[must_use]
    pub const fn reserved(&self) -> bool {
        self.kind == RESERVED
    }

    /// Whether the firmware calls this memory ordinary and unused.
    #[must_use]
    pub const fn free(&self) -> bool {
        self.kind == CONVENTIONAL
            && self.attributes & WRITE_BACK != 0
            && self.attributes & SPECIAL_PURPOSE == 0
    }
}

/// Why a map could not be used.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// A free entry's end is beyond what a number can say. The map is
    /// not believed.
    BadRegion,
    /// The free memory is in more pieces than [`MAX_RANGES`].
    TooMany,
}

/// How many separate ranges of free memory the kernel keeps track of
/// while it boots.
pub const MAX_RANGES: usize = 256;
/// The size of a page, as a power of two.
pub const PAGE_BITS: u32 = 12;
/// The size of a page.
pub const PAGE: u64 = 1 << PAGE_BITS;
/// Nothing below is ever free, whatever the map says: the first
/// megabyte belongs to the firmware and to history.
pub const LOWEST: u64 = 1 << 20;

/// The free memory of the machine: ranges of whole pages, in order,
/// that do not touch.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Free {
    /// `(start, end)`, the end not included. Only the first `count`
    /// mean anything.
    ranges: [(u64, u64); MAX_RANGES],
    count: usize,
}

/// A block of memory whose size is a power of two and whose base is a
/// multiple of its size: what an untyped object is made of.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Block {
    /// Where it begins.
    pub base: u64,
    /// Its size as a power of two.
    pub bits: u8,
}

fn limit() -> u64 {
    1u64.checked_shl(MAX_PHYS_BITS).unwrap_or(u64::MAX)
}

fn up(n: u64) -> Option<u64> {
    Some(n.checked_add(PAGE.wrapping_sub(1))? & !PAGE.wrapping_sub(1))
}

fn down(n: u64) -> u64 {
    n & !PAGE.wrapping_sub(1)
}

impl Free {
    /// No memory.
    #[must_use]
    pub const fn none() -> Free {
        Free {
            ranges: [(0, 0); MAX_RANGES],
            count: 0,
        }
    }

    /// Every range the firmware calls memory ([`Region::ram`]), whole
    /// pages, ranges that touch made one: what the direct map covers.
    ///
    /// # Errors
    /// [`Error::BadRegion`] for memory that does not begin and end at
    /// a page or whose end cannot be said, [`Error::TooMany`].
    pub fn mapped(map: impl Iterator<Item = Region>) -> Result<Free, Error> {
        let mut all = Free::none();
        for r in map.filter(|r| r.ram() && r.bytes != 0) {
            let end = r.base.checked_add(r.bytes).ok_or(Error::BadRegion)?;
            if up(r.base) != Some(r.base) || up(end) != Some(end) || end > limit() {
                return Err(Error::BadRegion);
            }
            all.add(r.base, end)?;
        }
        Ok(all)
    }

    /// Every range the firmware calls reserved ([`Region::reserved`])
    /// and nothing else as well, in the same way: where a table of
    /// the firmware's may be read through the window.
    ///
    /// # Errors
    /// As [`Free::mapped`].
    pub fn reserved(map: impl Iterator<Item = Region> + Clone) -> Result<Free, Error> {
        let mut all = Free::none();
        for r in map.clone().filter(|r| r.reserved() && r.bytes != 0) {
            let end = r.base.checked_add(r.bytes).ok_or(Error::BadRegion)?;
            if up(r.base) != Some(r.base) || up(end) != Some(end) || end > limit() {
                return Err(Error::BadRegion);
            }
            all.add(r.base, end)?;
        }
        // Whatever else the map says of the same place wins, a
        // device's registers above all: reserved alone, or not at all.
        for r in map.filter(|r| !r.reserved() && r.bytes != 0) {
            let end = r.base.checked_add(r.bytes).and_then(up).unwrap_or(u64::MAX);
            all.remove(down(r.base), end)?;
        }
        Ok(all)
    }

    /// The free memory a map describes.
    ///
    /// # Errors
    /// [`Error::BadRegion`], [`Error::TooMany`]. Nothing is then
    /// known to be free.
    pub fn from_map(map: &[Region]) -> Result<Free, Error> {
        Free::from_regions(map.iter().copied())
    }

    /// The same, for a map that is not an array: it is gone through
    /// twice.
    ///
    /// # Errors
    /// As [`Free::from_map`].
    pub fn from_regions(map: impl Iterator<Item = Region> + Clone) -> Result<Free, Error> {
        Free::between(map, LOWEST, limit())
    }

    /// What the map calls free in the first megabyte, but for the
    /// first page: never handed to anybody, and looked at only for
    /// the one page a processor must start on, which has to be down
    /// there (hardware layer design §5c, H4-4).
    ///
    /// # Errors
    /// As [`Free::from_map`].
    pub fn low(map: impl Iterator<Item = Region> + Clone) -> Result<Free, Error> {
        Free::between(map, PAGE, LOWEST)
    }

    fn between(
        map: impl Iterator<Item = Region> + Clone,
        lowest: u64,
        highest: u64,
    ) -> Result<Free, Error> {
        let mut free = Free::none();
        for r in map.clone().filter(|r| r.free() && r.bytes != 0) {
            let end = r.base.checked_add(r.bytes).ok_or(Error::BadRegion)?;
            let start = up(r.base).ok_or(Error::BadRegion)?.max(lowest);
            let end = down(end).min(highest);
            if start < end {
                free.add(start, end)?;
            }
        }
        for r in map.filter(|r| !r.free() && r.bytes != 0) {
            // An end that cannot be said takes everything above.
            let end = r.base.checked_add(r.bytes).and_then(up).unwrap_or(u64::MAX);
            free.remove(down(r.base), end)?;
        }
        Ok(free)
    }

    /// Take a range out of the free memory, whole pages outward: one
    /// the firmware asks an IOMMU to leave as it is for some device
    /// (what `acpi::Iommus::asked` lists). A device may write there
    /// whatever the kernel does, so nothing of the kernel's or of a
    /// cell's is ever put there.
    ///
    /// # Errors
    /// [`Error::TooMany`].
    pub fn keep_out(&mut self, base: u64, bytes: u64) -> Result<(), Error> {
        if bytes == 0 {
            return Ok(());
        }
        let end = base.checked_add(bytes).and_then(up).unwrap_or(u64::MAX);
        self.remove(down(base), end)
    }

    /// The ranges, lowest first: `(start, end)`, the end not included.
    pub fn ranges(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.ranges.iter().take(self.count).copied()
    }

    /// How many bytes are free.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.ranges()
            .fold(0u64, |n, (s, e)| n.saturating_add(e.saturating_sub(s)))
    }

    fn insert(&mut self, at: usize, range: (u64, u64)) -> Result<(), Error> {
        if self.count >= MAX_RANGES || at > self.count {
            return Err(Error::TooMany);
        }
        self.ranges
            .copy_within(at..self.count, at.saturating_add(1));
        *self.ranges.get_mut(at).ok_or(Error::TooMany)? = range;
        self.count = self.count.saturating_add(1);
        Ok(())
    }

    fn drop_at(&mut self, at: usize) {
        if at < self.count {
            self.ranges
                .copy_within(at.saturating_add(1)..self.count, at);
            self.count = self.count.saturating_sub(1);
        }
    }

    /// Make `start..end` free, joined with what it touches.
    fn add(&mut self, mut start: u64, mut end: u64) -> Result<(), Error> {
        let mut i = 0;
        while let Some(&(s, e)) = self.ranges.get(i).filter(|_| i < self.count) {
            if e < start {
                i = i.saturating_add(1);
            } else if s > end {
                break;
            } else {
                start = start.min(s);
                end = end.max(e);
                self.drop_at(i);
            }
        }
        self.insert(i, (start, end))
    }

    /// Make nothing of `start..end` free.
    fn remove(&mut self, start: u64, end: u64) -> Result<(), Error> {
        let mut i = 0;
        while let Some(&(s, e)) = self.ranges.get(i).filter(|_| i < self.count) {
            if e <= start || s >= end {
                i = i.saturating_add(1);
                continue;
            }
            self.drop_at(i);
            if s < start {
                self.insert(i, (s, start))?;
                i = i.saturating_add(1);
            }
            if end < e {
                self.insert(i, (end, e))?;
                i = i.saturating_add(1);
            }
        }
        Ok(())
    }

    /// Take `bytes` (rounded up to whole pages) at a multiple of
    /// `align`, a power of two, out of the free memory, and say where.
    /// The memory comes from as high as there is room, so that what
    /// stays free low down stays in large pieces. `None` if there is
    /// no such room, or `bytes` is none, or `align` is not a power of
    /// two; nothing is taken then.
    pub fn take(&mut self, bytes: u64, align: u64) -> Option<u64> {
        if bytes == 0 || !align.is_power_of_two() {
            return None;
        }
        let bytes = up(bytes)?;
        let mask = !align.max(PAGE).wrapping_sub(1);
        let mut i = self.count;
        while i > 0 {
            i = i.saturating_sub(1);
            let &(s, e) = self.ranges.get(i)?;
            let Some(at) = e.checked_sub(bytes).map(|at| at & mask) else {
                continue;
            };
            if at < s {
                continue;
            }
            let end = at.checked_add(bytes)?;
            // A piece above and a piece below may both remain: one
            // more range than before, for which there must be room.
            if s < at && end < e && self.count >= MAX_RANGES {
                continue;
            }
            self.remove(at, end).ok()?;
            return Some(at);
        }
        None
    }

    /// Take `pages` whole pages that end at or below `limit`, as high
    /// as there are any, and say where. For the few things a
    /// processor must find low down: the page it starts on, below
    /// 1 MiB, and tables it loads with 32 bits. `None`, and nothing
    /// taken, if there is no such room.
    pub fn take_below(&mut self, limit: u64, pages: u64) -> Option<u64> {
        let bytes = pages.checked_mul(PAGE).filter(|bytes| *bytes != 0)?;
        let mut i = self.count;
        while i > 0 {
            i = i.saturating_sub(1);
            let &(s, e) = self.ranges.get(i)?;
            let Some(at) = e.min(limit).checked_sub(bytes).map(|at| at & !(PAGE - 1)) else {
                continue;
            };
            if at < s {
                continue;
            }
            let end = at.checked_add(bytes)?;
            if s < at && end < e && self.count >= MAX_RANGES {
                continue;
            }
            self.remove(at, end).ok()?;
            return Some(at);
        }
        None
    }

    /// Whether every byte of `base..base + bytes` is free.
    #[must_use]
    pub fn holds(&self, base: u64, bytes: u64) -> bool {
        self.range_of(base, bytes).is_some()
    }

    /// The range that has every byte of `base..base + bytes`; none
    /// for no bytes.
    #[must_use]
    pub fn range_of(&self, base: u64, bytes: u64) -> Option<(u64, u64)> {
        let end = base.checked_add(bytes)?;
        let ranges = self.ranges.get(..self.count).unwrap_or(&[]);
        // The first range that ends beyond the base is the only one
        // that can hold it: the ranges are in order and do not touch.
        let i = ranges.partition_point(|&(_, e)| e <= base);
        ranges
            .get(i)
            .copied()
            .filter(|&(s, e)| bytes != 0 && s <= base && end <= e)
    }

    /// The largest blocks of the free memory, as many as `into` has
    /// room for, largest first; of two the same size the lower
    /// first. Returns how many there are and how many bytes of free
    /// memory are in none of them. A kernel has a slot for each block
    /// it hands out, and a map in many small pieces has more blocks
    /// than slots: the smallest are left, and the caller says how
    /// much that was (review of C-H1-1).
    pub fn largest_blocks(&self, most: u8, into: &mut [Block]) -> (usize, u64) {
        let (mut count, mut lost) = (0usize, 0u64);
        let size = |b: &Block| 1u64.checked_shl(u32::from(b.bits)).unwrap_or(0);
        for block in self.blocks(most) {
            // Where it goes: after every block at least as large.
            let kept = into.get(..count).unwrap_or(&[]);
            let at = kept.partition_point(|k| k.bits >= block.bits);
            if at >= into.len() {
                lost = lost.saturating_add(size(&block));
                continue;
            }
            if count == into.len() {
                // The smallest, which is the last, makes room.
                if let Some(last) = into.last() {
                    lost = lost.saturating_add(size(last));
                }
                count = count.saturating_sub(1);
            }
            into.copy_within(at..count, at.saturating_add(1));
            if let Some(place) = into.get_mut(at) {
                *place = block;
            }
            count = count.saturating_add(1);
        }
        (count, lost)
    }

    /// The free memory as blocks, each as large as its place allows
    /// and no larger than `most` (a power of two): lowest first.
    /// Every free page is in exactly one block.
    pub fn blocks(&self, most: u8) -> impl Iterator<Item = Block> + '_ {
        let most = u32::from(most).clamp(PAGE_BITS, 63);
        let mut ranges = self.ranges();
        let mut now: Option<(u64, u64)> = None;
        core::iter::from_fn(move || loop {
            let (at, end) = match now.filter(|(at, end)| at < end) {
                Some(range) => range,
                None => {
                    now = Some(ranges.next()?);
                    continue;
                }
            };
            // The largest power of two that `at` is a multiple of,
            // that fits, and that is allowed.
            let left = end.saturating_sub(at);
            let fits = 63u32.saturating_sub(left.leading_zeros());
            let bits = at.trailing_zeros().min(fits).min(most);
            let size = 1u64.checked_shl(bits)?;
            now = Some((at.saturating_add(size), end));
            return Some(Block {
                base: at,
                bits: u8::try_from(bits).ok()?,
            });
        })
    }
}

#[cfg(test)]
#[allow(
    clippy::indexing_slicing,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects,
    clippy::as_conversions,
    clippy::panic
)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const M: u64 = 1 << 20;

    fn free(base: u64, bytes: u64) -> Region {
        Region {
            base,
            bytes,
            kind: CONVENTIONAL,
            attributes: 0xf,
        }
    }

    /// Reserved memory.
    fn kept(base: u64, bytes: u64) -> Region {
        Region {
            base,
            bytes,
            kind: 0,
            attributes: 0,
        }
    }

    fn ranges(f: &Free) -> Vec<(u64, u64)> {
        f.ranges().collect()
    }

    #[test]
    fn free_is_what_the_map_calls_free_and_nothing_else_touches() {
        // In order, touching: one range.
        let f = Free::from_map(&[free(2 * M, M), free(3 * M, M)]).unwrap();
        assert_eq!(ranges(&f), [(2 * M, 4 * M)]);
        assert_eq!(f.bytes(), 2 * M);
        // Out of order and overlapping.
        let f = Free::from_map(&[free(8 * M, 2 * M), free(2 * M, M), free(9 * M, 3 * M)]).unwrap();
        assert_eq!(ranges(&f), [(2 * M, 3 * M), (8 * M, 12 * M)]);
        // What is not free wins, wherever it stands in the map, and by
        // whole pages.
        for map in [
            [free(2 * M, 4 * M), kept(3 * M + 1, 1)],
            [kept(3 * M + 1, 1), free(2 * M, 4 * M)],
        ] {
            let f = Free::from_map(&map).unwrap();
            assert_eq!(ranges(&f), [(2 * M, 3 * M), (3 * M + PAGE, 6 * M)]);
        }
        // A free entry is cut inward to whole pages; less than a page
        // is nothing.
        let f = Free::from_map(&[free(2 * M + 1, 3 * PAGE), free(4 * M + 1, PAGE)]).unwrap();
        assert_eq!(ranges(&f), [(2 * M + PAGE, 2 * M + 3 * PAGE)]);
        // Two free entries that share a page do not make it free.
        let f = Free::from_map(&[free(2 * M, PAGE / 2), free(2 * M + PAGE / 2, PAGE / 2)]).unwrap();
        assert_eq!(ranges(&f), []);
        // Nothing below the first megabyte, nothing beyond what a
        // processor can address.
        let top = 1u64 << MAX_PHYS_BITS;
        let f = Free::from_map(&[free(0, 2 * M), free(top - M, 2 * M)]).unwrap();
        assert_eq!(ranges(&f), [(M, 2 * M), (top - M, top)]);
        // An entry that is not free and has no end takes all above it.
        let f = Free::from_map(&[free(2 * M, 4 * M), kept(3 * M, u64::MAX)]).unwrap();
        assert_eq!(ranges(&f), [(2 * M, 3 * M)]);
        // A free entry with no end is not believed, and nor is the map.
        assert_eq!(
            Free::from_map(&[free(2 * M, M), free(3 * M, u64::MAX)]),
            Err(Error::BadRegion)
        );
        assert_eq!(Free::from_map(&[free(u64::MAX, 1)]), Err(Error::BadRegion));
        // Entries of no length say nothing.
        let f = Free::from_map(&[free(2 * M, M), kept(2 * M, 0), free(9 * M, 0)]).unwrap();
        assert_eq!(ranges(&f), [(2 * M, 3 * M)]);
    }

    #[test]
    fn only_ordinary_unused_memory_is_free_whatever_else_the_firmware_lists() {
        // Every type the firmware has, and some it has not: one is
        // free. Among the others are the loader's (1, 2), the boot
        // services' (3, 4), ACPI's (9, 10), device registers (11),
        // persistent memory (14) and memory not yet accepted (15).
        for kind in (0..32).chain([0x7000_0000, 0x8000_0000, u32::MAX]) {
            let map = [Region {
                base: 2 * M,
                bytes: M,
                kind,
                attributes: 0xf,
            }];
            let f = Free::from_map(&map).unwrap();
            assert_eq!(f.bytes() != 0, kind == 7, "type {kind}");
        }
        // Ordinary by type, but not memory to cache, or set aside.
        for (attributes, is_free) in [
            (0xf, true),
            (0x8, true),
            (0x8 | 1 << 63, true),
            (0x7, false),
            (0, false),
            (0xf | 0x4_0000, false),
        ] {
            let map = [Region {
                base: 2 * M,
                bytes: M,
                kind: 7,
                attributes,
            }];
            let f = Free::from_map(&map).unwrap();
            assert_eq!(f.bytes() != 0, is_free, "attributes {attributes:#x}");
            // And then it is in the way like anything that is not free.
            let over = [free(M, 4 * M), map[0]];
            let f = Free::from_map(&over).unwrap();
            assert_eq!(f.bytes(), if is_free { 4 * M } else { 3 * M });
        }
    }

    #[test]
    fn a_range_a_device_is_promised_is_kept_out_by_whole_pages() {
        let mut f = Free::from_map(&[free(2 * M, 4 * M)]).unwrap();
        f.keep_out(3 * M + 5, 2).unwrap();
        assert_eq!(ranges(&f), [(2 * M, 3 * M), (3 * M + PAGE, 6 * M)]);
        f.keep_out(5 * M, u64::MAX).unwrap();
        assert_eq!(ranges(&f), [(2 * M, 3 * M), (3 * M + PAGE, 5 * M)]);
        let before = f.clone();
        f.keep_out(2 * M, 0).unwrap();
        f.keep_out(8 * M, M).unwrap();
        assert_eq!(f, before);
        // Nothing taken afterwards lies there.
        let mut f = Free::from_map(&[free(2 * M, 4 * M)]).unwrap();
        f.keep_out(4 * M, 2 * M).unwrap();
        assert_eq!(f.take(PAGE, PAGE), Some(4 * M - PAGE));
        // More pieces than there is room for is an error here too.
        let mut f = Free::from_map(&[free(2 * M, 64 * M)]).unwrap();
        for i in 0..MAX_RANGES as u64 - 1 {
            f.keep_out(3 * M + i * 2 * PAGE, 1).unwrap();
        }
        assert_eq!(f.keep_out(40 * M, 1), Err(Error::TooMany));
    }

    #[test]
    fn more_pieces_than_there_is_room_for_is_an_error() {
        let mut map: Vec<Region> = (0..MAX_RANGES as u64)
            .map(|i| free(2 * M + i * 2 * PAGE, PAGE))
            .collect();
        assert_eq!(Free::from_map(&map).unwrap().ranges().count(), MAX_RANGES);
        map.push(free(64 * M, PAGE));
        assert_eq!(Free::from_map(&map), Err(Error::TooMany));
        // The same by cutting.
        let mut map = std::vec![free(2 * M, 64 * M)];
        map.extend((0..MAX_RANGES as u64 - 1).map(|i| kept(3 * M + i * 2 * PAGE, 1)));
        assert_eq!(Free::from_map(&map).unwrap().ranges().count(), MAX_RANGES);
        map.push(kept(40 * M, 1));
        assert_eq!(Free::from_map(&map), Err(Error::TooMany));
    }

    /// What the map calls free in the first megabyte is never in the
    /// free memory, and is found apart, without the first page and
    /// without what anything else in the map touches. What is taken
    /// below a limit ends at or below it, is as high as that allows,
    /// and is free no more.
    #[test]
    fn the_first_megabyte_is_looked_at_apart_and_taken_from_the_top() {
        let map = [
            free(0, 0x8_f000),
            kept(0x8_f000, 0x7_1000),
            kept(0x3000, 0x1000),
            free(M, 63 * M),
        ];
        let mut f = Free::from_map(&map).unwrap();
        assert_eq!(f.take_below(M, 1), None);
        let mut low = Free::low(map.iter().copied()).unwrap();
        assert_eq!(ranges(&low), [(0x1000, 0x3000), (0x4000, 0x8_f000)]);
        assert_eq!(low.take_below(M, 1), Some(0x8_e000));
        assert!(!low.holds(0x8_e000, PAGE) && low.holds(0x8_d000, PAGE));
        assert_eq!(low.take_below(0x3800, 2), Some(0x1000));
        assert_eq!(low.take_below(0x3800, 1), None);
        assert_eq!(low.take_below(M, 0), None);
        // A limit inside a range, and nothing where nothing is free.
        let before = f.bytes();
        assert_eq!(f.take_below(2 * M + 0x800, 4), Some(2 * M - 0x4000));
        assert_eq!(f.bytes(), before - 4 * PAGE);
        assert_eq!(f.take_below(M + 0x800, 1), None);
        let none = Free::low([kept(0, M), free(M, M)].into_iter()).unwrap();
        assert_eq!(none.bytes(), 0);
    }

    #[test]
    fn what_is_taken_was_free_is_aligned_and_is_free_no_more() {
        let mut f = Free::from_map(&[free(2 * M, 2 * M), free(16 * M, 16 * M + PAGE)]).unwrap();
        // From the top, at the alignment asked for.
        assert_eq!(f.take(1, PAGE), Some(32 * M));
        assert_eq!(f.take(2 * M, 2 * M), Some(30 * M));
        assert_eq!(f.take(PAGE + 1, 4 * M), Some(28 * M));
        assert_eq!(
            ranges(&f),
            [
                (2 * M, 4 * M),
                (16 * M, 28 * M),
                (28 * M + 2 * PAGE, 30 * M)
            ]
        );
        // Too large for the highest range: the next one down.
        let mut g = Free::from_map(&[free(2 * M, 8 * M), free(16 * M, M)]).unwrap();
        assert_eq!(g.take(2 * M, PAGE), Some(8 * M));
        // No room, nothing asked, no alignment: nothing changes.
        let before = f.clone();
        assert_eq!(f.take(64 * M, PAGE), None);
        assert_eq!(f.take(4 * M, 32 * M), None);
        assert_eq!(f.take(0, PAGE), None);
        assert_eq!(f.take(PAGE, 0), None);
        assert_eq!(f.take(PAGE, 3 * PAGE), None);
        assert_eq!(f.take(u64::MAX, PAGE), None);
        assert_eq!(f, before);
        // A take that would need one range more than there is room
        // for is made elsewhere or not at all.
        let map: Vec<Region> = (0..MAX_RANGES as u64)
            .map(|i| free(2 * M + i * 8 * PAGE, 4 * PAGE))
            .collect();
        let mut f = Free::from_map(&map).unwrap();
        let before = f.clone();
        assert_eq!(f.take(PAGE, 2 * PAGE), None);
        assert_eq!(f, before);
        assert!(f.take(PAGE, PAGE).is_some());
    }

    #[test]
    fn blocks_are_every_free_page_once_each_as_large_as_its_place_allows() {
        let f = Free::from_map(&[free(M, 7 * M), free(16 * M + PAGE, 3 * PAGE)]).unwrap();
        let blocks: Vec<(u64, u8)> = f.blocks(63).map(|b| (b.base, b.bits)).collect();
        assert_eq!(
            blocks,
            [
                (M, 20),
                (2 * M, 21),
                (4 * M, 22),
                (16 * M + PAGE, 12),
                (16 * M + 2 * PAGE, 13)
            ]
        );
        // No larger than allowed.
        let blocks: Vec<(u64, u8)> = f.blocks(21).map(|b| (b.base, b.bits)).collect();
        assert_eq!(
            blocks[..4],
            [(M, 20), (2 * M, 21), (4 * M, 21), (6 * M, 21)]
        );
        assert_eq!(Free::none().blocks(30).count(), 0);
    }

    /// A small generator, so that a failing case can be run again.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    #[test]
    fn maps_made_at_random_give_the_free_pages_a_page_list_gives() {
        const PAGES: u64 = 512;
        let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
        let (mut took, mut refused, mut split) = (0u32, 0u32, 0u32);
        for _ in 0..4000 {
            let entries = rng.below(12);
            let map: Vec<Region> = (0..entries)
                .map(|_| {
                    // Bytes, not pages: entries begin and end anywhere.
                    let base = LOWEST + rng.below(PAGES * PAGE);
                    let most = if rng.below(3) == 0 {
                        3 * PAGE
                    } else {
                        96 * PAGE
                    };
                    let bytes = rng.below(most);
                    if rng.below(3) != 0 {
                        free(base, bytes)
                    } else {
                        kept(base, bytes)
                    }
                })
                .collect();
            // The other way of saying it: a page is free if one free
            // entry has all of it and no other entry any of it.
            let mut want = std::vec![false; (2 * PAGES) as usize];
            for (n, page) in want.iter_mut().enumerate() {
                let (s, e) = (LOWEST + n as u64 * PAGE, LOWEST + (n as u64 + 1) * PAGE);
                let whole = map
                    .iter()
                    .any(|r| r.free() && r.bytes != 0 && r.base <= s && e <= r.base + r.bytes);
                let touched = map
                    .iter()
                    .any(|r| !r.free() && r.bytes != 0 && r.base < e && s < r.base + r.bytes);
                *page = whole && !touched;
            }
            let mut f = Free::from_map(&map).unwrap();
            let pages = |f: &Free| {
                let mut got = std::vec![false; (2 * PAGES) as usize];
                let mut last = 0;
                for (s, e) in f.ranges() {
                    assert!(s < e && s % PAGE == 0 && e % PAGE == 0, "{s:#x}..{e:#x}");
                    assert!(last < s || last == 0, "ranges touch or are out of order");
                    last = e;
                    for p in (s - LOWEST) / PAGE..(e - LOWEST) / PAGE {
                        assert!(!got[p as usize]);
                        got[p as usize] = true;
                    }
                }
                got
            };
            assert_eq!(pages(&f), want, "{map:?}");
            // Blocks: the same pages, once each, each block aligned
            // and as large as can be.
            let most = 12 + rng.below(8) as u8;
            let mut seen = std::vec![false; want.len()];
            for b in f.blocks(most) {
                let size = 1u64 << b.bits;
                assert!(b.bits >= 12 && b.bits <= most && b.base % size == 0);
                for p in (b.base - LOWEST) / PAGE..(b.base + size - LOWEST) / PAGE {
                    assert!(want[p as usize] && !seen[p as usize], "{b:?}");
                    seen[p as usize] = true;
                }
                // Twice the size would not be aligned, or not allowed,
                // or not all free and unseen.
                if b.bits < most && b.base % (2 * size) == 0 {
                    let next = (b.base + size - LOWEST) / PAGE;
                    let all = (next..next + size / PAGE)
                        .all(|p| want.get(p as usize).copied().unwrap_or(false));
                    assert!(!all, "{b:?} could be twice as large");
                }
            }
            assert_eq!(seen, want);
            // Takes: inside what was free, aligned, gone afterwards,
            // and nothing else changes.
            for _ in 0..4 {
                let bytes = 1 + rng.below(20 * PAGE);
                let align = PAGE << rng.below(5);
                let before = pages(&f);
                match f.take(bytes, align) {
                    Some(at) => {
                        took += 1;
                        assert_eq!(at % align, 0);
                        let n = bytes.div_ceil(PAGE);
                        let first = (at - LOWEST) / PAGE;
                        let after = pages(&f);
                        for (p, (&b, &a)) in before.iter().zip(&after).enumerate() {
                            let inside = (first..first + n).contains(&(p as u64));
                            assert_eq!((b, a), (b, b && !inside));
                            assert!(!inside || b, "took a page that was not free");
                        }
                        let below = first > 0 && before[first as usize - 1];
                        let above = before.get((first + n) as usize) == Some(&true);
                        split += u32::from(below && above);
                    }
                    None => {
                        refused += 1;
                        assert_eq!(pages(&f), before);
                        // There was no room: no aligned run of free
                        // pages that long.
                        let n = bytes.div_ceil(PAGE) as usize;
                        let step = (align / PAGE) as usize;
                        let lowest = (LOWEST / PAGE) as usize;
                        let room = (0..before.len()).any(|p| {
                            (p + lowest).is_multiple_of(step)
                                && p + n <= before.len()
                                && before[p..p + n].iter().all(|&b| b)
                        });
                        assert!(!room, "{bytes} at {align} refused with room");
                    }
                }
            }
        }
        // Each outcome happened, or the test tests less than it says.
        assert!(
            took > 1000 && refused > 1000 && split > 100,
            "{took} {refused} {split}"
        );
    }

    /// Reserved is the one kind the firmware gives no reason for:
    /// not memory of any use, not a device's registers, not a kind
    /// this code has not heard of.
    #[test]
    fn what_is_reserved_is_that_kind_alone() {
        let map: Vec<Region> = (0..16u32)
            .map(|kind| Region {
                base: u64::from(kind) * 0x10_0000,
                bytes: 0x1000,
                kind,
                attributes: WRITE_BACK,
            })
            .collect();
        let r = Free::reserved(map.iter().copied()).unwrap();
        assert_eq!(r.ranges().collect::<Vec<_>>(), [(0, 0x1000)]);
        // What the map also calls anything else is not reserved: a
        // device's registers, memory, or a kind unheard of, wherever
        // in the map the other entry stands.
        let piece = |base, bytes, kind| Region {
            base,
            bytes,
            kind,
            attributes: WRITE_BACK,
        };
        for other in [11u32, 12, 9, 7, 0x7000_0000] {
            for first in [true, false] {
                let mut map = std::vec![piece(0x10_0000, 0x8000, 0)];
                let over = piece(0x10_2800, 0x1000, other);
                if first {
                    map.insert(0, over);
                } else {
                    map.push(over);
                }
                let r = Free::reserved(map.iter().copied()).unwrap();
                assert_eq!(
                    r.ranges().collect::<Vec<_>>(),
                    [(0x10_0000, 0x10_2000), (0x10_4000, 0x10_8000)],
                    "{other} {first}"
                );
            }
        }
        let m = Free::mapped(map.iter().copied()).unwrap();
        assert!(!m.holds(0, 0x1000));
        for (kind, region) in map.iter().enumerate() {
            assert_eq!(region.reserved(), kind == 0);
            assert!(!(region.reserved() && region.ram()));
        }
    }

    #[test]
    fn what_is_mapped_is_every_kind_of_memory_and_no_device() {
        let of = |kind: u32, base: u64, pages: u64| Region {
            base,
            bytes: pages * PAGE,
            kind,
            attributes: 0xf,
        };
        // Loader data, ordinary memory and ACPI's tables touch and
        // are one range; reserved memory, a device's registers and a
        // kind from the future are in none.
        let map = [
            of(2, 0x1000, 3),
            of(CONVENTIONAL, 0x4000, 4),
            of(9, 0x8000, 1),
            of(0, 0x9000, 1),
            of(10, 0xa000, 1),
            of(11, 0xfee0_0000, 1),
            of(12, 0xfec0_0000, 1),
            of(8, 0x10_0000, 1),
            of(14, 0x20_0000, 1),
            of(16, 0x30_0000, 1),
            of(3, 0x40_0000, 0),
        ];
        let m = Free::mapped(map.into_iter()).unwrap();
        assert_eq!(
            m.ranges().collect::<Vec<_>>(),
            [(0x1000, 0x9000), (0xa000, 0xb000)]
        );
        // Memory below the first megabyte is mapped, though never free.
        assert!(m.holds(0x1000, 8) && !m.holds(0x9000, 8) && !m.holds(0xfee0_0000, 8));
        for bad in [
            of(2, 0x1800, 1),
            Region {
                bytes: 100,
                ..of(2, 0x1000, 1)
            },
        ] {
            assert_eq!(Free::mapped([bad].into_iter()), Err(Error::BadRegion));
        }
        let end = Region {
            base: u64::MAX - PAGE + 1,
            ..of(2, 0, 1)
        };
        assert_eq!(Free::mapped([end].into_iter()), Err(Error::BadRegion));
    }

    #[test]
    fn holds_is_true_for_bytes_inside_one_free_range_only() {
        let f = Free::from_map(&[
            free(0x10_0000, 0x10_0000),
            free(0x40_0000, 0x1000),
            free(0x40_1000, 0x1000),
        ])
        .unwrap();
        assert_eq!(
            f.ranges().collect::<Vec<_>>(),
            [(0x10_0000, 0x20_0000), (0x40_0000, 0x40_2000)]
        );
        for (base, bytes, held) in [
            (0x10_0000, 8, true),
            (0x1f_fff8, 8, true),
            (0x1f_fff9, 8, false),
            (0x20_0000, 8, false),
            (0x0f_fff8, 8, false),
            (0x0f_fff8, 16, false),
            (0x10_0000, 0x10_0000, true),
            (0x10_0000, 0x10_0001, false),
            (0x40_0ff8, 16, true),
            (0x40_1ff8, 8, true),
            (0x40_2000, 8, false),
            (0x30_0000, 8, false),
            (0, 8, false),
            (0x10_0000, 0, false),
            (u64::MAX - 3, 8, false),
            (0x10_0000, u64::MAX, false),
        ] {
            assert_eq!(f.holds(base, bytes), held, "{base:x} {bytes:x}");
        }
        assert!(!Free::none().holds(0x10_0000, 8));
    }

    /// The largest blocks are the same as all blocks sorted, cut to
    /// the room there is, and what is lost is the rest.
    #[test]
    fn the_largest_blocks_are_the_largest_and_the_rest_is_counted() {
        let mut rng = Rng(77);
        for round in 0..300 {
            let mut map = Vec::new();
            for _ in 0..rng.below(12) + 1 {
                map.push(free(
                    0x10_0000 + rng.below(1 << 16) * 0x1000,
                    (rng.below(1 << 10) + 1) * 0x1000,
                ));
            }
            let f = Free::from_map(&map).unwrap();
            let mut all: Vec<Block> = f.blocks(30).collect();
            all.sort_by(|a, b| b.bits.cmp(&a.bits).then(a.base.cmp(&b.base)));
            for room in [0usize, 1, 2, 5, 16, 64, 4096] {
                let mut into = std::vec![Block { base: 0, bits: 0 }; room];
                let (count, lost) = f.largest_blocks(30, &mut into);
                let want = &all[..room.min(all.len())];
                assert_eq!(&into[..count], want, "round {round} room {room}");
                let kept: u64 = want.iter().map(|b| 1u64 << b.bits).sum();
                assert_eq!(lost, f.bytes() - kept);
                if room >= all.len() {
                    assert_eq!(lost, 0);
                }
            }
        }
    }
}
