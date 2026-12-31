//! B+trees: the tables of inodes, of packs, and of which pack a blob is in.

use crate::nodes::Nodes;
use columen_files::blocks::{Blocks, Disk, BLOCK};
use columen_files::{damaged, Wrong};
use tessera_decode::btree::{self, Shape};
use tessera_decode::codec::{off, BTREE_NODE_HEADER_SIZE, MAGIC_BTREE_NODE};
use tessera_decode::crc::crc32;
use tessera_decode::le::{range, u32_at, u64_at, u8_at};

/// The deepest tree.
pub const DEEPEST: usize = 16;
/// The bytes of an inner node's value: where the child is.
const CHILD: u32 = 8;

/// A kind of tree, with keys of `K` bytes and values of `V`.
#[derive(Clone, Copy)]
pub struct Kind<const K: usize, const V: usize> {
    kind: u8,
    /// What it is called where it is damaged.
    name: &'static str,
}

/// Inodes by their number.
pub const INODES: Kind<4, 144> = Kind {
    kind: 0,
    name: "a table of inodes",
};
/// Packs by their name.
pub const PACKS: Kind<16, 64> = Kind {
    kind: 1,
    name: "a table of packs",
};
/// The names of packs by the hash of a blob in it.
pub const BLOBS: Kind<32, 16> = Kind {
    kind: 5,
    name: "a table of blobs",
};

/// Free runs of blocks for packs: how many there are by the first, which is
/// little-endian, so their order is no order of places.
pub const FREE: Kind<8, 8> = Kind {
    kind: 2,
    name: "a table of free blocks",
};
/// The roots that a commit had, by its generation.
pub const SNAPSHOTS: Kind<8, 64> = Kind {
    kind: 3,
    name: "a table of snapshots",
};
/// Limits of directories, which are only carried over.
pub const QUOTAS: Kind<8, 128> = Kind {
    kind: 4,
    name: "a table of limits",
};
/// Runs of blocks that are neither free nor in a pack, likewise.
pub const DEAD: Kind<8, 24> = Kind {
    kind: 6,
    name: "a table of dead blocks",
};

/// An entry.
pub type Entry<const K: usize, const V: usize> = ([u8; K], [u8; V]);

impl<const K: usize, const V: usize> Kind<K, V> {
    /// What is wrong if a node of it is, at this block.
    pub const fn wrong(self, at: u64) -> Wrong {
        damaged(self.name, at)
    }

    /// The sizes, and how many entries a leaf and an inner node may have.
    fn shape(self) -> Option<Shape> {
        let key_size = u32::try_from(K).ok()?;
        let value_size = u32::try_from(V).ok()?;
        let room = u32::try_from(BLOCK - BTREE_NODE_HEADER_SIZE).ok()?;
        let most = |value: u32| room.checked_div(key_size.checked_add(value)?);
        Some(Shape {
            tree_kind: self.kind,
            key_size,
            value_size,
            inner_value_size: CHILD,
            leaf_fanout: most(value_size)?,
            inner_fanout: most(CHILD)?,
        })
    }

    /// The node at this block, which is one of this tree's: whether it is a
    /// leaf, how many entries it has, and it.
    pub fn node<'b, D: Disk>(
        self,
        blocks: &'b mut Blocks<'_, D>,
        at: u64,
    ) -> Result<Node<'b, K, V>, Wrong> {
        let bad = self.wrong(at);
        let shape = self.shape().ok_or(bad)?;
        let bytes = blocks.block(at)?;
        btree::node_check(bytes, &shape).map_err(|_| bad)?;
        Ok(Node {
            leaf: u8_at(bytes, off::BH_NODE_KIND).ok_or(bad)? == 0,
            count: u32_at(bytes, off::BH_ENTRY_COUNT).ok_or(bad)?,
            shape,
            bytes,
        })
    }

    /// The value of this key, if there is one.
    pub fn get<D: Disk>(
        self,
        blocks: &mut Blocks<'_, D>,
        root: u64,
        key: &[u8; K],
    ) -> Result<Option<[u8; V]>, Wrong> {
        let mut at = root;
        for _ in 0..DEEPEST {
            let bad = self.wrong(at);
            let node = self.node(blocks, at)?;
            let (index, same) = node.search(key);
            if node.leaf {
                if !same {
                    return Ok(None);
                }
                let index = u32::try_from(index).map_err(|_| bad)?;
                return Ok(Some(node.entry(index).ok_or(bad)?.1));
            }
            if node.count == 0 {
                return Ok(None);
            }
            // What is before the first key would be in the first child.
            let index = u32::try_from(index).unwrap_or(0);
            at = node.child(index).ok_or(bad)?;
        }
        Err(self.wrong(at))
    }

    /// The first entry whose key is greater than this one, or the first of
    /// all.
    pub fn after<D: Disk>(
        self,
        blocks: &mut Blocks<'_, D>,
        root: u64,
        key: Option<&[u8; K]>,
    ) -> Result<Option<Entry<K, V>>, Wrong> {
        // The nodes to the right of the way down, the deepest last.
        let mut right = [0u64; DEEPEST];
        let mut held = 0usize;
        let mut at = root;
        for _ in 0..columen_files::blocks::MOST_STEPS {
            let bad = self.wrong(at);
            let node = self.node(blocks, at)?;
            let index = key.map(|key| node.search(key).0);
            if node.leaf {
                // One behind the last that is not greater.
                let next = index.map_or(0, |index| index.saturating_add(1));
                let next = u32::try_from(next).map_err(|_| bad)?;
                if next < node.count {
                    // The search has seen that its key is greater, in
                    // whatever order they are: so this goes on each time.
                    return node.entry(next).map(Some).ok_or(bad);
                }
            } else if node.count != 0 {
                let index = index.map_or(0, |index| u32::try_from(index).unwrap_or(0));
                let next = index.saturating_add(1);
                if next < node.count {
                    let place = right.get_mut(held).ok_or(bad)?;
                    *place = node.child(next).ok_or(bad)?;
                    held = held.saturating_add(1);
                }
                at = node.child(index).ok_or(bad)?;
                continue;
            }
            let Some(last) = held.checked_sub(1) else {
                return Ok(None);
            };
            at = right.get(last).copied().ok_or(bad)?;
            held = last;
        }
        Err(self.wrong(at))
    }
}

/// A node.
pub struct Node<'b, const K: usize, const V: usize> {
    /// It has values, not children.
    pub leaf: bool,
    /// How many entries it has.
    pub count: u32,
    shape: Shape,
    bytes: &'b [u8],
}

impl<const K: usize, const V: usize> Node<'_, K, V> {
    /// The bytes of an entry.
    fn size(&self) -> u32 {
        let value = if self.leaf {
            self.shape.value_size
        } else {
            CHILD
        };
        self.shape.key_size.saturating_add(value)
    }

    /// The last entry whose key is not greater, or -1, and whether it is
    /// the same.
    fn search(&self, key: &[u8; K]) -> (i32, bool) {
        btree::search(
            self.bytes,
            self.count,
            self.shape.key_size,
            self.size(),
            key,
        )
    }

    /// Where an entry begins.
    fn at(&self, index: u32) -> Option<usize> {
        let index = usize::try_from(index).ok()?;
        let size = usize::try_from(self.size()).ok()?;
        index.checked_mul(size)?.checked_add(BTREE_NODE_HEADER_SIZE)
    }

    /// An entry of a leaf.
    #[must_use]
    pub fn entry(&self, index: u32) -> Option<Entry<K, V>> {
        let at = self.at(index)?;
        let key = range(self.bytes, at, K)?.try_into().ok()?;
        let value = range(self.bytes, at.checked_add(K)?, V)?.try_into().ok()?;
        Some((key, value))
    }

    /// Which block a child is.
    #[must_use]
    pub fn child(&self, index: u32) -> Option<u64> {
        u64_at(self.bytes, self.at(index)?.checked_add(K)?)
    }
}

/// What it takes to change trees: every node that the last commit has is
/// left as it is, and another is written in its place.
pub struct Trees<'a, 'm, D> {
    /// The disk.
    pub blocks: &'a mut Blocks<'m, D>,
    /// Where nodes can be put.
    pub nodes: &'a mut Nodes,
    /// Room for the two halves of a node.
    pub halves: &'a mut [[u8; BLOCK]; 2],
    /// Whether this is to delete something.
    pub deletes: bool,
}

/// Which way was taken: each node, and which of its entries.
struct Path {
    steps: [(u64, u32); DEEPEST],
    count: usize,
}

impl Path {
    const NONE: Path = Path {
        steps: [(0, 0); DEEPEST],
        count: 0,
    };

    fn push(&mut self, at: u64, index: u32) -> Option<()> {
        *self.steps.get_mut(self.count)? = (at, index);
        self.count = self.count.checked_add(1)?;
        Some(())
    }

    fn pop(&mut self) -> Option<(u64, u32)> {
        self.count = self.count.checked_sub(1)?;
        self.steps.get(self.count).copied()
    }
}

/// Say in its first bytes what a node is.
fn head(bytes: &mut [u8; BLOCK], shape: &Shape, leaf: bool, count: u32) -> Option<()> {
    let value = if leaf { shape.value_size } else { CHILD };
    let before: &mut [u8] = bytes.get_mut(..BTREE_NODE_HEADER_SIZE)?;
    before.fill(0);
    let mut put = |at: usize, what: &[u8]| {
        let to = before.get_mut(at..at.checked_add(what.len())?)?;
        to.copy_from_slice(what);
        Some(())
    };
    put(0, MAGIC_BTREE_NODE)?;
    put(4, &1u16.to_le_bytes())?;
    put(off::BH_NODE_KIND, &[u8::from(!leaf)])?;
    put(off::BH_TREE_KIND, &[shape.tree_kind])?;
    put(off::BH_ENTRY_COUNT, &count.to_le_bytes())?;
    put(off::BH_KEY_SIZE, &shape.key_size.to_le_bytes())?;
    put(off::BH_VALUE_SIZE, &value.to_le_bytes())?;
    let sum = crc32(before.get(..off::BH_CRC32)?);
    let to = before.get_mut(off::BH_CRC32..)?.first_chunk_mut()?;
    *to = sum.to_le_bytes();
    Some(())
}

impl<D: Disk> Trees<'_, '_, D> {
    /// This node, or another with the same in it, that can be changed.
    fn own(&mut self, at: u64) -> Result<u64, Wrong> {
        if self.nodes.is_fresh(at) {
            return Ok(at);
        }
        let new = self.nodes.takes(self.deletes)?;
        let bytes = *self.blocks.block(at)?;
        *self.blocks.blank(new)? = bytes;
        self.nodes.gives(at);
        Ok(new)
    }

    /// The root of a tree with nothing in it.
    fn begins<const K: usize, const V: usize>(&mut self, kind: Kind<K, V>) -> Result<u64, Wrong> {
        let root = self.nodes.takes(self.deletes)?;
        let shape = kind.shape().ok_or(kind.wrong(root))?;
        let bytes = self.blocks.blank(root)?;
        head(bytes, &shape, true, 0).ok_or(kind.wrong(root))?;
        Ok(root)
    }

    fn gives(&mut self, at: u64) {
        if self.nodes.is_fresh(at) {
            self.blocks.drops(at);
        }
        self.nodes.gives(at);
    }

    /// Have this value for this key, whether or not there was one.
    ///
    /// # Errors
    /// [`Wrong`]. The tree is as it was or half changed then: the commit
    /// has to be given up.
    pub fn puts<const K: usize, const V: usize>(
        &mut self,
        kind: Kind<K, V>,
        root: &mut u64,
        key: &[u8; K],
        value: &[u8; V],
    ) -> Result<(), Wrong> {
        let mut path = Path::NONE;
        *root = match *root {
            0 => self.begins(kind)?,
            root => self.own(root)?,
        };
        let mut at = *root;
        let bad = |at| kind.wrong(at);
        // Down to the leaf, with nodes that can be changed.
        let (mut index, same) = loop {
            let node = kind.node(self.blocks, at)?;
            let (index, same) = node.search(key);
            if node.leaf {
                break (index, same);
            }
            // The key of the first child is the lowest that is in it.
            let index = u32::try_from(index).ok();
            let child = node.child(index.unwrap_or(0)).filter(|_| node.count != 0);
            let child = child.ok_or(bad(at))?;
            let size = node.size();
            let new = self.own(child)?;
            let bytes = self.blocks.change(at)?;
            let mut write = |from, what: &[u8]| {
                btree::entry_write(bytes, size, index.unwrap_or(0), from, what).map_err(|_| bad(at))
            };
            if index.is_none() {
                write(0, key)?;
            }
            write(size.saturating_sub(CHILD), &new.to_le_bytes())?;
            path.push(at, index.unwrap_or(0)).ok_or(bad(at))?;
            at = new;
        };
        if same {
            let index = u32::try_from(index).map_err(|_| bad(at))?;
            let size = kind.node(self.blocks, at)?.size();
            let from = u32::try_from(K).map_err(|_| bad(at))?;
            let bytes = self.blocks.change(at)?;
            return btree::entry_write(bytes, size, index, from, value).map_err(|_| bad(at));
        }
        // Up again, as long as there is a new node to be named.
        let mut more: Option<([u8; K], u64)> = None;
        loop {
            let after = u32::try_from(index.saturating_add(1)).map_err(|_| bad(at))?;
            let new = match more {
                None => self.insert(kind, at, after, key, value)?,
                Some((key, child)) => self.insert(kind, at, after, &key, &child.to_le_bytes())?,
            };
            let Some((key, right)) = new else {
                return Ok(());
            };
            let Some((above, was)) = path.pop() else {
                // The root is in two: there is one above them.
                let first = kind.first_key(self.blocks, at)?;
                let shape = kind.shape().ok_or(bad(at))?;
                let above = self.nodes.takes(self.deletes)?;
                let bytes = self.blocks.blank(above)?;
                head(bytes, &shape, false, 0).ok_or(bad(at))?;
                self.insert(kind, above, 0, &first, &at.to_le_bytes())?;
                self.insert(kind, above, 1, &key, &right.to_le_bytes())?;
                *root = above;
                return Ok(());
            };
            more = Some((key, right));
            at = above;
            index = i32::try_from(was).map_err(|_| bad(at))?;
        }
    }

    /// Put an entry into this node, which can be changed. If it was full it
    /// is in two then: the first key of the second, and where that is.
    fn insert<const K: usize, const V: usize>(
        &mut self,
        kind: Kind<K, V>,
        at: u64,
        index: u32,
        key: &[u8; K],
        value: &[u8],
    ) -> Result<Option<([u8; K], u64)>, Wrong> {
        let bad = kind.wrong(at);
        let node = kind.node(self.blocks, at)?;
        let (leaf, count, size, shape) = (node.leaf, node.count, node.size(), node.shape);
        let most = if leaf {
            shape.leaf_fanout
        } else {
            shape.inner_fanout
        };
        if count < most {
            let bytes = self.blocks.change(at)?;
            btree::insert(bytes, count, size, index, key, value).map_err(|_| bad)?;
            head(bytes, &shape, leaf, count.saturating_add(1)).ok_or(bad)?;
            return Ok(None);
        }
        let [left, right] = self.halves;
        left.fill(0);
        right.fill(0);
        let split = btree::split_insert(node.bytes, count, size, index, key, value, left, right);
        let (in_left, in_right) = split.map_err(|_| bad)?;
        head(left, &shape, leaf, in_left).ok_or(bad)?;
        head(right, &shape, leaf, in_right).ok_or(bad)?;
        let first = right.get(BTREE_NODE_HEADER_SIZE..);
        let first = first.and_then(|bytes| bytes.first_chunk()).copied();
        let first = first.ok_or(bad)?;
        let new = self.nodes.takes(self.deletes)?;
        *self.blocks.change(at)? = *left;
        *self.blocks.blank(new)? = *right;
        Ok(Some((first, new)))
    }

    /// Have no value for this key. Whether there was one.
    ///
    /// # Errors
    /// As [`Self::puts`].
    pub fn removes<const K: usize, const V: usize>(
        &mut self,
        kind: Kind<K, V>,
        root: &mut u64,
        key: &[u8; K],
    ) -> Result<bool, Wrong> {
        if kind.get(self.blocks, *root, key)?.is_none() {
            return Ok(false);
        }
        let bad = |at| kind.wrong(at);
        let mut path = Path::NONE;
        *root = self.own(*root)?;
        let mut at = *root;
        let mut index = loop {
            let node = kind.node(self.blocks, at)?;
            let (index, _) = node.search(key);
            if node.leaf {
                break u32::try_from(index).map_err(|_| bad(at))?;
            }
            let index = u32::try_from(index).unwrap_or(0);
            let child = node.child(index).filter(|_| node.count != 0);
            let child = child.ok_or(bad(at))?;
            let size = node.size();
            let new = self.own(child)?;
            let bytes = self.blocks.change(at)?;
            let from = size.saturating_sub(CHILD);
            btree::entry_write(bytes, size, index, from, &new.to_le_bytes())
                .map_err(|_| bad(at))?;
            path.push(at, index).ok_or(bad(at))?;
            at = new;
        };
        loop {
            let node = kind.node(self.blocks, at)?;
            let (leaf, count, size, shape) = (node.leaf, node.count, node.size(), node.shape);
            let left = count.checked_sub(1).ok_or(bad(at))?;
            if left == 0 {
                if let Some((above, was)) = path.pop() {
                    self.gives(at);
                    at = above;
                    index = was;
                    continue;
                }
            }
            let bytes = self.blocks.change(at)?;
            btree::remove(bytes, count, size, index).map_err(|_| bad(at))?;
            // A tree of nothing is a leaf with nothing in it.
            head(bytes, &shape, leaf || left == 0, left).ok_or(bad(at))?;
            break;
        }
        // A root with one child is one too many.
        for _ in 0..DEEPEST {
            let node = kind.node(self.blocks, *root)?;
            if node.leaf || node.count != 1 {
                return Ok(true);
            }
            let child = node.child(0).ok_or(bad(*root))?;
            self.gives(*root);
            *root = child;
        }
        Err(bad(*root))
    }
}

impl<const K: usize, const V: usize> Kind<K, V> {
    /// The first key of this node.
    fn first_key<D: Disk>(self, blocks: &mut Blocks<'_, D>, at: u64) -> Result<[u8; K], Wrong> {
        let node = self.node(blocks, at)?;
        let bytes = node.at(0).and_then(|at| range(node.bytes, at, K));
        bytes
            .and_then(|key| key.try_into().ok())
            .ok_or(self.wrong(at))
    }
}
