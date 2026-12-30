//! What is read of a function's configuration space.
//!
//! A device wrote it, so nothing of it is believed: every link has to
//! stay within its part of the page, and a chain ends after as many
//! links as fit there without one lying in another. What does not is
//! [`Bad`], and nobody is given the function or any other of its group.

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
    /// So many messages, set up in its configuration space.
    Message(u16),
    /// So many, set up in a table among its registers.
    Table {
        /// How many.
        count: u16,
        /// Where the table is.
        table: Place,
        /// Where the bits are of those that wait.
        waiting: Place,
    },
}

impl Interrupts {
    /// How many there are.
    #[must_use]
    pub const fn count(&self) -> u16 {
        match self {
            Interrupts::None => 0,
            Interrupts::Message(count) | Interrupts::Table { count, .. } => *count,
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
            PCI_EXPRESS => express = true,
            // Whoever has both is asked by the table.
            MSI if interrupts == Interrupts::None => {
                let bits = head >> 17 & 7;
                if bits > 5 {
                    return Err(Bad::Interrupts);
                }
                interrupts = Interrupts::Message(1 << bits);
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
    })
}

/// The link in this byte of a word: its two lowest bits say nothing.
fn link(word: u32, shift: u32) -> u16 {
    let link = word.checked_shr(shift).unwrap_or(0) & 0xfc;
    u16::try_from(link).unwrap_or(0)
}

/// The MSI-X capability at `at`.
fn table(word: &impl Fn(u16) -> u32, at: u16, head: u32) -> Result<Interrupts, Bad> {
    let place = |more: u16| {
        let at = at.checked_add(more).filter(|at| *at < EXTENDED);
        let raw = word(at.ok_or(Bad::Outside)?);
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
