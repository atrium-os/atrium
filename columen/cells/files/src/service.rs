//! The calls, over any file system. What a client may see and which files
//! are its own is decided here, once for all of them.

use crate::calls::{
    place, BEGINNING, CHANGED, CLOSE, DAMAGED, DIRECTORY, DONE, END, FAILED, FILE, FIND, FULL, IS,
    LATER, LINK, LIST, MAY_READ, MOST_BYTES, MOST_NAMES, MOST_PATH, NOTHING, NOT_EMPTY, NOT_THAT,
    NO_ROOM, OTHER, OWN, READ, READ_ONLY, READ_TO, REFUSED, ROOM, RUNS, STALE, THERE, TOO_MUCH,
};
use crate::names::{is_name, names};
use crate::{damaged, words, Allowed, Damage, Facts, Kind, Run, Volume, Wrong};
use columen_rt::badge::InstanceBadge;

/// How many files an instance may have open.
pub const MOST_OPEN: usize = 32;
/// How often a call may read from the disk.
pub const READS_A_CALL: u32 = 1024;
/// And all calls of a client in a second.
pub const READS_A_SECOND: u32 = 4096;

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
}

#[derive(Clone, Copy)]
struct Open<N> {
    /// How many files had this place before: a number of one that was
    /// closed is never that of another.
    count: u64,
    node: Option<N>,
}

/// What the store keeps for a client.
#[derive(Clone, Copy)]
pub struct Client<N> {
    /// The number of its instance.
    number: Option<u64>,
    open: [Open<N>; MOST_OPEN],
    /// The second at hand, and how often its calls have read from the disk
    /// in it.
    since: u64,
    spent: u32,
}

impl<N: Copy> Client<N> {
    /// A place for a client.
    pub const NONE: Client<N> = Client {
        number: None,
        open: [const {
            Open {
                count: 0,
                node: None,
            }
        }; MOST_OPEN],
        since: 0,
        spent: 0,
    };

    /// The file of this number.
    fn file(&self, number: u64) -> Option<&N> {
        let index = usize::try_from(number & 0xff).ok()?.checked_sub(1)?;
        let open = self.open.get(index)?;
        let same = open.count == number >> 8;
        open.node.as_ref().filter(|_| same)
    }

    /// Whether it may have one more open.
    fn has_room(&self) -> bool {
        self.open.iter().any(|open| open.node.is_none())
    }

    /// Open this. The answer: its number.
    fn opens(&mut self, node: N) -> Option<u64> {
        let mut places = (1u64..).zip(self.open.iter_mut());
        let (index, open) = places.find(|(_, open)| open.node.is_none())?;
        open.count = open.count.saturating_add(1);
        open.node = Some(node);
        Some(open.count.checked_shl(8)? | index)
    }

    /// Whether there was one to close.
    fn closes(&mut self, number: u64) -> bool {
        let there = self.file(number).is_some();
        let index = usize::try_from(number & 0xff).unwrap_or(0);
        let place = index.checked_sub(1).and_then(|n| self.open.get_mut(n));
        if let Some(open) = place.filter(|_| there) {
            open.node = None;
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
pub struct Service<'m, N> {
    /// Which instance of the store this is.
    epoch: u64,
    /// The directories that clients have for their own, by the number in
    /// their badges: paths from the volume's root, which is the empty one.
    places: &'static [&'static [u8]],
    clients: &'m mut [Client<N>],
    /// The counts of the time counter in a second.
    second: u64,
}

impl<'m, N: Copy> Service<'m, N> {
    /// A store of this epoch, for as many clients as there are places for.
    pub fn new(
        epoch: u64,
        places: &'static [&'static [u8]],
        clients: &'m mut [Client<N>],
        second: u64,
    ) -> Service<'m, N> {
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
    pub fn handle<V: Volume<Node = N>>(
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
            Err(No::Wrong(Wrong::NoRoom)) => NO_ROOM,
            Err(No::Wrong(Wrong::Later)) => LATER,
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
    /// instance that has called.
    fn row(&mut self, badge: InstanceBadge, now: u64) -> Result<&mut Client<N>, No> {
        let number = badge.number();
        let entry = |number| InstanceBadge::from_raw(number).entry();
        let theirs = |client: &Client<N>| {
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
        if client.number != Some(number) {
            client.number = Some(number);
            for open in &mut client.open {
                open.node = None;
            }
        }
        Ok(client)
    }

    /// The answer: how many words it has.
    fn does<V: Volume<Node = N>>(
        &mut self,
        volume: &mut V,
        shares: &mut impl Shares,
        request: Request,
        now: u64,
        room: &mut [u64; ROOM],
    ) -> Result<usize, No> {
        let badge = InstanceBadge::from_raw(request.badge);
        if !badge.may(MAY_READ) {
            return Err(No::Refused);
        }
        let place = self.places.get(place(badge.rights()));
        let place = place.ok_or(No::Refused)?;
        let (second, epoch) = (self.second, self.epoch);
        let client = self.row(badge, now)?;
        if now.saturating_sub(client.since) >= second {
            client.since = now;
            client.spent = 0;
        }
        let left = READS_A_SECOND.saturating_sub(client.spent);
        volume.begins(Allowed {
            reads: left.min(READS_A_CALL),
            until: now.saturating_add(second / 2),
        });
        let one = One {
            epoch,
            entry: badge.entry(),
            place,
            client,
            volume,
        };
        one.does(shares, request, room)
    }
}

/// One call.
struct One<'c, V: Volume> {
    epoch: u64,
    entry: usize,
    place: &'static [u8],
    client: &'c mut Client<V::Node>,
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
                let length = usize::try_from(*length).map_err(|_| No::Refused)?;
                let to = bytes.get_mut(..length).ok_or(No::Refused)?;
                if path.len() != length.div_ceil(8) || !words::take(path, to) {
                    return Err(No::Refused);
                }
                let names = names(to).ok_or(No::Refused)?;
                let mut node = self.node(*epoch, *directory)?;
                if !self.client.has_room() {
                    return Err(No::Full);
                }
                for name in names {
                    node = self.child(&node, name)?;
                }
                let facts = self.volume.facts(&node);
                let number = self.client.opens(node).ok_or(No::Full)?;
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
                self.client.closes(*file).then_some(1).ok_or(No::Refused)
            }
            _ => Err(No::Refused),
        }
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
        if epoch != self.epoch {
            return Err(No::Stale);
        }
        self.client.file(number).copied().ok_or(No::Refused)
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
