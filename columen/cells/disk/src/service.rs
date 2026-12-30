//! The calls, over any disk.

use crate::calls::{
    DONE, FAILED, FLUSH, MAY_READ, MAY_WRITE, MOST_SECTORS, MOST_WORDS, READ, READ_ONLY, REFUSED,
    SIZE, WRITE,
};
use crate::{Do, Drive, Wrong, SECTOR_WORDS};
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

/// Do what is asked. The words of the request are the first `count` of
/// `room`, and those of the answer the first of its count.
pub fn handle(
    disk: &mut impl Drive,
    epoch: u64,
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
    let done = disk.does(what, first, bytes);
    if let Some(word) = room.first_mut() {
        *word = epoch;
    }
    let (label, count) = match (done, what) {
        (Ok(()), Do::Read) => (DONE, count.saturating_add(1)),
        (Ok(()), _) => (DONE, 1),
        (Err(_), _) => (FAILED, 1),
    };
    Answer {
        label,
        count,
        ends: done.err().filter(|wrong| wrong.is_the_end()),
    }
}
