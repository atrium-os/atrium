//! A volume as a file system that is read.

use crate::chains::{next, Chain, Next, Places};
use crate::desk::{Desk, Draft, DRAFTS};
use crate::directory::{
    of_set, set_length, Entry, Heard, Item, Names, Spot, CASE, DIRECTORY, ENTRY, MAP, MOST_SET,
};
use crate::layout::{Format, Layout, Root};
use crate::names::{Case, Units};
use crate::{byte, long, word};
use columen_files::blocks::{Blocks, Disk, BLOCK};
use columen_files::calls::END;
use columen_files::{damaged, Allowed, Facts, Held, How, Kind, Run, Time, Volume, Wrong};

/// The most entries of a directory, in FAT and in exFAT.
pub(crate) const MOST_ENTRIES: u32 = 1 << 16;
pub(crate) const MOST_EX_ENTRIES: u32 = 1 << 17;
/// How many units a table of case has.
pub const LETTERS: usize = 1 << 16;
/// The bytes of a file that are read at once, at most.
pub const PIECE: usize = 64 << 10;
/// The sectors of exFAT's beginning that its sum is over, and how far on the
/// second copy of them is.
const SUMMED: u64 = 11;
const SECOND: u64 = 12;

/// How many directories deep something may be that a directory is moved to.
pub(crate) const DEEPEST: usize = 40;

/// Something on the volume, as its entry was.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Node {
    /// The volume it is on: another disk may have come into its place.
    pub(crate) volume: Layout,
    pub(crate) item: Item,
    /// It is the directory that everything is in.
    pub(crate) is_root: bool,
    /// How many directories it is in, but for the first, and with which
    /// clusters the first of them begin.
    pub(crate) deep: usize,
    pub(crate) way: [u32; DEEPEST],
    /// How often directories had been moved when it was found so.
    pub(crate) moves: u64,
    /// The directory that its entries are in: its chain and size, and
    /// whether it is the first.
    pub(crate) above: (Chain, u64, bool),
}

/// What is in the room for content.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Have {
    pub(crate) chain: Chain,
    from: u64,
    count: usize,
}

/// What is known of the volume.
#[derive(Clone, Copy, Debug)]
pub(crate) struct State {
    pub(crate) layout: Layout,
    /// The start of the disk's driver that said so.
    epoch: u64,
    /// The volume's own table of case is in the room for it.
    has_case: bool,
    /// The map of the clusters that are used, in exFAT.
    pub(crate) map: Option<Chain>,
}

/// A volume.
pub struct Fat<'m, D> {
    pub(crate) blocks: Blocks<'m, D>,
    pub(crate) state: Option<State>,
    pub(crate) places: Places,
    pub(crate) names: Names,
    /// Room for [`LETTERS`] of a volume's own table of case, and for
    /// [`PIECE`] bytes of a file.
    case: &'m mut [u16],
    content: &'m mut [u8],
    pub(crate) have: Option<Have>,
    /// What it needs to change anything.
    pub(crate) desk: Option<&'m mut Desk>,
    /// What there is to be said of the volume, and what was.
    names_left_out: Note,
    pub(crate) not_closed: Note,
}

/// Something that is said once.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Note {
    /// It is not so.
    No,
    /// It is to be said.
    New,
    Said,
}

impl Note {
    /// It is so.
    pub fn is_so(&mut self) {
        if *self == Note::No {
            *self = Note::New;
        }
    }

    fn take(&mut self) -> bool {
        let is_new = *self == Note::New;
        if is_new {
            *self = Note::Said;
        }
        is_new
    }
}

/// A directory's entries, a block of them at a time.
pub(crate) struct Entries {
    chain: Option<Chain>,
    /// Where the first directory of the older formats begins.
    fixed: u64,
    /// How many there can be.
    end: u32,
    /// The next one.
    at: u32,
    bytes: [u8; BLOCK],
    /// Which of them are there, the first of them at the beginning, and at
    /// which byte of the disk that is.
    have: core::ops::Range<u32>,
    begins: u64,
    /// Looks for room for something new, if there is to be something.
    pub(crate) room: Option<Finder>,
}

/// Room in a directory.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Room {
    pub spot: Spot,
    /// It reaches to where nobody has looked before: this entry behind it
    /// has to be nought before there is anything in it.
    pub behind: Option<u64>,
    /// These entries before it are where the directory ended until now. They
    /// are in one sector, and nobody sees what is in the room before they
    /// are struck out.
    pub before: Spot,
    /// This one in it is where the directory ended.
    pub end: Option<u64>,
}

/// The entries of a sector.
const IN_SECTOR: usize = 16;

/// Looks for entries that are free and follow each other.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Finder {
    needs: usize,
    is_ex: bool,
    /// The entry that it has not seen yet.
    next: u32,
    ended: bool,
    /// The free ones up to there, and those of them in one sector.
    run: Spot,
    sector: Spot,
    /// Those from the end on.
    unseen: Spot,
    /// The first that are enough: in one sector, and in two.
    one: Option<Room>,
    two: Option<Room>,
    /// The one of these that ended just now behind the end.
    waits: Option<bool>,
}

impl Finder {
    pub fn new(needs: usize, is_ex: bool) -> Finder {
        Finder {
            needs,
            is_ex,
            next: 0,
            ended: false,
            run: Spot::NONE,
            sector: Spot::NONE,
            unseen: Spot::NONE,
            one: None,
            two: None,
            waits: None,
        }
    }

    fn sees(&mut self, number: u32, at: u64, entry: &Entry) {
        if number != self.next {
            // It was there before.
            return;
        }
        self.next = number.saturating_add(1);
        let first = byte(entry, 0);
        if let Some(is_one) = self.waits.take() {
            let room = if is_one { &mut self.one } else { &mut self.two };
            if let Some(room) = room.as_mut().filter(|_| first != 0) {
                room.behind = Some(at);
            }
        }
        self.ended |= first == 0;
        let struck = if self.is_ex {
            first & 0x80 == 0
        } else {
            first == 0xe5
        };
        if !struck && !self.ended {
            (self.run, self.sector) = (Spot::NONE, Spot::NONE);
            return;
        }
        if at % 512 == 0 {
            self.sector = Spot::NONE;
            // What began before this sector would reach into the next too.
            if self.run.count().saturating_add(IN_SECTOR) < self.needs {
                self.run = Spot::NONE;
            }
        }
        if !self.run.push(at) {
            self.run = Spot::NONE;
            self.run.push(at);
        }
        self.sector.push(at);
        if self.ended && (self.one.is_none() || self.two.is_none()) {
            self.unseen.push(at);
        }
        if self.one.is_none() && self.sector.count() == self.needs {
            self.one = Some(self.room(self.sector));
            self.waits = self.ended.then_some(true);
        }
        if self.run.count() >= self.needs {
            if self.two.is_none() {
                self.two = Some(self.room(self.run));
                if self.waits.is_none() {
                    self.waits = self.ended.then_some(false);
                }
            }
            self.run = Spot::NONE;
        }
    }

    /// This is room, if what the directory has none of yet before it is
    /// struck out.
    fn room(&self, spot: Spot) -> Room {
        let mut before = Spot::NONE;
        let from = spot.all().next();
        for at in self.unseen.all().take_while(|at| Some(*at) != from) {
            before.push(at);
        }
        // If it begins before the end, all of those are in it.
        let end = self.unseen.all().next();
        let end = end.filter(|end| spot.all().any(|at| at == *end));
        if end.is_some() {
            before = Spot::NONE;
        }
        Room {
            spot,
            behind: None,
            before,
            end,
        }
    }

    pub fn found(&self) -> Option<Room> {
        self.one.or(self.two)
    }

    /// Whether more entries would make it no better.
    pub fn is_done(&self) -> bool {
        let good = self.one.is_some() || (self.needs > 16 && self.two.is_some());
        good && self.waits.is_none()
    }
}

impl<'m, D: Disk> Fat<'m, D> {
    /// The volume on this disk, with this room.
    pub fn new(blocks: Blocks<'m, D>, case: &'m mut [u16], content: &'m mut [u8]) -> Fat<'m, D> {
        Fat {
            blocks,
            state: None,
            places: Places::NONE,
            names: Names::NONE,
            case,
            content,
            have: None,
            desk: None,
            names_left_out: Note::No,
            not_closed: Note::No,
        }
    }

    /// The same, but with what it takes to change it.
    #[must_use]
    pub fn with_desk(mut self, desk: &'m mut Desk) -> Fat<'m, D> {
        self.desk = Some(desk);
        self
    }

    /// The volume, whose beginning is read again after the driver was
    /// started again.
    pub(crate) fn state(&mut self) -> Result<State, Wrong> {
        let is = self.blocks.is()?;
        if let Some(state) = self.state.filter(|state| state.epoch == is.epoch) {
            return Ok(state);
        }
        self.state = None;
        self.have = None;
        self.places.forgets();
        let mut block = [0; 512];
        self.blocks.bytes(0, &mut block)?;
        // The driver's count can be anything.
        let disk = is.sectors.saturating_mul(512);
        let layout = if Layout::is_ex(&block) {
            self.ex(disk)?
        } else {
            Layout::of_fat(&block, disk).map_err(|what| damaged(what, 0))?
        };
        let mut state = State {
            layout,
            epoch: is.epoch,
            has_case: false,
            map: None,
        };
        if layout.format == Format::Ex {
            state.map = self.map(&layout)?;
            state.has_case = self.takes_case(&layout)?;
        }
        if self.blocks.is()?.epoch != is.epoch {
            return Err(Wrong::Failed);
        }
        self.state = Some(state);
        Ok(state)
    }

    /// The layout of an exFAT volume, by the first of its two beginnings
    /// whose sum is right.
    fn ex(&mut self, disk: u64) -> Result<Layout, Wrong> {
        for begins in [0, SECOND] {
            let mut first = [0; 512];
            let mut sum = 0u32;
            let mut block = [0; 512];
            for n in 0..SUMMED {
                let at = begins.saturating_add(n).saturating_mul(512);
                self.blocks.bytes(at, &mut block)?;
                if n == 0 {
                    first = block;
                }
                // What changes while the volume is used is not in it.
                let bytes = block.iter().enumerate();
                let bytes = bytes.filter(|(at, _)| n != 0 || !matches!(at, 106 | 107 | 112));
                sum = bytes.fold(sum, |sum, (_, byte)| {
                    sum.rotate_right(1).wrapping_add((*byte).into())
                });
            }
            let at = begins.saturating_add(SUMMED).saturating_mul(512);
            self.blocks.bytes(at, &mut block)?;
            let is = |four: &[u8; 4]| u32::from_le_bytes(*four) == sum;
            if block.as_chunks().0.iter().all(is) {
                return Layout::of_ex(&first, disk).map_err(|what| damaged(what, begins));
            }
        }
        Err(damaged("the sum of an exFAT volume's beginning", 0))
    }

    /// Where the map of an exFAT volume is, if it has one with a bit for
    /// each cluster.
    fn map(&mut self, layout: &Layout) -> Result<Option<Chain>, Wrong> {
        let mut entries = Entries::of(layout, &root(layout));
        while let Some((.., entry)) = self.entry(layout, &mut entries)? {
            match byte(&entry, 0) {
                0 => break,
                MAP if byte(&entry, 1) & 1 == 0 => {
                    let first = word(&entry, 20);
                    let needs = u64::from(layout.clusters.div_ceil(8));
                    let good = layout.has(first) && long(&entry, 24) >= needs;
                    return Ok(good.then_some(Chain { first, flat: false }));
                }
                _ => {}
            }
        }
        Ok(None)
    }

    /// Read the volume's own table of case, if it has a good one. Without
    /// it Unicode's rule is taken.
    fn takes_case(&mut self, layout: &Layout) -> Result<bool, Wrong> {
        let mut entries = Entries::of(layout, &root(layout));
        let table = loop {
            let Some((.., entry)) = self.entry(layout, &mut entries)? else {
                return Ok(false);
            };
            match byte(&entry, 0) {
                0 => return Ok(false),
                CASE => break entry,
                _ => {}
            }
        };
        let chain = Chain {
            first: word(&table, 20),
            flat: false,
        };
        let size = long(&table, 24);
        let most = u64::try_from(LETTERS).unwrap_or(0).saturating_mul(2);
        if size == 0 || size > most || size % 2 != 0 || !layout.has(chain.first) {
            return Ok(false);
        }
        let (mut sum, mut at) = (0u32, 0u64);
        // Which letter comes next, and that so many are to be left as they
        // are.
        let (mut letter, mut skips) = (0usize, false);
        let mut all = self.case.iter_mut().zip(0u16..=u16::MAX);
        all.by_ref().for_each(|(upper, letter)| *upper = letter);
        let mut part = [0; 512];
        while at < size {
            let steps = at.checked_div(layout.cluster);
            let steps = steps.and_then(|steps| u32::try_from(steps).ok());
            let steps = steps.ok_or(Wrong::Failed)?;
            let cluster = match self.places.find(&mut self.blocks, layout, chain, steps) {
                Ok(Some(cluster)) => cluster,
                Ok(None) | Err(Wrong::Damaged(_)) => return Ok(false),
                Err(wrong) => return Err(wrong),
            };
            let within = at.checked_rem(layout.cluster).unwrap_or(0);
            let begins = layout
                .at(cluster)
                .and_then(|begins| begins.checked_add(within));
            self.blocks.bytes(begins.ok_or(Wrong::Failed)?, &mut part)?;
            let left = usize::try_from(size.saturating_sub(at)).unwrap_or(usize::MAX);
            let bytes = part.get(..left.min(part.len())).unwrap_or(&[]);
            for two in bytes.as_chunks::<2>().0 {
                for byte in two {
                    sum = sum.rotate_right(1).wrapping_add((*byte).into());
                }
                let unit = u16::from_le_bytes(*two);
                if skips {
                    letter = letter.saturating_add(unit.into());
                    skips = false;
                } else if unit == 0xffff && letter != 0xffff {
                    skips = true;
                } else {
                    if let Some(upper) = self.case.get_mut(letter) {
                        *upper = unit;
                    }
                    letter = letter.saturating_add(1);
                }
            }
            at = at.saturating_add(512);
        }
        Ok(sum == word(&table, 4) && letter <= LETTERS && self.case.len() == LETTERS)
    }

    /// The next entry of a directory, its number, and the byte of the disk
    /// at which it is. Nothing at the end.
    pub(crate) fn entry(
        &mut self,
        layout: &Layout,
        entries: &mut Entries,
    ) -> Result<Option<(u32, u64, Entry)>, Wrong> {
        let at = entries.at;
        if at >= entries.end {
            return Ok(None);
        }
        if !entries.have.contains(&at) && !self.more(layout, entries)? {
            return Ok(None);
        }
        let row = at.saturating_sub(entries.have.start);
        let place = entries
            .begins
            .saturating_add(u64::from(row).saturating_mul(32));
        let row = usize::try_from(row).ok();
        let entry = row.and_then(|row| entries.bytes.as_chunks::<ENTRY>().0.get(row));
        let entry = *entry.ok_or(Wrong::Failed)?;
        entries.at = at.saturating_add(1);
        if let Some(room) = &mut entries.room {
            room.sees(at, place, &entry);
        }
        Ok(Some((at, place, entry)))
    }

    /// Read those from the next one on, as far as they lie in one piece.
    /// Whether there are any.
    fn more(&mut self, layout: &Layout, entries: &mut Entries) -> Result<bool, Wrong> {
        const EACH: u64 = 32;
        const IN_BLOCK: u32 = 128;
        const _: () = assert!(ENTRY == 32 && BLOCK == 128 * ENTRY);
        let each = u32::try_from(layout.cluster / EACH).unwrap_or(IN_BLOCK);
        let long = each.min(IN_BLOCK);
        // The older formats have a number that is a multiple of a sector's
        // too, or else what is behind them is read and not looked at.
        let first = entries
            .at
            .saturating_sub(entries.at.checked_rem(long).unwrap_or(0));
        let at = match entries.chain {
            None => {
                let before = u64::from(first).saturating_mul(EACH);
                entries.fixed.checked_add(before)
            }
            Some(chain) => {
                let steps = first.checked_div(each).unwrap_or(0);
                let within = u64::from(first.checked_rem(each).unwrap_or(0));
                let cluster = self.places.find(&mut self.blocks, layout, chain, steps)?;
                let Some(cluster) = cluster else {
                    return Ok(false);
                };
                let begins = layout.at(cluster);
                begins.and_then(|begins| begins.checked_add(within.saturating_mul(EACH)))
            }
        };
        let at = at.ok_or(Wrong::Failed)?;
        let count = long.min(entries.end.saturating_sub(first));
        let bytes = usize::try_from(count).unwrap_or(0).saturating_mul(ENTRY);
        let bytes = entries.bytes.get_mut(..bytes).ok_or(Wrong::Failed)?;
        self.blocks.bytes(at, bytes)?;
        entries.have = first..first.saturating_add(count);
        entries.begins = at;
        Ok(true)
    }

    /// The next thing in a directory, and its name. Nothing at the end.
    pub(crate) fn item(
        &mut self,
        layout: &Layout,
        entries: &mut Entries,
    ) -> Result<Option<(Item, Units)>, Wrong> {
        let mut spot = Spot::NONE;
        while let Some((at, place, entry)) = self.entry(layout, entries)? {
            if layout.format != Format::Ex {
                match self.names.hears(&entry, layout.format == Format::ThirtyTwo) {
                    Heard::End => return Ok(None),
                    Heard::Nothing => {
                        if self.names.got() <= 1 {
                            spot = Spot::NONE;
                        }
                        if self.names.got() != 0 {
                            spot.push(place);
                        }
                    }
                    Heard::Is(mut item, is_long) => {
                        if !is_long {
                            spot = Spot::NONE;
                        }
                        spot.push(place);
                        item.spot = spot;
                        return Ok(Some((item, *self.names.name())));
                    }
                }
                continue;
            }
            if byte(&entry, 0) == 0 {
                return Ok(None);
            }
            let Some(length) = set_length(&entry) else {
                continue;
            };
            let mut set = [[0; ENTRY]; MOST_SET];
            let mut whole = true;
            spot = Spot::NONE;
            for (n, to) in set.iter_mut().take(length).enumerate() {
                if n == 0 {
                    *to = entry;
                    spot.push(place);
                } else if let Some((_, place, next)) = self.entry(layout, entries)? {
                    *to = next;
                    spot.push(place);
                } else {
                    whole = false;
                }
            }
            let set = set.get(..length).filter(|_| whole);
            if let Some((mut item, units)) = set.and_then(of_set) {
                item.spot = spot;
                return Ok(Some((item, units)));
            }
            // What says that it is a set and is none hides nothing: there
            // may be one that begins within it.
            entries.at = at.saturating_add(1);
        }
        Ok(None)
    }

    /// The volume's rule for case.
    pub(crate) fn case(&self, state: &State) -> Case<'_> {
        if state.has_case {
            Case::Volume(self.case)
        } else {
            Case::Own
        }
    }

    /// The volume, if this is on it.
    pub(crate) fn of(&mut self, node: &Node) -> Result<State, Wrong> {
        let state = self.state()?;
        if state.layout != node.volume {
            return Err(damaged("this is another volume", node.volume.serial.into()));
        }
        Ok(state)
    }

    /// Its entries, if it is a directory of this volume.
    fn names_of(&mut self, directory: &Node) -> Result<(State, Entries), Wrong> {
        let state = self.of(directory)?;
        if !directory.is_directory() {
            return Err(Wrong::NotThat);
        }
        self.names = Names::NONE;
        // It may have grown since it was found.
        let is_ex = state.layout.format == Format::Ex;
        let now = if is_ex && self.desk.is_some() {
            self.as_it_is(&state, directory)?
        } else {
            None
        };
        let directory = now.as_ref().unwrap_or(directory);
        Ok((state, Entries::of(&state.layout, directory)))
    }

    /// Have the bytes of a file from there on in the room for content, or
    /// as many as lie in one piece.
    fn fills(&mut self, layout: &Layout, node: &Node, from: u64) -> Result<(), Wrong> {
        let odd = Wrong::Failed;
        let chain = node.item.chain;
        self.have = None;
        // From a multiple of a block on, so that whoever reads on in small
        // steps meets the same piece; but in the same cluster, since the
        // one before it may be elsewhere.
        let begins = from.checked_rem(layout.cluster.min(4096)).ok_or(odd)?;
        let from = from.saturating_sub(begins);
        let steps = from.checked_div(layout.cluster).ok_or(odd)?;
        let within = from.checked_rem(layout.cluster).ok_or(odd)?;
        let steps = u32::try_from(steps).map_err(|_| too_long(node))?;
        let find = self.places.find(&mut self.blocks, layout, chain, steps)?;
        let first = find.ok_or(too_long(node))?;
        let left = node.item.written.saturating_sub(from);
        let room = u64::try_from(self.content.len()).map_err(|_| odd)?;
        let most = left.min(room);
        let mut there = layout.cluster.saturating_sub(within);
        let mut last = first;
        while there < most {
            let next = if chain.flat {
                last.checked_add(1).filter(|next| layout.has(*next))
            } else {
                match next(&mut self.blocks, layout, last)? {
                    Next::Is(next) => Some(next),
                    _ => None,
                }
            };
            // What comes elsewhere, or is not in order, is for the next
            // call.
            if next.is_none() || next != last.checked_add(1) {
                break;
            }
            last = last.saturating_add(1);
            there = there.saturating_add(layout.cluster);
        }
        let count = usize::try_from(there.min(most)).map_err(|_| odd)?;
        let at = layout.at(first).and_then(|at| at.checked_add(within));
        let into = self.content.get_mut(..count).ok_or(odd)?;
        self.blocks.bytes(at.ok_or(odd)?, into)?;
        self.have = Some(Have { chain, from, count });
        Ok(())
    }
}

/// The chain of a file ends before the file.
fn too_long(node: &Node) -> Wrong {
    damaged(
        "a file is longer than its chain",
        node.item.chain.first.into(),
    )
}

pub(crate) fn root(layout: &Layout) -> Node {
    let first = match layout.root {
        Root::Fixed(..) => 0,
        Root::Chain(first) => first,
    };
    Node {
        volume: *layout,
        item: Item {
            says: DIRECTORY,
            chain: Chain { first, flat: false },
            size: 0,
            written: 0,
            changed: 0,
            short: [0; 11],
            spot: Spot::NONE,
        },
        is_root: true,
        deep: 0,
        way: [0; DEEPEST],
        moves: 0,
        above: (Chain { first, flat: false }, 0, true),
    }
}

impl Node {
    pub(crate) fn is_directory(&self) -> bool {
        self.item.says & DIRECTORY != 0
    }

    /// Something that is in this directory.
    pub(crate) fn with(&self, item: Item, moves: u64) -> Node {
        let mut way = self.way;
        if let Some(place) = way.get_mut(self.deep) {
            *place = item.chain.first;
        }
        Node {
            volume: self.volume,
            item,
            is_root: false,
            deep: self.deep.saturating_add(1),
            way,
            // What it is in was found before it.
            moves: if self.is_root { moves } else { self.moves },
            above: (self.item.chain, self.item.size, self.is_root),
        }
    }
}

impl Entries {
    /// Of this directory, from the first on.
    pub(crate) fn of(layout: &Layout, directory: &Node) -> Entries {
        let chain = directory.item.chain;
        let is_ex = layout.format == Format::Ex;
        let (chain, fixed, end) = match layout.root {
            Root::Fixed(at, count) if directory.is_root => (None, at, count),
            _ if is_ex => (Some(chain), 0, MOST_EX_ENTRIES),
            _ => (Some(chain), 0, MOST_ENTRIES),
        };
        let mut entries = Entries {
            chain,
            fixed,
            end,
            at: 0,
            bytes: [0; BLOCK],
            have: 0..0,
            begins: 0,
            room: None,
        };
        // In exFAT a directory has a size, but for the first one.
        if is_ex && !directory.is_root {
            let count = directory.item.size / 32;
            entries.end = u32::try_from(count).unwrap_or(u32::MAX).min(end);
        }
        entries
    }
}

impl<D: Disk> Volume for Fat<'_, D> {
    type Node = Node;
    type Draft = Draft;

    fn begins(&mut self, allowed: Allowed) {
        self.blocks.begins(allowed);
    }

    fn reads(&self) -> u32 {
        self.blocks.reads()
    }

    fn doubts(&mut self) {
        self.state = None;
        self.have = None;
        self.places.forgets();
        self.blocks.forgets();
    }

    fn root(&mut self) -> Result<Node, Wrong> {
        Ok(root(&self.state()?.layout))
    }

    fn facts(&self, node: &Node) -> Facts {
        Facts {
            kind: if node.is_directory() {
                Kind::Directory
            } else {
                Kind::File
            },
            size: node.item.size,
            changed: node.item.changed,
            runs: false,
        }
    }

    fn child(&mut self, directory: &Node, name: &[u8]) -> Result<Node, Wrong> {
        let (state, mut entries) = self.names_of(directory)?;
        // No name on such a volume is any other.
        let wanted = Units::of(name).ok_or(Wrong::Nothing)?;
        while let Some((item, units)) = self.item(&state.layout, &mut entries)? {
            if units.is_like(&wanted, &self.case(&state)) && units.text().is_some() {
                let moves = self.desk.as_ref().map_or(0, |desk| desk.moves);
                return Ok(directory.with(item, moves));
            }
        }
        Err(Wrong::Nothing)
    }

    fn read(&mut self, file: &Node, from: u64) -> Result<Run<'_>, Wrong> {
        let state = self.of(file)?;
        if file.is_directory() {
            return Err(Wrong::NotThat);
        }
        if from >= file.item.written {
            return Ok(Run::Noughts(file.item.size.saturating_sub(from)));
        }
        let within = |have: &Have| {
            let at = from.checked_sub(have.from)?;
            let at = usize::try_from(at).ok()?;
            (have.chain == file.item.chain && at < have.count).then_some(at..have.count)
        };
        let mut there = self.have.as_ref().and_then(within);
        if there.is_none() {
            self.fills(&state.layout, file, from)?;
            there = self.have.as_ref().and_then(within);
        }
        let there = there.ok_or(Wrong::Failed)?;
        let bytes = self.content.get(there).ok_or(Wrong::Failed)?;
        // Another file may begin with the same cluster and be longer.
        let left = file.item.written.saturating_sub(from);
        let count = usize::try_from(left).unwrap_or(usize::MAX).min(bytes.len());
        Ok(Run::Bytes(bytes.get(..count).ok_or(Wrong::Failed)?))
    }

    fn list(
        &mut self,
        directory: &Node,
        from: &mut [u64; 2],
        mut each: impl FnMut(&[u8]) -> bool,
    ) -> Result<(), Wrong> {
        let (state, mut entries) = self.names_of(directory)?;
        let [first, _] = *from;
        entries.at = u32::try_from(first).unwrap_or(u32::MAX);
        while let Some((_, units)) = self.item(&state.layout, &mut entries)? {
            if let Some(text) = units.text() {
                if !each(text.bytes()) {
                    return Ok(());
                }
            } else {
                self.names_left_out.is_so();
            }
            *from = [entries.at.into(), 0];
        }
        *from = END;
        Ok(())
    }

    fn is_same(&self, one: &Node, other: &Node) -> bool {
        let first = |node: &Node| (node.volume, node.item.chain.first, node.is_root);
        first(one) == first(other)
    }

    fn is_like(&self, one: &[u8], other: &[u8]) -> bool {
        let case = match self.state {
            Some(state) => self.case(&state),
            None => Case::Own,
        };
        let units = Units::of(one).zip(Units::of(other));
        units.is_some_and(|(one, other)| one.is_like(&other, &case))
    }

    fn notes(&mut self) -> Option<&'static str> {
        if self.not_closed.take() {
            return Some("the volume was not closed: nothing on it is freed");
        }
        let is_new = self.names_left_out.take();
        is_new.then_some("some names on the volume can't be used here")
    }

    fn pens(&self) -> usize {
        self.desk.as_ref().map_or(0, |_| DRAFTS)
    }

    fn drafts(&mut self, file: Option<&Node>) -> Result<Draft, Wrong> {
        self.begins_draft(file)
    }

    fn writes(
        &mut self,
        _pen: usize,
        draft: &mut Draft,
        at: u64,
        bytes: &[u8],
    ) -> Result<usize, Wrong> {
        self.draws(draft, at, bytes)
    }

    fn cuts(&mut self, _pen: usize, draft: &mut Draft, size: u64) -> Result<(), Wrong> {
        self.ends_at(draft, size)
    }

    fn rests(&mut self, _pen: usize, draft: &mut Draft) -> Result<Node, Wrong> {
        self.reads_draft(draft)
    }

    fn keeps(
        &mut self,
        _pen: usize,
        draft: &mut Draft,
        name: (&Node, &[u8]),
        how: How,
        _runs: bool,
        time: Time,
    ) -> Result<Facts, Wrong> {
        self.keeps_draft(draft, name, how, time)
    }

    fn makes_directory(&mut self, name: (&Node, &[u8]), time: Time) -> Result<(), Wrong> {
        self.adds_directory(name, time)
    }

    fn removes(&mut self, name: (&Node, &[u8]), _time: Time) -> Result<(), Wrong> {
        self.takes_away(name)
    }

    fn moves(
        &mut self,
        name: (&Node, &[u8]),
        new: (&Node, &[u8]),
        how: How,
        _time: Time,
    ) -> Result<(), Wrong> {
        self.renames(name, new, how)
    }

    fn tends<'a>(
        &mut self,
        held: impl Iterator<Item = Held<'a, Node, Draft>>,
    ) -> Result<bool, Wrong> {
        self.tidies(held)
    }

    fn frees<'a>(
        &mut self,
        since: Option<u64>,
        held: impl Iterator<Item = Held<'a, Node, Draft>>,
    ) -> Result<Option<u64>, Wrong> {
        self.frees_for(since, held)
    }
}
