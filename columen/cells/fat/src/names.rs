//! Names: UTF-16 or eight letters and three on the disk, UTF-8 here, and the
//! same if they differ in case alone.

use columen_files::calls::MOST_NAME;
use columen_files::names::is_name;

/// The most units of UTF-16 that a name has.
pub const MOST_UNITS: usize = 255;

/// A name in units of UTF-16.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Units {
    units: [u16; MOST_UNITS],
    count: usize,
}

impl Units {
    /// None yet.
    pub const NONE: Units = Units {
        units: [0; MOST_UNITS],
        count: 0,
    };

    /// One more. Whether there was room.
    pub fn push(&mut self, unit: u16) -> bool {
        let Some(place) = self.units.get_mut(self.count) else {
            return false;
        };
        *place = unit;
        self.count = self.count.saturating_add(1);
        true
    }

    /// All of them.
    #[must_use]
    pub fn all(&self) -> &[u16] {
        self.units.get(..self.count).unwrap_or(&[])
    }

    /// Of a name as a client says it.
    #[must_use]
    pub fn of(name: &[u8]) -> Option<Units> {
        let mut units = Units::NONE;
        let mut all = core::str::from_utf8(name).ok()?.encode_utf16();
        all.all(|unit| units.push(unit)).then_some(units)
    }

    /// Whether the two are the same name, by this rule for case.
    pub fn is_like(&self, other: &Units, case: &Case<'_>) -> bool {
        let (one, other) = (self.all(), other.all());
        let mut pairs = one.iter().zip(other);
        one.len() == other.len() && pairs.all(|(a, b)| a == b || case.upper(*a) == case.upper(*b))
    }

    /// The name in UTF-8, if it is one that can be had here.
    #[must_use]
    pub fn text(&self) -> Option<Text> {
        let mut text = Text::NONE;
        for letter in char::decode_utf16(self.all().iter().copied()) {
            let letter = letter.ok().filter(|letter| !letter.is_control())?;
            if !text.push(letter) {
                return None;
            }
        }
        is_name(text.bytes()).then_some(text)
    }
}

/// A name in UTF-8.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Text {
    bytes: [u8; MOST_NAME],
    count: usize,
}

impl Text {
    const NONE: Text = Text {
        bytes: [0; MOST_NAME],
        count: 0,
    };

    fn push(&mut self, letter: char) -> bool {
        let mut utf8 = [0; 4];
        let bytes = letter.encode_utf8(&mut utf8).as_bytes();
        let rest = self.bytes.get_mut(self.count..).unwrap_or_default();
        let Some(place) = rest.get_mut(..bytes.len()) else {
            return false;
        };
        place.copy_from_slice(bytes);
        self.count = self.count.saturating_add(bytes.len());
        true
    }

    /// Its bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.count).unwrap_or(&[])
    }
}

/// The rule for which letters differ in case alone.
#[derive(Clone, Copy, Debug)]
pub enum Case<'a> {
    /// Unicode's, for letters that have one other letter for it.
    Own,
    /// The volume's own: the large letter for each.
    Volume(&'a [u16]),
}

impl Case<'_> {
    /// The large letter for this unit.
    #[must_use]
    pub fn upper(&self, unit: u16) -> u16 {
        match self {
            Case::Volume(all) => all.get(usize::from(unit)).copied().unwrap_or(unit),
            Case::Own => own_upper(unit),
        }
    }
}

fn own_upper(unit: u16) -> u16 {
    let Some(letter) = char::from_u32(unit.into()) else {
        // Half of a letter that takes two.
        return unit;
    };
    let mut upper = letter.to_uppercase();
    let one = upper
        .next()
        .map(u32::from)
        .filter(|_| upper.next().is_none());
    one.and_then(|one| u16::try_from(one).ok()).unwrap_or(unit)
}

/// The upper half of the letters that DOS had in the first machines (code
/// page 437), in which names of eight letters are taken to be.
const LETTERS: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐\
                       └┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}";

/// The name of eight letters and three that begins an entry. `small` says
/// that the eight are small letters, with bit 3, and the three, with bit 4.
#[must_use]
pub fn of_short(name: &[u8; 11], small: u8) -> Units {
    let mut units = Units::NONE;
    let (eight, three) = name.split_at_checked(8).unwrap_or((name, &[]));
    let mut puts = |part: &[u8], small: bool| {
        let end = part.iter().rposition(|byte| *byte != b' ');
        let count = end.map_or(0, |end| end.saturating_add(1));
        for byte in part.iter().take(count) {
            let byte = if small {
                byte.to_ascii_lowercase()
            } else {
                *byte
            };
            let high = byte
                .checked_sub(128)
                .and_then(|n| LETTERS.chars().nth(n.into()));
            let high = high.and_then(|letter| u16::try_from(u32::from(letter)).ok());
            units.push(high.unwrap_or(byte.into()));
        }
        count
    };
    // A name whose first letter is what stands for one struck out has this
    // in its place.
    let mut first: [u8; 8] = *eight.first_chunk().unwrap_or(&[b' '; 8]);
    if let [first @ 0x05, ..] = &mut first {
        *first = 0xe5;
    }
    puts(&first, small & 8 != 0);
    if three.iter().any(|byte| *byte != b' ') {
        puts(b".", false);
        puts(three, small & 16 != 0);
    }
    units
}

/// The sum of a name of eight letters and three, that each piece of its long
/// name has.
#[must_use]
pub fn sum(name: &[u8; 11]) -> u8 {
    name.iter()
        .fold(0u8, |sum, byte| sum.rotate_right(1).wrapping_add(*byte))
}
