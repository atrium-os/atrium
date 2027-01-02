//! The device manager, the part that decides (design:
//! `docs/spec/columen-devices.md`): which devices there are, and which
//! instance has which.
//!
//! The kernel's word for what one driver can have is the **group**, all
//! functions that the IOMMU can't tell apart. A group is one instance's or
//! nobody's, and a group with a function in it that can't be made out is
//! nobody's for good.
//!
//! Which device an instance is to have, the supervisor says. The instance
//! itself names none: it asks for its own.
#![no_std]

pub mod calls;
pub mod client;
pub mod contents;
pub mod cut;
pub mod groups;
pub mod pci;
pub mod reach;
#[cfg(test)]
mod tests;
pub mod writes;

use calls::{CLAIM, CONFIG, DONE, INTERRUPT, MAY_CLAIM, REFUSED, REGISTERS, STRAYS};
use columen_abi::boot::{Config, Device, Function, Group, Identity};
use columen_rt::badge::{InstanceBadge, ENTRY_BITS};
use columen_supervisor::devices::{
    place_of, ABSENT, EXPECT, HAD_IT, INTERRUPTS, LATER, LEAVE, PCI, PCI_AT, REACHES, STOPS_IT,
    SUPERVISOR,
};
use contents::MOST_FUNCTIONS;
use cut::{cuts, Cut};
use pci::{Bad, Interrupts};
use writes::{wanted, At, Bases};

/// The most entries of the supervisor's plan.
pub const ENTRIES: usize = 1 << ENTRY_BITS;

/// The configuration space of the machine's functions.
pub trait Space {
    /// The four bytes at `at`, a multiple of four below [`pci::SPACE`], of
    /// a function: nothing if it has none that can be read.
    fn word(&self, segment: u16, number: u16, at: u16) -> Option<u32>;
    /// Write four bytes there. Only [`writes`] calls this.
    fn write(&mut self, segment: u16, number: u16, at: u16, word: u32) -> Option<()>;
    /// Write the two bytes of the command. Only [`writes`] calls this.
    fn write_command(&mut self, segment: u16, number: u16, command: u16) -> Option<()>;
}

/// The ranges of registers, of which the manager makes frames.
pub trait Ranges {
    /// Make the next frame of `2^bits` bytes out of the range that is in
    /// this slot of the box and so large, as a power of two, and say where
    /// it is. It stays for good.
    fn make(&mut self, range: (u32, u8), bits: u8) -> Option<u32>;
    /// Take back every copy of this frame, and whatever maps it. Nothing
    /// if some may be left.
    fn take_back(&mut self, frame: u32) -> Option<()>;
}

/// The objects of the kernel's that a group's interrupts need, and the one
/// table among a device's registers that the manager writes itself.
pub trait Bells {
    /// The handler of entry `n` of the group's table: where it is. Asked
    /// for again, the same.
    fn handler(&mut self, group: u16, n: u8) -> Option<u32>;
    /// Nothing of the group arrives any more, and nothing is left of what
    /// was made for it. Nothing if that is not sure.
    fn silence(&mut self, group: u16) -> Option<()>;
    /// The domain of the group: where it is. From now on its devices reach
    /// memory through it, and what they are refused is counted. Asked for
    /// again, the same.
    fn domain(&mut self, group: u16) -> Option<u32>;
    /// What the group was refused since this was last asked. Nothing if it
    /// has no domain.
    fn strays(&mut self, group: u16) -> Option<Strays>;
    /// Write four bytes of a frame of registers that no driver gets, and
    /// see that they arrive.
    fn store(&mut self, frame: u32, at: u32, word: u32) -> Option<()>;
}

/// What a group was refused.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Strays {
    /// How many times at least.
    pub count: u64,
    /// The last address, as the device has it.
    pub address: u64,
    /// [`calls::WROTE`] and what else there is to say of it.
    pub how: u64,
}

/// The most interrupts of a function that are ever used: as many as a plan
/// can allow one driver.
pub const MOST_MESSAGES: u16 = 16;
const _: () = assert!(MOST_MESSAGES == 16 && columen_supervisor::plan::MOST_OF_ONE == 16);
/// The bytes of an entry of a table for interrupts: the address, the word
/// and whether it is masked.
const ENTRY: u32 = 16;
/// How many pages the largest table, of 2048, can touch.
const TABLE_PAGES: usize = 9;

/// The most pieces of registers a function can have.
pub const MOST_PIECES: usize = 32;
/// And all functions that drivers are given.
pub const ALL_PIECES: usize = 256;

/// How long a function has after its reset before anything is asked of
/// it, and how long to be back, in thousandths of a second.
pub const RESET_MILLIS: u64 = 100;
/// See [`RESET_MILLIS`].
pub const BACK_MILLIS: u64 = 1000;

/// How far a function is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    /// Whatever the one before did with it may go on.
    Used,
    /// It is being reset for this entry: nothing is asked of it before the
    /// first time, and at the second it is given up.
    Resets(usize, u64, u64),
    /// It is as it was when the machine began, and off.
    Quiet,
}

/// A range of a function's registers: where, how large as a power of two,
/// and the slot in the box it is in.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Range {
    base: u64,
    bits: u8,
    slot: u32,
}

/// A piece of a function's registers, which can be handed on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Piece {
    range: u8,
    cut: Cut,
    frame: u32,
}

impl Piece {
    /// Room for one.
    pub const NONE: Piece = Piece {
        range: 0,
        cut: Cut {
            from: 0,
            bits: 0,
            free: false,
        },
        frame: 0,
    };
}

/// A function of the machine's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Found {
    at: At,
    group: u16,
    /// How its group sends interrupts, if it does.
    by: Option<Group>,
    /// What it says it is, or why nobody can have it.
    says: Result<pci::Function, Bad>,
    /// Its base addresses, as they are to be.
    bases: Bases,
    /// Its ranges of registers that can be given.
    ranges: [Option<Range>; 6],
    /// Its pieces among all, once they were made: from which, and how
    /// many.
    pieces: Option<(usize, usize)>,
    state: State,
    /// Of the table for its interrupts, as far as it is used, each page's
    /// place in its range and its frame.
    table: [Option<(u64, u32)>; TABLE_PAGES],
    /// Whether it sends messages.
    sends: bool,
    /// Whether it had a driver since the machine began, as far as is
    /// known.
    used: bool,
}

impl Found {
    /// Room for one.
    pub const NONE: Found = Found {
        at: At {
            segment: 0,
            number: 0,
        },
        group: 0,
        by: None,
        says: Err(Bad::Nobody),
        bases: [0; 6],
        ranges: [None; 6],
        pieces: None,
        state: State::Used,
        table: [None; TABLE_PAGES],
        sends: false,
        used: true,
    };

    /// As the supervisor is told it.
    fn place(&self) -> u64 {
        place_of(self.at.segment, self.at.number)
    }
}

/// An instance that is to have a device.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Holds {
    /// Its number.
    number: u64,
    /// Where its device is among the functions.
    function: usize,
    /// How many interrupts it may have.
    most: u16,
    /// Whether its device may reach memory.
    reaches: bool,
}

/// What is said to the manager.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Request {
    /// The badge it came with.
    pub badge: u64,
    /// Its label.
    pub label: u16,
    /// How many words it has.
    pub count: u8,
    /// Its first ones.
    pub words: [u64; 6],
}

/// What the manager answers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Answer {
    /// Its label.
    pub label: u16,
    words: [u64; 5],
    count: usize,
    /// The slot of what goes with it, as a copy.
    pub brings: Option<u32>,
}

impl Answer {
    const fn of(label: u16) -> Answer {
        Answer {
            label,
            words: [0; 5],
            count: 0,
            brings: None,
        }
    }

    const fn strayed(strays: Strays) -> Answer {
        Answer {
            label: DONE,
            words: [strays.count, strays.address, strays.how, 0, 0],
            count: 3,
            brings: None,
        }
    }

    /// Its words.
    #[must_use]
    pub fn words(&self) -> &[u64] {
        self.words.get(..self.count).unwrap_or(&[])
    }
}

/// What there is on the machine.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Counts {
    /// How many functions.
    pub functions: u64,
    /// How many of them can't be made out.
    pub bad: u64,
    /// How many somebody could have.
    pub given: u64,
}

/// Where a manager keeps its rows.
#[derive(Debug)]
pub struct Rooms<'a> {
    /// Room for [`MOST_FUNCTIONS`].
    pub functions: &'a mut [Found],
    /// Room for [`ALL_PIECES`].
    pub pieces: &'a mut [Piece],
}

/// The device manager.
pub struct Manager<'a, M> {
    machine: M,
    /// How many ticks of its clock a second has.
    hz: u64,
    found: &'a mut [Found],
    pieces: &'a mut [Piece],
    /// How many of the pieces there are.
    made: usize,
    holds: [Option<Holds>; ENTRIES],
}

impl<'a, M: Space + Ranges + Bells> Manager<'a, M> {
    /// Whether every function that can be handed out says something. After
    /// a manager that ended in the middle of a reset one may be away for a
    /// moment still, and could not be made out: a new one waits for this
    /// before it looks, but not beyond [`BACK_MILLIS`].
    pub fn are_back(machine: &M, functions: impl Iterator<Item = Function>) -> bool {
        let mut all = functions.filter(|f| f.group.is_some());
        all.all(|f| {
            let at = At {
                segment: f.segment,
                number: f.number,
            };
            at.is_back(machine)
        })
    }

    /// Look at every function that the kernel names, and stop those that
    /// reach memory by themselves.
    ///
    /// With each comes how its group sends its interrupts, or nothing if it
    /// sends none.
    ///
    /// `first`: no manager was there before this one since the machine
    /// began.
    ///
    /// # Errors
    /// The machine, if there is no room for all of it, since nothing would
    /// be known of the rest; or if two functions are the same.
    pub fn over<D: Iterator<Item = Device>>(
        mut machine: M,
        (hz, first): (u64, bool),
        functions: impl Iterator<Item = (Function, Option<Group>)>,
        devices: impl Fn() -> D,
        rooms: Rooms<'a>,
    ) -> Result<Self, M> {
        let Rooms {
            functions: rows,
            pieces,
        } = rooms;
        let count = Self::look(&mut machine, first, functions, devices, rows);
        let Some(rows) = count.and_then(|count| rows.get_mut(..count)) else {
            return Err(machine);
        };
        // Which of several is by where they are.
        rows.sort_unstable_by_key(Found::place);
        Ok(Manager {
            machine,
            hz,
            found: rows,
            pieces,
            made: 0,
            holds: [None; ENTRIES],
        })
    }

    /// Fill the rows, and say how many there are.
    fn look<D: Iterator<Item = Device>>(
        machine: &mut M,
        first: bool,
        functions: impl Iterator<Item = (Function, Option<Group>)>,
        devices: impl Fn() -> D,
        rows: &mut [Found],
    ) -> Option<usize> {
        let mut count = 0usize;
        for (function, by) in functions {
            // One in no group is the kernel's own.
            let Some(group) = function.group else {
                continue;
            };
            let at = At {
                segment: function.segment,
                number: function.number,
            };
            if rows.get(..count)?.iter().any(|f| f.at == at) {
                return None;
            }
            let mut bases = at.bases(machine);
            let ranges = ranges(at, devices());
            let mut says = pci::read(|n| at.word(machine, n));
            if let Ok(function) = says {
                says = fits(&function, &ranges).map(|()| function);
            }
            if says.is_ok_and(|says| !says.bridge) {
                let place = |n: u8| {
                    let range = ranges.get(usize::from(n)).copied().flatten();
                    range.map(|range| range.base)
                };
                match wanted(&bases, place) {
                    // Nobody reset it before there was a manager.
                    Some(all) if all == bases || !first => bases = all,
                    _ => says = Err(Bad::Bases),
                }
            }
            if let Err(bad) = at.no_master(machine) {
                says = Err(bad);
            }
            *rows.get_mut(count)? = Found {
                at,
                group,
                by,
                says,
                bases,
                ranges,
                pieces: None,
                state: State::Used,
                table: [None; TABLE_PAGES],
                sends: false,
                used: !first,
            };
            count = count.saturating_add(1);
        }
        Some(count)
    }

    /// One with no devices.
    pub fn none(machine: M) -> Self {
        Manager {
            machine,
            hz: 0,
            found: &mut [],
            pieces: &mut [],
            made: 0,
            holds: [None; ENTRIES],
        }
    }

    /// What there is.
    #[must_use]
    pub fn counts(&self) -> Counts {
        let count = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
        let given = self.found.iter().filter(|f| self.can_be_given(f));
        Counts {
            functions: count(self.found.len()),
            bad: count(self.found.iter().filter(|f| f.says.is_err()).count()),
            given: count(given.count()),
        }
    }

    /// Whether anybody could have this one: it is no bridge, and every
    /// function of its group says what it is.
    fn can_be_given(&self, one: &Found) -> bool {
        let mut group = self.found.iter().filter(|f| f.group == one.group);
        one.says.is_ok_and(|says| !says.bridge) && group.all(|f| f.says.is_ok())
    }

    /// Do what is asked, at `now` by its clock.
    pub fn handle(&mut self, request: &Request, now: u64) -> Answer {
        let count = usize::from(request.count);
        let words = request.words.get(..count).unwrap_or(&[]);
        if request.badge == SUPERVISOR {
            return match (request.label, words) {
                (EXPECT, [number, kind, one, two, had]) => {
                    self.expect(*number, (*kind, *one, *two), *had, now)
                }
                (LEAVE, [number]) => self.leave(*number),
                _ => Answer::of(REFUSED),
            };
        }
        let badge = InstanceBadge::from_raw(request.badge);
        let held = self.holds.get(badge.entry()).copied().flatten();
        let held = held.filter(|h| h.number == badge.number() && badge.may(MAY_CLAIM));
        let Some(held) = held else {
            return Answer::of(REFUSED);
        };
        if let (INTERRUPT, [n]) = (request.label, words) {
            return self.interrupt(held, *n);
        }
        match (request.label, words) {
            (calls::TRANSFERS, []) => return self.transfers(held),
            (STRAYS, []) => return self.strays(held),
            _ => {}
        }
        let Some(it) = self.found.get(held.function) else {
            return Answer::of(REFUSED);
        };
        let done = match (request.label, words) {
            (CLAIM, []) => it.says.ok().map(|says| {
                let ranges = bits(&it.ranges);
                let interrupts = u64::from(says.interrupts.count());
                let (ids, class) = (says.ids.into(), says.class.into());
                ([ids, class, ranges, interrupts, it.place()], 5)
            }),
            (CONFIG, [at]) => self
                .config(it, *at)
                .map(|word| ([word.into(), 0, 0, 0, 0], 1)),
            (REGISTERS, [n]) => return self.registers(it, *n),
            _ => None,
        };
        done.map_or(Answer::of(REFUSED), |(words, count)| Answer {
            label: DONE,
            words,
            count,
            brings: None,
        })
    }

    fn config(&self, it: &Found, at: u64) -> Option<u32> {
        let at = u16::try_from(at).ok()?;
        let fits = at < pci::SPACE && at & 3 == 0;
        fits.then(|| self.machine.word(it.at.segment, it.at.number, at))?
    }

    /// The `n`th piece of its registers.
    fn registers(&self, it: &Found, n: u64) -> Answer {
        let of = |(from, count): (usize, usize)| {
            let n = usize::try_from(n).ok().filter(|n| *n < count)?;
            self.pieces.get(from.checked_add(n)?)
        };
        let Some(piece) = it.pieces.and_then(of) else {
            return Answer::of(REFUSED);
        };
        let Cut { from, bits, .. } = piece.cut;
        Answer {
            label: DONE,
            words: [piece.range.into(), from, bits.into(), 0, 0],
            count: 3,
            brings: Some(piece.frame),
        }
    }

    /// The `n`th interrupt of whoever holds this.
    fn interrupt(&mut self, held: Holds, n: u64) -> Answer {
        let refused = Answer::of(REFUSED);
        let Some(found) = self.found.get(held.function).copied() else {
            return refused;
        };
        let Ok(says) = found.says else {
            return refused;
        };
        let count = says.interrupts.sendable(found.by, held.most);
        let Some(n) = u8::try_from(n).ok().filter(|n| u16::from(*n) < count) else {
            return refused;
        };
        // What it is for is there before the device is told of it.
        let Some(handler) = self.machine.handler(found.group, n) else {
            return refused;
        };
        if let Err(bad) = self.tell(held.function, n, count) {
            self.is_bad(held.function, bad);
            return refused;
        }
        Answer {
            brings: Some(handler),
            ..Answer::of(DONE)
        }
    }

    /// The domain for whoever holds this.
    fn transfers(&mut self, held: Holds) -> Answer {
        let refused = Answer::of(REFUSED);
        let found = self.found.get(held.function).copied();
        let Some(found) = found.filter(|f| held.reaches && f.says.is_ok()) else {
            return refused;
        };
        // What stands before memory is there before it may go there.
        let Some(domain) = self.machine.domain(found.group) else {
            return refused;
        };
        if let Err(bad) = found.at.sends(&mut self.machine) {
            self.is_bad(held.function, bad);
            return refused;
        }
        Answer {
            brings: Some(domain),
            ..Answer::of(DONE)
        }
    }

    /// What the device of whoever holds this was refused.
    fn strays(&mut self, held: Holds) -> Answer {
        let group = self.found.get(held.function).map(|f| f.group);
        let strays = group.and_then(|group| self.machine.strays(group));
        strays.map_or(Answer::of(REFUSED), Answer::strayed)
    }

    /// Have a function send its interrupt `n`, of `count` that it may and
    /// can: [`Interrupts::usable`] never says more than its capability.
    fn tell(&mut self, function: usize, n: u8, count: u16) -> Result<(), Bad> {
        let found = self.found.get(function).copied().ok_or(Bad::Nobody)?;
        let at = found.at;
        let by = found.by.ok_or(Bad::Interrupts)?;
        match found.says?.interrupts {
            Interrupts::None => return Err(Bad::Interrupts),
            Interrupts::Message { .. } if found.sends => return Ok(()),
            Interrupts::Message { at: cap, wide, .. } => {
                let many = u32::from(count).checked_ilog2().ok_or(Bad::Interrupts)?;
                at.messages(&mut self.machine, (cap, wide), (by.address, by.first), many)?;
            }
            Interrupts::Table { at: cap, count, .. } => {
                if !found.sends {
                    // Whatever is in it is nobody's word.
                    at.table(&mut self.machine, cap, true)?;
                    for n in 0..count {
                        self.entry(&found, n, (12, 1))?;
                    }
                }
                let word = by.first.checked_add(n.into()).ok_or(Bad::Interrupts)?;
                let [a, b, c, d, e, f, g, h] = by.address.to_le_bytes();
                let (low, high) = ([a, b, c, d], [e, f, g, h]);
                let n = n.into();
                self.entry(&found, n, (12, 1))?;
                self.entry(&found, n, (0, u32::from_le_bytes(low)))?;
                self.entry(&found, n, (4, u32::from_le_bytes(high)))?;
                self.entry(&found, n, (8, word))?;
                self.entry(&found, n, (12, 0))?;
                at.table(&mut self.machine, cap, false)?;
            }
        }
        // A message is a write to memory.
        at.sends(&mut self.machine)?;
        if let Some(found) = self.found.get_mut(function) {
            found.sends = true;
        }
        Ok(())
    }

    /// Write a word of entry `n` of the table for its interrupts.
    fn entry(&mut self, found: &Found, n: u16, (at, word): (u32, u32)) -> Result<(), Bad> {
        let Interrupts::Table { table, .. } = found.says?.interrupts else {
            return Err(Bad::Interrupts);
        };
        let from = u32::from(n).saturating_mul(ENTRY).saturating_add(at);
        let from = u64::from(table.offset).saturating_add(from.into());
        let page = 1u64 << PAGE_BITS;
        let in_page = |(start, frame): &(u64, u32)| {
            let at = from.checked_sub(*start).filter(|at| *at < page)?;
            Some((*frame, u32::try_from(at).ok()?))
        };
        let mut pages = found.table.iter().flatten();
        let (frame, at) = pages.find_map(in_page).ok_or(Bad::Interrupts)?;
        let done = self.machine.store(frame, at, word);
        done.ok_or(Bad::Interrupts)
    }

    /// The function that is described so, if there is one that somebody
    /// can have.
    fn described(&self, (kind, one, two): (u64, u64, u64)) -> Option<usize> {
        let is = |f: &Found, ids: u64| f.says.is_ok_and(|says| u64::from(says.ids) == ids);
        let mut all = self.found.iter().enumerate();
        let (n, found) = match kind {
            PCI => {
                let nth = usize::try_from(two).ok()?;
                all.filter(|(_, f)| is(f, one)).nth(nth)?
            }
            // Whatever says that it is that, there and nowhere else.
            PCI_AT => all.find(|(_, f)| f.place() == two && is(f, one))?,
            // Of another kind of device this knows none.
            _ => return None,
        };
        self.can_be_given(found).then_some(n)
    }

    /// The instance `number` is to have the device that is described.
    /// `had`: [`HAD_IT`] and what else there is with it.
    fn expect(&mut self, number: u64, which: (u64, u64, u64), had: u64, now: u64) -> Answer {
        let Some(badge) = InstanceBadge::new(number, 0).filter(|_| number >> ENTRY_BITS != 0)
        else {
            return Answer::of(REFUSED);
        };
        let Some(function) = self.described(which) else {
            return Answer::of(ABSENT);
        };
        let Some(found) = self.found.get(function).copied() else {
            return Answer::of(ABSENT);
        };
        let done = Answer {
            label: DONE,
            words: [found.place(), 0, 0, 0, 0],
            count: 1,
            brings: None,
        };
        let most = u16::try_from(had >> INTERRUPTS & 0xff).unwrap_or(0);
        let reaches = had & REACHES != 0;
        let had = had & (HAD_IT | STOPS_IT);
        let wanted = Holds {
            number,
            function,
            most,
            reaches,
        };
        // The answer to the same before this may have been lost.
        if self.holds.contains(&Some(wanted)) {
            return done;
        }
        // The one before it was never said to be gone.
        if !matches!(self.holds.get(badge.entry()), Some(None)) {
            return Answer::of(REFUSED);
        }
        let group = |h: &Holds| self.found.get(h.function).map(|f| f.group);
        let taken = |h: &Holds| group(h) == Some(found.group);
        if self.holds.iter().flatten().any(taken) {
            // The plan can't see that two entries mean one group.
            return Answer::of(ABSENT);
        }
        // Nor is it another's while it is being reset for somebody.
        let waits = |f: &Found| match f.state {
            State::Resets(entry, _, until) => entry != badge.entry() && now < until,
            _ => false,
        };
        let mut group = self.found.iter().filter(|f| f.group == found.group);
        if group.any(waits) {
            return Answer::of(ABSENT);
        }
        // What one without a reset still does nobody can say but a driver
        // that stops it, and it is only that one's.
        let no_reset = found.says.is_ok_and(|says| says.reset.is_none());
        if no_reset && found.used && had != HAD_IT | STOPS_IT {
            return Answer::of(ABSENT);
        }
        match self.quiet(function, badge.entry(), now) {
            Ok(true) => {}
            Ok(false) => return Answer::of(LATER),
            Err(bad) => {
                self.is_bad(function, bad);
                return Answer::of(ABSENT);
            }
        }
        if let (Some(place), Some(found)) = (
            self.holds.get_mut(badge.entry()),
            self.found.get_mut(function),
        ) {
            *place = Some(wanted);
            (found.used, found.state) = (true, State::Used);
        }
        done
    }

    /// Nobody can have it from now on, nor another of its group.
    fn is_bad(&mut self, function: usize, bad: Bad) {
        if let Some(found) = self.found.get_mut(function) {
            // It is off, if it can be told anything at all.
            let _ = found.at.off(&mut self.machine);
            found.says = Err(bad);
        }
    }

    /// Bring this function to rest, and then let it answer at its
    /// registers. Not yet if that takes longer.
    fn quiet(&mut self, function: usize, entry: usize, now: u64) -> Result<bool, Bad> {
        let found = self.found.get(function).copied().ok_or(Bad::Nobody)?;
        let (at, says) = (found.at, found.says?);
        let after = |millis: u64| {
            let ticks = u128::from(self.hz).saturating_mul(millis.into());
            let ticks = u64::try_from(ticks.div_ceil(1000)).unwrap_or(u64::MAX);
            now.saturating_add(ticks)
        };
        let next = match (found.state, says.reset) {
            (State::Used, Some(reset)) => {
                if !at.is(&self.machine, &says) {
                    return Err(Bad::Changed);
                }
                at.off(&mut self.machine)?;
                at.reset(&mut self.machine, reset)?;
                State::Resets(entry, after(RESET_MILLIS), after(BACK_MILLIS))
            }
            (State::Used, None) => {
                if !at.is(&self.machine, &says) {
                    return Err(Bad::Changed);
                }
                at.off(&mut self.machine)?;
                // No reset took that from it.
                at.no_messages(&mut self.machine, says.interrupts)?;
                at.place(&mut self.machine, &found.bases)?;
                State::Quiet
            }
            (State::Resets(_, from, _), _) if now < from => return Ok(false),
            (State::Resets(_, _, until), _) if !at.is_back(&self.machine) => {
                return if now < until {
                    Ok(false)
                } else {
                    Err(Bad::Slow)
                };
            }
            (State::Resets(..), _) => {
                at.off(&mut self.machine)?;
                at.place(&mut self.machine, &found.bases)?;
                if !at.is(&self.machine, &says) {
                    return Err(Bad::Changed);
                }
                State::Quiet
            }
            (State::Quiet, _) => State::Quiet,
        };
        if let Some(found) = self.found.get_mut(function) {
            found.state = next;
        }
        if next != State::Quiet {
            return Ok(false);
        }
        self.cut(function)?;
        at.answers(&mut self.machine)?;
        Ok(true)
    }

    /// Make the pieces of its registers, the first time.
    fn cut(&mut self, function: usize) -> Result<(), Bad> {
        let found = self.found.get(function).copied().ok_or(Bad::Nobody)?;
        if found.pieces.is_some() {
            return Ok(());
        }
        let interrupts = found.says?.interrupts;
        let from = self.made;
        let mut count = 0usize;
        let mut pages = [None; TABLE_PAGES];
        let mut left = pages.iter_mut();
        for (n, range) in (0u8..).zip(found.ranges) {
            let Some(range) = range else { continue };
            for cut in cuts(interrupts, n, range.bits) {
                // Those between are made too: they come one after the
                // other.
                let frame = self.machine.make((range.slot, range.bits), cut.bits);
                let frame = frame.ok_or(Bad::Pieces)?;
                if !cut.free {
                    if interrupts.has_table(n, (cut.from, 1 << PAGE_BITS)) {
                        *left.next().ok_or(Bad::Pieces)? = Some((cut.from, frame));
                    }
                    continue;
                }
                count = count.saturating_add(1);
                if count > MOST_PIECES {
                    return Err(Bad::Pieces);
                }
                let place = self.pieces.get_mut(self.made).ok_or(Bad::Pieces)?;
                *place = Piece {
                    range: n,
                    cut,
                    frame,
                };
                self.made = self.made.saturating_add(1);
            }
        }
        if let Some(found) = self.found.get_mut(function) {
            found.pieces = Some((from, count));
            found.table = pages;
        }
        Ok(())
    }

    /// Nothing is left to the instance `number`: refused if that can't be
    /// brought about.
    fn leave(&mut self, number: u64) -> Answer {
        let refused = Answer::of(REFUSED);
        let mut strays = Strays::default();
        for n in 0..ENTRIES {
            let held = self.holds.get(n).copied().flatten();
            let Some(held) = held.filter(|h| h.number == number) else {
                continue;
            };
            let Some(found) = self.found.get(held.function).copied() else {
                return refused;
            };
            // What guards everybody is what follows, not that it is off.
            if let Err(bad) = found.at.off(&mut self.machine) {
                self.is_bad(held.function, bad);
            }
            strays = self.machine.strays(found.group).unwrap_or(strays);
            if self.machine.silence(found.group).is_none() {
                return refused;
            }
            if let Some(found) = self.found.get_mut(held.function) {
                found.sends = false;
            }
            let (from, count) = found.pieces.unwrap_or((0, 0));
            for piece in self.pieces.iter().skip(from).take(count) {
                if self.machine.take_back(piece.frame).is_none() {
                    return refused;
                }
            }
            if let Some(place) = self.holds.get_mut(n) {
                *place = None;
            }
        }
        Answer::strayed(strays)
    }
}

/// The ranges of registers of this function, by which base address.
fn ranges(at: At, devices: impl Iterator<Item = Device>) -> [Option<Range>; 6] {
    let [on, low] = at.number.to_be_bytes();
    let mut ranges = [None; 6];
    for d in devices {
        let Identity::Pci {
            segment,
            bus,
            device,
            function,
            bar,
        } = d.of
        else {
            continue;
        };
        if (segment, bus, device, function) == (at.segment, on, low >> 3, low & 7) {
            if let Some(range) = ranges.get_mut(usize::from(bar)) {
                *range = Some(Range {
                    base: d.base,
                    bits: d.bits,
                    slot: d.slot,
                });
            }
        }
    }
    ranges
}

/// Whether what the function needs for its interrupts is among its
/// registers.
fn fits(says: &pci::Function, ranges: &[Option<Range>; 6]) -> Result<(), Bad> {
    let size = |n: u8| {
        let range = ranges.get(usize::from(n)).copied().flatten()?;
        1u64.checked_shl(range.bits.into())
    };
    let is = says.interrupts.lies_in(size);
    is.then_some(()).ok_or(Bad::Interrupts)
}

/// A bit for each range of registers that is there.
fn bits(ranges: &[Option<Range>; 6]) -> u64 {
    let there =
        |(n, range): (u32, &Option<Range>)| range.and_then(|_| 1u64.checked_shl(n)).unwrap_or(0);
    (0u32..)
        .zip(ranges)
        .map(there)
        .fold(0, |all, bit| all | bit)
}

/// A frame of configuration space: so many functions in a row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Bus {
    /// The first of them.
    pub first: u16,
    /// Whether any of them is there.
    pub used: bool,
}

/// The size of a function's page, as a power of two.
pub const PAGE_BITS: u8 = 12;
/// The most in one frame: the functions of a bus.
const BUS_BITS: u8 = 8;

/// How large the frames of this range are, as a power of two of bytes,
/// and each of them from the first to the last that is used. They come
/// out of the range one after the other, so those between that nobody
/// uses are made too.
pub fn pieces<'f>(
    config: &Config,
    functions: &'f [Function],
) -> (u8, impl Iterator<Item = Bus> + 'f) {
    let bits = config
        .bits
        .clamp(PAGE_BITS, BUS_BITS.saturating_add(PAGE_BITS));
    let of = |bits: u8| 1u32.checked_shl(bits.into()).unwrap_or(0);
    let each = of(bits.saturating_sub(PAGE_BITS));
    let count = of(config.bits.saturating_sub(bits));
    let (segment, from) = (config.segment, u32::from(config.first));
    let one = move |n: u32| {
        let first = from.saturating_add(n.saturating_mul(each));
        let inside = |f: &Function| {
            let n = u32::from(f.number).checked_sub(first);
            f.segment == segment && n.is_some_and(|n| n < each)
        };
        Bus {
            // A range ends within the segment's functions.
            first: u16::try_from(first).unwrap_or(u16::MAX),
            used: functions.iter().any(inside),
        }
    };
    let last = (0..count).rev().find(|n| one(*n).used);
    let end = last.map_or(0, |last| last.saturating_add(1));
    (bits, (0..end).map(one))
}

/// A row for each function there can be.
pub const ROWS: usize = MOST_FUNCTIONS;
