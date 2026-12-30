//! B+trees: the tables of inodes, of packs, and of which pack a blob is in.

use columen_files::blocks::{Blocks, Disk};
use columen_files::{damaged, Wrong};
use tessera_decode::btree::{self, Shape};
use tessera_decode::codec::{off, BTREE_NODE_HEADER_SIZE};
use tessera_decode::le::{range, u32_at, u64_at, u8_at};

/// The deepest tree.
const DEEPEST: usize = 16;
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

/// An entry.
pub type Entry<const K: usize, const V: usize> = ([u8; K], [u8; V]);

impl<const K: usize, const V: usize> Kind<K, V> {
    const fn wrong(self, at: u64) -> Wrong {
        damaged(self.name, at)
    }

    /// The sizes, and how many entries a leaf and an inner node may have.
    fn shape(self) -> Option<Shape> {
        let key_size = u32::try_from(K).ok()?;
        let value_size = u32::try_from(V).ok()?;
        let room = u32::try_from(columen_files::blocks::BLOCK - BTREE_NODE_HEADER_SIZE).ok()?;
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
    fn node<'b, D: Disk>(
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
        // The one by whose key the way down goes. Whatever is to the right
        // of it is all behind the key.
        let mut key = key;
        for _ in 0..columen_files::blocks::MOST_STEPS {
            let bad = self.wrong(at);
            let node = self.node(blocks, at)?;
            let index = key.map(|key| node.search(key).0);
            if node.leaf {
                // One behind the last that is not greater.
                let next = index.map_or(0, |index| index.saturating_add(1));
                let next = u32::try_from(next).map_err(|_| bad)?;
                if next < node.count {
                    let entry = node.entry(next).ok_or(bad)?;
                    let goes_on = key.is_none_or(|key| entry.0 > *key);
                    return goes_on.then_some(Some(entry)).ok_or(bad);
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
            key = None;
        }
        Err(self.wrong(at))
    }
}

struct Node<'b, const K: usize, const V: usize> {
    leaf: bool,
    count: u32,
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

    fn entry(&self, index: u32) -> Option<Entry<K, V>> {
        let at = self.at(index)?;
        let key = range(self.bytes, at, K)?.try_into().ok()?;
        let value = range(self.bytes, at.checked_add(K)?, V)?.try_into().ok()?;
        Some((key, value))
    }

    fn child(&self, index: u32) -> Option<u64> {
        u64_at(self.bytes, self.at(index)?.checked_add(K)?)
    }
}
