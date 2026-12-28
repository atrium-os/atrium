//! The two kinds of tree threads are in while they wait: the queue at
//! an endpoint and a core's deadlines. Each node is looked at from
//! where it stands: up to the root, past which it must fall on the
//! right side of each node above it, and one step down. Every member
//! that is in its place that way makes the whole a tree in order.

use columen_abi::ObjectType;

use super::{must, Broken, Check, Rule};
use crate::handle::Header;
use crate::kernel::Kernel;
use crate::layout::{core_block as cb, sched, thread};
use crate::mem::{Fault, Mem};
use crate::object::Waiting;
use crate::rank::MOST_LEVEL;
use crate::tree::MOST_HEIGHT;

/// What a node of either tree says.
struct Node {
    left: u64,
    right: u64,
    up: u64,
    height: u64,
    key: (u64, u64),
}

impl<M: Mem> Kernel<M> {
    /// A thread waits where it says: at an endpoint it is in the
    /// queue, with others that wait for the same.
    pub(super) fn sweep_wait(&self, t: Header, wait: Waiting) -> Check {
        let (Waiting::Calling(e) | Waiting::Receiving(e, _)) = wait else {
            return Ok(());
        };
        let receives = matches!(wait, Waiting::Receiving(..));
        let Some((_, root, receivers)) = e.queue(&self.mem, self.keys)? else {
            return must(false, Rule::Line, t.at());
        };
        must(receivers == receives, Rule::Line, t.at())?;
        self.sweep_node(t, root.at().raw(), Rule::Line, &|n| {
            must(
                match n.wait(&self.mem, self.keys)? {
                    Some(Waiting::Calling(at)) => at == e && !receivers,
                    Some(Waiting::Receiving(at, _)) => at == e && receivers,
                    _ => false,
                },
                Rule::Line,
                n.at(),
            )?;
            let level = u64::from(MOST_LEVEL).checked_sub(u64::from(self.level_of(n)?));
            Ok(Node {
                left: self.thread_load(n, thread::QUEUE_PREV)?,
                right: self.thread_load(n, thread::QUEUE_NEXT)?,
                up: self.thread_load(n, thread::QUEUE_UP)?,
                height: self.thread_load(n, thread::QUEUE_HEIGHT)?,
                key: (
                    level.ok_or(Fault::Corrupt(n.at()))?,
                    self.thread_load(n, thread::QUEUE_NUMBER)?,
                ),
            })
        })
    }

    /// The first in the queue is the one that is leftmost.
    pub(super) fn sweep_endpoint(&self, e: Header) -> Check {
        let Some((first, root, _)) = e.queue(&self.mem, self.keys)? else {
            return Ok(());
        };
        let mut at = root;
        for _ in 0..MOST_HEIGHT {
            match at.queued_beside(&self.mem, self.keys, false)? {
                Some(left) => at = left,
                None => break,
            }
        }
        must(at == first, Rule::Line, e.at())
    }

    /// Whoever has a deadline is in the tree of the core it is kept
    /// on, with others of the same core.
    pub(super) fn sweep_timed(&self, h: Header, core: u32) -> Check {
        let root = self.block_word(self.block(core)?, cb::TIMER_ROOT)?;
        self.sweep_node(h, root, Rule::Timer, &|n| self.timer_node(n, core))
    }

    /// What is left of, right of and above a node of a core's tree of
    /// deadlines, 0 for nothing.
    pub(crate) fn timer_links(&self, at: u64, core: u32) -> Result<(u64, u64, u64), Broken> {
        let n = self.timer_node(Header::from_link(&self.mem, self.keys, at)?, core)?;
        Ok((n.left, n.right, n.up))
    }

    fn timer_node(&self, n: Header, core: u32) -> Result<Node, Broken> {
        let of_thread = n.kind(&self.mem)? == ObjectType::Thread;
        let word = |of_a_thread: u64, of_a_context: u64| {
            if of_thread {
                self.thread_load(n, of_a_thread)
            } else {
                self.sched_load(n, of_a_context)
            }
        };
        let state = word(thread::TIMER, sched::TIMER)?;
        must(
            thread::TIMED.get(state) != 0 && thread::TIMER_CORE.get(state) == u64::from(core),
            Rule::Timer,
            n.at(),
        )?;
        Ok(Node {
            left: word(thread::TIMER_LEFT, sched::TIMER_LEFT)?,
            right: word(thread::TIMER_RIGHT, sched::TIMER_RIGHT)?,
            up: word(thread::TIMER_UP, sched::TIMER_UP)?,
            height: thread::TIMER_HEIGHT.get(state),
            key: (
                word(thread::UNTIL, sched::UNTIL)?,
                word(thread::UNTIL_NUMBER, sched::UNTIL_NUMBER)?,
            ),
        })
    }

    /// The node `t` of a tree with this root: both below it name it as
    /// the one above, its height is theirs and one, they differ by one
    /// at most, and on the way up to the root it lies to the left of
    /// each later node and to the right of each earlier one.
    fn sweep_node(
        &self,
        t: Header,
        root: u64,
        rule: Rule,
        read: &impl Fn(Header) -> Result<Node, Broken>,
    ) -> Check {
        let me = read(t)?;
        let mut heights = [0u64; 2];
        for (raw, height) in [me.left, me.right].into_iter().zip(heights.iter_mut()) {
            if raw != 0 {
                let n = read(Header::from_link(&self.mem, self.keys, raw)?)?;
                must(n.up == t.at().raw(), rule, t.at())?;
                *height = n.height;
            }
        }
        let [left, right] = heights;
        must(
            left.abs_diff(right) <= 1 && Some(me.height) == left.max(right).checked_add(1),
            rule,
            t.at(),
        )?;
        let (mut from, mut above) = (t.at().raw(), me.up);
        for _ in 0..MOST_HEIGHT {
            if above == 0 {
                break;
            }
            let n = read(Header::from_link(&self.mem, self.keys, above)?)?;
            let placed = if n.left == from {
                me.key < n.key
            } else {
                n.right == from && me.key > n.key
            };
            must(placed, rule, t.at())?;
            (from, above) = (above, n.up);
        }
        must(above == 0 && from == root, rule, t.at())
    }
}
