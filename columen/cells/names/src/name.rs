//! Names: as an app writes them, and as they are in a message.

/// The most bytes that a name has in a message: RFC 1035, 2.3.4.
pub const MOST: usize = 255;
/// The most that one part of it has.
const MOST_PART: usize = 63;

/// A name as it is in a message: each part after its length, and a nought at
/// the end. Its letters are small.
#[derive(Clone, Copy, Debug)]
pub struct Name {
    bytes: [u8; MOST],
    /// How many of them it has: one at least.
    length: usize,
}

/// Why a name is not asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Not {
    /// It is no name.
    Name,
    /// It means something on this machine, or to another protocol, and is
    /// nobody's to answer.
    Ours,
}

/// What a name ends in that never leaves the machine: RFC 6761, 6762, 7686.
const OURS: [&[u8]; 5] = [b"localhost", b"local", b"onion", b"invalid", b"test"];
/// What belongs to whoever owns the network here: RFC 8375, and ICANN's
/// decision of 2024.
const AT_HOME: [&[u8]; 2] = [b"\x04home\x04arpa\x00", b"\x08internal\x00"];

impl PartialEq for Name {
    fn eq(&self, other: &Name) -> bool {
        self.bytes() == other.bytes()
    }
}

impl Eq for Name {}

impl Name {
    /// The name of nothing but the end.
    pub const ROOT: Name = Name {
        bytes: [0; MOST],
        length: 1,
    };

    /// What an app wrote: two parts at least, of letters, digits, `-` and `_`,
    /// with a dot between them. One may stand at the end.
    ///
    /// # Errors
    /// [`Not`].
    pub fn of(text: &[u8]) -> Result<Name, Not> {
        let text = text.strip_suffix(b".").unwrap_or(text);
        let mut name = Name::ROOT;
        let (mut last, mut parts) = (&[][..], 0usize);
        for part in text.split(|byte| *byte == b'.') {
            let good = |byte: &u8| byte.is_ascii_alphanumeric() || b"-_".contains(byte);
            if !part.iter().all(good) {
                return Err(Not::Name);
            }
            name.push(part).ok_or(Not::Name)?;
            (last, parts) = (part, parts.saturating_add(1));
        }
        let ours = OURS.iter().any(|ours| last.eq_ignore_ascii_case(ours));
        if ours {
            return Err(Not::Ours);
        }
        if parts < 2 || is_number(last) {
            return Err(Not::Name);
        }
        Ok(name)
    }

    /// One more part at its end. Nothing if it is none, or the name too long.
    pub(crate) fn push(&mut self, part: &[u8]) -> Option<()> {
        if part.is_empty() || part.len() > MOST_PART {
            return None;
        }
        let at = self.length.checked_sub(1)?;
        let end = at.checked_add(part.len())?;
        // And the nought after it.
        let to = self.bytes.get_mut(at..=end.checked_add(1)?)?;
        let (length, rest) = to.split_first_mut()?;
        *length = u8::try_from(part.len()).ok()?;
        for (to, from) in rest.iter_mut().zip(part) {
            *to = from.to_ascii_lowercase();
        }
        self.length = end.checked_add(2)?;
        Some(())
    }

    /// As it is in a message.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or(&[])
    }

    /// Whether it is this one, or below it.
    #[must_use]
    pub fn is_below(&self, above: &Name) -> bool {
        self.ends_in(above.bytes())
    }

    /// Whether only the network here can know it.
    #[must_use]
    pub fn is_at_home(&self) -> bool {
        AT_HOME.iter().any(|home| self.ends_in(home))
    }

    /// Whether it ends in these parts, and not in the middle of one.
    fn ends_in(&self, parts: &[u8]) -> bool {
        let mut rest = self.bytes();
        // Each turn takes a part off it.
        while let Some((length, after)) = rest.split_first() {
            if rest == parts {
                return true;
            }
            rest = after.get(usize::from(*length)..).unwrap_or(&[]);
        }
        false
    }
}

/// Whether this is a number, and so the whole an address of IPv4 in one of the
/// ways that somebody may read as one.
fn is_number(part: &[u8]) -> bool {
    let hex = part.strip_prefix(b"0x").or(part.strip_prefix(b"0X"));
    part.iter().all(u8::is_ascii_digit)
        || hex.is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
}
