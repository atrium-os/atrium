//! The calls, over any file system. What a client may see and which files
//! are its own is decided here, once for all of them.

use crate::calls::*;
use crate::names::{is_name, names};
use crate::{damaged, words, Allowed, Damage, Facts, Held, How, Kind, Run, Volume, Wrong};
use columen_rt::badge::InstanceBadge;

/// How many files an instance may have open.
pub const MOST_OPEN: usize = 32;
/// How often a call may read from the disk.
pub const READS_A_CALL: u32 = 1024;
/// And one step of tending: others wait for it.
pub const READS_A_STEP: u32 = 256;
/// And all calls of a client in a second.
pub const READS_A_SECOND: u32 = 4096;

/// How many bytes are copied at a time on their way into a draft.
const PART: usize = 2048;

const _: () = assert!(MOST_WRITTEN <= PART);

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
    /// What was found damaged, for the log.
    pub damage: Option<Damage>,
}

/// The memory that the store shares with its clients, each with one of its
/// own. A client is named by its entry in the plan.
pub trait Shares {
    /// How many bytes this one's has: none if it has none.
    fn room(&self, entry: usize) -> u64;
    /// Put this there. It lies in it.
    fn put(&mut self, entry: usize, at: u64, what: Run<'_>);
    /// Copy what is there, which lies in it: once, since the client may
    /// change it at any time.
    fn take(&self, entry: usize, at: u64, into: &mut [u8]);
}

/// What a number stands for.
#[derive(Clone, Copy)]
enum What<N, D> {
    File(N),
    Draft(D),
    /// A draft of which something is lost.
    Lost,
}

#[derive(Clone, Copy)]
struct Open<N, D> {
    /// How many files had this place before: a number of one that was
    /// closed is never that of another.
    count: u64,
    what: Option<What<N, D>>,
}

/// What the store keeps for a client.
#[derive(Clone, Copy)]
pub struct Client<N, D> {
    /// The number of its instance.
    number: Option<u64>,
    open: [Open<N, D>; MOST_OPEN],
    /// The pen that it has, and the number of the draft that it is at.
    pen: Option<usize>,
    writes: Option<u64>,
    /// The second at hand, and how often its calls have read from the disk
    /// in it.
    since: u64,
    spent: u32,
    /// It was told that there are no free blocks, and what
    /// [`Volume::frees`] gave for it.
    full: Option<u64>,
}

impl<N: Copy, D: Copy> Client<N, D> {
    /// A place for a client.
    pub const NONE: Client<N, D> = Client {
        number: None,
        open: [const {
            Open {
                count: 0,
                what: None,
            }
        }; MOST_OPEN],
        pen: None,
        writes: None,
        since: 0,
        spent: 0,
        full: None,
    };

    /// How often it may read from the disk in this second.
    fn left(&mut self, now: u64, second: u64) -> u32 {
        if now.saturating_sub(self.since) >= second {
            self.since = now;
            self.spent = 0;
        }
        READS_A_SECOND.saturating_sub(self.spent)
    }

    /// What it has open.
    fn held(&self) -> impl Iterator<Item = Held<'_, N, D>> {
        self.open.iter().filter_map(|open| match &open.what {
            Some(What::File(node)) => Some(Held::Node(node)),
            Some(What::Draft(draft)) => Some(Held::Draft(draft)),
            Some(What::Lost) | None => None,
        })
    }

    /// What has this number.
    fn what(&mut self, number: u64) -> Option<&mut What<N, D>> {
        let index = usize::try_from(number & 0xff).ok()?.checked_sub(1)?;
        let open = self.open.get_mut(index)?;
        let same = open.count == number >> 8;
        open.what.as_mut().filter(|_| same)
    }

    /// Whether it may have one more open.
    fn has_room(&self) -> bool {
        self.open.iter().any(|open| open.what.is_none())
    }

    /// Open this. The answer: its number.
    fn opens(&mut self, what: What<N, D>) -> Option<u64> {
        let mut places = (1u64..).zip(self.open.iter_mut());
        let (index, open) = places.find(|(_, open)| open.what.is_none())?;
        open.count = open.count.saturating_add(1);
        open.what = Some(what);
        Some(open.count.checked_shl(8)? | index)
    }

    /// Whether there was one to close.
    fn closes(&mut self, number: u64) -> bool {
        let there = self.what(number).is_some();
        let index = usize::try_from(number & 0xff).unwrap_or(0);
        let place = index.checked_sub(1).and_then(|n| self.open.get_mut(n));
        if let Some(open) = place.filter(|_| there) {
            open.what = None;
        }
        there
    }
}

/// Why a request is not done.
enum No {
    Refused,
    Stale,
    Full,
    Wrong(Wrong),
}

impl From<Wrong> for No {
    fn from(wrong: Wrong) -> No {
        No::Wrong(wrong)
    }
}

/// What a store keeps besides its volume.
pub struct Service<'m, N, D> {
    /// Which instance of the store this is.
    epoch: u64,
    /// The directories that clients have for their own, by the number in
    /// their badges: paths from the volume's root, which is the empty one.
    places: &'static [&'static [u8]],
    clients: &'m mut [Client<N, D>],
    /// The counts of the time counter in a second.
    second: u64,
}

impl<'m, N: Copy, D: Copy> Service<'m, N, D> {
    /// A store of this epoch, for as many clients as there are places for.
    pub fn new(
        epoch: u64,
        places: &'static [&'static [u8]],
        clients: &'m mut [Client<N, D>],
        second: u64,
    ) -> Service<'m, N, D> {
        Service {
            epoch,
            places,
            clients,
            second,
        }
    }

    /// Do what is asked, at this time. The words of the request are the
    /// first `count` of `room`, and those of the answer the first of its
    /// count.
    pub fn handle<V: Volume<Node = N, Draft = D>>(
        &mut self,
        volume: &mut V,
        shares: &mut impl Shares,
        request: Request,
        now: u64,
        room: &mut [u64; ROOM],
    ) -> Answer {
        let done = self.does(volume, shares, request, now, room);
        let [first, ..] = room;
        let mut damage = None;
        let label = match done {
            Ok(count) => {
                *first = self.epoch;
                return Answer {
                    label: DONE,
                    count,
                    damage,
                };
            }
            Err(No::Refused) => {
                return Answer {
                    label: REFUSED,
                    count: 0,
                    damage,
                }
            }
            Err(No::Stale) => STALE,
            Err(No::Full) => FULL,
            Err(No::Wrong(Wrong::Nothing)) => NOTHING,
            Err(No::Wrong(Wrong::NotThat)) => NOT_THAT,
            Err(No::Wrong(Wrong::Failed)) => FAILED,
            Err(No::Wrong(Wrong::TooMuch)) => TOO_MUCH,
            Err(No::Wrong(Wrong::NoRoom | Wrong::NoBlocks)) => NO_ROOM,
            Err(No::Wrong(Wrong::Later)) => LATER,
            Err(No::Wrong(Wrong::Fixed)) => READ_ONLY,
            Err(No::Wrong(Wrong::There)) => THERE,
            Err(No::Wrong(Wrong::Changed)) => CHANGED,
            Err(No::Wrong(Wrong::NotEmpty)) => NOT_EMPTY,
            Err(No::Wrong(Wrong::Unsure(why))) => {
                damage = Some(why);
                FAILED
            }
            Err(No::Wrong(Wrong::ReadOnly(why))) => {
                damage = Some(why);
                READ_ONLY
            }
            Err(No::Wrong(Wrong::Damaged(what))) => {
                volume.doubts();
                damage = Some(what);
                DAMAGED
            }
        };
        *first = self.epoch;
        Answer {
            label,
            count: 1,
            damage,
        }
    }

    /// Which row is this instance's. An entry has one: that of its newest
    /// instance that has called. The answer has the pen that the one before
    /// it had.
    fn row(&mut self, badge: InstanceBadge, now: u64) -> Result<(usize, Option<usize>), No> {
        let number = badge.number();
        let entry = |number| InstanceBadge::from_raw(number).entry();
        let theirs = |client: &Client<N, D>| {
            let has = client.number.map(entry);
            has == Some(badge.entry())
        };
        let index = self.clients.iter().position(theirs);
        let free = || self.clients.iter().position(|c| c.number.is_none());
        let index = index.or_else(free).ok_or(No::Full)?;
        let client = self.clients.get_mut(index).ok_or(No::Full)?;
        // The start's number is above the entry's.
        if client.number.is_some_and(|has| has > number) {
            return Err(No::Refused);
        }
        if client.number.is_none() {
            client.since = now;
        }
        let mut pen = None;
        if client.number != Some(number) {
            client.number = Some(number);
            for open in &mut client.open {
                open.what = None;
            }
            client.writes = None;
            client.full = None;
            pen = client.pen.take();
        }
        Ok((index, pen))
    }

    /// The answer: how many words it has.
    fn does<V: Volume<Node = N, Draft = D>>(
        &mut self,
        volume: &mut V,
        shares: &mut impl Shares,
        request: Request,
        now: u64,
        room: &mut [u64; ROOM],
    ) -> Result<usize, No> {
        let badge = InstanceBadge::from_raw(request.badge);
        if request.label == TEND {
            return self.tends(volume, badge, request.count, now, room);
        }
        if !badge.may(MAY_READ) {
            return Err(No::Refused);
        }
        let place = self.places.get(place(badge.rights()));
        let place = place.ok_or(No::Refused)?;
        let (second, epoch) = (self.second, self.epoch);
        let (row, left) = self.row(badge, now)?;
        if let Some(pen) = left {
            volume.drops(pen);
        }
        let has = |pen: &usize| self.clients.iter().any(|client| client.pen == Some(*pen));
        let pen = (0..volume.pens()).find(|pen| !has(pen));
        let client = self.clients.get_mut(row).ok_or(No::Full)?;
        let left = client.left(now, second);
        volume.begins(Allowed {
            reads: left.min(READS_A_CALL),
            until: now.saturating_add(second / 2),
        });
        let one = One {
            epoch,
            entry: badge.entry(),
            place,
            places: self.places,
            writes: badge.may(MAY_WRITE),
            pen,
            client,
            volume,
        };
        let done = one.does(shares, request, room);
        match done {
            Err(No::Wrong(Wrong::NoBlocks)) => Err(self.frees(volume, row, now)),
            Ok(_) | Err(No::Wrong(Wrong::NoRoom)) => {
                if let Some(client) = self.clients.get_mut(row) {
                    client.full = None;
                }
                done
            }
            _ => done,
        }
    }

    /// This client's call found no free blocks. It pays for one step of
    /// freeing some, and asks again, until all is free that nobody needed
    /// when it was first told so. The answer: what it is told.
    fn frees<V: Volume<Node = N, Draft = D>>(
        &mut self,
        volume: &mut V,
        row: usize,
        now: u64,
    ) -> No {
        let second = self.second;
        let Some(client) = self.clients.get_mut(row) else {
            return No::Full;
        };
        if client.left(now, second) < READS_A_STEP {
            return Wrong::TooMuch.into();
        }
        let since = client.full;
        volume.begins(Allowed {
            reads: READS_A_STEP,
            until: now.saturating_add(second / 2),
        });
        let next = volume.frees(since, self.clients.iter().flat_map(Client::held));
        if let Some(client) = self.clients.get_mut(row) {
            client.spent = client.spent.saturating_add(volume.reads());
            if let Ok(next) = next {
                client.full = next;
            }
        }
        No::Wrong(match next {
            Ok(Some(_)) => Wrong::Later,
            Ok(None) => Wrong::NoBlocks,
            Err(wrong) => wrong,
        })
    }

    /// One step of freeing what nobody has.
    fn tends<V: Volume<Node = N, Draft = D>>(
        &mut self,
        volume: &mut V,
        badge: InstanceBadge,
        count: usize,
        now: u64,
        room: &mut [u64; ROOM],
    ) -> Result<usize, No> {
        if !badge.may(MAY_TEND) || count != 0 {
            return Err(No::Refused);
        }
        let second = self.second;
        let (row, pen) = self.row(badge, now)?;
        if let Some(pen) = pen {
            volume.drops(pen);
        }
        let client = self.clients.get_mut(row).ok_or(No::Full)?;
        if client.left(now, second) < READS_A_STEP {
            return Err(Wrong::TooMuch.into());
        }
        volume.begins(Allowed {
            reads: READS_A_STEP,
            until: now.saturating_add(second / 2),
        });
        let more = volume.tends(self.clients.iter().flat_map(Client::held));
        if let Some(client) = self.clients.get_mut(row) {
            client.spent = client.spent.saturating_add(volume.reads());
        }
        if let Some([word, free]) = room.get_mut(1..3) {
            (*word, *free) = (more?.into(), volume.room());
        }
        Ok(3)
    }
}

/// One call.
struct One<'c, V: Volume> {
    epoch: u64,
    entry: usize,
    place: &'static [u8],
    places: &'static [&'static [u8]],
    /// Whether it may.
    writes: bool,
    /// A pen that nobody has.
    pen: Option<usize>,
    client: &'c mut Client<V::Node, V::Draft>,
    volume: &'c mut V,
}

impl<V: Volume> One<'_, V> {
    fn does(
        mut self,
        shares: &mut impl Shares,
        request: Request,
        room: &mut [u64; ROOM],
    ) -> Result<usize, No> {
        let done = self.asked(shares, request, room);
        let spent = self.client.spent.saturating_add(self.volume.reads());
        self.client.spent = spent;
        done
    }

    fn asked(
        &mut self,
        shares: &mut impl Shares,
        request: Request,
        room: &mut [u64; ROOM],
    ) -> Result<usize, No> {
        let words = room.get(..request.count).ok_or(No::Refused)?;
        match (request.label, words) {
            (FIND, [epoch, directory, length, path @ ..]) => {
                let mut bytes = [0u8; MOST_PATH];
                let names = names(path_of(path, *length, &mut bytes)?).ok_or(No::Refused)?;
                let mut node = self.node(*epoch, *directory)?;
                if !self.client.has_room() {
                    return Err(No::Full);
                }
                for name in names {
                    node = self.child(&node, name)?;
                }
                let facts = self.volume.facts(&node);
                let number = self.client.opens(What::File(node)).ok_or(No::Full)?;
                Ok(says(room, &[number], facts))
            }
            (IS, [epoch, file]) => {
                let node = self.node(*epoch, *file)?;
                Ok(says(room, &[], self.volume.facts(&node)))
            }
            (READ, [epoch, file, from, count]) => {
                let node = self.node(*epoch, *file)?;
                let (from, count) = (*from, *count);
                let most = u64::try_from(MOST_BYTES).unwrap_or(0);
                room.fill(0);
                let bytes = room.get_mut(2..).ok_or(No::Refused)?;
                let done = self.reads(&node, from, count.min(most), |at, run| {
                    // What it is not put into are noughts already.
                    if let (Run::Bytes(run), Ok(at)) = (run, usize::try_from(at)) {
                        // It fits: no more than `most` was asked for.
                        let _ = words::put(bytes, at, run);
                    }
                })?;
                if let Some(word) = room.get_mut(1) {
                    *word = done;
                }
                let words = usize::try_from(done.div_ceil(8)).unwrap_or(0);
                Ok(words.saturating_add(2))
            }
            (READ_TO, [epoch, file, from, count, at]) => {
                let (from, count, begin) = (*from, *count, *at);
                let end = begin.checked_add(count);
                if end.is_none_or(|end| end > shares.room(self.entry)) {
                    return Err(No::Refused);
                }
                let node = self.node(*epoch, *file)?;
                let entry = self.entry;
                let done = self.reads(&node, from, count, |at, run| {
                    shares.put(entry, begin.saturating_add(at), run);
                })?;
                if let Some(word) = room.get_mut(1) {
                    *word = done;
                }
                Ok(2)
            }
            (LIST, [epoch, directory, first, second]) => {
                let from = [*first, *second];
                let node = self.node(*epoch, *directory)?;
                self.lists(&node, from, room)
            }
            (CLOSE, [epoch, file]) => {
                if *epoch != self.epoch {
                    return Err(No::Stale);
                }
                self.closes(*file).then_some(1).ok_or(No::Refused)
            }
            _ if self.writes => self.changes(shares, request, room),
            _ => Err(No::Refused),
        }
    }

    /// The calls of those who may write.
    fn changes(
        &mut self,
        shares: &impl Shares,
        request: Request,
        room: &mut [u64; ROOM],
    ) -> Result<usize, No> {
        let words = room.get(..request.count).ok_or(No::Refused)?;
        let mut bytes = [0; PART];
        match (request.label, words) {
            (DRAFT, [epoch, file]) => {
                let file = match *file {
                    OWN => None,
                    file => match self.what(*epoch, file)? {
                        What::File(node) => Some(node),
                        _ => return Err(Wrong::NotThat.into()),
                    },
                };
                if !self.client.has_room() {
                    return Err(No::Full);
                }
                let draft = self.volume.drafts(file.as_ref())?;
                let number = self.client.opens(What::Draft(draft)).ok_or(No::Full)?;
                if let Some(word) = room.get_mut(1) {
                    *word = number;
                }
                Ok(2)
            }
            (WRITE, [epoch, draft, at, length, all @ ..]) => {
                let length = usize::try_from(*length).map_err(|_| No::Refused)?;
                let to = bytes.get_mut(..length).ok_or(No::Refused)?;
                if length == 0 || all.len() != length.div_ceil(8) || !words::take(all, to) {
                    return Err(No::Refused);
                }
                let (epoch, draft, at) = (*epoch, *draft, *at);
                let (pen, mut has) = self.pen(epoch, draft)?;
                let done = self.volume.writes(pen, &mut has, at, to);
                self.now(draft, has);
                if let Some(word) = room.get_mut(1) {
                    *word = u64::try_from(done?).unwrap_or(0);
                }
                Ok(2)
            }
            (WRITE_FROM, [epoch, draft, at, count, from]) => {
                let (at, count, from) = (*at, *count, *from);
                let end = from.checked_add(count);
                let good = count != 0 && at.checked_add(count).is_some();
                if !good || end.is_none_or(|end| end > shares.room(self.entry)) {
                    return Err(No::Refused);
                }
                let draft = *draft;
                let (pen, mut has) = self.pen(*epoch, draft)?;
                let mut done = 0u64;
                let mut wrong = None;
                while done < count {
                    let left = usize::try_from(count.saturating_sub(done)).unwrap_or(PART);
                    let part = bytes.get_mut(..left.min(PART)).ok_or(No::Refused)?;
                    shares.take(self.entry, from.saturating_add(done), part);
                    let at = at.saturating_add(done);
                    match self.volume.writes(pen, &mut has, at, part) {
                        Ok(now) if now != 0 => {
                            done = done.saturating_add(u64::try_from(now).unwrap_or(0));
                        }
                        Ok(_) => wrong = Some(Wrong::Failed),
                        Err(is) => wrong = Some(is),
                    }
                    if wrong.is_some() {
                        break;
                    }
                }
                self.now(draft, has);
                // Whoever asks for the rest is told what is wrong.
                if let Some(wrong) = wrong.filter(|_| done == 0) {
                    return Err(wrong.into());
                }
                if let Some(word) = room.get_mut(1) {
                    *word = done;
                }
                Ok(2)
            }
            (CUT, [epoch, draft, size]) => {
                let (pen, mut has) = self.pen(*epoch, *draft)?;
                let done = self.volume.cuts(pen, &mut has, *size);
                self.now(*draft, has);
                done?;
                Ok(1)
            }
            (KEEP, [epoch, draft, directory, how, time, runs, length, path @ ..]) => {
                let (how, draft) = (self::how(*how)?, *draft);
                let runs = match *runs {
                    0 => false,
                    RUNS => true,
                    _ => return Err(No::Refused),
                };
                let mut to = [0; MOST_PATH];
                let path = path_of(path, *length, &mut to)?;
                let (above, name) = self.name(*epoch, *directory, path)?;
                let (pen, mut has) = self.pen(*epoch, draft)?;
                let name = (&above, name);
                let done = self.volume.keeps(pen, &mut has, name, how, runs, *time);
                self.now(draft, has);
                Ok(says(room, &[], done?))
            }
            (MAKE_DIRECTORY | REMOVE, [epoch, directory, time, length, path @ ..]) => {
                let mut to = [0; MOST_PATH];
                let path = path_of(path, *length, &mut to)?;
                let (above, name) = self.name(*epoch, *directory, path)?;
                if request.label == REMOVE {
                    self.volume.removes((&above, name), *time)?;
                } else {
                    self.volume.makes_directory((&above, name), *time)?;
                }
                Ok(1)
            }
            (MOVE, [epoch, from, to, how, time, first, second, paths @ ..]) => {
                let how = self::how(*how)?;
                if how == How::Same {
                    return Err(No::Refused);
                }
                let words = usize::try_from(first.div_ceil(8)).ok();
                let paths = words.and_then(|words| paths.split_at_checked(words));
                let (one, other) = paths.ok_or(No::Refused)?;
                let (mut a, mut b) = ([0; MOST_PATH], [0; MOST_PATH]);
                let one = path_of(one, *first, &mut a)?;
                let other = path_of(other, *second, &mut b)?;
                let (above, name) = self.name(*epoch, *from, one)?;
                let (to, new) = self.name(*epoch, *to, other)?;
                self.volume.moves((&above, name), (&to, new), how, *time)?;
                Ok(1)
            }
            _ => Err(No::Refused),
        }
    }

    /// The directory that a path's last name is in, and that name, which is
    /// to be changed there.
    fn name<'p>(
        &mut self,
        epoch: u64,
        directory: u64,
        path: &'p [u8],
    ) -> Result<(V::Node, &'p [u8]), No> {
        let mut names = names(path).ok_or(No::Refused)?;
        let mut node = self.node(epoch, directory)?;
        let mut last = names.next().ok_or(No::Refused)?;
        for name in names {
            node = self.child(&node, last)?;
            last = name;
        }
        if self.volume.facts(&node).kind != Kind::Directory {
            return Err(Wrong::NotThat.into());
        }
        if self.is_on_the_way(&node, last)? {
            return Err(No::Refused);
        }
        Ok((node, last))
    }

    /// Whether this name in this directory, there or not, is on the way to
    /// anybody's own directory. Whoever changed that would have somebody
    /// else find other files than their own.
    fn is_on_the_way(&mut self, directory: &V::Node, name: &[u8]) -> Result<bool, No> {
        for place in self.places.iter().filter(|place| !place.is_empty()) {
            let mut node = self.volume.root()?;
            for has in names(place).ok_or(No::Refused)? {
                if self.volume.is_like(has, name) && self.volume.is_same(&node, directory) {
                    return Ok(true);
                }
                if self.volume.facts(&node).kind != Kind::Directory {
                    break;
                }
                node = match self.volume.child(&node, has) {
                    Ok(node) => node,
                    Err(Wrong::Nothing) => break,
                    Err(wrong) => return Err(wrong.into()),
                };
            }
        }
        Ok(false)
    }

    /// The client's pen, with nothing in it but of this draft; and the
    /// draft.
    fn pen(&mut self, epoch: u64, number: u64) -> Result<(usize, V::Draft), No> {
        let draft = match self.what(epoch, number)? {
            What::Draft(draft) => draft,
            What::File(_) => return Err(Wrong::NotThat.into()),
            What::Lost => return Err(Wrong::Failed.into()),
        };
        let pen = match self.client.pen {
            Some(pen) => pen,
            None => self.pen.ok_or(No::Full)?,
        };
        if self.client.writes != Some(number) {
            self.rests()?;
        }
        self.client.pen = Some(pen);
        self.client.writes = Some(number);
        Ok((pen, draft))
    }

    /// Have what the pen has in its draft. If that can't be, for the disk
    /// has failed, that draft is lost and not in the way of another.
    fn rests(&mut self) -> Result<(), No> {
        let (Some(pen), Some(number)) = (self.client.pen, self.client.writes) else {
            return Ok(());
        };
        if let Some(What::Draft(draft)) = self.client.what(number).copied() {
            let mut draft = draft;
            let done = self.volume.rests(pen, &mut draft);
            self.now(number, draft);
            match done {
                Ok(_) => {}
                Err(Wrong::Failed | Wrong::Unsure(_)) => {
                    if let Some(what) = self.client.what(number) {
                        *what = What::Lost;
                    }
                }
                Err(wrong) => return Err(wrong.into()),
            }
        }
        self.volume.drops(pen);
        self.client.writes = None;
        Ok(())
    }

    /// The draft of this number is this now.
    fn now(&mut self, number: u64, draft: V::Draft) {
        if let Some(what) = self.client.what(number) {
            *what = What::Draft(draft);
        }
    }

    /// Whether there was one to close. With the last draft goes the pen.
    fn closes(&mut self, number: u64) -> bool {
        if !self.client.closes(number) {
            return false;
        }
        let Some(pen) = self.client.pen else {
            return true;
        };
        if self.client.writes == Some(number) {
            self.volume.drops(pen);
            self.client.writes = None;
        }
        let is_draft = |open: &Open<_, _>| matches!(open.what, Some(What::Draft(_)));
        if !self.client.open.iter().any(is_draft) {
            self.volume.drops(pen);
            self.client.pen = None;
        }
        true
    }

    fn what(&mut self, epoch: u64, number: u64) -> Result<What<V::Node, V::Draft>, No> {
        if epoch != self.epoch {
            return Err(No::Stale);
        }
        self.client.what(number).copied().ok_or(No::Refused)
    }

    /// What this number is of the client's.
    fn node(&mut self, epoch: u64, number: u64) -> Result<V::Node, No> {
        if number == OWN {
            let mut node = self.volume.root()?;
            if !self.place.is_empty() {
                for name in names(self.place).ok_or(No::Refused)? {
                    node = self.child(&node, name)?;
                }
            }
            let is = self.volume.facts(&node).kind;
            return match is {
                Kind::Directory => Ok(node),
                _ => Err(Wrong::NotThat.into()),
            };
        }
        match self.what(epoch, number)? {
            What::File(node) => Ok(node),
            What::Lost => Err(Wrong::Failed.into()),
            What::Draft(_) => {
                // It is read as whoever writes it has it.
                let (pen, mut draft) = self.pen(epoch, number)?;
                let node = self.volume.rests(pen, &mut draft);
                self.now(number, draft);
                Ok(node?)
            }
        }
    }

    /// One name further. A link is no directory.
    fn child(&mut self, node: &V::Node, name: &[u8]) -> Result<V::Node, No> {
        if self.volume.facts(node).kind != Kind::Directory {
            return Err(Wrong::NotThat.into());
        }
        Ok(self.volume.child(node, name)?)
    }

    /// Put so many bytes of a file from this one on, each run with where it
    /// begins. The answer: how many there were. If something is wrong
    /// behind the first of them, whoever asks for what follows is told.
    fn reads(
        &mut self,
        node: &V::Node,
        from: u64,
        count: u64,
        mut put: impl FnMut(u64, Run<'_>),
    ) -> Result<u64, No> {
        let facts = self.volume.facts(node);
        if !matches!(facts.kind, Kind::File | Kind::Link) {
            return Err(Wrong::NotThat.into());
        }
        if count == 0 {
            return Err(No::Refused);
        }
        let count = count.min(facts.size.saturating_sub(from));
        let mut done = 0u64;
        while done < count {
            let at = from.saturating_add(done);
            let left = count.saturating_sub(done);
            let (run, length) = match self.volume.read(node, at) {
                Ok(Run::Bytes(bytes)) => {
                    let most = usize::try_from(left).unwrap_or(usize::MAX);
                    let bytes = bytes.get(..most).unwrap_or(bytes);
                    let length = u64::try_from(bytes.len()).unwrap_or(0);
                    (Run::Bytes(bytes), length)
                }
                Ok(Run::Noughts(there)) => {
                    let length = there.min(left);
                    (Run::Noughts(length), length)
                }
                Err(_) if done != 0 => break,
                Err(wrong) => return Err(wrong.into()),
            };
            if length == 0 {
                return Err(damaged("a file that ends too early", at).into());
            }
            put(done, run);
            done = done.saturating_add(length);
        }
        Ok(done)
    }

    /// The names from there on, as many as one answer has room for.
    fn lists(
        &mut self,
        node: &V::Node,
        mut from: [u64; 2],
        room: &mut [u64; ROOM],
    ) -> Result<usize, No> {
        if self.volume.facts(node).kind != Kind::Directory {
            return Err(Wrong::NotThat.into());
        }
        room.fill(0);
        let (mut count, mut used, mut bad) = (0u64, 0usize, false);
        let mut done = Ok(());
        if from != END {
            let names = room.get_mut(4..).ok_or(No::Refused)?;
            done = self.volume.list(node, &mut from, |name| {
                // What is on the disk is held to the same rule as what a
                // client says, which may make a path of it.
                bad = !is_name(name);
                let end = used.saturating_add(name.len()).saturating_add(1);
                let length = u8::try_from(name.len());
                let (false, Ok(length)) = (bad || end > MOST_NAMES, length) else {
                    return false;
                };
                let fits = words::put(names, used, &[length])
                    && words::put(names, used.saturating_add(1), name);
                used = end;
                count = count.saturating_add(1);
                fits
            });
        }
        if bad && done.is_ok() {
            done = Err(damaged("a name that is none", from[0]));
        }
        if count == 0 {
            done?;
            if from != END {
                return Err(damaged("a directory that does not go on", from[0]).into());
            }
        }
        let head = [self.epoch, from[0], from[1], count];
        for (to, word) in room.iter_mut().zip(head) {
            *to = word;
        }
        Ok(used.div_ceil(8).saturating_add(4))
    }
}

/// The path of so many bytes that is all of these words.
fn path_of<'p>(words: &[u64], length: u64, to: &'p mut [u8]) -> Result<&'p [u8], No> {
    let length = usize::try_from(length).map_err(|_| No::Refused)?;
    let to = to.get_mut(..length).ok_or(No::Refused)?;
    let good = words.len() == length.div_ceil(8) && words::take(words, to);
    good.then_some(&*to).ok_or(No::Refused)
}

fn how(word: u64) -> Result<How, No> {
    match word {
        NEW => Ok(How::New),
        ANY => Ok(How::Any),
        SAME => Ok(How::Same),
        _ => Err(No::Refused),
    }
}

/// The words of what something is, behind the epoch and these. How many
/// that are.
fn says(room: &mut [u64; ROOM], before: &[u64], facts: Facts) -> usize {
    let kind = match facts.kind {
        Kind::File => FILE,
        Kind::Directory => DIRECTORY,
        Kind::Link => LINK,
        Kind::Other => OTHER,
    };
    let runs = if facts.runs { RUNS } else { 0 };
    let is = [kind, facts.size, facts.changed, runs];
    let all = before.iter().copied().chain(is);
    for (to, word) in room.iter_mut().skip(1).zip(all) {
        *to = word;
    }
    before.len().saturating_add(is.len()).saturating_add(1)
}

const _: () = assert!(BEGINNING[0] == 0 && MOST_OPEN < 0xff);
