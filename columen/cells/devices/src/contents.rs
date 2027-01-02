//! What is in the device box (docs/spec/columen-devices.md §2): a CNode
//! of the root task's with everything the kernel gave it for devices, and
//! the sealed pages in its first slot that say what is in the others.

use columen_abi::boot::{Config, Device, Entry, Function, Group};

/// The box's slots, as a power of two: the kernel's own, those below, and
/// at most as many ranges as the kernel hands out.
pub const SLOT_BITS: u8 = 7;
/// The slot of these pages.
pub const CONTENTS: u32 = 1;
/// The right to put devices behind domains.
pub const IOMMU: u32 = 2;
/// The right to give interrupts.
pub const IRQ: u32 = 3;
/// As long as nobody has had the box these pages are in this slot too:
/// whoever has it can use what is in it, and look at nothing else of a
/// slot.
pub const FRESH: u32 = 4;
/// The first of the ranges.
pub const RANGES: u32 = 5;
/// The most ranges, of configuration space and registers together.
pub const MOST_RANGES: usize = 96;
const _: () = assert!(5 + MOST_RANGES <= 1 << SLOT_BITS);

/// The most functions of a machine. Of one with more, nothing is handed
/// out.
pub const MOST_FUNCTIONS: usize = 256;
/// The most groups that send interrupts. Of a machine with more, nothing is
/// handed out either.
pub const MOST_GROUPS: usize = 192;

/// The pages' size, as a power of two of bytes.
pub const PAGES_BITS: u8 = 13;
/// The words of them that are used.
pub const WORDS: usize = GROUPS + 2 * MOST_GROUPS;
const _: () = assert!(WORDS * 8 <= 1 << PAGES_BITS);
const HEAD: usize = 6;
/// Where the groups begin.
const GROUPS: usize = HEAD + MOST_FUNCTIONS + 3 * MOST_RANGES;
/// `columdev`, least byte first.
const MAGIC: u64 = u64::from_le_bytes(*b"columdev");
/// In place of how many functions there are: too many of something.
const TOO_MANY: u64 = u64::MAX;

/// Write them. The slot of each range is the one it has in the box, in
/// the order they come: the configuration space first. If something is
/// more than there is room for, that is said and nothing else.
///
/// `hz`: how many ticks the time counter makes in a second.
#[must_use]
pub fn write(
    hz: u64,
    functions: impl Iterator<Item = Function>,
    groups: impl Iterator<Item = Group>,
    configs: impl Iterator<Item = Config>,
    devices: impl Iterator<Item = Device>,
) -> [u64; WORDS] {
    let mut words = [0u64; WORDS];
    if fill(&mut words, hz, functions, groups, configs, devices).is_none() {
        words = [0u64; WORDS];
        let [magic, count, ..] = &mut words;
        (*magic, *count) = (MAGIC, TOO_MANY);
    }
    words
}

/// Whether [`write()`] had room for everything.
#[must_use]
pub const fn is_all(words: &[u64; WORDS]) -> bool {
    let [_, count, ..] = words;
    *count != TOO_MANY
}

fn fill(
    words: &mut [u64; WORDS],
    hz: u64,
    functions: impl Iterator<Item = Function>,
    groups: impl Iterator<Item = Group>,
    configs: impl Iterator<Item = Config>,
    devices: impl Iterator<Item = Device>,
) -> Option<()> {
    let (head, rest) = words.split_at_mut_checked(HEAD)?;
    let (ones, threes) = rest.split_at_mut_checked(MOST_FUNCTIONS)?;
    let (threes, twos) = threes.split_at_mut_checked(3 * MOST_RANGES)?;
    let threes = threes.as_chunks_mut::<3>().0;
    let twos = twos.as_chunks_mut::<2>().0;
    let mut counts = [0u64; 4];
    let [found, pieces, ranges, sending] = &mut counts;
    for function in functions {
        let [word, ..] = function.put();
        *ones.get_mut(usize::try_from(*found).ok()?)? = word;
        *found = found.saturating_add(1);
    }
    for group in groups {
        let [first, second, _] = group.put();
        *twos.get_mut(usize::try_from(*sending).ok()?)? = [first, second];
        *sending = sending.saturating_add(1);
    }
    let mut next = 0usize;
    let mut slot = || {
        let at = next;
        next = next.saturating_add(1);
        let slot = u32::try_from(at).ok()?.checked_add(RANGES)?;
        Some((at, slot))
    };
    for config in configs {
        let (at, slot) = slot()?;
        *threes.get_mut(at)? = Config { slot, ..config }.put();
        *pieces = pieces.saturating_add(1);
    }
    for device in devices {
        let (at, slot) = slot()?;
        *threes.get_mut(at)? = Device { slot, ..device }.put();
        *ranges = ranges.saturating_add(1);
    }
    let [found, pieces, ranges, sending] = counts;
    head.copy_from_slice(&[MAGIC, found, pieces, ranges, hz, sending]);
    Some(())
}

/// What they say, read a word at a time.
#[derive(Clone, Copy, Debug)]
pub struct Contents<F: Fn(usize) -> u64> {
    word: F,
    functions: usize,
    pieces: usize,
    ranges: usize,
    groups: usize,
    hz: u64,
}

impl<F: Fn(usize) -> u64> Contents<F> {
    /// Nothing if these are not such pages, one entry is none, or the
    /// machine has more of something than there is room for; or without a
    /// clock, since nobody could say when a reset is over.
    pub fn read(word: F) -> Option<Self> {
        let count = |n| usize::try_from(word(n)).ok();
        let (functions, pieces, ranges) = (count(1)?, count(2)?, count(3)?);
        let groups = count(5)?;
        let fits = functions <= MOST_FUNCTIONS
            && groups <= MOST_GROUPS
            && pieces.checked_add(ranges)? <= MOST_RANGES;
        let hz = word(4);
        if word(0) != MAGIC || !fits || hz == 0 {
            return None;
        }
        let it = Contents {
            word,
            functions,
            pieces,
            ranges,
            groups,
            hz,
        };
        let whole = (functions, pieces, ranges, groups)
            == (
                it.functions().count(),
                it.configs().count(),
                it.devices().count(),
                it.groups().count(),
            );
        whole.then_some(it)
    }

    /// How many ticks the time counter makes in a second.
    pub const fn hz(&self) -> u64 {
        self.hz
    }

    /// The functions that can be handed out, in the kernel's order.
    pub fn functions(&self) -> impl Iterator<Item = Function> + '_ {
        let words = (0..self.functions).map(|n| (self.word)(HEAD.saturating_add(n)));
        words.filter_map(|word| Function::get([word, 0, 0]))
    }

    /// How each group sends its interrupts, for those that do.
    pub fn groups(&self) -> impl Iterator<Item = Group> + '_ {
        (0..self.groups).filter_map(|n| {
            let from = GROUPS.saturating_add(n.saturating_mul(2));
            let [first, second] = [0, 1].map(|more| (self.word)(from.saturating_add(more)));
            Group::get([first, second, 0])
        })
    }

    /// The same of one group. Nothing if it sends none.
    pub fn group(&self, number: u16) -> Option<Group> {
        self.groups().find(|group| group.number == number)
    }

    /// The pieces of configuration space.
    pub fn configs(&self) -> impl Iterator<Item = Config> + '_ {
        (0..self.pieces).filter_map(|n| Config::get(self.three(n)))
    }

    /// The ranges of registers.
    pub fn devices(&self) -> impl Iterator<Item = Device> + '_ {
        let last = self.pieces.saturating_add(self.ranges);
        (self.pieces..last).filter_map(|n| Device::get(self.three(n)))
    }

    fn three(&self, n: usize) -> [u64; 3] {
        let from = (HEAD + MOST_FUNCTIONS).saturating_add(n.saturating_mul(3));
        [0, 1, 2].map(|more| (self.word)(from.saturating_add(more)))
    }
}
