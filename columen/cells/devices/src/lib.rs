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
pub mod pci;
#[cfg(test)]
mod tests;

use calls::{CLAIM, CONFIG, DONE, MAY_CLAIM, REFUSED};
use columen_abi::boot::{Config, Device, Function, Identity};
use columen_rt::badge::{InstanceBadge, ENTRY_BITS};
use columen_supervisor::devices::{ABSENT, EXPECT, LEAVE, PCI, SUPERVISOR};
use contents::MOST_FUNCTIONS;
use pci::Bad;

/// The most entries of the supervisor's plan.
pub const ENTRIES: usize = 1 << ENTRY_BITS;

/// The configuration space of the machine's functions.
pub trait Space {
    /// The four bytes at `at`, a multiple of four below [`pci::SPACE`], of
    /// a function: nothing if it has none that can be read.
    fn word(&self, segment: u16, number: u16, at: u16) -> Option<u32>;
}

/// A function of the machine's.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Found {
    segment: u16,
    number: u16,
    group: u16,
    /// What it says it is, or why nobody can have it.
    says: Result<pci::Function, Bad>,
    /// A bit for each of its ranges of registers that can be given.
    ranges: u8,
}

impl Found {
    /// Room for one.
    pub const NONE: Found = Found {
        segment: 0,
        number: 0,
        group: 0,
        says: Err(Bad::Nobody),
        ranges: 0,
    };
}

/// An instance that is to have a device.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Holds {
    /// Its number.
    number: u64,
    /// Where its device is among the functions.
    function: usize,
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
    words: [u64; 4],
    count: usize,
}

impl Answer {
    const fn of(label: u16) -> Answer {
        Answer {
            label,
            words: [0; 4],
            count: 0,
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

/// The device manager.
pub struct Manager<'a, S: Space> {
    space: S,
    found: &'a [Found],
    holds: [Option<Holds>; ENTRIES],
}

impl<'a, S: Space> Manager<'a, S> {
    /// Look at every function that the kernel names. `rows` has room for
    /// [`MOST_FUNCTIONS`]; of what is beyond nothing would be known, so
    /// then there is no manager. Neither is there if two functions are the
    /// same.
    pub fn over(
        space: S,
        functions: impl Iterator<Item = Function>,
        ranges: impl Fn(&Identity) -> bool,
        rows: &'a mut [Found],
    ) -> Option<Self> {
        let mut count = 0usize;
        for function in functions {
            // One in no group is the kernel's own.
            let Some(group) = function.group else {
                continue;
            };
            let Function {
                segment, number, ..
            } = function;
            let seen = rows.get(..count)?;
            if seen
                .iter()
                .any(|f| (f.segment, f.number) == (segment, number))
            {
                return None;
            }
            *rows.get_mut(count)? = Found {
                segment,
                number,
                group,
                says: look(&space, segment, number),
                ranges: bits(segment, number, &ranges)?,
            };
            count = count.saturating_add(1);
        }
        let rows = rows.get_mut(..count)?;
        // Which of several is by where they are.
        rows.sort_unstable_by_key(|f| (f.segment, f.number));
        Some(Manager {
            space,
            found: rows,
            holds: [None; ENTRIES],
        })
    }

    /// One with no devices.
    pub const fn none(space: S) -> Self {
        Manager {
            space,
            found: &[],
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

    /// Do what is asked.
    pub fn handle(&mut self, request: &Request) -> Answer {
        let count = usize::from(request.count);
        let words = request.words.get(..count).unwrap_or(&[]);
        if request.badge == SUPERVISOR {
            return Answer::of(match (request.label, words) {
                // Of another kind of device this knows none.
                (EXPECT, [_, kind, ..]) if *kind != PCI => ABSENT,
                (EXPECT, [number, _, ids, which]) => self.expect(*number, *ids, *which),
                (LEAVE, [number]) => self.leave(*number),
                _ => REFUSED,
            });
        }
        let badge = InstanceBadge::from_raw(request.badge);
        let held = self.holds.get(badge.entry()).copied().flatten();
        let held = held.filter(|h| h.number == badge.number() && badge.may(MAY_CLAIM));
        let Some(it) = held.and_then(|h| self.found.get(h.function)) else {
            return Answer::of(REFUSED);
        };
        let done = match (request.label, words) {
            (CLAIM, []) => it.says.ok().map(|says| {
                let ranges = u64::from(it.ranges);
                let interrupts = u64::from(says.interrupts.count());
                ([says.ids.into(), says.class.into(), ranges, interrupts], 4)
            }),
            (CONFIG, [at]) => self.config(it, *at).map(|word| ([word.into(), 0, 0, 0], 1)),
            _ => None,
        };
        done.map_or(Answer::of(REFUSED), |(words, count)| Answer {
            label: DONE,
            words,
            count,
        })
    }

    fn config(&self, it: &Found, at: u64) -> Option<u32> {
        let at = u16::try_from(at).ok()?;
        let fits = at < pci::SPACE && at & 3 == 0;
        fits.then(|| self.space.word(it.segment, it.number, at))?
    }

    /// The instance `number` is to have the device that is described.
    fn expect(&mut self, number: u64, ids: u64, which: u64) -> u16 {
        let Some(badge) = InstanceBadge::new(number, 0).filter(|_| number >> ENTRY_BITS != 0)
        else {
            return REFUSED;
        };
        let same = |f: &&(usize, &Found)| f.1.says.is_ok_and(|says| u64::from(says.ids) == ids);
        let all = self.found.iter().enumerate();
        let nth = usize::try_from(which).unwrap_or(usize::MAX);
        let one = all.filter(|f| same(&f)).nth(nth);
        let Some((function, found)) = one.filter(|(_, f)| self.can_be_given(f)) else {
            return ABSENT;
        };
        let wanted = Holds { number, function };
        // The answer to the same before this may have been lost.
        if self.holds.contains(&Some(wanted)) {
            return DONE;
        }
        let group = |h: &Holds| self.found.get(h.function).map(|f| f.group);
        let taken = |h: &Holds| group(h) == Some(found.group);
        if self.holds.iter().flatten().any(taken) {
            return REFUSED;
        }
        match self.holds.get_mut(badge.entry()) {
            Some(place) if place.is_none() => *place = Some(wanted),
            // The one before it was never said to be gone.
            _ => return REFUSED,
        }
        DONE
    }

    /// Nothing is left to the instance `number`.
    fn leave(&mut self, number: u64) -> u16 {
        for place in &mut self.holds {
            if place.is_some_and(|h| h.number == number) {
                *place = None;
            }
        }
        DONE
    }
}

fn look(space: &impl Space, segment: u16, number: u16) -> Result<pci::Function, Bad> {
    // One without a space says nothing at all, which reads as nobody.
    pci::read(|at| space.word(segment, number, at).unwrap_or(u32::MAX))
}

/// A bit for each range of registers of this function's that is there.
fn bits(segment: u16, number: u16, there: impl Fn(&Identity) -> bool) -> Option<u8> {
    let [bus, low] = number.to_be_bytes();
    let mut bits = 0u8;
    for bar in 0..6u8 {
        let of = Identity::Pci {
            segment,
            bus,
            device: low >> 3,
            function: low & 7,
            bar,
        };
        if there(&of) {
            bits |= 1u8.checked_shl(bar.into())?;
        }
    }
    Some(bits)
}

/// Whether one of these ranges is that.
pub fn is_one_of(mut devices: impl Iterator<Item = Device>, of: &Identity) -> bool {
    devices.any(|d| d.of == *of)
}

/// A frame of configuration space: so many functions in a row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Piece {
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
) -> (u8, impl Iterator<Item = Piece> + 'f) {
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
        Piece {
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
