//! Notifications: `Signal` and `Wait` (kernel spec §6.3).
//!
//! A notification is a word of event bits and at most **one** thread
//! waiting for them.
//!
//! - **`Signal` never blocks and never loops.** It adds the bits of the
//!   capability it is made through (its badge; bit 0 for a capability
//!   with none) to the word. If a thread waits, that one thread is
//!   looked at, once: it is woken with the word, or sent away.
//! - **One waiter, not a queue.** A second thread that would wait is
//!   told `AlreadyBound`: that is a fault in how the cell was put
//!   together, not something to try again. A queue would have to be
//!   walked past waiters that can no longer be served, by a call that
//!   must not block or be put off, and an interrupt is such a call.
//!   What needs many threads behind one event gives each its own
//!   notification, as a lock does (spec §6.5). The read right on a
//!   notification is the right to be its one consumer and is given to
//!   one: whoever has it can take the place and the bits.
//! - **A waiter that lost its capability does not keep the place.** It
//!   is judged again when another thread comes to wait, and sent away
//!   with its error if it can no longer be served (review finding
//!   C-N-1): otherwise it would hold the place until a signal that may
//!   depend on the thread it keeps out.
//! - **The waiter is judged at the meeting**, as a receiver at an
//!   endpoint is: its capability must still name the notification and
//!   carry the read right. A waiter whose capability went while it
//!   waited gets the error and none of the bits; they stay in the word
//!   for whoever may wait next.
//! - **Bits are not lost and not shown twice.** A wait takes the whole
//!   word and leaves nought. Bits signalled with nobody waiting stay.
//! - **Every wait ends in one step for whoever ends it**: suspending or
//!   destroying the thread, or the notification's last capability going,
//!   lets the one waiter go. Nothing waits in steps, so a notification
//!   is never a zombie.
//! - A waiting thread has no revoke in progress, and nobody begins to
//!   wait at a notification whose memory is being taken back, as at an
//!   endpoint.

use crate::state::{Error, Kind, ObjId, Rights, SlotRef, State};
use crate::wait::{Named, Wait};
use crate::{Reach, SlotAddr};

/// How a `Wait` went.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Waited {
    /// Bits were there: the thread has them and goes on.
    Had(u64),
    /// None were: the thread waits.
    Waits,
}

/// How a `Signal` went. The caller is told none of it: a signal says
/// nothing of who listens.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Signalled {
    /// Nobody waited: the bits are in the word.
    Kept,
    /// The waiter was woken with the word.
    Woke(ObjId),
    /// The waiter could no longer be served: it was sent away with its
    /// error, and the bits are in the word.
    SentAway(ObjId),
}

impl<const OBJS: usize, const CN: usize> State<OBJS, CN> {
    /// The bits signalled to the notification and not yet taken.
    #[must_use]
    pub fn bits_of(&self, notification: ObjId) -> u64 {
        self.objs
            .get(usize::from(notification.0))
            .map_or(0, |o| o.signalled)
    }

    /// The thread waiting at the notification.
    #[must_use]
    pub fn waiter_of(&self, notification: ObjId) -> Option<ObjId> {
        self.objs
            .get(usize::from(notification.0))
            .filter(|o| o.kind == Some(Kind::Notification))
            .and_then(|o| o.holds)
            .map(|(t, _)| t)
    }

    /// The capability a waiter named, found again now: it must still
    /// name the notification and carry the read right.
    /// The capability by which the thread a notification holds waits
    /// there: its own wait's, or the one it listens by while it
    /// receives at an endpoint.
    pub(crate) fn waits_by(&self, thread: ObjId) -> Result<Named, Error> {
        match self.obj(thread)?.wait {
            Some(
                Wait::Notified { at, .. }
                | Wait::Receiving {
                    also: Some((_, at)),
                    ..
                },
            ) => Ok(at),
            _ => Err(Error::Internal),
        }
    }

    pub(crate) fn waiter_fit(&self, at: Named, notification: ObjId) -> Result<(), Error> {
        let slot = self.resolve(self.rooted(&at)?, at.addr, Reach::Use)?;
        let cap = self.cap(slot)?.ok_or(Error::EmptySlot)?;
        if cap.kind != Kind::Notification {
            return Err(Error::WrongKind);
        }
        if cap.obj != notification {
            return Err(Error::BadArgument);
        }
        if !cap.rights.contains(Rights::READ) {
            return Err(Error::NoRights);
        }
        Ok(())
    }

    /// `Signal` through the capability in `via`: its badge's bits, or
    /// bit 0 if it has none, are added to the notification's word, and
    /// a thread waiting there is woken with the word. One step.
    ///
    /// # Errors
    /// `InvalidSlot`, `EmptySlot`, `WrongKind`; `NoRights` without WRITE.
    /// A refused signal has changed nothing.
    pub fn signal(&mut self, via: SlotRef) -> Result<Signalled, Error> {
        let cap = self.written(via, Kind::Notification)?;
        let bits = if cap.badge == 0 { 1 } else { cap.badge };
        self.signal_object(cap.obj, bits)
    }

    /// The same by the kernel itself, for an interrupt: no capability is
    /// looked at.
    ///
    /// # Errors
    /// `Internal` if the object is no notification.
    pub(crate) fn signal_object(
        &mut self,
        notification: ObjId,
        bits: u64,
    ) -> Result<Signalled, Error> {
        let n = *self.obj(notification)?;
        if n.kind != Some(Kind::Notification) || bits == 0 {
            return Err(Error::Internal);
        }
        let Some((thread, born)) = n.holds else {
            self.obj_mut(notification)?.signalled |= bits;
            return Ok(Signalled::Kept);
        };
        let t = *self.obj(thread)?;
        let at = self.waits_by(thread)?;
        if t.born != born {
            return Err(Error::Internal);
        }
        if let Err(why) = self.waiter_fit(at, notification) {
            self.cancel_wait(thread, why)?;
            self.obj_mut(notification)?.signalled |= bits;
            return Ok(Signalled::SentAway(thread));
        }
        // A thread waits only at an empty word.
        let word = n.signalled | bits;
        self.obj_mut(notification)?.signalled = 0;
        // A thread that listened while it waited to receive leaves
        // the endpoint and its Reply object with it.
        self.end_wait(thread, Ok(word))?;
        Ok(Signalled::Woke(thread))
    }

    /// `Wait` by the thread `waiter` on the notification named by the
    /// capability in `at`: take the word if it has bits, else wait for
    /// the next signal.
    ///
    /// # Errors
    /// `NotConfigured` if the thread cannot run; `InvalidSlot`,
    /// `EmptySlot`, `WrongKind`; `NoRights` without READ; with no bits
    /// there, `RevokeInProgress` if the notification's memory is being
    /// taken back and `AlreadyBound` if another thread waits there and
    /// can still be served. A refused wait has changed nothing.
    pub fn wait_on(&mut self, waiter: ObjId, at: SlotRef) -> Result<Waited, Error> {
        let at = self.name(
            at.cnode,
            SlotAddr {
                via: None,
                index: at.index,
            },
        );
        self.wait_named(waiter, at, Some(crate::clock::FOREVER))
    }

    /// [`State::wait_on`] as a cell makes it: the capability is an
    /// address from the waiter's root CNode, kept while it waits and
    /// followed again when a signal comes.
    ///
    /// # Errors
    /// As `wait_on` and [`State::resolve`]; `NotConfigured` for a
    /// thread with no root CNode.
    pub fn wait_at(&mut self, waiter: ObjId, at: SlotAddr) -> Result<Waited, Error> {
        let root = self.thread_root(waiter).ok_or(Error::NotConfigured)?;
        self.wait_named(waiter, self.name(root, at), Some(crate::clock::FOREVER))
    }

    /// `Wait` with a deadline, a count of the time counter (kernel
    /// spec §8.1): nought takes the word if it has bits and never
    /// waits ([`State::poll_at`]), all ones waits for good
    /// ([`State::wait_at`]), and any other count ends the wait with
    /// `TimedOut` once the time has reached it and the timer of the
    /// thread's core is looked at ([`State::expire`]). Bits that are
    /// there are taken whatever the deadline.
    ///
    /// # Errors
    /// As `wait_at`; `NotReady` for nought with no bits there;
    /// `TimedOut`, with nothing changed but what `wait_at` changes
    /// before it would wait, for a deadline that has passed.
    pub fn wait_until(
        &mut self,
        waiter: ObjId,
        at: SlotAddr,
        deadline: u64,
    ) -> Result<Waited, Error> {
        let root = self.thread_root(waiter).ok_or(Error::NotConfigured)?;
        let until = (deadline != 0).then_some(deadline);
        self.wait_named(waiter, self.name(root, at), until)
    }

    /// `Wait` with a timeout of nought: take the word if it has bits.
    ///
    /// # Errors
    /// As `wait_at`; `NotReady` with no bits there.
    pub fn poll_at(&mut self, waiter: ObjId, at: SlotAddr) -> Result<u64, Error> {
        let root = self.thread_root(waiter).ok_or(Error::NotConfigured)?;
        match self.wait_named(waiter, self.name(root, at), None)? {
            Waited::Had(word) => Ok(word),
            Waited::Waits => Err(Error::Internal),
        }
    }

    fn wait_named(
        &mut self,
        waiter: ObjId,
        at: Named,
        until: Option<u64>,
    ) -> Result<Waited, Error> {
        let born = self.may_block(waiter)?;
        let slot = self.resolve(self.rooted(&at)?, at.addr, Reach::Use)?;
        let cap = self.cap(slot)?.ok_or(Error::EmptySlot)?;
        if cap.kind != Kind::Notification {
            return Err(Error::WrongKind);
        }
        if !cap.rights.contains(Rights::READ) {
            return Err(Error::NoRights);
        }
        let n = *self.obj(cap.obj)?;
        if n.signalled != 0 {
            self.obj_mut(cap.obj)?.signalled = 0;
            self.obj_mut(waiter)?.answer = Some(Ok(n.signalled));
            return Ok(Waited::Had(n.signalled));
        }
        let Some(until) = until else {
            return Err(Error::NotReady);
        };
        if until <= self.time {
            return Err(Error::TimedOut);
        }
        self.may_wait_at(cap.obj)?;
        // The thread that waits there is judged now as it would be at
        // a signal: one that can no longer be served does not keep
        // the place (review finding C-N-1).
        if let Some((held, _)) = n.holds {
            let theirs = self.waits_by(held)?;
            match self.waiter_fit(theirs, cap.obj) {
                Ok(()) => return Err(Error::AlreadyBound),
                Err(why) => self.cancel_wait(held, why)?,
            }
        }
        // A thread that waits cannot be relied on to finish a revoke.
        self.give_up(waiter)?;
        self.obj_mut(cap.obj)?.holds = Some((waiter, born));
        let t = self.obj_mut(waiter)?;
        t.wait = Some(Wait::Notified {
            notification: (cap.obj, n.born),
            at,
        });
        t.answer = None;
        self.wait_has_deadline(waiter, until)?;
        Ok(Waited::Waits)
    }

    /// The last capability to a notification is gone: the thread that
    /// waited there is let go, and bits nobody took go with the object.
    pub(crate) fn detach_notification(&mut self, notification: ObjId) -> Result<(), Error> {
        if let Some((thread, _)) = self.obj(notification)?.holds {
            self.cancel_wait(thread, Error::PeerGone)?;
        }
        self.obj_mut(notification)?.signalled = 0;
        Ok(())
    }
}
