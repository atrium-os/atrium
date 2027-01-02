//! What is read of a function's configuration space.
//!
//! A device wrote it, so nothing of it is believed: every link has to
//! stay within its part of the page, and a chain ends after as many
//! links as fit there without one lying in another. What does not is
//! [`Bad`], and nobody is given the function or any other of its group.

use columen_abi::boot::Group;

/// The bytes of a function's configuration space.
pub const SPACE: u16 = 4096;
/// Where the capabilities begin, and where they end and the extended
/// ones begin.
const FIRST: u16 = 0x40;
const EXTENDED: u16 = 0x100;
/// The most of the first kind, of four bytes each.
pub const MOST: usize = 48;
/// The most of the second, of eight.
pub const MOST_EXTENDED: usize = 480;
const _: () = assert!(MOST == 0xc0 / 4 && MOST_EXTENDED == (4096 - 0x100) / 8);

const PCI_EXPRESS: u32 = 0x10;
const MSI: u32 = 0x05;
const MSI_X: u32 = 0x11;
const ADVANCED: u32 = 0x13;

/// Why a function is given to nobody.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bad {
    /// Nothing answers there.
    Nobody,
    /// Its header is of no kind known here.
    Header,
    /// A link points outside its part of the space, or a capability does
    /// not end there.
    Outside,
    /// A chain does not end.
    Circle,
    /// What it says of its message interrupts can't be.
    Interrupts,
    /// Its registers are not where the kernel found them, or do not go
    /// back there after a reset.
    Bases,
    /// It is not what it was when the manager began.
    Changed,
    /// It did what it was told not to, or did not do it.
    Command,
    /// It does not come back from a reset.
    Slow,
    /// Its registers would come in too many pieces, or could not be made.
    Pieces,
}

/// Where in a function's registers something lies.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Place {
    /// Which base address register: 0 to 5.
    pub range: u8,
    /// How many bytes from there.
    pub offset: u32,
}

/// How a function sends its interrupts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Interrupts {
    /// Not as messages: it has none here.
    None,
    /// As messages, set up in its configuration space.
    Message {
        /// How many: a power of two.
        count: u16,
        /// Where the capability is.
        at: u16,
        /// Whether the address in it has eight bytes.
        wide: bool,
    },
    /// So many, set up in a table among its registers.
    Table {
        /// How many.
        count: u16,
        /// Where the table is.
        table: Place,
        /// Where the bits are of those that wait.
        waiting: Place,
        /// Where the capability is.
        at: u16,
    },
}

impl Interrupts {
    /// Where the table is and where the bits are of those that wait, with
    /// the bytes of each.
    fn places(&self) -> [Option<(Place, u32)>; 2] {
        let Interrupts::Table {
            count,
            table,
            waiting,
            ..
        } = *self
        else {
            return [None; 2];
        };
        let count = u32::from(count);
        // Sixteen bytes for each, and eight for each 64 begun.
        let all = (
            count.saturating_mul(16),
            count.div_ceil(64).saturating_mul(8),
        );
        [Some((table, all.0)), Some((waiting, all.1))]
    }

    /// Whether no driver may have these bytes of a range, since something
    /// of the table is in them. Both numbers are multiples of a page.
    #[must_use]
    pub fn withholds(&self, range: u8, (from, bytes): (u64, u64)) -> bool {
        self.places().into_iter().flatten().any(|(place, long)| {
            let first = u64::from(place.offset);
            let end = first.saturating_add(long.into());
            place.range == range && first < from.saturating_add(bytes) && from < end
        })
    }

    /// Whether all of the table lies in its ranges. `size` is how large
    /// one is, or nothing if there is none.
    pub fn lies_in(&self, size: impl Fn(u8) -> Option<u64>) -> bool {
        self.places().into_iter().flatten().all(|(place, bytes)| {
            let end = u64::from(place.offset).saturating_add(bytes.into());
            size(place.range).is_some_and(|size| end <= size)
        })
    }

    /// How many of them whoever may have `most` can use: of messages
    /// without a table a device sends a power of two.
    #[must_use]
    pub fn usable(&self, most: u16) -> u16 {
        let count = self.count().min(most).min(crate::MOST_MESSAGES);
        match self {
            Interrupts::Message { .. } => count.checked_ilog2().map_or(0, |bits| 1 << bits),
            _ => count,
        }
    }

    /// How many of them whoever may have `most` can use of what its group
    /// sends. None if not all of those can be written as this function
    /// writes them: without a table that is a word of sixteen bits, and for
    /// some an address of 32.
    #[must_use]
    pub fn sendable(&self, by: Option<Group>, most: u16) -> u16 {
        let Some(by) = by else {
            return 0;
        };
        let count = self.usable(most.min(by.entries.into()));
        let last = by.first.checked_add(count.saturating_sub(1).into());
        let fits = last.is_some_and(|last| match self {
            Interrupts::Message { wide, .. } => {
                last <= 0xffff && (*wide || u32::try_from(by.address).is_ok())
            }
            _ => true,
        });
        if fits {
            count
        } else {
            0
        }
    }

    /// Whether anything of the table is among these bytes of a range.
    #[must_use]
    pub fn has_table(&self, range: u8, (from, bytes): (u64, u64)) -> bool {
        let Interrupts::Table { count, table, .. } = self else {
            return false;
        };
        let long = u64::from(crate::ENTRY).saturating_mul((*count).into());
        let first = u64::from(table.offset);
        let ends = first.saturating_add(long);
        table.range == range && first < from.saturating_add(bytes) && from < ends
    }

    /// How many there are.
    #[must_use]
    pub const fn count(&self) -> u16 {
        match self {
            Interrupts::None => 0,
            Interrupts::Message { count, .. } | Interrupts::Table { count, .. } => *count,
        }
    }
}

/// What a function says it is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Function {
    /// Its vendor, and above bit 16 the vendor's number for it.
    pub ids: u32,
    /// Its revision, and above bit 8 its class.
    pub class: u32,
    /// Whether it leads to another bus: that is no driver's.
    pub bridge: bool,
    /// Its interrupts.
    pub interrupts: Interrupts,
    /// How it is brought back to how it was when the machine began.
    pub reset: Option<Reset>,
}

/// A write that resets a function: these four bytes there. What else is
/// in them is off after a reset, or is only changed by a one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Reset {
    /// Where in its configuration space.
    pub at: u16,
    /// What.
    pub word: u32,
}

/// Read it. `word` reads the four bytes at a multiple of four below
/// [`SPACE`].
///
/// # Errors
/// What is wrong with it.
pub fn read(word: impl Fn(u16) -> u32) -> Result<Function, Bad> {
    let ids = word(0);
    if ids & 0xffff == 0xffff {
        return Err(Bad::Nobody);
    }
    let bridge = match word(0x0c) >> 16 & 0x7f {
        0 => false,
        1 => true,
        _ => return Err(Bad::Header),
    };
    let mut interrupts = Interrupts::None;
    let mut reset = None;
    let mut express = false;
    let has_some = word(4) >> 20 & 1 == 1;
    let mut at = if has_some { link(word(0x34), 0) } else { 0 };
    let mut count = 0usize;
    while at != 0 {
        if !(FIRST..EXTENDED).contains(&at) {
            return Err(Bad::Outside);
        }
        count = count.saturating_add(1);
        if count > MOST {
            return Err(Bad::Circle);
        }
        let head = word(at);
        match head & 0xff {
            PCI_EXPRESS => {
                // What it can do is the second word, what it is told the
                // third.
                let can = word(inside(at, 4)?);
                let told = inside(at, 8)?;
                if can >> 28 & 1 == 1 {
                    reset = Some(Reset {
                        at: told,
                        word: 1 << 15,
                    });
                }
                express = true;
            }
            ADVANCED => {
                let told = inside(at, 4)?;
                // It can be reset, and says when nothing is under way.
                if head >> 24 & 3 == 3 && reset.is_none() {
                    reset = Some(Reset { at: told, word: 1 });
                }
            }
            // Whoever has both is asked by the table.
            MSI if interrupts == Interrupts::None => {
                let bits = head >> 17 & 7;
                if bits > 5 {
                    return Err(Bad::Interrupts);
                }
                // An address of eight bytes, and masks, make it longer.
                let last = 8u16
                    .saturating_add(if head >> 23 & 1 == 1 { 4 } else { 0 })
                    .saturating_add(if head >> 24 & 1 == 1 { 8 } else { 0 });
                inside(at, last)?;
                interrupts = Interrupts::Message {
                    count: 1 << bits,
                    at,
                    wide: head >> 23 & 1 == 1,
                };
            }
            // Of two it would not be known which one it goes by.
            MSI_X if matches!(interrupts, Interrupts::Table { .. }) => {
                return Err(Bad::Interrupts);
            }
            MSI_X => interrupts = table(&word, at, head)?,
            _ => {}
        }
        at = link(head, 8);
    }
    if express {
        extended(&word)?;
    }
    Ok(Function {
        ids,
        class: word(8),
        bridge,
        interrupts,
        reset,
    })
}

/// The word `more` bytes into the capability at `at`, if that is in the
/// same part of the space still.
fn inside(at: u16, more: u16) -> Result<u16, Bad> {
    let at = at.checked_add(more).filter(|at| *at < EXTENDED);
    at.ok_or(Bad::Outside)
}

/// The link in this byte of a word: its two lowest bits say nothing.
fn link(word: u32, shift: u32) -> u16 {
    let link = word.checked_shr(shift).unwrap_or(0) & 0xfc;
    u16::try_from(link).unwrap_or(0)
}

/// The MSI-X capability at `at`.
fn table(word: &impl Fn(u16) -> u32, at: u16, head: u32) -> Result<Interrupts, Bad> {
    let place = |more: u16| {
        let raw = word(inside(at, more)?);
        let range = u8::try_from(raw & 7).ok().filter(|range| *range < 6);
        Ok(Place {
            range: range.ok_or(Bad::Interrupts)?,
            offset: raw & !7,
        })
    };
    let last = u16::try_from(head >> 16 & 0x7ff).map_err(|_| Bad::Interrupts)?;
    Ok(Interrupts::Table {
        count: last.saturating_add(1),
        table: place(4)?,
        waiting: place(8)?,
        at,
    })
}

/// Go through the extended capabilities.
fn extended(word: &impl Fn(u16) -> u32) -> Result<(), Bad> {
    let first = word(EXTENDED);
    if first == 0 || first == u32::MAX {
        // There are none.
        return Ok(());
    }
    let mut at = EXTENDED;
    let mut count = 0usize;
    while at != 0 {
        if !(EXTENDED..SPACE).contains(&at) {
            return Err(Bad::Outside);
        }
        count = count.saturating_add(1);
        if count > MOST_EXTENDED {
            return Err(Bad::Circle);
        }
        at = u16::try_from(word(at) >> 20 & 0xffc).map_err(|_| Bad::Outside)?;
    }
    Ok(())
}
