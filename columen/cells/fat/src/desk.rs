//! What is kept in memory for changing a volume: the drafts, the chains
//! that nobody needs any more, and where to look for free clusters.

use crate::chains::Chain;
use crate::directory::{Item, Spot};

/// How many drafts there can be.
pub const DRAFTS: usize = 32;
/// How many chains wait to be freed.
pub const OWED: usize = 64;
/// Of how many directories it is remembered that their entries are
/// somewhere else now.
const MOVED: usize = 16;

/// Which draft, for a client.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Draft {
    pub(crate) row: usize,
    pub(crate) serial: u64,
}

/// A draft: a chain that no directory names.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Row {
    pub serial: u64,
    /// The chain: its first cluster and its last, or nought, and how many
    /// there are.
    pub first: u32,
    pub last: u32,
    pub clusters: u32,
    pub size: u64,
    /// The bytes before this one are in the chain. Those behind it are the
    /// base's, as far as it goes, and then noughts.
    pub filled: u64,
    pub base: Option<Item>,
    /// The file that it began as.
    pub began: Option<Item>,
}

/// A chain to be freed.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Owed {
    pub serial: u64,
    /// What is left of it. If it is flat, so many clusters.
    pub chain: Chain,
    pub clusters: u32,
    /// Some of it is free already.
    pub begun: bool,
}

/// A cluster that is being filled with noughts, for a directory.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Spare {
    pub cluster: u32,
    pub done: u64,
}

/// See the module.
pub struct Desk {
    pub(crate) rows: [Option<Row>; DRAFTS],
    pub(crate) owed: [Option<Owed>; OWED],
    pub(crate) spare: Option<Spare>,
    serial: u64,
    /// The cluster at which to look for a free one, and how many are to be
    /// looked at until all were.
    pub(crate) at: u32,
    pub(crate) left: u32,
    /// The volume says that it is in use; and it said so before.
    pub(crate) open: Option<bool>,
    /// Some clusters are lost until a checker finds them.
    pub(crate) leaks: bool,
    moved: [Option<(u32, Spot)>; MOVED],
    next: usize,
    /// How often a directory has got another parent.
    pub(crate) moves: u64,
}

impl Desk {
    /// Nothing yet.
    pub const NONE: Desk = Desk {
        rows: [None; DRAFTS],
        owed: [None; OWED],
        spare: None,
        serial: 0,
        at: 0,
        left: u32::MAX,
        open: None,
        leaks: false,
        moved: [None; MOVED],
        next: 0,
        moves: 0,
    };

    /// A number that nothing had before.
    pub(crate) fn serial(&mut self) -> u64 {
        self.serial = self.serial.saturating_add(1);
        self.serial
    }

    /// The last of these.
    pub(crate) const fn last(&self) -> u64 {
        self.serial
    }

    pub(crate) fn row(&mut self, draft: &Draft) -> Option<&mut Row> {
        let row = self.rows.get_mut(draft.row)?.as_mut();
        row.filter(|row| row.serial == draft.serial)
    }

    /// Whether another chain can wait.
    pub(crate) fn has_room(&self) -> bool {
        self.owed.iter().any(Option::is_none)
    }

    /// Have this chain freed when nobody has it. If there is no room for
    /// that, its clusters are lost until a checker finds them.
    ///
    /// It is a chain of which nobody else can have a part: one that had a
    /// name on a volume that was closed, or one that a draft has. All
    /// clusters of a draft were taken here, also of one that began as a file:
    /// that is a copy. So a draft's may go on any volume.
    pub(crate) fn owes(&mut self, chain: Chain, clusters: u32) {
        if chain.first == 0 || (chain.flat && clusters == 0) {
            return;
        }
        let serial = self.serial();
        let owed = Owed {
            serial,
            chain,
            clusters,
            begun: false,
        };
        match self.owed.iter_mut().find(|place| place.is_none()) {
            Some(place) => *place = Some(owed),
            None => self.leaks = true,
        }
    }

    /// The entries of the directory that begins with this cluster are there
    /// now.
    pub(crate) fn moves_to(&mut self, first: u32, spot: Spot) {
        let known = |place: &Option<(u32, Spot)>| place.is_some_and(|(is, _)| is == first);
        let index = self.moved.iter().position(known).unwrap_or(self.next);
        if index == self.next {
            self.next = self.next.saturating_add(1) % MOVED;
        }
        if let Some(place) = self.moved.get_mut(index) {
            *place = Some((first, spot));
        }
    }

    pub(crate) fn moved(&self, first: u32) -> Option<Spot> {
        let mut all = self.moved.iter().flatten();
        all.find(|(is, _)| *is == first).map(|(_, spot)| *spot)
    }

    /// What was written since the last flush may be lost: the drafts are,
    /// and what was freed or taken for them is not known.
    pub(crate) fn loses(&mut self) {
        let used = self.rows.iter().any(Option::is_some) || self.spare.is_some();
        self.leaks |= used || self.owed.iter().flatten().any(|owed| owed.begun);
        self.rows = [None; DRAFTS];
        self.spare = None;
        self.left = u32::MAX;
    }
}
