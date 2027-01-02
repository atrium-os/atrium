//! Changing what directories have.

use super::drafts::Finished;
use super::odd;
use crate::chains::{next, Chain, Next};
use crate::desk::{Draft, Row};
use crate::directory::{
    of_set, set_length, Heard, Item, Names, Spot, DIRECTORY, ENTRY, MOST_SET, ONLY_READ,
};
use crate::layout::{Format, Root};
use crate::making::{self, is_good, says_ex, says_old, short_of, shorts};
use crate::names::Units;
use crate::times::{fields, time};
use crate::volume::{root, Entries, Fat, Finder, Node, Room, State, DEEPEST};
use crate::volume::{MOST_ENTRIES, MOST_EX_ENTRIES};
use columen_files::blocks::Disk;
use columen_files::{damaged, Facts, How, Kind, Time, Wrong};

/// What a new file says of itself: that it was changed since the last
/// backup.
const NEW: u16 = 0x20;

/// Where something of a name is to be, and what has the name already.
struct Plan {
    units: Units,
    item: Option<Item>,
    room: Option<Room>,
    /// The short name in the older formats, and whether that is all of it.
    short: [u8; 11],
    is_short: bool,
}

/// What came of a look through a directory.
struct Survey {
    item: Option<Item>,
    room: Option<Room>,
    /// Which of the short names somebody has.
    taken: u32,
}

impl<D: Disk> Fat<'_, D> {
    /// What the entries there say now, if they are something still.
    fn item_at(&mut self, state: &State, spot: &Spot) -> Result<Option<Item>, Wrong> {
        let is_ex = state.layout.format == Format::Ex;
        let item = if is_ex {
            let mut set = [[0; ENTRY]; MOST_SET];
            for (to, at) in set.iter_mut().zip(spot.all()) {
                *to = self.entry_at(at)?;
            }
            let [first, ..] = set;
            let count = set_length(&first).filter(|count| *count == spot.count());
            let set = count.and_then(|count| set.get(..count));
            set.and_then(of_set).map(|(item, _)| item)
        } else {
            let Some(at) = spot.all().last() else {
                return Ok(None);
            };
            let entry = self.entry_at(at)?;
            let is_wide = state.layout.format == Format::ThirtyTwo;
            let mut names = Names::NONE;
            match names.hears(&entry, is_wide) {
                Heard::Is(item, _) => Some(item),
                _ => None,
            }
        };
        Ok(item.map(|item| Item {
            spot: *spot,
            ..item
        }))
    }

    /// A directory that was found some time ago as it is now, if it can be
    /// found.
    pub(crate) fn as_it_is(&mut self, state: &State, node: &Node) -> Result<Option<Node>, Wrong> {
        if node.is_root {
            return Ok(Some(*node));
        }
        let first = node.item.chain.first;
        let moved = self.desk()?.moved(first);
        for spot in [Some(node.item.spot), moved].into_iter().flatten() {
            let item = self.item_at(state, &spot)?;
            let is_it = |item: &Item| item.says & DIRECTORY != 0 && item.chain.first == first;
            if let Some(item) = item.filter(is_it) {
                return Ok(Some(Node { item, ..*node }));
            }
        }
        Ok(None)
    }

    /// A directory in which something is to be changed.
    fn now_is(&mut self, state: &State, node: &Node) -> Result<Node, Wrong> {
        if node.volume != state.layout {
            return Err(damaged("this is another volume", node.volume.serial.into()));
        }
        if !node.is_directory() {
            return Err(Wrong::NotThat);
        }
        self.as_it_is(state, node)?.ok_or(Wrong::Nothing)
    }

    fn surveys(
        &mut self,
        state: &State,
        directory: &Node,
        units: &Units,
        needs: usize,
        shorts: &[[u8; 11]],
    ) -> Result<Survey, Wrong> {
        let layout = &state.layout;
        let is_ex = layout.format == Format::Ex;
        self.names = Names::NONE;
        let mut entries = Entries::of(layout, directory);
        entries.room = (needs != 0).then(|| Finder::new(needs, is_ex));
        let mut survey = Survey {
            item: None,
            room: None,
            taken: 0,
        };
        while let Some((item, has)) = self.item(layout, &mut entries)? {
            for (n, short) in (0u32..).zip(shorts) {
                if !is_ex && *short == item.short {
                    survey.taken |= 1u32.checked_shl(n).unwrap_or(0);
                }
            }
            let is_it = has.is_like(units, &self.case(state)) && has.text().is_some();
            if is_it && survey.item.is_none() {
                survey.item = Some(item);
            }
        }
        while entries.room.as_ref().is_some_and(|room| !room.is_done()) {
            if self.entry(layout, &mut entries)?.is_none() {
                break;
            }
        }
        survey.room = entries.room.and_then(|room| room.found());
        Ok(survey)
    }

    /// What has this name there.
    fn finds(&mut self, state: &State, directory: &Node, name: &[u8]) -> Result<Item, Wrong> {
        let units = Units::of(name).ok_or(Wrong::Nothing)?;
        let survey = self.surveys(state, directory, &units, 0, &[])?;
        survey.item.ok_or(Wrong::Nothing)
    }

    /// Where something new of this name could be.
    fn plans(&mut self, state: &State, directory: &Node, name: &[u8]) -> Result<Plan, Wrong> {
        let units = Units::of(name).filter(|_| is_good(name));
        let units = units.ok_or(Wrong::Fixed)?;
        let count = units.all().len();
        let mut plan = Plan {
            units,
            item: None,
            room: None,
            short: [b' '; 11],
            is_short: false,
        };
        if state.layout.format == Format::Ex {
            let needs = count.div_ceil(15).saturating_add(2);
            let survey = self.surveys(state, directory, &units, needs, &[])?;
            (plan.item, plan.room) = (survey.item, survey.room);
            return Ok(plan);
        }
        let mut all = shorts(name);
        if let Some((short, is_exact)) = short_of(name) {
            if is_exact {
                let survey = self.surveys(state, directory, &units, 1, &[short])?;
                if survey.taken == 0 || survey.item.is_some() {
                    (plan.item, plan.room) = (survey.item, survey.room);
                    (plan.short, plan.is_short) = (short, true);
                    return Ok(plan);
                }
            }
            let [first, ..] = &mut all;
            *first = short;
        }
        let needs = count.div_ceil(13).saturating_add(1);
        let survey = self.surveys(state, directory, &units, needs, &all)?;
        let free = usize::try_from(survey.taken.trailing_ones()).ok();
        plan.short = *free.and_then(|n| all.get(n)).ok_or(Wrong::TooMuch)?;
        (plan.item, plan.room) = (survey.item, survey.room);
        Ok(plan)
    }

    /// The entries of the plan's name with what `item` says, if it is new.
    fn new_entries(&self, state: &State, plan: &Plan, item: &Item) -> making::Entries {
        if state.layout.format == Format::Ex {
            let [file, stream] = making::new_ex(item);
            making::ex(&plan.units, &self.case(state), &file, &stream)
        } else {
            let units = (!plan.is_short).then_some(&plan.units);
            making::old(units, &plan.short, &making::new_old(item))
        }
    }

    /// The same with what the entries there say.
    fn same_entries(
        &mut self,
        state: &State,
        plan: &Plan,
        spot: &Spot,
    ) -> Result<making::Entries, Wrong> {
        let nothing = Wrong::Failed;
        if state.layout.format == Format::Ex {
            let mut all = spot.all();
            let file = self.entry_at(all.next().ok_or(nothing)?)?;
            let stream = self.entry_at(all.next().ok_or(nothing)?)?;
            let case = self.case(state);
            return Ok(making::ex(&plan.units, &case, &file, &stream));
        }
        let entry = self.entry_at(spot.all().last().ok_or(nothing)?)?;
        let units = (!plan.is_short).then_some(&plan.units);
        Ok(making::old(units, &plan.short, &entry))
    }

    /// The sector of the entry that makes a set count: the last one in the
    /// older formats, the first in exFAT.
    fn key(state: &State, spot: &Spot) -> Option<u64> {
        let at = match state.layout.format {
            Format::Ex => spot.all().next(),
            _ => spot.all().last(),
        };
        at.map(|at| at / 512)
    }

    /// Put these entries there, the sector that makes them count last.
    fn puts_set(
        &mut self,
        state: &State,
        room: &Room,
        entries: &making::Entries,
    ) -> Result<(), Wrong> {
        if room.spot.count() != entries.all().len() {
            return Err(Wrong::Failed);
        }
        if let Some(behind) = room.behind {
            self.puts(behind, &[0; ENTRY])?;
            self.barrier()?;
        }
        let key = Self::key(state, &room.spot).ok_or(Wrong::Failed)?;
        // What nobody has seen yet is behind the end until that is written
        // over: in the older formats that comes last then. In exFAT the
        // first sector is the last to be written anyway.
        let end = room.end.map(|at| at / 512);
        let key = end
            .filter(|_| state.layout.format != Format::Ex)
            .unwrap_or(key);
        for in_key in [false, true] {
            let all = room.spot.all().zip(entries.all());
            for (at, entry) in all.filter(|(at, _)| (at / 512 == key) == in_key) {
                self.puts(at, entry)?;
            }
            if !in_key && room.spot.sector().is_none() {
                self.barrier()?;
            }
        }
        if room.before.count() != 0 {
            // These end the directory still. They are in one sector, so
            // that all is there at once.
            self.barrier()?;
            let is_ex = state.layout.format == Format::Ex;
            let struck = if is_ex { 5 } else { 0xe5 };
            for at in room.before.all() {
                self.puts(at, &[struck])?;
            }
        }
        Ok(())
    }

    /// Strike these entries out, the sector that makes them count first.
    fn strikes(&mut self, state: &State, spot: &Spot) -> Result<(), Wrong> {
        let key = Self::key(state, spot).ok_or(Wrong::Failed)?;
        for in_key in [true, false] {
            for at in spot.all().filter(|at| (at / 512 == key) == in_key) {
                let [first, ..] = self.entry_at(at)?;
                let is_ex = state.layout.format == Format::Ex;
                let struck = if is_ex { first & 0x7f } else { 0xe5 };
                self.puts(at, &[struck])?;
            }
            if in_key && spot.sector().is_none() {
                self.barrier()?;
            }
        }
        Ok(())
    }

    /// Have a file or directory that is there say this of its content. If
    /// its entries are in more than one sector that takes new ones in
    /// `room`, for a set has a sum over all of it. Where they are then.
    fn says(
        &mut self,
        state: &State,
        old: &Spot,
        item: &Item,
        room: Option<&Room>,
    ) -> Result<Spot, Wrong> {
        if state.layout.format != Format::Ex {
            let at = old.all().last().ok_or(Wrong::Failed)?;
            let mut entry = self.entry_at(at)?;
            says_old(&mut entry, item);
            self.puts(at, &entry)?;
            return Ok(*old);
        }
        let mut set = making::Entries::NONE;
        for at in old.all() {
            set.push(self.entry_at(at)?);
        }
        says_ex(set.all_mut(), item);
        if old.sector().is_some() {
            for (at, entry) in old.all().zip(set.all()) {
                self.puts(at, entry)?;
            }
            return Ok(*old);
        }
        let room = room.ok_or(Wrong::Failed)?;
        self.puts_set(state, room, &set)?;
        self.barrier()?;
        self.strikes(state, old)?;
        Ok(room.spot)
    }

    /// Whether there would have to be room for that.
    fn needs_room(state: &State, old: &Spot) -> bool {
        state.layout.format == Format::Ex && old.sector().is_none()
    }

    /// Give a directory a cluster more. Whoever wanted it asks again: that
    /// is the answer if all goes well.
    fn grows(&mut self, state: &State, directory: &Node) -> Result<Wrong, Wrong> {
        let layout = &state.layout;
        let is_ex = layout.format == Format::Ex;
        if matches!(layout.root, Root::Fixed(..)) && directory.is_root {
            return Err(Wrong::NoRoom);
        }
        let chain = directory.item.chain;
        let most = if is_ex { MOST_EX_ENTRIES } else { MOST_ENTRIES };
        let most = u64::from(most).saturating_mul(32);
        let odd = damaged("a directory's chain", chain.first.into());
        let most = most.checked_div(layout.cluster).ok_or(Wrong::Failed)?;
        // How many clusters it has, and the last of them.
        let (mut count, mut last) = (1u64, chain.first);
        if chain.flat {
            count = directory.item.size.div_ceil(layout.cluster).max(1);
            let more = u32::try_from(count.saturating_sub(1)).map_err(|_| odd)?;
            last = last.checked_add(more).ok_or(odd)?;
        } else {
            while let Next::Is(after) = next(&mut self.blocks, layout, last)? {
                (count, last) = (count.saturating_add(1), after);
                if count > most {
                    return Err(odd);
                }
            }
        }
        if count >= most {
            return Err(Wrong::NoRoom);
        }
        let old = directory.item.spot;
        let has_set = is_ex && !directory.is_root;
        let mut room = None;
        if has_set && Self::needs_room(state, &old) {
            // It moves within the directory above.
            let (chain, size, is_root) = directory.above;
            let mut above = root(layout);
            (above.item.chain, above.item.size, above.is_root) = (chain, size, is_root);
            let survey = self.surveys(state, &above, &Units::NONE, old.count(), &[])?;
            room = Some(survey.room.ok_or(Wrong::NoRoom)?);
        }
        let cluster = self.blank(state)?;
        if chain.flat {
            // The table says nothing of these yet, and nobody reads there
            // what it says until the directory is no longer flat.
            for from in chain.first..last {
                self.goes_on()?;
                self.sets(layout, from, Next::Is(from.saturating_add(1)))?;
            }
        }
        self.goes_on()?;
        self.desk()?.spare = None;
        if !has_set {
            self.commits(|this| this.sets(layout, last, Next::Is(cluster)))?;
            return Ok(Wrong::Later);
        }
        self.barrier()?;
        let size = count.saturating_add(1).saturating_mul(layout.cluster);
        let mut item = directory.item;
        item.chain.flat = false;
        (item.size, item.written) = (size, size);
        let mut spot = old;
        self.commits(|this| {
            this.sets(layout, last, Next::Is(cluster))?;
            this.barrier()?;
            spot = this.says(state, &old, &item, room.as_ref())?;
            Ok(())
        })?;
        self.desk()?.moves_to(chain.first, spot);
        Ok(Wrong::Later)
    }

    /// Whether the volume said that it was in order before it was changed
    /// here. If not, two names may have one chain.
    fn is_trusted(&mut self) -> Result<bool, Wrong> {
        Ok(self.desk()?.open == Some(false))
    }

    /// Whether what has this content can go, or has to wait until there is
    /// room to remember it.
    fn may_go(&mut self) -> Result<(), Wrong> {
        let good = !self.is_trusted()? || self.desk()?.has_room();
        good.then_some(()).ok_or(Wrong::NoBlocks)
    }

    /// Nothing names this content any more.
    fn goes(&mut self, state: &State, item: &Item) -> Result<(), Wrong> {
        if self.is_trusted()? {
            let clusters = item.size.div_ceil(state.layout.cluster);
            let clusters = u32::try_from(clusters).unwrap_or(0);
            self.desk()?.owes(item.chain, clusters);
        } else if item.chain.first != 0 {
            self.desk()?.leaks = true;
        }
        Ok(())
    }

    /// The time as the volume can say it.
    fn time(state: &State, time_: Time) -> Time {
        let (date, clock, hundredths) = fields(time_);
        let is_ex = state.layout.format == Format::Ex;
        time(date, clock, if is_ex { hundredths } else { 0 })
    }

    /// See [`Volume::keeps`](columen_files::Volume::keeps).
    pub(crate) fn keeps_draft(
        &mut self,
        draft: &Draft,
        (directory, name): (&Node, &[u8]),
        how: How,
        time: Time,
    ) -> Result<Facts, Wrong> {
        let state = self.opens()?;
        let row = *self.row(draft)?;
        let directory = self.now_is(&state, directory)?;
        let plan = self.plans(&state, &directory, name)?;
        // Whatever is replaced keeps its clusters as long as a draft of it
        // is there, so they can't be another file's.
        let began = |item: &Item| match row.began {
            None => item.size == 0,
            Some(began) => {
                let first = |item: &Item| (item.size != 0).then_some(item.chain.first);
                began.size == item.size && first(&began) == first(item)
            }
        };
        match &plan.item {
            None if how == How::Same => return Err(Wrong::Changed),
            Some(_) if how == How::New => return Err(Wrong::There),
            Some(item) if item.says & DIRECTORY != 0 => {
                let wrong = if how == How::Same {
                    Wrong::Changed
                } else {
                    Wrong::NotThat
                };
                return Err(wrong);
            }
            Some(item) if how == How::Same && !began(item) => return Err(Wrong::Changed),
            Some(item) if item.says & ONLY_READ != 0 => return Err(Wrong::Fixed),
            _ => {}
        }
        let target = plan.item;
        let needs = target.is_none_or(|item| Self::needs_room(&state, &item.spot));
        if needs && plan.room.is_none() {
            return Err(self.grows(&state, &directory)?);
        }
        let is_it = row.began.zip(target).is_some_and(|(began, target)| {
            began.chain.first != 0 && began.chain.first == target.chain.first
        });
        let (chain, written, goes) = match self.finishes(&state, draft, !is_it)? {
            Finished::As(item) => (item.chain, item.written, None),
            Finished::Own(chain, written) => (chain, written, target),
        };
        if goes.is_some() {
            self.may_go()?;
        }
        self.goes_on()?;
        let size = self.row(draft)?.size;
        let mut item = Item {
            says: target.map_or(0, |item| item.says) | NEW,
            chain,
            size,
            written,
            changed: Self::time(&state, time),
            short: plan.short,
            spot: Spot::NONE,
        };
        self.commits(|this| {
            if let Some(target) = target {
                item.spot = this.says(&state, &target.spot, &item, plan.room.as_ref())?;
                return Ok(());
            }
            let room = plan.room.ok_or(Wrong::Failed)?;
            let entries = this.new_entries(&state, &plan, &item);
            this.puts_set(&state, &room, &entries)?;
            item.spot = room.spot;
            Ok(())
        })?;
        if let Some(target) = goes {
            self.goes(&state, &target)?;
        }
        // It is a draft of that file from now on.
        *self.row(draft)? = Row {
            serial: row.serial,
            first: 0,
            last: 0,
            clusters: 0,
            size,
            filled: 0,
            base: (size != 0).then_some(item),
            began: Some(item),
        };
        Ok(Facts {
            kind: Kind::File,
            size,
            changed: item.changed,
            runs: false,
        })
    }

    /// See [`Volume::makes_directory`](columen_files::Volume::makes_directory).
    pub(crate) fn adds_directory(
        &mut self,
        (directory, name): (&Node, &[u8]),
        time: Time,
    ) -> Result<(), Wrong> {
        let state = self.opens()?;
        let layout = &state.layout;
        let directory = self.now_is(&state, directory)?;
        let plan = self.plans(&state, &directory, name)?;
        if plan.item.is_some() {
            return Err(Wrong::There);
        }
        let Some(room) = plan.room else {
            return Err(self.grows(&state, &directory)?);
        };
        let first = self.blank(&state)?;
        self.goes_on()?;
        self.desk()?.spare = None;
        let is_ex = layout.format == Format::Ex;
        // In the older formats a directory has no size.
        let size = if is_ex { layout.cluster } else { 0 };
        let item = Item {
            says: DIRECTORY,
            chain: Chain { first, flat: false },
            size,
            written: size,
            changed: Self::time(&state, time),
            short: plan.short,
            spot: Spot::NONE,
        };
        self.blocks.grants(8);
        if !is_ex {
            let above = if directory.is_root {
                0
            } else {
                directory.item.chain.first
            };
            let at = layout.at(first).ok_or(Wrong::Failed)?;
            self.puts(at, making::ways(&item, above).as_flattened())?;
        }
        let entries = self.new_entries(&state, &plan, &item);
        self.commits(|this| this.puts_set(&state, &room, &entries))
    }

    /// See [`Volume::removes`](columen_files::Volume::removes).
    pub(crate) fn takes_away(&mut self, (directory, name): (&Node, &[u8])) -> Result<(), Wrong> {
        let state = self.opens()?;
        let directory = self.now_is(&state, directory)?;
        let item = self.finds(&state, &directory, name)?;
        if item.says & ONLY_READ != 0 {
            return Err(Wrong::Fixed);
        }
        if item.says & DIRECTORY != 0 {
            let node = directory.with(item, 0);
            let mut entries = Entries::of(&state.layout, &node);
            self.names = Names::NONE;
            if self.item(&state.layout, &mut entries)?.is_some() {
                return Err(Wrong::NotEmpty);
            }
        }
        self.may_go()?;
        self.goes_on()?;
        self.commits(|this| this.strikes(&state, &item.spot))?;
        self.goes(&state, &item)
    }

    /// See [`Volume::moves`](columen_files::Volume::moves).
    pub(crate) fn renames(
        &mut self,
        (from, name): (&Node, &[u8]),
        (to, new): (&Node, &[u8]),
        how: How,
    ) -> Result<(), Wrong> {
        let state = self.opens()?;
        let layout = &state.layout;
        let is_ex = layout.format == Format::Ex;
        let from = self.now_is(&state, from)?;
        let to = self.now_is(&state, to)?;
        let source = self.finds(&state, &from, name)?;
        if source.says & ONLY_READ != 0 {
            return Err(Wrong::Fixed);
        }
        let is_directory = source.says & DIRECTORY != 0;
        let first = source.chain.first;
        let parent = |node: &Node| (node.is_root, node.item.chain.first);
        let is_away = parent(&from) != parent(&to);
        if is_directory && is_away {
            self.may_be_in(&to, first)?;
        }
        let plan = self.plans(&state, &to, new)?;
        let is_itself = plan.item.is_some_and(|item| item.spot == source.spot);
        if is_itself && name == new {
            return Ok(());
        }
        let target = plan.item.filter(|_| !is_itself);
        if let Some(target) = &target {
            if how == How::New {
                return Err(Wrong::There);
            }
            if is_directory || target.says & DIRECTORY != 0 {
                return Err(Wrong::NotThat);
            }
            if target.says & ONLY_READ != 0 {
                return Err(Wrong::Fixed);
            }
            self.may_go()?;
        }
        let needs = target.is_none_or(|item| Self::needs_room(&state, &item.spot));
        if needs && plan.room.is_none() {
            return Err(self.grows(&state, &to)?);
        }
        let entries = self.same_entries(&state, &plan, &source.spot)?;
        self.goes_on()?;
        if is_directory && is_away && !is_ex {
            // The way up, before anything leads to it from there.
            let at = layout.at(first).and_then(|at| at.checked_add(32));
            let at = at.ok_or(odd(first.into()))?;
            let mut entry = self.entry_at(at)?;
            if entry.starts_with(b"..      ") {
                let mut item = self.item_of_way(&entry);
                item.chain.first = if to.is_root { 0 } else { to.item.chain.first };
                says_old(&mut entry, &item);
                self.blocks.grants(8);
                self.puts(at, &entry)?;
            }
        }
        let mut spot = Spot::NONE;
        self.commits(|this| {
            if let Some(target) = &target {
                spot = this.says(&state, &target.spot, &source, plan.room.as_ref())?;
            } else {
                let room = plan.room.ok_or(Wrong::Failed)?;
                this.puts_set(&state, &room, &entries)?;
                spot = room.spot;
            }
            // Both at once if they are in one sector; else the new name is
            // there before the old one goes.
            let at_once = spot.sector().is_some() && spot.sector() == source.spot.sector();
            if !at_once {
                this.barrier()?;
            }
            this.strikes(&state, &source.spot)
        })?;
        if let Some(target) = &target {
            self.goes(&state, target)?;
        }
        if is_directory {
            let desk = self.desk()?;
            desk.moves_to(first, spot);
            if is_away {
                desk.moves = desk.moves.saturating_add(1);
            }
        }
        Ok(())
    }

    /// What a directory's way up says, to be written with another cluster.
    fn item_of_way(&self, entry: &[u8; ENTRY]) -> Item {
        let two = |at: usize| crate::short(entry, at);
        Item {
            says: DIRECTORY,
            chain: Chain {
                first: 0,
                flat: false,
            },
            size: 0,
            written: 0,
            changed: time(two(24), two(22), 0),
            short: [0; 11],
            spot: Spot::NONE,
        }
    }

    /// Whether the directory that begins with this cluster may be moved to
    /// that one: not into itself, or into anything that is in it.
    fn may_be_in(&mut self, to: &Node, first: u32) -> Result<(), Wrong> {
        if to.is_root {
            return Ok(());
        }
        if to.moves != self.desk()?.moves {
            // It was found before another directory was moved, and may be
            // somewhere else now than its way says.
            return Err(Wrong::Changed);
        }
        let way = to.way.get(..to.deep).ok_or(Wrong::TooMuch)?;
        if way.len() > DEEPEST || way.contains(&first) {
            return Err(Wrong::NotThat);
        }
        Ok(())
    }
}
