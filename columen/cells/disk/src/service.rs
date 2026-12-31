//! The calls, over any disk.

use crate::areas::{Area, Areas, LAST};
use crate::calls::{
    place_of, DONE, FAILED, FLUSH, MAY_PLACE, MAY_READ, MAY_WRITE, MOST_SECTORS, MOST_WORDS, PLACE,
    READ, READ_ONLY, READ_TO, REFUSED, SIZE, WAITS, WRITE, WRITE_FROM,
};
use crate::{Data, Do, Drive, Wrong, SECTOR, SECTOR_WORDS};
use columen_rt::badge::InstanceBadge;

/// The most words of a request, and of an answer.
pub const ROOM: usize = MOST_WORDS + 2;
/// The most clients that it shares memory with.
pub const MOST_SHARED: usize = 4;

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
    /// Where so many sectors from this byte on are, if they all lie in it,
    /// which is this one of those there are.
    fn data(self, with: usize, count: u64, at: u64) -> Option<Data<'static>> {
        let sector = u64::try_from(SECTOR).ok()?;
        let bytes = count.checked_mul(sector).filter(|bytes| *bytes != 0)?;
        let end = at.checked_add(bytes)?;
        let fits = at.is_multiple_of(sector) && end <= self.bytes;
        let bytes = u32::try_from(bytes).ok()?;
        fits.then_some(Data::Shared { with, at, bytes })
    }
}

/// What the driver knows of its clients.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Clients {
    /// The epoch.
    pub epoch: u64,
    /// The memory that is shared with each, one entry once.
    pub with: [Option<With>; MOST_SHARED],
    /// The places that were said.
    pub areas: Areas,
}

/// The sectors that a client has.
enum Has {
    /// These.
    Area(Area),
    /// Nobody knows yet.
    Waits,
    /// None.
    Nothing,
}

impl Clients {
    /// Which sectors of this disk a client with these rights has.
    fn has(&self, disk: &impl Drive, rights: u32) -> Has {
        let all = Area {
            first: 0,
            count: disk.sectors(),
            writable: !disk.is_read_only(),
        };
        let places = rights & MAY_PLACE != 0;
        match usize::try_from(place_of(rights)) {
            // Nobody writes past those who have a place.
            Ok(0) => Has::Area(Area {
                writable: all.writable && !places && !self.areas.any(),
                ..all
            }),
            Ok(number @ 1..=LAST) if !places => match self.areas.at(number) {
                None => Has::Waits,
                Some(area) if area.count == 0 => Has::Nothing,
                Some(area) => Has::Area(Area {
                    writable: area.writable && all.writable,
                    ..area
                }),
            },
            _ => Has::Nothing,
        }
    }

    /// The first of these sectors on the disk, if a client with these
    /// rights and this area may read them.
    fn reads(&self, rights: u32, area: Area, first: u64, count: u64) -> Option<u64> {
        let first = area
            .on_disk(first, count)
            .filter(|_| rights & MAY_READ != 0)?;
        let asked = Area {
            first,
            count,
            writable: false,
        };
        let anothers = rights & MAY_PLACE != 0 && self.areas.meets(asked);
        (!anothers).then_some(first)
    }

    /// Likewise, if it may write them.
    fn writes(rights: u32, area: Area, first: u64, count: u64) -> Option<u64> {
        let may = rights & MAY_WRITE != 0 && area.writable;
        area.on_disk(first, count).filter(|_| may)
    }

    /// Somebody who may says this of a place.
    fn says(&mut self, sectors: u64, [number, first, count, writable]: [u64; 4]) -> Option<()> {
        let area = Area {
            first,
            count,
            writable: match writable {
                0 => false,
                1 => true,
                _ => return None,
            },
        };
        let number = usize::try_from(number).ok()?;
        self.areas.say(number, area, sectors).then_some(())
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

/// Do what is asked. The words of the request are the first `count` of
/// `room`, and those of the answer the first of its count.
pub fn handle(
    disk: &mut impl Drive,
    clients: &mut Clients,
    request: Request,
    room: &mut [u64; ROOM],
) -> Answer {
    let badge = InstanceBadge::from_raw(request.badge);
    let rights = badge.rights();
    let (reads, writes) = (badge.may(MAY_READ), badge.may(MAY_WRITE));
    let epoch = clients.epoch;
    let Some(words) = room.get(..request.count) else {
        return NO;
    };
    let may = badge.may(MAY_PLACE) && place_of(rights) == 0;
    if let (PLACE, &[number, first, count, writable, by]) = (request.label, words) {
        let words = [number, first, count, writable];
        if may && by != epoch {
            // It was meant for the disk as it was before. The answer says so.
            return answer(epoch, room, Ok(()), 0);
        }
        let said = may.then(|| clients.says(disk.sectors(), words));
        return match said {
            Some(Some(())) => answer(epoch, room, Ok(()), 0),
            _ => NO,
        };
    }
    let area = match clients.has(disk, rights) {
        Has::Area(area) => area,
        Has::Waits if reads || writes => return Answer { label: WAITS, ..NO },
        Has::Waits | Has::Nothing => return NO,
    };
    if let (READ_TO | WRITE_FROM, &[first, count, at]) = (request.label, words) {
        let (what, first) = match request.label {
            READ_TO => (Do::Read, clients.reads(rights, area, first, count)),
            _ => (Do::Write, Clients::writes(rights, area, first, count)),
        };
        let mut all = (0..).zip(clients.with);
        let mine =
            all.find_map(|(n, with)| Some((n, with?)).filter(|(_, w)| w.entry == badge.entry()));
        let data = mine.and_then(|(n, with)| with.data(n, count, at));
        let (Some(first), Some(data)) = (first, data) else {
            return NO;
        };
        let done = disk.does(what, first, data);
        return answer(epoch, room, done, 0);
    }
    // How many words so many sectors are, if one call can have them.
    let long = |count: u64| {
        let count = usize::try_from(count).ok()?;
        let few = count <= MOST_SECTORS;
        few.then(|| count.checked_mul(SECTOR_WORDS))?
    };
    let asked = match (request.label, words) {
        (SIZE, []) if reads || writes => {
            let only = if area.writable { 0 } else { READ_ONLY };
            let is = [epoch, area.count, only];
            for (to, from) in room.iter_mut().zip(is) {
                *to = from;
            }
            return Answer {
                label: DONE,
                count: is.len(),
                ends: None,
            };
        }
        (READ, [first, count]) => {
            let first = clients.reads(rights, area, *first, *count);
            first.zip(long(*count)).map(|s| (Do::Read, s))
        }
        (WRITE, [first, count, bytes @ ..]) => {
            let first = Clients::writes(rights, area, *first, *count);
            let words = long(*count).filter(|words| *words == bytes.len());
            first.zip(words).map(|s| (Do::Write, s))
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
