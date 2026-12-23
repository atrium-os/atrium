//! A balanced search tree (AVL) whose links are in the nodes
//! themselves: what the kernel keeps each core's deadlines in (kernel
//! spec §8.1, review findings C-T-1 and C-T-4).
//!
//! Who waits with a deadline, and how many do, is the programs' to
//! choose, so nothing here is a walk of a list they can make long.
//! Putting a node in and taking any node out each go once down from
//! the root and once back up, and the height of a tree of `n` nodes is
//! under `1.45 * log2(n + 2)`: for every thread the widest physical
//! address could hold, under [`MOST_HEIGHT`]. Every operation counts
//! its steps, and a count over [`MOST_STEPS`] is a fault of the
//! kernel's, not a longer wait.
//!
//! The tree knows nothing of threads: it sees nodes through
//! [`Links`], which the kernel implements over the words of thread
//! objects and the tests over a table.

use crate::mem::Fault;

/// No tree the kernel can hold is higher: an AVL tree of this height
/// has more nodes than there are pages under 52 bits of address.
pub(crate) const MOST_HEIGHT: u8 = 60;

/// The most steps one operation takes. A step is counted for each
/// node gone down through (for the place of a new node, or for the
/// node after one that is taken out: fewer than the height) and for
/// each node gone back up through to the root (the height at most):
/// under twice [`MOST_HEIGHT`], and eight to spare. Rotations are not
/// steps of their own: each is made at a node that is counted.
pub(crate) const MOST_STEPS: u32 = 128;
const _: () = assert!(MOST_HEIGHT < 64 && MOST_STEPS == 2 * 60 + 8 && MOST_HEIGHT == 60);

/// The nodes of one tree, as whoever owns them keeps them.
pub(crate) trait Links {
    /// What names a node.
    type Node: Copy + PartialEq;
    /// What the tree is ordered by. No two nodes of a tree have the
    /// same.
    fn key(&self, n: Self::Node) -> Result<(u64, u64), Fault>;
    /// The node's child on one side.
    fn child(&self, n: Self::Node, right: bool) -> Result<Option<Self::Node>, Fault>;
    fn set_child(
        &mut self,
        n: Self::Node,
        right: bool,
        to: Option<Self::Node>,
    ) -> Result<(), Fault>;
    /// The node above it; none for the root.
    fn up(&self, n: Self::Node) -> Result<Option<Self::Node>, Fault>;
    fn set_up(&mut self, n: Self::Node, to: Option<Self::Node>) -> Result<(), Fault>;
    /// How high the tree below and with the node is: 1 for a leaf.
    fn height(&self, n: Self::Node) -> Result<u8, Fault>;
    fn set_height(&mut self, n: Self::Node, to: u8) -> Result<(), Fault>;
    fn root(&self) -> Result<Option<Self::Node>, Fault>;
    fn set_root(&mut self, to: Option<Self::Node>) -> Result<(), Fault>;
    /// The fault to stop with when the links at this node are not a
    /// tree's, or an operation took more steps than it may.
    fn broken(&self, at: Self::Node) -> Fault;
}

/// The steps of one operation.
struct Steps(u32);

impl Steps {
    fn one<L: Links>(&mut self, l: &L, at: L::Node) -> Result<(), Fault> {
        self.0 = self.0.saturating_add(1);
        if self.0 > MOST_STEPS {
            return Err(l.broken(at));
        }
        Ok(())
    }
}

fn high<L: Links>(l: &L, n: Option<L::Node>) -> Result<u8, Fault> {
    match n {
        None => Ok(0),
        Some(n) => l.height(n),
    }
}

fn sides<L: Links>(l: &L, n: L::Node) -> Result<(u8, u8), Fault> {
    Ok((high(l, l.child(n, false)?)?, high(l, l.child(n, true)?)?))
}

fn fix_height<L: Links>(l: &mut L, n: L::Node) -> Result<(), Fault> {
    let (left, right) = sides(l, n)?;
    let height = left.max(right).saturating_add(1);
    if height > MOST_HEIGHT {
        return Err(l.broken(n));
    }
    l.set_height(n, height)
}

/// `to` hangs where `from` hung: under `parent`, or as the root.
fn hang<L: Links>(
    l: &mut L,
    parent: Option<L::Node>,
    from: L::Node,
    to: Option<L::Node>,
) -> Result<(), Fault> {
    match parent {
        None => {
            if l.root()? != Some(from) {
                return Err(l.broken(from));
            }
            l.set_root(to)?;
        }
        Some(p) => {
            let right = l.child(p, true)? == Some(from);
            if !right && l.child(p, false)? != Some(from) {
                return Err(l.broken(p));
            }
            l.set_child(p, right, to)?;
        }
    }
    if let Some(to) = to {
        l.set_up(to, parent)?;
    }
    Ok(())
}

/// The node's child on the other side comes up in its place and the
/// node goes down on the side `right`. Returns the child.
fn rotate<L: Links>(l: &mut L, n: L::Node, right: bool) -> Result<L::Node, Fault> {
    let Some(c) = l.child(n, !right)? else {
        return Err(l.broken(n));
    };
    let inner = l.child(c, right)?;
    let parent = l.up(n)?;
    hang(l, parent, n, Some(c))?;
    l.set_child(n, !right, inner)?;
    if let Some(inner) = inner {
        l.set_up(inner, Some(n))?;
    }
    l.set_child(c, right, Some(n))?;
    l.set_up(n, Some(c))?;
    fix_height(l, n)?;
    fix_height(l, c)?;
    Ok(c)
}

/// From a node whose subtree has changed up to the root: every height
/// is set again, and a node one of whose sides is two higher than the
/// other is put right by one rotation or two.
fn retrace<L: Links>(l: &mut L, from: Option<L::Node>, steps: &mut Steps) -> Result<(), Fault> {
    let mut at = from;
    while let Some(mut n) = at {
        steps.one(l, n)?;
        fix_height(l, n)?;
        let (left, right) = sides(l, n)?;
        if left > right.saturating_add(1) {
            let Some(c) = l.child(n, false)? else {
                return Err(l.broken(n));
            };
            let (inner_left, inner_right) = sides(l, c)?;
            if inner_right > inner_left {
                rotate(l, c, false)?;
            }
            n = rotate(l, n, true)?;
        } else if right > left.saturating_add(1) {
            let Some(c) = l.child(n, true)? else {
                return Err(l.broken(n));
            };
            let (inner_left, inner_right) = sides(l, c)?;
            if inner_left > inner_right {
                rotate(l, c, true)?;
            }
            n = rotate(l, n, false)?;
        }
        at = l.up(n)?;
    }
    Ok(())
}

/// Put a node that is in no tree into this one. Returns the steps it
/// took.
///
/// # Errors
/// The owner's fault if a node with the same key is in the tree, the
/// links are not a tree's, or the steps ran out.
pub(crate) fn insert<L: Links>(l: &mut L, x: L::Node) -> Result<u32, Fault> {
    let mut steps = Steps(0);
    l.set_child(x, false, None)?;
    l.set_child(x, true, None)?;
    l.set_height(x, 1)?;
    let key = l.key(x)?;
    let Some(mut at) = l.root()? else {
        l.set_up(x, None)?;
        l.set_root(Some(x))?;
        return Ok(0);
    };
    loop {
        steps.one(l, at)?;
        let there = l.key(at)?;
        if there == key {
            return Err(l.broken(x));
        }
        let right = key > there;
        match l.child(at, right)? {
            Some(c) => at = c,
            None => {
                l.set_child(at, right, Some(x))?;
                l.set_up(x, Some(at))?;
                break;
            }
        }
    }
    retrace(l, Some(at), &mut steps)?;
    Ok(steps.0)
}

/// Take a node of this tree out of it, wherever in it the node is.
/// Returns the steps it took.
///
/// # Errors
/// The owner's fault if the links are not a tree's or the steps ran
/// out.
pub(crate) fn remove<L: Links>(l: &mut L, x: L::Node) -> Result<u32, Fault> {
    let mut steps = Steps(0);
    let parent = l.up(x)?;
    let from = match (l.child(x, false)?, l.child(x, true)?) {
        (Some(left), Some(right)) => {
            // The node after it, which has no left child, takes its
            // place.
            let mut next = right;
            while let Some(c) = l.child(next, false)? {
                steps.one(l, next)?;
                next = c;
            }
            let Some(above) = l.up(next)? else {
                return Err(l.broken(next));
            };
            let from = if above == x {
                next
            } else {
                let below = l.child(next, true)?;
                l.set_child(above, false, below)?;
                if let Some(below) = below {
                    l.set_up(below, Some(above))?;
                }
                l.set_child(next, true, Some(right))?;
                l.set_up(right, Some(next))?;
                above
            };
            l.set_child(next, false, Some(left))?;
            l.set_up(left, Some(next))?;
            hang(l, parent, x, Some(next))?;
            Some(from)
        }
        (one, None) | (None, one) => {
            hang(l, parent, x, one)?;
            parent
        }
    };
    l.set_child(x, false, None)?;
    l.set_child(x, true, None)?;
    l.set_up(x, None)?;
    l.set_height(x, 0)?;
    retrace(l, from, &mut steps)?;
    Ok(steps.0)
}

/// The node after the least one, which the caller names: the least
/// of what is to its right, or else the node above it.
///
/// # Errors
/// The owner's fault if the node has a left child (it is not the
/// least), or the steps ran out.
pub(crate) fn after_least<L: Links>(l: &L, least: L::Node) -> Result<Option<L::Node>, Fault> {
    if l.child(least, false)?.is_some() {
        return Err(l.broken(least));
    }
    let Some(mut next) = l.child(least, true)? else {
        return l.up(least);
    };
    let mut steps = Steps(0);
    while let Some(c) = l.child(next, false)? {
        steps.one(l, next)?;
        next = c;
    }
    Ok(Some(next))
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::indexing_slicing,
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        clippy::panic
    )]
    use super::*;

    const N: usize = 4096;

    #[derive(Clone, Copy)]
    struct Node {
        key: (u64, u64),
        left: Option<usize>,
        right: Option<usize>,
        up: Option<usize>,
        height: u8,
    }

    const NO_NODE: Node = Node {
        key: (0, 0),
        left: None,
        right: None,
        up: None,
        height: 0,
    };

    struct Table {
        nodes: [Node; N],
        root: Option<usize>,
    }

    impl Links for Table {
        type Node = usize;
        fn key(&self, n: usize) -> Result<(u64, u64), Fault> {
            Ok(self.nodes[n].key)
        }
        fn child(&self, n: usize, right: bool) -> Result<Option<usize>, Fault> {
            Ok(if right {
                self.nodes[n].right
            } else {
                self.nodes[n].left
            })
        }
        fn set_child(&mut self, n: usize, right: bool, to: Option<usize>) -> Result<(), Fault> {
            if right {
                self.nodes[n].right = to;
            } else {
                self.nodes[n].left = to;
            }
            Ok(())
        }
        fn up(&self, n: usize) -> Result<Option<usize>, Fault> {
            Ok(self.nodes[n].up)
        }
        fn set_up(&mut self, n: usize, to: Option<usize>) -> Result<(), Fault> {
            self.nodes[n].up = to;
            Ok(())
        }
        fn height(&self, n: usize) -> Result<u8, Fault> {
            Ok(self.nodes[n].height)
        }
        fn set_height(&mut self, n: usize, to: u8) -> Result<(), Fault> {
            self.nodes[n].height = to;
            Ok(())
        }
        fn root(&self) -> Result<Option<usize>, Fault> {
            Ok(self.root)
        }
        fn set_root(&mut self, to: Option<usize>) -> Result<(), Fault> {
            self.root = to;
            Ok(())
        }
        fn broken(&self, at: usize) -> Fault {
            Fault::BadAddress(at as u64)
        }
    }

    impl Table {
        fn new(key: impl Fn(usize) -> (u64, u64)) -> Table {
            let mut nodes = [NO_NODE; N];
            for (n, node) in nodes.iter_mut().enumerate() {
                node.key = key(n);
            }
            Table { nodes, root: None }
        }

        /// Through the tree in order by the links alone: every link,
        /// height and balance is looked at, the keys rise, and every
        /// node met is one of `inside`. Returns how many nodes there
        /// are, the least, and the one after it.
        fn walk(&self, inside: &[bool; N]) -> (usize, Option<usize>, Option<usize>) {
            let Some(mut at) = self.root else {
                return (0, None, None);
            };
            assert_eq!(self.nodes[at].up, None);
            while let Some(l) = self.nodes[at].left {
                at = l;
            }
            let (mut count, mut first, mut second) = (0, None, None);
            let mut before: Option<(u64, u64)> = None;
            loop {
                let n = self.nodes[at];
                let h = |c: Option<usize>| c.map_or(0u8, |c| self.nodes[c].height);
                assert_eq!(n.height, h(n.left).max(h(n.right)) + 1, "height of {at}");
                assert!(h(n.left).abs_diff(h(n.right)) <= 1, "balance of {at}");
                for c in [n.left, n.right].into_iter().flatten() {
                    assert_eq!(self.nodes[c].up, Some(at), "the node above {c}");
                }
                assert!(inside[at], "{at} is in the tree");
                assert!(before.is_none_or(|b| b < n.key), "order at {at}");
                before = Some(n.key);
                match count {
                    0 => first = Some(at),
                    1 => second = Some(at),
                    _ => {}
                }
                count += 1;
                assert!(count <= N, "a circle");
                if let Some(mut next) = n.right {
                    while let Some(l) = self.nodes[next].left {
                        next = l;
                    }
                    at = next;
                    continue;
                }
                loop {
                    let Some(up) = self.nodes[at].up else {
                        return (count, first, second);
                    };
                    let from_left = self.nodes[up].left == Some(at);
                    assert!(from_left || self.nodes[up].right == Some(at));
                    at = up;
                    if from_left {
                        break;
                    }
                }
            }
        }

        fn height(&self) -> u32 {
            self.root.map_or(0, |r| u32::from(self.nodes[r].height))
        }
    }

    fn random(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    /// The height an AVL tree of `n` nodes cannot pass: the highest
    /// whose smallest tree has no more nodes than that.
    fn most_height(n: usize) -> u32 {
        let (mut smaller, mut small, mut height) = (0usize, 1usize, 1);
        while smaller + small < n {
            (smaller, small) = (small, smaller + small + 1);
            height += 1;
        }
        if n == 0 {
            0
        } else {
            height
        }
    }

    #[test]
    fn the_bound_on_the_height_holds_for_every_thread_there_can_be() {
        assert_eq!((most_height(1), most_height(2), most_height(4)), (1, 2, 3));
        assert_eq!((most_height(6), most_height(7)), (3, 4));
        // A thread is two pages; 52 bits of address hold under 2^39.
        assert!(most_height(1 << 39) < u32::from(MOST_HEIGHT));
        assert!(2 * u32::from(MOST_HEIGHT) < MOST_STEPS);
    }

    #[test]
    fn nodes_put_in_and_taken_out_in_any_order_stay_a_balanced_tree_in_order() {
        let mut seed = 0x9e37_79b9_7f4a_7c15;
        // Few deadlines, many alike: the second word tells them apart.
        let mut keys = [(0u64, 0u64); N];
        for (n, key) in keys.iter_mut().enumerate() {
            *key = (random(&mut seed) % 64, n as u64);
        }
        let mut t = Table::new(|n| keys[n]);
        let mut inside = [false; N];
        let mut count = 0usize;
        let mut most = 0;
        for round in 0..60_000 {
            let n = (random(&mut seed) % N as u64) as usize;
            let steps = if inside[n] {
                inside[n] = false;
                count -= 1;
                remove(&mut t, n).unwrap()
            } else {
                inside[n] = true;
                count += 1;
                insert(&mut t, n).unwrap()
            };
            most = most.max(steps);
            assert!(steps <= 2 * most_height(count + 1) + 2, "{steps}");
            if round % 97 == 0 || count < 8 {
                let (there, first, second) = t.walk(&inside);
                assert_eq!(there, count);
                assert!(t.height() <= most_height(count));
                if let Some(first) = first {
                    assert_eq!(after_least(&t, first).unwrap(), second);
                }
            }
        }
        assert!(most >= 12 && count > 1000, "{most} {count}");
        // Out again, least first, as a timer takes them.
        let mut last = None;
        while count > 0 {
            let (there, first, second) = t.walk(&inside);
            let least = first.unwrap();
            assert_eq!(there, count);
            assert!(last.is_none_or(|l| l < keys[least]));
            last = Some(keys[least]);
            assert_eq!(after_least(&t, least).unwrap(), second);
            inside[least] = false;
            count -= 1;
            remove(&mut t, least).unwrap();
            // Not every time: the walk is the slow part.
            if count > 64 {
                for _ in 0..40 {
                    let (_, Some(least), _) = t.walk(&inside) else {
                        break;
                    };
                    inside[least] = false;
                    count -= 1;
                    remove(&mut t, least).unwrap();
                }
            }
        }
        assert_eq!(t.root, None);
        assert_eq!(t.walk(&inside), (0, None, None));
    }

    #[test]
    fn nodes_that_come_in_order_do_not_make_a_list() {
        for backwards in [false, true] {
            let mut t = Table::new(|n| (n as u64, 0));
            for n in 0..N {
                let n = if backwards { N - 1 - n } else { n };
                let steps = insert(&mut t, n).unwrap();
                assert!(steps <= 2 * 13, "{steps}");
            }
            assert_eq!(t.walk(&[true; N]), (N, Some(0), Some(1)));
            assert_eq!(t.height(), 13);
        }
    }

    #[test]
    fn a_key_that_is_there_already_and_links_that_are_no_trees_are_faults() {
        let mut t = Table::new(|n| [(5, 0), (5, 0), (7, 0), (9, 0)][n.min(3)]);
        insert(&mut t, 0).unwrap();
        assert_eq!(insert(&mut t, 1), Err(Fault::BadAddress(1)));
        insert(&mut t, 2).unwrap();
        insert(&mut t, 3).unwrap();
        let mut inside = [false; N];
        (inside[0], inside[2], inside[3]) = (true, true, true);
        assert_eq!(t.walk(&inside), (3, Some(0), Some(2)));
        // The root is 2 with 0 and 3 below it. A node that says it
        // hangs under one that does not name it:
        t.nodes[3].up = Some(0);
        assert_eq!(remove(&mut t, 3), Err(Fault::BadAddress(0)));
        t.nodes[3].up = Some(2);
        assert_eq!(after_least(&t, 2), Err(Fault::BadAddress(2)));
        // A circle: going down never ends, the count of steps does.
        t.nodes[0].left = Some(2);
        t.nodes[1] = Node {
            key: (1, 0),
            ..NO_NODE
        };
        assert!(insert(&mut t, 1).is_err());
    }
}
