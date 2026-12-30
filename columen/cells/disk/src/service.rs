//! The calls, over any disk.

use crate::calls::{
    DONE, FAILED, FLUSH, MAY_READ, MAY_WRITE, MOST_SECTORS, MOST_WORDS, READ, READ_ONLY, READ_TO,
    REFUSED, SIZE, WRITE, WRITE_FROM,
};
use crate::{Data, Do, Drive, Wrong, SECTOR, SECTOR_WORDS};
use columen_rt::badge::InstanceBadge;

/// The most words of a request, and of an answer.
pub const ROOM: usize = MOST_WORDS + 2;

/// A request, whose words are in the same place that the answer's come to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Request {
    /// Who asks.
    pub badge: u64,
    /// Which call.
    pub label: u16,
    /// How many words it came with.
    pub count: usize,
}

/// The memory that the driver shares with a client. It never looks there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct With {
    /// Whose, by its entry in the plan.
    pub entry: usize,
    /// How many bytes.
    pub bytes: u64,
}

impl With {
    /// Where so many sectors from this byte on are, if they all lie in it.
    fn place(self, count: u64, at: u64) -> Option<Data<'static>> {
        let sector = u64::try_from(SECTOR).ok()?;
        let bytes = count.checked_mul(sector).filter(|bytes| *bytes != 0)?;
        let end = at.checked_add(bytes)?;
        let fits = at.is_multiple_of(sector) && end <= self.bytes;
        let bytes = u32::try_from(bytes).ok()?;
        fits.then_some(Data::Shared { at, bytes })
    }
}

/// The answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Answer {
    /// How it went.
    pub label: u16,
    /// How many words it has.
    pub count: usize,
    /// Why the disk can't be relied on, if so: whoever drives it is to
    /// stop, and to leave this unanswered, so that whoever asked is known
    /// to whoever starts it again.
    pub ends: Option<Wrong>,
}

const NO: Answer = Answer {
    label: REFUSED,
    count: 0,
    ends: None,
};

/// Do what is asked, for whoever shares that, if anybody does. The words of the request are the first `count` of
/// `room`, and those of the answer the first of its count.
pub fn handle(
    disk: &mut impl Drive,
    (epoch, with): (u64, Option<With>),
    request: Request,
    room: &mut [u64; ROOM],
) -> Answer {
    let badge = InstanceBadge::from_raw(request.badge);
    let (reads, writes) = (badge.may(MAY_READ), badge.may(MAY_WRITE));
    let Some(words) = room.get(..request.count) else {
        return NO;
    };
    // Which sectors, if the disk has all of them.
    let sectors = |first: u64, count: u64| {
        let count = usize::try_from(count).ok()?;
        let end = first.checked_add(u64::try_from(count).ok()?)?;
        let fits = (1..=MOST_SECTORS).contains(&count) && end <= disk.sectors();
        fits.then_some((first, count.checked_mul(SECTOR_WORDS)?))
    };
    if let (READ_TO | WRITE_FROM, [first, count, at]) = (request.label, words) {
        let what = match request.label {
            READ_TO if reads => Do::Read,
            WRITE_FROM if writes && !disk.is_read_only() => Do::Write,
            _ => return NO,
        };
        let end = first.checked_add(*count);
        let all_there = end.is_some_and(|end| end <= disk.sectors());
        let mine = with.filter(|with| all_there && with.entry == badge.entry());
        let Some(data) = mine.and_then(|with| with.place(*count, *at)) else {
            return NO;
        };
        let done = disk.does(what, *first, data);
        return answer(epoch, room, done, 0);
    }
    let asked = match (request.label, words) {
        (SIZE, []) if reads || writes => {
            let only = if disk.is_read_only() { READ_ONLY } else { 0 };
            let is = [epoch, disk.sectors(), only];
            for (to, from) in room.iter_mut().zip(is) {
                *to = from;
            }
            return Answer {
                label: DONE,
                count: is.len(),
                ends: None,
            };
        }
        (READ, [first, count]) if reads => sectors(*first, *count).map(|s| (Do::Read, s)),
        (WRITE, [first, count, bytes @ ..]) if writes && !disk.is_read_only() => {
            let is = sectors(*first, *count).filter(|(_, words)| *words == bytes.len());
            is.map(|s| (Do::Write, s))
        }
        (FLUSH, []) if writes => Some((Do::Flush, (0, 0))),
        _ => None,
    };
    let Some((what, (first, count))) = asked else {
        return NO;
    };
    // The bytes of an answer come after one word, those of a request after
    // two.
    let from = if what == Do::Read { 1 } else { 2 };
    let bytes = room.get_mut(from..).and_then(|room| room.get_mut(..count));
    let Some(bytes) = bytes else {
        return NO;
    };
    let done = disk.does(what, first, Data::Here(bytes));
    let read = if what == Do::Read { count } else { 0 };
    answer(epoch, room, done, read)
}

/// The answer to what went like this, with so many words after the epoch
/// if it went well.
fn answer(epoch: u64, room: &mut [u64; ROOM], done: Result<(), Wrong>, words: usize) -> Answer {
    let [first, ..] = room;
    *first = epoch;
    let (label, words) = match done {
        Ok(()) => (DONE, words),
        Err(_) => (FAILED, 0),
    };
    Answer {
        label,
        count: words.saturating_add(1),
        ends: done.err().filter(|wrong| wrong.is_the_end()),
    }
}
