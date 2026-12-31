//! The IOMMUs at boot (hardware layer design §5e, H5-1): on the boot
//! core, before any other processor is started and before the first
//! cell is built, every unit the firmware names is switched on with
//! every device blocked, or the boot stops.
//!
//! The order is the point, and is what the tests of this file's one
//! function hold:
//!
//! 1. no function may start a transfer (the loader took that from
//!    each; here it is looked at, and nothing is written);
//! 2. a unit the firmware left on is switched off, each of them,
//!    before any is given a table: only now, when no function can
//!    use the time it is off;
//! 3. each unit gets its table with every entry blocked, its
//!    registers, and is read back; the first command of all is a
//!    wait, with a bound;
//! 4. every function that is there is behind a unit, and no unit is
//!    there that the firmware's table left out;
//! 5. the functions are put into groups, which switches on what
//!    keeps them apart where a port can.

use columen_hal::acpi::{self, ConfigSpaces, Iommus, MAX_IOMMUS};
use columen_hal::devices::{Raw, Reach};
use columen_hal::pci;
use columen_hal::ram::Words;
use columen_hal::x86_64::amdvi;
use columen_hal::x86_64::iommu::{self, Io, Unit};
use columen_hal::x86_64::paging::PAGE;
use columen_hal::x86_64::UNITS_VECTOR;

/// The memory one unit is given: its device table, a page of
/// commands, and a page for the word it answers in.
pub const UNIT_MEMORY: u64 = amdvi::TABLE_BYTES + 3 * PAGE;

/// How often each unit's log is looked at while the kernel boots:
/// enough to read a full log to its end.
const BOOT_LOOKS: u32 = 16;

/// Where in the page of a unit's answer word what its log said is
/// counted ([`iommu::Seen`]).
const SEEN: u64 = 0x100;

/// The memory for what is kept of the functions behind the units: a
/// word for each number a unit may know one by.
pub const FUNCTION_MEMORY: u64 = 2 * PAGE;
/// The most such words.
pub const MOST_KEPT: u32 = 1024;

/// The memory for what is read again of each group's path when a
/// device of it is attached: two words for each read, and room for
/// the most reads of the most groups.
pub const WATCH_MEMORY: u64 = 16 * MOST_WATCHES;
/// The most such reads.
pub const MOST_WATCHES: u64 = 256 * 128;
const _: () = assert!(pci::MOST_FUNCTIONS == 256 && pci::MOST_WATCHED == 128);
const _: () = assert!(WATCH_MEMORY.is_multiple_of(PAGE));

/// The memory for the groups' interrupt tables: one for each group
/// that can be given out, one after the other.
pub const INTERRUPT_MEMORY: u64 = 256 * amdvi::INTERRUPT_TABLE_BYTES;
const _: () = assert!(INTERRUPT_MEMORY == 16 * PAGE && pci::MOST_FUNCTIONS == 256);

/// The memory for what the logs say of the groups, after their
/// interrupt tables ([`iommu::Noted`]).
pub const NOTED_MEMORY: u64 = iommu::Noted::BYTES;
const _: () = assert!(NOTED_MEMORY.is_multiple_of(PAGE) && INTERRUPT_MEMORY == iommu::NOTED);

/// Where something is kept for the machine that runs, and how many
/// of it.
pub type Kept = (u64, u32);
const _: () = assert!(FUNCTION_MEMORY / 8 == 1024 && MOST_KEPT == 1024);

/// How often the answer to the first wait is looked for. A unit
/// answers within microseconds; this is a tenth of a second or more.
pub const WAIT_LOOKS: u32 = 1 << 22;

/// Why the machine's IOMMUs cannot be used. Each stops the boot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Why {
    /// The firmware names units and no configuration space: nothing
    /// can be said of the functions behind them.
    NoConfigSpace,
    /// This function may still start transfers: its segment and
    /// number.
    Loud(u16, u16),
    /// The unit with its registers here refused.
    Unit(u64, iommu::Refused),
    /// A function no unit stands before, or a unit the firmware's
    /// table left out.
    Coverage(acpi::Error),
    /// The kernel tried this many writes there is no way for: a
    /// fault of its own.
    Writes(u32),
    /// More numbers of functions than there is room to keep.
    Functions,
}

/// What was started.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Started {
    units: [Unit; MAX_IOMMUS],
    count: usize,
    /// How many of them the firmware had left on.
    pub were_on: u32,
    /// The first unit the firmware left with events it had not read:
    /// its registers, where the reader was and where the unit wrote
    /// next. They went with the unit's switching off.
    pub unread: Option<(u64, u64, u64)>,
    /// How many events the units logged while they were started.
    pub events: u32,
    /// How many of the units cannot interrupt for their logs: their
    /// own function is in no configuration space there is a way to, or
    /// does not take its message. What such a unit refuses is found
    /// when something else is asked of it, or by the question of the
    /// group's holder; nobody is signalled for it before.
    pub silent: u32,
    /// The most looks any unit's first answer took.
    pub looks: u32,
    /// Functions that are there, the units' own not counted.
    pub functions: u32,
    /// How many groups they are in.
    pub groups: usize,
    /// How many of the groups are given out: their numbers are the
    /// ones below this, each a group's.
    pub places: u16,
    /// How many functions are in groups that are not given out: the
    /// firmware asks for memory mapped as it is for one of theirs,
    /// or the group's path cannot be read again when a device of it
    /// is attached.
    pub withheld: u32,
    /// Where the functions are kept for the machine that runs
    /// ([`iommu::Function::word`]), and how many words.
    pub kept: (u64, u32),
    /// Where what is read again of each group's path is kept
    /// ([`pci::Watch::words`]), and how many.
    pub watched: (u64, u32),
    /// Where the given groups' interrupt tables are
    /// ([`iommu::interrupt_table`]): every function of a given group
    /// has its interrupts looked up in its group's, which refuses
    /// all of them until a handler is bound.
    pub interrupts: u64,
}

/// What a core's machine is made with ([`columen_hal::x86_64::Setup`]):
/// the units and where the functions are kept. With no IOMMU started,
/// none of either. Nothing is copied: a core that arrives has little
/// stack.
#[must_use]
pub fn driven(
    started: Option<&Started>,
) -> (
    &[Unit],
    Option<Kept>,
    Option<Kept>,
    Option<core::num::NonZeroU64>,
) {
    match started {
        Some(started) => (
            started.units.get(..started.count).unwrap_or(&[]),
            Some(started.kept),
            Some(started.watched),
            core::num::NonZeroU64::new(started.interrupts),
        ),
        None => (&[], None, None, None),
    }
}

impl Started {
    /// The units, as the machine drives them from now on.
    pub fn units(&self) -> impl Iterator<Item = Unit> + '_ {
        self.units.iter().take(self.count).copied()
    }
}

/// Memory by word and the registers by their one way, as a unit is
/// driven through both.
struct Both<'a, W, R>(&'a mut W, &'a mut Reach<R>);

impl<W: Words, R: Raw> Io for Both<'_, W, R> {
    fn load(&self, at: u64) -> u64 {
        self.0.load(at)
    }
    fn store(&mut self, at: u64, word: u64) {
        self.0.store(at, word);
    }
    fn register(&self, unit: u64, offset: u64) -> Option<u64> {
        self.1.register(unit, offset)
    }
    fn set_register(&mut self, unit: u64, offset: u64, word: u64) -> bool {
        self.1.set_register(unit, offset, word)
    }
}

/// Start every unit of `iommus`. `memory` is [`UNIT_MEMORY`] bytes
/// for each of them and then [`FUNCTION_MEMORY`], [`WATCH_MEMORY`]
/// [`INTERRUPT_MEMORY`] and [`NOTED_MEMORY`], in whole pages nobody
/// else has or will have, reached through `words`. `boot` is the
/// number of the boot core's interrupt controller, where the units
/// send their own interrupts, and `every` how often one may for long
/// ([`Unit::every`]).
///
/// # Errors
/// [`Why`]. Whatever was switched on by then stays on, with every
/// device blocked: the caller stops the machine.
pub fn start<W: Words, R: Raw>(
    words: &mut W,
    reach: &mut Reach<R>,
    spaces: Option<&ConfigSpaces>,
    iommus: &Iommus,
    memory: u64,
    boot: u32,
    every: u64,
) -> Result<Started, Why> {
    let spaces = spaces.ok_or(Why::NoConfigSpace)?;
    // 1. Looked at before any unit is touched: from the moment a
    // unit that was on goes off until it is on again, this is all
    // that holds a device back.
    let functions =
        pci::all_quiet(reach, spaces, iommus).map_err(|(segment, n)| Why::Loud(segment, n))?;
    let mut io = Both(words, reach);
    // 2.
    let mut were_on = 0u32;
    let mut unread = None;
    for unit in iommus.units() {
        let left = iommu::left_unread(&io, unit.base).map_err(|e| Why::Unit(unit.base, e))?;
        unread = unread.or(left.map(|(head, tail)| (unit.base, head, tail)));
        if iommu::off(&mut io, unit.base).map_err(|e| Why::Unit(unit.base, e))? {
            were_on = were_on.saturating_add(1);
        }
    }
    // 3.
    let mut units = [Unit {
        registers: 0,
        table: 0,
        commands: 0,
        answer: 0,
        events: 0,
        seen: 0,
        silent: false,
        every: 0,
    }; MAX_IOMMUS];
    let mut count = 0usize;
    let mut looks = 0u32;
    let mut silent = 0u32;
    let mut at = memory;
    for (found, place) in iommus.units().iter().zip(units.iter_mut()) {
        let refused = |e| Why::Unit(found.base, e);
        let commands = at.wrapping_add(amdvi::TABLE_BYTES);
        let mut unit = Unit {
            registers: found.base,
            table: at,
            commands,
            answer: commands.wrapping_add(PAGE),
            events: commands.wrapping_add(2 * PAGE),
            seen: commands.wrapping_add(PAGE).wrapping_add(SEEN),
            silent: false,
            every,
        };
        // Where it says that it wrote to its log: before it can.
        let to = u8::try_from(boot).ok().filter(|to| *to != u8::MAX);
        if !to.is_some_and(|to| io.1.set_message(unit.registers, to, UNITS_VECTOR)) {
            unit.silent = true;
            silent = silent.saturating_add(1);
        }
        iommu::start(&mut io, &unit).map_err(refused)?;
        // Nothing it read of the firmware's tables is to be used.
        iommu::forget_all(&mut io, &unit).map_err(refused)?;
        // A unit that does not answer this would hang every later
        // wait.
        looks = looks.max(iommu::wait(&mut io, &unit, 1, WAIT_LOOKS).map_err(refused)?);
        // The answer word begins at nought again: the numbers of
        // waits are the kernel's from here on, and it has asked for
        // none.
        io.store(unit.answer, 0);
        *place = unit;
        count = count.saturating_add(1);
        at = at.wrapping_add(UNIT_MEMORY);
    }
    // What the units logged while they were started: nothing is
    // expected, since no device may start a transfer yet. A fault of
    // a unit's own stops the boot; anything else is counted and
    // said.
    let mut events = 0u32;
    for unit in units.iter().take(count) {
        for _ in 0..BOOT_LOOKS {
            match iommu::events(&mut io, unit, iommu::MOST_EVENTS, None, |_| {}) {
                Ok(0) => break,
                Ok(read) => events = events.saturating_add(read),
                Err(e) => return Err(Why::Unit(unit.registers, e)),
            }
        }
    }
    // 4.
    acpi::every_function_is_behind_an_iommu(&*io.1, spaces, iommus).map_err(Why::Coverage)?;
    // 5.
    let (groups, places, withheld, kept, watched) = keep(&mut io, spaces, iommus, at)?;
    // 6. The interrupts of every function of a given group are
    // looked up from here on, in its group's table, which refuses
    // every one of them: the table first, then the word of the
    // function's entry that names it, then the unit is told and
    // waited for. A group that is not given out keeps the entry
    // every function begins with, which refuses without a table.
    let interrupts = watched.0.wrapping_add(WATCH_MEMORY);
    let words = u64::from(places).wrapping_mul(amdvi::INTERRUPT_TABLE_BYTES) / 8;
    for n in 0..words {
        io.store(interrupts.wrapping_add(n.wrapping_mul(8)), 0);
    }
    let noted = interrupts.wrapping_add(iommu::NOTED);
    for n in 0..NOTED_MEMORY / 8 {
        io.store(noted.wrapping_add(n.wrapping_mul(8)), 0);
    }
    for n in 0..u64::from(kept.1) {
        let word = io.load(kept.0.wrapping_add(n.wrapping_mul(8)));
        let function = iommu::Function::read(word).ok_or(Why::Functions)?;
        let unit = units
            .get(usize::from(function.unit))
            .filter(|_| usize::from(function.unit) < count)
            .ok_or(Why::Functions)?;
        let table = iommu::interrupt_table(interrupts, function.group).ok_or(Why::Functions)?;
        iommu::look_up_interrupts(&mut io, unit, function.id, table)
            .map_err(|e| Why::Unit(unit.registers, e))?;
    }
    for unit in units.iter().take(count) {
        let refused = |e| Why::Unit(unit.registers, e);
        looks = looks.max(iommu::wait(&mut io, unit, 1, WAIT_LOOKS).map_err(refused)?);
        io.store(unit.answer, 0);
    }
    match io.1.refused() {
        0 => Ok(Started {
            units,
            count,
            were_on,
            unread,
            events,
            silent,
            looks,
            functions,
            groups,
            places,
            withheld,
            kept,
            watched,
            interrupts,
        }),
        writes => Err(Why::Writes(writes)),
    }
}

/// Put the functions into groups and keep, at `at`, what the machine
/// that runs needs of them: for each function, and each number it
/// also speaks under, the entry to write in the table of every unit
/// of its segment. A unit a function is not behind never looks at
/// that entry. Returns how many groups, how many of them are given
/// out, how many functions are in the others, and where the words
/// are and how many.
///
/// A function of its own, so that the list of all functions is on
/// the stack only while it is made.
#[inline(never)]
fn keep<W: Words, R: Raw>(
    io: &mut Both<'_, W, R>,
    spaces: &ConfigSpaces,
    iommus: &Iommus,
    at: u64,
) -> Result<(usize, u16, u32, Kept, Kept), Why> {
    let found = pci::groups(io.1, spaces, iommus);
    let places = found.given;
    let mut kept = 0u32;
    let mut put = |io: &mut Both<'_, W, R>, function: iommu::Function| {
        if kept >= MOST_KEPT {
            return Err(Why::Functions);
        }
        io.store(
            at.wrapping_add(u64::from(kept).wrapping_mul(8)),
            function.word(),
        );
        kept = kept.saturating_add(1);
        Ok(())
    };
    for member in found.members() {
        // A group that is not given out has no entry but the one
        // every function begins with, which blocks.
        let Some(group) = member.given else {
            continue;
        };
        for (unit, described) in (0u8..).zip(iommus.units()) {
            if described.segment != member.segment {
                continue;
            }
            let function = iommu::Function {
                unit,
                id: member.number,
                group,
            };
            put(io, function)?;
            for alias in iommus.aliases() {
                let of = alias.of;
                if of.segment == member.segment
                    && (of.first..=of.last).contains(&member.number)
                    && alias.alias != member.number
                {
                    put(
                        io,
                        iommu::Function {
                            id: alias.alias,
                            ..function
                        },
                    )?;
                }
            }
        }
    }
    // What is read again of each given group's path, after the
    // functions' words.
    let watches_at = at.wrapping_add(FUNCTION_MEMORY);
    let mut watched = 0u32;
    let mut lost = false;
    let (words, registers) = (&mut *io.0, &mut *io.1);
    pci::watches(registers, spaces, iommus, &found, |watch| {
        let given = found
            .members()
            .get(usize::from(watch.group))
            .and_then(|first| first.given);
        let Some(group) = given else {
            return;
        };
        let kept = pci::Watch { group, ..watch }.words();
        match kept {
            Some([first, second]) if u64::from(watched) < MOST_WATCHES => {
                let place = watches_at.wrapping_add(u64::from(watched).wrapping_mul(16));
                words.store(place, first);
                words.store(place.wrapping_add(8), second);
                watched = watched.saturating_add(1);
            }
            _ => lost = true,
        }
    });
    if lost {
        return Err(Why::Functions);
    }
    Ok((
        found.groups(),
        places,
        found.withheld,
        (at, kept),
        (watches_at, watched),
    ))
}
