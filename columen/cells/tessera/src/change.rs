//! Changes of what has which name (docs/spec/columen-store-writing.md §2):
//! each is one commit.

use crate::names::Name;
use crate::packs::Hash;
use crate::pens::Draft;
use crate::tree::INODES;
use crate::volume::{inode_at as at, Node, Tessera};
use columen_files::blocks::Disk;
use columen_files::{damaged, Damage, How, Kind, Volume, Wrong};
use tessera_decode::le::{range, u32_at, u64_at};

/// An inode's record.
type Record = [u8; 144];

/// Nobody may change it, or only add to it.
const FIXED: u32 = 1 << 0 | 1 << 1;
/// It is the top of a volume within the volume.
const TOP: u32 = 1 << 4;
/// Its content names no other blobs. That has to be right: the kernel's
/// collector goes by it.
const LEAF: u32 = 1 << 5;
/// Its last name is gone.
const UNNAMED: u32 = 1 << 6;

/// How many directories one may be in the other, for a move.
const MOST_DEEP: u32 = 1024;

fn put(record: &mut Record, at: usize, what: &[u8]) -> Result<(), Wrong> {
    let to = record.get_mut(at..at.saturating_add(what.len()));
    to.ok_or(Wrong::Failed)?.copy_from_slice(what);
    Ok(())
}

fn half(record: &Record, at: usize) -> u32 {
    u32_at(record, at).unwrap_or(0)
}

const fn fixed(what: &'static str, at: u64) -> Wrong {
    Wrong::ReadOnly(Damage { what, at })
}

/// Whether what has this record may be changed here.
fn may_change(record: &Record, number: u64) -> Result<(), Wrong> {
    if u64_at(record, at::DOMAIN) != Some(0) {
        return Err(fixed("a file whose size is counted", number));
    }
    if half(record, at::FLAGS) & (FIXED | UNNAMED) != 0 {
        return Err(fixed("a file that is not to be changed", number));
    }
    Ok(())
}

/// It has this content from this time on.
fn changes_content(
    record: &mut Record,
    content: &Hash,
    leaf: bool,
    size: u64,
    time: u64,
) -> Result<(), Wrong> {
    let flags = half(record, at::FLAGS) & !LEAF | if leaf { LEAF } else { 0 };
    put(record, at::CONTENT, content)?;
    put(record, at::FLAGS, &flags.to_le_bytes())?;
    put(record, at::SIZE, &size.to_le_bytes())?;
    put(record, at::CHANGED, &time.to_le_bytes())?;
    touches(record, time)
}

/// It was changed at this time, in some way.
fn touches(record: &mut Record, time: u64) -> Result<(), Wrong> {
    let written = half(record, at::WRITTEN).wrapping_add(1);
    put(record, at::WRITTEN, &written.to_le_bytes())?;
    put(record, at::TOUCHED, &time.to_le_bytes())
}

impl<D: Disk> Tessera<'_, D> {
    /// The record of this inode, if there is one.
    fn record(&mut self, number: u64) -> Result<Option<Record>, Wrong> {
        let (_, inodes) = self.roots()?;
        let key = u32::try_from(number).map_err(|_| damaged("an inode", number))?;
        let record = INODES.get(&mut self.blocks, inodes, &key.to_be_bytes())?;
        if record.is_some_and(|record| u32_at(&record, at::NUMBER) != Some(key)) {
            return Err(damaged("an inode", number));
        }
        Ok(record)
    }

    fn puts_record(&mut self, number: u64, record: &Record) -> Result<(), Wrong> {
        let key = u32::try_from(number).map_err(|_| Wrong::Failed)?;
        self.trees(|trees, next| trees.puts(INODES, &mut next.inodes, &key.to_be_bytes(), record))
    }

    fn removes_record(&mut self, number: u64) -> Result<(), Wrong> {
        let key = u32::try_from(number).map_err(|_| Wrong::Failed)?;
        self.trees(|trees, next| {
            let removed = trees.removes(INODES, &mut next.inodes, &key.to_be_bytes());
            removed.map(drop)
        })
    }

    /// The directory as it is now, whose names are to be changed.
    fn directory(&mut self, directory: &Node) -> Result<Record, Wrong> {
        if directory.facts.kind != Kind::Directory {
            return Err(Wrong::NotThat);
        }
        // One that was removed has no names, and gets none.
        let record = self.record(directory.number)?.ok_or(Wrong::Nothing)?;
        if half(&record, at::MODE) & 0o170_000 != 0o040_000 {
            return Err(damaged(
                "a directory that is none any more",
                directory.number,
            ));
        }
        may_change(&record, directory.number)?;
        Ok(record)
    }

    /// Which inode has this name in it now.
    fn named(&mut self, directory: &Node, name: &[u8]) -> Result<Option<Node>, Wrong> {
        let now = self.inode(directory.number)?;
        match self.child(&now, name) {
            Ok(node) => Ok(Some(node)),
            Err(Wrong::Nothing) => Ok(None),
            Err(wrong) => Err(wrong),
        }
    }

    /// Change one name of a directory.
    fn puts_name(
        &mut self,
        directory: &Node,
        name: &[u8],
        what: Name,
        time: u64,
    ) -> Result<(), Wrong> {
        let mut record = self.directory(directory)?;
        let content = range(&record, at::CONTENT, 32);
        let content = content.and_then(|c| c.try_into().ok());
        let new = self.renames(&content.ok_or(Wrong::Failed)?, name, what)?;
        let size = u64_at(&record, at::SIZE).unwrap_or(0);
        changes_content(&mut record, &new, false, size, time)?;
        self.puts_record(directory.number, &record)
    }

    /// A record for something new in this directory, and its number.
    fn new_record(
        &mut self,
        directory: &Node,
        mode: u32,
        links: u32,
        time: u64,
    ) -> Result<(u64, Record), Wrong> {
        let above = self.directory(directory)?;
        let number = self.trees(|_, next| {
            let number = u32::try_from(next.next).map_err(|_| Wrong::NoRoom)?;
            next.next = next.next.saturating_add(1);
            Ok(number)
        })?;
        // The root has the number 2, and what is there is not written over.
        if number <= 2 || self.record(number.into())?.is_some() {
            return Err(damaged("the next inode is there", number.into()));
        }
        let mut record = [0; 144];
        put(&mut record, at::NUMBER, &number.to_le_bytes())?;
        put(&mut record, at::MODE, &mode.to_le_bytes())?;
        // It belongs to whom the directory does.
        let owner = range(&above, at::OWNER, 8).ok_or(Wrong::Failed)?;
        put(&mut record, at::OWNER, owner)?;
        for at in [at::SEEN, at::BORN] {
            put(&mut record, at, &time.to_le_bytes())?;
        }
        put(&mut record, at::LINKS, &links.to_le_bytes())?;
        Ok((number.into(), record))
    }

    /// Give the draft this name.
    ///
    /// # Errors
    /// [`Wrong`].
    pub fn keeps(
        &mut self,
        pen: usize,
        draft: &mut Draft,
        directory: &Node,
        name: &[u8],
        how: How,
        (time, runs): (u64, bool),
    ) -> Result<Node, Wrong> {
        self.ready(pen, draft)?;
        let (content, size, leaf) = draft.is();
        let began = draft.began;
        let number = self.changes(false, |this| {
            this.directory(directory)?;
            let mode = |was: u32| if runs { was | 0o111 } else { was & !0o111 };
            let Some(there) = this.named(directory, name)? else {
                if how == How::Same {
                    return Err(Wrong::Changed);
                }
                let mode = mode(0o100_644);
                let (number, mut record) = this.new_record(directory, mode, 1, time)?;
                changes_content(&mut record, &content, leaf, size, time)?;
                this.puts_record(number, &record)?;
                this.puts_name(directory, name, Name::New(number), time)?;
                return Ok(number);
            };
            match how {
                How::New => return Err(Wrong::There),
                How::Same if there.content != began => return Err(Wrong::Changed),
                _ if there.facts.kind != Kind::File => return Err(Wrong::NotThat),
                _ => {}
            }
            let number = there.number;
            let mut record = this.record(number)?.ok_or(Wrong::Failed)?;
            may_change(&record, number)?;
            if half(&record, at::LINKS) > 1 {
                return Err(fixed("a file with more than one name", number));
            }
            let mode = mode(half(&record, at::MODE));
            put(&mut record, at::MODE, &mode.to_le_bytes())?;
            changes_content(&mut record, &content, leaf, size, time)?;
            this.puts_record(number, &record)?;
            Ok(number)
        })?;
        self.inode(number)
    }

    /// Make a directory of this name.
    ///
    /// # Errors
    /// [`Wrong`].
    pub fn makes_directory(
        &mut self,
        directory: &Node,
        name: &[u8],
        time: u64,
    ) -> Result<(), Wrong> {
        let above = u32::try_from(directory.number).map_err(|_| Wrong::Failed)?;
        self.changes(false, |this| {
            if this.named(directory, name)?.is_some() {
                return Err(Wrong::There);
            }
            let (number, mut record) = this.new_record(directory, 0o040_755, 2, time)?;
            put(&mut record, at::PARENT, &above.to_le_bytes())?;
            let content = this.no_names()?;
            changes_content(&mut record, &content, false, 0, time)?;
            this.puts_record(number, &record)?;
            this.puts_name(directory, name, Name::New(number), time)
        })
    }

    /// Have what has lost a name without it.
    fn loses_name(&mut self, node: &Node, time: u64) -> Result<(), Wrong> {
        let number = node.number;
        let mut record = self.record(number)?.ok_or(Wrong::Failed)?;
        may_change(&record, number)?;
        if node.facts.kind == Kind::Directory {
            if half(&record, at::FLAGS) & TOP != 0 {
                return Err(fixed("a volume within the volume", number));
            }
            let mut empty = true;
            let mut from = [0, 0];
            self.list(node, &mut from, |_| {
                empty = false;
                false
            })?;
            if !empty {
                return Err(Wrong::NotEmpty);
            }
            return self.removes_record(number);
        }
        let links = half(&record, at::LINKS);
        if links <= 1 {
            return self.removes_record(number);
        }
        put(
            &mut record,
            at::LINKS,
            &links.saturating_sub(1).to_le_bytes(),
        )?;
        touches(&mut record, time)?;
        self.puts_record(number, &record)
    }

    /// Take this name away, and what has it if it has no other.
    ///
    /// # Errors
    /// [`Wrong`].
    pub fn removes(&mut self, directory: &Node, name: &[u8], time: u64) -> Result<(), Wrong> {
        self.changes(true, |this| {
            this.directory(directory)?;
            let node = this.named(directory, name)?.ok_or(Wrong::Nothing)?;
            this.loses_name(&node, time)?;
            this.puts_name(directory, name, Name::Gone, time)
        })
    }

    /// Whether this directory is in that one, or is it.
    fn is_within(&mut self, directory: &Node, that: u64) -> Result<bool, Wrong> {
        let mut number = directory.number;
        let mut last = 0;
        for _ in 0..MOST_DEEP {
            if number == that {
                return Ok(true);
            }
            // The root is in itself.
            if number == last || number == 2 {
                return Ok(false);
            }
            last = number;
            let record = self.record(number)?;
            let record = record.ok_or(damaged("a directory without one above", number))?;
            number = u64::from(half(&record, at::PARENT));
            if number == 0 {
                // An old one doesn't say.
                return Err(fixed("a directory without one above", last));
            }
        }
        Err(damaged("directories in a circle", directory.number))
    }

    /// What has the first name has the second one instead.
    ///
    /// # Errors
    /// [`Wrong`].
    pub fn moves(
        &mut self,
        (from, name): (&Node, &[u8]),
        (to, new): (&Node, &[u8]),
        how: How,
        time: u64,
    ) -> Result<(), Wrong> {
        let above = u32::try_from(to.number).map_err(|_| Wrong::Failed)?;
        self.changes(false, |this| {
            this.directory(from)?;
            this.directory(to)?;
            let node = this.named(from, name)?.ok_or(Wrong::Nothing)?;
            let there = this.named(to, new)?;
            let mut record = this.record(node.number)?.ok_or(Wrong::Failed)?;
            may_change(&record, node.number)?;
            let is_directory = node.facts.kind == Kind::Directory;
            if let Some(there) = &there {
                if how == How::New {
                    return Err(Wrong::There);
                }
                if is_directory || there.facts.kind == Kind::Directory {
                    return Err(Wrong::NotThat);
                }
                if there.number == node.number {
                    // Both names are one file's, or are one name.
                    return Err(Wrong::There);
                }
                this.loses_name(there, time)?;
            }
            if is_directory {
                if half(&record, at::FLAGS) & TOP != 0 {
                    return Err(fixed("a volume within the volume", node.number));
                }
                if this.is_within(to, node.number)? {
                    return Err(Wrong::NotThat);
                }
                put(&mut record, at::PARENT, &above.to_le_bytes())?;
            }
            touches(&mut record, time)?;
            this.puts_record(node.number, &record)?;
            this.puts_name(from, name, Name::Gone, time)?;
            let what = match there {
                Some(_) => Name::Now(node.number),
                None => Name::New(node.number),
            };
            this.puts_name(to, new, what, time)
        })
    }
}
