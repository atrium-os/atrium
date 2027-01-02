//! Messages of DNS (RFC 1035, 6891, 7873): a question is written, and what
//! comes back is read, from a copy that nobody else can change.

use crate::name::Name;
use columen_filter::address::Address;

/// How long an answer may be that is not to be cut on the way.
pub const LONGEST: usize = 1232;
/// The longest question that is written here.
pub const MOST_QUESTION: usize = 12 + 255 + 4 + 11 + 4 + 8 + 32;
/// The most addresses that are told.
pub const MOST_ADDRESSES: usize = 8;
/// How many names one may be another name for, in a row.
const MOST_OTHERS: usize = 8;

const FOUR: u16 = 1;
const SIX: u16 = 28;
const OTHER_NAME: u16 = 5;
const START_OF: u16 = 6;
const OPTIONS: u16 = 41;
const COOKIE: u16 = 10;
const INTERNET: u16 = 1;

/// A question, and its answer if this bit is set.
const ANSWER: u16 = 0x8000;
/// What kind of question it is: nought is the usual one.
const WHICH: u16 = 0x7800;
/// There was more.
const CUT: u16 = 0x0200;
/// The server is to ask others.
const ASK_ON: u16 = 0x0100;

const NO_SUCH_NAME: u16 = 3;
const ANOTHER_COOKIE: u16 = 23;

/// What is asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Addresses of IPv4.
    Four,
    /// Addresses of IPv6.
    Six,
}

impl Kind {
    const fn number(self) -> u16 {
        match self {
            Kind::Four => FOUR,
            Kind::Six => SIX,
        }
    }
}

/// What a server gave us to say again: 8 to 32 bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Theirs {
    bytes: [u8; 32],
    length: usize,
}

impl Theirs {
    fn of(from: &[u8]) -> Option<Theirs> {
        let mut bytes = [0; 32];
        if from.len() < 8 {
            return None;
        }
        bytes.get_mut(..from.len())?.copy_from_slice(from);
        Some(Theirs {
            bytes,
            length: from.len(),
        })
    }

    /// The bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.bytes.get(..self.length).unwrap_or(&[])
    }
}

/// A question as it is sent, and by which its answer is known.
#[derive(Clone, Copy, Debug)]
pub struct Question {
    /// Drawn by chance.
    pub number: u16,
    /// Whose addresses are wanted.
    pub name: Name,
    /// Of which kind.
    pub kind: Kind,
    /// Which of its letters are large, drawn by chance: a bit for each byte of
    /// the name.
    pub large: [u64; 4],
    /// What a server that knows cookies says again.
    pub ours: [u8; 8],
    /// What it gave us before, for it to have again.
    pub theirs: Option<Theirs>,
    /// This server did so before: an answer without it may be somebody else's.
    pub knows_cookies: bool,
}

/// What came, held against a question.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Came {
    /// It is not to this question, or damaged.
    Strange,
    /// It would be, but something is missing by which we know that.
    Less(Less, Answer),
    /// It is.
    Is(Answer),
}

/// What is missing in an answer that may be to our question.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Less {
    /// The letters of the name aren't as large as we sent them.
    pub letters: bool,
    /// It doesn't say our word again, and the server did before.
    pub cookie: bool,
}

/// An answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Answer {
    /// What it says.
    pub says: Says,
    /// What we are to say to the server the next time, if it knows cookies.
    pub theirs: Option<Theirs>,
}

/// What an answer says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Says {
    /// The name has these.
    Addresses(Addresses),
    /// There is no such name, or it has none of that kind, for so many
    /// seconds.
    Nothing(u32),
    /// There was more than fits.
    Cut,
    /// The server can't help.
    No,
    /// It wants the question again, with what it gave.
    Again,
}

/// The addresses of a name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Addresses {
    all: [Address; MOST_ADDRESSES],
    count: usize,
    /// How long they may be kept.
    pub seconds: u32,
}

impl Addresses {
    /// These, in their order, to be kept for so many seconds. Nothing if there
    /// are none, or too many.
    #[must_use]
    pub fn of(all: impl Iterator<Item = Address>, seconds: u32) -> Option<Addresses> {
        let mut these = Addresses {
            all: [Address(0); MOST_ADDRESSES],
            count: 0,
            seconds,
        };
        for address in all {
            *these.all.get_mut(these.count)? = address;
            these.count = these.count.saturating_add(1);
        }
        (these.count != 0).then_some(these)
    }

    /// In the order of the server. One at least.
    #[must_use]
    pub fn all(&self) -> &[Address] {
        self.all.get(..self.count).unwrap_or(&[])
    }
}

/// Writes into a place that is long enough, or says that it isn't.
struct Writer<'a> {
    to: &'a mut [u8],
    at: usize,
}

impl Writer<'_> {
    fn bytes(&mut self, bytes: &[u8]) -> Option<()> {
        let end = self.at.checked_add(bytes.len())?;
        self.to.get_mut(self.at..end)?.copy_from_slice(bytes);
        self.at = end;
        Some(())
    }

    fn numbers(&mut self, numbers: &[u16]) -> Option<()> {
        let mut all = numbers.iter();
        all.try_for_each(|number| self.bytes(&number.to_be_bytes()))
    }
}

impl Question {
    /// The name with its large letters: how it goes out.
    fn letters(&self) -> impl Iterator<Item = u8> + '_ {
        let bits = self.large.iter();
        let bits = bits.flat_map(|word| (0..u64::BITS).map(move |n| word >> n & 1 == 1));
        let bytes = self.name.bytes().iter().zip(bits);
        // The length of a part is below all letters.
        bytes.map(|(byte, large)| {
            if large {
                byte.to_ascii_uppercase()
            } else {
                *byte
            }
        })
    }

    /// Write it: how long it is.
    pub fn write(&self, to: &mut [u8; MOST_QUESTION]) -> Option<usize> {
        let mut to = Writer { to, at: 0 };
        to.numbers(&[self.number, ASK_ON, 1, 0, 0, 1])?;
        for byte in self.letters() {
            to.bytes(&[byte])?;
        }
        to.numbers(&[self.kind.number(), INTERNET])?;
        // We know the options, and take so much at once.
        let theirs = self.theirs.as_ref().map_or(&[][..], Theirs::bytes);
        let cookie = u16::try_from(theirs.len()).ok()?.checked_add(8)?;
        let longest = u16::try_from(LONGEST).ok()?;
        to.bytes(&[0])?;
        to.numbers(&[OPTIONS, longest, 0, 0, cookie.checked_add(4)?])?;
        to.numbers(&[COOKIE, cookie])?;
        to.bytes(&self.ours)?;
        to.bytes(theirs)?;
        Some(to.at)
    }

    /// What this is, which came from the server at the port that this question
    /// was sent from.
    #[must_use]
    pub fn read(&self, message: &[u8]) -> Came {
        self.reads(message).unwrap_or(Came::Strange)
    }

    fn reads(&self, message: &[u8]) -> Option<Came> {
        let mut from = Reader { message, at: 0 };
        let [number, flags, asked, answers, above, more] = [(); 6].map(|()| from.number());
        let (flags, answers, above) = (flags?, answers?, above?);
        if number? != self.number || flags & (ANSWER | WHICH) != ANSWER || asked? != 1 {
            return None;
        }
        // The name is written out, as nothing stands before it.
        let name = from.bytes(self.name.bytes().len())?;
        let is = name.iter().copied().eq(self.letters());
        if !name.eq_ignore_ascii_case(self.name.bytes()) {
            return None;
        }
        if (from.number()?, from.number()?) != (self.kind.number(), INTERNET) {
            return None;
        }
        let came = |answer: Answer| {
            let cookie = self.knows_cookies && answer.theirs.is_none();
            let letters = !is;
            if letters || cookie {
                Came::Less(Less { letters, cookie }, answer)
            } else {
                Came::Is(answer)
            }
        };

        // All of it is to be there, or none of it counts. But of one that was
        // cut the server may have left out what it likes.
        let first = from;
        let mut all = Records {
            from,
            left: [answers, above, more?],
        };
        let mut options = None;
        for record in all.by_ref() {
            let Some(record) = record else {
                if flags & CUT != 0 {
                    return Some(came(Answer {
                        says: Says::Cut,
                        theirs: None,
                    }));
                }
                return None;
            };
            if record.part == Part::More && record.kind == OPTIONS {
                // There is one at most.
                if options.is_some() || record.name != Name::ROOT {
                    return None;
                }
                options = Some(self.options(&record)?);
            }
        }
        if all.from.at != message.len() {
            return None;
        }
        let (high, theirs) = options.unwrap_or((0, None));
        let records = || {
            let (from, left) = (first, [answers, above, 0]);
            Records { from, left }.map_while(|record| record)
        };
        let says = match high << 4 | flags & 0xf {
            _ if flags & CUT != 0 => Says::Cut,
            is @ (0 | NO_SUCH_NAME) => self.says(is == 0, records)?,
            ANOTHER_COOKIE if theirs.is_some() => Says::Again,
            _ => Says::No,
        };
        Some(came(Answer { says, theirs }))
    }

    /// What the server says of itself: the high part of how it went, and its
    /// cookie.
    fn options(&self, record: &Record<'_>) -> Option<(u16, Option<Theirs>)> {
        let [high, ..] = record.seconds.to_be_bytes();
        let mut theirs = None;
        let mut from = Reader {
            message: record.data,
            at: 0,
        };
        while from.at < from.message.len() {
            let (which, length) = (from.number()?, from.number()?);
            let what = from.bytes(length.into())?;
            if which == COOKIE && theirs.is_none() {
                let (ours, rest) = what.split_first_chunk::<8>()?;
                if *ours != self.ours {
                    return None;
                }
                theirs = Some(Theirs::of(rest)?);
            }
        }
        Some((high.into(), theirs))
    }

    /// What its records say of the name.
    fn says<'m, R: Iterator<Item = Record<'m>>>(
        &self,
        is_there: bool,
        records: impl Fn() -> R,
    ) -> Option<Says> {
        let answers = || records().filter(|r| r.part == Part::Answer && r.class == INTERNET);
        let (mut name, mut seconds) = (self.name, u32::MAX);
        let mut others = 0usize;
        while let Some(other) = answers().find(|r| r.kind == OTHER_NAME && r.name == name) {
            others = others.saturating_add(1);
            if others > MOST_OTHERS {
                return Some(Says::No);
            }
            seconds = seconds.min(other.lasts());
            name = other.inner()?;
        }
        let mut found = Addresses {
            all: [Address(0); MOST_ADDRESSES],
            count: 0,
            seconds,
        };
        let its = answers().filter(|r| r.kind == self.kind.number() && r.name == name);
        for record in its.take_while(|_| is_there) {
            let address = match self.kind {
                Kind::Four => Address::four(record.data.try_into().ok()?),
                Kind::Six => Address::six(record.data.try_into().ok()?),
            };
            // One of IPv4 in the clothes of IPv6 is no address of a machine
            // that has IPv6.
            let wrong = address.is_nobody() || address.is_four() != (self.kind == Kind::Four);
            if let Some(to) = found.all.get_mut(found.count).filter(|_| !wrong) {
                *to = address;
                found.count = found.count.saturating_add(1);
                found.seconds = found.seconds.min(record.lasts());
            }
        }
        if found.count != 0 {
            return Some(Says::Addresses(found));
        }
        // How long that is so is said by whoever has the names around it.
        let mut above = records().filter(|r| r.part == Part::Above && r.class == INTERNET);
        let start = above.find(|r| r.kind == START_OF && name.is_below(&r.name));
        let lasts = match start {
            Some(start) => start.lasts().min(start.least()?),
            None => 0,
        };
        Some(Says::Nothing(lasts.min(seconds)))
    }
}

/// Reads on and on, and never beyond the end.
#[derive(Clone, Copy)]
struct Reader<'m> {
    message: &'m [u8],
    at: usize,
}

impl<'m> Reader<'m> {
    fn bytes(&mut self, many: usize) -> Option<&'m [u8]> {
        let end = self.at.checked_add(many)?;
        let bytes = self.message.get(self.at..end)?;
        self.at = end;
        Some(bytes)
    }

    fn number(&mut self) -> Option<u16> {
        let bytes = self.bytes(2)?;
        Some(u16::from_be_bytes(bytes.try_into().ok()?))
    }

    fn long(&mut self) -> Option<u32> {
        let bytes = self.bytes(4)?;
        Some(u32::from_be_bytes(bytes.try_into().ok()?))
    }

    /// A name, which may go on at an earlier place of the message. Each jump
    /// goes to before the last one, so they come to an end.
    fn name(&mut self) -> Option<Name> {
        let mut name = Name::ROOT;
        let mut from = *self;
        let (mut before, mut jumped) = (self.at, false);
        loop {
            let [length] = *from.bytes(1)? else {
                return None;
            };
            match (length >> 6, length & 0x3f) {
                (0, 0) => break,
                (0, long) => name.push(from.bytes(long.into())?)?,
                (3, high) => {
                    let [low] = *from.bytes(1)? else {
                        return None;
                    };
                    if !jumped {
                        (*self, jumped) = (from, true);
                    }
                    let to = usize::from(u16::from_be_bytes([high, low]));
                    if to >= before {
                        return None;
                    }
                    (from.at, before) = (to, to);
                }
                _ => return None,
            }
        }
        if !jumped {
            *self = from;
        }
        Some(name)
    }
}

/// Where a record stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Part {
    Answer,
    Above,
    More,
}

/// One thing that is said of a name.
#[derive(Clone, Copy)]
struct Record<'m> {
    part: Part,
    name: Name,
    kind: u16,
    class: u16,
    seconds: u32,
    data: &'m [u8],
    /// Where `data` begins, as a name in it may go on before it.
    at: Reader<'m>,
}

impl Record<'_> {
    /// For how long it is so: what can't be a time is none (RFC 2181, 8).
    fn lasts(&self) -> u32 {
        i32::try_from(self.seconds).map_or(0, i32::unsigned_abs)
    }

    /// The name that it is all about.
    fn inner(&self) -> Option<Name> {
        let mut from = self.at;
        let name = from.name()?;
        (from.at == self.at.at.checked_add(self.data.len())?).then_some(name)
    }

    /// The last number of the start of an area: how long nothing is nothing.
    fn least(&self) -> Option<u32> {
        let mut from = self.at;
        from.name()?;
        from.name()?;
        let numbers = [(); 5].map(|()| from.long());
        let end = self.at.at.checked_add(self.data.len())?;
        let [.., least] = numbers;
        least.filter(|_| from.at == end)
    }
}

/// The records from here on, so many in each part. One that isn't whole is
/// nothing, and the last.
struct Records<'m> {
    from: Reader<'m>,
    left: [u16; 3],
}

impl<'m> Records<'m> {
    fn one(&mut self, part: Part) -> Option<Record<'m>> {
        let from = &mut self.from;
        let name = from.name()?;
        let (kind, class, seconds) = (from.number()?, from.number()?, from.long()?);
        let length = from.number()?;
        let at = *from;
        let data = from.bytes(length.into())?;
        Some(Record {
            part,
            name,
            kind,
            class,
            seconds,
            data,
            at,
        })
    }
}

impl<'m> Iterator for Records<'m> {
    type Item = Option<Record<'m>>;

    fn next(&mut self) -> Option<Option<Record<'m>>> {
        let parts = [Part::Answer, Part::Above, Part::More];
        let mut left = self.left.iter_mut().zip(parts);
        let (left, part) = left.find(|(left, _)| **left != 0)?;
        *left = left.saturating_sub(1);
        let one = self.one(part);
        if one.is_none() {
            self.left = [0; 3];
        }
        Some(one)
    }
}
