//! A segment's head: RFC 9293 §3.1, with the options of RFC 7323 and 2018.

/// The bytes of a head without options, and the most that one has.
pub const LEAST: usize = 20;
/// See [`LEAST`].
pub const MOST: usize = 60;
/// How many pieces one can name that came too early.
pub const MOST_PIECES: usize = 4;
/// What the window can at most be shifted by: RFC 7323, 2.3.
const MOST_SHIFT: u8 = 14;

const ENDS: u8 = 1;
const BEGINS: u8 = 2;
const RESETS: u8 = 4;
const PUSHES: u8 = 8;
const ANSWERS: u8 = 16;

const END: u8 = 0;
const NOTHING: u8 = 1;
const LONGEST: u8 = 2;
const SHIFT: u8 = 3;
const KNOWS_PIECES: u8 = 4;
const PIECES: u8 = 5;
const TIMES: u8 = 8;

/// What it says, but for its bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Segment {
    /// From which port.
    pub from: u16,
    /// And to which.
    pub to: u16,
    /// The number of its first byte.
    pub number: u32,
    /// The number of the byte that the sender wants next, if it says so.
    pub wants: Option<u32>,
    /// The sender's direction begins with this.
    pub begins: bool,
    /// And ends with it.
    pub ends: bool,
    /// The connection is none.
    pub resets: bool,
    /// Whoever reads it is not to wait for more.
    pub pushes: bool,
    /// How much more the sender takes, before it is shifted.
    pub window: u16,
    /// What stands behind.
    pub options: Options,
}

/// The options that are known here.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Options {
    /// The most bytes that the sender takes in one.
    pub longest: Option<u16>,
    /// By how much its window is shifted.
    pub shift: Option<u8>,
    /// It knows [`Options::pieces`].
    pub knows_pieces: bool,
    /// What came too early, the newest first.
    pub pieces: [Option<(u32, u32)>; MOST_PIECES],
    /// The sender's time, and the last one that it had of the other.
    pub times: Option<(u32, u32)>,
}

/// Writes one after the other.
struct Writer<'a> {
    to: &'a mut [u8; MOST],
    at: usize,
}

impl Writer<'_> {
    fn bytes(&mut self, bytes: &[u8]) -> Option<()> {
        let end = self.at.checked_add(bytes.len())?;
        self.to.get_mut(self.at..end)?.copy_from_slice(bytes);
        self.at = end;
        Some(())
    }
}

impl Segment {
    /// Write its head, with nought for the sum: how long it is. Nothing if
    /// there are more options than fit: with times three pieces do, and none
    /// beside what a beginning says.
    pub fn write(&self, to: &mut [u8; MOST]) -> Option<usize> {
        let mut to = Writer { to, at: LEAST };
        let Options {
            longest,
            shift,
            knows_pieces,
            pieces,
            times,
        } = self.options;
        if let Some(longest) = longest {
            let [high, low] = longest.to_be_bytes();
            to.bytes(&[LONGEST, 4, high, low])?;
        }
        if let Some(shift) = shift {
            to.bytes(&[NOTHING, SHIFT, 3, shift])?;
        }
        if knows_pieces {
            to.bytes(&[NOTHING, NOTHING, KNOWS_PIECES, 2])?;
        }
        if let Some((ours, theirs)) = times {
            to.bytes(&[NOTHING, NOTHING, TIMES, 10])?;
            to.bytes(&ours.to_be_bytes())?;
            to.bytes(&theirs.to_be_bytes())?;
        }
        let many = pieces.iter().flatten().count();
        if many != 0 {
            let length = u8::try_from(many.checked_mul(8)?.checked_add(2)?).ok()?;
            to.bytes(&[NOTHING, NOTHING, PIECES, length])?;
            for (from, end) in pieces.iter().flatten() {
                to.bytes(&from.to_be_bytes())?;
                to.bytes(&end.to_be_bytes())?;
            }
        }
        // All of these are as long as four bytes, or a multiple.
        let length = to.at;
        let words = u8::try_from(length.checked_div(4)?).ok()?;
        let flag = |is: bool, flag: u8| if is { flag } else { 0 };
        let flags = flag(self.ends, ENDS) | flag(self.begins, BEGINS);
        let flags = flags | flag(self.resets, RESETS) | flag(self.pushes, PUSHES);
        let flags = flags | flag(self.wants.is_some(), ANSWERS);
        to.at = 0;
        to.bytes(&self.from.to_be_bytes())?;
        to.bytes(&self.to.to_be_bytes())?;
        to.bytes(&self.number.to_be_bytes())?;
        to.bytes(&self.wants.unwrap_or(0).to_be_bytes())?;
        to.bytes(&[words.checked_shl(4)?, flags])?;
        to.bytes(&self.window.to_be_bytes())?;
        to.bytes(&[0; 4])?;
        Some(length)
    }

    /// What these bytes say, whose sum is right, and where its own begin.
    /// Nothing if they are too few.
    #[must_use]
    pub fn read(bytes: &[u8]) -> Option<(Segment, usize)> {
        let (head, _) = bytes.split_first_chunk::<LEAST>()?;
        let [f, g, t, u, a, b, c, d, w, x, y, z, words, flags, h, l, ..] = *head;
        let length = usize::from(words >> 4).checked_mul(4)?;
        let options = bytes.get(LEAST..length)?;
        let has = |flag: u8| flags & flag != 0;
        let segment = Segment {
            from: u16::from_be_bytes([f, g]),
            to: u16::from_be_bytes([t, u]),
            number: u32::from_be_bytes([a, b, c, d]),
            wants: has(ANSWERS).then_some(u32::from_be_bytes([w, x, y, z])),
            begins: has(BEGINS),
            ends: has(ENDS),
            resets: has(RESETS),
            pushes: has(PUSHES),
            window: u16::from_be_bytes([h, l]),
            options: Options::read(options),
        };
        Some((segment, length))
    }
}

impl Options {
    /// Those that are known, up to one that can't be: the rest is then
    /// nobody's. Of one that is there twice the last counts.
    fn read(mut rest: &[u8]) -> Options {
        let mut options = Options::default();
        while let Some((kind, after)) = rest.split_first() {
            if *kind == END {
                break;
            }
            if *kind == NOTHING {
                rest = after;
                continue;
            }
            let Some((length, _)) = after.split_first() else {
                break;
            };
            let length = usize::from(*length);
            let (Some(data), Some(next)) = (rest.get(2..length), rest.get(length..)) else {
                break;
            };
            rest = next;
            match (*kind, data) {
                (LONGEST, [high, low]) => {
                    options.longest = Some(u16::from_be_bytes([*high, *low]));
                }
                (SHIFT, [shift]) => options.shift = Some((*shift).min(MOST_SHIFT)),
                (KNOWS_PIECES, []) => options.knows_pieces = true,
                (TIMES, data) => {
                    if let ([ours, theirs], []) = data.as_chunks::<4>() {
                        let both = (u32::from_be_bytes(*ours), u32::from_be_bytes(*theirs));
                        options.times = Some(both);
                    }
                }
                (PIECES, data) => {
                    let (all, []) = data.as_chunks::<8>() else {
                        continue;
                    };
                    options.pieces = [None; MOST_PIECES];
                    for (to, piece) in options.pieces.iter_mut().zip(all) {
                        let [a, b, c, d, w, x, y, z] = *piece;
                        let from = u32::from_be_bytes([a, b, c, d]);
                        *to = Some((from, u32::from_be_bytes([w, x, y, z])));
                    }
                }
                _ => {}
            }
        }
        options
    }
}
