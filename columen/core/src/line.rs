//! Who waits at an endpoint, in the order they are served (kernel spec
//! §8.3, step 2): the highest level first, and of one level whoever
//! came first.
//!
//! How many threads wait at an endpoint is the programs' to choose, so
//! the queue is no list with a place to look for: it is the balanced
//! tree the timers have ([`crate::tree`]), in words of the threads that
//! wait, and the endpoint names the root and the thread that is first.
//! Joining and leaving cost the tree's height; who is first costs one
//! word. The two links down are the words that link a ready thread into
//! its core's queue: a thread that waits is in none.

use columen_abi::ObjectType;

use crate::handle::Header;
use crate::kernel::Kernel;
use crate::layout::{endpoint, thread};
use crate::mem::{Fault, Mem};
use crate::object::Waiting;
use crate::rank::MOST_LEVEL;
use crate::tree::{self, Links};

/// The threads that wait at one endpoint.
struct Line<'a, M: Mem> {
    k: &'a mut Kernel<M>,
    endpoint: Header,
}

impl<M: Mem> Links for Line<'_, M> {
    type Node = Header;

    /// Lower is sooner: how far the level lies below the highest, and
    /// the number the thread came with.
    fn key(&self, n: Header) -> Result<(u64, u64), Fault> {
        let below = MOST_LEVEL
            .checked_sub(self.k.level_of(n)?)
            .ok_or(Fault::Corrupt(n.at()))?;
        Ok((
            u64::from(below),
            self.k.thread_load(n, thread::QUEUE_NUMBER)?,
        ))
    }
    fn child(&self, n: Header, right: bool) -> Result<Option<Header>, Fault> {
        n.queued_beside(&self.k.mem, self.k.keys, right)
    }
    fn set_child(&mut self, n: Header, right: bool, to: Option<Header>) -> Result<(), Fault> {
        n.set_queued_beside(&mut self.k.mem, right, to)
    }
    fn up(&self, n: Header) -> Result<Option<Header>, Fault> {
        self.k.above_in_line(n)
    }
    fn set_up(&mut self, n: Header, to: Option<Header>) -> Result<(), Fault> {
        let to = to.map_or(0, |t| t.at().raw());
        self.k.thread_store(n, thread::QUEUE_UP, to)
    }
    fn height(&self, n: Header) -> Result<u8, Fault> {
        let w = self.k.thread_load(n, thread::QUEUE_HEIGHT)?;
        u8::try_from(w).map_err(|_| Fault::Corrupt(n.at()))
    }
    fn set_height(&mut self, n: Header, to: u8) -> Result<(), Fault> {
        self.k.thread_store(n, thread::QUEUE_HEIGHT, u64::from(to))
    }
    fn root(&self) -> Result<Option<Header>, Fault> {
        let at = self.endpoint.endpoint_word(&self.k.mem, endpoint::ROOT)?;
        self.k.linked_thread(self.k.mem.load(at)?)
    }
    fn set_root(&mut self, to: Option<Header>) -> Result<(), Fault> {
        let at = self.endpoint.endpoint_word(&self.k.mem, endpoint::ROOT)?;
        self.k.mem.store(at, to.map_or(0, |t| t.at().raw()))
    }
    fn broken(&self, _: Header) -> Fault {
        Fault::Corrupt(self.endpoint.at())
    }
}

impl<M: Mem> Kernel<M> {
    /// The thread to be served first at the endpoint, and whether it
    /// is a receiver. Checked at both ends: it names the endpoint,
    /// waits as the endpoint says its threads do, and is the least of
    /// the tree as far as it and the thread above it say.
    ///
    /// # Errors
    /// `Corrupt` if the ends disagree or `endpoint` is not an
    /// endpoint; `NotAnObject`, `NoMemory`.
    pub fn first_waiter(&self, endpoint: Header) -> Result<Option<(Header, bool)>, Fault> {
        let Some((first, root, receivers)) = endpoint.queue(&self.mem, self.keys)? else {
            return Ok(None);
        };
        let fits = match first.wait(&self.mem, self.keys)? {
            Some(Waiting::Calling(e)) => e == endpoint && !receivers,
            Some(Waiting::Receiving(e, _)) => e == endpoint && receivers,
            _ => false,
        };
        let least = first.queued_beside(&self.mem, self.keys, false)?.is_none()
            && match self.above_in_line(first)? {
                None => root == first,
                Some(up) => up.queued_beside(&self.mem, self.keys, false)? == Some(first),
            };
        if !fits || !least {
            return Err(Fault::Corrupt(endpoint.at()));
        }
        Ok(Some((first, receivers)))
    }

    /// The thread above this one in the tree of an endpoint's queue.
    /// For checkers.
    ///
    /// # Errors
    /// `Corrupt` if it is not a thread or the link leads to something
    /// else; `NotAnObject`, `NoMemory`.
    pub fn above_in_line(&self, t: Header) -> Result<Option<Header>, Fault> {
        self.linked_thread(self.thread_load(t, thread::QUEUE_UP)?)
    }

    /// The thread a link word names.
    fn linked_thread(&self, raw: u64) -> Result<Option<Header>, Fault> {
        if raw == 0 {
            return Ok(None);
        }
        let t = Header::from_link(&self.mem, self.keys, raw)?;
        t.expect(&self.mem, ObjectType::Thread)?;
        Ok(Some(t))
    }

    /// The thread comes to wait at the endpoint, behind all of its
    /// level and above.
    pub(crate) fn enqueue(
        &mut self,
        endpoint: Header,
        t: Header,
        receivers: bool,
    ) -> Result<(), Fault> {
        let at = endpoint.endpoint_word(&self.mem, endpoint::JOINED)?;
        let number = self.mem.load(at)?;
        let next = number.checked_add(1).ok_or(Fault::Corrupt(endpoint.at()))?;
        self.mem.store(at, next)?;
        self.thread_store(t, thread::QUEUE_NUMBER, number)?;
        self.line_up(endpoint, t, receivers)
    }

    /// Put the thread where its level and its number say.
    pub(crate) fn line_up(
        &mut self,
        endpoint: Header,
        t: Header,
        receivers: bool,
    ) -> Result<(), Fault> {
        let corrupt = Fault::Corrupt(endpoint.at());
        // The two words that link it here link a ready thread into
        // its core's queue. A thread that waits is in no such queue.
        if t.ready_on(&self.mem)?.is_some() {
            return Err(corrupt);
        }
        let first = self.first_waiter(endpoint)?;
        // One kind at a time: the other kind is served or sent away
        // before anything joins.
        if first.is_some_and(|(_, kind)| kind != receivers) {
            return Err(corrupt);
        }
        let mut line = Line { k: self, endpoint };
        let sooner = match first {
            Some((first, _)) => line.key(t)? < line.key(first)?,
            None => true,
        };
        tree::insert(&mut line, t)?;
        if sooner {
            endpoint.set_first(&mut self.mem, Some((t, receivers)))?;
        }
        Ok(())
    }

    /// Take the thread out of the endpoint's queue, wherever in it the
    /// thread is. Returns whether the queue is one of receivers.
    pub(crate) fn dequeue(&mut self, endpoint: Header, t: Header) -> Result<bool, Fault> {
        let corrupt = Fault::Corrupt(endpoint.at());
        let (first, receivers) = self.first_waiter(endpoint)?.ok_or(corrupt)?;
        let mut line = Line { k: self, endpoint };
        // Whoever is below it says so. That whoever is above it does
        // is asked as it comes out.
        for right in [false, true] {
            if let Some(below) = line.child(t, right)? {
                if line.up(below)? != Some(t) {
                    return Err(corrupt);
                }
            }
        }
        if first == t {
            let next = tree::after_least(&line, t)?;
            let next = next.map(|n| (n, receivers));
            endpoint.set_first(&mut line.k.mem, next)?;
        }
        tree::remove(&mut line, t)?;
        Ok(receivers)
    }

    /// The thread's level is about to change: if it waits in an
    /// endpoint's queue it is taken out of it. Returns which queue that
    /// was, for [`Kernel::line_up`].
    pub(crate) fn unline(&mut self, t: Header) -> Result<Option<(Header, bool)>, Fault> {
        match t.wait(&self.mem, self.keys)? {
            Some(Waiting::Calling(e) | Waiting::Receiving(e, _)) => {
                Ok(Some((e, self.dequeue(e, t)?)))
            }
            _ => Ok(None),
        }
    }
}
