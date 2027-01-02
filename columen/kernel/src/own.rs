//! What the kernel makes for itself once it runs: the stacks of each
//! core with unmapped pages between them, and the processor's tables
//! (hardware layer design §5b, H3-1 and H3-2).
//!
//! All of it is in memory taken before the kernel proper is given
//! any, so nothing the kernel proper does can write a stack or a
//! table.

use crate::x86_64::Platform;
use columen_hal::memory::{Free, PAGE};
use columen_hal::ram::Words;
use columen_hal::x86_64::descriptors::{self, GDT_WORDS, TSS_WORDS};
use columen_hal::x86_64::paging::{self, Stacks, DIRECT, INTERRUPT_TABLE, STACK_PAGES};

pub use columen_hal::x86_64::syscall::TASK_AT;

/// The pages a test image gets for its own use.
pub const SPARE_PAGES: u64 = 8;

/// What was made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Own {
    /// The boot core's stacks.
    pub stacks: Stacks,
    /// Pages mapped in the kernel's own region.
    pub pages: u64,
    /// Pages of either size mapped in the device region.
    pub devices: u64,
    /// Where the boot core's segment table is, as the processor is
    /// told.
    pub segments: u64,
}

/// The memory the making needs, in the order [`make`] takes it.
#[derive(Clone, Copy, Debug)]
pub struct Room {
    /// Pages for tables: [`paging::own_tables`] of them, and
    /// [`paging::device_tables`] for the ranges [`make`] is given.
    pub tables: u64,
    /// The stacks' memory: [`STACK_PAGES`] pages for each core.
    pub stacks: u64,
    /// One page of tables for each core.
    pub segments: u64,
    /// The interrupt table's page.
    pub interrupts: u64,
    /// The page of the word a core claims to stop the machine.
    pub stopping: u64,
    /// The page of the state extended registers start in.
    pub first_state: u64,
    /// [`SPARE_PAGES`] pages for a test image's own use, if it
    /// asked for them.
    pub spare: Option<u64>,
    /// The pages for what all cores share, if the image asked for
    /// any, else 0.
    pub shared: u64,
    /// The pages for each core's own state, if the image asked for
    /// any, else 0.
    pub locals: u64,
}

/// Write the state a thread's floating-point and vector registers
/// start in into the page at `page`: all zero but the words the
/// hardware layer names. `None` if the page cannot be reached.
pub fn first_state<P: Platform>(
    p: &P,
    mapped: &Free,
    page: u64,
    state: &columen_hal::x86_64::extended::State,
) -> Option<()> {
    use paging::Pages;
    let mut b = Building {
        words: p.words(),
        mapped,
        next: 0,
        end: 0,
    };
    b.zero(page)?;
    for (at, word) in state.first() {
        b.store(page.checked_add(at)?, word)?;
    }
    Some(())
}

/// Tables built in pages that were set aside for them.
struct Building<'a, W> {
    words: W,
    mapped: &'a Free,
    next: u64,
    end: u64,
}

impl<W: Words> Building<'_, W> {
    fn zero(&mut self, page: u64) -> Option<()> {
        (0..PAGE / 8).try_for_each(|i| {
            let at = page.checked_add(i.checked_mul(8)?)?;
            paging::Pages::store(self, at, 0)
        })
    }
}

impl<W: Words> paging::Pages for Building<'_, W> {
    fn page(&mut self) -> Option<u64> {
        let page = self.next;
        let after = page.checked_add(PAGE)?;
        if after > self.end {
            return None;
        }
        self.next = after;
        // Free memory holds whatever the firmware left there.
        self.zero(page)?;
        Some(page)
    }
    fn load(&self, at: u64) -> Option<u64> {
        (at.is_multiple_of(8) && self.mapped.holds(at, 8)).then(|| self.words.load(at))
    }
    fn store(&mut self, at: u64, word: u64) -> Option<()> {
        (at.is_multiple_of(8) && self.mapped.holds(at, 8)).then(|| self.words.store(at, word))
    }
}

/// Make the table a starting processor loads
/// ([`paging::start_table`]) in the four pages at `tables`. `None`
/// when a page could not be reached or an address is not one the
/// table can be made for.
pub fn start_table<P: Platform>(
    p: &P,
    mapped: &Free,
    root: u64,
    tables: u64,
    page: u64,
) -> Option<u64> {
    let mut b = Building {
        words: p.words(),
        mapped,
        next: 0,
        end: 0,
    };
    paging::start_table(&mut b, root, tables, page).ok()
}

/// Map every core's stacks, write every core's segment table and
/// task state segment and the one interrupt table, and map that
/// read-only. Nothing is loaded here. `cores` is how many there are
/// and which of them boots: what is said of the boot core in [`Own`]
/// is that one's.
///
/// `None` when a page could not be reached or the tables' pages did
/// not suffice: the caller stops.
pub fn make<P: Platform>(
    p: &P,
    mapped: &Free,
    root: u64,
    (cores, boots): (u64, u64),
    room: Room,
    reached: &[(u64, u64)],
) -> Option<Own> {
    use paging::Pages;
    let tables = paging::own_tables(cores)
        .checked_add(paging::device_tables(u64::try_from(reached.len()).ok()?))?;
    let mut b = Building {
        words: p.words(),
        mapped,
        next: room.tables,
        end: room.tables.checked_add(tables.checked_mul(PAGE)?)?,
    };
    let mut pages = 0u64;
    let mut first = None;
    for core in 0..cores {
        let stacks = Stacks::of(core)?;
        let memory = room
            .stacks
            .checked_add(core.checked_mul(STACK_PAGES)?.checked_mul(PAGE)?)?;
        for (n, virt) in stacks.pages().enumerate() {
            let phys = memory.checked_add(u64::try_from(n).ok()?.checked_mul(PAGE)?)?;
            // The call stack's pages come first. Each word says
            // "never used" until it is.
            if u64::try_from(n).ok()? < paging::CALL_PAGES {
                for i in 0..PAGE / 8 {
                    b.store(phys.checked_add(i.checked_mul(8)?)?, paging::STACK_FILL)?;
                }
            }
            paging::map_own(&mut b, root, virt, phys, true).ok()?;
            pages = pages.checked_add(1)?;
        }
        // The core's own tables, reached by the processor through
        // the direct map: it writes them (the busy flag of the task
        // segment), so they cannot be read-only.
        let page = room.segments.checked_add(core.checked_mul(PAGE)?)?;
        b.zero(page)?;
        let task = page.checked_add(TASK_AT)?;
        let [nmi, double, check, debug] = stacks.own;
        let mut own = [0u64; 7];
        for (number, top) in [
            (descriptors::stack::NMI, nmi),
            (descriptors::stack::DOUBLE_FAULT, double),
            (descriptors::stack::MACHINE_CHECK, check),
            (descriptors::stack::DEBUG, debug),
        ] {
            *own.get_mut(usize::from(number).checked_sub(1)?)? = top;
        }
        let segments: [u64; GDT_WORDS] = descriptors::gdt(DIRECT.checked_add(task)?);
        let state: [u64; TSS_WORDS] = descriptors::tss(stacks.enter(), own);
        for (at, words) in [(page, segments.as_slice()), (task, state.as_slice())] {
            for (i, word) in words.iter().enumerate() {
                let i = u64::try_from(i).ok()?;
                b.store(at.checked_add(i.checked_mul(8)?)?, *word)?;
            }
        }
        if core == boots {
            first = Some((stacks, DIRECT.checked_add(page)?));
        }
    }
    b.zero(room.interrupts)?;
    for vector in 0..=u8::MAX {
        let at = room
            .interrupts
            .checked_add(u64::from(vector).checked_mul(16)?)?;
        let [low, high] = descriptors::gate(vector, p.entry(vector));
        b.store(at, low)?;
        b.store(at.checked_add(8)?, high)?;
    }
    paging::map_own(&mut b, root, INTERRUPT_TABLE, room.interrupts, false).ok()?;
    pages = pages.checked_add(1)?;
    // The page of the stop's word, all zeros: nothing stops and no
    // core runs.
    b.zero(room.stopping)?;
    paging::map_own(&mut b, root, paging::STOPPING, room.stopping, true).ok()?;
    pages = pages.checked_add(1)?;
    // The device region, in the same step: every top table made
    // later is a copy of this one as it is when the kernel proper
    // begins, and none is brought up to date after that.
    let mut devices = 0u64;
    for (base, bytes) in reached {
        devices = devices.checked_add(paging::map_devices(&mut b, root, *base, *bytes).ok()?)?;
    }
    let (stacks, segments) = first?;
    Some(Own {
        stacks,
        pages,
        devices,
        segments,
    })
}
