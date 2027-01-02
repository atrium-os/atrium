//! The window the firmware's tables are read through where the
//! firmware keeps them outside what its map calls memory (hardware
//! layer design §5b, the review of fdf4732).
//!
//! A page is let in if the firmware's map calls it reserved and
//! nothing else, and the processor's and the board's fixed registers
//! are not there ([`paging::window_takes`]). It is mapped to be read
//! and nothing more, uncached. Registers that a table names are let in
//! by no later read ([`Window::never`]). When the tables have been read the boot takes
//! the whole window out again and compares what was read through it
//! with every range of registers the tables themselves name: a table
//! that lay in one stops the boot.

use columen_hal::memory::{Free, PAGE};
use columen_hal::ram::Words;
use columen_hal::x86_64::paging::{self, Pages};

/// The pages set aside for the window's own tables: three for the
/// first page read and one or two more wherever a table lies far from
/// the last.
pub const TABLES: u64 = 8;
/// The most pages read through the window: 4 MiB of tables.
pub const MOST_PAGES: u64 = 1024;
/// The most ranges of pages that do not touch.
pub const MOST_RANGES: usize = 16;

/// What has been let into the window so far.
pub struct Window<'a, W> {
    words: W,
    mapped: &'a Free,
    reserved: Free,
    root: u64,
    /// The pages for its tables, once any was needed: where they
    /// begin, and the next that is unused.
    tables: Option<(u64, u64)>,
    ranges: [(u64, u64); MOST_RANGES],
    count: usize,
    pages: u64,
}

/// The window's tables, built in its own pages.
struct Building<'w, 'a, W>(&'w mut Window<'a, W>);

impl<W: Words> Pages for Building<'_, '_, W> {
    fn page(&mut self) -> Option<u64> {
        let (base, next) = self.0.tables?;
        let end = base.checked_add(TABLES.checked_mul(PAGE)?)?;
        let after = next.checked_add(PAGE)?;
        if after > end {
            return None;
        }
        // Free memory holds whatever the firmware left there.
        for i in 0..PAGE / 8 {
            self.store(next.checked_add(i.checked_mul(8)?)?, 0)?;
        }
        self.0.tables = Some((base, after));
        Some(next)
    }
    fn load(&self, at: u64) -> Option<u64> {
        (at.is_multiple_of(8) && self.0.mapped.holds(at, 8)).then(|| self.0.words.load(at))
    }
    fn store(&mut self, at: u64, word: u64) -> Option<()> {
        (at.is_multiple_of(8) && self.0.mapped.holds(at, 8)).then(|| self.0.words.store(at, word))
    }
}

impl<'a, W: Words> Window<'a, W> {
    /// A window with nothing in it, in the top table at `root`.
    /// `reserved` is what the firmware's map calls reserved and
    /// nothing else ([`Free::reserved`]).
    pub const fn new(words: W, mapped: &'a Free, reserved: Free, root: u64) -> Window<'a, W> {
        Window {
            words,
            mapped,
            reserved,
            root,
            tables: None,
            ranges: [(0, 0); MOST_RANGES],
            count: 0,
            pages: 0,
        }
    }

    /// From now on let nothing in that lies in `bytes` from `base`
    /// on: registers a table already read has named. `false` if
    /// something let in before lies there, or the note of it cannot
    /// be kept; the boot stops then.
    pub fn never(&mut self, base: u64, bytes: u64) -> bool {
        if self.touches(base, bytes) {
            return false;
        }
        if self.reserved.keep_out(base, bytes).is_err() {
            // Without the note nothing more is let in at all.
            self.reserved = Free::none();
            return false;
        }
        true
    }

    /// Whether the page is in the window already.
    fn has(&self, page: u64) -> bool {
        self.opened()
            .any(|(start, end)| start <= page && page < end)
    }

    /// Let one page in and map it, taking the window's own pages out
    /// of `free` the first time. `false`, and nothing mapped, for a
    /// page that may not be read so or for which there is no room.
    pub fn open(&mut self, free: &mut Free, page: u64) -> bool {
        if self.has(page) {
            return true;
        }
        if !paging::window_takes(page)
            || !self.reserved.holds(page, PAGE)
            || self.pages >= MOST_PAGES
        {
            return false;
        }
        // Room for the note of it first, so that nothing is mapped
        // that is not written down.
        let end = page.saturating_add(PAGE);
        let joins = self
            .ranges
            .iter()
            .take(self.count)
            .position(|(_, e)| *e == page);
        if joins.is_none() && self.count >= MOST_RANGES {
            return false;
        }
        if self.tables.is_none() {
            let Some(base) = free.take(TABLES.saturating_mul(PAGE), PAGE) else {
                return false;
            };
            self.tables = Some((base, base));
        }
        let root = self.root;
        if paging::map_window(&mut Building(self), root, page).is_err() {
            return false;
        }
        match joins.and_then(|i| self.ranges.get_mut(i)) {
            Some(range) => range.1 = end,
            None => {
                if let Some(place) = self.ranges.get_mut(self.count) {
                    *place = (page, end);
                }
                self.count = self.count.saturating_add(1);
            }
        }
        self.pages = self.pages.saturating_add(1);
        true
    }

    /// Every range of pages let in, from its first byte to after its
    /// last.
    pub fn opened(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.ranges.iter().take(self.count).copied()
    }

    /// How many pages were let in.
    pub const fn pages(&self) -> u64 {
        self.pages
    }

    /// Where the pages of the window's tables are, if any were taken:
    /// [`TABLES`] of them, the kernel's from then on.
    pub fn tables(&self) -> Option<u64> {
        self.tables.map(|(base, _)| base)
    }

    /// Whether anything let in lies in `bytes` from `base` on.
    pub fn touches(&self, base: u64, bytes: u64) -> bool {
        let end = base.saturating_add(bytes);
        self.opened().any(|(s, e)| s < end && base < e)
    }

    /// Take the window out of the top table. The caller loads the
    /// table again.
    pub fn close(&mut self) -> bool {
        let root = self.root;
        paging::drop_window(&mut Building(self), root).is_ok()
    }
}
