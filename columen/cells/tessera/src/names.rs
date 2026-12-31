//! Changes of a directory: one name more, one less, or another file under
//! it (docs/spec/columen-store-writing.md §3). What is on the disk stays;
//! the manifests on the way to the name are made anew.

use crate::commit::{Desk, Source};
use crate::making::What;
use crate::packs::Hash;
use crate::volume::{child_with, hash_of, last_before, Entries, Entry, Tessera, DEEPEST};
use columen_files::blocks::Disk;
use columen_files::{damaged, Wrong};
use tessera_decode::le::u64_at;
use tessera_decode::manifest::{dir_btree_node, DIRECTORY, DIRECTORY_2L, DIRECTORY_BTREE};

/// The most bytes of names in a directory that is one manifest. A larger
/// one becomes a tree.
pub const MOST_FLAT: usize = 4096;
/// The most names in a leaf of a tree, and children of a node.
pub const LEAF: usize = 32;
/// See [`LEAF`].
pub const INNER: usize = 64;
/// The bytes of a child in a node: its last hash, its name.
const CHILD: usize = 40;

/// The room to make a tree of one manifest: that and one name more.
const FLAT_ROOM: usize = MOST_FLAT + 10 + 255;
/// The most names in that: each has one byte at least.
const FLAT_NAMES: usize = FLAT_ROOM / 11 + 1;

/// What it takes to make a tree of a directory that was one manifest.
pub struct Sorting {
    bytes: [u8; FLAT_ROOM],
    /// The hash of each name, and where its entry begins.
    order: [(u64, usize); FLAT_NAMES],
}

impl Sorting {
    /// With nothing in it.
    pub const NONE: Sorting = Sorting {
        bytes: [0; FLAT_ROOM],
        order: [(0, 0); FLAT_NAMES],
    };
}

/// What becomes of a name.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Name {
    /// It isn't there yet, and is to be this inode's.
    New(u64),
    /// It is there, and is to be this inode's.
    Now(u64),
    /// It is there, and is not to be any more.
    Gone,
}

/// A node of a directory in place of one: none, one, or two, each with its
/// last hash.
type Instead = [Option<(u64, Hash)>; 2];

/// How a row of entries changes: at this one, so many go, and this one
/// comes.
struct Change<'a> {
    at: usize,
    go: usize,
    comes: Option<Entry<'a>>,
}

impl<'a> Change<'a> {
    /// What this does to these entries, in the order that `after` says: an
    /// entry is behind the name.
    fn new(
        entries: &Entries<'a>,
        name: &'a [u8],
        hash: u64,
        what: Name,
        odd: Wrong,
        after: impl Fn(&Entry<'a>) -> bool,
    ) -> Result<Change<'a>, Wrong> {
        let mut at = None;
        let mut count = 0usize;
        for entry in entries.clone() {
            let entry = entry.ok_or(odd)?;
            if entry.name == name {
                let comes = match what {
                    Name::New(_) => return Err(Wrong::There),
                    Name::Now(inode) => Some(Entry { inode, ..entry }),
                    Name::Gone => None,
                };
                return Ok(Change {
                    at: count,
                    go: 1,
                    comes,
                });
            }
            if at.is_none() && after(&entry) {
                at = Some(count);
            }
            count = count.saturating_add(1);
        }
        let Name::New(inode) = what else {
            return Err(Wrong::Nothing);
        };
        Ok(Change {
            at: at.unwrap_or(count),
            go: 0,
            comes: Some(Entry { hash, inode, name }),
        })
    }

    /// The entries as they are then.
    fn over(&self, entries: &Entries<'a>) -> impl Iterator<Item = Option<Entry<'a>>> + use<'a> {
        let before = entries.clone().take(self.at);
        let behind = entries.clone().skip(self.at.saturating_add(self.go));
        before.chain(self.comes.map(Some)).chain(behind)
    }
}

/// Put an entry into the manifest that is being made.
fn puts(desk: &mut Desk, entry: &Entry<'_>, hashed: bool) -> Result<(), Wrong> {
    let length = u16::try_from(entry.name.len()).map_err(|_| Wrong::Failed)?;
    let press = &mut desk.press;
    if hashed {
        press.puts(&entry.hash.to_le_bytes())?;
    }
    press.puts(&entry.inode.to_le_bytes())?;
    press.puts(&length.to_le_bytes())?;
    press.puts(entry.name)?;
    press.counts(1);
    Ok(())
}

/// Begin a node of a tree.
fn begins_node(desk: &mut Desk, leaf: bool) -> Result<(), Wrong> {
    desk.press.begins(DIRECTORY_BTREE);
    desk.press.puts(&[u8::from(leaf), 0, 0, 0, 0, 0, 0, 0])
}

impl<D: Disk> Tessera<'_, D> {
    /// Have the manifest that was made as a blob.
    pub(crate) fn puts_press(&mut self, size: u64) -> Result<Hash, Wrong> {
        self.desk.as_mut().ok_or(Wrong::Failed)?.press.ends(size);
        self.puts_blob(What::Manifest, Source::Press)
    }

    /// A directory with nothing in it.
    ///
    /// # Errors
    /// [`Wrong`].
    pub(crate) fn no_names(&mut self) -> Result<Hash, Wrong> {
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        desk.press.begins(DIRECTORY);
        self.puts_press(0)
    }

    /// The directory of this content with one name changed: its new
    /// content.
    ///
    /// # Errors
    /// [`Wrong::There`], [`Wrong::Nothing`], and others.
    pub(crate) fn renames(
        &mut self,
        content: &Hash,
        name: &[u8],
        what: Name,
    ) -> Result<Hash, Wrong> {
        if *content == [0; 32] {
            return match what {
                Name::New(_) => self.first_name(name, what),
                _ => Err(Wrong::Nothing),
            };
        }
        let index = self.manifest(content)?;
        let slot = self.slot(index)?;
        let manifest = slot.manifest()?;
        match manifest.kind {
            DIRECTORY => {
                self.renames_flat(index, name, what)?;
                let press = &self.desk.as_ref().ok_or(Wrong::Failed)?.press;
                if press.body().len() > MOST_FLAT && press.body().len() <= FLAT_ROOM {
                    self.sorts()
                } else {
                    self.puts_press(0)
                }
            }
            DIRECTORY_2L if manifest.entry_count == 0 => self.first_name(name, what),
            DIRECTORY_2L => self.renames_in_part(content, name, what),
            DIRECTORY_BTREE => self.renames_in_tree(content, name, what),
            _ => Err(slot.odd()),
        }
    }

    fn first_name(&mut self, name: &[u8], what: Name) -> Result<Hash, Wrong> {
        let Name::New(inode) = what else {
            return Err(Wrong::Nothing);
        };
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        desk.press.begins(DIRECTORY);
        let hash = 0;
        puts(desk, &Entry { hash, inode, name }, false)?;
        self.puts_press(0)
    }

    /// Make the flat manifest of this slot anew. The smallest hash that
    /// one of its names may have is what it was, or the new name's.
    fn renames_flat(&mut self, index: usize, name: &[u8], what: Name) -> Result<(), Wrong> {
        let slot = self.manifests.get(index).ok_or(Wrong::Failed)?;
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        let manifest = slot.manifest()?;
        let odd = slot.odd();
        if manifest.kind != DIRECTORY {
            return Err(odd);
        }
        let entries = Entries::flat(manifest.body);
        let change = Change::new(&entries, name, 0, what, odd, |has| has.name > name)?;
        desk.press.begins(DIRECTORY);
        for entry in change.over(&entries) {
            puts(desk, &entry.ok_or(odd)?, false)?;
        }
        Ok(())
    }

    /// The same in a directory of two levels.
    fn renames_in_part(&mut self, top: &Hash, name: &[u8], what: Name) -> Result<Hash, Wrong> {
        let hash = hash_of(name);
        let index = self.manifest(top)?;
        let slot = self.slot(index)?;
        let odd = slot.odd();
        let manifest = slot.manifest()?;
        let begins = |n| u64_at(manifest.dir_bucket_at(n).ok()?, 0);
        let part = last_before(manifest.entry_count, hash, begins).map_err(|()| odd)?;
        // The first has also what is before it.
        let part = part.unwrap_or(0);
        let bucket = manifest.dir_bucket_at(part).map_err(|_| odd)?;
        let (first, bucket) = child_of(bucket).ok_or(odd)?;
        let index = self.manifest(&bucket)?;
        self.renames_flat(index, name, what)?;
        let left = self.desk.as_ref().ok_or(Wrong::Failed)?.press.count();
        let new = if left == 0 {
            None
        } else {
            let first = if matches!(what, Name::New(_)) {
                first.min(hash)
            } else {
                first
            };
            Some((first, self.puts_press(0)?))
        };

        let index = self.manifest(top)?;
        let slot = self.manifests.get(index).ok_or(Wrong::Failed)?;
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        let manifest = slot.manifest()?;
        desk.press.begins(DIRECTORY_2L);
        for number in 0..manifest.entry_count {
            let has = manifest.dir_bucket_at(number).map_err(|_| odd)?;
            let has = child_of(has).ok_or(odd)?;
            if let Some(child) = if number == part { new } else { Some(has) } {
                desk.puts_child(child)?;
            }
        }
        if desk.press.count() == 0 {
            return self.no_names();
        }
        self.puts_press(0)
    }

    /// The same in one that is a tree.
    fn renames_in_tree(&mut self, top: &Hash, name: &[u8], what: Name) -> Result<Hash, Wrong> {
        let hash = hash_of(name);
        let mut way = [([0; 32], 0usize); DEEPEST];
        let mut deep = 0usize;
        let mut at = *top;
        let deepest = damaged("a directory is too deep", 0);
        let mut new = loop {
            let index = self.manifest(&at)?;
            let slot = self.slot(index)?;
            let odd = slot.odd();
            let node = dir_btree_node(slot.bytes()).map_err(|_| odd)?;
            if node.leaf {
                break self.renames_in_leaf(index, name, hash, what)?;
            }
            let count = usize::try_from(node.count).map_err(|_| odd)?;
            let children = node.entries.as_chunks::<CHILD>().0.iter().take(count);
            let found = child_with(node.entries, count, hash);
            let (number, child) = match (found, what) {
                (Some((number, _, child)), _) => (number, child),
                // It becomes the last of the last.
                (None, Name::New(_)) => {
                    let last = children.enumerate().next_back();
                    let last = last.and_then(|(n, child)| Some((n, child_of(child)?.1)));
                    last.ok_or(odd)?
                }
                (None, _) => return Err(Wrong::Nothing),
            };
            *way.get_mut(deep).ok_or(deepest)? = (at, number);
            deep = deep.saturating_add(1);
            at = child;
        };
        while let Some(above) = deep.checked_sub(1) {
            let (at, number) = way.get(above).copied().ok_or(deepest)?;
            new = self.renames_in_node(&at, number, new, above == 0)?;
            deep = above;
        }
        match new {
            [None, None] => self.no_names(),
            [Some((_, one)), None] | [None, Some((_, one))] => Ok(one),
            [Some(left), Some(right)] => {
                let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
                begins_node(desk, false)?;
                desk.puts_child(left)?;
                desk.puts_child(right)?;
                self.puts_press(0)
            }
        }
    }

    /// Make this leaf anew, in two if it has too many names.
    fn renames_in_leaf(
        &mut self,
        index: usize,
        name: &[u8],
        hash: u64,
        what: Name,
    ) -> Result<Instead, Wrong> {
        let mut new = [None; 2];
        let (mut from, mut left) = (0usize, usize::MAX);
        for place in &mut new {
            let slot = self.manifests.get(index).ok_or(Wrong::Failed)?;
            let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
            let odd = slot.odd();
            let node = dir_btree_node(slot.bytes()).map_err(|_| odd)?;
            let entries = Entries::hashed(node.entries).of(node.count);
            // As the kernel has them: by the hash, by the length, by the
            // name.
            let key = (hash, name.len(), name);
            let change = Change::new(&entries, name, hash, what, odd, |has| {
                (has.hash, has.name.len(), has.name) > key
            })?;
            let count = change.over(&entries).count();
            if left == usize::MAX {
                left = count;
            }
            if left == 0 {
                break;
            }
            let split = if count > LEAF && from == 0 {
                splits(change.over(&entries), count / 2)
            } else {
                None
            };
            let until = split.unwrap_or(count);
            begins_node(desk, true)?;
            let mut last = 0;
            for entry in change.over(&entries).take(until).skip(from) {
                let entry = entry.ok_or(odd)?;
                last = entry.hash;
                puts(desk, &entry, true)?;
            }
            left = count.saturating_sub(until);
            from = until;
            *place = Some((last, self.puts_press(0)?));
        }
        Ok(new)
    }

    /// Make this node anew with these in place of one child.
    fn renames_in_node(
        &mut self,
        at: &Hash,
        number: usize,
        new: Instead,
        is_top: bool,
    ) -> Result<Instead, Wrong> {
        let mut nodes = [None; 2];
        let index = self.manifest(at)?;
        let mut from = 0usize;
        for place in &mut nodes {
            let slot = self.manifests.get(index).ok_or(Wrong::Failed)?;
            let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
            let odd = slot.odd();
            let node = dir_btree_node(slot.bytes()).map_err(|_| odd)?;
            let count = usize::try_from(node.count).map_err(|_| odd)?;
            let children = node.entries.as_chunks::<CHILD>().0.iter().take(count);
            let children = children.filter_map(|child| child_of(child));
            let before = children.clone().take(number);
            let behind = children.skip(number.saturating_add(1));
            let all = before.chain(new.into_iter().flatten()).chain(behind);
            let count = all.clone().count();
            if from >= count {
                break;
            }
            if let (true, 1, Some(child)) = (is_top, count, all.clone().next()) {
                // The one child is the top then.
                *place = Some(child);
                break;
            }
            let until = if count > INNER && from == 0 {
                count / 2
            } else {
                count
            };
            begins_node(desk, false)?;
            let mut last = 0;
            for child in all.take(until).skip(from) {
                last = child.0;
                desk.puts_child(child)?;
            }
            from = until;
            *place = Some((last, self.puts_press(0)?));
        }
        Ok(nodes)
    }

    /// Make a tree of the flat directory that was made.
    fn sorts(&mut self) -> Result<Hash, Wrong> {
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        let Desk { press, sorting, .. } = &mut **desk;
        let all = press.body();
        let length = all.len();
        let to = sorting.bytes.get_mut(..length).ok_or(Wrong::Failed)?;
        to.copy_from_slice(all);
        let mut count = 0usize;
        let mut at = 0usize;
        let odd = damaged("a manifest", 0);
        for entry in Entries::flat(all) {
            let entry = entry.ok_or(odd)?;
            let place = sorting.order.get_mut(count).ok_or(Wrong::Failed)?;
            *place = (hash_of(entry.name), at);
            count = count.saturating_add(1);
            at = at.saturating_add(10).saturating_add(entry.name.len());
        }
        let order = sorting.order.get_mut(..count).ok_or(Wrong::Failed)?;
        order.sort_unstable();
        let mut leaves = [None; FLAT_NAMES / LEAF + 1];
        let mut from = 0usize;
        for leaf in &mut leaves {
            let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
            begins_node(desk, true)?;
            let Desk { sorting, press, .. } = &mut **desk;
            let order = sorting.order.get(from..count).unwrap_or(&[]);
            let mut last = 0;
            let mut taken = 0usize;
            for (hash, at) in order {
                // Those of one hash are never parted.
                if taken >= LEAF && *hash != last {
                    break;
                }
                let entry = sorting.bytes.get(*at..length).map(Entries::flat);
                let entry = entry.and_then(|mut entry| entry.next().flatten());
                let entry = entry.ok_or(odd)?;
                press.puts(&hash.to_le_bytes())?;
                press.puts(&entry.inode.to_le_bytes())?;
                let length = u16::try_from(entry.name.len()).map_err(|_| odd)?;
                press.puts(&length.to_le_bytes())?;
                press.puts(entry.name)?;
                press.counts(1);
                last = *hash;
                taken = taken.saturating_add(1);
            }
            if taken == 0 {
                break;
            }
            from = from.saturating_add(taken);
            *leaf = Some((last, self.puts_press(0)?));
        }
        let desk = self.desk.as_mut().ok_or(Wrong::Failed)?;
        begins_node(desk, false)?;
        for leaf in leaves.into_iter().flatten() {
            desk.puts_child(leaf)?;
        }
        self.puts_press(0)
    }
}

const _: () = assert!(FLAT_NAMES / LEAF < INNER);

impl Desk {
    /// Put a child into the manifest that is being made.
    fn puts_child(&mut self, (hash, name): (u64, Hash)) -> Result<(), Wrong> {
        self.press.puts(&hash.to_le_bytes())?;
        self.press.puts(&name)?;
        self.press.counts(1);
        Ok(())
    }
}

/// Behind which of these a leaf is parted: half of them or a few more,
/// since names of one hash have to be in one leaf to be found.
fn splits<'a>(entries: impl Iterator<Item = Option<Entry<'a>>>, half: usize) -> Option<usize> {
    let mut last = None;
    for (number, entry) in entries.enumerate() {
        let hash = entry?.hash;
        if number >= half && last != Some(hash) {
            return Some(number);
        }
        last = Some(hash);
    }
    None
}

/// The hash and the name of a child or of a part.
fn child_of(bytes: &[u8]) -> Option<(u64, Hash)> {
    let hash = u64_at(bytes, 0)?;
    let name = bytes.get(8..)?.first_chunk()?;
    Some((hash, *name))
}
